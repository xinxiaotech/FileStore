//! 被隔离的副本：不算数、读取不用、文件留着，它所在的存储位置上不再放那个 object 的新副本。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::multi_location::{Multi, cached, copies, lid};
use crate::clock::Clock;
use crate::data::{
    BlobId, DataError, QuarantineReason, QuarantineSelection, QuarantinedAt, Readable, Refill,
};
use crate::placement::DesiredState;
use crate::storage::memory::MemoryStore;
use crate::storage::{Capabilities, Limits, LocationId, ObjectId, ObjectStore, Stat, StorageError};

/// 写一个只有一个 object 的 blob，返回它、它的 object 和副本所在的存储位置。
fn one_object(m: &Multi) -> (BlobId, ObjectId, Vec<LocationId>) {
    let before = m.replicas();
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (object, locs) = m
        .replicas()
        .into_iter()
        .find(|(o, _)| !before.contains_key(o))
        .unwrap();
    (id, object, locs.into_iter().collect())
}

/// 把 `loc` 上那份的文件写坏，再把记录标成被隔离。
fn damage_and_quarantine(m: &Multi, object: ObjectId, loc: LocationId) {
    m.controls[Multi::index_of(loc)].overwrite_directly(object, b"garbage".to_vec());
    m.quarantine(object, loc, QuarantineReason::Corrupt);
}

fn pending_deletes(m: &Multi) -> i64 {
    m.meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM reclaim_queue", [], |r| r.get(0))?))
        .unwrap()
}

#[test]
fn a_quarantined_replica_is_not_read_and_does_not_count() {
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    let (bad, good) = (locs[0], locs[1]);
    m.clock.advance(Duration::from_secs(7));
    let at = m.clock.now().0;
    damage_and_quarantine(&m, object, bad);

    // 算数的只剩一份；读取只用它。
    assert_eq!(
        m.replicas()[&object].iter().copied().collect::<Vec<_>>(),
        [good]
    );
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");

    // 放置状态和保底份数都不把被隔离的那份算进去。
    let s = m.layer.placement_status(id).unwrap();
    assert_eq!((s.clauses[0].needed, s.clauses[0].have), (2, 1));
    assert_eq!((s.min_copies.have, s.min_copies.cache), (1, 0));
    assert_eq!(s.replicas.len(), 1);
    assert_eq!(s.replicas[0].location, good);

    // 文件详情里它单独列出，带原因和隔离的时间。
    let t = m.layer.tile_detail(id, 0).unwrap();
    assert_eq!(t.objects[0].replicas.len(), 1);
    assert_eq!(t.objects[0].replicas[0].location, good);
    let q = &t.objects[0].quarantined;
    assert_eq!(q.len(), 1);
    assert_eq!(
        (q[0].location, q[0].reason, q[0].at),
        (bad, QuarantineReason::Corrupt, at)
    );

    // 好的那份读不到时：没有可用的副本，而不是去读被隔离的那份再报损坏。
    m.set_offline(Multi::index_of(good), true);
    assert_eq!(
        m.layer.read_at(id, 0, 6),
        Err(DataError::ObjectUnavailable(object))
    );
    assert_eq!(
        m.layer.blob_structure(id).unwrap().tiles[0].readable,
        Readable::None
    );
    let s = m.layer.placement_status(id).unwrap();
    assert_eq!(s.unreadable_object_count, 1);
    assert_eq!(s.unreadable_at, vec![good]);
}

