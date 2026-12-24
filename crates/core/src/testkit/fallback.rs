//! 备用存储位置：持久副本要求和写缓存凑不够保底份数时，临时放副本的存储位置。

use std::collections::BTreeSet;
use std::time::Duration;

use super::multi_location::{Multi, lid, spare_selector};
use crate::data::{BlobId, DataError, FallbackReason, QuarantineReason, QuarantineSelection};
use crate::placement::{
    CacheRequirement, DesiredState, MinCopies, Policy, ReplicaRequirementClause, Selector,
};
use crate::storage::memory::Op;
use crate::storage::{LocationId, ObjectId, StorageError};

/// 持久副本要求：打了 `exp=y` 的存储位置里挑 `n` 份；保底 `min` 份（按存储位置计）。
fn expected(n: usize, min: usize) -> Policy {
    let mut p = Policy::new(vec![ReplicaRequirementClause::n_of(
        n,
        Selector::tag("exp", "y"),
    )]);
    p.min_copies = MinCopies::of(min);
    p
}

/// `n` 个存储位置，`exp` 里的打上 `exp=y`（持久副本要求），`spare` 里的打上 `spare=y`
/// 并设为备用存储位置。
fn setup(n: usize, policy: Policy, exp: &[usize], spare: &[usize]) -> Multi {
    let m = Multi::new(n, policy);
    for &i in exp {
        m.edit_location(i, |l| {
            l.tags.insert("exp".into(), "y".into());
        });
    }
    for &i in spare {
        m.mark_spare(i);
    }
    if !spare.is_empty() {
        m.set_fallback(Some(spare_selector()));
    }
    m
}

fn write(m: &Multi, data: &[u8]) -> (BlobId, Result<(), DataError>) {
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, data).unwrap();
    let r = m.flush(id);
    (id, r)
}

/// 所有 object 的副本所在的存储位置（下标），按 object 排。
fn placed(m: &Multi) -> Vec<BTreeSet<usize>> {
    m.replicas()
        .values()
        .map(|locs| locs.iter().map(|l| Multi::index_of(*l)).collect())
        .collect()
}

/// 备用副本所在的存储位置（下标），按 object 排；没有备用副本的 object 不出现。
fn on_fallback(m: &Multi) -> Vec<(ObjectId, usize)> {
    m.fallback_replicas()
        .into_iter()
        .map(|(o, l): (ObjectId, LocationId)| (o, Multi::index_of(l)))
        .collect()
}

fn reason(r: Result<(), DataError>) -> String {
    match r {
        Err(DataError::MinCopiesNotMet { reason, .. }) => reason,
        other => panic!("应该凑不够保底份数：{other:?}"),
    }
}

#[test]
fn a_write_whose_expected_location_is_offline_puts_the_missing_copy_on_a_fallback_location() {
    // 持久副本要求两份（0、1），保底 2 份，备用存储位置是 2。
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    // 都在线：用不着备用存储位置。
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    assert!(on_fallback(&m).is_empty());

    // 1 离线：缺的那份写到备用存储位置，写入照样成功。
    m.set_offline(1, true);
    let (id, r) = write(&m, b"ghijkl");
    r.unwrap();
    let fallback = on_fallback(&m);
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback[0].1, 2);
    assert_eq!(
        m.replicas()[&fallback[0].0],
        BTreeSet::from([lid(0), lid(2)])
    );
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"ghijkl");
    m.reclaim_everything();
    m.check_consistent().unwrap();

    // 不设备用存储位置：写入失败，错误里说没有设置。
    m.set_fallback(None);
    let (_, r) = write(&m, b"mnopqr");
    assert!(reason(r).ends_with("存储位置 loc1 离线；没有设置备用存储位置"));
}

