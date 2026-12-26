//! 一处一处的：格式里各处坏了、旧的拷贝、合并和删除赶在一起、整个驱动在真的目录上。

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::super::contract::{self, Subject};
use super::super::root::{Layout, LinkMode, Root};
use super::super::{
    Capabilities, Config, Driver, Limits, LocationId, MergeBlocked, MergeStep, MergeUrgency,
    ObjectId, ObjectStore, Residue, SegmentState, Stat, StorageError, builtin_drivers,
};
use super::crash_tests::{LOCATION, content, in_parallel, oid, small};
use super::driver::{SegmentDriver, SegmentStore};
use super::files::{Files, SegmentFile};
use super::format::{
    Directory, Entry, FileHead, Kind, RecordHead, SegmentId, UNIT, aligned, encode_sources, sum16,
    units,
};
use super::index::{Deleted, Segment};
use super::merge::Merging;
use super::recover::NewDirectory;
use super::simulated::{Fault, Random, Sim, Unsynced};
use super::{Engine, Tuning};
use crate::testkit::plug::Plug;

fn open(sim: &Sim) -> Engine {
    Engine::open(sim.files(), LOCATION, small(), true).unwrap()
}

fn fill(e: &Engine, ids: impl IntoIterator<Item = u64>) {
    for n in ids {
        e.put(oid(n), &content(n)).unwrap();
    }
}

fn assert_there(e: &Engine, ids: impl IntoIterator<Item = u64>) {
    for n in ids {
        assert_eq!(e.get(oid(n), false).as_deref(), Ok(&content(n)[..]), "{n}");
    }
}

fn assert_gone(e: &Engine, ids: impl IntoIterator<Item = u64>) {
    for n in ids {
        assert_eq!(e.get(oid(n), false), Err(StorageError::NotFound), "{n}");
    }
}

/// 合并到做完或者做不下去。
fn merge_all(e: &Engine, how: MergeUrgency) -> MergeStep {
    let mut sum = MergeStep::default();
    for _ in 0..1000 {
        let s = e.merge_step(2000, how).unwrap();
        sum = MergeStep {
            copied: sum.copied + s.copied,
            freed: sum.freed + s.freed,
            ..s
        };
        if s_ended(&sum) {
            return sum;
        }
    }
    panic!("合并停不下来：{sum:?}");
}

fn s_ended(s: &MergeStep) -> bool {
    s.done || s.blocked.is_some()
}

/// 一个 object 的记录在哪个文件里、从哪里到哪里。
fn place(e: &Engine, n: u64) -> (String, std::ops::Range<u64>) {
    let s = e.lock();
    let p = s.index.objects[&oid(n)];
    let at = u64::from(p.at) * UNIT;
    let name = s.index.segments[&p.slot].path();
    (name, at..at + UNIT + u64::from(p.len))
}

/// 直接摆在盘上的一条。
#[derive(Clone, Copy, Debug)]
enum Raw {
    /// 第几个 object，记录号。
    Object(u64, u64),
    /// 删掉的是第几个 object 的哪个记录号，写明在哪个段文件里。
    Delete(u64, u64, SegmentId),
}

/// 在盘上放一个写完了的段文件。`sources` 不空时是合并出来的。
fn lay(sim: &Sim, id: SegmentId, sources: &[SegmentId], records: &[Raw]) {
    let merged = !sources.is_empty();
    let first = FileHead {
        location: LOCATION,
        id,
        merged,
    };
    let mut bytes = first.encode().to_vec();
    if merged {
        let list = encode_sources(sources);
        let head = RecordHead {
            kind: Kind::Sources,
            id: [0; 16],
            value: list.len() as u32,
            since: units(UNIT),
            seq: 0,
            sum: sum16(&list),
        };
        bytes.extend(head.encode(&id, UNIT));
        bytes.extend(list);
        bytes.resize(aligned(bytes.len() as u64) as usize, 0);
    }
    let mut entries = Vec::new();
    for r in records {
        let at = bytes.len() as u64;
        let (n, seq, data, delete, sum) = match *r {
            Raw::Object(n, seq) => {
                let data = content(n);
                let sum = sum16(&data);
                (n, seq, data, false, sum)
            }
            Raw::Delete(n, seq, target) => (n, seq, Vec::new(), true, target.bytes()),
        };
        let e = Entry {
            id: oid(n),
            at: units(at),
            delete,
            value: data.len() as u32,
            seq,
            sum,
        };
        bytes.extend(e.head(e.at).encode(&id, at));
        bytes.extend(data);
        bytes.resize(aligned(bytes.len() as u64) as usize, 0);
        entries.push(e);
    }
    let end = bytes.len() as u64;
    let name = format!("segment/{}", id.file_name());
    sim.write(&name, bytes);
    let new = NewDirectory {
        location: LOCATION,
        id,
        continues: false,
        tail: (0, 0),
        settled: end,
        entries: &entries,
    };
    let file = sim.files().open(&name, true).unwrap();
    new.write(&*file, end).unwrap();
    file.sync().unwrap();
}

/// 编号固定的一个：`n` 也是序号。
fn segment_id(n: u64) -> SegmentId {
    SegmentId {
        number: n,
        nonce: [n as u8; 8],
    }
}

/// 不再往正在写的那个段文件里写。
fn seal(e: &Engine) {
    let (s, mut w) = e.take_writer(e.lock());
    drop(s);
    e.seal(&mut w);
    e.return_writer(&mut e.lock(), w);
}

/// 5 在第一个段文件里，说它删掉了的记录在第二个里。返回第二个的名字。
fn deleted_in_the_second_file() -> (Sim, String) {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [3, 5]);
    seal(&e);
    fill(&e, [6]);
    e.delete(oid(5)).unwrap();
    e.flush().unwrap();
    e.close(true);
    let second = sim.segments()[1].clone();
    (sim, second)
}

const WHOLE: std::ops::Range<u64> = 0..1 << 20;

/// 删除记录这次读不出来，删掉了的又读得到：不能说已经有了。
#[test]
fn an_object_that_may_have_been_deleted_is_written_again() {
    let (sim, second) = deleted_in_the_second_file();
    sim.make_unreadable(&second, WHOLE);
    let e = open(&sim);
    assert_there(&e, [3, 5]);
    assert_eq!(e.put(oid(5), &content(5)), Ok(()));
    // 这次写成的在盘上，不用再写。
    assert_eq!(e.put(oid(5), b"x"), Err(StorageError::AlreadyExists));
    e.close(true);
    drop(e);
    sim.heal();
    let e = open(&sim);
    assert_there(&e, [3, 5, 6]);
    // 两份都删得掉。
    e.delete(oid(5)).unwrap();
    e.close(true);
    drop(e);
    assert_gone(&open(&sim), [5]);
}

/// 删掉了的又读得到，说不准在不在盘上的那一份才是对的：弄清楚之前两份都留着。
#[test]
fn both_records_are_kept_while_one_of_them_may_be_deleted() {
    let (sim, second) = deleted_in_the_second_file();
    let e = open(&sim);
    seal(&e);
    assert_eq!(e.put(oid(5), &content(5)), Ok(()));
    drop(e);
    let sim = sim.power_cut(Unsynced::Lost, 1);
    sim.make_unreadable(&second, WHOLE);
    sim.fault_after(1, Fault::Io);
    let e = open(&sim);
    sim.no_fault();
    let mut last = MergeStep::default();
    for _ in 0..50 {
        last = e.merge_step(1 << 20, MergeUrgency::All).unwrap();
    }
    assert!(
        matches!(&last.blocked, Some(MergeBlocked::Unreadable(why)) if why.contains(&second[8..])),
        "{last:?}"
    );
    assert_eq!(e.residue(u64::MAX, || true), Residue::Possible);
    e.close(true);
    drop(e);
    sim.heal();
    let e = open(&sim);
    assert_there(&e, [3, 5, 6]);
    // 弄清楚了，照常合并。
    merge_all(&e, MergeUrgency::All);
    assert_there(&e, [3, 5, 6]);
    assert_eq!(e.residue(u64::MAX, || true), Residue::None);
}

/// 可能在读不出来的地方的，不能说没有、不用删。
#[test]
fn deleting_what_may_be_in_an_unreadable_file_is_not_done() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [3, 5]);
    e.close(true);
    drop(e);
    sim.make_unreadable(&sim.segments()[0], WHOLE);
    let e = open(&sim);
    fill(&e, [6]);
    assert!(matches!(e.delete(oid(5)), Err(StorageError::Transient(_))));
    // 别的照常。
    e.delete(oid(6)).unwrap();
    e.flush().unwrap();
    e.close(true);
    drop(e);
    sim.heal();
    let e = open(&sim);
    e.delete(oid(5)).unwrap();
    e.flush().unwrap();
    merge_all(&e, MergeUrgency::All);
    assert_gone(&e, [5, 6]);
    assert_eq!(e.residue(u64::MAX, || true), Residue::None);
}

/// 坏了的那一份，每次接入都要认得出来，不能过一次就当成好的。
#[test]
fn a_damaged_record_is_known_as_damaged_at_every_open() {
    let mut met = 0;
    for seed in 0..200 {
        let sim = Sim::new(seed);
        let e = open(&sim);
        fill(&e, [3, 4]);
        // 报了错，其实写下去了一些，有时整个都在。
        sim.fault_after(2, Fault::Io);
        assert!(e.put(oid(5), &content(5)).is_err());
        sim.no_fault();
        fill(&e, [5, 6, 8]);
        let (name, at) = place(&e, 5);
        drop(e);
        let sim = sim.power_cut(Unsynced::Lost, seed);
        sim.damage(&name, at.start + UNIT..at.start + UNIT + 1);
        let e = open(&sim);
        if e.get(oid(5), false) != Ok(content(5)) {
            continue;
        }
        met += 1;
        for _ in 0..2 {
            e.close(true);
            let again = open(&sim);
            assert_there(&again, [3, 4, 5, 6, 8]);
            merge_all(&again, MergeUrgency::All);
            assert_there(&again, [3, 4, 5, 6, 8]);
            again.close(true);
            assert_there(&open(&sim), [3, 4, 5, 6, 8]);
        }
    }
    assert!(met > 20, "{met}");
}

/// 正常停下时没有写目录的那一段里有坏了的：不接着往这个段文件里写，不然以后补的目录里看不出它坏了。
#[test]
fn a_segment_with_a_damaged_record_is_not_continued() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [6]);
    // 报了错，其实写成了。
    sim.fault_after(2, Fault::Done);
    assert!(e.put(oid(8), &content(8)).is_err());
    sim.no_fault();
    fill(&e, [8]);
    let (name, at) = place(&e, 8);
    e.close(true);
    drop(e);
    let sim = sim.power_cut(Unsynced::Lost, 1);
    sim.damage(&name, at.start + UNIT..at.start + UNIT + 1);
    for n in [3, 4, 5] {
        let e = open(&sim);
        assert_there(&e, [8]);
        fill(&e, [n]);
        assert_ne!(place(&e, n).0, name);
        e.close(true);
    }
    assert_there(&open(&sim), [3, 4, 5, 6, 8]);
}

/// 开头坏了、靠以前的目录认出来的那条，内容也坏了：有好的一份时用好的。
#[test]
fn a_record_known_from_an_old_directory_is_checked_too() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [6]);
    // 报了错，其实写成了。
    sim.fault_after(2, Fault::Done);
    assert!(e.put(oid(5), &content(5)).is_err());
    sim.no_fault();
    fill(&e, [5, 3, 4]);
    let (name, at) = place(&e, 5);
    e.close(true);
    drop(e);
    // 接着写了一些，没有正常停下：末尾没有结尾，中间有以前的目录。
    let e = open(&sim);
    fill(&e, [8]);
    assert_eq!(place(&e, 8).0, name);
    drop(e);
    let sim = sim.power_cut(Unsynced::Lost, 1);
    sim.damage(&name, at.start + UNIT - 1..at.start + UNIT + 1);
    for _ in 0..2 {
        let e = open(&sim);
        assert_there(&e, [3, 4, 5, 6, 8]);
        e.close(true);
    }
}

/// 改名其实做成了，却报告出错：新的也在盘上，要算上它。
#[test]
fn a_merged_file_whose_rename_only_seemed_to_fail_is_not_forgotten() {
    let mut met = 0;
    for at in 1..25 {
        let sim = Sim::new(1);
        let e = open(&sim);
        fill(&e, [3, 4, 5]);
        e.delete(oid(3)).unwrap();
        e.flush().unwrap();
        let before = sim.segments().len();
        sim.fault_after(at, Fault::Done);
        let failed = (0..10).any(|_| e.merge_step(1 << 20, MergeUrgency::All).is_err());
        sim.no_fault();
        met += u32::from(failed && sim.segments().len() > before);
        // 抄过去的那些删掉了，它里面的也要一起没有。
        e.delete(oid(5)).unwrap();
        e.flush().unwrap();
        merge_all(&e, MergeUrgency::All);
        assert_eq!(e.residue(u64::MAX, || true), Residue::None);
        for name in sim.segments() {
            let bytes = sim.read(&name);
            let there = bytes.windows(content(5).len()).any(|w| w == content(5));
            assert!(!there, "第 {at} 步：{name}");
        }
        drop(e);
        let e = open(&sim.power_cut(Unsynced::Mixed, at));
        assert_gone(&e, [3, 5]);
        assert_there(&e, [4]);
    }
    assert!(met > 0);
}

#[test]
fn what_waits_together_is_synced_once() {
    let sim = Sim::new(1);
    let e = Engine::open(sim.files(), LOCATION, Tuning::default(), true).unwrap();
    fill(&e, [1]);
    let before = sim.syncs();
    let tickets: Vec<_> = (10..30)
        .map(|n| e.enqueue(oid(n), &content(n)).unwrap())
        .collect();
    // 落盘之前读不到，再写同一个是“已存在”。
    assert_gone(&e, 10..30);
    assert_eq!(e.put(oid(10), b"x"), Err(StorageError::AlreadyExists));
    tickets.into_iter().for_each(|t| e.wait(t).unwrap());
    assert_eq!(sim.syncs(), before + 1);
    assert_there(&e, 10..30);
}

/// 落盘失败：这一批都报错，之后写进新的段文件；报了错的重新接入之后在不在都行，删过一次就不再出现。
#[test]
fn after_a_failed_sync_the_segment_is_not_written_any_more() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [1]);
    let first = place(&e, 1).0;
    let len = sim.read(&first).len();
    let tickets = [3, 4].map(|n| e.enqueue(oid(n), &content(n)).unwrap());
    // 第一步是写，第二步是落盘。
    sim.fault_after(2, Fault::Io);
    for t in tickets {
        assert!(matches!(e.wait(t), Err(StorageError::Transient(_))));
    }
    assert_gone(&e, [3, 4]);
    let now = sim.read(&first).len();
    assert!(now > len);
    fill(&e, [5]);
    assert_ne!(place(&e, 5).0, first);
    assert_eq!(sim.read(&first).len(), now, "落盘失败过的又写了");
    let cuts = |sim: &Sim| {
        let cut = [Unsynced::Lost, Unsynced::Kept, Unsynced::Mixed].map(|h| sim.power_cut(h, 5));
        cut.into_iter().chain([sim.copy()]).map(|sim| open(&sim))
    };
    let mut written = 0;
    for e in cuts(&sim) {
        assert_there(&e, [1, 5]);
        for n in [3, 4] {
            match e.get(oid(n), false) {
                Err(StorageError::NotFound) => {}
                r => {
                    written += 1;
                    assert_eq!(r, Ok(content(n)));
                }
            }
        }
    }
    assert!(written > 0);
    // 没有，但是可能写下去了的那一条也删掉。
    for n in [3, 4] {
        assert_eq!(e.delete(oid(n)), Err(StorageError::NotFound));
    }
    e.flush().unwrap();
    for e in cuts(&sim) {
        assert_there(&e, [1, 5]);
        assert_gone(&e, [3, 4]);
    }
}