#[test]
fn a_location_holding_a_quarantined_replica_gets_no_new_replica_of_that_object() {
    // 只有两个存储位置：没有别处可放，要求保持未达成，被隔离的文件没人动。
    let m = Multi::new(2, copies(2));
    let (_, object, locs) = one_object(&m);
    let bad = locs[0];
    damage_and_quarantine(&m, object, bad);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.failed, r.unsatisfied), (0, 0, 0, 1));
    assert_eq!(pending_deletes(&m), 0, "没有往那里复制，也就没有登记");
    m.run_like_the_daemon(Duration::from_secs(1200));
    assert_eq!(m.replicas()[&object].len(), 1);
    assert!(m.controls[Multi::index_of(bad)].contains(object));
    assert_eq!(m.quarantined().len(), 1);
    m.check_consistent().unwrap();

    // 有第三个存储位置：补到那里，要求满足；被隔离的那份照旧留着。
    let m = Multi::new(3, copies(2));
    let (id, object, locs) = one_object(&m);
    let bad = locs[0];
    let third = (0..3).map(lid).find(|l| !locs.contains(l)).unwrap();
    damage_and_quarantine(&m, object, bad);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.failed, r.unsatisfied), (1, 0, 0, 0));
    assert_eq!(m.replicas()[&object].iter().copied().collect::<Vec<_>>(), {
        let mut v = vec![locs[1], third];
        v.sort();
        v
    });
    m.run_like_the_daemon(Duration::from_secs(1200));
    assert!(m.controls[Multi::index_of(bad)].contains(object));
    assert_eq!(m.quarantined().len(), 1);
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_copy_refuses_a_location_whose_replica_was_just_quarantined() {
    // 调和看过副本表之后副本才被隔离：复制不能把它当成“已经有了”，也不能给它留下登记。
    let m = Multi::new(2, copies(2));
    let (_, object, locs) = one_object(&m);
    let (bad, good) = (locs[0], locs[1]);
    let info = m.layer.object_info(object).unwrap().unwrap();
    let sources = [crate::data::Replica {
        loc: good,
        cache: false,
        fallback: false,
        held: false,
        recent: false,
        key: crate::keys::KeyId::PLAIN,
    }];
    damage_and_quarantine(&m, object, bad);
    assert_eq!(
        m.layer.copy_replica(
            object,
            info.stored_size,
            info.checksum,
            &sources,
            crate::data::Written::durable(bad)
        ),
        Err(DataError::Quarantined(object))
    );
    assert_eq!(pending_deletes(&m), 0);
    m.reclaim_everything();
    assert!(m.controls[Multi::index_of(bad)].contains(object));
}