#[test]
fn a_failed_write_is_replaced_from_the_plan_before_a_fallback_location() {
    // 持久副本要求在 0、1、2 里挑两份，保底 2 份；备用存储位置是 3。
    let m = setup(4, expected(2, 2), &[0, 1, 2], &[3]);
    // 0 写失败：换规划里的 2 补写，不用备用存储位置。
    m.controls[0].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
    assert!(on_fallback(&m).is_empty());

    // 2 离线、0 又写失败：规划里没有别的了，换备用存储位置。
    m.set_offline(2, true);
    m.controls[0].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    let (_, r) = write(&m, b"ghijkl");
    r.unwrap();
    assert_eq!(
        on_fallback(&m).iter().map(|(_, i)| *i).collect::<Vec<_>>(),
        [3]
    );
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn when_the_durable_requirement_never_reaches_min_copies_every_write_uses_a_fallback_location() {
    // 持久副本要求一份、保底 2 份：按配置就凑不够，每次写入都放一份到备用存储位置。
    let m = setup(3, expected(1, 2), &[0, 1], &[2]);
    for data in [b"abcdef", b"ghijkl"] {
        let (_, r) = write(&m, data);
        r.unwrap();
    }
    let fallback = on_fallback(&m);
    assert_eq!(fallback.len(), 2);
    assert!(fallback.iter().all(|(_, i)| *i == 2));
    assert!(placed(&m).iter().all(|s| s.len() == 2));
}

#[test]
fn a_fallback_location_in_a_group_that_already_counts_is_not_used() {
    // 保底 2 份按 disk 计（0、1 在 a 盘，2、3 在 b 盘）。持久副本要求是 0 一份；
    // 1 和 2 都是备用存储位置，1 和 0 在同一块盘上，算不上第二份。
    let mut p = expected(1, 2);
    p.min_copies = MinCopies::of(2).counted_by("disk");
    let m = setup(4, p, &[0], &[1, 2]);
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 2])]);
    // 2 也离线：另一块盘上没有能写的备用存储位置，写入失败，什么都不留。
    m.set_offline(2, true);
    let (_, r) = write(&m, b"ghijkl");
    assert!(reason(r).contains("存储位置 loc2 离线"));
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(placed(&m).len(), 1);
}

#[test]
fn an_unusable_fallback_location_is_named_in_the_error_and_leaves_nothing_behind() {
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    m.set_offline(1, true);
    m.edit_location(2, |l| l.free = Some(0));
    let (id, r) = write(&m, b"abcdef");
    let err = r.unwrap_err();
    assert_eq!(
        err,
        DataError::MinCopiesNotMet {
            need: 2,
            reached: 1,
            no_space: false,
            reason: "存储位置 loc1 离线；存储位置 loc2 没有空间".into(),
        }
    );
    // 确定达不到时一份都不写；数据还在缓冲里。
    assert!(m.replicas().is_empty());
    assert_eq!(m.controls[0].object_count(), 0);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    // 选择器没有匹配任何存储位置：错误里说出来。
    m.set_fallback(Some(Selector::tag("spare", "typo")));
    let r = m.flush(id);
    assert!(reason(r).ends_with("没有存储位置符合备用存储位置 spare=typo"));
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn a_fallback_write_that_fails_too_fails_the_write_and_is_reclaimed() {
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    m.set_offline(1, true);
    m.controls[2].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    let (id, r) = write(&m, b"abcdef");
    assert!(reason(r).contains("存储位置 loc2 写入失败"));
    m.reclaim_everything();
    m.check_consistent().unwrap();
    // 再试一次就成了。
    m.flush(id).unwrap();
    assert_eq!(on_fallback(&m).len(), 1);
}

#[test]
fn the_fallback_copy_is_written_even_when_background_memory_is_full() {
    // 回报之后还在写的数据没有额度：只写达到保底份数必须的那几份，备用副本也是必须的。
    let mut p = expected(2, 2);
    p.durable_requirement[0] = ReplicaRequirementClause::n_of(3, Selector::tag("exp", "y"));
    let m = Multi::with_background_cap(4, p, 0);
    for i in [0, 1, 2] {
        m.edit_location(i, |l| {
            l.tags.insert("exp".into(), "y".into());
        });
    }
    m.mark_spare(3);
    m.set_fallback(Some(spare_selector()));
    m.set_offline(1, true);
    m.set_offline(2, true);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 3])]);
    assert_eq!(on_fallback(&m).len(), 1);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn compaction_while_an_expected_location_is_offline_also_uses_the_fallback_location() {
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    let id = m.layer.create().unwrap();
    for i in 0..4u8 {
        m.layer.write_at(id, u64::from(i), &[b'a' + i]).unwrap();
        m.flush(id).unwrap();
    }
    m.set_offline(1, true);
    assert!(m.layer.compact_blob(id, true).unwrap() > 0);
    m.layer.wait_background_writes();
    assert_eq!(m.layer.read_at(id, 0, 4).unwrap(), b"abcd");
    // 整理出的新 object 有一份在备用存储位置上。
    assert!(!on_fallback(&m).is_empty());
    assert!(placed(&m).iter().all(|s| s.len() == 2));
}

/// 只有一个 object 的 blob 的那个 object。
fn only_object(m: &Multi) -> ObjectId {
    let objects: Vec<ObjectId> = m.replicas().into_keys().collect();
    assert_eq!(objects.len(), 1);
    objects[0]
}

