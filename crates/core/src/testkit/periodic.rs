//! 定期检查：每轮只读最后核对时间早于周期的副本（从来没核对过的也算），最久没核对的先查；
//! 周期按存储位置、文件系统级、内置默认逐层取；离线的存储位置这一轮跳过；只看了一部分，
//! 只让存储位置暂停、不解除；被取消时不修复。

use std::collections::BTreeSet;
use std::time::Duration;

use rusqlite::params;

use super::multi_location::{Multi, copies, lid};
use crate::clock::Clock;
use crate::data::{BlobId, QuarantineReason};
use crate::periodic::{self, CheckEvery};
use crate::storage::{LocationId, ObjectId};

const DAY: u64 = 24 * 3600 * 1000;

/// 存储位置记录按添加的先后列出：`Multi` 记下的时间都一样。
fn records(m: &Multi, n: usize) {
    m.meta
        .with(|c| {
            for i in 0..n {
                c.execute(
                    "INSERT OR REPLACE INTO location(location_id, name, driver, config, created_at)
                     VALUES(?1, ?2, 'memory', '', ?3)",
                    params![lid(i).0.as_slice(), format!("loc{i}"), i as i64],
                )?;
            }
            Ok(())
        })
        .unwrap();
}

/// 写 `n` 个各只有一个 object 的 blob。
fn objects(m: &Multi, n: usize) -> (Vec<BlobId>, Vec<ObjectId>) {
    let ids: Vec<BlobId> = (0..n)
        .map(|_| {
            let id = m.layer.create().unwrap();
            m.layer.write_at(id, 0, b"abcdef").unwrap();
            m.flush(id).unwrap();
            id
        })
        .collect();
    (ids, m.replicas().into_keys().collect())
}

fn set_verified(m: &Multi, object: ObjectId, loc: LocationId, at: Option<u64>) {
    m.meta
        .with(|c| {
            Ok(c.execute(
                "UPDATE replica SET verified_at=?3 WHERE object_id=?1 AND location_id=?2",
                params![object.0.as_slice(), loc.0.as_slice(), at.map(|a| a as i64)],
            )?)
        })
        .unwrap();
}

fn verified(m: &Multi, object: ObjectId, loc: LocationId) -> Option<i64> {
    m.verified_times()[&(object, loc)]
}

/// 一轮做完，返回核对了的 (object, 存储位置)。
fn round(m: &Multi) -> (crate::data::CheckReport, BTreeSet<(ObjectId, LocationId)>) {
    let before = m.verified_times();
    let r = m.layer.periodic_check_with(&mut |_, _| true).unwrap();
    let after = m.verified_times();
    let read = after
        .iter()
        .filter(|(k, v)| before.get(*k) != Some(*v))
        .map(|(k, _)| *k)
        .collect();
    (r, read)
}

#[test]
fn only_replicas_not_verified_within_the_period_are_read_oldest_first() {
    let m = Multi::new(1, copies(1));
    records(&m, 1);
    let (_, objs) = objects(&m, 3);
    let a = lid(0);
    m.clock.advance(Duration::from_millis(40 * DAY));
    let now = m.clock.now().0;
    // 一份刚核对过，一份 31 天前核对过，一份从来没核对过。
    set_verified(&m, objs[0], a, Some(now - DAY));
    set_verified(&m, objs[1], a, Some(now - 31 * DAY));
    set_verified(&m, objs[2], a, None);
    let due = m.layer.periodic_due().unwrap();
    assert_eq!((due.count, due.bytes, due.next_at), (2, 12, Some(now)));
    // 取消在第二份之前：只核对了最久没核对的那一份（从来没核对过的最先）。
    let mut seen = 0;
    let r = m
        .layer
        .periodic_check_with(&mut |done, total| {
            seen = total;
            done < 1
        })
        .unwrap();
    assert!(r.cancelled && seen == 2);
    assert_eq!(verified(&m, objs[2], a), Some(now as i64));
    assert_eq!(verified(&m, objs[1], a), Some((now - 31 * DAY) as i64));
    assert!(
        m.layer.last_periodic_check().unwrap().is_none(),
        "被取消的不记"
    );
    // 做完一轮：到期的两份都读了，刚核对过的那份没读。
    let (r, read) = round(&m);
    assert_eq!((r.checked, r.good), (1, 1));
    assert_eq!(read, BTreeSet::from([(objs[1], a)]));
    assert_eq!(verified(&m, objs[0], a), Some((now - DAY) as i64));
    let last = m.layer.last_periodic_check().unwrap().unwrap();
    assert_eq!((last.at_ms, last.good), (now, 1));
    assert!(m.layer.last_check().unwrap().is_none(), "不算上次检查");
    // 现在没有到期的；下一份到期是那份刚核对过的再过 29 天。
    let due = m.layer.periodic_due().unwrap();
    assert_eq!((due.count, due.next_at), (0, Some(now + 29 * DAY)));
}