/// 不管怎么混进来的，说到在用的那一条的删除记录都不写。
#[test]
fn a_delete_record_that_names_the_record_in_use_is_never_written() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [1, 5]);
    {
        let mut s = e.lock();
        let p = s.index.objects[&oid(5)];
        let id = s.index.segments[&p.slot].id;
        // 账上也说要写它。
        let segment = s.index.segments.get_mut(&p.slot).unwrap();
        segment.held.targets.insert(id);
        let bogus = Entry {
            id: oid(5),
            at: 1,
            delete: true,
            value: 0,
            seq: p.seq(),
            sum: id.bytes(),
        };
        s.index.deleted.push(Deleted::from(&bogus));
    }
    // 和别的一起写、单独写，都不写它。
    let other = e.lock().index.deleted.clone();
    fill(&e, [6]);
    e.lock().index.deleted.extend(other);
    e.flush().unwrap();
    e.close(true);
    assert_there(&open(&sim), [1, 5, 6]);
}

/// 一批没有落盘就断电，前一条丢了、后一条在：前一条没有回报过成功，不能说成坏了的 object。补目录的时候
/// 再断电也一样。
#[test]
fn an_unfinished_record_never_looks_like_a_damaged_object() {
    for seed in 0..300 {
        let sim = Sim::new(seed);
        let e = open(&sim);
        fill(&e, [1, 5]);
        for n in [6, 9, 10] {
            e.enqueue(oid(n), &content(n)).unwrap();
        }
        // 写了，落盘的那一步断电。
        sim.cut_after(2);
        assert!(e.wait(2 + 2).is_err());
        let mut sim = sim.power_cut(Unsynced::Mixed, seed);
        for cut in 1..5 {
            sim.cut_after(cut);
            drop(Engine::open(sim.files(), LOCATION, small(), true));
            sim = sim.power_cut(Unsynced::Mixed, seed + cut);
        }
        let e = open(&sim);
        assert_there(&e, [1, 5]);
        for n in [6, 9, 10] {
            match e.get(oid(n), false) {
                Err(StorageError::NotFound) => {}
                r => assert_eq!(r.as_deref(), Ok(&content(n)[..]), "种子 {seed}：{n}"),
            }
        }
    }
}

#[test]
fn a_clean_stop_continues_in_the_same_segment_without_reading_it_through() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [1, 5]);
    e.close(true);
    assert_eq!(e.put(oid(9), b"x"), Err(StorageError::Unavailable));
    // 内容读不出来也不影响接入：只读开头和末尾。
    let (name, at) = place(&e, 5);
    sim.make_unreadable(&name, at);
    let e = open(&sim);
    fill(&e, [6]);
    assert_eq!(place(&e, 6).0, name);
    assert_there(&e, [1, 6]);
    assert!(matches!(
        e.get(oid(5), false),
        Err(StorageError::Transient(_))
    ));
}

/// 整批写进来的又整批删掉：不用抄，也不用写删除记录，盘满了也做得了。
#[test]
fn a_segment_nobody_uses_is_removed_without_copying() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..40);
    let before = sim.segments();
    assert!(before.len() > 3, "{before:?}");
    let full = e.reclaimable();
    assert_eq!(full, 0);
    sim.capacity(Some(0));
    let first = place(&e, 0).0;
    let inside: Vec<_> = (0..40).filter(|n| place(&e, *n).0 == first).collect();
    let (last, rest) = inside.split_last().unwrap();
    for n in rest {
        assert!(!e.delete(oid(*n)).unwrap());
    }
    let len = sim.read(&first).len() as u64;
    assert!(e.reclaimable() > 0 && e.reclaimable() < len);
    assert!(e.delete(oid(*last)).unwrap(), "整个用不着了，要马上收拾");
    assert_eq!(e.reclaimable(), len);
    let steps = sim.steps();
    assert_eq!(e.flush().unwrap(), len);
    assert_eq!(sim.steps() - steps, 2, "删文件，目录落盘");
    assert!(!sim.segments().contains(&first));
    assert_eq!(e.reclaimable(), 0);
    let e = open(&sim.copy());
    assert_gone(&e, inside.iter().copied());
    assert_there(&e, (0..40).filter(|n| !inside.contains(n)));
}

/// 抄的期间删掉了：抄过去的那一条要靠删除记录才不会活过来，删除记录所在的段文件合并时不能丢掉它。
#[test]
fn what_is_deleted_while_it_is_copied_stays_deleted() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..20);
    let first = place(&e, 1).0;
    let inside: Vec<_> = (0..20).filter(|n| place(&e, *n).0 == first).collect();
    assert!(inside.len() > 3);
    e.delete(oid(inside[0])).unwrap();
    e.flush().unwrap();
    // 抄了头一个，还没有放好。
    let step = e.merge_step(1, MergeUrgency::All).unwrap();
    assert!(step.copied > 0 && !step.done, "{step:?}");
    e.delete(oid(inside[1])).unwrap();
    e.flush().unwrap();
    // 再合并到什么也没有剩下。
    let step = merge_all(&e, MergeUrgency::All);
    assert!(step.done && e.lock().index.reclaimable() < 1000);
    assert!(!sim.segments().contains(&first));
    let e = open(&sim.copy());
    assert_gone(&e, inside[..2].iter().copied());
    assert_there(&e, (0..20).filter(|n| !inside[..2].contains(n)));
}

/// 平时占到一半才合并，快没空间时占一成；抄的不比腾出的多；原来的先后不变。
#[test]
fn how_much_is_unused_decides_what_is_merged() {
    let sim = Sim::new(1);
    let tuning = Tuning {
        segment: 100_000,
        records: 1000,
        ..small()
    };
    let e = Engine::open(sim.files(), LOCATION, tuning, true).unwrap();
    let put = |n: u64| e.put(oid(n), &[n as u8; 936]).unwrap();
    (0..220).for_each(put);
    let in_order = |ids: &[u64]| {
        let at: Vec<_> = ids.iter().map(|n| e.position(oid(*n)).unwrap()).collect();
        assert!(at.is_sorted(), "{at:?}");
    };
    in_order(&(0..220).collect::<Vec<_>>());
    let step = |how| e.merge_step(u64::MAX, how).unwrap();
    // 第一个段文件里的，删掉两成。
    let first = place(&e, 0).0;
    let inside = (0..220).take_while(|n| place(&e, *n).0 == first).count() as u64;
    assert!((90..110).contains(&inside));
    (0..inside).step_by(5).for_each(|n| drop(e.delete(oid(n))));
    e.flush().unwrap();
    let s = step(MergeUrgency::Routine);
    assert!(s.done && s.copied == 0 && s.remaining == 0, "{s:?}");
    assert!(e.reclaimable() > 19_000);
    let s = step(MergeUrgency::LowSpace);
    assert!(s.done && s.copied > 70_000 && s.freed > 19_000, "{s:?}");
    // 再删一半。
    (0..inside).step_by(2).for_each(|n| drop(e.delete(oid(n))));
    (1..inside).step_by(6).for_each(|n| drop(e.delete(oid(n))));
    e.flush().unwrap();
    let s = step(MergeUrgency::Routine);
    assert!(s.done && s.copied > 0 && s.copied <= s.freed, "{s:?}");
    let left: Vec<_> = (0..inside)
        .filter(|n| e.position(oid(*n)).is_some())
        .collect();
    assert!(left.len() > 20);
    in_order(&left);
}

/// 只管到某一处为止写下的：一边合并一边还有人写、有人删，也做得完。
#[test]
fn a_merge_up_to_a_point_ends_while_others_keep_deleting() {
    let sim = Sim::new(3);
    let e = open(&sim);
    fill(&e, 0..60);
    (0..60)
        .step_by(2)
        .for_each(|n| assert!(e.delete(oid(n)).is_ok()));
    let old: Vec<Vec<u8>> = (0..60)
        .step_by(2)
        .map(content)
        .filter(|c| c.len() > 100)
        .collect();
    let how = MergeUrgency::Before(e.merge_point());
    let mut next = 1000;
    let mut steps = 0;
    loop {
        let s = e.merge_step(1500, how).unwrap();
        assert_eq!(s.blocked, None);
        if s.done {
            break;
        }
        steps += 1;
        assert!(steps < 200, "停不下来");
        // 每一步都又写、又删，还删掉刚抄过去的。
        fill(&e, next..next + 4);
        e.delete(oid(next)).unwrap();
        next += 4;
        if steps % 5 == 0 {
            let _ = e.delete(oid(1 + 2 * (steps as u64 / 5)));
        }
    }
    for name in sim.segments() {
        let file = sim.read(&name);
        for c in &old {
            assert!(
                !file.windows(c.len()).any(|w| w == c),
                "{name} 里还有删掉了的内容"
            );
        }
    }
    // 之后删的不管，全部合并时才去掉。
    assert!(e.reclaimable() > 0);
}

/// 不合并了：做到一半的扔掉，它占的地方还回来，一个 object 也不少。
#[test]
fn an_abandoned_merge_leaves_everything_as_it_was() {
    let sim = Sim::new(4);
    let e = open(&sim);
    fill(&e, 0..60);
    (0..60)
        .filter(|n| n % 3 == 0)
        .for_each(|n| assert!(e.delete(oid(n)).is_ok()));
    e.flush().unwrap();
    let (before, waiting) = (sim_used(&sim), e.reclaimable());
    let s = e.merge_step(1, MergeUrgency::All).unwrap();
    assert!(!s.done && e.merge_space().copied > 0 && sim_used(&sim) > before);
    e.stop_merging();
    assert_eq!((sim_used(&sim), e.reclaimable()), (before, waiting));
    assert_eq!(e.merge_space().copied, 0);
    assert_there(&e, (0..60).filter(|n| n % 3 != 0));
    assert!(merge_all(&e, MergeUrgency::All).done);
    assert_there(&e, (0..60).filter(|n| n % 3 != 0));
}

/// 写到放不下为止，再删掉一些：不管删的是哪些，总有地方合并，之后又写得进去。
#[test]
fn a_full_disk_can_always_be_merged_and_written_again() {
    for seed in 0..12 {
        let sim = Sim::new(seed);
        let total = 70 << 20;
        sim.capacity(Some(total));
        let mut r = Random(seed);
        let e = Engine::open(sim.files(), LOCATION, Tuning::for_disk(total), true).unwrap();
        let size = [3_000, 90_000, 700_000, 5 << 20][seed as usize % 4];
        let data = |n: u64| vec![n as u8; size / 2 + (n as usize * 7919) % (size / 2)];
        let mut n = 0;
        while e.put(oid(n), &data(n)).is_ok() {
            n += 1;
        }
        assert!(
            sim_used(&sim) > total * 8 / 10,
            "{} 就说满了",
            sim_used(&sim)
        );
        let some = 20 + r.below(60);
        let gone: BTreeSet<u64> = (0..n).filter(|_| r.chance(some)).collect();
        let bytes: usize = gone.iter().map(|n| data(*n).len()).sum();
        gone.iter().for_each(|n| assert!(e.delete(oid(*n)).is_ok()));
        e.flush().unwrap();
        for _ in 0..1000 {
            let s = e.merge_step(1 << 20, MergeUrgency::LowSpace).unwrap();
            assert_eq!(s.blocked, None, "{seed}");
            if s.done {
                break;
            }
        }
        let mut again = 0;
        for k in n.. {
            match e.put(oid(k), &data(k)) {
                Ok(()) => again += data(k).len(),
                Err(e) => {
                    assert_eq!(e, StorageError::NoSpace);
                    break;
                }
            }
        }
        assert!(
            again * 10 > bytes * 7,
            "{seed}：删了 {bytes}，又写进 {again}"
        );
        for k in (0..n).filter(|k| !gone.contains(k)) {
            assert_eq!(e.get(oid(k), false).unwrap(), data(k));
        }
    }
}

#[test]
fn small_segments_are_put_together() {
    let mut sim = Sim::new(1);
    for n in 0..6 {
        let e = open(&sim);
        fill(&e, [n * 7 + 3]);
        // 没有正常停下：每次都换新的段文件。
        sim = sim.power_cut(Unsynced::Lost, n);
    }
    let e = open(&sim);
    assert_eq!(sim.segments().len(), 6);
    let tuning = Tuning {
        segment: 60_000,
        ..small()
    };
    let e2 = Engine::open(sim.files(), LOCATION, tuning, true).unwrap();
    drop(e);
    assert!(merge_all(&e2, MergeUrgency::Routine).done);
    assert_eq!(sim.segments().len(), 1);
    assert_there(&e2, (0..6).map(|n| n * 7 + 3));
}

/// 有一个读不出来、留着没有动的，别处的几个小的照样一步一步合并完，做完了才说有合并不了的。
#[test]
fn a_kept_segment_does_not_stop_the_others_halfway() {
    let mut sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..20);
    let (name, at) = place(&e, 3);
    drop(e);
    sim = sim.power_cut(Unsynced::Lost, 0);
    for n in 0..5 {
        let e = open(&sim);
        fill(&e, [n * 7 + 103]);
        sim = sim.power_cut(Unsynced::Lost, n);
    }
    let tuning = Tuning {
        segment: 60_000,
        ..small()
    };
    let e = Engine::open(sim.files(), LOCATION, tuning, true).unwrap();
    // 坏掉的那个里面有删掉了的内容，抄到它时才发现读不出来。
    for n in 4..20 {
        e.delete(oid(n)).unwrap();
    }
    e.flush().unwrap();
    sim.make_unreadable(&name, at);
    let mut copied = 0;
    let mut told = None;
    for _ in 0..1000 {
        let s = e.merge_step(1, MergeUrgency::Routine).unwrap();
        copied += s.copied;
        if s_ended(&s) {
            told = s.blocked;
            break;
        }
    }
    assert!(
        matches!(told, Some(MergeBlocked::Unreadable(_))),
        "{told:?}"
    );
    // 小的合在一起了，再来没有可抄的。
    let before = sim.segments();
    assert!(before.len() <= 4, "{before:?}");
    assert!(copied > 0);
    for _ in 0..10 {
        let s = e.merge_step(1, MergeUrgency::Routine).unwrap();
        assert_eq!((s.copied, s_ended(&s)), (0, true));
    }
    assert_eq!(sim.segments(), before);
    assert_there(&e, (0..5).map(|n| n * 7 + 103).chain(0..3));
}

/// 盘上放不下抄的那一份：说差多少；腾出来之后接着做。
#[test]
fn a_merge_that_does_not_fit_says_how_much_is_missing() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..30);
    for n in (0..30).step_by(2) {
        e.delete(oid(n)).unwrap();
    }
    e.flush().unwrap();
    let used: u64 = (sim.names().iter()).map(|n| sim.read(n).len() as u64).sum();
    sim.capacity(Some(used + 300));
    let s = merge_all(&e, MergeUrgency::All);
    let Some(MergeBlocked::NoSpace { need: Some(need) }) = s.blocked else {
        panic!("{s:?}");
    };
    assert!(need > 0 && !s.done && s.remaining > 0);
    assert!(s.blocked.unwrap().to_string().contains("还要先腾出"));
    sim.capacity(Some(sim_used(&sim) + 300 + need));
    let s = e.merge_step(u64::MAX, MergeUrgency::All).unwrap();
    assert!(s.freed > 0, "{s:?}");
    assert_there(&e, (1..30).step_by(2));
}

