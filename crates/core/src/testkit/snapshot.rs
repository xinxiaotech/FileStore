//! 元数据库快照：取、放、核对、清理、恢复。

use std::sync::{Arc, Mutex};

use crate::clock::SystemClock;
use crate::data::{DataLayer, Options};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, Locations, ObservedState};
use crate::snapshot::{self, SnapshotName, Source};
use crate::storage::memory::{Control, MemoryStore, Op};
use crate::storage::{LocationId, ObjectStore, StorageError};

struct View(Mutex<Vec<LocationInfo>>);

impl Locations for View {
    fn locations(&self) -> Vec<LocationInfo> {
        self.0.lock().unwrap().clone()
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    db: std::path::PathBuf,
    meta: Arc<Meta>,
    layer: DataLayer,
    view: Arc<View>,
    stores: Vec<Arc<MemoryStore>>,
    controls: Vec<Control>,
}

fn lid(i: usize) -> LocationId {
    LocationId([i as u8 + 1; 16])
}

/// 一个放在临时目录里的元数据库，`n` 个内存存储位置（名字 l0、l1……），都启用、在线、不保留空间。
fn rig(n: usize) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let meta = Arc::new(Meta::open(&db).unwrap());
    meta.init(16, 0).unwrap();
    let mut stores = Vec::new();
    let mut controls = Vec::new();
    let mut infos = Vec::new();
    for i in 0..n {
        let (s, c) = MemoryStore::standalone(None);
        stores.push(Arc::new(s));
        controls.push(c);
        infos.push(LocationInfo::new(lid(i), &format!("l{i}")));
    }
    super::record_locations(&meta, infos.iter().map(|l| (l.id, l.name.as_str())));
    let view = Arc::new(View(Mutex::new(infos)));
    let layer = DataLayer::new(
        meta.clone(),
        stores
            .iter()
            .enumerate()
            .map(|(i, s)| (lid(i), s.clone() as Arc<dyn ObjectStore>))
            .collect(),
        Arc::new(SystemClock),
        Options::default(),
    )
    .unwrap()
    .with_locations(view.clone());
    Rig {
        _dir: dir,
        db,
        meta,
        layer,
        view,
        stores,
        controls,
    }
}

/// 改一点东西：没有改动时不会再放一份快照。
fn change(r: &Rig) {
    let n = crate::util::hex(&crate::util::random16());
    r.meta.put_param("test", Some(&n)).unwrap();
}

/// 不给主密钥地恢复，错误写成文字。
fn recover(
    sources: &[Source],
    fs_id: Option<&str>,
    pick: Option<&str>,
    target: &std::path::Path,
) -> Result<snapshot::Recovered, String> {
    snapshot::recover(sources, fs_id, pick, target, &Default::default()).map_err(String::from)
}

fn take(r: &Rig) -> Result<snapshot::SnapshotReport, crate::data::DataError> {
    snapshot::take(&r.layer, &mut |_, _| true)
}

fn ours(c: &Control) -> Vec<SnapshotName> {
    c.snapshot_names()
        .iter()
        .filter_map(|n| SnapshotName::parse(n))
        .collect()
}

#[test]
fn names_carry_the_file_system_the_time_the_size_and_the_checksum() {
    let n = SnapshotName {
        fs_id: "0123456789abcdef0123456789abcdef".into(),
        seq: 42,
        at_ms: 1_797_934_500_123,
        size: 4096,
        crc: 0xdead_beef,
        form: snapshot::Form::Compressed,
    };
    let s = n.format();
    assert_eq!(
        s,
        "fs-0123456789abcdef0123456789abcdef-00000042-20261222T101500123Z-4096-deadbeef.db.zst"
    );
    assert_eq!(SnapshotName::parse(&s), Some(n.clone()));
    // 加密的也认得出，互相不混。
    let name = format!("{s}.enc");
    let m = SnapshotName {
        form: snapshot::Form::Encrypted,
        ..n
    };
    assert_eq!((m.format(), SnapshotName::parse(&name)), (name, Some(m)));
    for bad in [
        "fs-0123-1-20261222T101500123Z-4096-deadbeef.db.zst",
        "fs-0123456789abcdef0123456789abcdef-1-20261322T101500123Z-4096-deadbeef.db.zst",
        "fs-0123456789abcdef0123456789abcdef-1-20261222T101500123Z--deadbeef.db.zst",
        "fs-0123456789abcdef0123456789abcdef-1-20261222T101500123Z-4096-deadbeef.db",
        "fs-0123456789abcdef0123456789abcdef-x1-20261222T101500123Z-4096-deadbeef.db.zst",
        "notes.txt",
    ] {
        assert_eq!(SnapshotName::parse(bad), None, "{bad}");
    }
    assert_eq!(snapshot::format_time(0), "19700101T000000000Z");
}