#[test]
fn reconcile_puts_a_lost_copy_on_a_fallback_location_and_eviction_takes_it_back_off() {
    // 持久副本要求两份（0、1），保底 2 份，备用存储位置是 2。
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    let object = only_object(&m);
    // 1 上那份丢了、被隔离：那里删掉它之前放不了新的，持久副本一时补不齐。
    m.controls[1].remove_directly(object);
    m.quarantine(object, lid(1), QuarantineReason::Missing);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback, r.failed), (1, 1, 0));
    assert!(r.protected_note().contains("1 份放到了备用存储位置"));
    assert_eq!(on_fallback(&m), vec![(object, 2)]);
    // 它受保底份数保护：淘汰、再调和都不动它。
    m.clock.advance(Duration::from_secs(100_000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback), (0, 0));

    // 用户删掉被隔离的那份：调和在 1 上补回持久副本，备用副本随后淘汰、回收。
    m.layer
        .delete_quarantined(&QuarantineSelection::These(vec![(object, lid(1))]))
        .unwrap();
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback), (1, 0));
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    m.reclaim_everything();
    assert!(on_fallback(&m).is_empty());
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn copies_written_to_a_fallback_location_move_back_when_the_expected_location_returns() {
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    m.set_offline(1, true);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(on_fallback(&m).len(), 1);
    // 离线期间调和、淘汰反复进行，什么都不变。
    for _ in 0..3 {
        let r = m.layer.reconcile().unwrap();
        assert_eq!((r.copied, r.removed), (0, 0));
        m.clock.advance(Duration::from_secs(3600));
        assert_eq!(m.layer.evict_expired().unwrap(), 0);
    }
    // 回来之后：复制到 1，备用副本淘汰；之后再调和、淘汰什么都不做。
    m.set_offline(1, false);
    m.run_like_the_daemon(Duration::from_secs(3600));
    assert!(on_fallback(&m).is_empty());
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(m.layer.reconcile().unwrap().copied, 0);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_fallback_replica_that_min_copies_always_needs_stays_and_is_not_renewed_by_reads() {
    // 持久副本要求一份、保底 2 份：备用副本一直要留着。备用存储位置同时也是读缓存的存储位置。
    let mut p = expected(1, 2);
    p.read_cache = Some(CacheRequirement {
        clauses: vec![ReplicaRequirementClause::n_of(1, spare_selector())],
        ttl: Duration::from_secs(100),
    });
    let m = setup(3, p, &[0, 1], &[2]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    let placed_at = expire_of(&m, lid(2));
    m.run_like_the_daemon(Duration::from_secs(5 * 24 * 3600));
    assert_eq!(on_fallback(&m).len(), 1);
    // 读取不给它续期：有效期仍是放下的时间。
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    m.layer.flush_touches();
    assert_eq!(expire_of(&m, lid(2)), placed_at);
    // 保底降到 1 份：不再需要它，下一次淘汰就去掉；之后的读取再按读缓存建一份。
    let mut p = expected(1, 1);
    p.read_cache = Some(CacheRequirement {
        clauses: vec![ReplicaRequirementClause::n_of(1, spare_selector())],
        ttl: Duration::from_secs(100),
    });
    m.set_policy(p);
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    assert!(on_fallback(&m).is_empty());
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.layer.run_cache_jobs(10), 1);
    assert!(on_fallback(&m).is_empty());
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 2])]);
}

#[test]
fn a_fallback_replica_the_plan_picks_becomes_durable() {
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    m.set_offline(1, true);
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    // 备用存储位置也进了持久副本要求：调和直接把那份转成持久副本，标记去掉。
    m.edit_location(2, |l| {
        l.tags.insert("exp".into(), "y".into());
    });
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback), (1, 0));
    assert!(on_fallback(&m).is_empty());
    assert_eq!(expire_of(&m, lid(2)), None);
}

#[test]
fn draining_moves_copies_that_min_copies_needs_to_a_fallback_location() {
    // 0、1 上各一份。之后持久副本要求一份、保底 2 份，排空 0：第二份持久副本放不下，
    // 备用存储位置 2 接下它，排空能完成。
    let m = setup(3, expected(2, 1), &[0, 1], &[]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    m.set_policy(expected(1, 2));
    m.edit_location(0, |l| l.desired = DesiredState::Drained);
    // 没有备用存储位置：那份留着，转成受保护的缓存副本。
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.protected), (0, 0, 1));
    // 设了备用存储位置：复制过去，排空中的那份随后淘汰。
    m.mark_spare(2);
    m.set_fallback(Some(spare_selector()));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback), (1, 1));
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    m.reclaim_everything();
    assert_eq!(m.controls[0].object_count(), 0);
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
    // 之后反复调和、淘汰都不再动它。
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");

    // 排空中的是持久副本、设了备用存储位置：同一轮里复制过去并移除它。
    let m = setup(3, expected(2, 1), &[0, 1], &[2]);
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    m.set_policy(expected(1, 2));
    m.edit_location(0, |l| l.desired = DesiredState::Drained);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback, r.removed, r.protected), (1, 1, 1, 0));
    m.reclaim_everything();
    assert_eq!(m.controls[0].object_count(), 0);
    m.check_consistent().unwrap();
}