fn sim_used(sim: &Sim) -> u64 {
    (sim.names().iter()).map(|n| sim.read(n).len() as u64).sum()
}

/// 盘上一点空间也没有，删除记录也写不下：让出占着的。
#[test]
fn deletes_are_recorded_on_a_full_disk() {
    let sim = Sim::new(1);
    let tuning = Tuning {
        spare: 4096,
        ..small()
    };
    let e = Engine::open(sim.files(), LOCATION, tuning, true).unwrap();
    fill(&e, 0..20);
    sim.capacity(Some(sim_used(&sim)));
    assert_eq!(e.put(oid(20), &content(20)), Err(StorageError::NoSpace));
    // 每个段文件里各留一个：没有哪一个整个用不着。
    let mut kept = BTreeMap::new();
    kept.extend((0..20).map(|n| (place(&e, n).0, n)));
    let gone: Vec<_> = (0..20).filter(|n| !kept.values().any(|k| k == n)).collect();
    for n in &gone {
        e.delete(oid(*n)).unwrap();
    }
    e.flush().unwrap();
    assert!(!sim.names().contains(&"segment/spare".to_string()));
    let e = open(&sim.power_cut(Unsynced::Lost, 1));
    assert_gone(&e, gone);
    assert_there(&e, kept.into_values());
}

/// 随意改坏一处：没有碰到的都读得出来，坏了的读得出来的也看得出是坏的；合并不会让哪一个从坏了变成没有。
#[test]
fn damage_touches_only_what_it_hits_and_a_merge_never_hides_it() {
    let (mut damaged, mut missing, mut cut_off, mut unsure) = (0, 0, 0, 0);
    for seed in 0..4000 {
        let mut r = Random(seed);
        let sim = Sim::new(seed);
        let e = open(&sim);
        let count = 12 + r.below(12);
        fill(&e, 0..count);
        let deleted: BTreeSet<u64> = (0..5).map(|_| r.below(count)).collect();
        for n in &deleted {
            e.delete(oid(*n)).unwrap();
        }
        e.flush().unwrap();
        if r.chance(40) {
            merge_all(&e, MergeUrgency::All);
        }
        let live: Vec<u64> = (0..count).filter(|n| !deleted.contains(n)).collect();
        let places: BTreeMap<u64, _> = live.iter().map(|n| (*n, place(&e, *n))).collect();
        e.close(true);
        drop(e);

        let names = sim.segments();
        let name = &names[r.below(names.len() as u64) as usize];
        let mut bytes = sim.read(name);
        let at = r.below(bytes.len() as u64) as usize;
        // 开头、目录这样的地方占得少，多挑几次。
        let at = match r.below(4) {
            0 => at % 192,
            1 => bytes.len() - 1 - at % 512.min(bytes.len()),
            _ => at,
        };
        let last = bytes[bytes.len() - 64..].try_into().unwrap();
        let end = RecordHead::decode_end(bytes.len() as u64 - 64, last);
        let directory = end.expect("正常停下的有结尾").1.directory.unwrap_or(0);
        let len = [1, 1, 64, 700][r.below(4) as usize].min(bytes.len() - at);
        let cut = r.chance(5);
        match (cut, r.chance(50)) {
            (true, _) => bytes.truncate(at),
            (_, true) => bytes[at..at + len].fill(0),
            (_, false) => bytes[at..at + len].iter_mut().for_each(|b| *b ^= 0x5a),
        }
        let hit = at as u64..if cut { u64::MAX } else { (at + len) as u64 };
        sim.write(name, bytes);
        let hits_directory = hit.end > directory;

        let hurt = |n: &u64| {
            let (inside, range) = &places[n];
            inside == name && range.start < hit.end && hit.start < range.end
        };
        let look = |e: &Engine, when: &str| -> BTreeMap<u64, bool> {
            let mut absent = BTreeMap::new();
            for n in 0..count {
                let got = e.get(oid(n), false);
                absent.insert(n, got == Err(StorageError::NotFound));
                let right = got.as_ref().is_ok_and(|d| *d == content(n));
                if live.contains(&n) && !hurt(&n) {
                    assert!(right, "种子 {seed}，{when}：没有碰到的 {n} 读到 {got:?}");
                } else if deleted.contains(&n) {
                    // 删除记录坏了，删掉的可能又出现，内容是对的。
                    let fine = right || got.is_err();
                    assert!(
                        fine || hit_somewhere(&hit),
                        "种子 {seed}，{when}：删掉的 {n}"
                    );
                }
            }
            absent
        };
        let e = open(&sim);
        let before = look(&e, "接入后");
        for n in live.iter().filter(|n| hurt(n)) {
            damaged += 1;
            match cut || hits_directory {
                true => cut_off += u32::from(before[n]),
                false => missing += u32::from(before[n]),
            }
            unsure += u32::from(matches!(
                e.get(oid(*n), false),
                Err(StorageError::Transient(_))
            ));
        }
        merge_all(&e, MergeUrgency::All);
        let after = look(&e, "合并后");
        e.close(true);
        let e = open(&sim);
        let again = look(&e, "再接入后");
        for n in &live {
            assert!(
                before[n] || !(after[n] || again[n]),
                "种子 {seed}：{n} 坏了，合并后变成没有"
            );
        }
    }
    println!(
        "碰到 {damaged} 个 object，{unsure} 个说读不出来；看不出有过的：目录还在时 {missing} 个，\
         文件短了一截或者连目录一起坏了时 {cut_off} 个"
    );
    // 目录里也有一份：只坏一处时，都说得出它在。
    assert!(damaged > 1000 && missing == 0, "{missing} / {damaged}");
}

/// 改坏的地方不空：删掉的那个的内容自己可能也坏了。
fn hit_somewhere(hit: &std::ops::Range<u64>) -> bool {
    hit.start < hit.end
}

/// 正在写的那个里面，落过盘的坏了，之后没有正常停下：坏了的说得出坏了，它后面的都在。
#[test]
fn damage_in_the_middle_of_an_unfinished_segment_loses_nothing_after_it() {
    let big = Tuning {
        segment: 1 << 20,
        records: 1000,
        ..small()
    };
    for header in [false, true] {
        let sim = Sim::new(3);
        let e = Engine::open(sim.files(), LOCATION, big.clone(), true).unwrap();
        fill(&e, 0..30);
        let (name, range) = place(&e, 10);
        let mut bytes = sim.read(&name);
        bytes[range.start as usize + if header { 10 } else { 70 }] ^= 1;
        sim.write(&name, bytes);
        let sim = sim.power_cut(Unsynced::Lost, 1);
        let e = Engine::open(sim.files(), LOCATION, big.clone(), true).unwrap();
        assert_there(&e, (0..30).filter(|n| *n != 10));
        let got = e.get(oid(10), false);
        match header {
            // 连是谁都认不出：上层当作这份副本丢了，从别处补回来。
            true => assert_eq!(got, Err(StorageError::NotFound)),
            false => assert!(got.is_ok_and(|d| d != content(10))),
        }
        // 认不出的那个段文件留着。
        e.delete(oid(11)).unwrap();
        e.flush().unwrap();
        let step = merge_all(&e, MergeUrgency::All);
        assert_eq!(sim.segments().contains(&name), header);
        let blocked = matches!(step.blocked, Some(MergeBlocked::Unreadable(_)));
        assert_eq!(blocked, header);
        let got = e.get(oid(10), false);
        assert_eq!(got == Err(StorageError::NotFound), header);
    }
}

/// 设备读不出来的地方：那个段文件不合并、不删，别的照常。
#[test]
fn a_segment_the_device_cannot_read_is_never_dropped() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..40);
    let (name, range) = place(&e, 5);
    let inside: Vec<_> = (0..40).filter(|n| place(&e, *n).0 == name).collect();
    sim.make_unreadable(&name, range.start + 70..range.start + 71);
    for n in (0..40).filter(|n| n % 3 == 1) {
        e.delete(oid(n)).unwrap();
    }
    e.flush().unwrap();
    let step = merge_all(&e, MergeUrgency::All);
    let Some(MergeBlocked::Unreadable(why)) = &step.blocked else {
        panic!("{step:?}");
    };
    assert!(why.contains(".seg") && why.contains("读不出来"), "{why}");
    // 遇到读不出来的就停了一次：接着做别的。
    for _ in 0..20 {
        e.merge_step(u64::MAX, MergeUrgency::All).unwrap();
    }
    let step = e.merge_step(u64::MAX, MergeUrgency::All).unwrap();
    assert!(step.done && step.remaining == 0, "{step:?}");
    assert!(sim.segments().contains(&name));
    assert!(matches!(
        e.get(oid(5), false),
        Err(StorageError::Transient(_))
    ));
    assert_there(&e, (0..40).filter(|n| n % 3 != 1 && *n != 5));
    // 里面别的也都删了，仍然留着：不知道读不出来的是什么之前不删。
    assert!(inside.len() > 2);
}

/// object 的内容就是段文件，连同这个存储位置自己的、正在写的那一个：坏了要从中间往后找时，不能把里面的
/// 记录当真。
#[test]
fn a_segment_file_stored_as_an_object_is_only_content() {
    let big = Tuning {
        segment: 1 << 20,
        records: 1000,
        batch: 1 << 20,
        ..small()
    };
    let open = |sim: &Sim| Engine::open(sim.files(), LOCATION, big.clone(), true).unwrap();
    let sim = Sim::new(9);
    let e = open(&sim);
    fill(&e, 0..12);
    for n in 0..4 {
        e.delete(oid(n)).unwrap();
    }
    e.close(true);
    let e = open(&sim);
    let name = place(&e, 5).0;
    // 自己的一份，里面有 0..4 还在时的记录和删掉它们的记录；再写回 0..4。
    let own = sim.read(&name);
    e.put(oid(100), &own).unwrap();
    fill(&e, 0..4);
    fill(&e, 12..14);
    assert_eq!(place(&e, 100).0, name);
    for damage in [None, Some(0), Some(20), Some(64), Some(200)] {
        let copy = sim.copy();
        let (_, range) = place(&e, 100);
        if let Some(at) = damage {
            let mut bytes = copy.read(&name);
            bytes[range.start as usize + at] ^= 0xff;
            copy.write(&name, bytes);
        }
        let again = open(&copy);
        assert_there(&again, 0..14);
        assert!(again.lock().index.objects.len() <= 15);
        let got = again.get(oid(100), false);
        assert_eq!(got.is_ok_and(|d| d == own), damage.is_none());
        merge_all(&again, MergeUrgency::All);
        assert_there(&again, 0..14);
    }
}

/// 内容是这个存储位置别的拷贝里的段文件：那条记录的开头坏了，往后找时也不把里面的 object 当成自己的。
#[test]
fn objects_inside_a_stored_segment_file_never_come_out() {
    // 都在一个段文件里，没有目录，接入时从头读。
    let big = Tuning {
        segment: 1 << 20,
        batch: 1 << 20,
        ..small()
    };
    let open = |sim: &Sim| Engine::open(sim.files(), LOCATION, big.clone(), true).unwrap();
    let sim = Sim::new(9);
    let other = open(&sim.copy());
    fill(&other, 50..56);
    let name = place(&other, 50).0;
    let len = place(&other, 55).1.end.next_multiple_of(UNIT);
    let inner = other.files.open(&name, false).unwrap();
    let mut bytes = vec![0; len as usize];
    super::files::read_exact(&*inner, &mut bytes, 0).unwrap();

    let e = open(&sim);
    fill(&e, [1]);
    e.put(oid(100), &bytes).unwrap();
    fill(&e, [2]);
    let (name, range) = place(&e, 100);
    drop(e);
    let mut all = sim.read(&name);
    all[range.start as usize] ^= 0xff;
    sim.write(&name, all);
    let e = open(&sim);
    assert_there(&e, [1, 2]);
    let there: Vec<_> = e
        .lock()
        .index
        .objects
        .iter()
        .map(|(id, p)| (*id, *p))
        .collect();
    assert_eq!(there.len(), 2, "{there:?} {range:?}");
}

/// 两份拷贝从同一处分开，都接着往同一个段文件里写过；把那边的段文件都拿过来：这边写成的都在，内容都对。
#[test]
fn a_segment_merged_in_a_diverged_copy_never_takes_newer_objects_away() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [3, 4]);
    e.close(true);
    let other = sim.copy();
    let e = open(&other);
    fill(&e, [10, 11, 12, 13, 17]);
    e.delete(oid(10)).unwrap();
    merge_all(&e, MergeUrgency::All);
    e.close(true);
    let e = open(&sim);
    fill(&e, [20]);
    e.close(true);
    let names = sim.segments();
    for n in other.segments().iter().filter(|n| !names.contains(n)) {
        sim.write(n, other.read(n));
    }
    let e = open(&sim);
    assert_there(&e, [3, 4, 11, 12, 13, 17, 20]);
    merge_all(&e, MergeUrgency::All);
    assert_there(&e, [3, 4, 11, 12, 13, 17, 20]);
}

/// 两份拷贝随意各用一阵，再把那边的一些段文件拿过来。保证的正是这些：
/// - 分开之后这边写的，都在；分开之前写的，只要两边都没有删过，也都在；
/// - 读到的内容都对。
#[test]
fn mixing_copies_loses_only_what_one_of_them_deleted() {
    for seed in 0..400 {
        let mut r = Random(seed);
        let sim = Sim::new(seed);
        let e = open(&sim);
        fill(&e, 0..12);
        // 一半正常停下，两边接着写同一个文件。
        match r.chance(50) {
            true => e.close(true),
            false => drop(e.flush()),
        }
        drop(e);
        let other = sim.copy();
        // 同一个 id 两边都可能再写、再删：上层会在两边各补一份。
        let mut play = |sim: &Sim| {
            let e = open(sim);
            let (mut there, mut deleted) = (BTreeSet::new(), BTreeSet::new());
            for _ in 0..r.below(25) {
                let n = r.below(30);
                let has = e.lock().index.objects.contains_key(&oid(n));
                match r.below(10) {
                    0..5 if !has => {
                        fill(&e, [n]);
                        there.insert(n);
                    }
                    5..8 if has => {
                        e.delete(oid(n)).unwrap();
                        if !there.remove(&n) {
                            deleted.insert(n);
                        }
                    }
                    8 => drop(e.merge_step(3000, MergeUrgency::All)),
                    9 => drop(e.flush()),
                    _ => {}
                }
            }
            e.close(true);
            (there, deleted)
        };
        let (mine, gone) = play(&sim);
        let (_, gone_there) = play(&other);
        let names = sim.segments();
        for name in other.segments() {
            // 同名的是分开时正在写的那个：用这边的。
            if !names.contains(&name) && r.chance(70) {
                sim.write(&name, other.read(&name));
            }
        }
        let mut e = open(&sim);
        for _ in 0..2 {
            let shared = (0..12).filter(|n| !gone.contains(n) && !gone_there.contains(n));
            assert_there(&e, shared.chain(mine.iter().copied()));
            for n in 0..30 {
                match e.get(oid(n), false) {
                    Ok(d) => assert_eq!(d, content(n), "种子 {seed}：{n}"),
                    Err(why) => assert_eq!(why, StorageError::NotFound),
                }
            }
            merge_all(&e, MergeUrgency::All);
            e.close(true);
            e = open(&sim);
        }
    }
}