#[test]
fn a_snapshot_goes_to_every_location_that_takes_new_data_and_reads_back_as_the_database() {
    let r = rig(7);
    {
        let mut v = r.view.0.lock().unwrap();
        v[6].desired = DesiredState::Pending;
        v[1].desired = DesiredState::ReadOnly;
        v[2].desired = DesiredState::Drained;
        v[3].observed = ObservedState::Offline;
        // 放下快照之后会不高于保留空间。
        v[4].free = Some(1000);
        v[4].reserve = 900;
    }
    let rep = take(&r).unwrap();
    assert_eq!(rep.written, vec!["l0".to_string(), "l5".to_string()]);
    let skipped: Vec<&str> = rep.skipped.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(skipped, ["l1", "l2", "l3", "l4", "l6"]);
    assert!(rep.failed.is_empty());
    assert!(rep.skipped[3].1.contains("保留空间"), "{:?}", rep.skipped);
    for (i, c) in r.controls.iter().enumerate() {
        let n = c.snapshot_names();
        assert_eq!(n.len(), usize::from(i == 0 || i == 5), "l{i}: {n:?}");
    }
    let name = SnapshotName::parse(&rep.name).unwrap();
    assert_eq!(name.fs_id, r.meta.fs_id().unwrap());
    assert_eq!(name.size, rep.size);
    // 取回来是一个完整的、同一个文件系统的元数据库。
    let target = r.db.with_file_name("back.db");
    let got = recover(
        &[Source {
            label: "l0".into(),
            store: r.stores[0].clone(),
        }],
        None,
        None,
        &target,
    )
    .unwrap();
    assert_eq!(got.name, name);
    let back = Meta::open(&target).unwrap();
    assert_eq!(back.fs_id().unwrap(), r.meta.fs_id().unwrap());
    assert_eq!(back.tile_size().unwrap(), Some(16));
    // 结果记下了，下一次从这次算起。
    let (last, ok) = snapshot::last(&r.meta).unwrap();
    let last = last.unwrap();
    assert_eq!(last.written, rep.written);
    assert_eq!(last.skipped, rep.skipped);
    assert_eq!(ok, Some(rep.at_ms));
    assert_eq!(
        snapshot::next_at(&r.meta).unwrap(),
        Some(rep.at_ms + snapshot::BUILTIN_EVERY.ms().unwrap())
    );
}