#[test]
fn a_draining_replica_goes_to_a_fallback_location_even_while_the_durable_requirement_is_short() {
    // 持久副本要求要两份，排空 0 之后只剩 1 一个符合条件的存储位置：条目凑不满，但保底份数要的
    // 那份照样搬到备用存储位置 2，排空能完成。
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    m.edit_location(0, |l| l.desired = DesiredState::Drained);
    let r = m.layer.reconcile().unwrap();
    assert_eq!(
        (r.copied, r.fallback, r.removed, r.protected, r.unsatisfied),
        (1, 1, 1, 0, 1)
    );
    m.reclaim_everything();
    assert_eq!(m.controls[0].object_count(), 0);
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
    // 之后反复调和、淘汰都不再动它。
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_draining_replica_goes_to_a_fallback_location_when_spreading_leaves_the_clause_short() {
    // 两份分散在不同的 disk 上，保底 2 份（按存储位置计）。0（disk=a）、1（disk=b）各一份，
    // 2 也是 disk=a，同时是备用存储位置。排空 1：条目凑不出第二个 disk，但 0 和 2 够保底份数。
    let mut p = Policy::new(vec![
        ReplicaRequirementClause::n_of(2, Selector::tag("exp", "y")).spread_over("disk"),
    ]);
    p.min_copies = MinCopies::of(2);
    let m = setup(3, p, &[0, 1, 2], &[2]);
    for (i, disk) in [(0, "a"), (1, "b"), (2, "a")] {
        m.edit_location(i, |l| {
            l.tags.insert("disk".into(), disk.into());
        });
    }
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    m.edit_location(1, |l| l.desired = DesiredState::Drained);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback, r.removed), (1, 1, 1));
    m.reclaim_everything();
    assert_eq!(m.controls[1].object_count(), 0);
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 2])]);
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_draining_replica_is_not_dropped_below_min_copies_when_no_fallback_location_can_take_it() {
    // 条目凑不满、备用存储位置离线：排空中的那份不移除，原样留着。
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    m.set_offline(2, true);
    m.edit_location(0, |l| l.desired = DesiredState::Drained);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.protected), (0, 0, 0));
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    assert_eq!(m.layer.drain_blockers(lid(0)).unwrap().waits.unplaced.0, 1);
    m.check_consistent().unwrap();
}

/// `loc` 上那份副本的到期时间。
fn expire_of(m: &Multi, loc: LocationId) -> Option<i64> {
    m.meta
        .with(|c| {
            Ok(c.query_row(
                "SELECT expire_at FROM replica WHERE location_id=?1",
                rusqlite::params![loc.0.as_slice()],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

#[test]
fn the_placement_status_lists_fallback_replicas_and_says_why() {
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    m.set_offline(1, true);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    let s = m.layer.placement_status(id).unwrap();
    assert_eq!(s.fallback_object_count, 1);
    assert_eq!(
        s.fallback_reason,
        Some(FallbackReason::Unavailable(vec![lid(1)]))
    );
    let on_spare: Vec<_> = s.replicas.iter().filter(|r| r.fallback).collect();
    assert_eq!(on_spare.len(), 1);
    assert!(on_spare[0].cache && on_spare[0].location == lid(2));
    // 放下的时间就是它的有效期；别的副本没有。
    assert_eq!(
        on_spare[0].placed_at,
        expire_of(&m, lid(2)).map(|t| t as u64)
    );
    assert!(on_spare[0].placed_at.is_some());
    assert!(
        s.replicas
            .iter()
            .filter(|r| !r.fallback)
            .all(|r| r.placed_at.is_none())
    );
    // 备用副本也算进保底份数，算作缓存副本补上的那一份。
    assert_eq!((s.min_copies.have, s.min_copies.cache), (2, 1));
    assert_eq!(m.layer.survey().unwrap().fallback, (1, 6));
    // 存储结构里每份副本也标出来。
    let tile = m.layer.tile_detail(id, 0).unwrap();
    assert!(
        tile.objects[0]
            .replicas
            .iter()
            .any(|r| r.fallback && r.location == lid(2))
    );

    // 持久副本补齐、还没淘汰：等下一次淘汰。
    m.set_offline(1, false);
    m.layer.reconcile().unwrap();
    let s = m.layer.placement_status(id).unwrap();
    assert_eq!(s.fallback_reason, Some(FallbackReason::Settled));
    m.layer.evict_expired().unwrap();
    let s = m.layer.placement_status(id).unwrap();
    assert_eq!((s.fallback_object_count, s.fallback_reason), (0, None));
    assert_eq!(m.layer.survey().unwrap().fallback, (0, 0));

    // 按配置就凑不够。
    m.set_policy(expected(1, 2));
    let (id, r) = write(&m, b"ghijkl");
    r.unwrap();
    let s = m.layer.placement_status(id).unwrap();
    assert_eq!(s.fallback_reason, Some(FallbackReason::ByConfiguration));
}

#[test]
fn an_unexpired_cache_replica_on_a_drained_location_does_not_make_the_fallback_copy_repeat() {
    // 持久副本要求一份（0），读缓存在 1（rc=y），备用存储位置是 2。排空 1 时那里的缓存副本
    // 还没到期：它不等有效期就被淘汰，备用副本只复制一次，读取也不让它留下来。
    let mut p = expected(1, 1);
    let rc = CacheRequirement {
        clauses: vec![ReplicaRequirementClause::n_of(1, Selector::tag("rc", "y"))],
        ttl: Duration::from_secs(7 * 24 * 3600),
    };
    p.read_cache = Some(rc.clone());
    let m = setup(3, p.clone(), &[0], &[2]);
    m.edit_location(1, |l| {
        l.tags.insert("rc".into(), "y".into());
    });
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.layer.run_cache_jobs(10), 1);
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    // 保底 2 份，排空 1（那里是一份还没到期的读缓存副本）。
    let mut p2 = expected(1, 2);
    p2.read_cache = Some(rc);
    m.set_policy(p2);
    m.edit_location(1, |l| l.desired = DesiredState::Drained);
    let mut copies = Vec::new();
    let mut evictions = Vec::new();
    for _ in 0..4 {
        let r = m.layer.reconcile().unwrap();
        copies.push(r.fallback);
        assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
        m.layer.flush_touches();
        m.clock.advance(Duration::from_secs(60));
        evictions.push(m.layer.evict_expired().unwrap());
        m.reclaim_everything();
    }
    assert_eq!((copies, evictions), (vec![1, 0, 0, 0], vec![1, 0, 0, 0]));
    assert_eq!(m.controls[1].object_count(), 0);
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 2])]);
    m.check_consistent().unwrap();
}