/// 停下的时候进程被杀掉、或者落盘出错，重新接入、再写、断电：没有哪一个段文件被说成坏了。
#[test]
fn a_stop_that_did_not_reach_the_disk_is_not_trusted() {
    for seed in 0..400 {
        for how in 0..6 {
            let sim = Sim::new(seed);
            let e = open(&sim);
            // 有的停下时写目录，有的只写结尾。
            match seed % 2 {
                0 => fill(&e, [1, 5]),
                _ => fill(&e, (0..5).map(|n| n * 7)),
            }
            let first: Vec<u64> = match seed % 2 {
                0 => vec![1, 5],
                _ => (0..5).map(|n| n * 7).collect(),
            };
            let sim = match how {
                0..4 => {
                    sim.cut_after(1 + how);
                    e.close(true);
                    sim.restarted()
                }
                _ => {
                    sim.fault_after(how - 2, Fault::Io);
                    e.close(true);
                    sim.no_fault();
                    sim
                }
            };
            drop(e);
            let e = open(&sim);
            assert_there(&e, first.iter().copied());
            let t = e.enqueue(oid(6), &content(6)).unwrap();
            sim.cut_after(1 + seed / 2 % 2);
            let _ = e.wait(t);
            drop(e);
            let e = open(&sim.power_cut(Unsynced::Mixed, seed));
            assert_there(&e, first);
            assert_gone(&e, [99]);
            let s = e.lock();
            let kept: Vec<_> = s
                .index
                .segments
                .values()
                .filter_map(|s| s.kept.as_ref())
                .collect();
            assert!(
                kept.is_empty() && s.index.unreadable.is_empty(),
                "种子 {seed}，{how}：{kept:?}"
            );
        }
    }
}

/// 进程被杀掉时写了、没有落盘的，接入时落盘又失败：缓存里读得到也不能说已经有了。
#[test]
fn what_could_not_be_synced_while_opening_is_not_said_to_be_there() {
    let big = Tuning {
        segment: 1 << 20,
        ..small()
    };
    let open = |sim: &Sim| Engine::open(sim.files(), LOCATION, big.clone(), true).unwrap();
    for damaged in [false, true] {
        let sim = Sim::new(1);
        let e = open(&sim);
        // 读不出来的是整块：和要看的不在一块里。
        fill(&e, [1, 9, 16, 23, 30]);
        let (name, at) = place(&e, 23);
        let t = e.enqueue(oid(5), &content(5)).unwrap();
        sim.cut_after(2);
        assert!(e.wait(t).is_err());
        drop(e);
        let sim = sim.restarted();
        if damaged {
            // 里面另有读不出来的：以前这时就不落盘了。
            sim.make_unreadable(&name, at.start + 70..at.start + 71);
        } else {
            // 接入时头两步是落盘。
            sim.fault_after(1, Fault::Io);
        }
        let e = open(&sim);
        sim.no_fault();
        let r = e.put(oid(5), &content(5));
        if !damaged {
            assert_eq!(r, Ok(()));
        }
        fill(&e, [6]);
        e.flush().unwrap();
        e.close(true);
        drop(e);
        let e = open(&sim.power_cut(Unsynced::Lost, 1));
        assert_there(&e, [1, 5, 6]);
    }
}

/// 同一个 id 有两次写下的（几份拷贝混在一起，或者说不准在不在的又写了一份）：删掉之后哪一份都不再出现。
/// 没有在用的另一条记录也是删掉了的内容：算进还占着的，彻底合并才去掉，之前不说没有。
#[test]
fn a_record_not_in_use_counts_as_held_and_as_residue() {
    let sim = Sim::new(1);
    let e = open(&sim);
    assert_eq!(e.residue(u64::MAX, || true), Residue::Empty);
    fill(&e, [1, 2]);
    assert_eq!(e.residue(u64::MAX, || true), Residue::None);
    assert_eq!(e.residue(u64::MAX, || false), Residue::Possible);
    assert_eq!(e.reclaimable(), 0);
    // 写到落盘才出错，再写一次：两条内容一样的记录，只有后一条在用。
    sim.fault_after(2, Fault::Io);
    assert!(e.put(oid(3), &content(3)).is_err());
    fill(&e, [3]);
    assert!(!e.lock().index.others.is_empty());
    assert!(e.reclaimable() >= content(3).len() as u64);
    assert_eq!(e.residue(u64::MAX, || true), Residue::Possible);
    let sum = merge_all(&e, MergeUrgency::Before(e.merge_point()));
    assert!(sum.done && sum.blocked.is_none(), "{sum:?}");
    assert_eq!(e.residue(u64::MAX, || true), Residue::None);
    assert_eq!(e.reclaimable(), 0);
    let holds = |n: u64| {
        let bytes = content(n);
        let all = sim.segments();
        let all = all.iter().map(|f| sim.read(f));
        all.map(|f| f.windows(bytes.len()).filter(|w| *w == bytes).count())
            .sum::<usize>()
    };
    assert_eq!(holds(3), 1);
    assert_there(&e, 1..4);
    e.close(true);
    assert_there(&open(&sim), 1..4);
}

#[test]
fn deleting_an_object_written_twice_deletes_both() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..12);
    e.close(true);
    let other = sim.copy();
    let e = open(&other);
    let shared = other.segments();
    fill(&e, 20..40);
    e.close(true);
    let e = open(&sim);
    fill(&e, [24, 25, 26, 31]);
    e.close(true);
    for n in other.segments().iter().filter(|n| !shared.contains(n)) {
        sim.write(n, other.read(n));
    }
    let e = open(&sim);
    for n in [24, 25, 26, 31] {
        assert_there(&e, [n]);
        e.delete(oid(n)).unwrap();
    }
    e.flush().unwrap();
    for _ in 0..2 {
        let e = open(&sim);
        assert_gone(&e, [24, 25, 26, 31]);
        merge_all(&e, MergeUrgency::All);
        e.close(true);
    }
}

/// 合并出来的短了一截，来源还在：接入几次都从来源里读。
#[test]
fn a_damaged_merged_file_never_replaces_its_source() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [3, 4, 5, 6]);
    let source = sim.segments()[0].clone();
    e.delete(oid(3)).unwrap();
    e.close(true);
    drop(e);
    let old = sim.read(&source);
    let e = open(&sim);
    merge_all(&e, MergeUrgency::All);
    let (merged, at) = place(&e, 6);
    let (_, five) = place(&e, 5);
    drop(e);
    let whole = sim.read(&merged);
    for short in [true, false] {
        let sim = sim.copy();
        sim.write(&source, old.clone());
        let mut m = whole.clone();
        match short {
            true => m.truncate(at.start as usize),
            // 目录坏了，从头读；内容坏了的那个用来源里的。
            false => {
                let len = m.len();
                m[len - 10] ^= 1;
                m[five.start as usize + 70] ^= 1;
            }
        }
        sim.write(&merged, m);
        for _ in 0..3 {
            let e = open(&sim);
            assert_there(&e, [4, 5, 6]);
            assert_gone(&e, [3]);
            e.close(true);
        }
    }
}

/// 合并出来的是有人刚拷进来的，还没有落盘：接入时先落盘，再删掉它的来源。
#[test]
fn a_merged_file_copied_in_by_hand_is_synced_before_its_source_goes() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..20);
    let (source, _) = place(&e, 3);
    e.delete(oid(3)).unwrap();
    e.close(true);
    let other = sim.copy();
    let e = open(&other);
    e.merge_step(u64::MAX, MergeUrgency::All).unwrap();
    let (merged, _) = place(&e, 4);
    assert!(merged != source && !other.segments().contains(&source));
    drop(e);
    // 这边另外接着写过，它不是最新的那个。
    let e = open(&sim);
    fill(&e, 20..40);
    e.close(true);
    drop(e);
    assert!(sim.segments().last() > Some(&merged));
    let f = sim.files().create(&merged).unwrap();
    super::files::write_all(&*f, &other.read(&merged), 0).unwrap();
    drop(open(&sim));
    assert!(!sim.segments().contains(&source));
    let e = open(&sim.power_cut(Unsynced::Lost, 1));
    assert_there(&e, (0..40).filter(|n| *n != 3));
    assert_gone(&e, [3]);
}

/// 合并到改名、删旧的前后进程被强行结束，接入的每一步又断电：改名、删除还只在缓存里时，不能照着它们再删别的。
#[test]
fn a_merge_cut_short_and_a_power_cut_while_opening_lose_nothing() {
    for kill in 6..13 {
        for (cut, seed) in (1..12).flat_map(|c| (0..16).map(move |s| (c, s))) {
            let sim = Sim::new(1);
            let e = open(&sim);
            // 说删掉了的那一条写在别的段文件里：旧的抄完就整个用不着了。
            fill(&e, 0..20);
            e.delete(oid(3)).unwrap();
            e.flush().unwrap();
            sim.cut_after(kill);
            let _ = e.merge_step(u64::MAX, MergeUrgency::All);
            drop(e);
            let sim = sim.restarted();
            sim.cut_after(cut);
            drop(Engine::open(sim.files(), LOCATION, small(), true));
            let e = open(&sim.power_cut(Unsynced::Mixed, kill << 16 | cut << 8 | seed));
            assert_there(&e, (0..20).filter(|n| *n != 3));
            assert_gone(&e, [3]);
        }
    }
}

/// 目录可能比一批大得多：写到一半断电，不当成坏了。
#[test]
fn a_directory_torn_by_a_power_cut_is_not_damage() {
    let tuning = Tuning {
        segment: 1 << 20,
        records: 1000,
        batch: 200,
        ..small()
    };
    for seed in 0..60 {
        let sim = Sim::new(seed);
        let e = Engine::open(sim.files(), LOCATION, tuning.clone(), true).unwrap();
        (0..120).for_each(|n| e.put(oid(n), &[n as u8; 60]).unwrap());
        sim.cut_after(2 + seed % 3);
        e.close(true);
        drop(e);
        let sim = sim.power_cut(Unsynced::Mixed, seed);
        let e = Engine::open(sim.files(), LOCATION, tuning.clone(), true).unwrap();
        (0..120).for_each(|n| assert_eq!(e.get(oid(n), false).unwrap(), [n as u8; 60]));
        assert_gone(&e, [999]);
        assert!(
            e.lock().index.segments.values().all(|s| s.kept.is_none()),
            "种子 {seed}"
        );
    }
}

/// 合并出来的整个用不着了、却删不掉：说到它的来源的删除记录还要写。合并到每一步都试，落盘删除记录的每一步
/// 都出错；没有等着写的了，断电之后就都不在。
#[test]
fn deletes_are_kept_while_a_file_that_should_be_gone_is_still_there() {
    let mut checked = 0;
    for (before, after) in (0..6).flat_map(|b| (0..6).map(move |a| (b, a))) {
        for fault in 1..5 {
            let sim = Sim::new(1);
            let e = open(&sim);
            fill(&e, [3, 4, 5, 6]);
            e.delete(oid(3)).unwrap();
            e.flush().unwrap();
            let steps = |n| {
                for _ in 0..n {
                    e.merge_step(1, MergeUrgency::All).unwrap();
                }
            };
            steps(before);
            // 抄过去了才删：记录说的是原来那个段文件。
            e.delete(oid(4)).unwrap();
            steps(after);
            for n in [5, 6] {
                e.delete(oid(n)).unwrap();
            }
            sim.fault_after(fault, Fault::Io);
            let _ = e.flush();
            let written = e.lock().index.deleted.is_empty();
            drop(e);
            let e = open(&sim.power_cut(Unsynced::Lost, 1));
            if written {
                checked += 1;
                assert_gone(&e, 3..7);
            }
        }
    }
    assert!(checked > 36, "{checked}");
}

/// 旧的一直删不掉，合并出来的又整个用不着了：它不先删，不然说它的删除记录也跟着丢，旧的里那些又出现。
#[test]
fn a_merged_file_stays_while_its_source_cannot_be_removed() {
    let mut checked = 0;
    for first in 1..40 {
        for second in 1..5 {
            let sim = Sim::new(1);
            let e = open(&sim);
            fill(&e, [3, 4, 5, 6]);
            e.delete(oid(3)).unwrap();
            e.flush().unwrap();
            let source = sim.segments()[0].clone();
            sim.fault_after(first, Fault::Io);
            let _ = e.merge_step(u64::MAX, MergeUrgency::All);
            sim.no_fault();
            if sim.segments().len() < 2 || !sim.segments().contains(&source) {
                continue;
            }
            for n in [4, 5, 6] {
                e.delete(oid(n)).unwrap();
            }
            sim.fault_after(second, Fault::Io);
            let _ = e.flush();
            sim.no_fault();
            if !e.lock().index.deleted.is_empty() || !sim.segments().contains(&source) {
                continue;
            }
            checked += 1;
            drop(e);
            assert_gone(&open(&sim), 3..7);
        }
    }
    assert!(checked > 0);
}

/// 来源一直还在用（里面有合并出来的没有的），合并出来的又接着合并了几次：说到中间那几个的删除记录还要留着，
/// 不然来源里同样的那些又出现。
#[test]
fn deletes_are_kept_while_the_first_source_of_a_chain_of_merges_is_there() {
    let tuning = Tuning {
        segment: 100_000,
        records: 1000,
        batch: 1 << 16,
        ..small()
    };
    let open = |sim: &Sim| Engine::open(sim.files(), LOCATION, tuning.clone(), true).unwrap();
    let sim = Sim::new(1);
    let e = open(&sim);
    (0..100).for_each(|n| e.put(oid(n), &[n as u8; 400]).unwrap());
    drop(e);
    let mut sim = sim.power_cut(Unsynced::Lost, 1);
    drop(open(&sim));
    // 那边删掉了大半再合并，只把合并出来的拿过来。
    let other = sim.copy();
    let e = open(&other);
    (0..60).for_each(|n| assert!(e.delete(oid(n)).is_ok()));
    merge_all(&e, MergeUrgency::Routine);
    let (merged, _) = place(&e, 99);
    drop(e);
    assert_ne!(merged, sim.segments()[0]);
    sim.write(&merged, other.read(&merged));
    let source = sim.segments()[0].clone();
    for gone in [60..85, 85..94, 94..98] {
        let e = open(&sim);
        gone.for_each(|n| assert!(e.delete(oid(n)).is_ok()));
        e.flush().unwrap();
        drop(e);
        // 写着删除记录的那个不再接着写，也可以合并。
        sim = sim.power_cut(Unsynced::Lost, 1);
        merge_all(&open(&sim), MergeUrgency::Routine);
    }
    assert!(sim.segments().contains(&source));
    let e = open(&sim);
    assert_gone(&e, 60..98);
    (0..60)
        .chain(98..100)
        .for_each(|n| assert_eq!(e.get(oid(n), false).unwrap(), [n as u8; 400]));
}