#[test]
fn old_snapshots_are_pruned_only_after_a_new_good_one_and_never_a_newer_one() {
    let r = rig(2);
    snapshot::set_keep(&r.meta, Some(3)).unwrap();
    crate::snapshot::raise_seq(&r.meta, 10).unwrap();
    let fs_id = r.meta.fs_id().unwrap();
    let stamp = |seq: u64, at_ms: u64| {
        SnapshotName {
            fs_id: fs_id.clone(),
            seq,
            at_ms,
            size: 1,
            crc: 0,
            form: snapshot::Form::Compressed,
        }
        .format()
    };
    // l0 上已有 4 份更早的（其中一份时间比现在还晚：时钟曾经拨快过，照序号它是最旧的），两份序号
    // 更大的（取自恢复之前），一份别的文件系统的，和一个读不懂名字的文件。
    let future = 4_000_000_000_000;
    for (seq, at) in [
        (1, future),
        (2, 1_000),
        (3, 2_000),
        (4, 3_000),
        (90, 5_000),
        (91, 1),
    ] {
        r.controls[0].overwrite_snapshot(&stamp(seq, at), vec![0]);
    }
    let other = SnapshotName {
        fs_id: "ffffffffffffffffffffffffffffffff".into(),
        seq: 1,
        at_ms: 1,
        size: 1,
        crc: 0,
        form: snapshot::Form::Compressed,
    }
    .format();
    r.controls[0].overwrite_snapshot(&other, vec![0]);
    r.controls[0].overwrite_snapshot("keep-me.txt", vec![0]);
    // l1 写不进去：它上面的旧快照不动。
    for seq in [1, 2, 3, 4] {
        r.controls[1].overwrite_snapshot(&stamp(seq, 1_000), vec![0]);
    }
    r.controls[1].fail_next(Op::PutSnapshot, StorageError::NoSpace, 1);
    let rep = take(&r).unwrap();
    assert_eq!(SnapshotName::parse(&rep.name).unwrap().seq, 11);
    assert_eq!(rep.written, ["l0"]);
    assert_eq!(rep.failed.len(), 1);
    assert_eq!(rep.pruned, 2);
    assert_eq!(rep.newer, [("l0".to_string(), 2)]);
    assert!(rep.message().contains("序号更大"), "{}", rep.message());
    let mut left = r.controls[0].snapshot_names();
    left.sort();
    let mut want = vec![
        rep.name.clone(),
        stamp(3, 2_000),
        stamp(4, 3_000),
        stamp(90, 5_000),
        stamp(91, 1),
        other,
        "keep-me.txt".to_string(),
    ];
    want.sort();
    assert_eq!(left, want);
    assert_eq!(r.controls[1].snapshot_names().len(), 4);
    // 只留 1 份：只剩刚放的这一份，和序号更大的。
    snapshot::set_keep(&r.meta, Some(1)).unwrap();
    change(&r);
    let rep = take(&r).unwrap();
    let mut seqs: Vec<u64> = ours(&r.controls[0])
        .into_iter()
        .filter(|n| n.fs_id == fs_id)
        .map(|n| n.seq)
        .collect();
    seqs.sort();
    assert_eq!(seqs, [12, 90, 91]);
    // 这一次 l1 写成了，它上面也只剩新的一份。
    assert_eq!(
        r.controls[1].snapshot_names(),
        std::slice::from_ref(&rep.name)
    );
    let (last, _) = snapshot::last(&r.meta).unwrap();
    assert_eq!(last.unwrap().newer, rep.newer);
}

/// 同一份内容，但取的时候是第 `seq` 份、时间是 `at_ms`（里面和名字里都是）：名字和内容。
fn as_taken(name: &str, bytes: &[u8], seq: u64, at_ms: u64) -> (SnapshotName, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("x.db");
    std::fs::write(&db, zstd::decode_all(bytes).unwrap()).unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    let mode: String = c
        .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    for (k, v) in [("snapshot_seq", seq), ("snapshot_taken", at_ms)] {
        c.execute(
            "UPDATE param SET value=?2 WHERE key=?1",
            [k, &v.to_string()],
        )
        .unwrap();
    }
    drop(c);
    let bytes = zstd::encode_all(&*std::fs::read(&db).unwrap(), 3).unwrap();
    let name = SnapshotName {
        seq,
        at_ms,
        size: bytes.len() as u64,
        crc: crc32fast::hash(&bytes),
        ..SnapshotName::parse(name).unwrap()
    };
    (name, bytes)
}