#[test]
fn the_fallback_reason_names_only_locations_that_keep_this_object_short() {
    // 持久副本要求在 0、1、3 里挑两份，保底 2 份；备用存储位置是 2。3 排空中，1 离线：
    // 原因里只有 1，排空中的 3 本来就不在规划里。
    let m = setup(4, expected(2, 2), &[0, 1, 3], &[2]);
    m.edit_location(3, |l| l.desired = DesiredState::Drained);
    m.set_offline(1, true);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    let s = m.layer.placement_status(id).unwrap();
    assert_eq!(
        s.fallback_reason,
        Some(FallbackReason::Unavailable(vec![lid(1)]))
    );
    // 1 回来、调和补上：3 改成离线也和这个文件无关，备用副本等下一次淘汰。
    m.set_offline(1, false);
    m.edit_location(3, |l| l.desired = DesiredState::Enabled);
    m.set_offline(3, true);
    m.layer.reconcile().unwrap();
    let s = m.layer.placement_status(id).unwrap();
    assert_eq!(s.fallback_reason, Some(FallbackReason::Settled));
}

#[test]
fn a_failed_planned_copy_uses_a_fallback_location_only_when_min_copies_is_short() {
    // 持久副本要求在 0、1、3 里挑两份，保底 2 份；备用存储位置是 2。
    let m = setup(4, expected(2, 2), &[0, 1, 3], &[2]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    let object = only_object(&m);
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);

    // 1 上那份丢了、被隔离，规划改往 3 复制，这一轮失败：只剩一份，不等下一轮，往备用存储位置放。
    m.controls[1].remove_directly(object);
    m.quarantine(object, lid(1), QuarantineReason::Missing);
    m.controls[3].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    // 有一份复制失败的 object 整个算失败，结果里不分开计数，所以直接看副本。
    assert_eq!(m.layer.reconcile().unwrap().failed, 1);
    assert_eq!(on_fallback(&m), vec![(object, 2)]);
    // 下一轮复制到 3，备用副本随后淘汰。
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback, r.failed), (1, 0, 0));
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    m.reclaim_everything();
    assert!(on_fallback(&m).is_empty());
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 3])]);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");

    // 排空 0、规划往 1 的复制这一轮失败：0 上那份还算数，够保底份数，这一轮不往备用存储位置放，
    // 也不移除它；下一轮复制成了再移除。
    m.layer
        .delete_quarantined(&QuarantineSelection::These(vec![(object, lid(1))]))
        .unwrap();
    m.edit_location(0, |l| l.desired = DesiredState::Drained);
    m.controls[1].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    assert_eq!(m.layer.reconcile().unwrap().failed, 1);
    assert!(on_fallback(&m).is_empty());
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 3])]);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback, r.removed, r.failed), (1, 0, 1, 0));
    m.reclaim_everything();
    assert!(on_fallback(&m).is_empty());
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 3])]);
    m.check_consistent().unwrap();
}

