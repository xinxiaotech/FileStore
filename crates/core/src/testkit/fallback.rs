//! 备用存储位置：预期位置和写缓存凑不够保底份数时，临时放副本的存储位置。

use std::collections::BTreeSet;

use super::multi_location::{Multi, lid, spare_selector};
use crate::data::{BlobId, DataError};
use crate::placement::{MinCopies, Policy, ReplicaRequirementClause, Selector};
use crate::storage::memory::Op;
use crate::storage::{LocationId, ObjectId, StorageError};

/// 预期位置：打了 `exp=y` 的存储位置里挑 `n` 份；保底 `min` 份（按存储位置计）。
fn expected(n: usize, min: usize) -> Policy {
    let mut p = Policy::new(vec![ReplicaRequirementClause::n_of(
        n,
        Selector::tag("exp", "y"),
    )]);
    p.min_copies = MinCopies::of(min);
    p
}

/// `n` 个存储位置，`exp` 里的打上 `exp=y`（预期位置），`spare` 里的打上 `spare=y`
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
    // 预期位置两份（0、1），保底 2 份，备用存储位置是 2。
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
    // 预期位置在 0、1、2 里挑两份，保底 2 份；备用存储位置是 3。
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
fn when_the_expected_placement_never_reaches_min_copies_every_write_uses_a_fallback_location() {
    // 预期位置一份、保底 2 份：按配置就凑不够，每次写入都放一份到备用存储位置。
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
    // 保底 2 份按 disk 计（0、1 在 a 盘，2、3 在 b 盘）。预期位置是 0 一份；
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
    p.expected_placement[0] = ReplicaRequirementClause::n_of(3, Selector::tag("exp", "y"));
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