#[test]
fn the_period_comes_from_the_location_then_the_file_system_then_the_default() {
    let m = Multi::new(2, copies(2));
    records(&m, 2);
    let (_, objs) = objects(&m, 1);
    let o = objs[0];
    let (a, b) = (lid(0), lid(1));
    m.clock.advance(Duration::from_millis(40 * DAY));
    let now = m.clock.now().0;
    let ten_days_ago = Some(now - 10 * DAY);
    set_verified(&m, o, a, ten_days_ago);
    set_verified(&m, o, b, ten_days_ago);
    // 内置默认 30 天：都没到期。
    assert_eq!(round(&m).1, BTreeSet::new());
    // 文件系统级 7 天：都到期。
    periodic::set_global(&m.meta, Some(CheckEvery::Every(7 * DAY))).unwrap();
    assert_eq!(m.layer.periodic_due().unwrap().count, 2);
    // A 自己不定期检查：只查 B。
    crate::locations::set_check_every(&m.meta, "loc0", Some(CheckEvery::Off)).unwrap();
    assert_eq!(round(&m).1, BTreeSet::from([(o, b)]));
    // 文件系统级不定期检查、A 自己 7 天：只查 A。
    periodic::set_global(&m.meta, Some(CheckEvery::Off)).unwrap();
    crate::locations::set_check_every(&m.meta, "loc0", Some(CheckEvery::Every(7 * DAY))).unwrap();
    assert_eq!(round(&m).1, BTreeSet::from([(o, a)]));
    // 都不定期检查：没有要查的。
    crate::locations::set_check_every(&m.meta, "loc0", None).unwrap();
    assert_eq!(m.layer.periodic_due().unwrap().next_at, None);
    assert_eq!(round(&m).1, BTreeSet::new());
}

#[test]
fn offline_locations_are_skipped_and_checked_after_they_come_back() {
    let m = Multi::new(2, copies(2));
    records(&m, 2);
    let (_, objs) = objects(&m, 2);
    let (a, b) = (lid(0), lid(1));
    m.set_offline(1, true);
    let due = m.layer.periodic_due().unwrap();
    assert_eq!((due.count, due.offline_count), (2, 2));
    let (r, read) = round(&m);
    assert_eq!(read, objs.iter().map(|o| (*o, a)).collect());
    assert_eq!(r.unreachable, 0, "离线的不读，也不算接入不上");
    m.set_offline(1, false);
    assert_eq!(round(&m).1, objs.iter().map(|o| (*o, b)).collect());
}

#[test]
fn a_round_repairs_like_a_check_but_not_when_cancelled() {
    let m = Multi::new(3, copies(2));
    records(&m, 3);
    let (ids, objs) = objects(&m, 1);
    let o = objs[0];
    let locs: Vec<LocationId> = m.replicas()[&o].iter().copied().collect();
    let bad = locs[0];
    m.controls[Multi::index_of(bad)].overwrite_directly(o, b"garbage".to_vec());
    // 最后一份之前被取消：不下结论，不修复。
    let r = m
        .layer
        .periodic_check_with(&mut |done, total| done + 1 < total)
        .unwrap();
    assert!(r.cancelled && r.repaired == 0);
    assert!(m.quarantined().is_empty());
    let (r, _) = round(&m);
    assert_eq!((r.corrupt.len(), r.repaired), (1, 1));
    assert_eq!(
        m.quarantined().into_iter().collect::<Vec<_>>(),
        [((o, bad), QuarantineReason::Corrupt)]
    );
    assert_eq!(m.layer.read_at(ids[0], 0, 6).unwrap(), b"abcdef");
    // 被隔离的副本不再读（它的恢复留给整体检查）。
    assert!(!round(&m).1.contains(&(o, bad)));
}