/// 排空第 `i` 个存储位置；`fallback` 是这次排空可不可以用备用存储位置。
fn drain(m: &Multi, i: usize, fallback: bool) {
    m.edit_location(i, |l| {
        l.desired = DesiredState::Drained;
        l.drain_fallback = fallback;
    });
}

#[test]
fn a_drain_without_fallback_keeps_what_min_copies_needs_and_completes_once_fallback_is_allowed() {
    // 持久副本要求两份（0、1），保底 2 份，备用存储位置是 2。排空 0、不用备用存储位置：持久副本要求
    // 放不下第二份，0 上那份原样留着，什么都不放到 2 上。
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    drain(&m, 0, false);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback, r.removed, r.protected), (0, 0, 0, 0));
    // 调和、淘汰、回收反复进行：0 上那份一直留着，备用存储位置上一直没有；排空等着的就是它。
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    assert!(on_fallback(&m).is_empty());
    assert_eq!(m.controls[2].object_count(), 0);
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    assert_eq!(
        m.layer.drain_blockers(lid(0)).unwrap().waits.unplaced,
        (1, stored_size(&m))
    );
    assert_eq!(m.layer.drain_blockers(lid(0)).unwrap().protected, (0, 0));
    m.check_consistent().unwrap();

    // 重新排空、这次可以用备用存储位置：复制到 2，同一轮移除 0 上那份，排空完成。
    drain(&m, 0, true);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback, r.removed), (1, 1, 1));
    m.reclaim_everything();
    assert_eq!(m.controls[0].object_count(), 0);
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
    assert_eq!(m.layer.drain_blockers(lid(0)).unwrap().protected, (0, 0));
    assert_eq!(
        m.layer.drain_blockers(lid(0)).unwrap().waits.unplaced,
        (0, 0)
    );
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_drain_without_fallback_moves_what_the_durable_requirement_can_take() {
    // 持久副本要求在 0、1、2 里挑两份，保底 2 份；备用存储位置是 3。排空 0、不用备用存储位置：
    // 别处放得下，照常搬走，排空完成，用不着备用存储位置。
    let m = setup(4, expected(2, 2), &[0, 1, 2], &[3]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    let from = *placed(&m)[0].iter().next().unwrap();
    drain(&m, from, false);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback, r.removed), (1, 0, 1));
    m.reclaim_everything();
    assert_eq!(m.controls[from].object_count(), 0);
    assert!(on_fallback(&m).is_empty());
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_drain_without_fallback_does_not_lean_on_a_fallback_replica_that_is_already_there() {
    // 持久副本要求在 0、1 里挑一份，保底 2 份：每次写入一份是持久副本，一份在备用存储位置 2。
    let m = setup(3, expected(1, 2), &[0, 1], &[2]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    let from = *placed(&m)[0].iter().find(|&&i| i != 2).unwrap();
    let other = 1 - from;
    assert_eq!(on_fallback(&m).len(), 1);
    // 排空它、不用备用存储位置：持久副本搬到另一个存储位置，但它不靠已有的备用副本凑够保底
    // 份数而去掉，转成受保护的缓存副本留着；备用副本这时多余了，淘汰时去掉。
    drain(&m, from, false);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.fallback, r.removed, r.protected), (1, 0, 0, 1));
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    m.reclaim_everything();
    assert!(on_fallback(&m).is_empty());
    assert_eq!(placed(&m), vec![BTreeSet::from([from, other])]);
    assert_eq!(m.layer.drain_blockers(lid(from)).unwrap().protected.0, 1);
    m.check_consistent().unwrap();

    // 改成可以用：放回备用存储位置，排空中的那份淘汰。
    drain(&m, from, true);
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    m.reclaim_everything();
    assert_eq!(m.controls[from].object_count(), 0);
    assert_eq!(placed(&m), vec![BTreeSet::from([other, 2])]);
    assert_eq!(on_fallback(&m).len(), 1);
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_drain_keeps_a_replica_the_durable_requirement_cannot_take_when_no_fallback_is_set() {
    // 持久副本要求两份（0、1），保底 1 份，没有设置备用存储位置。排空 0：别处放不下第二份，
    // 去掉它也还够保底份数，但它是策略要的那份：留在 0 上，排空不完成。
    let m = setup(2, expected(2, 1), &[0, 1], &[]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    drain(&m, 0, true);
    let r = m.layer.reconcile().unwrap();
    assert_eq!(
        (r.copied, r.removed, r.protected, r.unsatisfied),
        (0, 0, 0, 1)
    );
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    m.reclaim_everything();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    // 排空等着的就是它：别处放不下，不是受保护的缓存副本。
    assert_eq!(
        m.layer.drain_blockers(lid(0)).unwrap().waits.unplaced,
        (1, stored_size(&m))
    );
    assert_eq!(m.layer.drain_blockers(lid(0)).unwrap().protected, (0, 0));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

/// 唯一一个 object 存下的大小。
fn stored_size(m: &Multi) -> u64 {
    m.layer
        .object_info(only_object(m))
        .unwrap()
        .unwrap()
        .stored_size
}

#[test]
fn a_drain_keeps_a_replica_the_durable_requirement_cannot_take_and_min_copies_does_not_need() {
    // 同上，设置了备用存储位置 2：排空时可以用也好、不可以也好，保底份数不缺，
    // 备用存储位置不接它，它留在 0 上。
    for fallback in [true, false] {
        let m = setup(3, expected(2, 1), &[0, 1], &[2]);
        let (_, r) = write(&m, b"abcdef");
        r.unwrap();
        assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
        drain(&m, 0, fallback);
        m.run_like_the_daemon(Duration::from_secs(24 * 3600));
        m.reclaim_everything();
        assert_eq!(
            placed(&m),
            vec![BTreeSet::from([0, 1])],
            "fallback={fallback}"
        );
        assert!(on_fallback(&m).is_empty());
        assert_eq!(m.layer.drain_blockers(lid(0)).unwrap().waits.unplaced.0, 1);
        m.check_consistent().unwrap();
    }
}

#[test]
fn a_drain_waits_for_an_unreachable_copy_elsewhere_and_says_which() {
    // 持久副本要求在 0、1、2 里挑两份，副本在 0、1 上。1 离线，排空 0：第二份复制到 2，但 1 上那份
    // 读得到之前，0 上那份不移除。
    let m = setup(3, expected(2, 1), &[0, 1, 2], &[]);
    m.set_offline(2, true);
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    m.set_offline(2, false);
    m.set_offline(1, true);
    drain(&m, 0, true);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed), (1, 0));
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1, 2])]);
    let waits = m.layer.drain_blockers(lid(0)).unwrap().waits;
    assert_eq!(waits.unplaced, (0, 0));
    assert_eq!(waits.unreachable, (1, stored_size(&m)));
    assert_eq!(waits.unreachable_at, BTreeSet::from([lid(1)]));
    // 1 回来：没有挡着的了，移除，排空完成。
    m.set_offline(1, false);
    assert_eq!(
        m.layer.drain_blockers(lid(0)).unwrap().waits,
        Default::default()
    );
    assert_eq!(m.layer.reconcile().unwrap().removed, 1);
    m.reclaim_everything();
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
}

