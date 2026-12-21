//! 保留空间：可用空间不高于保留空间的存储位置不再接收新数据，整理可以占用其中一小部分。

use std::collections::BTreeSet;

use super::multi_location::{Multi, copies, copies_min, lid, spare_selector};
use crate::data::{BlobId, CompactOutcome, DataError};
use crate::placement::{MinCopies, Policy, ReplicaRequirementClause, Selector};

fn write(m: &Multi, data: &[u8]) -> (BlobId, Result<(), DataError>) {
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, data).unwrap();
    let r = m.flush(id);
    (id, r)
}

/// 每个 object 的副本所在的存储位置（下标）。
fn placed(m: &Multi) -> Vec<BTreeSet<usize>> {
    m.replicas()
        .values()
        .map(|locs| locs.iter().map(|l| Multi::index_of(*l)).collect())
        .collect()
}

#[test]
fn a_location_at_its_reserve_takes_no_new_data_however_much_is_free() {
    // loc0 空间多，但已经触到保留空间；loc1 空间少，没有设保留空间。
    let m = Multi::new(2, copies(1));
    m.edit_location(0, |l| {
        l.free = Some(10_000);
        l.reserve = 20_000;
    });
    m.edit_location(1, |l| l.free = Some(500));
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([1])]);
}

#[test]
fn an_object_goes_only_where_it_fits_above_the_reserve() {
    // object 最大 6 字节。loc0 的可用空间只比保留空间多 5 字节：放下这个 object 就会低于保留空间。
    let m = Multi::new(1, copies(1));
    m.edit_location(0, |l| {
        l.free = Some(1005);
        l.reserve = 1000;
    });
    let (id, r) = write(&m, b"abcdef");
    let err = r.unwrap_err();
    assert!(
        matches!(err, DataError::MinCopiesNotMet { no_space: true, .. }),
        "{err:?}"
    );
    // 多 6 字节正好放得下；更小的 object 也放得下。
    m.edit_location(0, |l| l.free = Some(1006));
    m.flush(id).unwrap();
    m.edit_location(0, |l| l.free = Some(1001));
    write(&m, b"a").1.unwrap();
    // 不知道可用空间时照旧放。
    m.edit_location(0, |l| l.free = None);
    write(&m, b"abcdef").1.unwrap();
}

#[test]
fn when_every_location_is_at_its_reserve_the_write_fails_for_lack_of_space_and_says_so() {
    let m = Multi::new(2, copies_min(1, 1));
    m.edit_location(0, |l| {
        l.free = Some(4 << 30);
        l.reserve = 5 << 30;
    });
    // 不保留、真的写满了的照旧说没有空间。
    m.edit_location(1, |l| l.free = Some(0));
    let (_, r) = write(&m, b"abcdef");
    let err = r.unwrap_err();
    assert_eq!(
        err,
        DataError::MinCopiesNotMet {
            need: 1,
            reached: 0,
            no_space: true,
            reason: "存储位置 loc0 触到保留空间（可用 4 GiB，保留 5 GiB）；存储位置 loc1 没有空间；没有设置备用存储位置".into(),
        }
    );
    assert_eq!(crate::naming::FsError::from(err).errno(), 28);
}

#[test]
fn the_reconciler_does_not_copy_onto_a_location_at_its_reserve_and_does_once_space_returns() {
    let m = Multi::new(2, copies_min(2, 1));
    m.edit_location(1, |l| {
        l.free = Some(100);
        l.reserve = 100;
    });
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    m.layer.reconcile().unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0])]);
    // 已有的副本照常算：触到保留空间不影响它满足条目。
    m.edit_location(0, |l| {
        l.free = Some(0);
        l.reserve = 100;
    });
    m.edit_location(1, |l| l.free = Some(1 << 20));
    m.layer.reconcile().unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    m.layer.reconcile().unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 1])]);
    m.check_consistent().unwrap();
}

#[test]
fn fallback_locations_at_their_reserve_are_not_used() {
    // 预期位置只有 loc0（`exp=y`），保底 2 份；备用存储位置是 loc1、loc2，loc1 空间多但触到了
    // 保留空间。
    let mut p = Policy::new(vec![ReplicaRequirementClause::n_of(
        1,
        Selector::tag("exp", "y"),
    )]);
    p.min_copies = MinCopies::of(2);
    let m = Multi::new(3, p);
    m.edit_location(0, |l| {
        l.tags.insert("exp".into(), "y".into());
    });
    m.mark_spare(1);
    m.mark_spare(2);
    m.set_fallback(Some(spare_selector()));
    m.edit_location(1, |l| {
        l.free = Some(50);
        l.reserve = 100;
    });
    m.edit_location(2, |l| l.free = Some(10));
    let (_, r) = write(&m, b"abcdef");
    r.unwrap();
    assert_eq!(placed(&m), vec![BTreeSet::from([0, 2])]);
    assert!(m.fallback_replicas().iter().all(|(_, l)| *l == lid(2)));
    // loc2 也触到保留空间：凑不够，写入失败，原因是空间。
    m.edit_location(2, |l| l.reserve = 10);
    let (_, r) = write(&m, b"abcdef");
    assert!(matches!(
        r,
        Err(DataError::MinCopiesNotMet { no_space: true, .. })
    ));
}

#[test]
fn compaction_may_use_a_quarter_of_the_reserve_but_writes_may_not() {
    // tile 16 字节，保留 1000 字节：整理可以占用 250 字节（大于一个 tile）。
    let m = Multi::new(1, copies(1));
    let id = m.layer.create().unwrap();
    // 一个 tile 里写成几个互相遮住的 slice，值得整理。
    for (off, data) in [(0, &b"aaaaaa"[..]), (2, b"bbbbbb"), (4, b"cccccc")] {
        m.layer.write_at(id, off, data).unwrap();
        m.flush(id).unwrap();
    }
    m.edit_location(0, |l| {
        l.free = Some(1000);
        l.reserve = 1000;
    });
    // 写入放不下了。
    let (_, r) = write(&m, b"x");
    assert!(matches!(
        r,
        Err(DataError::MinCopiesNotMet { no_space: true, .. })
    ));
    // 整理超出可以占用的部分时同样放不下：完整可见的 cccccc 原样保留，要重写的 aabb 是 4 字节，
    // 可用空间 753 时整理后会低于 750。
    m.edit_location(0, |l| l.free = Some(753));
    assert!(m.layer.compact_tile(id, 0, true).is_err());
    // 在可以占用的部分之内：照常整理，读出来不变。
    m.edit_location(0, |l| l.free = Some(754));
    assert_eq!(
        m.layer.compact_tile(id, 0, true).unwrap(),
        CompactOutcome::Compacted
    );
    assert_eq!(m.layer.read_at(id, 0, 10).unwrap(), b"aabbcccccc");
}
