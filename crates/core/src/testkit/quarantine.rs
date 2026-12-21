//! 被隔离的副本：不算数、读取不用、文件留着，它所在的存储位置上不再放那个 object 的新副本。

use std::time::Duration;

use super::multi_location::{Multi, cached, copies, lid};
use crate::clock::Clock;
use crate::data::{BlobId, DataError, QuarantineReason, Readable};
use crate::placement::DesiredState;
use crate::storage::{LocationId, ObjectId};

/// 写一个只有一个 object 的 blob，返回它、它的 object 和副本所在的存储位置。
fn one_object(m: &Multi) -> (BlobId, ObjectId, Vec<LocationId>) {
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (object, locs) = m.replicas().into_iter().next().unwrap();
    (id, object, locs.into_iter().collect())
}

/// 把 `loc` 上那份的文件写坏，再把记录标成被隔离。
fn damage_and_quarantine(m: &Multi, object: ObjectId, loc: LocationId) {
    m.controls[Multi::index_of(loc)].overwrite_directly(object, b"garbage".to_vec());
    m.quarantine(object, loc, QuarantineReason::Corrupt);
}

fn pending_deletes(m: &Multi) -> i64 {
    m.meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM gc_queue", [], |r| r.get(0))?))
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
    // 只有两个存储位置：没有别处可放，要求保持未满足，被隔离的文件没人动。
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
    }];
    damage_and_quarantine(&m, object, bad);
    assert_eq!(
        m.layer
            .copy_replica(object, info.stored_size, info.checksum, &sources, bad, None),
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
    assert_eq!(m.layer.cache_only_objects().unwrap().len(), 1);
    assert_eq!(m.layer.protected_cache_objects().unwrap().len(), 1);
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
fn check_and_verify_skip_quarantined_replicas() {
    let m = Multi::new(2, copies(2));
    let (id, object, locs) = one_object(&m);
    damage_and_quarantine(&m, object, locs[0]);
    // 整体检查不再读它，也不再把它报成损坏。
    let r = m.layer.check(false).unwrap();
    assert_eq!((r.checked, r.good), (1, 1));
    assert!(r.corrupt.is_empty() && r.missing.is_empty() && r.lost.is_empty());
    // 核对单个文件也一样。
    let runs = crate::data::VerifyRuns::default();
    let run = runs.begin(&m.layer, id).unwrap().expect("没有在核对");
    while run.step(&m.layer) {}
    let report = runs.report(&m.layer, id).unwrap();
    assert_eq!((report.replica_count, report.ok), (1, 1));
    assert!(report.problems.is_empty());
}