/// 时钟曾经拨快过：记下的“最近一次成功”在将来，也不挡住之后的快照；恢复时不悄悄选将来的那份，请用户
/// 指定；恢复出的元数据库接着找到的最大序号往下排。
#[test]
fn a_clock_that_was_ahead_neither_stops_snapshots_nor_wins_at_recovery() {
    let r = rig(1);
    let rep = take(&r).unwrap();
    let early = SnapshotName::parse(&rep.name).unwrap();
    let bytes = {
        let mut v = Vec::new();
        r.stores[0].get_snapshot(&rep.name, &mut v).unwrap();
        v
    };
    r.stores[0].delete_snapshot(&rep.name).unwrap();
    let ahead = early.at_ms + 400 * 24 * 3600 * 1000;
    let (early, bytes) = as_taken(&rep.name, &bytes, early.seq, ahead);
    r.controls[0].overwrite_snapshot(&early.format(), bytes);
    r.meta
        .put_param("snapshot_last_ok", Some(&early.at_ms.to_string()))
        .unwrap();
    assert_eq!(snapshot::next_at(&r.meta).unwrap(), Some(0));
    let newest = take(&r).unwrap();
    assert!(snapshot::next_at(&r.meta).unwrap().unwrap() < early.at_ms);
    // 序号更大的一份坏了：跳过它，但之后的序号仍然比它大。
    let mut broken = SnapshotName::parse(&newest.name).unwrap();
    broken.seq = 70;
    r.controls[0].overwrite_snapshot(&broken.format(), vec![1]);
    let from = || {
        [Source {
            label: "l0".into(),
            store: r.stores[0].clone(),
        }]
    };
    let target = r.db.with_file_name("back.db");
    let e = recover(&from(), None, None, &target).unwrap_err();
    assert!(e.contains(&early.format()) && e.contains("比现在晚"), "{e}");
    let got = recover(&from(), None, Some(&newest.name), &target).unwrap();
    assert_eq!(got.name.format(), newest.name);
    let back = Meta::open(&target).unwrap();
    assert_eq!(back.get_param("snapshot_seq").unwrap().unwrap(), "70");
    // 指定一份：就用它。
    let target = r.db.with_file_name("picked.db");
    let got = recover(&from(), None, Some(&early.format()), &target).unwrap();
    assert_eq!(got.name, early);
    let e = recover(&from(), None, Some("nope"), &r.db.with_file_name("x.db"));
    assert!(e.unwrap_err().contains("--list"));
}

/// 从旧的快照恢复过，之前的快照序号更大、之后取的时间更晚：两段历史分不出要哪一段，什么也没写就停下，
/// 列出两边的，让用户指定。时间看着在将来也一样：可能是这台机器的时钟慢了。
#[test]
fn two_histories_are_not_chosen_between_without_the_user() {
    let r = rig(2);
    let first = take(&r).unwrap();
    let bytes = |name: &str| {
        let mut v = Vec::new();
        r.stores[0].get_snapshot(name, &mut v).unwrap();
        v
    };
    let good = bytes(&first.name);
    let now = first.at_ms;
    for c in &r.controls {
        for n in c.snapshot_names() {
            r.stores[0].delete_snapshot(&n).ok();
            r.stores[1].delete_snapshot(&n).ok();
        }
    }
    let contents = std::cell::RefCell::new(std::collections::HashMap::new());
    let name = |seq: u64, at_ms: u64| {
        let (n, bytes) = as_taken(&first.name, &good, seq, at_ms);
        contents.borrow_mut().insert(n.format(), bytes);
        n.format()
    };
    let content = |n: &String| contents.borrow()[n].clone();
    let sources = || -> Vec<Source> {
        (0..2)
            .map(|i| Source {
                label: format!("disk{i}"),
                store: r.stores[i].clone(),
            })
            .collect()
    };
    for ahead in [0, 5 * 3600 * 1000] {
        // 共同的一份 3；丢掉的那一段 4、9；恢复之后取的 4、5。
        let at = |back: u64| now + ahead - back * 60_000;
        let (common, lost, now_used) = (
            name(3, at(100)),
            [name(4, at(90)), name(9, at(50))],
            [name(4, at(20)), name(5, at(10))],
        );
        r.controls[0].overwrite_snapshot(&common, content(&common));
        for n in &lost {
            r.controls[0].overwrite_snapshot(n, content(n));
        }
        for n in &now_used {
            r.controls[1].overwrite_snapshot(n, content(n));
        }
        let target = r.db.with_file_name(format!("back{ahead}.db"));
        let before = std::fs::read_dir(target.parent().unwrap()).unwrap().count();
        let e = recover(&sources(), None, None, &target).unwrap_err();
        for n in lost.iter().chain(&now_used).chain([&common]) {
            assert!(e.contains(n.as_str()), "{n} 没有列出：{e}");
        }
        assert!(e.contains("--snapshot") && e.contains("第 9 份"), "{e}");
        assert!(e.contains("disk0") && e.contains("disk1"), "{e}");
        let after = std::fs::read_dir(target.parent().unwrap()).unwrap().count();
        assert_eq!(after, before, "什么也不该写");
        // 最新的一份坏了，跳过它之后是两段：照样停下，说明坏了的是哪一份。
        let broken = name(10, at(5));
        r.controls[0].overwrite_snapshot(&broken, vec![1]);
        let e = recover(&sources(), None, None, &target).unwrap_err();
        assert!(e.contains("不能用的") && e.contains("校验和"), "{e}");
        let after = std::fs::read_dir(target.parent().unwrap()).unwrap().count();
        assert_eq!(after, before, "临时文件也收掉");
        r.stores[0].delete_snapshot(&broken).unwrap();
        // 只给出一段历史所在的，或者指定了一份：照办。
        for (n, from) in [(&now_used[1], 1..2), (&lost[1], 0..1)] {
            let one: Vec<Source> = sources().drain(from).collect();
            let target = r.db.with_file_name(format!("one-{n}"));
            assert_eq!(
                recover(&one, None, None, &target).unwrap().name.format(),
                **n
            );
        }
        let got = recover(&sources(), None, Some(&now_used[1]), &target).unwrap();
        assert_eq!(got.name.format(), now_used[1]);
        for i in 0..2 {
            for n in r.controls[i].snapshot_names() {
                r.stores[i].delete_snapshot(&n).unwrap();
            }
        }
    }
}

