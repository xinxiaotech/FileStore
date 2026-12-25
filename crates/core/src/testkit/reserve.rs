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
    // 还没触到保留空间：说的是放下之后会低于它。
    assert!(
        err.to_string()
            .contains("存储位置 loc0 放下之后会低于保留空间（可用 1005 B，保留 1000 B）"),
        "{err}"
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
    // 持久副本要求只有 loc0（`exp=y`），保底 2 份；备用存储位置是 loc1、loc2，loc1 空间多但触到了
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

/// 每个存储位置上的副本数（下标）。
fn count_on(m: &Multi, i: usize) -> usize {
    m.replicas()
        .values()
        .filter(|locs| locs.contains(&lid(i)))
        .count()
}

#[test]
fn hitting_the_reserve_evicts_cache_replicas_oldest_first_but_never_protected_ones() {
    // 写缓存在 a 盘（loc0、loc1），持久副本在 b 盘；写入只写写缓存。loc1 设成只读，写缓存都在 loc0。
    let m = Multi::new(4, super::multi_location::cached(false, true));
    m.edit_location(1, |l| l.desired = crate::placement::DesiredState::ReadOnly);
    // 按写入的先后记下 object：先写的缓存副本先到期。
    let mut objects = Vec::new();
    for data in [b"aaaaaa", b"bbbbbb", b"cccccc"] {
        let before = m.replicas();
        write(&m, data).1.unwrap();
        objects.extend(m.replicas().into_keys().filter(|o| !before.contains_key(o)));
        m.clock.advance(std::time::Duration::from_secs(1));
    }
    assert_eq!(objects.len(), 3);
    // 调和补上持久副本：这三份缓存副本不再受保护。
    m.layer.reconcile().unwrap();
    assert!(
        m.replicas()
            .values()
            .all(|locs| locs.contains(&lid(0)) && locs.len() == 2)
    );
    // 第四份还没有持久副本：它的缓存副本受保底份数保护。
    write(&m, b"dddddd").1.unwrap();
    assert_eq!(count_on(&m, 0), 4);

    // 没触到保留空间时不淘汰。
    m.edit_location(0, |l| {
        l.free = Some(41);
        l.reserve = 40;
    });
    assert_eq!(
        m.layer
            .evict_for_space_with(&mut |_, _| true)
            .unwrap()
            .evicted,
        0
    );
    // 触到了：要腾出 10 字节（保留 40，余量 10），先淘汰到期早的两份（各 6 字节）。
    m.edit_location(0, |l| l.free = Some(40));
    let r = m.layer.evict_with(&mut |_, _| true).unwrap();
    assert_eq!((r.evicted, r.for_space), (2, 2));
    assert!(
        r.message().contains("腾出空间淘汰了 2 份"),
        "{}",
        r.message()
    );
    let left: Vec<_> = m
        .replicas()
        .into_iter()
        .filter(|(_, locs)| locs.contains(&lid(0)))
        .map(|(o, _)| o)
        .collect();
    // 留下的是最晚写的那份和受保护的那份。
    assert_eq!(left.len(), 2);
    assert!(!left.contains(&objects[0]) && !left.contains(&objects[1]));
    assert!(left.contains(&objects[2]));
    // 文件还没删，可用空间没有回升，loc0 照样不接收新数据。
    m.edit_location(1, |l| l.desired = crate::placement::DesiredState::Enabled);
    write(&m, b"eeeeee").1.unwrap();
    let newest = m.replicas();
    assert_eq!(count_on(&m, 0), 2, "新数据没有放到 loc0：{newest:?}");
    // 已经等着回收的算在里面：不再多淘汰。
    assert_eq!(m.layer.evict_with(&mut |_, _| true).unwrap().evicted, 0);
    // 即使还差很多，受保护的那份也不淘汰（剩下的两份里一份受保护）。
    m.edit_location(0, |l| l.reserve = 1 << 20);
    m.layer.evict_with(&mut |_, _| true).unwrap();
    assert_eq!(count_on(&m, 0), 1);
    // 回收删掉文件、可用空间回到保留空间之上，又接收新数据。
    m.reclaim_everything();
    m.edit_location(0, |l| {
        l.reserve = 40;
        l.free = Some(1000);
    });
    m.edit_location(1, |l| l.desired = crate::placement::DesiredState::ReadOnly);
    write(&m, b"ffffff").1.unwrap();
    assert_eq!(count_on(&m, 0), 2);
    m.check_consistent().unwrap();
}

/// 只报告固定空间的存储位置，用来看报告给 `df` 的数。
struct FixedSpace(crate::storage::Stat);

impl crate::storage::ObjectStore for FixedSpace {
    fn put(
        &self,
        _: crate::storage::ObjectId,
        _: &[u8],
    ) -> Result<(), crate::storage::StorageError> {
        Ok(())
    }
    fn get(&self, _: crate::storage::ObjectId) -> Result<Vec<u8>, crate::storage::StorageError> {
        Err(crate::storage::StorageError::NotFound)
    }
    fn delete(&self, _: crate::storage::ObjectId) -> Result<(), crate::storage::StorageError> {
        Ok(())
    }
    fn stat(&self) -> Result<crate::storage::Stat, crate::storage::StorageError> {
        Ok(self.0)
    }
    fn limits(&self) -> crate::storage::Limits {
        crate::storage::Limits {
            min: 0,
            max: u64::MAX,
            preferred: 1 << 20,
        }
    }
    fn capabilities(&self) -> crate::storage::Capabilities {
        crate::storage::Capabilities::default()
    }
    fn identity(&self) -> Result<Option<crate::storage::LocationId>, crate::storage::StorageError> {
        Ok(None)
    }
    fn init(&self, _: crate::storage::LocationId) -> Result<(), crate::storage::StorageError> {
        Ok(())
    }
    fn close(&self) -> Result<(), crate::storage::StorageError> {
        Ok(())
    }
}

struct FixedView(Vec<crate::placement::LocationInfo>);

impl crate::placement::Locations for FixedView {
    fn locations(&self) -> Vec<crate::placement::LocationInfo> {
        self.0.clone()
    }
}

#[test]
fn the_space_reported_to_df_counts_what_can_take_data_less_the_reserve_and_each_file_system_once() {
    use crate::placement::{DesiredState, LocationInfo, ObservedState};
    use crate::storage::Stat;
    let stat = |total, free, filesystem| Stat {
        total: Some(total),
        free: Some(free),
        filesystem,
        reclaimable: None,
        merge: None,
    };
    // (存储位置的状态, 报告的空间, 保留空间)
    type Case = (&'static str, Box<dyn Fn(&mut LocationInfo)>, Stat, u64);
    let cases: Vec<Case> = vec![
        // 两个在同一个文件系统上：只算一次，扣较小的保留空间。
        ("a", Box::new(|_| {}), stat(1000, 600, Some(7)), 100),
        ("b", Box::new(|_| {}), stat(1000, 600, Some(7)), 50),
        // 触到保留空间：总空间算，可用空间是 0。
        ("c", Box::new(|_| {}), stat(500, 30, None), 40),
        // 不能接收新数据的都不算。
        (
            "ro",
            Box::new(|l| l.desired = DesiredState::ReadOnly),
            stat(1 << 20, 1 << 20, None),
            0,
        ),
        (
            "drain",
            Box::new(|l| l.desired = DesiredState::Drained),
            stat(1 << 20, 1 << 20, None),
            0,
        ),
        (
            "down",
            Box::new(|l| l.desired = DesiredState::Offline),
            stat(1 << 20, 1 << 20, None),
            0,
        ),
        (
            "gone",
            Box::new(|l| l.observed = ObservedState::Offline),
            stat(1 << 20, 1 << 20, None),
            0,
        ),
        // 给不出空间的不算。
        ("unknown", Box::new(|_| {}), Stat::default(), 0),
        // 不在同一个文件系统上的各算各的；不按份数折算。
        ("d", Box::new(|_| {}), stat(2000, 900, Some(8)), 0),
    ];
    let meta = std::sync::Arc::new(crate::meta::Meta::open_memory().unwrap());
    meta.init(16, 0).unwrap();
    let mut stores: Vec<(
        crate::storage::LocationId,
        std::sync::Arc<dyn crate::storage::ObjectStore>,
    )> = Vec::new();
    let mut infos = Vec::new();
    for (i, (name, edit, st, reserve)) in cases.into_iter().enumerate() {
        let mut l = LocationInfo::new(lid(i), name);
        l.free = st.free;
        l.reserve = reserve;
        edit(&mut l);
        infos.push(l);
        stores.push((lid(i), std::sync::Arc::new(FixedSpace(st))));
    }
    let layer = crate::data::DataLayer::new(
        meta,
        stores,
        std::sync::Arc::new(crate::clock::ManualClock::new(crate::clock::Timestamp(1))),
        crate::data::Options::default(),
    )
    .unwrap()
    .with_locations(std::sync::Arc::new(FixedView(infos)));
    assert_eq!(layer.capacity(), (1000 + 500 + 2000, 550 + 900));
}

#[test]
fn a_copy_in_progress_is_not_counted_as_space_about_to_be_freed() {
    // 读缓存在 a 盘（loc0、loc1），持久副本在 b 盘。loc1 设成只读，读缓存都建在 loc0。
    let m = Multi::new(4, super::multi_location::cached(true, false));
    m.edit_location(1, |l| l.desired = crate::placement::DesiredState::ReadOnly);
    let mut blobs = Vec::new();
    for data in [b"aaaaaa", b"bbbbbb", b"cccccc"] {
        let (id, r) = write(&m, data);
        r.unwrap();
        blobs.push(id);
    }
    // 读前两个：loc0 上建出两份读缓存副本。
    for id in &blobs[..2] {
        m.layer.read_at(*id, 0, 6).unwrap();
    }
    assert!(m.layer.run_cache_jobs(10) > 0);
    assert_eq!(count_on(&m, 0), 2);
    // 读第三个，往 loc0 复制的那一份停在写入上：它在待删除表里登记着，但写成之后是副本，
    // 不会腾出空间。
    m.layer.read_at(blobs[2], 0, 6).unwrap();
    m.controls[0].hold(crate::storage::memory::Op::Put);
    std::thread::scope(|s| {
        let job = s.spawn(|| m.layer.run_cache_jobs(10));
        m.controls[0].wait_held(1);
        // 触到保留空间：要腾出 10 字节（保留 40，余量 10），两份都要淘汰。
        m.edit_location(0, |l| {
            l.free = Some(40);
            l.reserve = 40;
        });
        let r = m.layer.evict_for_space_with(&mut |_, _| true).unwrap();
        m.controls[0].release(crate::storage::memory::Op::Put);
        job.join().unwrap();
        assert_eq!(r.for_space, 2);
    });
}