#[test]
fn removing_surplus_and_evicting_leave_a_quarantined_replica_alone_and_do_not_count_it() {
    // 要求降到一份：被隔离的那份不是“多余的副本”，不会被移除；算数的两份去掉一份。
    let m = Multi::new(3, copies(3));
    let (id, object, locs) = one_object(&m);
    let bad = locs[0];
    damage_and_quarantine(&m, object, bad);
    m.set_policy(copies(1));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.protected), (0, 1, 0));
    assert_eq!(m.replicas()[&object].len(), 1);
    assert_eq!(m.quarantined().len(), 1);
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");

    // 只剩一份算数的缓存副本时，它过了期也不淘汰：被隔离的持久副本不算进保底份数。
    let m = Multi::new(4, cached(true, false));
    let (id, object, locs) = one_object(&m);
    let durable = locs[0];
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.layer.run_cache_jobs(10), 1);
    let cache = *m.replicas()[&object]
        .iter()
        .find(|l| **l != durable)
        .unwrap();
    damage_and_quarantine(&m, object, durable);
    m.clock.advance(Duration::from_secs(1000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    assert_eq!(
        m.replicas()[&object].iter().copied().collect::<Vec<_>>(),
        [cache]
    );
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    // 它算“只有缓存副本的 object”，受保护。
    assert_eq!(m.layer.survey().unwrap().cache_only.0, 1);
    assert_eq!(m.layer.survey().unwrap().protected_cache.0, 1);
}

#[test]
fn a_quarantined_cache_replica_is_not_evicted_or_renewed() {
    let m = Multi::new(4, cached(true, false));
    let (id, object, locs) = one_object(&m);
    let durable = locs[0];
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.layer.run_cache_jobs(10), 1);
    let cache = *m.replicas()[&object]
        .iter()
        .find(|l| **l != durable)
        .unwrap();
    let times = |m: &Multi| -> (i64, Option<i64>) {
        m.meta
            .with(|c| {
                Ok(c.query_row(
                    "SELECT expire_at, verified_at FROM replica WHERE location_id=?1",
                    rusqlite::params![cache.0.as_slice()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap()
    };
    let (expire, _) = times(&m);
    // 有效期过半之后从缓存副本读了一次，记下了续期和核对时间；写回之前它被隔离。
    m.clock.advance(Duration::from_secs(60));
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    damage_and_quarantine(&m, object, cache);
    assert_eq!(m.layer.flush_touches(), 0, "被隔离的副本不续期");
    m.layer.flush_verified();
    assert_eq!(times(&m), (expire, None), "也不记核对时间");
    // 过期很久也不淘汰：留到用户确认删除。
    m.clock.advance(Duration::from_secs(1000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    m.reclaim_everything();
    assert_eq!(m.quarantined().len(), 1);
    assert!(m.controls[Multi::index_of(cache)].contains(object));
    m.check_consistent().unwrap();
}

#[test]
fn reading_does_not_queue_a_cache_job_that_can_never_be_done() {
    // 缓存要求的存储位置（a 盘的 0 号和 1 号）里，1 号只读，0 号有这个 object 被隔离的缓存副本：
    // 建不了缓存副本，读多少次都不排队。
    let m = Multi::new(4, cached(true, false));
    m.edit_location(1, |l| l.desired = DesiredState::ReadOnly);
    let (id, object, _) = one_object(&m);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.layer.run_cache_jobs(10), 1);
    damage_and_quarantine(&m, object, lid(0));
    for _ in 0..3 {
        assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
        assert_eq!(m.layer.queued_cache_jobs(), 0);
    }
    // 1 号可写之后，缓存副本建到那里。
    m.edit_location(1, |l| l.desired = DesiredState::Enabled);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.layer.run_cache_jobs(10), 1);
    assert!(m.replicas()[&object].contains(&lid(1)));
}

#[test]
fn deleting_the_blob_hands_the_file_of_a_quarantined_replica_to_reclaim() {
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    damage_and_quarantine(&m, object, locs[0]);
    m.layer.delete(id).unwrap();
    assert!(m.quarantined().is_empty());
    m.reclaim_everything();
    assert!(!m.controls[Multi::index_of(locs[0])].contains(object));
    m.check_consistent().unwrap();

    // 文件本来就不在的（因为丢失而隔离的）也一样：登记到期后回收发现没有文件，了事。
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    assert!(m.controls[Multi::index_of(locs[0])].remove_directly(object));
    m.quarantine(object, locs[0], QuarantineReason::Missing);
    m.check_consistent().unwrap();
    m.layer.delete(id).unwrap();
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn check_and_verify_do_not_report_quarantined_replicas_again() {
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    damage_and_quarantine(&m, object, locs[0]);
    // 整体检查读它（看它是不是又好了），但它还是坏的：不再把它报成损坏，也不算进各项数字。
    let r = m.layer.check().unwrap();
    assert_eq!((r.checked, r.good), (1, 1));
    assert!(r.corrupt.is_empty() && r.missing.is_empty() && r.lost.is_empty());
    assert_eq!((r.quarantined_count, r.restored), (0, 0));
    assert_eq!(m.quarantined().len(), 1);
    // 核对单个文件只读算数的副本。
    let runs = crate::data::VerifyRuns::default();
    let run = runs.begin(&m.layer, id).unwrap().expect("没有在核对");
    while run.step(&m.layer) {}
    let report = runs.report(&m.layer, id).unwrap();
    assert_eq!((report.replica_count, report.ok), (1, 1));
    assert!(report.problems.is_empty());
}

// ---- 又通过核对时恢复 ----

#[test]
fn a_quarantined_replica_whose_file_is_good_again_is_restored_and_then_extra() {
    let m = Multi::new(3, copies(2));
    let (id, object, locs) = one_object(&m);
    let bad = locs[0];
    let control = &m.controls[Multi::index_of(bad)];
    let original = control.read_directly(object).unwrap();
    damage_and_quarantine(&m, object, bad);
    // 调和在别处补了一份：object 又有两份算数的副本。
    assert_eq!(m.layer.reconcile().unwrap().copied, 1);
    assert_eq!(m.replicas()[&object].len(), 2);
    // 文件被换回好的（例如从别处拷回来）。
    control.overwrite_directly(object, original);
    // 被取消的检查不恢复。
    let r = m.layer.check_with(&mut |done, _| done < 1).unwrap();
    assert!(r.cancelled && r.restored == 0);
    assert_eq!(m.quarantined().len(), 1);
    // 修复时恢复：它又算数了，记下核对时间；被隔离的副本列表里没有它了。
    let r = m.layer.check().unwrap();
    assert_eq!((r.restored, r.quarantined_count), (1, 0));
    assert!(m.quarantined().is_empty());
    assert_eq!(m.replicas()[&object].len(), 3);
    assert!(m.verified_times()[&(object, bad)].is_some());
    // 它是多余的一份，调和按移除多余副本的规则处理。
    assert_eq!(m.layer.reconcile().unwrap().removed, 1);
    assert_eq!(m.replicas()[&object].len(), 2);
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_replica_quarantined_as_missing_is_restored_when_its_file_is_put_back() {
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    let control = &m.controls[Multi::index_of(locs[0])];
    let original = control.read_directly(object).unwrap();
    assert!(control.remove_directly(object));
    let r = m.layer.check().unwrap();
    assert_eq!((r.missing.len(), r.quarantined_count), (1, 1));
    assert_eq!(
        m.quarantined().into_values().collect::<Vec<_>>(),
        [QuarantineReason::Missing]
    );
    // 还没放回：再查一次，照旧被隔离。
    assert_eq!(m.layer.check().unwrap().restored, 0);
    // 放回之后恢复成算数的副本，要求又满足了。
    control.overwrite_directly(object, original);
    let r = m.layer.check().unwrap();
    assert_eq!((r.restored, r.checked, r.good), (1, 1, 1));
    assert!(m.quarantined().is_empty());
    let s = m.layer.placement_status(id).unwrap();
    assert_eq!((s.clauses[0].needed, s.clauses[0].have), (2, 2));
    m.check_consistent().unwrap();
}

#[test]
fn a_restored_replica_can_be_the_good_one_that_lets_another_be_quarantined() {
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    let (a, b) = (locs[0], locs[1]);
    let original = m.controls[Multi::index_of(a)]
        .read_directly(object)
        .unwrap();
    damage_and_quarantine(&m, object, a);
    // 被隔离的 A 的文件被换回好的，算数的 B 却坏了。
    m.controls[Multi::index_of(a)].overwrite_directly(object, original);
    m.controls[Multi::index_of(b)].overwrite_directly(object, b"garbage".to_vec());
    let r = m.layer.check().unwrap();
    assert!(r.lost.is_empty(), "A 这次通过了，数据还在");
    assert_eq!((r.restored, r.quarantined_count), (1, 1));
    assert_eq!(
        m.quarantined().into_keys().collect::<Vec<_>>(),
        [(object, b)]
    );
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_quarantined_replica_is_not_restored_while_its_file_is_due_for_deletion() {
    let m = Multi::new(2, copies(2));
    let (_, object, locs) = one_object(&m);
    let bad = locs[0];
    let original = m.controls[Multi::index_of(bad)]
        .read_directly(object)
        .unwrap();
    damage_and_quarantine(&m, object, bad);
    m.controls[Multi::index_of(bad)].overwrite_directly(object, original);
    // 待删除表里有这个文件的记录（不该和副本记录同时存在，这里人为造出来）：不恢复成算数的副本，
    // 免得回收删掉一份算数的副本的文件。
    m.meta
        .with(|c| {
            Ok(c.execute(
                "INSERT INTO reclaim_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, 0, 1)",
                rusqlite::params![object.0.as_slice(), bad.0.as_slice()],
            )?)
        })
        .unwrap();
    assert_eq!(m.layer.check().unwrap().restored, 0);
    assert_eq!(m.quarantined().len(), 1);
}

#[test]
fn an_object_whose_every_replica_is_quarantined_and_bad_is_lost() {
    let m = Multi::new(2, copies(2));
    let (_, object, locs) = one_object(&m);
    for loc in &locs {
        m.controls[Multi::index_of(*loc)].overwrite_directly(object, b"garbage".to_vec());
    }
    m.quarantine(object, locs[0], QuarantineReason::Corrupt);
    m.quarantine(object, locs[1], QuarantineReason::Corrupt);
    let r = m.layer.check().unwrap();
    assert_eq!(r.lost, vec![object]);
    assert_eq!(r.checked, 0);
}

// ---- 列出和删除 ----

#[test]
fn the_list_tells_blocked_waiting_and_done_apart() {
    // 两个存储位置、要两份：缺的那份只能放在被隔离的副本所在的存储位置上。
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    m.clock.advance(Duration::from_secs(3));
    damage_and_quarantine(&m, object, locs[0]);
    let list = m.layer.quarantined_replicas(10).unwrap();
    assert_eq!(list.copies.len(), 1);
    let q = &list.copies[0];
    assert_eq!((q.object, q.location, q.blob), (object, locs[0], Some(id)));
    assert_eq!((q.size, q.reason), (6, QuarantineReason::Corrupt));
    assert_eq!((q.at, q.refill), (m.clock.now().0, Refill::Blocked));
    let t = &list.totals;
    assert_eq!((t.count, t.bytes, t.missing_count), (1, 6, 0));
    assert_eq!((t.blocked_count, t.latest_at), (1, Some(q.at)));
    assert_eq!(
        t.by_location.iter().collect::<Vec<_>>(),
        [(&locs[0], &QuarantinedAt { count: 1, bytes: 6 })]
    );

    // 三个存储位置：别处还能放，调和之前是等待补齐，调和之后是已补齐。
    let m = Multi::new(3, copies(2));
    let (_, object, locs) = one_object(&m);
    damage_and_quarantine(&m, object, locs[0]);
    let refill = |m: &Multi| m.layer.quarantined_replicas(10).unwrap().copies[0].refill;
    assert_eq!(refill(&m), Refill::Waiting);
    assert_eq!(
        m.layer
            .quarantined_replicas(10)
            .unwrap()
            .totals
            .blocked_count,
        0
    );
    m.layer.reconcile().unwrap();
    assert_eq!(refill(&m), Refill::Done);

    // 别处的那个存储位置写不了的时候，现在能补的地方只剩被隔离的副本这里。
    let m = Multi::new(3, copies(2));
    let (_, object, locs) = one_object(&m);
    let third = (0..3).find(|i| !locs.contains(&lid(*i))).unwrap();
    m.set_offline(third, true);
    damage_and_quarantine(&m, object, locs[0]);
    assert_eq!(refill(&m), Refill::Blocked);
}

#[test]
fn totals_cover_every_quarantined_replica_while_the_list_is_capped() {
    let m = Multi::new(2, copies(2));
    let mut made = Vec::new();
    for i in 0..3 {
        let (_, object, locs) = one_object(&m);
        m.clock.advance(Duration::from_secs(10));
        if i == 1 {
            // 这一份是丢失的：没有文件，不算占用。
            assert!(m.controls[Multi::index_of(locs[1])].remove_directly(object));
            m.quarantine(object, locs[1], QuarantineReason::Missing);
            made.push((object, locs[1]));
        } else {
            damage_and_quarantine(&m, object, locs[0]);
            made.push((object, locs[0]));
        }
    }
    let list = m.layer.quarantined_replicas(2).unwrap();
    // 晚隔离的在前，只列两份；合计是全部三份的。
    assert_eq!(
        list.copies
            .iter()
            .map(|q| (q.object, q.location))
            .collect::<Vec<_>>(),
        [made[2], made[1]]
    );
    let t = &list.totals;
    assert_eq!((t.count, t.bytes, t.missing_count), (3, 12, 1));
    assert_eq!(t.blocked_count, 3);
    assert_eq!(t.latest_at, Some(m.clock.now().0));
    assert_eq!(
        t.by_location[&lid(0)],
        QuarantinedAt {
            count: 2,
            bytes: 12
        }
    );
    assert_eq!(t.by_location[&lid(1)], QuarantinedAt { count: 1, bytes: 0 });
    // 没有被隔离的副本时什么都没有。
    let empty = Multi::new(2, copies(2));
    one_object(&empty);
    assert_eq!(
        empty.layer.quarantined_replicas(10).unwrap(),
        Default::default()
    );
}

#[test]
fn deleting_a_quarantined_corrupt_replica_lets_the_daemon_refill_in_place() {
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    let (bad, good) = (locs[0], locs[1]);
    damage_and_quarantine(&m, object, bad);

    let done = m
        .layer
        .delete_quarantined(&QuarantineSelection::These(vec![(object, bad)]))
        .unwrap();
    assert_eq!((done.count, done.files, done.bytes), (1, 1, 6));
    assert!(m.quarantined().is_empty());
    assert_eq!(m.layer.quarantined_replicas(10).unwrap().totals.count, 0);
    // 文件交给了待删除表，宽限期内还在。
    assert_eq!(pending_deletes(&m), 1);
    assert!(m.controls[Multi::index_of(bad)].contains(object));
    // 再删一次什么也不做。
    let again = m
        .layer
        .delete_quarantined(&QuarantineSelection::These(vec![(object, bad)]))
        .unwrap();
    assert_eq!(again.count, 0);

    // 按常驻进程的节奏过二十分钟：坏文件过了宽限期被回收，调和在原处补上一份好的。
    m.run_like_the_daemon(Duration::from_secs(1200));
    assert_eq!(m.replicas()[&object].iter().copied().collect::<Vec<_>>(), {
        let mut v = vec![bad, good];
        v.sort();
        v
    });
    m.check_consistent().unwrap();
    m.set_offline(Multi::index_of(good), true);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn deleting_a_quarantined_missing_replica_removes_only_the_record() {
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    let (bad, good) = (locs[0], locs[1]);
    assert!(m.controls[Multi::index_of(bad)].remove_directly(object));
    m.quarantine(object, bad, QuarantineReason::Missing);

    // 指到一份算数的副本上：不是被隔离的，不删。
    let done = m
        .layer
        .delete_quarantined(&QuarantineSelection::These(vec![(object, good)]))
        .unwrap();
    assert_eq!(done.count, 0);
    assert!(m.replicas()[&object].contains(&good));

    let done = m
        .layer
        .delete_quarantined(&QuarantineSelection::These(vec![(object, bad)]))
        .unwrap();
    assert_eq!((done.count, done.files, done.bytes), (1, 0, 0));
    assert_eq!(pending_deletes(&m), 0, "没有文件，不登记待删除");
    // 没有文件挡着，下一次调和就补上。
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.failed, r.unsatisfied), (1, 0, 0));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn deleting_all_can_be_limited_to_one_location_and_to_what_was_listed() {
    let m = Multi::new(2, copies(2));
    let mut at = Vec::new();
    for i in 0..3 {
        let (_, object, _) = one_object(&m);
        m.clock.advance(Duration::from_secs(10));
        damage_and_quarantine(&m, object, lid(usize::from(i == 2)));
        at.push(m.clock.now().0);
    }
    let all = |location, until| QuarantineSelection::All { location, until };
    // 0 号存储位置上、第一次看列表时已经在的：只有一份。
    let done = m
        .layer
        .delete_quarantined(&all(Some(lid(0)), Some(at[0])))
        .unwrap();
    assert_eq!(done.count, 1);
    assert_eq!(m.quarantined().len(), 2);
    // 1 号存储位置上的全部。
    let done = m
        .layer
        .delete_quarantined(&all(Some(lid(1)), None))
        .unwrap();
    assert_eq!(done.count, 1);
    assert_eq!(
        m.quarantined().keys().map(|(_, l)| *l).collect::<Vec<_>>(),
        [lid(0)]
    );
    // 剩下的全部。
    let done = m.layer.delete_quarantined(&all(None, None)).unwrap();
    assert_eq!((done.count, done.files, done.bytes), (1, 1, 6));
    assert!(m.quarantined().is_empty());
    m.run_like_the_daemon(Duration::from_secs(1200));
    m.check_consistent().unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 2));
}

// ---- 检查时修复 ----

/// 写两个 object（各两份），返回按检查的顺序（一个存储位置接一个，各自按记下的先后）排好的副本。
fn two_objects(m: &Multi) -> Vec<(ObjectId, LocationId)> {
    one_object(m);
    one_object(m);
    let rows = m.meta.with(|c| {
        let mut st =
            c.prepare("SELECT object_id, location_id FROM replica ORDER BY location_id, rowid")?;
        let rows = st.query_map([], |r| Ok((ObjectId(r.get(0)?), LocationId(r.get(1)?))))?;
        Ok(rows.collect::<Result<_, _>>()?)
    });
    rows.unwrap()
}

#[test]
fn a_replica_that_reads_fine_again_before_the_repair_is_not_quarantined() {
    let m = Multi::new(2, copies(2));
    let rows = two_objects(&m);
    let (object, loc) = rows[0];
    let control = &m.controls[Multi::index_of(loc)];
    let original = control.read_directly(object).unwrap();
    control.overwrite_directly(object, b"garbage".to_vec());
    // 扫描读过它之后、修复之前，文件又好了（例如一时读错）。
    let r = m
        .layer
        .check_with(&mut |done, _| {
            if done == 1 {
                control.overwrite_directly(object, original.clone());
            }
            true
        })
        .unwrap();
    assert_eq!(r.corrupt, vec![(object, loc)], "扫描时是坏的");
    assert_eq!(r.quarantined_count, 0, "修复前重新读一遍，好了就不隔离");
    assert!(m.quarantined().is_empty());
    assert_eq!(m.replicas()[&object].len(), 2);
}

/// 按脚本回答读取的存储位置：第 n 次 `get` 按脚本的第 n 项回答，`Some(true)` 给真内容，
/// `Some(false)` 给坏内容，`None` 报读不到；脚本用完之后都给真内容。其余操作交给内存盘。
struct Scripted {
    inner: MemoryStore,
    script: Vec<Option<bool>>,
    reads: AtomicUsize,
}

impl ObjectStore for Scripted {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        let n = self.reads.fetch_add(1, Ordering::SeqCst);
        match self.script.get(n).copied().unwrap_or(Some(true)) {
            Some(true) => self.inner.get(id),
            Some(false) => Ok(b"garbage".to_vec()),
            None => Err(StorageError::Unavailable),
        }
    }
    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.inner.delete(id)
    }
    fn stat(&self) -> Result<Stat, StorageError> {
        self.inner.stat()
    }
    fn limits(&self) -> Limits {
        self.inner.limits()
    }
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.inner.identity()
    }
    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.inner.init(id)
    }
    fn close(&self) -> Result<(), StorageError> {
        self.inner.close()
    }
}

/// 把 `loc` 换成按 `script` 回答读取的存储位置，内容和原来一样。
fn script_reads(m: &Multi, object: ObjectId, loc: LocationId, script: Vec<Option<bool>>) {
    let (inner, _control) = MemoryStore::standalone(None);
    let data = m.controls[Multi::index_of(loc)]
        .read_directly(object)
        .unwrap();
    inner.put(object, &data).unwrap();
    m.layer.detach(loc);
    let reads = AtomicUsize::new(0);
    assert!(m.layer.attach(
        loc,
        Arc::new(Scripted {
            inner,
            script,
            reads
        })
    ));
}

#[test]
fn a_replica_is_never_quarantined_on_the_strength_of_itself() {
    let m = Multi::new(2, copies(2));
    let (_, object, locs) = one_object(&m);
    let (a, b) = (locs[0], locs[1]);
    // A：扫描读坏、修复前重读也坏，之后读好（一时读错）。
    script_reads(&m, object, a, vec![Some(false), Some(false)]);
    // B：扫描时通过，之后读不到。
    script_reads(&m, object, b, vec![Some(true), None, None, None]);
    let r = m.layer.check().unwrap();
    assert_eq!(r.corrupt, vec![(object, a)]);
    // 修复时当下通过核对的只有 A 自己，不能拿它当好副本把它隔离。
    assert_eq!(r.quarantined_count, 0);
    assert!(m.quarantined().is_empty());
}

#[test]
fn nothing_is_quarantined_when_the_good_replica_cannot_be_read_at_repair_time() {
    let m = Multi::new(2, copies(2));
    let rows = two_objects(&m);
    // 好的那份先读，坏的那份在后读的存储位置上。
    let (object, good) = rows[0];
    let bad = rows[1..].iter().find(|r| r.0 == object).unwrap().1;
    assert_ne!(good, bad);
    m.controls[Multi::index_of(bad)].overwrite_directly(object, b"garbage".to_vec());
    // 好的那份在扫描时通过了，之后它所在的存储位置离线：修复时找不到当下通过的副本。
    let r = m
        .layer
        .check_with(&mut |done, _| {
            if done == 2 {
                m.set_offline(Multi::index_of(good), true);
            }
            true
        })
        .unwrap();
    assert_eq!(r.corrupt, vec![(object, bad)]);
    assert!(r.lost.is_empty());
    assert_eq!(r.quarantined_count, 0);
    assert!(m.quarantined().is_empty());
}

#[test]
fn a_bad_cache_replica_is_quarantined_when_another_cache_replica_passes() {
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    // 两份都是缓存副本（例如写缓存还没转存），其中一份坏了。
    m.meta
        .with(|c| {
            Ok(c.execute(
                "UPDATE replica SET expire_at=?1",
                rusqlite::params![(m.clock.now().0 + 1_000) as i64],
            )?)
        })
        .unwrap();
    m.controls[Multi::index_of(locs[0])].overwrite_directly(object, b"garbage".to_vec());
    let r = m.layer.check().unwrap();
    assert_eq!(r.corrupt, vec![(object, locs[0])]);
    assert_eq!(r.quarantined_count, 1);
    assert_eq!(
        m.quarantined().into_keys().collect::<Vec<_>>(),
        [(object, locs[0])]
    );
    // 留下的那份缓存副本是唯一算数的副本：读取用它，过了有效期也不淘汰。
    assert_eq!(
        m.replicas()[&object].iter().copied().collect::<Vec<_>>(),
        [locs[1]]
    );
    m.clock.advance(Duration::from_secs(3600));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn the_last_counted_replica_is_never_quarantined() {
    let m = Multi::new(2, copies(2));
    let (_, object, locs) = one_object(&m);
    // 两份都坏：没有一份当下通过，一份都不隔离，object 报告为丢失。
    for loc in &locs {
        m.controls[Multi::index_of(*loc)].overwrite_directly(object, b"garbage".to_vec());
    }
    let r = m.layer.check().unwrap();
    assert_eq!(r.lost, vec![object]);
    assert_eq!(r.quarantined_count, 0);
    assert!(m.quarantined().is_empty());
}

#[test]
fn a_bad_durable_replica_is_quarantined_when_the_good_one_is_a_cache_replica() {
    let m = Multi::new(3, copies(2));
    let (id, object, locs) = one_object(&m);
    // 好的那份是缓存副本，坏的是持久副本：隔离坏的，留下的缓存副本受保底份数保护。
    m.meta
        .with(|c| {
            Ok(c.execute(
                "UPDATE replica SET expire_at=?1 WHERE location_id=?2",
                rusqlite::params![(m.clock.now().0 + 1000) as i64, locs[1].0.as_slice()],
            )?)
        })
        .unwrap();
    m.controls[Multi::index_of(locs[0])].overwrite_directly(object, b"garbage".to_vec());
    assert_eq!(m.layer.check().unwrap().quarantined_count, 1);
    assert_eq!(m.quarantined().len(), 1);
    m.clock.advance(Duration::from_secs(3600));
    assert_eq!(m.layer.evict_expired().unwrap(), 0, "唯一算数的副本不淘汰");
    // 调和从缓存副本补出两份持久副本（不放在被隔离的那个存储位置上）。
    m.layer.reconcile().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    let now: Vec<LocationId> = m.replicas()[&object].iter().copied().collect();
    assert!(!now.contains(&locs[0]));
    let s = m.layer.placement_status(id).unwrap();
    assert!(s.clauses[0].have >= 1);
}