/// 同一个 object 的两次写下，在盘上按先一次、后一次、先一次的次序放着：接入几次、合并，都不会两条都删掉。
#[test]
fn an_object_written_twice_and_lying_in_three_files_is_never_deleted_by_opening() {
    let orders = [[1, 2, 1], [2, 1, 2], [1, 1, 2], [1, 2, 2], [1, 2, 3]];
    for (order, merge) in orders.into_iter().flat_map(|o| [(o, false), (o, true)]) {
        let mut sim = Sim::new(1);
        for (n, seq) in (1..).zip(order) {
            lay(
                &sim,
                segment_id(n),
                &[],
                &[Raw::Object(5, seq), Raw::Object(10 + n, 50 + n)],
            );
        }
        for _ in 0..3 {
            let e = open(&sim);
            assert_there(&e, [5, 11, 12, 13]);
            if merge {
                merge_all(&e, MergeUrgency::All);
                assert_there(&e, [5, 11, 12, 13]);
            }
            e.close(true);
            sim = sim.copy();
        }
        // 真的删掉时，每一条都删掉。
        let e = open(&sim);
        e.delete(oid(5)).unwrap();
        e.flush().unwrap();
        drop(e);
        assert_gone(&open(&sim), [5]);
    }
}

/// 盘上摆着的一种样子，接着怎么用。
#[derive(Debug)]
struct Laid {
    /// 三个段文件里各有什么：object 5 的哪一次写下（或者没有），和说到哪几次的删除记录。
    files: [(Option<u64>, [bool; 2]); 3],
    /// 写着由哪几个合并来：都不是合并来的；一个接一个；后面的写着前面全部；都写着同一个早就没有了的。
    sources: u64,
    /// 删除记录写的是哪个段文件：有那一条的；早就没有了的。
    target_gone: bool,
    /// 哪几个删不掉。
    held: u64,
    /// 每个里面另有一个一直在用的。
    others: bool,
    /// 第几次接入时删 object 5：前两次删不掉的还在，最后一次已经没有了。
    deleted_at: usize,
}

/// 每一种小的样子，`n` 是第几种。
fn laid(mut n: u64) -> Laid {
    let mut take = |k: u64| {
        let r = n % k;
        n /= k;
        r
    };
    let (others, target_gone) = (take(2) == 1, take(2) == 1);
    let deleted_at = [0, 1, 3][take(3) as usize];
    let (sources, held) = (take(4), take(8));
    let files = [(); 3].map(|()| {
        let object = take(3);
        let deletes = [take(2) == 1, take(2) == 1];
        (Some(object).filter(|o| *o > 0), deletes)
    });
    Laid {
        files,
        sources,
        target_gone,
        held,
        others,
        deleted_at,
    }
}

const LAID: u64 = 12 * 12 * 12 * 4 * 2 * 8 * 2 * 3;

/// 从这种样子起接入几次，中间合并、断电、删掉它。盘上有哪一次写下的没有删除记录说到，object 就一直在；都有，
/// 就一次也不出现；删掉它之后也是。最后没有白白留着的。
fn try_laid(laid: &Laid) -> Result<(), String> {
    let mut sim = Sim::new(1);
    let vanished = segment_id(1);
    let ids = [2, 3, 4].map(segment_id);
    // 说到这一次写下的删除记录，写的是哪个段文件。
    let target = |seq: u64| {
        let place = laid.files.iter().rposition(|f| f.0 == Some(seq));
        let place = place.filter(|_| !laid.target_gone);
        place.map_or(vanished, |i| ids[i])
    };
    // 每个段文件里的删除记录写的是哪几个。
    let mut targets: Vec<BTreeSet<SegmentId>> = Vec::new();
    for (i, (object, deletes)) in laid.files.iter().enumerate() {
        let sources = match laid.sources {
            1 => ids[i.saturating_sub(1)..i].to_vec(),
            2 => ids[..i].to_vec(),
            3 => vec![vanished],
            _ => Vec::new(),
        };
        let mut records: Vec<_> = object.iter().map(|seq| Raw::Object(5, *seq)).collect();
        targets.push(BTreeSet::new());
        for seq in (1..).zip(deletes).filter(|(_, d)| **d).map(|d| d.0) {
            records.push(Raw::Delete(5, seq, target(seq)));
            targets[i].insert(target(seq));
        }
        if laid.others {
            records.push(Raw::Object(10 + i as u64, 100 + i as u64));
        }
        lay(&sim, ids[i], &sources, &records);
    }
    let named = |seq: u64| laid.files.iter().any(|f| f.1[seq as usize - 1]);
    let mut there = laid.files.iter().filter_map(|f| f.0).any(|seq| !named(seq));
    // 规则本身，照字面算一遍：别的段文件里还有它说的那条。写着同一个段文件的几条一起算。
    let index = super::recover::load(&*sim.files(), LOCATION, &small(), false);
    let index = index.map_err(|e| e.to_string())?.index;
    let needs = index.needs();
    for (i, s) in index.segments.values().enumerate() {
        for t in &targets[i] {
            let about = |seq: u64| named(seq) && target(seq) == *t;
            let mut others = (0..3).filter(|j| *j != i);
            let want = others.any(|j| laid.files[j].0.is_some_and(about));
            if needs.keeps(s, t) != want {
                return Err(format!(
                    "第 {i} 个里写着 {t:?} 的删除记录，应当留着：{want}"
                ));
            }
        }
    }
    let names = sim.segments();
    let held = |i: &usize| laid.held >> i & 1 == 1;
    sim.cannot_remove((0..3).filter(held).map(|i| names[i].clone()));
    for round in 0..5 {
        let e = Engine::open(sim.files(), LOCATION, small(), true).map_err(|e| e.to_string())?;
        let check = |there: bool, when: &str| {
            let want = match there {
                true => Ok(content(5)),
                false => Err(StorageError::NotFound),
            };
            if e.get(oid(5), false) != want {
                return Err(format!("第 {round} 次接入{when}：应当在：{there}"));
            }
            for n in (10..13).filter(|_| laid.others) {
                if e.get(oid(n), false) != Ok(content(n)) {
                    return Err(format!("第 {round} 次接入{when}：没有了 {n}"));
                }
            }
            Ok(())
        };
        check(there, "")?;
        if round == laid.deleted_at {
            let _ = e.delete(oid(5));
            there = false;
            let _ = e.flush();
            if !e.lock().index.deleted.is_empty() {
                return Err("删除记录没有写下去".into());
            }
        }
        for _ in 0..3 {
            let _ = e.merge_step(1 << 20, MergeUrgency::All);
        }
        check(there, "合并后")?;
        // 删不掉的早就又删得掉了：除了正在写的，里面都有在用的。
        if round == 4
            && let Some(s) = (e.lock().index.segments.values()).find(|s| s.live == 0 && !s.active)
        {
            return Err(format!("里面没有在用的，还留着：{s:?}"));
        }
        if round % 2 == 0 {
            e.close(true);
        }
        drop(e);
        sim = sim.power_cut(Unsynced::Lost, 1);
        if round == 2 {
            sim.cannot_remove([]);
        }
    }
    Ok(())
}

/// 删除记录什么时候可以丢、有几条时用哪一条：三个段文件里各有什么，一种也不漏；另外几样（来源、删不删得掉
/// 等）换着配，只试六十四分之一，全部的见 [`every_small_arrangement`]。
#[test]
fn small_arrangements_of_records_keep_what_is_there_and_nothing_else() {
    in_parallel(0..LAID / 64, |n| arranged(n * 64 + (n * 37) % 64));
}

/// 全部三十三万种：
/// `cargo test --release -p filestore-core --lib -- --ignored every_small_arrangement`
#[test]
#[ignore]
fn every_small_arrangement() {
    in_parallel(0..LAID, arranged);
}

fn arranged(n: u64) -> Result<(), String> {
    let laid = laid(n);
    try_laid(&laid).map_err(|e| format!("{laid:?}：{e}"))
}

/// 接入时落盘失败、说不准在不在盘上的，合并抄着它的时候又写了一份；合并的结果放好之后断电。
#[test]
fn an_unsure_object_put_again_during_a_merge_survives_every_later_open() {
    let mut both = 0;
    for cut in 1..=12 {
        let sim = Sim::new(1);
        let e = open(&sim);
        fill(&e, [3, 4]);
        e.delete(oid(3)).unwrap();
        e.flush().unwrap();
        let t = e.enqueue(oid(5), &content(5)).unwrap();
        e.enqueue(oid(8), &content(8)).unwrap();
        // 写了，落盘之前被杀掉。
        sim.cut_after(2);
        assert!(e.wait(t).is_err());
        drop(e);
        let sim = sim.restarted();
        // 接入时头一步是落盘。
        sim.fault_after(1, Fault::Io);
        let e = open(&sim);
        sim.no_fault();
        assert!(e.lock().index.unsure.contains(&oid(5)));
        fill(&e, [6]);
        for _ in 0..9 {
            let m = e.merging.lock().unwrap();
            if m.as_ref().is_some_and(|m| m.copied_count() >= 2) {
                break;
            }
            drop(m);
            e.merge_step(1, MergeUrgency::All).unwrap();
        }
        assert!(e.merging.lock().unwrap().is_some());
        e.put(oid(5), &content(5)).unwrap();
        sim.cut_after(cut);
        let _ = e.merge_step(1 << 20, MergeUrgency::All);
        drop(e);
        let mut sim = sim.power_cut(Unsynced::Kept, 1);
        both += usize::from(sim.segments().len() > 2);
        for _ in 0..3 {
            let e = open(&sim);
            assert_there(&e, [4, 5, 6]);
            e.close(true);
            drop(e);
            sim = sim.copy();
        }
    }
    assert!(both > 0);
}

/// 同一个 object 有一份确实在盘上，另一份只在缓存里读得到：用在盘上的，不删它的段文件。
#[test]
fn a_record_surely_on_the_disk_is_used_before_one_that_may_not_be() {
    let sim = Sim::new(1);
    lay(&sim, segment_id(2), &[], &[Raw::Object(5, 1)]);
    lay(
        &sim,
        segment_id(3),
        &[],
        &[Raw::Object(10, 2), Raw::Object(5, 3)],
    );
    let name = sim.segments()[1].clone();
    let mut bytes = sim.read(&name);
    let last = UNIT + aligned(content(5).len() as u64);
    let end = bytes.len() - Directory::size_of(2) as usize;
    bytes.truncate(end);
    let from = end - last as usize;
    sim.write(&name, bytes[..from].to_vec());
    let file = sim.files().open(&name, true).unwrap();
    super::files::write_all(&*file, &bytes[from..], from as u64).unwrap();
    // 写了、没有落盘，接入时头一步的落盘又出错。
    let steps = sim.steps();
    sim.fault_after(1, Fault::Io);
    let e = open(&sim);
    assert!(sim.steps() > steps);
    sim.no_fault();
    assert_there(&e, [5, 10]);
    assert!(e.lock().index.knows(&oid(5)) && !e.lock().index.unsure.contains(&oid(5)));
    assert_eq!(e.put(oid(5), &content(5)), Err(StorageError::AlreadyExists));
    e.flush().unwrap();
    drop(e);
    assert_there(&open(&sim.power_cut(Unsynced::Lost, 1)), [5, 10]);
}

/// 没有在用的一条在两个段文件里，记着的那个删掉了、另一个删不掉：删 object 时照样说到它。
#[test]
fn another_record_is_still_deleted_after_one_of_its_two_files_went() {
    let sim = Sim::new(1);
    lay(&sim, segment_id(2), &[], &[Raw::Object(5, 1)]);
    lay(&sim, segment_id(3), &[], &[Raw::Object(5, 1)]);
    lay(&sim, segment_id(4), &[], &[Raw::Object(5, 2)]);
    let names = sim.segments();
    sim.cannot_remove([names[0].clone()]);
    let e = open(&sim);
    // 接入时用不着的那个已经删掉了。
    let _ = e.flush();
    assert_eq!(sim.segments(), [names[0].clone(), names[2].clone()]);
    e.delete(oid(5)).unwrap();
    let _ = e.flush();
    drop(e);
    assert!(sim.segments().contains(&names[0]));
    assert_gone(&open(&sim.power_cut(Unsynced::Lost, 1)), [5]);
}

/// 合并抄过去之后又写了一份，抄过去的那一条没有用：旧的删掉之后再删这个 object，也说到它。
#[test]
fn a_copy_replaced_during_the_merge_is_deleted_with_its_object() {
    let mut tried = 0;
    for seed in 0..40 {
        let sim = Sim::new(seed);
        let e = open(&sim);
        // 另外一个段文件一起合并，里面有一直在用的：新的不会整个用不着。
        fill(&e, [4, 6]);
        drop(e);
        let sim = sim.power_cut(Unsynced::Lost, seed);
        let e = open(&sim);
        fill(&e, [3]);
        e.delete(oid(3)).unwrap();
        e.delete(oid(6)).unwrap();
        let t = e.enqueue(oid(5), &content(5)).unwrap();
        e.enqueue(oid(8), &content(8)).unwrap();
        sim.cut_after(2);
        assert!(e.wait(t).is_err());
        drop(e);
        let sim = sim.restarted();
        sim.fault_after(1, Fault::Io);
        let e = open(&sim);
        sim.no_fault();
        // 落盘出错时有的写下去了，有的没有：要两个都还读得到的。
        if ![5, 8]
            .iter()
            .all(|n| e.lock().index.unsure.contains(&oid(*n)))
        {
            continue;
        }
        tried += 1;
        let old = place(&e, 5).0;
        assert_ne!(place(&e, 4).0, old);
        // object 4、说到 6 的删除记录、object 5。
        for _ in 0..3 {
            e.merge_step(1, MergeUrgency::All).unwrap();
        }
        let copied = |m: &Merging| m.copied_count();
        assert_eq!(e.merging.lock().unwrap().as_ref().map(copied), Some(3));
        e.put(oid(5), &content(5)).unwrap();
        // 另一条不抄了：新的里从这个来源抄来的，只有没有用的那一条。
        e.delete(oid(8)).unwrap();
        let new = place(&e, 5).0;
        e.merge_step(1, MergeUrgency::All).unwrap();
        assert!(e.merging.lock().unwrap().is_none());
        assert_eq!(place(&e, 5).0, new);
        assert!(!sim.segments().contains(&old));
        let holds = |s: &&Segment| s.live > 0 && !s.held.targets.is_empty();
        assert!(e.lock().index.segments.values().any(|s| holds(&s)));
        e.delete(oid(5)).unwrap();
        e.flush().unwrap();
        drop(e);
        let e = open(&sim.power_cut(Unsynced::Lost, 1));
        assert_there(&e, [4]);
        assert_gone(&e, [3, 5, 6, 8]);
    }
    assert!(tried > 0);
}

/// 最早的来源一直删不掉，合并出来的又合并了几次：说到中间那几个的删除记录还要留着。
#[test]
fn deletes_are_kept_through_merges_while_the_first_source_cannot_be_removed() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [3, 4, 5, 6, 8]);
    let first = sim.segments()[0].clone();
    sim.cannot_remove([first.clone()]);
    // 删不掉的那个每次都使合并说出错。
    let step = || {
        for _ in 0..2 {
            let _ = e.merge_step(1 << 20, MergeUrgency::All);
        }
    };
    e.delete(oid(3)).unwrap();
    step();
    fill(&e, [10, 11]);
    e.delete(oid(4)).unwrap();
    let _ = e.flush();
    e.delete(oid(10)).unwrap();
    step();
    e.delete(oid(5)).unwrap();
    step();
    e.delete(oid(6)).unwrap();
    step();
    e.close(true);
    assert!(sim.segments().contains(&first));
    let e = open(&sim);
    assert_gone(&e, [3, 4, 5, 6, 10]);
    assert_there(&e, [8, 11]);
}