#[test]
fn a_drain_tells_apart_what_is_stuck_because_it_was_named() {
    let named = |ids: &[usize]| {
        let selector = Selector::named(ids.iter().map(|i| lid(*i)));
        vec![crate::placement::ReplicaRequirementClause::n_of(
            1, selector,
        )]
    };
    let m = setup(3, Policy::new(named(&[0])), &[], &[]);
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    drain(&m, 0, true);
    m.layer.reconcile().unwrap();
    let waits = m.layer.drain_blockers(lid(0)).unwrap().waits;
    assert_eq!((waits.unplaced.0, waits.named), (1, waits.unplaced));
    assert_eq!(waits.named_placements, [named(&[0])]);
    // 点名的里面还有别的、只是离线：是离线挡着，不说是点名的缘故。
    m.set_policy(Policy::new(named(&[0, 1])));
    m.set_offline(1, true);
    let waits = m.layer.drain_blockers(lid(0)).unwrap().waits;
    assert_eq!((waits.unplaced.0, waits.named), (1, (0, 0)));
    assert!(waits.named_placements.is_empty());
    m.set_offline(1, false);
    assert_eq!(m.layer.reconcile().unwrap().removed, 1);
}

#[test]
fn a_drain_keeps_a_replica_that_fits_nowhere_because_of_its_size() {
    // 2 还有空间，但放不下这么大的 object：调和不往那里放，也算放不下。
    let m = setup(3, expected(2, 1), &[0, 1, 2], &[]);
    m.set_offline(2, true);
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    m.set_offline(2, false);
    m.edit_location(2, |l| l.free = Some(stored_size(&m) - 1));
    drain(&m, 0, true);
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    assert_eq!(m.layer.drain_blockers(lid(0)).unwrap().waits.unplaced.0, 1);
}