#[test]
fn a_round_can_pause_repair_but_never_lifts_a_pause() {
    let m = Multi::new(2, copies(2));
    records(&m, 2);
    let (_, objs) = objects(&m, 12);
    let a = lid(0);
    let c = &m.controls[0];
    let files: Vec<_> = objs
        .iter()
        .map(|o| {
            let d = c.read_directly(*o).unwrap();
            assert!(c.remove_directly(*o));
            (*o, d)
        })
        .collect();
    // 一轮里 A 上 12 份都丢失：暂停，一份也不隔离。
    let (r, _) = round(&m);
    assert_eq!((r.missing.len(), r.repaired, r.paused), (12, 0, vec![a]));
    assert!(m.layer.repair_paused_at(a).unwrap());
    // 文件放回去之后的一轮都通过了，也不解除暂停：它只看了一部分（这里是全部，规则一样）。
    for (o, d) in files {
        c.overwrite_directly(o, d);
    }
    for o in &objs {
        set_verified(&m, *o, a, None);
    }
    let (r, _) = round(&m);
    assert_eq!(r.good, 12);
    assert!(m.layer.repair_paused_at(a).unwrap());
    // 整体检查重新判定，解除。
    m.layer.check().unwrap();
    assert!(!m.layer.repair_paused_at(a).unwrap());
}

#[test]
fn a_bad_due_replica_is_judged_on_all_replicas_of_its_object() {
    let m = Multi::new(2, copies(2));
    records(&m, 2);
    let (ids, objs) = objects(&m, 1);
    let o = objs[0];
    let (a, b) = (lid(0), lid(1));
    m.clock.advance(Duration::from_millis(40 * DAY));
    let now = m.clock.now().0;
    // A 31 天前核对过、现在坏了；B 昨天核对过、是好的。这一轮只有 A 到期。
    set_verified(&m, o, a, Some(now - 31 * DAY));
    set_verified(&m, o, b, Some(now - DAY));
    m.controls[0].overwrite_directly(o, b"garbage".to_vec());
    let (r, read) = round(&m);
    // B 也读了：object 没有丢失，A 被隔离。
    assert!(r.lost.is_empty(), "{r:?}");
    assert_eq!((r.corrupt.len(), r.repaired, r.good), (1, 1, 1));
    // A 的核对时间也变了：清空了。
    assert_eq!(read, BTreeSet::from([(o, a), (o, b)]));
    assert_eq!(m.verified_times()[&(o, a)], None);
    assert_eq!(
        m.quarantined().into_iter().collect::<Vec<_>>(),
        [((o, a), QuarantineReason::Corrupt)]
    );
    assert_eq!(m.layer.read_at(ids[0], 0, 6).unwrap(), b"abcdef");
    // 下一轮不再读 A，也不再报告。
    let (r, _) = round(&m);
    assert_eq!((r.checked, r.corrupt.len()), (0, 0));
}

/// 界面上各存储位置到期的份数，和定期检查自己算的一样；不定期检查的没有。持久副本不够的另外数。
#[test]
fn the_survey_counts_what_is_due_like_the_periodic_check() {
    let m = Multi::new(3, copies(3));
    records(&m, 3);
    let (_, objs) = objects(&m, 3);
    m.clock.advance(Duration::from_millis(40 * DAY));
    let now = m.clock.now().0;
    // loc0：没核对过的、正好到期的、还差一毫秒的；loc1 上有一份被隔离，不算；loc2 不定期检查。
    set_verified(&m, objs[0], lid(0), None);
    set_verified(&m, objs[1], lid(0), Some(now - 30 * DAY));
    set_verified(&m, objs[2], lid(0), Some(now - 30 * DAY + 1));
    for o in &objs {
        set_verified(&m, *o, lid(1), None);
    }
    m.quarantine(objs[0], lid(1), QuarantineReason::Corrupt);
    let off = |name| crate::locations::set_check_every(&m.meta, name, Some(CheckEvery::Off));
    off("loc2").unwrap();
    let s = m.layer.survey().unwrap();
    let due = |i| {
        let (n, bytes, _) = periodic::due_at(&m.meta, lid(i), now, 30 * DAY).unwrap();
        (n, bytes)
    };
    assert_eq!((due(0), due(1)), ((2, 12), (2, 12)));
    let want = [(lid(0), due(0)), (lid(1), due(1))];
    assert_eq!(s.due, want.into_iter().collect());
    assert_eq!((s.short_of(4), s.short_of(3), s.short_of(2)), (3, 1, 0));
}