/// 有认不出来的地方的段文件，不知道里面有哪些 object 记录：删除记录一条也不丢，坏了的地方过后又读得出来时，
/// 删掉的也不出现。
#[test]
fn deletes_are_kept_while_a_file_has_a_place_nobody_can_name() {
    let sim = Sim::new(1);
    let ids = [2, 3].map(segment_id);
    lay(&sim, ids[0], &[], &[Raw::Object(5, 1), Raw::Object(10, 2)]);
    let name = sim.segments()[0].clone();
    // 没有目录，从头读。
    let mut whole = sim.read(&name);
    whole.truncate(whole.len() - Directory::size_of(2) as usize);
    let mut damaged = whole.clone();
    damaged[UNIT as usize + 3] ^= 1;
    sim.write(&name, damaged);
    lay(&sim, ids[1], &[], &[Raw::Delete(5, 1, ids[0])]);
    for _ in 0..2 {
        let e = open(&sim);
        assert!(e.lock().index.segments.values().any(|s| s.kept.is_some()));
        assert_gone(&e, [5]);
        for _ in 0..3 {
            e.merge_step(1 << 20, MergeUrgency::All).unwrap();
        }
        e.close(true);
    }
    sim.write(&name, whole);
    let e = open(&sim);
    assert_there(&e, [10]);
    assert_gone(&e, [5]);
}

/// 两个都写着由同一个早就没有了的合并来，各有说到它的删除记录：不互相留着。
#[test]
fn files_that_list_the_same_source_that_is_gone_do_not_keep_each_other() {
    let sim = Sim::new(1);
    let gone = segment_id(1);
    lay(&sim, segment_id(2), &[gone], &[Raw::Delete(3, 7, gone)]);
    lay(&sim, segment_id(3), &[gone], &[Raw::Delete(4, 8, gone)]);
    let e = open(&sim);
    merge_all(&e, MergeUrgency::All);
    e.close(true);
    assert_eq!(sim.segments(), Vec::<String>::new());
}

/// 刚写进去的，要求从设备上读时每次都先从缓存里去掉。
#[test]
fn what_was_just_written_is_read_back_from_the_device() {
    let sim = Sim::new(1);
    let e = open(&sim);
    let mut all = Vec::new();
    for n in [3, 4, 5, 6] {
        fill(&e, [n]);
        let (_, at) = place(&e, n);
        let before = sim.skips().len();
        assert_eq!(e.get(oid(n), true).unwrap(), content(n));
        let skips = sim.skips();
        assert!(skips.len() > before, "{n}");
        assert!(skips[before].0 <= at.start && skips[before].1 >= at.end);
        all.push(n);
    }
    // 接着读已经去掉的，不再去掉一次。
    let before = sim.skips().len();
    for n in all {
        e.get(oid(n), true).unwrap();
    }
    assert_eq!(sim.skips().len(), before + 1);
}

/// 记录的开头坏了，内容是好的：照样给出，上层核对得过就能用。内容坏了的也给出，让上层认出这份坏了。
#[test]
fn a_damaged_head_is_not_a_temporary_error() {
    for (at_byte, right) in [(20, true), (70, false)] {
        let sim = Sim::new(1);
        let e = open(&sim);
        fill(&e, [1, 5]);
        e.close(true);
        let (name, at) = place(&e, 1);
        let mut b = sim.read(&name);
        b[at.start as usize + at_byte] ^= 1;
        sim.write(&name, b);
        let e = open(&sim);
        let got = e.get(oid(1), true).unwrap();
        assert_eq!(got == content(1), right);
        // 读着的时候文件短了：给出还在的，不说是读不出来。
        let (name, at) = place(&e, 5);
        let mut b = sim.read(&name);
        b.truncate(at.start as usize + 100);
        sim.write(&name, b);
        assert_eq!(e.get(oid(5), false).unwrap(), content(5)[..36]);
    }
}

/// 写一点就停一次：不会每次都多一份全部的目录；以前的目录算在能腾出来的里面。
#[test]
fn many_short_runs_do_not_fill_the_disk_with_directories() {
    let mut sim = Sim::new(1);
    let tuning = Tuning {
        segment: 1 << 20,
        records: 100_000,
        batch: 1 << 20,
        ..small()
    };
    let open = |sim: &Sim| Engine::open(sim.files(), LOCATION, tuning.clone(), true).unwrap();
    let mut before = 0;
    for n in 0..300u64 {
        let e = open(&sim);
        e.put(oid(n), &[n as u8; 100]).unwrap();
        e.close(true);
        sim = sim.copy();
        assert_eq!(sim.segments().len(), 1);
        let len = sim.read(&sim.segments()[0]).len();
        assert!(len > before);
        before = len;
    }
    let e = open(&sim);
    let sizes = |e: &Engine| {
        let s = e.lock();
        let all = s.index.segments.values();
        all.fold((0, 0), |(len, live), s| (len + s.len, live + s.live))
    };
    let (len, live) = sizes(&e);
    assert!(len < 3 * live, "{len} / {live}");
    // 除去一份目录，多出来的都算在里面。
    let extra = len - live - 300 * 48;
    assert!(
        e.lock().index.reclaimable() + 1000 > extra && extra > 1000,
        "{extra}，{}",
        e.lock().index.reclaimable()
    );
    e.delete(oid(0)).unwrap();
    merge_all(&e, MergeUrgency::All);
    let (len, live) = sizes(&e);
    assert!(len < live + 300 * 48 + 1000 && e.lock().index.reclaimable() < 200);
    (1..300).for_each(|n| assert_eq!(e.get(oid(n), false).unwrap(), [n as u8; 100]));
}

/// 删除记录写不下去时，再删就报错，不说删掉了；写得下去之后照常。
#[test]
fn a_delete_is_refused_while_deletes_cannot_be_written() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [1, 3, 5, 8]);
    e.delete(oid(1)).unwrap();
    sim.fault_after(1, Fault::Io);
    assert!(e.flush().is_err());
    sim.no_fault();
    assert!(matches!(e.delete(oid(3)), Err(StorageError::Transient(_))));
    assert_eq!(e.delete(oid(77)), Err(StorageError::NotFound));
    assert_there(&e, [3]);
    assert!(e.has_chores());
    e.flush().unwrap();
    e.delete(oid(3)).unwrap();
    e.flush().unwrap();
    let e = open(&sim.power_cut(Unsynced::Lost, 1));
    assert_gone(&e, [1, 3]);
    assert_there(&e, [5, 8]);
}

/// 拷过去的时候少了空的 `incoming/`：照样能合并。
#[test]
fn a_location_copied_without_its_empty_directories_can_merge() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), small());
    s.init(LOCATION).unwrap();
    (0..20).for_each(|n| s.put(oid(n), &content(n)).unwrap());
    s.close().unwrap();
    std::fs::remove_dir(dir.path().join("incoming")).unwrap();
    let s = store(dir.path(), small());
    s.claim(LOCATION).unwrap();
    (0..20).step_by(2).for_each(|n| s.delete(oid(n)).unwrap());
    let step = s.merge_step(u64::MAX, MergeUrgency::All).unwrap();
    assert!(step.copied > 0, "{step:?}");
    (1..20)
        .step_by(2)
        .for_each(|n| assert_eq!(s.get(oid(n)).unwrap(), content(n)));
}

/// 换成了别的存储位置的盘时，原来的段文件在那里找不到，不是删掉了：不说删除已经落盘，盘回来之后它们不会冒出来。
#[test]
fn files_missing_on_another_disk_are_not_taken_as_removed() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("mnt");
    let plug = Plug::new(&root);
    let s = store(&root, small());
    s.init(LOCATION).unwrap();
    (0..8).for_each(|n| s.put(oid(n), &content(n)).unwrap());
    plug.leave_bare();
    let o = store(&root, small());
    o.init(LocationId([9; 16])).unwrap();
    o.close().unwrap();
    (0..8).for_each(|n| s.delete(oid(n)).unwrap());
    assert!(s.settle_deletes().is_err());
    plug.put_back();
    s.settle_deletes().unwrap();
    s.close().unwrap();
    let s = store(&root, small());
    s.claim(LOCATION).unwrap();
    (0..8).for_each(|n| assert_eq!(s.get(oid(n)), Err(StorageError::NotFound)));
}

/// 删段文件的时候路径上是别的盘，落盘之前原来的盘回来了：那里不存在的不算删掉。
#[test]
fn files_removed_while_another_disk_was_there_are_not_forgotten() {
    struct Swapped {
        files: Arc<dyn Files>,
        away: Arc<AtomicBool>,
    }
    impl Files for Swapped {
        fn create(&self, name: &str) -> io::Result<Arc<dyn SegmentFile>> {
            self.files.create(name)
        }
        fn open(&self, name: &str, write: bool) -> io::Result<Arc<dyn SegmentFile>> {
            self.files.open(name, write)
        }
        fn list(&self) -> io::Result<Vec<String>> {
            self.files.list()
        }
        fn rename(&self, from: &str, to: &str) -> io::Result<()> {
            self.files.rename(from, to)
        }
        fn remove(&self, name: &str) -> io::Result<()> {
            match self.away.load(Ordering::Relaxed) {
                true => Err(io::ErrorKind::NotFound.into()),
                false => self.files.remove(name),
            }
        }
        fn is_gone(&self, name: &str) -> io::Result<bool> {
            Ok(self.away.load(Ordering::Relaxed) || self.files.is_gone(name)?)
        }
        fn is_passing(&self, e: &io::Error) -> bool {
            self.files.is_passing(e)
        }
        fn sync_dir(&self) -> io::Result<()> {
            self.away.store(false, Ordering::Relaxed);
            self.files.sync_dir()
        }
        fn free(&self) -> io::Result<u64> {
            self.files.free()
        }
    }
    let sim = Sim::new(1);
    let away = Arc::new(AtomicBool::new(false));
    let files = Swapped {
        files: sim.files(),
        away: away.clone(),
    };
    let e = Engine::open(Arc::new(files), LOCATION, small(), true).unwrap();
    fill(&e, 0..20);
    (0..20).for_each(|n| assert!(e.delete(oid(n)).is_ok()));
    away.store(true, Ordering::Relaxed);
    e.flush().unwrap();
    assert!(!away.load(Ordering::Relaxed));
    drop(e);
    assert_gone(&open(&sim.power_cut(Unsynced::Lost, 1)), 0..20);
}

/// 接入时有一次读不出来，过几步又断电（或者盘满了）：盘上什么也没有坏，再接入时每个段文件都读得懂。
#[test]
fn one_failed_read_and_a_power_cut_while_opening_spoil_nothing() {
    let mut spoiled = Vec::new();
    for read in 1..40 {
        for cut in 0..8 {
            for how in [Unsynced::Lost, Unsynced::Kept, Unsynced::Mixed] {
                let sim = Sim::new(1);
                let e = open(&sim);
                fill(&e, 0..12);
                (0..6).for_each(|n| assert!(e.delete(oid(n)).is_ok()));
                e.flush().unwrap();
                merge_all(&e, MergeUrgency::All);
                e.close(true);
                drop(e);
                let sim = sim.power_cut(Unsynced::Lost, 1);
                sim.fail_read(read);
                match cut {
                    0 => {
                        let used = sim
                            .segments()
                            .into_iter()
                            .map(|n| sim.read(&n).len() as u64);
                        sim.capacity(Some(used.sum::<u64>() + 100));
                    }
                    n => sim.cut_after(n),
                }
                drop(Engine::open(sim.files(), LOCATION, small(), true));
                let sim = sim.power_cut(how, read * 31 + cut);
                sim.capacity(None);
                let e = open(&sim);
                assert_there(&e, 6..12);
                if let Some(why) = e.lock().index.cause() {
                    spoiled.push((read, cut, how, why));
                }
            }
        }
    }
    assert!(spoiled.is_empty(), "{spoiled:?}");
}

/// 那里现在是别的盘、什么也不写地关掉：等着写的马上得到“不可用”，返回之后谁也不再动盘。
#[test]
fn closing_without_writing_leaves_nobody_writing() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..20);
    (0..20)
        .step_by(2)
        .for_each(|n| assert!(e.delete(oid(n)).is_ok()));
    let waiting = e.enqueue(oid(30), &content(30)).unwrap();
    e.close(false);
    let before = sim.steps();
    assert_eq!(e.wait(waiting), Err(StorageError::Unavailable));
    assert!(e.flush().is_err());
    assert!(e.merge_step(1 << 20, MergeUrgency::All).is_err());
    e.make_spare();
    e.stop_merging();
    e.close(true);
    assert_eq!(sim.steps(), before);
}

/// 几个线程一起写、合并、落盘删除记录的时候关掉，两种关法：返回之后谁也不再动盘，等着的都有结果，说写成了的
/// 接入之后都在。
#[test]
fn nobody_writes_after_close_returns() {
    in_parallel(0..400, |seed| {
        let sim = Sim::new(seed);
        let e = open(&sim);
        fill(&e, 0..8);
        let mut r = Random(seed);
        let (write, rest) = (seed % 2 == 0, Duration::from_micros(r.below(2000)));
        let (after, stored) = std::thread::scope(|s| {
            let e = &e;
            let writers: Vec<_> = (1..4)
                .map(|t| {
                    s.spawn(move || {
                        let ids = t * 100..t * 100 + 60;
                        ids.filter(|n| e.put(oid(*n), &content(*n)).is_ok())
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            s.spawn(move || {
                for n in 0..8 {
                    let _ = e.delete(oid(n));
                    let _ = e.flush();
                    let _ = e.merge_step(500, MergeUrgency::All);
                }
            });
            std::thread::sleep(rest);
            e.close(write);
            let after = sim.steps();
            let stored: Vec<_> = writers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect();
            (after, stored)
        });
        if sim.steps() != after {
            return Err(format!("关掉之后又动了盘（写完再关：{write}）"));
        }
        drop(e);
        assert_there(&open(&sim.power_cut(Unsynced::Lost, seed)), stored);
        Ok(())
    });
}

/// 合并完了，旧的段文件却删不掉：里面的旧内容还在盘上，不能说没有了。
#[test]
fn a_file_that_cannot_be_removed_may_still_hold_old_content() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..6);
    (0..3).for_each(|n| assert!(e.delete(oid(n)).is_ok()));
    e.flush().unwrap();
    sim.cannot_remove(sim.segments());
    for _ in 0..10 {
        let _ = e.merge_step(1 << 20, MergeUrgency::All);
    }
    {
        // 别的都做完了，只差删掉它。
        let index = &e.lock().index;
        let dead = index.segments.values().map(|s| index.dead_content(s));
        assert_eq!((dead.sum::<u64>(), index.gone.is_empty()), (0, false));
        assert!(!index.uncertain());
    }
    assert_eq!(e.residue(u64::MAX, || true), Residue::Possible);
    sim.cannot_remove([]);
    merge_all(&e, MergeUrgency::All);
    assert_eq!(e.residue(u64::MAX, || true), Residue::None);
}

/// 最后一批里的一个，接入时内容读不出来，算没有写完；这次又写了一份，再删掉。过后原来那一份又读得出来：也删掉
/// 了，不会冒出来。
#[test]
fn deleting_covers_a_record_that_looked_unfinished() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [3]);
    // 开头和末尾不在同一块里：末尾那一块读不出来时，仍然认得出是谁。
    let long = vec![7; 5000];
    e.put(oid(5), &long).unwrap();
    let name = place(&e, 5).0;
    let end = sim.read(&name).len() as u64;
    // 没有正常停下：接入时从头读，最后一批里的不完好算没有写完。
    drop(e);
    let sim = sim.restarted();
    sim.make_unreadable(&name, end - 100..end);
    let e = open(&sim);
    assert!(e.get(oid(5), false).is_err());
    e.put(oid(5), &long).unwrap();
    e.delete(oid(5)).unwrap();
    e.flush().unwrap();
    drop(e);
    let sim = sim.power_cut(Unsynced::Lost, 1);
    sim.heal();
    let e = open(&sim);
    assert_there(&e, [3]);
    assert_gone(&e, [5]);
}