#[test]
fn a_snapshot_that_reads_back_wrong_is_removed_and_counts_as_not_placed() {
    let r = rig(2);
    r.controls[0].fail_next(
        Op::GetSnapshot,
        StorageError::Transient("读不出来".into()),
        1,
    );
    r.controls[1].set_offline(true);
    let err = take(&r).unwrap_err().to_string();
    assert!(err.contains("一份也没有放成"), "{err}");
    assert!(r.controls[0].snapshot_names().is_empty());
    let (last, ok) = snapshot::last(&r.meta).unwrap();
    let last = last.unwrap();
    assert!(!last.ok());
    assert_eq!(last.failed.len(), 2, "{last:?}");
    assert_eq!(ok, None);
    // 从来没成功过：一份也没放成之后，过一小时再试。
    assert_eq!(
        snapshot::next_at(&r.meta).unwrap(),
        Some(last.at_ms + snapshot::RETRY_MS)
    );
}

#[test]
fn the_schedule_follows_the_setting_and_off_turns_it_off() {
    let r = rig(1);
    assert_eq!(snapshot::next_at(&r.meta).unwrap(), Some(0));
    snapshot::set_every(&r.meta, Some(snapshot::Every::parse("2d").unwrap())).unwrap();
    let rep = take(&r).unwrap();
    assert_eq!(
        snapshot::next_at(&r.meta).unwrap(),
        Some(rep.at_ms + 2 * 24 * 3600 * 1000)
    );
    snapshot::set_every(&r.meta, Some(snapshot::Every::Off)).unwrap();
    assert_eq!(snapshot::next_at(&r.meta).unwrap(), None);
    assert!(snapshot::Every::parse("30m").is_err());
    assert!(
        snapshot::Every::from_api_ms(5_400_000).is_err(),
        "一个半小时"
    );
    assert!(snapshot::Every::parse("0").is_err());
    assert_eq!(
        snapshot::Every::parse("12").unwrap(),
        snapshot::Every::Every(12 * 3600 * 1000)
    );
    assert!(snapshot::set_keep(&r.meta, Some(0)).is_err());
}

#[test]
fn a_cancelled_snapshot_keeps_what_it_placed() {
    let r = rig(3);
    let rep = snapshot::take(&r.layer, &mut |done, _| done < 1).unwrap();
    assert!(rep.cancelled);
    assert_eq!(rep.written, ["l0"]);
    assert_eq!(r.controls[1].snapshot_names().len(), 0);
    // 一份也没放之前就取消了：说已取消，不说没放成。
    let rep = snapshot::take(&r.layer, &mut |_, _| false).unwrap();
    assert!(
        rep.message().starts_with("元数据库快照已取消"),
        "{}",
        rep.message()
    );
}