#[test]
fn a_drain_keeps_a_replica_whose_only_target_is_full() {
    // 持久副本要求在 0、1、2 里挑两份，保底 1 份。副本在 0、1 上，2 写满了。排空 0：
    // 唯一能去的 2 放不下，0 上那份留着。
    let m = setup(3, expected(2, 1), &[0, 1, 2], &[]);
    m.set_offline(2, true);
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    m.set_offline(2, false);
    m.layer.reconcile().unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    m.edit_location(2, |l| l.free = Some(0));
    drain(&m, 0, true);
    m.layer.reconcile().unwrap();
    m.reclaim_everything();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    assert_eq!(m.layer.drain_blockers(lid(0)).unwrap().waits.unplaced.0, 1);
    // 2 腾出空间：不再算放不下，搬过去，排空完成。
    m.edit_location(2, |l| l.free = None);
    assert_eq!(m.layer.drain_blockers(lid(0)).unwrap().waits.unplaced.0, 0);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed), (1, 1));
    m.reclaim_everything();
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
    m.check_consistent().unwrap();
}

/// 像常驻进程那样调和、淘汰、回收 `rounds` 轮（每轮过十分钟），返回这期间新建的副本数和
/// 去掉的副本数（调和移除的加上淘汰的）。
fn settle(m: &Multi, rounds: usize) -> (usize, usize) {
    let (mut copied, mut dropped) = (0, 0);
    for _ in 0..rounds {
        m.clock.advance(Duration::from_secs(600));
        let r = m.layer.reconcile().unwrap();
        copied += r.copied;
        dropped += r.removed;
        dropped += m.layer.evict_expired().unwrap();
        m.layer.reclaim().unwrap();
    }
    (copied, dropped)
}

#[test]
fn cancelling_a_drain_and_draining_again_with_fallback_moves_nothing_twice() {
    // 详情里教的做法：不用备用存储位置的排空停住之后，取消排空、勾着再排空一次。取消期间
    // 调和照常进行，不能把留着的副本搬来搬去：每份只搬一次。
    //
    // 一、受保护的缓存副本：持久副本要求在 0、1 里挑一份，保底 2 份，备用存储位置是 2。
    let m = setup(3, expected(1, 2), &[0, 1], &[2]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    let from = *placed(&m)[0].iter().find(|&&i| i != 2).unwrap();
    let other = 1 - from;
    drain(&m, from, false);
    // 持久副本搬到另一个存储位置，排空中的那份转成受保护的缓存副本，多余的备用副本淘汰。
    assert_eq!(settle(&m, 12), (1, 1));
    assert_eq!(placed(&m), vec![BTreeSet::from([from, other])]);
    assert_eq!(m.layer.drain_blockers(lid(from)).unwrap().protected.0, 1);
    m.edit_location(from, |l| l.desired = DesiredState::Enabled);
    assert_eq!(settle(&m, 12), (0, 0), "取消排空之后什么都不该动");
    assert_eq!(placed(&m), vec![BTreeSet::from([from, other])]);
    drain(&m, from, true);
    assert_eq!(settle(&m, 12), (1, 1));
    assert_eq!(placed(&m), vec![BTreeSet::from([other, 2])]);
    assert_eq!(settle(&m, 12), (0, 0));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");

    // 二、别处放不下的持久副本：持久副本要求两份（0、1），保底 2 份，备用存储位置是 2。
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    let (id, r) = write(&m, b"abcdef");
    r.unwrap();
    drain(&m, 0, false);
    assert_eq!(settle(&m, 12), (0, 0));
    m.edit_location(0, |l| l.desired = DesiredState::Enabled);
    assert_eq!(settle(&m, 12), (0, 0), "取消排空之后什么都不该动");
    drain(&m, 0, true);
    assert_eq!(settle(&m, 12), (1, 1));
    assert_eq!(placed(&m), vec![BTreeSet::from([1, 2])]);
    assert_eq!(settle(&m, 12), (0, 0));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn draining_with_a_fallback_location_keeps_the_good_replicas_while_another_location_is_paused() {
    // 0、1 上各一份，保底 2 份。1 上的文件都不见了，检查之后 1 暂停了自动修复，那些副本
    // 暂缓修复。这时排空 0：1 上暂缓修复的副本不能当保底，0 上的好副本不能因此移除。
    let m = setup(3, expected(2, 2), &[0, 1], &[2]);
    let ids: Vec<BlobId> = (0..12)
        .map(|i| {
            let (id, r) = write(&m, format!("abcdef{i:02}").as_bytes());
            r.unwrap();
            id
        })
        .collect();
    let n = m.replicas().len();
    for o in m.replicas().keys() {
        assert!(m.controls[1].remove_directly(*o));
    }
    assert_eq!(m.layer.check().unwrap().paused, vec![lid(1)]);
    m.edit_location(0, |l| l.desired = DesiredState::Drained);
    m.run_like_the_daemon(Duration::from_secs(24 * 3600));
    assert_eq!(m.controls[0].object_count(), n, "排空移除了好副本");
    for id in &ids {
        assert_eq!(m.layer.read_at(*id, 0, 8).unwrap().len(), 8);
    }
}