/// Windows 上那样删文件：几处同时写、读、删、合并、收拾，谁也不因为别处正在删一个文件而出错。
#[test]
fn removing_and_reading_at_once_is_never_refused_for_good() {
    in_parallel(0..60, |seed| {
        let sim = Sim::new(seed);
        sim.linger();
        let e = open(&sim);
        fill(&e, 0..30);
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            let (e, done) = (&e, &done);
            let tend = s.spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    e.flush().map_err(|e| format!("收拾：{e}"))?;
                    e.make_spare();
                }
                Ok::<_, String>(())
            });
            let merge = s.spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    e.merge_step(1500, MergeUrgency::All)
                        .map_err(|e| format!("合并：{e}"))?;
                }
                Ok::<_, String>(())
            });
            let read = s.spawn(move || {
                let mut r = Random(seed);
                while !done.load(Ordering::Relaxed) {
                    let n = r.below(30) / 3 * 3;
                    if e.get(oid(n), false).as_ref() != Ok(&content(n)) {
                        return Err(format!("读 {n}：{:?}", e.get(oid(n), false)));
                    }
                }
                Ok(())
            });
            let mut wrote = Ok(());
            for round in 0..6 {
                for n in (0..30).filter(|n| n % 3 != 0) {
                    let r = match round % 2 {
                        0 => e.delete(oid(n)).map(drop),
                        _ => e.put(oid(n), &content(n)),
                    };
                    wrote = wrote.and(r.map_err(|e| format!("第 {round} 轮 {n}：{e}")));
                }
            }
            done.store(true, Ordering::Relaxed);
            let all = [tend.join(), merge.join(), read.join(), Ok(wrote)];
            all.into_iter().try_for_each(|r| r.expect("没有崩溃"))
        })
    });
}

/// 删了、别处还打开着的，名字还在：不说删除落了盘，也不说没有旧内容了；这时断电它又回来，里面删掉的也不会冒出来。
#[test]
fn a_file_somebody_still_reads_is_not_removed_yet() {
    for merge in [false, true] {
        let sim = Sim::new(1);
        sim.linger();
        let e = open(&sim);
        fill(&e, 0..8);
        let first = place(&e, 0).0;
        let reader = sim.files().open(&first, false).unwrap();
        (0..8).for_each(|n| assert!(e.delete(oid(n)).is_ok()));
        fill(&e, 20..30);
        for _ in 0..3 {
            e.flush().unwrap();
            if merge {
                e.merge_step(1 << 20, MergeUrgency::All).unwrap();
            }
        }
        assert!(sim.segments().contains(&first));
        assert_eq!(e.residue(u64::MAX, || true), Residue::Possible);
        // 一直这样就要说出来。
        for g in &mut e.lock().index.gone {
            g.busy = Instant::now().checked_sub(Duration::from_secs(61));
        }
        let told = e.flush().unwrap_err().to_string();
        assert!(
            told.contains(first.trim_start_matches("segment/")),
            "{told}"
        );
        for how in [Unsynced::Lost, Unsynced::Kept] {
            let e = open(&sim.power_cut(how, 1));
            assert_gone(&e, 0..8);
            assert_there(&e, 20..30);
        }
        // 关掉了：下一次收拾就没有了。
        drop(reader);
        merge_all(&e, MergeUrgency::All);
        assert!(!sim.segments().contains(&first));
        assert_eq!(e.residue(u64::MAX, || true), Residue::None);
    }
}

/// 别的程序打开着段文件、又不许别人删（杀毒、备份软件会这样）：读、写、合并照常，它放开之后旧的就删掉。
#[cfg(windows)]
#[test]
fn a_file_another_program_holds_is_removed_once_it_lets_go() {
    use std::os::windows::fs::OpenOptionsExt as _;
    // FILE_SHARE_READ | FILE_SHARE_WRITE，没有 FILE_SHARE_DELETE。
    const NO_DELETE: u32 = 1 | 2;
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), small());
    s.init(LOCATION).unwrap();
    (0..20).for_each(|n| s.put(oid(n), &content(n)).unwrap());
    let segments = || -> Vec<_> {
        let all = std::fs::read_dir(dir.path().join("segment")).unwrap();
        let all = all.map(|e| e.unwrap().path());
        all.filter(|p| p.extension().is_some_and(|e| e == "seg"))
            .collect()
    };
    let old = segments();
    let mut open = std::fs::OpenOptions::new();
    let open = open.read(true).share_mode(NO_DELETE);
    let held: Vec<_> = old.iter().map(|p| open.open(p).unwrap()).collect();
    (0..20).step_by(2).for_each(|n| s.delete(oid(n)).unwrap());
    let merge = || while !s.merge_step(u64::MAX, MergeUrgency::All).unwrap().done {};
    merge();
    s.settle_deletes().unwrap();
    assert!(old.iter().all(|p| p.exists()));
    assert_eq!(s.residue(u64::MAX), Residue::Possible);
    let odd = || (1..20).step_by(2);
    odd().for_each(|n| assert_eq!(s.get(oid(n)).unwrap(), content(n)));
    drop(held);
    merge();
    assert!(!old.iter().any(|p| p.exists()));
    assert_eq!(s.residue(u64::MAX), Residue::None);
    odd().for_each(|n| assert_eq!(s.get(oid(n)).unwrap(), content(n)));
}

/// 目录里有什么，一层层的，不管内容。
fn tree(dir: &Path) -> BTreeSet<std::path::PathBuf> {
    let mut out = BTreeSet::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let path = e.unwrap().path();
        if path.is_dir() {
            out.extend(tree(&path));
        }
        out.insert(path);
    }
    out
}

/// 盘没了，路径上只剩空的挂载点，或者换成了别的存储位置。写入在那之前就通过了检查（在别的一批后面等着）时
/// 也一样：什么也不建，不说写成了。这里设备号没有变，所以每次写入之前的检查看不出来。
#[test]
fn nothing_is_created_where_another_disk_is_mounted_now() {
    for (other, merging) in [(false, false), (false, true), (true, false), (true, true)] {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("mnt");
        let plug = Plug::new(&root);
        let s = store(&root, small());
        s.init(LOCATION).unwrap();
        if merging {
            (0..20).for_each(|n| s.put(oid(n), &content(n)).unwrap());
            (0..20).step_by(2).for_each(|n| s.delete(oid(n)).unwrap());
        }
        s.settle_deletes().unwrap();
        let files = disk(&root);
        plug.leave_bare();
        if other {
            let o = store(&root, small());
            o.init(LocationId([9; 16])).unwrap();
            o.close().unwrap();
        }
        let before = tree(&root);
        for name in ["segment/spare2", "incoming/x"] {
            assert!(files.create(name).is_err(), "别的盘 {other}：{name}");
        }
        let done = match merging {
            true => s.merge_step(u64::MAX, MergeUrgency::All).map(drop),
            false => s.put(oid(50), &content(50)),
        };
        assert!(done.is_err(), "别的盘 {other}，合并 {merging}：{done:?}");
        let kept = s.put_snapshot("fs-a.db", &mut &b"x"[..], 1);
        assert!(kept.is_err(), "别的盘 {other}：{kept:?}");
        assert_eq!(tree(&root), before, "别的盘 {other}，合并 {merging}");
        // 盘回来了：以前的都在，照常能写。
        plug.put_back();
        s.put(oid(51), &content(51)).unwrap();
        s.close().unwrap();
        let s = store(&root, small());
        s.claim(LOCATION).unwrap();
        assert_eq!(s.get(oid(51)).unwrap(), content(51));
        if merging {
            let odd = (0..20).skip(1).step_by(2);
            odd.for_each(|n| assert_eq!(s.get(oid(n)).unwrap(), content(n)));
        }
    }
}

/// 整块盘换回以前的拷贝，看到的就是那时候的；只拷回一个旧的段文件，在的都还在。
#[test]
fn old_copies_never_hide_what_is_there() {
    for seed in 0..60 {
        let mut r = Random(seed);
        let sim = Sim::new(seed);
        let e = open(&sim);
        fill(&e, 0..25);
        e.close(true);
        // 那份拷贝在别处也接着用过：同样的序号，不同的内容。那里删的是后来写的，这里的它不认识。
        let old = sim.copy();
        let e = open(&old);
        fill(&e, 40..60);
        (40..50).for_each(|n| drop(e.delete(oid(n))));
        merge_all(&e, MergeUrgency::All);
        e.close(true);
        assert_there(&open(&old.copy()), (0..25).chain(50..60));

        let e = open(&sim);
        let gone: Vec<u64> = (0..25).filter(|_| r.chance(50)).collect();
        for n in &gone {
            e.delete(oid(*n)).unwrap();
        }
        e.flush().unwrap();
        let back: Vec<u64> = gone.iter().copied().filter(|n| n % 2 == 0).collect();
        fill(&e, back.iter().copied());
        merge_all(&e, MergeUrgency::All);
        fill(&e, 64..68);
        e.close(true);
        let names = sim.segments();
        for name in old.segments() {
            if !names.contains(&name) && r.chance(60) {
                sim.write(&name, old.read(&name));
            }
        }
        let e = open(&sim);
        let live: Vec<u64> = (0..25)
            .filter(|n| !gone.contains(n) || back.contains(n))
            .chain(64..68)
            .collect();
        assert_there(&e, live.iter().copied());
        // 又出现的内容也是对的。
        for n in (0..60).filter(|n| !live.contains(n)) {
            if let Ok(d) = e.get(oid(n), false) {
                assert_eq!(d, content(n));
            }
        }
        merge_all(&e, MergeUrgency::All);
        assert_there(&e, live.iter().copied());
    }
}

#[test]
fn a_newer_format_is_refused_and_another_location_is_left_alone() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..10);
    e.close(true);
    // 别的存储位置的段文件混了进来：不用它的，也不动它。
    let other = Sim::new(2);
    let o = Engine::open(other.files(), LocationId([8; 16]), small(), true).unwrap();
    fill(&o, 50..55);
    o.close(true);
    let name = other.segments().remove(0);
    sim.write(&name, other.read(&name));
    let e = open(&sim);
    assert_gone(&e, 50..55);
    (0..5).for_each(|n| drop(e.delete(oid(n))));
    merge_all(&e, MergeUrgency::All);
    assert!(sim.segments().contains(&name));
    assert_there(&e, 5..10);
    e.close(true);

    let name = place(&e, 5).0;
    let mut bytes = sim.read(&name);
    bytes[8] = 2;
    let sum = sum16(&bytes[..48]);
    bytes[48..64].copy_from_slice(&sum);
    assert!(matches!(
        FileHead::decode(bytes[..64].try_into().unwrap()),
        super::format::FileHeadRead::Newer(2)
    ));
    sim.write(&name, bytes.clone());
    let names = sim.names();
    let Err(StorageError::NeedsAttention(why)) = Engine::open(sim.files(), LOCATION, small(), true)
    else {
        panic!("接入了更新的版本写的");
    };
    assert!(why.contains("更新程序") && why.contains(".seg"), "{why}");
    assert!(sim.names() == names && sim.read(&name) == bytes);
}

// ---- 整个驱动，在真的目录上 ----

/// 不经过驱动接口，直接用这个存储位置里的文件。
fn disk(dir: &Path) -> Arc<super::files::Disk> {
    let root = Root::open(dir.into(), LinkMode::Rename, Layout::Segments).unwrap();
    root.check_identity(false).unwrap();
    Arc::new(super::files::Disk(Arc::new(root)))
}

fn store(dir: &Path, tuning: Tuning) -> SegmentStore {
    let limits = Limits {
        min: 0,
        max: 1 << 20,
        preferred: 1 << 20,
    };
    SegmentStore::open(dir.to_path_buf(), limits, tuning).unwrap()
}

fn config(dir: &Path) -> Config {
    Config::new().with("path", dir.to_str().unwrap())
}

#[test]
fn the_driver_keeps_the_contract() {
    let d = tempfile::tempdir().unwrap();
    let config = config(d.path());
    let open = || -> Result<Arc<dyn ObjectStore>, StorageError> {
        Ok(Arc::from(SegmentDriver.open(&config)?))
    };
    let subject = Subject {
        open: &open,
        crash: None,
        claim: None,
        folder: None,
        stopped: &|| false,
        left: &Default::default(),
    };
    let mut out = Vec::new();
    let mut report = |n: &str, r: &contract::Outcome| out.push((n.to_string(), r.clone()));
    let good = contract::run(&subject, 3_000_000, &mut report);
    assert!(good && out.len() >= 12, "{out:#?}");
}

#[test]
fn the_driver_matches_the_reference_model() {
    use proptest::prelude::*;
    use proptest::test_runner::{Config as PConfig, TestRunner};
    let dir = tempfile::tempdir().unwrap();
    let case = std::cell::Cell::new(0);
    let mut runner = TestRunner::new(PConfig::with_cases(40));
    let actions = crate::testkit::object_store::actions_strategy();
    runner
        .run(&actions, |actions| {
            case.set(case.get() + 1);
            let sub = dir.path().join(case.get().to_string());
            std::fs::create_dir(&sub).unwrap();
            let s = store(&sub, small());
            s.init(LOCATION).unwrap();
            crate::testkit::object_store::run_actions(&s, &actions).map_err(TestCaseError::fail)
        })
        .unwrap();
}

/// 用另一种驱动打开时拒绝，说该用哪一种，什么也没有动；两边都是。
#[test]
fn each_of_the_two_drivers_refuses_the_other_ones_location() {
    let drivers = builtin_drivers();
    for (mine, other) in [(0, 1), (1, 0)] {
        let (mine, other) = (&drivers[mine], &drivers[other]);
        let dir = tempfile::tempdir().unwrap();
        let s = mine.open(&config(dir.path())).unwrap();
        s.init(LOCATION).unwrap();
        s.put(oid(3), &content(3)).unwrap();
        s.close().unwrap();
        let list = || -> BTreeSet<_> {
            let entries = std::fs::read_dir(dir.path()).unwrap();
            entries.map(|e| e.unwrap().file_name()).collect()
        };
        let before = list();
        let wrong = other.open(&config(dir.path())).unwrap();
        // 认得出是哪个存储位置，只是驱动不对。
        assert_eq!(wrong.identity(), Ok(Some(LOCATION)));
        let Err(StorageError::NeedsAttention(why)) = wrong.claim(LOCATION) else {
            panic!("接入了另一种驱动的");
        };
        let name = mine.info().name;
        assert!(why.contains(&format!("要用 {name}")), "{why}");
        assert!(wrong.get(oid(3)).is_err() && wrong.put(oid(4), b"x").is_err());
        assert!(wrong.init(LocationId([1; 16])).is_err());
        assert_eq!(list(), before);
        let again = mine.open(&config(dir.path())).unwrap();
        again.claim(LOCATION).unwrap();
        assert_eq!(again.get(oid(3)).unwrap(), content(3));
        again.close().unwrap();
        // 恢复时自己认出是哪一种。
        let (ro, in_use) = super::super::read_only(dir.path()).unwrap();
        assert!(!in_use);
        assert_eq!(ro.get(oid(3)).unwrap(), content(3));
        assert_eq!(ro.put(oid(4), b"x"), Err(StorageError::ReadOnly));
        assert_eq!(ro.delete(oid(3)), Err(StorageError::ReadOnly));
    }
}