/// 取快照的同时有写入：每一份都是某个时刻的完整状态（同一个事务里写的两张表行数相同），
/// 通过完整性检查；写入不用等快照。
#[test]
fn snapshots_taken_during_writes_are_consistent() {
    let r = rig(1);
    r.meta
        .with(|c| {
            c.execute_batch("CREATE TABLE t1(v BLOB); CREATE TABLE t2(v BLOB);")?;
            Ok(())
        })
        .unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (meta, stop) = (r.meta.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                meta.with(|c| {
                    let tx = c.transaction()?;
                    let blob = vec![n as u8; 2048];
                    tx.execute("INSERT INTO t1(v) VALUES(?1)", [&blob])?;
                    tx.execute("INSERT INTO t2(v) VALUES(?1)", [&blob])?;
                    tx.commit()?;
                    Ok(())
                })
                .unwrap();
                n += 1;
                // 不全速写：库长得太快，取和核对一份就越来越慢，还会写满临时目录。
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            n
        })
    };
    let mut seen = Vec::new();
    for i in 0..5 {
        snapshot::set_keep(&r.meta, Some(100)).unwrap();
        let rep = take(&r).unwrap();
        let target = r.db.with_file_name(format!("check{i}.db"));
        recover(
            &[Source {
                label: "l0".into(),
                store: r.stores[0].clone(),
            }],
            None,
            None,
            &target,
        )
        .unwrap();
        let c = rusqlite::Connection::open(&target).unwrap();
        let a: i64 = c
            .query_row("SELECT COUNT(*) FROM t1", [], |r| r.get(0))
            .unwrap();
        let b: i64 = c
            .query_row("SELECT COUNT(*) FROM t2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(a, b, "快照 {} 是半个事务", rep.name);
        seen.push(a);
        // Windows 上删不掉还开着的文件。
        drop(c);
        std::fs::remove_file(&target).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let written = writer.join().unwrap();
    assert!(written > 0);
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
}

#[test]
fn recovery_skips_torn_and_foreign_snapshots_and_takes_the_newest_good_one() {
    let r = rig(2);
    let first = take(&r).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    change(&r);
    let second = take(&r).unwrap();
    // l0 上最新的一份被截断了（名字还在：像写了一半的文件被人拷了进来）。
    let full = {
        let mut v = Vec::new();
        r.stores[0].get_snapshot(&second.name, &mut v).unwrap();
        v
    };
    r.controls[0].overwrite_snapshot(&second.name, full[..full.len() / 2].to_vec());
    let sources = |which: &[usize]| -> Vec<Source> {
        which
            .iter()
            .map(|&i| Source {
                label: format!("l{i}"),
                store: r.stores[i].clone(),
            })
            .collect()
    };
    let target = r.db.with_file_name("r1.db");
    let got = recover(&sources(&[0]), None, None, &target).unwrap();
    assert_eq!(got.name.format(), first.name);
    assert_eq!(got.skipped.len(), 1);
    assert!(got.skipped[0].2.contains("校验和"), "{:?}", got.skipped);
    // 同一份在另一个存储位置上是好的：用那一份。
    let target2 = r.db.with_file_name("r2.db");
    let got = recover(&sources(&[0, 1]), None, None, &target2).unwrap();
    assert_eq!(got.name.format(), second.name);
    assert_eq!(got.source, "l1");
    // 已经存在的不覆盖。
    assert!(
        recover(&sources(&[1]), None, None, &target2)
            .unwrap_err()
            .contains("已存在")
    );
    // 名字和大小、校验和都对，但里面是另一个文件系统：不用。
    let other = rig(1);
    let theirs = take(&other).unwrap();
    let bytes = {
        let mut v = Vec::new();
        other.stores[0].get_snapshot(&theirs.name, &mut v).unwrap();
        v
    };
    let mut forged = SnapshotName::parse(&theirs.name).unwrap();
    forged.fs_id = r.meta.fs_id().unwrap();
    forged.at_ms += 10_000_000;
    forged.seq += 1000;
    r.controls[1].overwrite_snapshot(&forged.format(), bytes);
    let target3 = r.db.with_file_name("r3.db");
    let got = recover(&sources(&[1]), None, None, &target3).unwrap();
    assert_eq!(got.name.format(), second.name);
    assert!(
        got.skipped[0].2.contains("文件系统 id"),
        "{:?}",
        got.skipped
    );
    // 有两个文件系统的快照时要指定。
    other.controls[0].overwrite_snapshot("x", vec![]);
    let mixed = vec![
        Source {
            label: "mine".into(),
            store: r.stores[1].clone(),
        },
        Source {
            label: "theirs".into(),
            store: other.stores[0].clone(),
        },
    ];
    let target4 = r.db.with_file_name("r4.db");
    let err = recover(&mixed, None, None, &target4).unwrap_err();
    assert!(err.contains("--fs"), "{err}");
    let got = recover(&mixed, Some(&other.meta.fs_id().unwrap()), None, &target4).unwrap();
    assert_eq!(got.name.format(), theirs.name);
    // 什么也没有。
    let empty = rig(1);
    let err = recover(&sources(&[]), None, None, &empty.db.with_file_name("x.db"));
    assert!(err.unwrap_err().contains("没有找到"));
    let _ = empty;
}

#[test]
fn a_location_whose_driver_has_no_snapshot_area_is_skipped() {
    struct NoArea(Arc<MemoryStore>);
    impl ObjectStore for NoArea {
        fn put(&self, id: crate::storage::ObjectId, d: &[u8]) -> Result<(), StorageError> {
            self.0.put(id, d)
        }
        fn get(&self, id: crate::storage::ObjectId) -> Result<Vec<u8>, StorageError> {
            self.0.get(id)
        }
        fn delete(&self, id: crate::storage::ObjectId) -> Result<(), StorageError> {
            self.0.delete(id)
        }
        fn stat(&self) -> Result<crate::storage::Stat, StorageError> {
            self.0.stat()
        }
        fn limits(&self) -> crate::storage::Limits {
            self.0.limits()
        }
        fn capabilities(&self) -> crate::storage::Capabilities {
            self.0.capabilities()
        }
        fn identity(&self) -> Result<Option<LocationId>, StorageError> {
            self.0.identity()
        }
        fn init(&self, id: LocationId) -> Result<(), StorageError> {
            self.0.init(id)
        }
        fn close(&self) -> Result<(), StorageError> {
            Ok(())
        }
    }
    let r = rig(1);
    let layer = DataLayer::new(
        r.meta.clone(),
        vec![(
            lid(0),
            Arc::new(NoArea(r.stores[0].clone())) as Arc<dyn ObjectStore>,
        )],
        Arc::new(SystemClock),
        Options::default(),
    )
    .unwrap()
    .with_locations(r.view.clone());
    let err = snapshot::take(&layer, &mut |_, _| true).unwrap_err();
    assert!(err.to_string().contains("驱动没有快照区"), "{err}");
}

/// 目标写不进去是目标的问题，只说一次，不说成“没有一份快照通过核对”；最新的一份是别的版本的程序取的
/// 时，不悄悄退回更早的，也不留下打不开的文件；是更新的版本取的，用户指定更早的才用。
#[test]
fn target_errors_and_other_versions_stop_the_recovery() {
    let r = rig(1);
    let version = |v: i64| {
        let set = format!("PRAGMA user_version={v}");
        r.meta.with(|c| Ok(c.execute_batch(&set)?)).unwrap();
    };
    let old = take(&r).unwrap();
    version(crate::meta::SCHEMA_VERSION + 1);
    let new = take(&r).unwrap();
    let from = [Source {
        label: "l0".into(),
        store: r.stores[0].clone(),
    }];
    let nowhere = r.db.with_file_name("no-such-dir").join("fs.db");
    let e = recover(&from, None, None, &nowhere).unwrap_err();
    assert!(!e.contains("没有一份快照"), "{e}");
    assert_eq!(e.matches("no-such-dir").count(), 1, "{e}");
    let target = r.db.with_file_name("back.db");
    let e = recover(&from, None, None, &target).unwrap_err();
    assert!(e.contains("请升级程序") && e.contains(&old.name), "{e}");
    let e = recover(&from, None, Some(&new.name), &target).unwrap_err();
    assert!(e.contains("请升级程序"), "{e}");
    version(crate::meta::SCHEMA_VERSION - 1);
    let older = take(&r).unwrap();
    let e = recover(&from, None, None, &target).unwrap_err();
    assert!(e.contains("更早的版本") && e.contains(&older.name), "{e}");
    assert!(!e.contains("--snapshot"), "{e}");
    assert!(!target.exists());
    recover(&from, None, Some(&old.name), &target).unwrap();
    Meta::open(&target).unwrap();
}

/// 元数据库所在的盘触到了保留空间：临时的拷贝可以用保留空间，别的存储位置照样得到快照；这个盘上的
/// 存储位置自己仍然不放。
#[test]
fn the_temporary_copy_may_use_the_reserve_of_the_disk_of_the_database() {
    let r = rig(1);
    let full = lid(7);
    let root = r.db.with_file_name("here");
    std::fs::create_dir(&root).unwrap();
    let config = crate::storage::Config::new().with("path", root.to_str().unwrap());
    let store = crate::storage::Driver::open(&crate::storage::local::LocalDirDriver, &config);
    let store = store.unwrap();
    store.init(full).unwrap();
    let mut info = LocationInfo::new(full, "here");
    info.free = store.stat().unwrap().free;
    info.reserve = u64::MAX / 2;
    assert!(r.layer.attach(full, Arc::from(store)));
    r.view.0.lock().unwrap().push(info);
    let rep = take(&r).unwrap();
    assert_eq!(rep.written, ["l0"]);
    assert_eq!(rep.skipped.len(), 1);
    assert!(rep.skipped[0].1.contains("保留空间"), "{:?}", rep.skipped);
}

/// 没有存储位置能放时不取临时的拷贝，原因照样记下；还没有存储位置时连记录也没有，不推迟第一次。
#[test]
fn nothing_is_copied_when_no_location_can_take_it() {
    let r = rig(1);
    r.view.0.lock().unwrap()[0].desired = DesiredState::ReadOnly;
    let e = take(&r).unwrap_err().to_string();
    assert!(e.contains("l0（只读）"), "{e}");
    let (last, _) = snapshot::last(&r.meta).unwrap();
    assert!(last.unwrap().name.is_empty());
    assert!(
        r.meta.get_param("snapshot_seq").unwrap().is_none(),
        "没有取"
    );

    let r = rig(0);
    let e = take(&r).unwrap_err().to_string();
    assert!(e.contains("还没有存储位置"), "{e}");
    assert!(snapshot::last(&r.meta).unwrap().0.is_none());
    assert_eq!(snapshot::next_at(&r.meta).unwrap(), Some(0));
}

/// 取的时候元数据库出错，和“现在不允许”分得开；原因照样记下。
#[test]
fn a_metadata_error_while_taking_is_told_as_one() {
    let r = rig(1);
    let bad = "CREATE TRIGGER bad BEFORE INSERT ON param WHEN NEW.key='snapshot_taken'
               BEGIN SELECT RAISE(ABORT, '坏了'); END";
    r.meta.with(|c| Ok(c.execute_batch(bad)?)).unwrap();
    let e = take(&r).unwrap_err();
    assert!(matches!(e, crate::data::DataError::Meta(_)), "{e:?}");
    let text = e.to_string();
    assert!(text.contains("没有取成") && text.contains("坏了"), "{text}");
    let last = snapshot::last(&r.meta).unwrap().0.unwrap();
    assert!(last.error.unwrap().contains("坏了"));
}

/// 快照是在“元数据库快照”这个任务里取的，里面不带着它自己没做完的记录。
#[test]
fn the_snapshot_does_not_contain_its_own_unfinished_task() {
    let r = rig(1);
    let tasks = crate::tasks::Tasks::open(r.meta.clone()).unwrap();
    tasks
        .run(
            &r.layer,
            crate::tasks::Kind::Snapshot,
            crate::tasks::Origin::Manual,
        )
        .unwrap()
        .unwrap();
    let target = r.db.with_file_name("back.db");
    let from = [Source {
        label: "l0".into(),
        store: r.stores[0].clone(),
    }];
    recover(&from, None, None, &target).unwrap();
    let back = Arc::new(Meta::open(&target).unwrap());
    assert!(
        crate::tasks::Tasks::open(back)
            .unwrap()
            .finished()
            .is_empty()
    );
}