/// 只读地看：没有正常停下的也读得出来，一个字节都不改；正被使用时也能看。
#[test]
fn looking_read_only_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), small());
    s.init(LOCATION).unwrap();
    for n in 0..20 {
        s.put(oid(n), &content(n)).unwrap();
    }
    s.put_snapshot("fs-a.db", &mut &b"snap"[..], 4).unwrap();
    let all = || -> BTreeMap<_, _> {
        let entries = std::fs::read_dir(dir.path().join("segment")).unwrap();
        let read = |e: std::fs::DirEntry| (e.path(), std::fs::read(e.path()).unwrap());
        entries.map(|e| read(e.unwrap())).collect()
    };
    let before = all();
    let (ro, in_use) = super::super::read_only(dir.path()).unwrap();
    assert!(in_use);
    for n in 0..20 {
        assert_eq!(ro.get(oid(n)).unwrap(), content(n));
    }
    assert_eq!(ro.get(oid(77)), Err(StorageError::NotFound));
    assert_eq!(ro.list_snapshots().unwrap(), ["fs-a.db"]);
    assert_eq!(
        ro.merge_step(1, MergeUrgency::All),
        Err(StorageError::ReadOnly)
    );
    drop(ro);
    assert_eq!(all(), before);
}

/// 标记没有了、段文件还在的目录：不当成新的，里面的不会混进来。
#[test]
fn segments_left_by_an_earlier_location_are_not_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), small());
    s.init(LOCATION).unwrap();
    s.put(oid(1), b"x").unwrap();
    s.close().unwrap();
    std::fs::remove_file(dir.path().join(".location")).unwrap();
    let s = store(dir.path(), small());
    let r = s.init(LocationId([1; 16]));
    assert!(matches!(r, Err(StorageError::NeedsAttention(_))), "{r:?}");
    assert!(!dir.path().join(".location").exists());
}

/// 没有新的写入，删除记录也会在一会儿之后落盘。
#[test]
fn a_delete_reaches_the_disk_without_further_writes() {
    let dir = tempfile::tempdir().unwrap();
    let tuning = Tuning {
        delete_delay: Duration::from_millis(20),
        ..small()
    };
    let s = store(dir.path(), tuning.clone());
    s.init(LOCATION).unwrap();
    s.put(oid(3), &content(3)).unwrap();
    s.put(oid(4), &content(4)).unwrap();
    s.delete(oid(3)).unwrap();
    let begun = Instant::now();
    loop {
        let files = disk(dir.path());
        let seen = Engine::open(files, LOCATION, tuning.clone(), false);
        if let Ok(e) = seen
            && e.get(oid(3), false) == Err(StorageError::NotFound)
        {
            assert_there(&e, [4]);
            break;
        }
        assert!(begun.elapsed() < Duration::from_secs(20), "一直没有落盘");
        std::thread::sleep(Duration::from_millis(10));
    }
    // 整个用不着了的马上就删。
    let segments = || {
        let entries = std::fs::read_dir(dir.path().join("segment")).unwrap();
        let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.filter(|n| n.ends_with(".seg")).count()
    };
    assert_eq!(segments(), 1);
}

/// 一边合并一边读、写、删：读到的总是对的，最后和各自记着的一样，重新接入也一样。
#[test]
fn reading_and_deleting_go_on_during_merges() {
    let dir = tempfile::tempdir().unwrap();
    let tuning = Tuning {
        segment: 60_000,
        records: 400,
        batch: 20_000,
        delete_delay: Duration::from_millis(5),
        ..small()
    };
    let s = store(dir.path(), tuning.clone());
    s.init(LOCATION).unwrap();
    let stop = AtomicBool::new(false);
    let merged = std::thread::scope(|scope| {
        let merging = scope.spawn(|| {
            let mut freed = 0;
            while !stop.load(Ordering::Relaxed) {
                let step = s.merge_step(10_000, MergeUrgency::All).unwrap();
                freed += step.freed;
            }
            freed
        });
        // 每个只动自己的 id；读的人什么都读。
        let working: Vec<_> = (0..4u64)
            .map(|t| {
                let s = &s;
                scope.spawn(move || {
                    let mut r = Random(t);
                    let mut there = BTreeSet::new();
                    for _ in 0..1500 {
                        let n = r.below(60) * 4 + t;
                        if r.chance(40) {
                            let got = s.get(oid(n));
                            match there.contains(&n) {
                                true => assert_eq!(got.unwrap(), content(n)),
                                false => assert_eq!(got, Err(StorageError::NotFound)),
                            }
                        } else if there.remove(&n) {
                            s.delete(oid(n)).unwrap();
                        } else {
                            s.put(oid(n), &content(n)).unwrap();
                            there.insert(n);
                        }
                    }
                    there
                })
            })
            .collect();
        let reading = scope.spawn(|| {
            let mut r = Random(99);
            let mut read = 0;
            while !stop.load(Ordering::Relaxed) {
                let n = r.below(240);
                match s.get(oid(n)) {
                    Ok(d) => {
                        assert_eq!(d, content(n));
                        read += 1;
                    }
                    Err(e) => assert_eq!(e, StorageError::NotFound),
                }
            }
            read
        });
        let there: Vec<_> = working.into_iter().map(|h| h.join()).collect();
        stop.store(true, Ordering::Relaxed);
        assert!(reading.join().unwrap() > 100);
        let freed = merging.join().unwrap();
        let there: BTreeSet<u64> = there.into_iter().flat_map(|t| t.unwrap()).collect();
        let check = |s: &SegmentStore| {
            for n in 0..240 {
                match there.contains(&n) {
                    true => assert_eq!(s.get(oid(n)).unwrap(), content(n)),
                    false => assert_eq!(s.get(oid(n)), Err(StorageError::NotFound)),
                }
            }
        };
        check(&s);
        s.close().unwrap();
        let s = store(dir.path(), tuning.clone());
        s.claim(LOCATION).unwrap();
        check(&s);
        freed
    });
    assert!(merged > 0);
}

#[test]
fn the_space_told_includes_what_a_merge_would_free() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path(), small());
    s.init(LOCATION).unwrap();
    s.put(oid(1), &[1; 1000]).unwrap();
    s.put(oid(2), &[2; 1000]).unwrap();
    assert_eq!(s.stat().unwrap().reclaimable, Some(0));
    s.delete(oid(1)).unwrap();
    let st = s.stat().unwrap();
    assert_eq!(st.reclaimable, Some(64 + 1024));
    assert!(st.free.is_some() && st.total.is_some() && st.filesystem.is_some());
    assert!(!s.drop_cache(oid(1)));
    assert_eq!(s.get_from_device(oid(2)).unwrap(), [2; 1000]);
}

/// 接入一百万个 object 要多久、多少内存。在临时目录里写约 180 MB，只在要量的时候跑：
/// `cargo test --release -p filestore-core --lib -- --ignored --nocapture opening_a_million`
#[test]
#[ignore]
fn opening_a_million_objects() {
    let memory = || {
        let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let line = s.lines().find_map(|l| l.strip_prefix("VmRSS:"));
        line.and_then(|l| l.trim().trim_end_matches(" kB").parse::<u64>().ok())
            .map_or(0, |k| k / 1024)
    };
    let dir = tempfile::tempdir().unwrap();
    let s = SegmentDriver.open(&config(dir.path())).unwrap();
    s.init(LOCATION).unwrap();
    s.close().unwrap();
    let files = disk(dir.path());
    let e = Engine::open(files.clone(), LOCATION, Tuning::default(), true).unwrap();
    let id = |n: u64| ObjectId(sum16(&n.to_le_bytes()));
    const COUNT: u64 = 1_000_000;
    let begun = Instant::now();
    for from in (0..COUNT).step_by(10_000) {
        let tickets: Vec<_> = (from..from + 10_000)
            .map(|n| e.enqueue(id(n), &n.to_le_bytes()).unwrap())
            .collect();
        tickets.into_iter().for_each(|t| e.wait(t).unwrap());
    }
    println!("写：{:.2?}", begun.elapsed());
    e.close(true);
    drop(e);
    let before = memory();
    let begun = Instant::now();
    let e = Engine::open(files.clone(), LOCATION, Tuning::default(), true).unwrap();
    println!(
        "接入（正常停下）：{:.2?}，内存多了 {} MiB（之前 {before} MiB）",
        begun.elapsed(),
        memory() - before
    );
    assert_eq!(e.lock().index.objects.len() as u64, COUNT);
    assert_eq!(e.get(id(77), false).unwrap(), 77u64.to_le_bytes());
    // 没有正常停下：再写一个就不算正常停下，从头读。
    e.put(ObjectId([1; 16]), b"x").unwrap();
    drop(e);
    let begun = Instant::now();
    let e = Engine::open(files, LOCATION, Tuning::default(), true).unwrap();
    println!("接入（没有正常停下，从头读）：{:.2?}", begun.elapsed());
    assert_eq!(e.lock().index.objects.len() as u64, COUNT + 1);
}

/// 数据层用的存储：每次操作内存里的和段文件里的都做一遍，读到的要一样；不时合并一步。
struct Both {
    memory: Arc<crate::storage::memory::MemoryStore>,
    real: SegmentStore,
    turn: std::sync::atomic::AtomicU64,
}

impl Both {
    fn merge(&self) {
        let turn = self.turn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let how = [
            MergeUrgency::All,
            MergeUrgency::Routine,
            MergeUrgency::LowSpace,
        ];
        self.real
            .merge_step(turn % 7 * 100, how[turn as usize % 3])
            .unwrap();
    }

    fn same<T: PartialEq + std::fmt::Debug>(
        &self,
        id: ObjectId,
        memory: Result<T, StorageError>,
        real: Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        assert_eq!(memory, real, "{id:?}");
        self.merge();
        real
    }
}

impl ObjectStore for Both {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        match self.memory.put(id, data) {
            // 吩咐它出的错，没有真的去写。
            Err(e) if e != StorageError::AlreadyExists => Err(e),
            r => self.same(id, r, self.real.put(id, data)),
        }
    }
    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.same(id, self.memory.get(id), self.real.get(id))
    }
    fn get_from_device(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        let real = self.real.get_from_device(id);
        self.same(id, self.memory.get_from_device(id), real)
    }
    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.same(id, self.memory.delete(id), self.real.delete(id))
    }
    fn stat(&self) -> Result<Stat, StorageError> {
        self.real.stat()
    }
    fn limits(&self) -> Limits {
        self.memory.limits()
    }
    fn capabilities(&self) -> Capabilities {
        self.real.capabilities()
    }
    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.memory.identity()
    }
    fn claim(&self, expected: LocationId) -> Result<(), StorageError> {
        self.memory.claim(expected)
    }
    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.memory.init(id)
    }
    fn close(&self) -> Result<(), StorageError> {
        self.real.close()
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// 数据层的随机操作（写、截断、整理、删除、回收、重启）跑在段文件驱动上，中间不停地合并。
    #[test]
    fn the_data_layer_matches_its_model_on_segments(
        actions in crate::testkit::data_layer::actions_strategy()
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let open = move |memory: &Arc<crate::storage::memory::MemoryStore>| {
            // 重启：上一个还开着，锁要先放开。
            LAST.with_borrow_mut(|last| {
                if let Some(old) = last.take().and_then(|l: std::sync::Weak<Both>| l.upgrade()) {
                    old.close().unwrap();
                }
                let limits = memory.limits();
                let real = SegmentStore::open(path.clone(), limits, small()).unwrap();
                match real.identity().unwrap() {
                    None => real.init(LOCATION).unwrap(),
                    Some(_) => real.claim(LOCATION).unwrap(),
                }
                let both = Arc::new(Both { memory: memory.clone(), real, turn: 0.into() });
                *last = Some(Arc::downgrade(&both));
                both as Arc<dyn ObjectStore>
            })
        };
        let r = crate::testkit::data_layer::run_actions_on(&actions, 97, Box::new(open));
        prop_assert!(r.is_ok(), "{}", r.unwrap_err());
    }
}

std::thread_local! {
    static LAST: std::cell::RefCell<Option<std::sync::Weak<Both>>> = const { std::cell::RefCell::new(None) };
}

/// 不大的一个段文件从头到尾都坏了：留着，说它读不懂，不当作没有写完的删掉。
#[test]
fn a_small_file_that_is_all_garbage_is_kept_and_named() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, [1, 5]);
    e.close(true);
    drop(e);
    let name = sim.segments()[0].clone();
    let garbage = vec![7; sim.read(&name).len()];
    sim.write(&name, garbage.clone());
    for _ in 0..2 {
        let e = open(&sim);
        let unreadable = e.lock().index.unreadable.clone();
        assert!(name.ends_with(&unreadable[0].name) && !unreadable[0].doubt);
        // 内容坏了，不是设备读不出来：再读也一样，由上层从别处补。
        assert_gone(&e, [1, 5]);
        fill(&e, [6]);
        e.close(true);
    }
    assert_eq!(sim.read(&name), garbage);
}

/// 给人看的列表：每种情形说得对，加起来和别处说的一样；坏了的、整个读不懂的都在里面。
#[test]
fn the_list_of_segments_says_how_each_one_is() {
    let sim = Sim::new(1);
    let e = open(&sim);
    fill(&e, 0..4);
    seal(&e);
    fill(&e, 4..8);
    let states = |e: &Engine| {
        e.segments()
            .into_iter()
            .map(|s| s.state)
            .collect::<Vec<_>>()
    };
    assert_eq!(states(&e), [SegmentState::Done, SegmentState::Writing]);
    let agree = |e: &Engine| {
        let all = e.segments();
        let s = e.lock();
        let mergeable = all.iter().filter(|s| s.state.why().is_none());
        assert_eq!(
            mergeable.map(|s| s.unused).sum::<u64>(),
            s.index.reclaimable()
        );
        assert_eq!(
            all.iter().map(|s| s.objects).sum::<u64>(),
            s.index.objects.len() as u64
        );
        for s in &all {
            assert!(s.live + s.unused <= s.len.unwrap_or(0), "{s:?}");
        }
    };
    agree(&e);

    for n in [0, 2, 3] {
        e.delete(oid(n)).unwrap();
    }
    assert_eq!(states(&e), [SegmentState::Due, SegmentState::Writing]);
    assert_eq!(e.segments()[0].objects, 1);
    agree(&e);
    e.merge_step(1, MergeUrgency::All).unwrap();
    if e.merging.lock().unwrap().is_some() {
        assert_eq!(states(&e)[0], SegmentState::Merging);
    }
    merge_all(&e, MergeUrgency::All);
    agree(&e);
    assert_eq!(e.merge_space().damaged, 0);
    seal(&e);
    e.close(true);
    drop(e);

    let names = sim.segments();
    sim.make_unreadable(&names[0], WHOLE);
    let e = open(&sim);
    let all = e.segments();
    let bad = all.last().unwrap();
    assert!(
        names[0].ends_with(&bad.name) && bad.len.is_none(),
        "{bad:?}"
    );
    assert!(matches!(&bad.state, SegmentState::Unreadable(why) if !why.is_empty()));
    assert_eq!(e.merge_space().damaged, 1);
    agree(&e);
}
