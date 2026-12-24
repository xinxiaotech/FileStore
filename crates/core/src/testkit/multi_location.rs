//! 多个存储位置：写多份、读时回退、调和器补副本和清理多余副本。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;

use crate::clock::{Clock, ManualClock, Timestamp};
use crate::data::{BlobId, DataError, DataLayer, Options, QuarantineReason};
use crate::location_preview::{LocationChange, LocationPreview, Obstacle};
use crate::meta::Meta;
use crate::placement::{
    CacheRequirement, Count, DesiredState, FallbackProvider, LocationInfo, Locations, MinCopies,
    ObservedState, Policy, PolicyProvider, ReplicaRequirementClause, Selector, WritePolicy,
};
use crate::storage::memory::{Control, MemoryStore, Op};
use crate::storage::{LocationId, ObjectId, ObjectStore, StorageError};

const TILE_SIZE: u64 = 16;

pub fn lid(n: usize) -> LocationId {
    LocationId([n as u8 + 1; 16])
}

struct SharedView(Arc<Mutex<Vec<LocationInfo>>>);

impl Locations for SharedView {
    fn locations(&self) -> Vec<LocationInfo> {
        self.0.lock().unwrap().clone()
    }
}

/// 测试里的策略：所有 blob 默认用同一个，可以给个别 blob 另设，也可以让询问一律失败。
struct Policies {
    default: Policy,
    of_blob: BTreeMap<BlobId, Policy>,
    failing: bool,
}

struct SharedPolicy(Arc<Mutex<Policies>>);

struct SharedFallback(Arc<Mutex<Option<Selector>>>);

impl FallbackProvider for SharedFallback {
    fn fallback_locations(&self) -> Option<Selector> {
        self.0.lock().unwrap().clone()
    }
}

impl PolicyProvider for SharedPolicy {
    fn policy_of(&self, blob: BlobId) -> Result<Policy, crate::data::DataError> {
        let p = self.0.lock().unwrap();
        if p.failing {
            return Err(DataError::Meta("读不出策略（测试）".into()));
        }
        Ok(p.of_blob.get(&blob).unwrap_or(&p.default).clone())
    }
}

pub struct Multi {
    pub meta: Arc<Meta>,
    pub layer: DataLayer,
    pub clock: ManualClock,
    pub controls: Vec<Control>,
    view: Arc<Mutex<Vec<LocationInfo>>>,
    policy: Arc<Mutex<Policies>>,
    fallback: Arc<Mutex<Option<Selector>>>,
}

impl Multi {
    /// `n` 个存储位置，标签 `disk` 依次为 a、a、b、b……
    pub fn new(n: usize, policy: Policy) -> Self {
        Self::with_times(
            n,
            policy,
            Duration::from_secs(600),
            Duration::from_secs(300),
        )
    }

    /// 指定登记的租约和回收的宽限期。
    pub fn with_times(n: usize, policy: Policy, lease: Duration, reclaim_grace: Duration) -> Self {
        Self::build(n, policy, lease, reclaim_grace, 64 << 20, 1)
    }

    /// 同 [`Multi::new`]，tile 和 object 放大 `unit` 倍（见 [`super::stretch`]）。
    pub fn stretched(n: usize, policy: Policy, unit: u64) -> Self {
        let (lease, grace) = (Duration::from_secs(600), Duration::from_secs(300));
        Self::build(n, policy, lease, grace, 64 << 20, unit)
    }

    /// 指定为回报之后还在写的副本最多留多少字节在内存里。
    pub fn with_background_cap(n: usize, policy: Policy, cap: u64) -> Self {
        Self::build(
            n,
            policy,
            Duration::from_secs(600),
            Duration::from_secs(300),
            cap,
            1,
        )
    }

    fn build(
        n: usize,
        policy: Policy,
        lease: Duration,
        reclaim_grace: Duration,
        max_background_write_bytes: u64,
        unit: u64,
    ) -> Self {
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.init(TILE_SIZE * unit, 0).unwrap();
        let clock = ManualClock::new(Timestamp(1_000_000));
        let mut stores: Vec<(LocationId, Arc<dyn ObjectStore>)> = Vec::new();
        let mut controls = Vec::new();
        let mut infos = Vec::new();
        for i in 0..n {
            let (store, control) = MemoryStore::standalone(None);
            stores.push((lid(i), Arc::new(store)));
            controls.push(control);
            infos.push(
                LocationInfo::new(lid(i), &format!("loc{i}"))
                    .tag("disk", if i / 2 == 0 { "a" } else { "b" }),
            );
        }
        super::record_locations(&meta, infos.iter().map(|l| (l.id, l.name.as_str())));
        let view = Arc::new(Mutex::new(infos));
        let policy = Arc::new(Mutex::new(Policies {
            default: policy,
            of_blob: BTreeMap::new(),
            failing: false,
        }));
        let fallback = Arc::new(Mutex::new(None));
        let options = Options {
            max_object_size: 6 * unit,
            compact_slice_threshold: usize::MAX,
            compact_garbage_ratio: 2.0,
            // 模型假定没刷出的写入留在缓冲里，所以关掉自动刷出。
            max_dirty_per_blob: u64::MAX,
            max_dirty_total: u64::MAX,
            lease,
            reclaim_grace,
            max_background_write_bytes,
            // 模型按副本现在读不读得到判断，不让读过的留在内存里。
            memory_cache_bytes: 0,
        };
        let layer = DataLayer::new(meta.clone(), stores, Arc::new(clock.clone()), options)
            .unwrap()
            .with_policy(Arc::new(SharedPolicy(policy.clone())))
            .with_fallback(Arc::new(SharedFallback(fallback.clone())))
            .with_locations(Arc::new(SharedView(view.clone())));
        Multi {
            meta,
            layer,
            clock,
            controls,
            view,
            policy,
            fallback,
        }
    }

    /// 刷出，并等回报之后还在后台写的副本写完：之后副本表不再自己变化，可以核对。
    /// 要看回报那一刻的样子时直接用 `layer.flush`。
    pub fn flush(&self, id: BlobId) -> Result<(), DataError> {
        let result = self.layer.flush(id);
        self.layer.wait_background_writes();
        result
    }

    /// 改所有 blob 默认的策略；另设了策略的 blob 不受影响。
    pub fn set_policy(&self, p: Policy) {
        self.policy.lock().unwrap().default = p;
        self.layer.policy_replaced();
    }

    /// 给一个 blob 另设策略（像它的文件标签命中了一条绑定）；`None` 回到默认的。
    pub fn set_blob_policy(&self, blob: BlobId, p: Option<Policy>) {
        let mut policies = self.policy.lock().unwrap();
        match p {
            Some(p) => policies.of_blob.insert(blob, p),
            None => policies.of_blob.remove(&blob),
        };
        drop(policies);
        self.layer.policy_replaced();
    }

    /// 让询问策略一律失败（元数据库一时读不出），或恢复。
    pub fn set_policy_failing(&self, failing: bool) {
        self.policy.lock().unwrap().failing = failing;
    }

    /// 设置备用存储位置；`None` 表示不用。
    pub fn set_fallback(&self, selector: Option<Selector>) {
        *self.fallback.lock().unwrap() = selector;
    }

    /// 给第 `i` 个存储位置打上 `spare=y`，让 `spare_selector()` 选中它。
    pub fn mark_spare(&self, i: usize) {
        self.edit_location(i, |l| {
            l.tags.insert("spare".into(), "y".into());
        });
    }

    /// 备用副本：(object, 所在的存储位置)。
    pub fn fallback_replicas(&self) -> BTreeSet<(ObjectId, LocationId)> {
        self.meta
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT object_id, location_id, expire_at IS NOT NULL FROM replica
                     WHERE fallback=1 AND quarantined_at IS NULL",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, bool>(2)?,
                    ))
                })?;
                let mut out = BTreeSet::new();
                for row in rows {
                    let (o, l, cache) = row?;
                    // 备用副本总是缓存副本。
                    assert!(cache, "备用副本没有有效期");
                    out.insert((
                        ObjectId(o.try_into().unwrap()),
                        LocationId(l.try_into().unwrap()),
                    ));
                }
                Ok(out)
            })
            .unwrap()
    }

    pub fn edit_location(&self, i: usize, f: impl FnOnce(&mut LocationInfo)) {
        f(&mut self.view.lock().unwrap()[i]);
    }

    /// 同时改变视图里的在线状态和存储本身的可达性。
    pub fn set_offline(&self, i: usize, offline: bool) {
        self.controls[i].set_offline(offline);
        self.edit_location(i, |l| {
            l.observed = if offline {
                ObservedState::Offline
            } else {
                ObservedState::Online
            };
        });
    }

    /// 算数的副本（被隔离的不在其中）。
    pub fn replicas(&self) -> BTreeMap<ObjectId, BTreeSet<LocationId>> {
        self.meta
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT object_id, location_id FROM replica WHERE quarantined_at IS NULL",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
                })?;
                let mut m: BTreeMap<ObjectId, BTreeSet<LocationId>> = BTreeMap::new();
                for row in rows {
                    let (o, l) = row?;
                    m.entry(ObjectId(o.try_into().unwrap()))
                        .or_default()
                        .insert(LocationId(l.try_into().unwrap()));
                }
                Ok(m)
            })
            .unwrap()
    }

    /// 被隔离的副本和各自的原因。
    pub fn quarantined(&self) -> BTreeMap<(ObjectId, LocationId), QuarantineReason> {
        self.meta
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT object_id, location_id, quarantine_reason FROM replica
                     WHERE quarantined_at IS NOT NULL",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?;
                let mut m = BTreeMap::new();
                for row in rows {
                    let (o, l, reason) = row?;
                    m.insert(
                        (
                            ObjectId(o.try_into().unwrap()),
                            LocationId(l.try_into().unwrap()),
                        ),
                        QuarantineReason::parse(&reason).unwrap(),
                    );
                }
                Ok(m)
            })
            .unwrap()
    }

    /// 把一份副本的记录标成被隔离，时间是现在；不动存储位置里的文件。
    pub fn quarantine(&self, object: ObjectId, loc: LocationId, reason: QuarantineReason) {
        let n = self
            .meta
            .with(|c| {
                Ok(c.execute(
                    "UPDATE replica SET quarantined_at=?3, quarantine_reason=?4
                     WHERE object_id=?1 AND location_id=?2 AND quarantined_at IS NULL",
                    rusqlite::params![
                        object.0.as_slice(),
                        loc.0.as_slice(),
                        self.clock.now().0 as i64,
                        reason.name()
                    ],
                )?)
            })
            .unwrap();
        assert_eq!(n, 1, "没有这份副本的记录，或者它已经被隔离");
    }

    /// 存储位置 `loc` 是第几个。
    pub fn index_of(loc: LocationId) -> usize {
        loc.0[0] as usize - 1
    }

    /// 每份副本的最后核对时间（毫秒），没核对过的是 `None`。
    pub fn verified_times(&self) -> BTreeMap<(ObjectId, LocationId), Option<i64>> {
        self.meta
            .with(|c| {
                let mut stmt =
                    c.prepare("SELECT object_id, location_id, verified_at FROM replica")?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                })?;
                let mut m = BTreeMap::new();
                for row in rows {
                    let (o, l, at) = row?;
                    m.insert(
                        (
                            ObjectId(o.try_into().unwrap()),
                            LocationId(l.try_into().unwrap()),
                        ),
                        at,
                    );
                }
                Ok(m)
            })
            .unwrap()
    }

    pub fn reclaim_everything(&self) {
        self.clock.advance(Duration::from_secs(3600));
        self.layer.reclaim().unwrap();
    }

    /// 像常驻进程的维护循环那样过 `total` 这么久：每个探测间隔走一圈，按默认的间隔调和、
    /// 淘汰缓存和回收，一圈里的先后和维护循环一样。时钟一小步一小步走，不像
    /// `reclaim_everything` 那样一跳一小时：靠“隔了很久”才成立的行为在这里会露出来。
    pub fn run_like_the_daemon(&self, total: Duration) {
        let every = crate::maintenance::MaintenanceOptions::default();
        let (mut elapsed, mut reconciled, mut reclaimed) =
            (Duration::ZERO, Duration::ZERO, Duration::ZERO);
        while elapsed < total {
            self.clock.advance(every.probe_every);
            elapsed += every.probe_every;
            reconciled += every.probe_every;
            reclaimed += every.probe_every;
            if reconciled >= every.reconcile_every {
                reconciled = Duration::ZERO;
                self.layer.reconcile().unwrap();
            }
            self.layer.run_cache_jobs(16);
            self.layer.flush_touches();
            self.layer.flush_verified();
            if reclaimed >= every.reclaim_every {
                reclaimed = Duration::ZERO;
                self.layer.evict_expired().unwrap();
                self.layer.reclaim().unwrap();
            }
        }
    }

    /// 副本记录（算数的和被隔离的）说的那份副本在存储位置上的文件名：加密的和 object id 不同。
    pub(super) fn file_name(&self, object: ObjectId, loc: LocationId) -> ObjectId {
        let key = self.meta.with(|c| {
            Ok(c.query_row(
                "SELECT key_id FROM replica WHERE object_id=?1 AND location_id=?2",
                rusqlite::params![object.0.as_slice(), loc.0.as_slice()],
                |r| crate::keys::key_at(r, 0),
            )?)
        });
        key.unwrap().stored_name(object)
    }

    /// 每个存储位置里的文件恰好等于元数据里记录在该存储位置的副本，待删除表为空。
    /// 被隔离的副本：因为损坏而隔离的，文件留着；因为丢失而隔离的，没有文件。
    pub fn check_consistent(&self) -> Result<(), String> {
        let recorded = self.replicas();
        let quarantined = self.quarantined();
        for (i, control) in self.controls.iter().enumerate() {
            let want: HashSet<ObjectId> = recorded
                .iter()
                .filter(|(_, locs)| locs.contains(&lid(i)))
                .map(|(o, _)| *o)
                .chain(
                    quarantined
                        .iter()
                        .filter(|((_, l), reason)| {
                            *l == lid(i) && **reason == QuarantineReason::Corrupt
                        })
                        .map(|((o, _), _)| *o),
                )
                .map(|o| self.file_name(o, lid(i)))
                .collect();
            let have: HashSet<ObjectId> = control.object_ids().into_iter().collect();
            if want != have {
                return Err(format!(
                    "存储位置 {i}：记录 {} 个，实际 {} 个",
                    want.len(),
                    have.len()
                ));
            }
        }
        let queued: i64 = self
            .meta
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM reclaim_queue", [], |r| r.get(0))?))
            .unwrap();
        if queued != 0 {
            return Err(format!("待删除表还有 {queued} 条"));
        }
        Ok(())
    }
}

/// 任意存储位置上 `n` 份；保底一份，写入时同时写全部。
pub(crate) fn copies(n: usize) -> Policy {
    Policy::new(vec![ReplicaRequirementClause::n_of(n, Selector::any())])
}

/// 选中打了 `spare=y` 的存储位置（见 [`Multi::mark_spare`]）。
pub(super) fn spare_selector() -> Selector {
    Selector::tag("spare", "y")
}

/// 任意存储位置上 `n` 份，保底 `min` 份（按存储位置计）。
pub(crate) fn copies_min(n: usize, min: usize) -> Policy {
    let mut p = copies(n);
    p.min_copies = MinCopies::of(min);
    p
}

#[test]
fn writes_the_required_number_of_replicas_and_reads_survive_one_going_offline() {
    let m = Multi::new(3, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"hello world, twice").unwrap();
    m.flush(id).unwrap();
    for locs in m.replicas().values() {
        assert_eq!(locs.len(), 2);
    }
    // 任何一个存储位置离线，数据都还读得到。
    for i in 0..3 {
        m.set_offline(i, true);
        assert_eq!(m.layer.read_at(id, 0, 100).unwrap(), b"hello world, twice");
        m.set_offline(i, false);
    }
    m.check_consistent().unwrap();
}

#[test]
fn a_write_that_cannot_reach_min_copies_fails_and_can_be_retried() {
    let m = Multi::new(2, copies_min(2, 2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    assert!(m.flush(id).is_err());
    // 数据不保留：没有副本记录；它还在缓冲里，可读。
    assert!(m.replicas().is_empty());
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    m.flush(id).unwrap();
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_failed_copy_beyond_min_copies_is_left_to_the_reconciler() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    m.flush(id).unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 1));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.failed, r.unsatisfied), (1, 0, 0));
    assert!(m.replicas().values().all(|l| l.len() == 2));
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn a_location_that_cannot_be_written_does_not_lower_min_copies() {
    // 保底 2 份，一个存储位置离线：写入失败；它回来之后重试成功。
    let m = Multi::new(2, copies_min(2, 2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.set_offline(1, true);
    assert_eq!(
        m.flush(id),
        Err(DataError::MinCopiesNotMet {
            need: 2,
            reached: 1,
            no_space: false,
            reason: "存储位置 loc1 离线；没有设置备用存储位置".into(),
        })
    );
    // 确定达不到时一份都不写。
    assert_eq!(m.controls[0].object_count(), 0);
    assert!(m.replicas().is_empty());
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    m.set_offline(1, false);
    m.flush(id).unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 2));

    // 预期 3 份、保底 2 份：离线一个还能写，离线两个就失败。
    let m = Multi::new(3, copies_min(3, 2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.set_offline(2, true);
    m.flush(id).unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 2));
    m.layer.write_at(id, 6, b"ghijkl").unwrap();
    m.set_offline(1, true);
    assert!(m.flush(id).is_err());
    // 只读和写满同样算暂时写不了。
    m.set_offline(1, false);
    m.edit_location(1, |l| l.desired = DesiredState::ReadOnly);
    assert!(m.flush(id).is_err());
    m.edit_location(1, |l| {
        l.desired = DesiredState::Enabled;
        l.free = Some(0);
    });
    assert!(m.flush(id).is_err());
    m.edit_location(1, |l| l.free = None);
    m.flush(id).unwrap();
    m.check_consistent().unwrap();
}

#[test]
fn a_concurrent_count_above_the_planned_copies_means_all_but_min_copies_has_no_cap() {
    // 持久副本要求永远只够 2 份（只有两个存储位置）：同时写 5 份等同于全部。
    let mut p = copies(3);
    p.write.concurrent_copies = Count::N(5);
    let m = Multi::new(2, p.clone());
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 2));
    // 保底份数不按持久副本要求凑得出的份数降低：要 3 份、只凑得出 2 份，写入失败。
    p.min_copies = MinCopies::of(3);
    m.set_policy(p);
    m.layer.write_at(id, 0, b"ABCDEF").unwrap();
    assert_eq!(
        m.flush(id),
        Err(DataError::MinCopiesNotMet {
            need: 3,
            reached: 2,
            no_space: false,
            reason: "持久副本要求选得出的存储位置按计数键算只有这么多份；没有设置备用存储位置"
                .into(),
        })
    );
    // 排空中的存储位置不在规划里：保底 1 份时写到剩下的那个。
    m.set_policy(copies(3));
    m.edit_location(0, |l| l.desired = DesiredState::Drained);
    m.flush(id).unwrap();
}

#[test]
fn writing_fewer_copies_at_once_leaves_the_rest_to_the_reconciler() {
    let mut p = copies(3);
    p.write.concurrent_copies = Count::N(1);
    let m = Multi::new(3, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 1));
    // 没有同时写的存储位置没有被碰过。
    let stored: usize = m.controls.iter().map(|c| c.object_count()).sum();
    assert_eq!(stored, 1);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.failed, r.unsatisfied), (2, 0, 0));
    assert!(m.replicas().values().all(|l| l.len() == 3));
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn a_failed_copy_is_replaced_only_until_min_copies_is_reached() {
    // 同时写 2 份、保底 2 份，预期 3 份：同时写的里有一份失败，换第三个存储位置补上。
    let two_of_three = || {
        let mut p = copies_min(3, 2);
        p.write.concurrent_copies = Count::N(2);
        p
    };
    let m = Multi::new(3, two_of_three());
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[0].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    m.flush(id).unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 2));

    // 同时写 3 份、保底 1 份：失败一份不补写，也不失败。
    let m = Multi::new(3, copies(3));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[0].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    m.flush(id).unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 2));

    // 换完所有可写的存储位置仍不够：失败。
    let m = Multi::new(3, two_of_three());
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[0].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    m.controls[1].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    assert!(m.flush(id).is_err());
    assert!(m.replicas().is_empty());
}

#[test]
fn the_concurrent_count_is_raised_to_what_min_copies_needs() {
    // 同时写 1 份、保底 2 份：同时写 2 份，第三份留给调和器。
    let mut p = copies_min(3, 2);
    p.write.concurrent_copies = Count::N(1);
    let m = Multi::new(3, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 2));
    let stored: usize = m.controls.iter().map(|c| c.object_count()).sum();
    assert_eq!(stored, 2);
}

#[test]
fn raising_and_lowering_the_copy_count_adds_and_removes_replicas() {
    let m = Multi::new(3, copies(1));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789ab").unwrap();
    m.flush(id).unwrap();

    m.set_policy(copies(3));
    let r = m.layer.reconcile().unwrap();
    assert!(r.copied > 0 && r.removed == 0);
    assert!(m.replicas().values().all(|l| l.len() == 3));

    m.set_policy(copies(1));
    let r = m.layer.reconcile().unwrap();
    assert!(r.removed > 0);
    // 宽限期内物理文件还在，读不受影响。
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"0123456789ab");
    m.reclaim_everything();
    assert!(m.replicas().values().all(|l| l.len() == 1));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"0123456789ab");
    // 再调和一次什么都不做。
    assert_eq!(m.layer.reconcile().unwrap().copied, 0);
}

#[test]
fn a_draining_location_is_emptied_after_data_is_copied_elsewhere() {
    let m = Multi::new(2, copies(1));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789ab").unwrap();
    m.flush(id).unwrap();
    let on = m
        .replicas()
        .values()
        .next()
        .unwrap()
        .iter()
        .next()
        .copied()
        .unwrap();
    let from = (0..2).find(|i| lid(*i) == on).unwrap();
    m.edit_location(from, |l| l.desired = DesiredState::Drained);
    m.layer.reconcile().unwrap();
    m.reclaim_everything();
    assert!(
        m.replicas()
            .values()
            .all(|l| l.len() == 1 && !l.contains(&on))
    );
    assert_eq!(m.controls[from].object_count(), 0);
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"0123456789ab");
    m.check_consistent().unwrap();
}

#[test]
fn surplus_replicas_are_kept_while_a_required_one_is_unreachable() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    // 需求降到一份，但存着数据的两个存储位置一个被排空、另一个离线：
    // 不能把唯一读得到的副本删掉。
    m.set_policy(copies(1));
    m.set_offline(0, true);
    m.edit_location(1, |l| l.desired = DesiredState::Drained);
    let r = m.layer.reconcile().unwrap();
    assert_eq!(r.removed, 0);
    assert_eq!(m.replicas().values().next().unwrap().len(), 2);
}

#[test]
fn a_policy_that_cannot_be_read_changes_nothing_and_fails_writes() {
    let m = Multi::new(3, copies(3));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    m.set_policy(copies(1));
    m.set_policy_failing(true);
    // 读不出策略时不按某个默认值调和：三份都留着，记成失败留给下一次。
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.removed, r.failed), (0, 1));
    assert_eq!(m.replicas().values().next().unwrap().len(), 3);
    assert_eq!(m.layer.evict_expired().unwrap_or(0), 0);
    // 写入失败，数据留在缓冲里等重试。
    m.layer.write_at(id, 0, b"ABCDEF").unwrap();
    assert!(m.layer.flush(id).is_err());
    m.set_policy_failing(false);
    m.flush(id).unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"ABCDEF");
    m.layer.reconcile().unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 1));
}

#[test]
fn a_full_reconcile_clears_only_the_request_made_before_it_started() {
    use crate::data::{full_reconcile_requested, request_full_reconcile};
    let m = Multi::new(2, copies(1));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let request = || m.meta.with(|c| request_full_reconcile(c)).unwrap();
    let requested = || full_reconcile_requested(&m.meta).unwrap().is_some();
    request();
    // 取消了的不算做完。
    assert!(m.layer.reconcile_with(&mut |_, _| false).unwrap().cancelled);
    assert!(requested());
    m.layer.reconcile().unwrap();
    assert!(!requested());
    // 调和开始之后才来的请求留着，下一次再做。
    request();
    m.layer
        .reconcile_with(&mut |_, _| {
            request();
            true
        })
        .unwrap();
    assert!(requested());
    m.layer.reconcile().unwrap();
    assert!(!requested());
}

#[test]
fn spread_requirement_puts_replicas_on_different_disks() {
    let p = Policy::new(vec![
        ReplicaRequirementClause::n_of(2, Selector::any()).spread_over("disk"),
    ]);
    let m = Multi::new(4, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdefgh").unwrap();
    m.flush(id).unwrap();
    for locs in m.replicas().values() {
        let disks: BTreeSet<usize> = locs.iter().map(|l| (l.0[0] as usize - 1) / 2).collect();
        assert_eq!(disks.len(), 2);
    }
}

#[test]
fn replicas_land_on_different_disks_when_min_copies_counts_by_disk() {
    let disks_of = |m: &Multi| -> Vec<BTreeSet<usize>> {
        m.replicas()
            .values()
            .map(|locs| locs.iter().map(|l| (l.0[0] as usize - 1) / 2).collect())
            .collect()
    };
    // 0、1 号在 a 盘，2、3 号在 b 盘。两份、按存储位置计：落在名次最前的两个上，都在 a 盘。
    let m = Multi::new(4, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    assert_eq!(disks_of(&m), vec![BTreeSet::from([0])]);

    // 保底 2 份、按盘计：调和把一份挪到 b 盘，建好之后才移除 a 盘上多出的那份。
    let mut by_disk = copies_min(2, 2);
    by_disk.min_copies = MinCopies::of(2).counted_by("disk");
    m.set_policy(by_disk);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.unsatisfied), (1, 1, 0));
    assert_eq!(disks_of(&m), vec![BTreeSet::from([0, 1])]);
    // 再调和一次什么都不做：规划稳定。
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed), (0, 0));

    // 新写入直接落在两块盘上，回报时已经是两份。
    m.layer.write_at(id, 6, b"ghijkl").unwrap();
    m.flush(id).unwrap();
    assert_eq!(disks_of(&m), vec![BTreeSet::from([0, 1]); 2]);
    assert!(m.replicas().values().all(|l| l.len() == 2));
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"abcdefghijkl");
}

/// 所有 object 的副本所在的存储位置编号。
fn replica_sets(m: &Multi) -> Vec<BTreeSet<usize>> {
    m.replicas()
        .values()
        .map(|locs| locs.iter().map(|l| l.0[0] as usize - 1).collect())
        .collect()
}

#[test]
fn a_flush_reports_at_min_copies_and_the_other_copies_finish_in_the_background() {
    // 预期 3 份、保底 1 份，三份同时写；后两个存储位置很慢。
    let m = Multi::new(3, copies(3));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].hold(Op::Put);
    m.controls[2].hold(Op::Put);
    // 第一份写成就回报，不等另外两份。
    m.layer.flush(id).unwrap();
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0])]);
    assert_eq!(m.layer.background_write_bytes(), 6);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    // 调和器不重复去写还在写的那两份，也不把它们算成出错。
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.failed), (0, 0, 0));
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0])]);

    m.controls[1].release(Op::Put);
    m.controls[2].release(Op::Put);
    m.layer.wait_background_writes();
    // 写完的自己记成副本，留在内存里的数据放掉。
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0, 1, 2])]);
    assert_eq!(m.layer.background_write_bytes(), 0);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.failed, r.unsatisfied), (0, 0, 0, 0));
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn a_flush_waits_until_min_copies_is_reached_but_no_longer() {
    // 保底 2 份：第一份写成不够，要等到第二份；第三份留在后台。
    let m = Multi::new(3, copies_min(3, 2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].hold(Op::Put);
    m.controls[2].hold(Op::Put);
    std::thread::scope(|s| {
        let flush = s.spawn(|| m.layer.flush(id));
        m.controls[1].wait_held(1);
        m.controls[2].wait_held(1);
        while m.controls[0].object_count() == 0 {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(20));
        assert!(!flush.is_finished(), "只有一份时不能回报");
        assert!(m.replicas().is_empty());
        m.controls[1].release(Op::Put);
        flush.join().unwrap().unwrap();
    });
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0, 1])]);
    m.controls[2].release(Op::Put);
    m.layer.wait_background_writes();
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0, 1, 2])]);
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn reclaim_spares_a_file_recorded_as_a_replica_after_it_listed_what_is_due() {
    let m = Multi::new(2, copies_min(2, 1));
    // 一个已删除的 blob：它的 object 在两个存储位置上各有一条待删除记录，回收会先处理它们。
    let gone = m.layer.create().unwrap();
    m.layer.write_at(gone, 0, b"old data").unwrap();
    m.flush(gone).unwrap();
    m.layer.delete(gone).unwrap();
    m.clock.advance(Duration::from_secs(1));
    // 第二份在后台写，很慢：比登记的租约还久。
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].hold(Op::Put);
    m.layer.flush(id).unwrap();
    m.controls[1].wait_held(1);
    m.clock.advance(Duration::from_secs(3600));
    // 回收列出到期的记录（含那份还在写的登记），在删第一个文件时停住。
    m.controls[0].hold(Op::Delete);
    std::thread::scope(|s| {
        let reclaim = s.spawn(|| m.layer.reclaim());
        m.controls[0].wait_held(1);
        // 这时后台的写完成，撤销登记，把文件记成副本。
        m.controls[1].release(Op::Put);
        m.layer.wait_background_writes();
        assert_eq!(replica_sets(&m), vec![BTreeSet::from([0, 1])]);
        m.controls[0].release(Op::Delete);
        reclaim.join().unwrap().unwrap();
    });
    // 回收轮到那条登记时它已经不在了：文件是副本，不能删。
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0, 1])]);
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn reclaim_leaves_a_file_alone_when_the_location_records_a_replica_of_the_object() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (object, _) = m.replicas().into_iter().next().unwrap();
    // 两条不该有的待删除记录：这两个存储位置上都记着这个 object 的副本。一条没被认领，
    // 一条像是上次回收认领之后没做完。
    m.meta
        .with(|c| {
            for (loc, claimed) in [(lid(0), 0), (lid(1), 1)] {
                c.execute(
                    "INSERT INTO reclaim_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, 0, ?3)",
                    rusqlite::params![object.0.as_slice(), loc.0.as_slice(), claimed],
                )?;
            }
            Ok(())
        })
        .unwrap();
    // 回收复核副本表：文件有副本记录，不删，记录丢弃。
    assert_eq!(m.layer.reclaim().unwrap(), 0);
    assert!(m.controls[0].contains(object) && m.controls[1].contains(object));
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0, 1])]);
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_failed_copy_onto_a_location_that_already_records_the_replica_leaves_nothing_for_reclaim() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (object, locs) = m.replicas().into_iter().next().unwrap();
    let locs: Vec<LocationId> = locs.into_iter().collect();
    let (size, checksum): (i64, crate::data::Checksum) = m
        .meta
        .with(|c| {
            Ok(c.query_row(
                "SELECT stored_size, checksum FROM object WHERE object_id=?1",
                [object.0.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    // 调和器看副本表时第二份还没记上，之后后台的写入把它记上了；调和器照旧往那里复制，
    // 而这次复制写不进去。不能因此给已经记成副本的文件留下一条待删除的登记。
    m.controls[1].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    let sources = [crate::data::Replica {
        loc: locs[0],
        cache: false,
        fallback: false,
        held: false,
        recent: false,
        key: crate::keys::KeyId::PLAIN,
    }];
    let _ = m.layer.copy_replica(
        object,
        size as u64,
        checksum,
        &sources,
        crate::data::Written::durable(locs[1]),
    );
    m.controls[1].clear_failures();
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0, 1])]);
}

#[test]
fn a_background_write_that_fails_is_cleaned_up_and_redone_by_the_reconciler() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].hold(Op::Put);
    m.layer.flush(id).unwrap();
    // 回报之后那个存储位置掉线了：后台的写失败，不影响已经回报的写入。
    m.controls[1].set_offline(true);
    m.controls[1].release(Op::Put);
    m.layer.wait_background_writes();
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0])]);
    assert_eq!(m.layer.background_write_bytes(), 0);
    m.controls[1].set_offline(false);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.failed), (1, 0));
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0, 1])]);
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn a_background_write_that_outlives_its_object_records_nothing() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].hold(Op::Put);
    m.layer.flush(id).unwrap();
    // 后台那份还没写完，文件就被截断到空：object 不再被引用，记录随之删除。
    m.layer.truncate(id, 0).unwrap();
    assert!(m.replicas().is_empty());
    m.controls[1].release(Op::Put);
    m.layer.wait_background_writes();
    // 晚写完的那份不记成副本，文件由登记兜底回收。
    assert!(m.replicas().is_empty());
    assert_eq!(m.controls[1].object_count(), 1);
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(m.controls[1].object_count(), 0);
}

#[test]
fn writes_still_running_when_a_flush_is_given_up_record_nothing() {
    let m = Multi::new(3, copies(3));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    for c in &m.controls {
        c.hold(Op::Put);
    }
    std::thread::scope(|s| {
        let flush = s.spawn(|| m.layer.flush(id));
        for c in &m.controls {
            c.wait_held(1);
        }
        // 刷出还在写，blob 被删了：第一份写成之后提交时发现 blob 不在，放弃。
        m.layer.delete(id).unwrap();
        m.controls[0].release(Op::Put);
        assert_eq!(flush.join().unwrap(), Err(DataError::BlobNotFound));
    });
    // 另外两份这时才写完：所属的刷出没有提交，它们不记成副本。
    m.controls[1].release(Op::Put);
    m.controls[2].release(Op::Put);
    m.layer.wait_background_writes();
    assert!(m.replicas().is_empty());
    let stored: usize = m.controls.iter().map(|c| c.object_count()).sum();
    assert_eq!(stored, 3);
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn past_the_memory_cap_only_the_copies_min_copies_needs_are_written() {
    // 上限正好够留一个 object 的数据。后两个存储位置很慢。
    let m = Multi::with_background_cap(3, copies(3), 6);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdefghijkl").unwrap();
    m.controls[1].hold(Op::Put);
    m.controls[2].hold(Op::Put);
    // 第一个 object 三份同时写，回报后两份留在后台、数据留在内存里。第二个 object 占不到
    // 额度：只写达到保底必须的一份，并且挑没有写入在进行的存储位置，所以刷出不被慢的拖住。
    m.layer.flush(id).unwrap();
    assert_eq!(m.layer.background_write_bytes(), 6);
    assert_eq!(m.controls[0].object_count(), 2);
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0]); 2]);
    m.controls[1].release(Op::Put);
    m.controls[2].release(Op::Put);
    m.layer.wait_background_writes();
    let mut sizes: Vec<usize> = m.replicas().values().map(BTreeSet::len).collect();
    sizes.sort_unstable();
    assert_eq!(sizes, vec![1, 3]);
    assert_eq!(m.layer.background_write_bytes(), 0);
    // 没写的那两份由调和器补。
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.failed), (2, 0));
    m.reclaim_everything();
    m.check_consistent().unwrap();

    // 上限为零：从不在后台写，每个 object 只写保底需要的份数。
    let m = Multi::with_background_cap(3, copies_min(3, 2), 0);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdefghijkl").unwrap();
    m.layer.flush(id).unwrap();
    assert_eq!(m.layer.background_write_bytes(), 0);
    let stored: usize = m.controls.iter().map(|c| c.object_count()).sum();
    assert_eq!(stored, 4);
    assert!(m.replicas().values().all(|l| l.len() == 2));
}

#[test]
fn closing_the_data_layer_waits_for_background_writes() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].hold(Op::Put);
    m.layer.flush(id).unwrap();
    let Multi {
        meta,
        layer,
        controls,
        ..
    } = m;
    std::thread::scope(|s| {
        s.spawn(|| {
            controls[1].wait_held(1);
            std::thread::sleep(Duration::from_millis(20));
            controls[1].release(Op::Put);
        });
        drop(layer);
    });
    let recorded: i64 = meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM replica", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(recorded, 2);
}

#[test]
fn a_write_that_cannot_reach_min_copies_says_how_many_and_why() {
    let m = Multi::new(2, copies_min(2, 2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].fail_next(Op::Put, StorageError::Transient("连接断开".into()), 1);
    let err = m.flush(id).unwrap_err();
    let DataError::MinCopiesNotMet {
        need,
        reached,
        no_space,
        reason,
    } = &err
    else {
        panic!("{err:?}");
    };
    assert_eq!((*need, *reached, *no_space), (2, 1, false));
    assert!(
        reason.contains("loc1") && reason.contains("连接断开"),
        "{reason}"
    );
    assert_eq!(crate::naming::FsError::from(err).errno(), 5);
    // 写成的那一份不留：没有记录，文件由登记兜底回收。
    assert!(m.replicas().is_empty());
    assert_eq!(m.controls[0].object_count(), 1);
    m.reclaim_everything();
    assert_eq!(m.controls[0].object_count(), 0);
    m.check_consistent().unwrap();

    // 缺的只是空间：错误说明空间不足，对应“空间不足”的错误号。
    m.controls[1].fail_next(Op::Put, StorageError::NoSpace, 1);
    let err = m.flush(id).unwrap_err();
    assert!(
        matches!(
            &err,
            DataError::MinCopiesNotMet {
                need: 2,
                reached: 1,
                no_space: true,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(
        err.to_string()
            .starts_with("空间不足，凑不够保底份数：要 2 份，只凑得出 1 份。")
    );
    assert_eq!(crate::naming::FsError::from(err).errno(), 28);
    // 写之前就知道写满了的也一样。
    m.edit_location(1, |l| l.free = Some(0));
    assert_eq!(
        m.flush(id),
        Err(DataError::MinCopiesNotMet {
            need: 2,
            reached: 1,
            no_space: true,
            reason: "存储位置 loc1 没有空间；没有设置备用存储位置".into(),
        })
    );
    // 有的没空间、有的离线：不算只缺空间。
    let m = Multi::new(3, copies_min(3, 3));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.edit_location(1, |l| l.free = Some(0));
    m.edit_location(2, |l| l.desired = DesiredState::ReadOnly);
    assert_eq!(
        m.flush(id),
        Err(DataError::MinCopiesNotMet {
            need: 3,
            reached: 1,
            no_space: false,
            reason: "存储位置 loc1 没有空间；存储位置 loc2 只读；没有设置备用存储位置".into(),
        })
    );
}

#[test]
fn a_failed_copy_is_replaced_within_the_group_min_copies_still_lacks() {
    // 两份、保底 2 份按盘计：同时写的是 a 盘、b 盘各一份。
    let mut p = copies_min(2, 2);
    p.min_copies = MinCopies::of(2).counted_by("disk");
    let m = Multi::new(4, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let first = replica_sets(&m).remove(0);
    let on_b = *first.iter().find(|i| **i >= 2).unwrap();
    // b 盘上那份写失败：补写的必须还在 b 盘，a 盘的另一个存储位置不让保底计数增加。
    let old: Vec<ObjectId> = m.replicas().into_keys().collect();
    m.layer.write_at(id, 0, b"ABCDEF").unwrap();
    m.controls[on_b].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    m.flush(id).unwrap();
    let other_b = lid(if on_b == 2 { 3 } else { 2 });
    let new: Vec<BTreeSet<LocationId>> = m
        .replicas()
        .into_iter()
        .filter(|(o, _)| !old.contains(o))
        .map(|(_, locs)| locs)
        .collect();
    assert_eq!(new.len(), 1);
    assert!(new[0].contains(&other_b) && new[0].len() == 2, "{new:?}");
    // b 盘两个都写不了：只凑得出一份，写入失败。
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[2].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    m.controls[3].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    assert!(matches!(
        m.flush(id),
        Err(DataError::MinCopiesNotMet {
            need: 2,
            reached: 1,
            ..
        })
    ));
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn an_unsatisfiable_policy_is_reported_not_hidden() {
    let m = Multi::new(1, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abc").unwrap();
    // 只有一个存储位置：能放一份。保底一份已经达到，写入成功；调和器报告持久副本要求未达成。
    m.flush(id).unwrap();
    let r = m.layer.reconcile().unwrap();
    assert_eq!(r.unsatisfied, 1);
}

/// 随机测试里有两个文件：第 0 个总是用默认的策略，第 1 个可以另有自己的（像它的文件标签
/// 命中了一条绑定）。
const FILES: usize = 2;

#[derive(Clone, Debug)]
enum Step {
    Write {
        file: usize,
        off: u64,
        data: Vec<u8>,
    },
    Flush(usize),
    /// 压缩的总开关。
    Compression(bool),
    /// 过两天之后手动整理全部。
    CompactAll,
    Truncate(usize, u64),
    /// 默认策略换成第几种。
    Policy(usize),
    /// 按现在的设置调和到不再变化，预览默认的策略换成第几种，再照着换、调和一次：做的事和预览
    /// 说的一样。
    PreviewedPolicy(usize),
    /// 按现在的设置调和到不再变化，预览对第几个存储位置的改动，再照着改、调和一次：做的事和预览
    /// 说的一样。
    PreviewedChange(usize, LocationChange),
    /// 第几个存储位置写满，或者又有空间。
    Full(usize, bool),
    ReadOnly(usize),
    /// 第几个存储位置（上面没有副本时）换成待启用的，像刚添加的那样；之后启用它要先预览。
    Pending(usize),
    /// 恢复后保护开始或结束。
    RecoveryHold(bool),
    /// 把第几个存储位置上的一份副本记成暂缓修复的，或者全部清掉。
    Held(Option<usize>),
    /// 第 1 个文件的策略换成第几种，或者回到默认的（像改了它的标签或绑定）；随后像命名层那样
    /// 请数据层重新规划它。
    FilePolicy(Option<usize>),
    /// 只调和请求了重新规划的 blob。
    ReconcileInvalidated,
    Offline(usize, bool),
    Drain(usize, bool),
    /// 排空第几个存储位置，这次排空不用备用存储位置。
    DrainWithoutFallback(usize),
    Reconcile,
    Reclaim,
    Compact(usize),
    /// 过一段时间（缓存副本的有效期是 100 秒）之后淘汰过期的缓存副本。
    Evict(u64),
    CacheJobs,
    /// 把第几个存储位置上的一份副本写坏，再做一次带修复的检查；没有被隔离就把内容放回去
    /// （另一份读不到时不能修复，坏副本留着的话之后再坏一份就真丢了，那不是要测的）。
    Damage(usize),
    /// 确认删除全部被隔离的副本。
    DeleteQuarantined,
    /// 给第几个存储位置打上或去掉 `spare=y`。
    Spare(usize, bool),
    /// 备用存储位置设为 `spare=y`，或者不用。
    Fallback(bool),
    /// 备用存储位置点名第几个，和一个已经移除的。
    FallbackNamed(usize),
    /// 启用或停用第几个存储位置的加密；已经启用的，换它的数据密钥。
    Encrypt(usize, bool),
    /// 换主密钥；真是怀疑泄露了。
    ChangeMaster(bool),
    /// 重写副本，收尾。
    Rewrite,
}

/// 随机测试里轮换的策略：不同的份数、保底份数和计数键、同时写的份数、读缓存和写缓存，
/// 也有按配置凑不够保底份数的（写入会失败）。
pub(super) fn policy_variant(k: usize) -> Policy {
    match k {
        0..=2 => copies(k + 1),
        3 => copies_min(2, 2),
        4 => copies_min(3, 2),
        5 => {
            let mut p = copies_min(2, 2);
            p.min_copies = MinCopies::of(2).counted_by("disk");
            p
        }
        6 => {
            let mut p = copies(3);
            p.write.concurrent_copies = Count::N(1);
            p
        }
        // 持久副本要求只有一份，保底两份：没有写缓存时凑不够。
        7 => copies_min(1, 2),
        8 => cached(true, true),
        9 => {
            let mut p = cached(false, true);
            p.write.concurrent_copies = Count::All;
            p.min_copies = MinCopies::of(2);
            p
        }
        // 持久副本要求两份，保底三份：只有备用存储位置能补上第三份。
        10 => copies_min(2, 3),
        // 点名：两份、三个里挑；每个各一份、其中一个已经移除；读缓存和写缓存点名。
        12 => Policy::new(vec![ReplicaRequirementClause::n_of(
            2,
            Selector::named([lid(0), lid(1), lid(3)]),
        )]),
        13 => Policy::new(vec![ReplicaRequirementClause::all_of(Selector::named([
            lid(2),
            lid(3),
            lid(GONE),
        ]))]),
        14 => {
            let mut p = cached(true, true);
            let named = |i| vec![ReplicaRequirementClause::n_of(1, Selector::named([lid(i)]))];
            p.durable_requirement = named(2);
            p.read_cache.as_mut().unwrap().clauses = named(3);
            p.write.cache.as_mut().unwrap().clauses = named(0);
            p
        }
        // 点名的都移除了：只有备用存储位置能放。
        15 => Policy::new(vec![ReplicaRequirementClause::n_of(
            1,
            Selector::named([lid(GONE)]),
        )]),
        _ => {
            let mut p = cached(true, false);
            p.min_copies = MinCopies::of(2).counted_by("disk");
            p
        }
    }
}

pub(super) const POLICY_VARIANTS: usize = 16;

/// 点名了、但不在视图里的存储位置。
const GONE: usize = 9;

/// 两个文件各自当前的策略。
struct FilePolicies {
    ids: [BlobId; FILES],
    default: Policy,
    own: Option<Policy>,
}

impl FilePolicies {
    fn of_file(&self, file: usize) -> &Policy {
        match (file, &self.own) {
            (1, Some(p)) => p,
            _ => &self.default,
        }
    }

    fn of_blob(&self, blob: BlobId) -> &Policy {
        self.of_file(self.ids.iter().position(|b| *b == blob).unwrap_or(0))
    }
}

/// 被引用的 object 属于哪个 blob。
pub(super) fn blob_of_objects(m: &Multi) -> BTreeMap<ObjectId, BlobId> {
    m.meta
        .with(|c| {
            let mut stmt = c.prepare("SELECT DISTINCT object_id, blob_id FROM slice")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            let mut out = BTreeMap::new();
            for row in rows {
                let (o, b) = row?;
                out.insert(
                    ObjectId(o.try_into().unwrap()),
                    BlobId(b.try_into().unwrap()),
                );
            }
            Ok(out)
        })
        .unwrap()
}

/// 每个被引用的 object 的副本按它所属文件当前策略的计数键算是几份，和那个策略要的保底份数；
/// 一份副本都没有的也在里面（0 份）。
fn copy_counts(m: &Multi, policies: &FilePolicies) -> BTreeMap<ObjectId, (usize, usize)> {
    let view = m.view.lock().unwrap().clone();
    let replicas = m.replicas();
    blob_of_objects(m)
        .into_iter()
        .map(|(o, blob)| {
            let min = &policies.of_blob(blob).min_copies;
            let n = replicas
                .get(&o)
                .map_or(0, |locs| min.count(&view, locs.iter().copied()));
            (o, (n, min.required()))
        })
        .collect()
}

fn arb_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (0..FILES, 0u64..40, prop::collection::vec(any::<u8>(), 1..14))
            .prop_map(|(file, off, data)| Step::Write { file, off, data }),
        3 => (0..FILES).prop_map(Step::Flush),
        1 => any::<bool>().prop_map(Step::Compression),
        1 => Just(Step::CompactAll),
        1 => (0..FILES, 0u64..50).prop_map(|(f, len)| Step::Truncate(f, len)),
        3 => (0..POLICY_VARIANTS).prop_map(Step::Policy),
        3 => (0..POLICY_VARIANTS).prop_map(Step::PreviewedPolicy),
        2 => prop::option::of(0..POLICY_VARIANTS).prop_map(Step::FilePolicy),
        1 => Just(Step::ReconcileInvalidated),
        2 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Offline(i, b)),
        2 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Drain(i, b)),
        1 => (0usize..4).prop_map(Step::DrainWithoutFallback),
        1 => (0usize..4).prop_map(Step::Pending),
        3 => Just(Step::Reconcile),
        2 => Just(Step::Reclaim),
        1 => (0..FILES).prop_map(Step::Compact),
        2 => (0u64..300).prop_map(Step::Evict),
        1 => Just(Step::CacheJobs),
        1 => (0usize..4).prop_map(Step::Damage),
        1 => Just(Step::DeleteQuarantined),
        1 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Spare(i, b)),
        1 => any::<bool>().prop_map(Step::Fallback),
        1 => (0usize..4).prop_map(Step::FallbackNamed),
        3 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Encrypt(i, b)),
        1 => any::<bool>().prop_map(Step::ChangeMaster),
        2 => Just(Step::Rewrite),
    ]
}

/// 对第 `i` 个存储位置的改动，强制移除另外测。
fn arb_change() -> impl Strategy<Value = (usize, LocationChange)> {
    let tags = |i: usize, disk: &str, spare: bool| {
        let mut t = crate::placement::Tags::from([("disk".into(), format!("{disk}{}", i / 4))]);
        if spare {
            t.insert("spare".into(), "y".into());
        }
        LocationChange::Tags(t)
    };
    (0usize..4).prop_flat_map(move |i| {
        prop_oneof![
            3 => any::<bool>().prop_map(|fallback| LocationChange::Drain { fallback }),
            2 => Just(LocationChange::Enable),
            2 => (any::<bool>(), any::<bool>())
                .prop_map(move |(b, spare)| tags(i, if b { "a" } else { "b" }, spare)),
        ]
        .prop_map(move |c| (i, c))
    })
}

/// 只改设置和存储位置的状态的步骤，预览要对得上的那些。
fn arb_setting_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        5 => arb_change().prop_map(|(i, c)| Step::PreviewedChange(i, c)),
        2 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Full(i, b)),
        1 => (0usize..4).prop_map(Step::ReadOnly),
        1 => (0usize..4).prop_map(Step::Pending),
        1 => any::<bool>().prop_map(Step::RecoveryHold),
        1 => prop::option::of(0usize..4).prop_map(Step::Held),
        4 => (0..POLICY_VARIANTS).prop_map(Step::PreviewedPolicy),
        1 => (0..POLICY_VARIANTS).prop_map(Step::Policy),
        1 => prop::option::of(0..POLICY_VARIANTS).prop_map(Step::FilePolicy),
        2 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Offline(i, b)),
        2 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Drain(i, b)),
        1 => (0usize..4).prop_map(Step::DrainWithoutFallback),
        1 => (0u64..300).prop_map(Step::Evict),
        1 => (0usize..4).prop_map(Step::Damage),
        1 => Just(Step::DeleteQuarantined),
        1 => Just(Step::Reclaim),
        1 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Spare(i, b)),
        1 => any::<bool>().prop_map(Step::Fallback),
        1 => (0usize..4).prop_map(Step::FallbackNamed),
    ]
}

fn run(steps: &[Step], unit: u64) -> Result<(), String> {
    run_then_remove(steps, None, unit)
}

/// 做完这些步骤之后，给了 `remove` 时预览并强制移除这个存储位置，核对之后就结束。
/// `unit`：所有大小放大的倍数。
fn run_then_remove(steps: &[Step], remove: Option<usize>, unit: u64) -> Result<(), String> {
    let m = Multi::stretched(4, copies(1), unit);
    // 有加密的步骤时才准备主密钥：要落盘，慢一些。
    let encrypts = |s: &Step| matches!(s, Step::Encrypt(..));
    let _keys = steps.iter().any(encrypts).then(|| {
        let dir = tempfile::tempdir().unwrap();
        m.meta.keep_master_keys_in(dir.path().into());
        let id = crate::keys::prepare_master(&m.meta, false).unwrap();
        super::encryption::confirm(&m.meta, id);
        dir
    });
    let ids = [m.layer.create().unwrap(), m.layer.create().unwrap()];
    // 预览按文件计数，文件是有 inode 的 blob。
    for id in ids {
        add_inode(&m, id);
    }
    let mut models: [Vec<u8>; FILES] = Default::default();
    let mut policies = FilePolicies {
        ids,
        default: copies(1),
        own: None,
    };
    for (n, step) in steps.iter().enumerate() {
        let before = copy_counts(&m, &policies);
        match step {
            Step::CompactAll => {
                m.clock.advance(Duration::from_secs(2 * 24 * 3600));
                m.layer
                    .compact_all_with(&mut |_, _| true)
                    .map_err(|e| format!("{n} compact all {e}"))?;
            }
            Step::Encrypt(i, on) => {
                let name = format!("loc{i}");
                let done = match crate::encryption::set_encrypted(&m.layer, &name, *on) {
                    Ok(false) if *on => crate::encryption::change_data_key(&m.layer, &name),
                    r => r.map(drop),
                };
                // 只有离线的（没有地方存密钥）做不成。
                if let Err(e) = done
                    && !e.to_string().contains("不在线")
                {
                    return Err(format!("{n} encrypt {e}"));
                }
            }
            Step::ChangeMaster(leaked) => {
                if crate::encryption::current_master(&m.meta).is_ok_and(|c| c.is_some()) {
                    let id = crate::keys::prepare_master(&m.meta, true).unwrap();
                    super::encryption::confirm(&m.meta, id);
                    crate::encryption::change_master(&m.layer, *leaked)
                        .map_err(|e| format!("{n} change master {e}"))?;
                }
            }
            Step::Rewrite => {
                let problems = crate::encryption::upkeep(&m.layer);
                if !problems.is_empty() {
                    return Err(format!("{n} upkeep {problems:?}"));
                }
                // 恢复后保护期间不重写。
                let r = m.layer.rewrite_copies_with(&mut |_, _| true);
                if r.is_err() && m.layer.recovery_hold().unwrap().is_none() {
                    return Err(format!("{n} rewrite {r:?}"));
                }
                crate::encryption::upkeep(&m.layer);
            }
            Step::Compression(on) => crate::compression::set(&m.meta, Some(*on)).unwrap(),
            Step::Write { file, off, data } => {
                let (off, data) = (off * unit, &super::stretch(data, unit));
                m.layer
                    .write_at(ids[*file], off, data)
                    .map_err(|e| format!("{n} write {e}"))?;
                let model = &mut models[*file];
                let end = off as usize + data.len();
                if model.len() < end {
                    model.resize(end, 0);
                }
                model[off as usize..end].copy_from_slice(data);
            }
            Step::Flush(file) => {
                // 存储位置离线或被排空时刷出可以失败，但失败后内容必须不变。
                // 成功时新写的 object 都达到了它所属文件的保底份数（必要时靠备用存储位置）。
                if m.flush(ids[*file]).is_ok() {
                    for (o, (have, need)) in copy_counts(&m, &policies) {
                        if !before.contains_key(&o) && have < need {
                            return Err(format!("{n} 刷出成功，新的 object {o:?} 只有 {have} 份"));
                        }
                    }
                }
            }
            Step::Truncate(file, len) => match m.layer.truncate(ids[*file], len * unit) {
                Ok(()) => models[*file].resize((len * unit) as usize, 0),
                Err(DataError::NoLocation) | Err(DataError::MinCopiesNotMet { .. }) => {}
                Err(e) => return Err(format!("{n} truncate {e}")),
            },
            Step::Policy(k) => {
                policies.default = policy_variant(*k);
                m.set_policy(policies.default.clone());
            }
            Step::PreviewedPolicy(k) => {
                policies.default = policy_variant(*k);
                check_preview(&m, &ids, &policies).map_err(|e| format!("{n} {e}"))?;
            }
            Step::PreviewedChange(i, change) => {
                check_location_preview(&m, &policies, *i, change)
                    .map_err(|e| format!("{n} {change:?} {e}"))?;
            }
            Step::Full(i, b) => m.edit_location(*i, |l| l.free = b.then_some(0)),
            Step::ReadOnly(i) => m.edit_location(*i, |l| l.desired = DesiredState::ReadOnly),
            Step::Pending(i) => {
                let used = m.replicas().values().any(|l| l.contains(&lid(*i)))
                    || m.quarantined().keys().any(|(_, l)| *l == lid(*i));
                if !used {
                    m.edit_location(*i, |l| l.desired = DesiredState::Pending);
                }
            }
            Step::RecoveryHold(b) => hold_recovery(&m, *b),
            Step::Held(None) => clear_held(&m),
            Step::Held(Some(i)) => {
                let on = m.replicas();
                if let Some((o, _)) = on.iter().find(|(_, locs)| locs.contains(&lid(*i))) {
                    m.meta
                        .with(|c| {
                            c.execute(
                                "INSERT OR REPLACE INTO repair_held VALUES(?1, ?2, 'corrupt', 0)",
                                rusqlite::params![o.0.as_slice(), lid(*i).0.as_slice()],
                            )?;
                            Ok(())
                        })
                        .unwrap();
                }
            }
            Step::FilePolicy(k) => {
                policies.own = k.map(policy_variant);
                m.set_blob_policy(ids[1], policies.own.clone());
                m.layer.invalidate(&[ids[1]]);
            }
            Step::ReconcileInvalidated => {
                let before = replica_rows(&m);
                m.layer
                    .reconcile_invalidated_with(&mut |_, _| true)
                    .map_err(|e| format!("{n} reconcile invalidated {e}"))?;
                check_drain_removals(&m, &policies, &before, &replica_rows(&m))
                    .map_err(|e| format!("{n} {e}"))?;
            }
            Step::Offline(i, b) => m.set_offline(*i, *b),
            Step::Drain(i, b) => m.edit_location(*i, |l| {
                l.desired = if *b {
                    DesiredState::Drained
                } else {
                    DesiredState::Enabled
                };
                l.drain_fallback = true;
            }),
            Step::DrainWithoutFallback(i) => m.edit_location(*i, |l| {
                l.desired = DesiredState::Drained;
                l.drain_fallback = false;
            }),
            Step::Reconcile => {
                let before = replica_rows(&m);
                m.layer
                    .reconcile()
                    .map_err(|e| format!("{n} reconcile {e}"))?;
                check_drain_removals(&m, &policies, &before, &replica_rows(&m))
                    .map_err(|e| format!("{n} {e}"))?;
            }
            Step::Reclaim => {
                m.clock.advance(Duration::from_secs(3600));
                m.layer.reclaim().map_err(|e| format!("{n} reclaim {e}"))?;
            }
            Step::Compact(file) => {
                let _ = m.layer.compact_blob(ids[*file], true);
            }
            Step::Evict(secs) => {
                m.clock.advance(Duration::from_secs(*secs));
                m.layer.flush_touches();
                m.layer
                    .evict_expired()
                    .map_err(|e| format!("{n} evict {e}"))?;
            }
            Step::CacheJobs => {
                m.layer.run_cache_jobs(10);
            }
            Step::Damage(i) => {
                let target = m
                    .replicas()
                    .into_iter()
                    .find(|(_, locs)| locs.contains(&lid(*i)))
                    .map(|(o, _)| o);
                if let Some(object) = target {
                    let control = &m.controls[*i];
                    let (id, object) = (object, m.file_name(object, lid(*i)));
                    let original = control.read_directly(object);
                    control.overwrite_directly(object, b"garbage".to_vec());
                    m.layer.check().map_err(|e| format!("{n} check {e}"))?;
                    if !m.quarantined().contains_key(&(id, lid(*i)))
                        && let Some(original) = original
                    {
                        control.overwrite_directly(object, original);
                    }
                }
            }
            // 恢复后保护期间拒绝删除。
            Step::DeleteQuarantined if m.layer.recovery_hold().unwrap().is_some() => {}
            Step::DeleteQuarantined => {
                m.layer
                    .delete_quarantined(&crate::data::QuarantineSelection::All {
                        location: None,
                        until: None,
                    })
                    .map_err(|e| format!("{n} delete quarantined {e}"))?;
            }
            Step::Spare(i, b) => m.edit_location(*i, |l| {
                if *b {
                    l.tags.insert("spare".into(), "y".into());
                } else {
                    l.tags.remove("spare");
                }
            }),
            Step::Fallback(b) => m.set_fallback(b.then(spare_selector)),
            Step::FallbackNamed(i) => m.set_fallback(Some(Selector::named([lid(*i), lid(GONE)]))),
        }
        // 等后台的写结束再往下走：每一步之后的状态只由步骤决定，失败的用例才能重现和缩小。
        m.layer.wait_background_writes();
        // 不管哪一步，被引用的 object 都至少有一份副本；调和、淘汰、回收不会让一个 object
        // 的副本（按计数键算）降到保底份数以下，本来就不够的不会更少。
        let after = copy_counts(&m, &policies);
        if let Some((o, _)) = after.iter().find(|(_, (have, _))| *have == 0) {
            return Err(format!("{n} {step:?} 之后 object {o:?} 一份副本都没有"));
        }
        // 启用之前什么都不往那里放。
        let pending = |l: &LocationId| {
            let view = m.view.lock().unwrap();
            view[Multi::index_of(*l)].desired == DesiredState::Pending
        };
        if m.replicas().values().flatten().any(pending) {
            return Err(format!("{n} {step:?} 之后待启用的存储位置上有副本"));
        }
        // 备用副本的标记只在缓存副本上。
        if durable_fallback_replicas(&m) > 0 {
            return Err(format!("{n} {step:?} 之后有持久副本带着备用副本的标记"));
        }
        // 因为损坏而隔离的副本，文件一直留着，直到用户确认删除。
        for ((o, l), reason) in m.quarantined() {
            let file = m.file_name(o, l);
            if reason == QuarantineReason::Corrupt && !m.controls[Multi::index_of(l)].contains(file)
            {
                return Err(format!("{n} {step:?} 之后被隔离的 {o:?}@{l:?} 的文件没了"));
            }
        }
        // 隔离会让算数的副本变少，那是检查的本意，不在这一条之内。
        if matches!(
            step,
            Step::Reconcile | Step::ReconcileInvalidated | Step::Evict(_) | Step::Reclaim
        ) {
            for (o, (had, need)) in &before {
                let have = after.get(o).map_or(0, |a| a.0);
                if have < (*need).min(*had) {
                    return Err(format!(
                        "{n} {step:?} 让 object {o:?} 从 {had} 份降到 {have} 份，保底 {need} 份"
                    ));
                }
            }
        }
        // 读：数据层在可读时必须给出模型的内容；读不到只能是“暂不可用”，不能是错的内容。
        for (id, model) in ids.iter().zip(&models) {
            match m.layer.read_at(*id, 0, model.len() as u64 + 5) {
                Ok(got) => {
                    if got != *model {
                        return Err(format!("{n} 读到的内容与模型不同 {step:?}"));
                    }
                }
                Err(DataError::ObjectUnavailable(_)) => {}
                Err(e) => return Err(format!("{n} read {e}")),
            }
        }
    }
    if let Some(i) = remove {
        return check_location_preview(&m, &policies, i, &LocationChange::Remove);
    }
    // 收尾：全部恢复、写出、调和到稳定，内容和副本分布都必须正确。
    hold_recovery(&m, false);
    clear_held(&m);
    for i in 0..4 {
        m.edit_location(i, |l| l.free = None);
        m.set_offline(i, false);
        m.edit_location(i, |l| l.desired = DesiredState::Enabled);
    }
    m.set_policy(copies(2));
    m.set_blob_policy(ids[1], None);
    for id in ids {
        m.flush(id).map_err(|e| format!("收尾 flush {e}"))?;
    }
    m.layer.wait_background_writes();
    for _ in 0..3 {
        m.layer
            .reconcile()
            .map_err(|e| format!("收尾 reconcile {e}"))?;
        m.clock.advance(Duration::from_secs(3600));
        // 持久副本补齐之后，留下的缓存副本（写缓存、读缓存、为保底份数留下的）都到期淘汰。
        m.layer.evict_expired().map_err(|e| e.to_string())?;
        m.layer.reclaim().map_err(|e| e.to_string())?;
    }
    // 重写做完：每份算数的副本都是存储位置现在的方式，旧的数据密钥一把不剩（被隔离的副本用着的除外）。
    // 先收尾：离线过的，怀疑泄露之后的数据密钥这时才换。
    crate::encryption::upkeep(&m.layer);
    let left = m
        .layer
        .rewrite_copies_with(&mut |_, _| true)
        .map_err(|e| format!("收尾 rewrite {e}"))?;
    if left.failed + left.damaged + left.waiting.len() > 0 {
        return Err(format!("收尾没有重写完：{left:?}"));
    }
    m.clock.advance(Duration::from_secs(3600));
    m.layer.reclaim().map_err(|e| e.to_string())?;
    let problems = crate::encryption::upkeep(&m.layer);
    if !problems.is_empty() {
        return Err(format!("收尾 upkeep {problems:?}"));
    }
    let stale: i64 = m
        .meta
        .with(|c| {
            Ok(c.query_row(
                "SELECT (SELECT COUNT(*) FROM replica r JOIN location l USING(location_id)
                         WHERE r.key_id <> l.key_id AND r.quarantined_at IS NULL)",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    if stale > 0 {
        return Err(format!("收尾还有 {stale} 份旧的副本"));
    }
    for (id, model) in ids.iter().zip(&models) {
        let got = m
            .layer
            .read_at(*id, 0, model.len() as u64 + 5)
            .map_err(|e| format!("收尾读 {e}"))?;
        if got != *model {
            return Err("收尾内容不同".into());
        }
    }
    // 有被隔离副本的存储位置，在用户删掉那份副本之前不再放这个 object 的新副本，
    // 所以期望的份数是 2 和剩下能放的存储位置数里小的那个。
    let quarantined = m.quarantined();
    for (o, locs) in m.replicas() {
        let blocked = quarantined.keys().filter(|(q, _)| *q == o).count();
        let want = 2.min(4 - blocked);
        if locs.len() != want {
            return Err(format!(
                "object {o:?} 有 {} 份副本，期望 {want}（{blocked} 个存储位置有它被隔离的副本）",
                locs.len()
            ));
        }
    }
    // 全部在线、策略凑得够：不再有备用副本。
    if !m.fallback_replicas().is_empty() || durable_fallback_replicas(&m) > 0 {
        return Err("收尾之后还有备用副本".into());
    }
    m.check_consistent()
}

/// 每个 object 算数的副本：(所在的存储位置, 是缓存副本, 是备用副本)。
type ReplicaRows = BTreeMap<ObjectId, Vec<(LocationId, bool, bool)>>;

fn replica_rows(m: &Multi) -> ReplicaRows {
    m.meta
        .with(|c| {
            let mut stmt = c.prepare(
                "SELECT object_id, location_id, expire_at IS NOT NULL, fallback FROM replica
                 WHERE quarantined_at IS NULL",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            })?;
            let mut out = ReplicaRows::new();
            for row in rows {
                let (o, l, cache, fallback) = row?;
                out.entry(ObjectId(o.try_into().unwrap()))
                    .or_default()
                    .push((LocationId(l.try_into().unwrap()), cache, fallback));
            }
            Ok(out)
        })
        .unwrap()
}

/// 调和去掉了排空中的存储位置上的持久副本（移除或转成缓存副本）时：要么要求已经满足（它是
/// 多余的），要么这次排空可以用备用存储位置、而且保底份数靠备用副本才够（备用副本接下了它）。
/// 别处放不下、又没有备用副本接下的，排空不能去掉它。
fn check_drain_removals(
    m: &Multi,
    policies: &FilePolicies,
    before: &ReplicaRows,
    after: &ReplicaRows,
) -> Result<(), String> {
    let view = m.view.lock().unwrap().clone();
    let quarantined = m.quarantined();
    let blobs = blob_of_objects(m);
    for (o, rows) in before {
        let Some(blob) = blobs.get(o) else {
            continue;
        };
        let policy = policies.of_blob(*blob);
        let min = &policy.min_copies;
        let now = after.get(o).cloned().unwrap_or_default();
        for &(loc, cache, _) in rows {
            let Some(info) = view.iter().find(|l| l.id == loc) else {
                continue;
            };
            if cache
                || info.desired != DesiredState::Drained
                || now.iter().any(|&(l, c, _)| l == loc && !c)
            {
                continue;
            }
            let durable: Vec<LocationId> = now.iter().filter(|r| !r.1).map(|r| r.0).collect();
            let blocked: BTreeSet<LocationId> = quarantined
                .keys()
                .filter(|(q, _)| q == o)
                .map(|(_, l)| *l)
                .collect();
            let plan = crate::placement::plan_avoiding(policy, &view, &durable, &blocked);
            if plan.full() {
                continue;
            }
            let with = now.iter().map(|r| r.0);
            let without = now.iter().filter(|r| !r.2).map(|r| r.0);
            let replaced = info.drain_fallback
                && min.count(&view, with) >= min.required()
                && min.count(&view, without) < min.required();
            if !replaced {
                return Err(format!(
                    "调和去掉了排空中的 {loc:?} 上 {o:?} 的副本，要求没有满足，也不是备用副本接下了它"
                ));
            }
        }
    }
    Ok(())
}

fn add_inode(m: &Multi, blob: BlobId) {
    m.meta
        .with(|c| {
            Ok(c.execute(
                "INSERT INTO inode(kind, mode, uid, gid, atime, mtime, ctime, nlink, blob_id)
                 VALUES(0, 0, 0, 0, 0, 0, 0, 1, ?1)",
                rusqlite::params![blob.0.as_slice()],
            )?)
        })
        .unwrap();
}

pub(super) fn hold_recovery(m: &Multi, on: bool) {
    m.meta
        .put_param("recovery_hold", on.then_some("1 snapshot -"))
        .unwrap();
}

fn clear_held(m: &Multi) {
    m.meta
        .with(|c| Ok(c.execute("DELETE FROM repair_held", [])?))
        .unwrap();
}

/// 按现在的设置调和到不再变化：返回这时的副本，和最后一次出错的 object 数。
fn settle(m: &Multi) -> Result<(ReplicaRows, usize), String> {
    let mut before = replica_rows(m);
    for _ in 0..6 {
        let r = m.layer.reconcile().map_err(|e| format!("reconcile {e}"))?;
        let now = replica_rows(m);
        if now == before {
            return Ok((before, r.failed));
        }
        before = now;
    }
    Err("按原来的设置调和了几次还在变".into())
}

fn object_sizes(m: &Multi) -> BTreeMap<ObjectId, u64> {
    m.meta
        .with(|c| {
            let mut stmt = c.prepare("SELECT object_id, stored_size FROM object")?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
            let mut out = BTreeMap::new();
            for row in rows {
                let (o, size) = row?;
                out.insert(ObjectId(o.try_into().unwrap()), size as u64);
            }
            Ok(out)
        })
        .unwrap()
}

/// 副本少于策略要求的，和少于保底份数的 object，各带所属的文件。
fn files_short(m: &Multi, policies: &FilePolicies) -> [BTreeSet<(ObjectId, BlobId)>; 2] {
    let view = m.view.lock().unwrap().clone();
    let sizes = object_sizes(m);
    let mut out = [BTreeSet::new(), BTreeSet::new()];
    for (o, blob) in blob_of_objects(m) {
        let policy = policies.of_blob(blob);
        let replicas = m.meta.with(|c| crate::data::replicas_of(c, o)).unwrap();
        let view = crate::placement::needing_room(&view, sizes[&o], |_| 0);
        let plan = crate::placement::plan_avoiding(
            policy,
            &view,
            &replicas.durable(),
            &replicas.quarantined,
        );
        if !plan.full() || !plan.add.is_empty() {
            out[0].insert((o, blob));
        }
        let min = &policy.min_copies;
        if min.count(&view, replicas.counted.iter().map(|r| r.loc)) < min.required() {
            out[1].insert((o, blob));
        }
    }
    out
}

/// 预览对第 `i` 个存储位置的改动，不改变任何东西。`shared` 是哪些存储位置共用可用空间。
pub(super) fn preview_change_at(
    m: &Multi,
    policies: &crate::location_preview::Policies,
    shared: &[(LocationId, u64)],
    i: usize,
    change: &LocationChange,
) -> LocationPreview {
    m.layer.flush_verified();
    let view = m.view.lock().unwrap().clone();
    let fallback = m.fallback.lock().unwrap().clone();
    let input = crate::location_preview::Input {
        before: &view,
        shared,
        fallback: fallback.as_ref(),
        policies,
        loc: lid(i),
        changes: std::slice::from_ref(change),
        now: m.clock.now().0,
    };
    let tables = || {
        m.meta
            .with(|c| {
                Ok(c.query_row(
                    "SELECT (SELECT COUNT(*) FROM replica), (SELECT COUNT(*) FROM reclaim_queue),
                            total_changes()",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )?)
            })
            .unwrap()
    };
    let was = tables();
    let [out, one_by_one] = [usize::MAX, 0].map(|remember| {
        m.meta
            .with(|c| {
                crate::location_preview::estimate_remembering(c, &input, remember, &mut |_, _| true)
            })
            .unwrap()
            .unwrap()
            .0
    });
    assert_eq!(out, one_by_one, "相同的 object 只算一次，结果不一样");
    assert_eq!(tables(), was, "预览改了元数据库");
    out
}

/// 照着 `change` 改第 `i` 个存储位置。强制移除：副本、待删除和暂缓修复的记录、视图里的它都去掉。
fn apply_change(m: &Multi, i: usize, change: &LocationChange) {
    let mut view = m.view.lock().unwrap();
    *view = crate::location_preview::changed_view(&view, lid(i), std::slice::from_ref(change));
    if *change != LocationChange::Remove {
        return;
    }
    m.layer.detach(lid(i));
    m.meta
        .with(|c| crate::locations::forget_replicas(c, lid(i)))
        .unwrap();
}

/// 改之前的预览，和照着改了之后调和（排空还有淘汰）真正做的一样。
fn check_location_preview(
    m: &Multi,
    policies: &FilePolicies,
    i: usize,
    change: &LocationChange,
) -> Result<(), String> {
    let (before, mut failed) = settle(m)?;
    let short_before = files_short(m, policies);
    let mut known = crate::location_preview::Policies::new(policies.default.clone());
    if let Some(own) = &policies.own {
        known.set(policies.ids[1], own.clone());
    }
    let p = preview_change_at(m, &known, &[], i, change);
    let now = m.view.lock().unwrap().clone();
    let removing = m.meta.with(|c| crate::locations::losses(c, lid(i), &now));
    let removing = removing.map_err(|e| e.to_string())?;
    apply_change(m, i, change);
    let blobs = blob_of_objects(m);
    let sizes = object_sizes(m);
    if *change == LocationChange::Remove {
        // 移除之后、调和之前：别处没有好副本的、好副本都读不到的。
        let view = m.view.lock().unwrap().clone();
        let (mut lost, mut unreadable) = (0, 0);
        for o in blobs.keys() {
            let had = before
                .get(o)
                .is_some_and(|r| r.iter().any(|r| r.0 == lid(i)));
            let left = m
                .meta
                .with(|c| crate::data::replicas_of(c, *o))
                .unwrap()
                .counted;
            let good: Vec<_> = left.iter().filter(|r| !r.held).collect();
            if had && good.is_empty() {
                lost += 1;
            } else if had
                && !good
                    .iter()
                    .any(|r| view.iter().any(|l| l.id == r.loc && l.available()))
            {
                unreadable += 1;
            }
        }
        let said = [&p.lost, &p.unreadable, &p.quarantined].map(|l| l.objects.count as usize);
        let counted = [
            removing.lost,
            removing.unreadable,
            removing.quarantined_only,
        ];
        // 移除时自己数的，和预览说的、实际的都一样，也是同一些 object。
        if said[..2] != [lost, unreadable] || counted != said || removing.digest != p.loss_digest {
            return Err(format!(
                "预览说丢失、读不到、只剩隔离的 {said:?}，移除时数的 {removing:?}，实际 {:?}",
                (lost, unreadable)
            ));
        }
    }
    failed += m
        .layer
        .reconcile()
        .map_err(|e| format!("reconcile {e}"))?
        .failed;
    if failed > 0 {
        return Ok(());
    }
    // 改动之前不少、之后少于策略要求的，和少于保底份数的。
    let short: Vec<usize> = files_short(m, policies)
        .iter()
        .zip(&short_before)
        .map(|(now, was)| {
            now.difference(was)
                .map(|(_, b)| *b)
                .collect::<BTreeSet<_>>()
        })
        .map(|blobs| blobs.len())
        .collect();
    if [p.files_below_policy, p.files_below_min] != short[..] {
        return Err(format!(
            "预览说 {} 个文件少于策略、{} 个少于保底，实际 {short:?}",
            p.files_below_policy, p.files_below_min
        ));
    }
    type Moved = BTreeMap<String, (u64, u64)>;
    let gone = |after: &ReplicaRows, keep: &dyn Fn(LocationId) -> bool| -> Moved {
        let mut out = Moved::new();
        for (o, was) in before.iter().filter(|(o, _)| blobs.contains_key(o)) {
            let now = after.get(o);
            for r in was.iter().filter(|r| keep(r.0)) {
                if !now.is_some_and(|n| n.iter().any(|x| x.0 == r.0)) {
                    let e = out
                        .entry(format!("loc{}", Multi::index_of(r.0)))
                        .or_default();
                    *e = (e.0 + 1, e.1 + sizes[o]);
                }
            }
        }
        out
    };
    let after = replica_rows(m);
    let mut copied = Moved::new();
    for (o, now) in after.iter().filter(|(o, _)| blobs.contains_key(o)) {
        let was = before.get(o);
        for r in now {
            if !was.is_some_and(|w| w.iter().any(|x| x.0 == r.0)) {
                let e = copied
                    .entry(format!("loc{}", Multi::index_of(r.0)))
                    .or_default();
                *e = (e.0 + 1, e.1 + sizes[o]);
            }
        }
    }
    let said: Moved = p
        .targets
        .iter()
        .filter(|t| !t.placed.is_zero())
        .map(|t| (t.location.clone(), (t.placed.count, t.placed.bytes)))
        .collect();
    if said != copied {
        return Err(format!("预览说复制 {said:?}，调和实际 {copied:?}"));
    }
    let here = format!("loc{i}");
    let mut said_removed: Moved = p
        .reclaim_from
        .iter()
        .map(|(l, a)| (l.clone(), (a.count, a.bytes)))
        .collect();
    let said_here = said_removed.remove(&here);
    let removed = gone(&after, &|l| l != lid(i));
    if said_removed != removed {
        return Err(format!("预览说移除 {said_removed:?}，调和实际 {removed:?}"));
    }
    let LocationChange::Drain { .. } = change else {
        if *change != LocationChange::Remove && said_here != gone(&after, &|_| true).remove(&here) {
            return Err(format!("预览说从 {here} 移除 {said_here:?}，和实际不同"));
        }
        return Ok(());
    };
    // 缓存副本由淘汰去掉。几个都在排空时先淘汰哪个看到期时间，预览不管。
    let drained = |l: &&LocationInfo| l.desired == DesiredState::Drained;
    if m.view.lock().unwrap().iter().filter(drained).count() > 1 {
        return Ok(());
    }
    let waits = m
        .layer
        .drain_blockers(lid(i))
        .map_err(|e| e.to_string())?
        .waits;
    m.layer.evict_expired().map_err(|e| e.to_string())?;
    let left = replica_rows(m);
    let removed_here = gone(&left, &|l| l == lid(i)).remove(&here);
    if said_here != removed_here {
        return Err(format!("预览说搬空 {said_here:?}，实际 {removed_here:?}"));
    }
    let of = |kinds: &[Obstacle]| {
        let list = p.stuck.iter().filter(|s| kinds.contains(&s.why));
        list.fold((0, 0), |a, s| {
            (a.0 + s.amount.count as usize, a.1 + s.amount.bytes)
        })
    };
    let unplaced = of(&[
        Obstacle::Named,
        Obstacle::NoMatch,
        Obstacle::Quarantined,
        Obstacle::NoRoom,
        Obstacle::Unwritable,
    ]);
    let protected = m.layer.drain_blockers(lid(i)).map_err(|e| e.to_string())?;
    let protected = protected.protected;
    let said = (
        unplaced,
        of(&[Obstacle::Named]),
        of(&[Obstacle::Unreachable]),
        of(&[Obstacle::MinCopies]),
    );
    let real = (waits.unplaced, waits.named, waits.unreachable, protected);
    if said != real {
        return Err(format!(
            "预览说留下 {said:?}（放不下、点名、等上线、保底），实际 {real:?}：{:?}",
            p.stuck
        ));
    }
    Ok(())
}

/// 默认的策略换成 `policies.default`：换之前的预览和换了之后调和真正做的一样。先按原来的设置
/// 调和到不再变化，免得把那时就该做的事算进来。
fn check_preview(m: &Multi, ids: &[BlobId; FILES], policies: &FilePolicies) -> Result<(), String> {
    let old = m.policy.lock().unwrap().default.clone();
    let reconcile = || m.layer.reconcile().map_err(|e| format!("reconcile {e}"));
    let (before, mut failed) = settle(m)?;
    let follow: Vec<BlobId> = match policies.own {
        Some(_) => vec![ids[0]],
        None => ids.to_vec(),
    };
    let preview = preview_policy(m, &follow, &old, &policies.default);
    m.set_policy(policies.default.clone());
    failed += reconcile()?.failed;
    if failed > 0 {
        // 有复制没做成（没有读得到的副本、挡在那里的文件还没回收）：预览不读存储位置，不比。
        return Ok(());
    }
    let after = replica_rows(m);
    let sizes = object_sizes(m);
    let name = |l: LocationId| format!("loc{}", Multi::index_of(l));
    let blobs = blob_of_objects(m);
    let mut copied: BTreeMap<String, u64> = BTreeMap::new();
    let mut removed: BTreeMap<String, u64> = BTreeMap::new();
    let mut fewer: BTreeMap<BlobId, usize> = BTreeMap::new();
    for (o, was) in &before {
        let Some(blob) = blobs.get(o) else { continue };
        let empty = Vec::new();
        let now = after.get(o).unwrap_or(&empty);
        let had = |l: LocationId| was.iter().any(|r| r.0 == l && !r.1);
        for r in now.iter().filter(|r| !was.iter().any(|w| w.0 == r.0)) {
            *copied.entry(name(r.0)).or_default() += sizes[o];
        }
        for w in was.iter().filter(|w| !now.iter().any(|r| r.0 == w.0)) {
            *removed.entry(name(w.0)).or_default() += sizes[o];
        }
        let a = was.iter().filter(|r| !r.1 || r.2).count();
        let b = now.iter().filter(|r| !r.1 || r.2 || had(r.0)).count();
        if b < a {
            let worst = fewer.entry(*blob).or_default();
            *worst = (*worst).max(a - b);
        }
    }
    let mut said: BTreeMap<String, u64> = BTreeMap::new();
    for r in &preview.routes {
        *said.entry(r.to.clone()).or_default() += r.bytes;
    }
    let said_removed: BTreeMap<String, u64> = preview.reclaim_from.iter().cloned().collect();
    if (&said, &said_removed) != (&copied, &removed) {
        return Err(format!(
            "预览说复制 {said:?}、移除 {said_removed:?}，调和实际复制 {copied:?}、移除 {removed:?}"
        ));
    }
    let differs = match (&preview.fewer, fewer.values().max()) {
        (None, None) => false,
        (Some(f), Some(most)) => f.files != fewer.len() || f.from - f.to > *most,
        _ => true,
    };
    if differs {
        return Err(format!(
            "预览说 {:?} 会变少，调和实际少了 {fewer:?}",
            preview.fewer
        ));
    }
    Ok(())
}

/// 带着备用副本标记的持久副本的份数（应该总是 0）。
fn durable_fallback_replicas(m: &Multi) -> i64 {
    m.meta
        .with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM replica WHERE fallback=1 AND expire_at IS NULL",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

proptest! {
    /// 两个文件都有数据之后随便改设置和存储位置的状态：每次预览说的和调和做的一样。
    #[test]
    fn a_preview_says_what_reconcile_then_does(
        steps in prop::collection::vec(arb_setting_step(), 1..16), stretched in any::<bool>()
    ) {
        let mut all: Vec<Step> = (0..FILES)
            .flat_map(|file| [
                Step::Write { file, off: 0, data: vec![file as u8 + 1; 10] },
                Step::Flush(file),
            ])
            .collect();
        all.extend(steps);
        run(&all, if stretched { super::STRETCHED } else { 1 }).map_err(TestCaseError::fail)?;
    }

    /// 随便改设置和存储位置的状态之后强制移除一个：预览说的丢失、补齐和移除与实际一样。
    #[test]
    fn a_preview_of_a_forced_removal_says_what_then_happens(
        steps in prop::collection::vec(arb_setting_step(), 0..10), i in 0usize..4,
        stretched in any::<bool>(),
    ) {
        let mut all: Vec<Step> = (0..FILES)
            .flat_map(|file| [
                Step::Write { file, off: 0, data: vec![file as u8 + 1; 10] },
                Step::Flush(file),
            ])
            .collect();
        all.extend(steps);
        let unit = if stretched { super::STRETCHED } else { 1 };
        run_then_remove(&all, Some(i), unit).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn random_placement_changes_never_lose_or_corrupt_data(
        steps in prop::collection::vec(arb_step(), 1..40),
        stretched in any::<bool>(),
    ) {
        run(&steps, if stretched { super::STRETCHED } else { 1 }).map_err(TestCaseError::fail)?;
    }
}

/// 恢复后保护期间，剩下的副本又有在离线的存储位置上的：排空的预览说等它上线，和排空之后的状态一样。
/// 上面的随机测试很少碰到，这里把这样的几步全部试一遍。
#[test]
fn a_drain_previewed_under_the_recovery_hold_names_the_offline_locations() {
    let with_offline = |offline: usize| {
        let mut bad = Vec::new();
        for n in 0..2 * POLICY_VARIANTS * 4 * 2 {
            let (copies, then) = (n % 2 + 1, n / 2 % POLICY_VARIANTS);
            let (drained, fallback) = (n / 2 / POLICY_VARIANTS % 4, n / 8 / POLICY_VARIANTS == 1);
            if offline == drained {
                continue;
            }
            let steps = [
                Step::Write {
                    file: 0,
                    off: 0,
                    data: vec![1; 10],
                },
                Step::Flush(0),
                Step::PreviewedPolicy(copies),
                Step::Evict(300),
                Step::RecoveryHold(true),
                Step::Offline(offline, true),
                Step::Policy(then),
                Step::PreviewedChange(drained, LocationChange::Drain { fallback }),
            ];
            if let Err(e) = run(&steps, 1) {
                bad.push(format!("{:?}：{e}", &steps[2..]));
            }
        }
        bad
    };
    let bad: Vec<String> = std::thread::scope(|s| {
        let all: Vec<_> = (0..4).map(|o| s.spawn(move || with_offline(o))).collect();
        all.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    assert!(bad.is_empty(), "{} 个，第一个：{}", bad.len(), bad[0]);
}

#[test]
fn check_finds_missing_and_corrupt_replicas_and_repair_quarantines_them_for_reconcile_to_replace() {
    let m = Multi::new(3, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789abcdef0123").unwrap();
    m.flush(id).unwrap();
    let clean = m.layer.check().unwrap();
    assert_eq!(
        (clean.missing.len(), clean.corrupt.len(), clean.lost.len()),
        (0, 0, 0)
    );
    assert!(clean.checked >= 6);

    // 一个副本的文件消失，另一个 object 的一份副本内容被改坏。
    let reps = m.replicas();
    let mut it = reps.iter();
    let (o1, l1) = it.next().unwrap();
    let (o2, l2) = it.next().unwrap();
    let a = *l1.iter().next().unwrap();
    let b = *l2.iter().next().unwrap();
    assert!(m.controls[a.0[0] as usize - 1].remove_directly(*o1));
    m.controls[b.0[0] as usize - 1].overwrite_directly(*o2, b"garbage".to_vec());

    // 内容读取仍然正确（回退到好的副本）。
    assert_eq!(m.layer.read_at(id, 0, 20).unwrap(), b"0123456789abcdef0123");

    // 检查做完就修复，把两份都隔离：记录留着，损坏的那份文件也留着，不登记待删除。
    let fixed = m.layer.check().unwrap();
    assert_eq!(fixed.missing, vec![(*o1, a)]);
    assert_eq!(fixed.corrupt, vec![(*o2, b)]);
    assert!(fixed.lost.is_empty());
    assert_eq!(fixed.quarantined_count, 2);
    assert_eq!(
        m.quarantined(),
        BTreeMap::from([
            ((*o1, a), QuarantineReason::Missing),
            ((*o2, b), QuarantineReason::Corrupt)
        ])
    );
    assert!(m.controls[b.0[0] as usize - 1].contains(*o2));
    let pending: i64 = m
        .meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM reclaim_queue", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(pending, 0);
    // 调和在第三个存储位置上补一份，不碰被隔离的那份。
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.failed, r.unsatisfied), (2, 0, 0));
    assert!(m.replicas().values().all(|l| l.len() == 2));
    assert!(!m.replicas()[o1].contains(&a) && !m.replicas()[o2].contains(&b));
    m.reclaim_everything();
    assert!(m.controls[b.0[0] as usize - 1].contains(*o2));
    m.check_consistent().unwrap();
    // 再检查：被隔离的照旧是坏的，不再报告；其余都好；修复是幂等的。
    let again = m.layer.check().unwrap();
    assert_eq!(
        (
            again.missing.len(),
            again.corrupt.len(),
            again.quarantined_count
        ),
        (0, 0, 0)
    );
    assert_eq!(m.quarantined().len(), 2);
    assert_eq!(m.layer.read_at(id, 0, 20).unwrap(), b"0123456789abcdef0123");
}

#[test]
fn a_quarantined_file_in_the_way_stays_until_deleted_and_then_the_daemon_refills_in_place() {
    // 两个存储位置、两份：坏掉的那份只能补回原来的存储位置。
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (object, _) = m.replicas().into_iter().next().unwrap();
    m.controls[0].overwrite_directly(object, b"garbage".to_vec());
    // 修复把它隔离：不算数，文件留着。
    assert_eq!(m.layer.check().unwrap().quarantined_count, 1);
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([1])]);
    // 按常驻进程的节奏过很久：调和不往那里放新副本，回收不删被隔离的文件。
    m.run_like_the_daemon(Duration::from_secs(60 * 60));
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([1])]);
    assert!(m.controls[0].contains(object));
    assert_eq!(m.quarantined().len(), 1);
    // 用户确认删除之后：坏文件过了宽限期被回收，调和在原处补上一份。调和的间隔比租约短，
    // 每次复制失败都不能把那条待删除记录的期限往后推，否则它永远到不了期。
    let done = m
        .layer
        .delete_quarantined(&crate::data::QuarantineSelection::All {
            location: None,
            until: None,
        })
        .unwrap();
    assert_eq!(done.count, 1);
    m.run_like_the_daemon(Duration::from_secs(20 * 60));
    assert_eq!(replica_sets(&m), vec![BTreeSet::from([0, 1])]);
    m.check_consistent().unwrap();
    // 补回来的是好的：另一份读不到时靠它读。
    m.set_offline(1, true);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn check_reports_lost_objects_and_leaves_their_records_alone() {
    let m = Multi::new(2, copies(1));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (o, locs) = m.replicas().into_iter().next().unwrap();
    let l = *locs.iter().next().unwrap();
    assert!(m.controls[l.0[0] as usize - 1].remove_directly(o));
    let r = m.layer.check().unwrap();
    assert_eq!(r.lost, vec![o]);
    assert_eq!(r.quarantined_count, 0);
    assert_eq!(m.replicas()[&o].len(), 1);
    assert!(m.quarantined().is_empty());
    assert!(matches!(
        m.layer.read_at(id, 0, 6),
        Err(DataError::ObjectUnavailable(_))
    ));
}

#[test]
fn check_does_not_call_an_object_lost_while_a_location_is_unreachable() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (o, _) = m.replicas().into_iter().next().unwrap();
    assert!(m.controls[0].remove_directly(o));
    m.set_offline(1, true);
    let r = m.layer.check().unwrap();
    assert!(r.lost.is_empty());
    assert_eq!(
        r.quarantined_count, 0,
        "唯一核对过的是坏的，另一份读不到，不能动记录"
    );
    assert!(r.unreachable >= 1);
    assert!(m.quarantined().is_empty());
}

/// 写、刷出、整理、调和、回收同时进行，策略在 1 份和 2 份之间来回切换：
/// 每个线程始终读到自己写下的内容，最后副本分布和文件都一致。
#[test]
fn concurrent_writes_compaction_reconcile_and_reclaim_stay_consistent() {
    use std::sync::atomic::{AtomicBool, Ordering};
    // 租约和宽限期远长于任何一次操作；后台每圈让模拟时钟走一分钟，回收仍会有进展。
    let hour = Duration::from_secs(3600);
    let m = Multi::with_times(3, copies(2), hour, hour);
    let id = m.layer.create().unwrap();
    let done = AtomicBool::new(false);
    let layer = &m.layer;
    let m = &m;
    std::thread::scope(|s| {
        let writers: Vec<_> = (0..3u64)
            .map(|t| {
                s.spawn(move || {
                    let mut last = 0u8;
                    for round in 0..25u64 {
                        last = (round as u8).wrapping_mul(5).wrapping_add(t as u8 + 1);
                        let want = vec![last; 30];
                        layer.write_at(id, t * 30, &want).unwrap();
                        assert_eq!(layer.read_at(id, t * 30, 30).unwrap(), want);
                        if round % 4 == 0 {
                            layer.flush(id).unwrap();
                            assert_eq!(layer.read_at(id, t * 30, 30).unwrap(), want);
                        }
                    }
                    last
                })
            })
            .collect();
        let background = s.spawn(|| {
            let mut n = 0;
            while !done.load(Ordering::SeqCst) {
                n += 1;
                m.set_policy(copies(1 + n % 2));
                layer.flush(id).unwrap();
                layer.compact_blob(id, true).unwrap();
                layer.reconcile().unwrap();
                m.clock.advance(Duration::from_secs(60));
                layer.reclaim().unwrap();
            }
        });
        let results: Vec<_> = writers.into_iter().map(|h| h.join()).collect();
        done.store(true, Ordering::SeqCst);
        let background = background.join();
        let lasts: Vec<u8> = results.into_iter().map(|r| r.unwrap()).collect();
        background.unwrap();
        layer.flush(id).unwrap();
        layer.wait_background_writes();
        for (t, last) in lasts.iter().enumerate() {
            assert_eq!(
                layer.read_at(id, t as u64 * 30, 30).unwrap(),
                vec![*last; 30]
            );
        }
    });
    m.set_policy(copies(2));
    for _ in 0..3 {
        m.layer.reconcile().unwrap();
        m.reclaim_everything();
    }
    assert!(m.replicas().values().all(|l| l.len() == 2));
    m.check_consistent().unwrap();
}

/// 持久副本一份在 b 盘；读缓存、写缓存各一份在 a 盘，有效期 100 秒。
/// 用写缓存时写入只写写缓存（同时写 0 份持久副本）。
pub(super) fn cached(read: bool, write: bool) -> Policy {
    let spec = CacheRequirement {
        clauses: vec![ReplicaRequirementClause::n_of(
            1,
            Selector::tag("disk", "a"),
        )],
        ttl: Duration::from_secs(100),
    };
    Policy {
        durable_requirement: vec![ReplicaRequirementClause::n_of(
            1,
            Selector::tag("disk", "b"),
        )],
        min_copies: MinCopies::default(),
        read_cache: read.then(|| spec.clone()),
        write: if write {
            WritePolicy {
                concurrent_copies: Count::N(0),
                cache: Some(spec),
            }
        } else {
            WritePolicy::default()
        },
    }
}

fn on_disk(m: &Multi, disk: &str) -> usize {
    let want: Vec<LocationId> = if disk == "a" {
        vec![lid(0), lid(1)]
    } else {
        vec![lid(2), lid(3)]
    };
    m.replicas()
        .values()
        .flat_map(|s| s.iter())
        .filter(|l| want.contains(l))
        .count()
}

#[test]
fn reading_builds_a_cache_replica_that_survives_the_durable_one_going_offline_and_then_expires() {
    let m = Multi::new(4, cached(true, false));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"hello world").unwrap();
    m.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (0, 2));
    // 读一次：排队，建缓存副本。
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
    assert!(m.layer.run_cache_jobs(10) > 0);
    assert_eq!(on_disk(&m, "a"), 2);
    // 调和不会把缓存副本当多余的删掉，也不会因为它而少建持久副本。
    m.layer.reconcile().unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (2, 2));
    // 存放持久副本的存储位置离线，缓存副本还能读。
    m.set_offline(2, true);
    m.set_offline(3, true);
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
    m.set_offline(2, false);
    m.set_offline(3, false);
    // 没到期不淘汰；读取续期；到期且没人读才淘汰。
    m.clock.advance(Duration::from_secs(60));
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
    m.layer.flush_touches();
    m.clock.advance(Duration::from_secs(60));
    assert_eq!(m.layer.evict_expired().unwrap(), 0, "读过之后续期了");
    m.clock.advance(Duration::from_secs(200));
    assert_eq!(m.layer.evict_expired().unwrap(), 2);
    m.clock.advance(Duration::from_secs(600));
    m.layer.reclaim().unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (0, 2));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
}

#[test]
fn write_cache_acknowledges_early_is_never_evicted_until_durable_copies_exist() {
    let m = Multi::new(4, cached(false, true));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdefghijkl").unwrap();
    // 存放持久副本的存储位置全部离线时写入也成功：数据先只有缓存副本。
    m.set_offline(2, true);
    m.set_offline(3, true);
    m.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (2, 0));
    assert_eq!(m.layer.survey().unwrap().cache_only.0, 2);
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"abcdefghijkl");
    // 过期了也不能淘汰：这是数据的唯一副本。
    m.clock.advance(Duration::from_secs(1000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    m.layer.reconcile().unwrap();
    assert_eq!(on_disk(&m, "b"), 0, "存放持久副本的存储位置仍然离线");
    // 这些存储位置回来后调和补上持久副本，之后缓存副本才可以淘汰。
    m.set_offline(2, false);
    m.set_offline(3, false);
    m.layer.reconcile().unwrap();
    assert_eq!(on_disk(&m, "b"), 2);
    assert_eq!(m.layer.survey().unwrap().cache_only, (0, 0));
    assert_eq!(m.layer.evict_expired().unwrap(), 2);
    m.clock.advance(Duration::from_secs(600));
    m.layer.reclaim().unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (0, 2));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"abcdefghijkl");
}

/// 强制移除点名的存储位置：那里的副本没了，别处的一份都不少，也不往没点名的地方补；从副本要求里
/// 去掉它之后照新的条目调和。
#[test]
fn forcing_out_a_named_location_drops_no_other_copy() {
    let named = |ids: &[usize]| {
        Policy::new(vec![ReplicaRequirementClause::all_of(Selector::named(
            ids.iter().map(|i| lid(*i)),
        ))])
    };
    let m = Multi::new(4, copies(4));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    m.set_policy(named(&[0, 1]));
    assert!(
        crate::data::full_reconcile_requested(&m.meta)
            .unwrap()
            .is_none()
    );
    crate::locations::remove(&m.meta, "loc0", true).unwrap();
    assert!(
        crate::data::full_reconcile_requested(&m.meta)
            .unwrap()
            .is_some()
    );
    m.layer.detach(lid(0));
    m.view.lock().unwrap().retain(|l| l.id != lid(0));
    let at = |m: &Multi| m.replicas().into_values().next().unwrap();
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.unsatisfied), (0, 0, 1));
    assert_eq!(at(&m), BTreeSet::from([lid(1), lid(2), lid(3)]));
    let c = m.layer.placement_status(id).unwrap().clauses.remove(0);
    assert_eq!((c.needed, c.have, c.removed), (2, 1, 1));
    // 只要一份的：剩下的那个上有，就是达成了，多余的去掉；另外记着点名的里有移除了的。
    m.set_policy(Policy::new(vec![ReplicaRequirementClause::n_of(
        1,
        Selector::named([lid(0), lid(1)]),
    )]));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.removed, r.unsatisfied), (2, 0));
    let c = m.layer.placement_status(id).unwrap().clauses.remove(0);
    assert_eq!((c.needed, c.have, c.removed), (1, 1, 1));
    // 从条目里去掉它：照旧达成，没有要改的了。
    m.set_policy(named(&[1]));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.removed, r.unsatisfied), (0, 0));
    assert_eq!(m.layer.placement_status(id).unwrap().clauses[0].removed, 0);
    assert_eq!(at(&m), BTreeSet::from([lid(1)]));
}

/// 这些 blob 的策略从 `old` 换成 `new` 的预览，按现在的存储位置算。
fn preview_policy(
    m: &Multi,
    blobs: &[BlobId],
    old: &Policy,
    new: &Policy,
) -> crate::policy_preview::Preview {
    m.layer.flush_verified();
    let view = m.view.lock().unwrap().clone();
    let fallback = m.fallback.lock().unwrap().clone();
    let now = crate::policy_preview::Situation {
        locations: &view,
        fallback: fallback.as_ref(),
    };
    let changed: Vec<_> = blobs
        .iter()
        .map(|b| (*b, true, old.clone(), new.clone()))
        .collect();
    m.meta
        .with(|c| crate::policy_preview::estimate(c, &now, &now, &changed, m.clock.now().0))
        .unwrap()
        .0
}

fn all_of(ids: &[usize]) -> Policy {
    Policy::new(vec![ReplicaRequirementClause::all_of(Selector::named(
        ids.iter().map(|i| lid(*i)),
    ))])
}

fn reclaimed(p: &crate::policy_preview::Preview) -> Vec<&str> {
    p.reclaim_from.iter().map(|(l, _)| l.as_str()).collect()
}

/// 原来的要求凑不满、所以留着的多余副本，换成凑得满的要求之后会被移除：预览要说。
#[test]
fn a_preview_tells_of_copies_that_the_old_unmet_requirement_kept() {
    let m = Multi::new(3, copies(3));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    // 点名的一个已经移除。
    let (old, new) = (all_of(&[GONE, 1]), all_of(&[1]));
    m.set_policy(old.clone());
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    let p = preview_policy(&m, &[id], &old, &new);
    assert_eq!(reclaimed(&p), ["loc0", "loc2"]);
    assert_eq!(p.reclaim_bytes, 12);
    let f = p.fewer.unwrap();
    assert_eq!((f.files, f.from, f.to), (1, 3, 1));
    m.set_policy(new);
    assert_eq!(m.layer.reconcile().unwrap().removed, 2);
}

/// 多余的副本现在不能移除时，预览不说会变少：要求凑不满、分到的有读不到的、保底份数要它。
#[test]
fn a_preview_announces_no_loss_that_reconcile_will_not_cause() {
    let m = Multi::new(3, copies(3));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let old = copies(3);
    let nothing = |p: &crate::policy_preview::Preview| {
        assert_eq!((p.reclaim_bytes, &p.fewer), (0, &None), "{:?}", p.lines());
    };
    // 条目凑不满：什么都不移除。
    let p = preview_policy(&m, &[id], &old, &all_of(&[GONE, 1]));
    nothing(&p);
    assert_eq!(p.later, None);
    // 分到的那份现在读不到：别处的先留着。
    m.set_offline(1, true);
    let p = preview_policy(&m, &[id], &old, &all_of(&[1]));
    nothing(&p);
    let later = p.later.unwrap();
    assert_eq!(
        (later.bytes, &later.waiting[..]),
        (12, &["loc1".into()][..])
    );
    m.set_policy(all_of(&[1]));
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    m.set_offline(1, false);
    // 保底两份：多余的两份里只去掉一份。
    let mut new = all_of(&[1]);
    new.min_copies = MinCopies::of(2);
    let p = preview_policy(&m, &[id], &old, &new);
    assert_eq!(p.reclaim_bytes, 6);
    let f = p.fewer.unwrap();
    assert_eq!((f.from, f.to), (3, 2));
    m.set_policy(new);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.removed, r.protected), (1, 1));
}

/// 目标还没触到保留空间、但放不下这么大的 object 时，调和不往那里放，多余的副本也留着：预览照样说，
/// 并且说明空间不够。恢复后保护期间什么都不移除，预览也不说会移除。
#[test]
fn a_preview_knows_about_room_and_the_recovery_hold() {
    let m = Multi::new(3, copies(1));
    m.edit_location(1, |l| l.free = Some(1 << 20));
    m.edit_location(2, |l| l.free = Some(5));
    m.set_policy(all_of(&[0]));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (old, new) = (all_of(&[0]), all_of(&[2]));
    let p = preview_policy(&m, &[id], &old, &new);
    assert_eq!((p.copy_bytes, p.reclaim_bytes, &p.fewer), (0, 0, &None));
    assert_eq!((p.short.len(), p.short[0].need), (1, 6), "{:?}", p.lines());
    m.set_policy(new);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed), (0, 0));

    let new = all_of(&[1]);
    assert_eq!(reclaimed(&preview_policy(&m, &[id], &old, &new)), ["loc0"]);
    m.meta
        .put_param("recovery_hold", Some("1 snapshot -"))
        .unwrap();
    let p = preview_policy(&m, &[id], &old, &new);
    assert_eq!((p.copy_bytes, p.reclaim_bytes), (6, 0));
    assert!(p.later.as_ref().is_some_and(|l| l.on_hold && l.bytes == 6));
    m.set_policy(new);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed), (1, 0));
}

/// 启动时没有接入的存储位置（盘没插上）和离线的一样：那里的副本仍算数，调和不会因此往别处补，
/// 也不会把它当成多余的去掉。
#[test]
fn a_location_that_was_not_attached_keeps_its_replicas_counted() {
    let m = Multi::new(3, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let before = m.replicas();
    let at = *before.values().next().unwrap().first().unwrap();
    m.layer.detach(at);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.unsatisfied), (0, 0, 0));
    assert_eq!(m.replicas(), before);
    let s = m.layer.placement_status(id).unwrap();
    let c = &s.clauses[0];
    assert_eq!((c.needed, c.have, c.available), (2, 2, 1));
}

#[test]
fn the_write_cache_and_the_durable_copies_are_written_together() {
    // 同时写全部：写缓存一份（a 盘，带有效期）加一份持久副本（b 盘）。
    let mut p = cached(false, true);
    p.write.concurrent_copies = Count::All;
    let m = Multi::new(4, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (1, 1));
    assert_eq!(m.layer.survey().unwrap().cache_only, (0, 0));
    let status = m.layer.placement_status(id).unwrap();
    assert_eq!(status.clauses[0].have, 1);
    assert!(status.replicas.iter().any(|r| r.cache) && status.replicas.iter().any(|r| !r.cache));
    // 持久副本已经有了：写缓存的副本到期就淘汰。
    m.clock.advance(Duration::from_secs(200));
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
}

#[test]
fn a_flush_reports_on_the_write_cache_alone_while_durable_copies_are_still_being_written() {
    let mut p = cached(false, true);
    p.write.concurrent_copies = Count::All;
    let m = Multi::new(4, p.clone());
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    // 存放持久副本的存储位置很慢：写缓存那份写成就达到保底一份，回报。
    m.controls[2].hold(Op::Put);
    m.controls[3].hold(Op::Put);
    m.layer.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (1, 0));
    assert_eq!(m.layer.survey().unwrap().cache_only.0, 1);
    m.controls[2].release(Op::Put);
    m.controls[3].release(Op::Put);
    m.layer.wait_background_writes();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (1, 1));
    assert_eq!(m.layer.survey().unwrap().cache_only, (0, 0));

    // 反过来写缓存慢：持久副本写成就回报，晚写完的那份仍然记成带有效期的缓存副本。
    let m = Multi::new(4, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[0].hold(Op::Put);
    m.controls[1].hold(Op::Put);
    m.layer.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (0, 1));
    m.controls[0].release(Op::Put);
    m.controls[1].release(Op::Put);
    m.layer.wait_background_writes();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (1, 1));
    let status = m.layer.placement_status(id).unwrap();
    assert_eq!(status.replicas.iter().filter(|r| r.cache).count(), 1);
    m.clock.advance(Duration::from_secs(200));
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

/// 每个 object 的缓存副本数和持久副本数。
fn roles(m: &Multi) -> Vec<(usize, usize)> {
    m.meta
        .with(|c| {
            let mut stmt = c.prepare(
                "SELECT COUNT(expire_at), COUNT(*) - COUNT(expire_at) FROM replica
                 GROUP BY object_id ORDER BY object_id",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            let mut v = Vec::new();
            for row in rows {
                let (cache, durable) = row?;
                v.push((cache as usize, durable as usize));
            }
            Ok(v)
        })
        .unwrap()
}

#[test]
fn an_expired_cache_replica_stays_while_min_copies_needs_it() {
    // 持久副本要求一份（b 盘），写缓存一份（a 盘），保底 2 份：两份一起才够。
    let mut p = cached(false, true);
    p.write.concurrent_copies = Count::All;
    p.min_copies = MinCopies::of(2);
    let m = Multi::new(4, p.clone());
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    assert_eq!(roles(&m), vec![(1, 1)]);
    // 过期多久都不淘汰：去掉它就只剩一份。持久副本在不在线不影响。
    m.clock.advance(Duration::from_secs(100_000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    m.set_offline(2, true);
    m.set_offline(3, true);
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    m.set_offline(2, false);
    m.set_offline(3, false);
    // 调和也不动它。
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.protected), (0, 0, 0));
    assert_eq!(roles(&m), vec![(1, 1)]);
    // 别处补够了（这里是持久副本要求改成两份）之后照常淘汰。
    p.durable_requirement = vec![ReplicaRequirementClause::n_of(
        2,
        Selector::tag("disk", "b"),
    )];
    m.set_policy(p);
    assert_eq!(m.layer.reconcile().unwrap().copied, 1);
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    assert_eq!(roles(&m), vec![(0, 2)]);
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn eviction_counts_copies_by_the_count_key() {
    // 保底 2 份按盘计。持久副本在 b 盘两个存储位置上各一份，写缓存在 a 盘。
    let mut p = cached(false, true);
    p.write.concurrent_copies = Count::All;
    p.durable_requirement = vec![ReplicaRequirementClause::n_of(
        2,
        Selector::tag("disk", "b"),
    )];
    p.min_copies = MinCopies::of(2).counted_by("disk");
    let m = Multi::new(4, p.clone());
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    assert_eq!(roles(&m), vec![(1, 2)]);
    // 三份副本，但去掉 a 盘那份就只剩 b 盘：按盘算只有一份。
    m.clock.advance(Duration::from_secs(1000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    // 按存储位置计就够了。
    p.min_copies = MinCopies::of(2);
    m.set_policy(p);
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    assert_eq!(roles(&m), vec![(0, 2)]);
}

#[test]
fn of_several_expired_cache_replicas_only_as_many_go_as_min_copies_allows() {
    // 写缓存两份（a 盘两个存储位置），写入只写写缓存；存放持久副本的存储位置离线。
    let mut p = cached(false, true);
    p.write.cache.as_mut().unwrap().clauses = vec![ReplicaRequirementClause::n_of(
        2,
        Selector::tag("disk", "a"),
    )];
    let m = Multi::new(4, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.set_offline(2, true);
    m.set_offline(3, true);
    m.flush(id).unwrap();
    assert_eq!(roles(&m), vec![(2, 0)]);
    // 保底 1 份：过期之后去掉一份，最后一份留着，它是数据本身。
    m.clock.advance(Duration::from_secs(1000));
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    assert_eq!(roles(&m), vec![(1, 0)]);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    // 持久副本补上之后它才淘汰。
    m.set_offline(2, false);
    m.layer.reconcile().unwrap();
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    assert_eq!(roles(&m), vec![(0, 1)]);
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn a_surplus_replica_that_min_copies_needs_is_kept_as_a_cache_replica() {
    // 三份都写好之后，持久副本要求改成一份、保底 2 份：多出两份，只能移除一份。
    let m = Multi::new(3, copies(3));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    m.set_policy(copies_min(1, 2));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.protected), (0, 1, 1));
    assert!(r.protected_note().contains("1 份多余的副本为保底份数留下"));
    // 留下的那份不满足任何条目，成了缓存副本；它受保护，不淘汰，再调和也没有可做的。
    assert_eq!(roles(&m), vec![(1, 1)]);
    m.clock.advance(Duration::from_secs(100_000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.protected), (0, 0, 0));
    assert!(r.protected_note().is_empty());
    assert_eq!(roles(&m), vec![(1, 1)]);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    // 持久副本要求又要两份：持久副本补够两份之后，留下的那份不再受保护，到期淘汰。
    m.set_policy(copies_min(2, 2));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.protected), (1, 0, 0));
    let (cache, durable) = roles(&m)[0];
    assert_eq!(durable, 2);
    assert_eq!(m.layer.evict_expired().unwrap(), cache);
    assert_eq!(roles(&m), vec![(0, 2)]);
    // 保底降到 1 份、预期一份：多出的那份直接移除。
    m.set_policy(copies(1));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.protected), (0, 1, 0));
    assert_eq!(roles(&m), vec![(0, 1)]);
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn draining_does_not_take_the_copies_below_min_copies() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    // 持久副本要求一份、保底 2 份，排空其中一个存储位置：别处凑不出第二份，它上面那份留着。
    m.set_policy(copies_min(1, 2));
    m.edit_location(0, |l| l.desired = DesiredState::Drained);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.removed, r.protected), (0, 1));
    assert_eq!(m.controls[0].object_count(), 1);
    m.clock.advance(Duration::from_secs(100_000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    m.reclaim_everything();
    assert_eq!(m.controls[0].object_count(), 1);
    // 保底降到 1 份之后才迁走。
    m.set_policy(copies(1));
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    m.reclaim_everything();
    assert_eq!(m.controls[0].object_count(), 0);
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn write_cache_replicas_count_towards_min_copies() {
    // 只写写缓存、保底 2 份：写缓存算一份，另外直接写一份持久副本。
    let mut p = cached(false, true);
    p.min_copies = MinCopies::of(2);
    let m = Multi::new(4, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (1, 1));
    // 存放持久副本的存储位置都写不了：只有写缓存那一份，达不到保底，写入失败。
    m.layer.write_at(id, 0, b"ABCDEF").unwrap();
    m.set_offline(2, true);
    m.set_offline(3, true);
    assert!(m.flush(id).is_err());
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"ABCDEF");
    m.set_offline(2, false);
    m.flush(id).unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"ABCDEF");
}

#[test]
fn an_unusable_write_cache_makes_the_write_go_straight_to_durable_copies() {
    let m = Multi::new(4, cached(false, true));
    let id = m.layer.create().unwrap();
    // 写缓存要求的存储位置（a 盘的两个）一个离线、一个写满：写缓存按没有算，直接写持久副本。
    m.set_offline(0, true);
    m.edit_location(1, |l| l.free = Some(0));
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (0, 1));
    assert_eq!(m.layer.survey().unwrap().cache_only, (0, 0));
    // 写缓存恢复之后照常只写写缓存。
    m.set_offline(0, false);
    m.layer.write_at(id, 6, b"ghijkl").unwrap();
    m.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (1, 1));
    assert_eq!(m.layer.survey().unwrap().cache_only.0, 1);
}

#[test]
fn a_passing_check_records_the_verified_time_a_read_does_not_and_a_failing_check_clears_it() {
    let m = Multi::new(3, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789abcdef0123").unwrap();
    m.flush(id).unwrap();
    // 新写的副本没有核对过。
    assert!(m.verified_times().values().all(|t| t.is_none()));

    // 用户读到了不算：可能是从系统的缓存里读到的。
    m.clock.advance(Duration::from_secs(10));
    assert_eq!(m.layer.read_at(id, 0, 20).unwrap(), b"0123456789abcdef0123");
    assert_eq!(m.layer.flush_verified(), 0);
    assert!(m.verified_times().values().all(|t| t.is_none()));

    // 检查让所有通过的副本都更新；损坏的那份清空：它不能还当最近核对过。
    let (o, locs) = m.replicas().into_iter().next().unwrap();
    let bad = *locs.iter().next().unwrap();
    m.layer.check().unwrap();
    assert!(m.verified_times().values().all(|t| t.is_some()));
    m.controls[bad.0[0] as usize - 1].overwrite_directly(o, b"garbage".to_vec());
    m.clock.advance(Duration::from_secs(10));
    let check_at = m.clock.now().0 as i64;
    let r = m.layer.check().unwrap();
    assert_eq!(r.corrupt, vec![(o, bad)]);
    let after_check = m.verified_times();
    for (k, t) in &after_check {
        if *k == (o, bad) {
            assert_eq!(*t, None, "损坏的副本之前的核对时间不再算数");
        } else {
            assert_eq!(*t, Some(check_at));
        }
    }
}

#[test]
fn the_verified_time_never_goes_backwards() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (o, locs) = m.replicas().into_iter().next().unwrap();
    let l = *locs.iter().next().unwrap();
    m.clock.advance(Duration::from_secs(10));
    m.layer.note_verified(o, l);
    let newer = m.clock.now().0 as i64;
    m.layer.flush_verified();
    // 一条更早的记录晚到，不能把时间改小。
    m.layer
        .verified
        .note((o, l), Some(Timestamp((newer - 5000) as u64)));
    m.layer.flush_verified();
    assert_eq!(m.verified_times()[&(o, l)], Some(newer));
}

#[test]
fn a_verified_record_for_a_removed_replica_is_dropped_without_error() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (o, _) = m.replicas().into_iter().next().unwrap();
    m.layer.note_verified(o, lid(7));
    assert_eq!(m.layer.flush_verified(), 0);
    assert_eq!(m.layer.flush_verified(), 0);
}

// ---- 只读的查看：存储结构和放置状态 ----

#[test]
fn structure_lists_written_tiles_their_slices_objects_and_replicas() {
    use crate::data::Readable;
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    // 20 字节跨两个 tile（16 + 4），object 上限 6 字节：第一个 tile 三个 object，第二个一个。
    m.layer.write_at(id, 0, b"0123456789abcdef0123").unwrap();
    m.flush(id).unwrap();

    let s = m.layer.blob_structure(id).unwrap();
    assert_eq!((s.length, s.tile_size, s.max_object_size), (20, 16, 6));
    let shape: Vec<_> = s.tiles.iter().map(|t| (t.index, t.slice_count)).collect();
    assert_eq!(shape, vec![(0, 3), (1, 1)]);
    assert!(s.tiles.iter().all(|t| t.readable == Readable::All));

    let t0 = m.layer.tile_detail(id, 0).unwrap();
    assert_eq!((t0.offset, t0.length), (0, 16));
    assert_eq!(t0.slices.len(), 3);
    assert_eq!(t0.objects.len(), 3);
    for o in &t0.objects {
        assert_eq!(o.live_bytes, o.size);
        assert_eq!(o.replicas.len(), 2);
        assert!(
            o.replicas
                .iter()
                .all(|r| r.available && !r.cache && r.verified_at.is_none())
        );
    }
    // 最后一个 tile 不满。
    let t1 = m.layer.tile_detail(id, 1).unwrap();
    assert_eq!((t1.offset, t1.length, t1.slices.len()), (16, 4, 1));
    assert_eq!(t1.slices[0].start, 0);

    // 覆盖写：新的 slice 叠在上面，被遮住的 object 仍被引用的字节数变少。
    m.layer.write_at(id, 2, b"XX").unwrap();
    m.flush(id).unwrap();
    let t0 = m.layer.tile_detail(id, 0).unwrap();
    assert_eq!(t0.slices.len(), 4);
    assert!(t0.slices.windows(2).all(|w| w[0].seq < w[1].seq));
    let top = t0.slices.last().unwrap();
    assert_eq!((top.start, top.length), (2, 2));
    assert!(t0.objects.iter().any(|o| o.live_bytes == o.size - 2));

    // 检查通过之后，副本带上最后核对时间。
    m.layer.check().unwrap();
    let now = m.clock.now().0;
    let t0 = m.layer.tile_detail(id, 0).unwrap();
    assert!(
        t0.objects
            .iter()
            .flat_map(|o| &o.replicas)
            .all(|r| r.verified_at == Some(now))
    );

    assert!(matches!(
        m.layer.blob_structure(BlobId([9; 16])),
        Err(DataError::BlobNotFound)
    ));
}

/// 副本不足按每个 object 自己的策略、用调和的那个规划算：看全部条目，也看副本放对了没有。
#[test]
fn the_survey_counts_short_objects_by_their_own_plan() {
    let two = |a: &str, b: &str| {
        let clause = |disk| ReplicaRequirementClause::n_of(1, Selector::tag("disk", disk));
        Policy::new(vec![clause(a), clause(b)])
    };
    let m = Multi::new(3, copies(1));
    let write = |n: u64| {
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, &[n as u8; 6]).unwrap();
        m.flush(id).unwrap();
        id
    };
    let ids = [write(1), write(2)];
    let short = || m.layer.survey().unwrap().short_count();
    assert_eq!(short(), (0, 0));
    // 两个条目各要一份：各有一份，都差一份。
    m.set_policy(two("a", "b"));
    assert_eq!(short(), (2, 0));
    m.layer.reconcile().unwrap();
    assert_eq!(short(), (0, 0));
    // 份数够，放错了地方：都算不足。另设了策略的按它自己的，凑不满的另外数。
    m.set_policy(two("b", "b"));
    m.set_blob_policy(ids[1], Some(copies(1)));
    assert_eq!(short(), (1, 1));
    m.set_blob_policy(ids[1], Some(copies(3)));
    assert_eq!(short(), (2, 1));
    // 没有被引用、等着回收的不算。
    m.set_policy(copies(1));
    m.layer.truncate(ids[1], 0).unwrap();
    m.flush(ids[1]).unwrap();
    assert_eq!(short(), (0, 0));
}

#[test]
fn placement_status_counts_copies_by_the_worst_object_and_tracks_offline_locations() {
    use crate::data::Readable;
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();

    // 还没有数据：没有东西要放，算达成。
    let empty = m.layer.placement_status(id).unwrap();
    assert_eq!((empty.object_count, empty.readable), (0, Readable::All));
    assert_eq!((empty.clauses[0].needed, empty.clauses[0].have), (2, 2));
    let floor = |s: &crate::data::PlacementStatus| {
        let m = &s.min_copies;
        (m.required, m.have, m.cache)
    };
    assert_eq!(floor(&empty), (1, 1, 0));

    m.layer.write_at(id, 0, b"0123456789").unwrap();
    m.flush(id).unwrap();
    let ok = m.layer.placement_status(id).unwrap();
    assert_eq!(ok.object_count, 2);
    let c = &ok.clauses[0];
    assert_eq!((c.needed, c.have, c.available), (2, 2, 2));
    assert_eq!(ok.readable, Readable::All);
    assert_eq!(ok.replicas.len(), 2);
    assert!(
        ok.replicas
            .iter()
            .all(|r| r.object_count == 2 && r.available)
    );

    // 一个存储位置离线：副本还算有，但只有一份读得到；数据仍然可读。
    m.set_offline(0, true);
    let one = m.layer.placement_status(id).unwrap();
    let c = &one.clauses[0];
    assert_eq!((c.needed, c.have, c.available), (2, 2, 1));
    assert_eq!(one.readable, Readable::All);
    assert!(one.unreadable_at.is_empty());
    // 保底份数数的是保有的副本，读不读得到都算。
    assert_eq!(floor(&ok), (1, 2, 0));
    assert_eq!(floor(&one), (1, 2, 0));

    // 都离线：读不到，并指出副本在哪些存储位置上。
    m.set_offline(1, true);
    let none = m.layer.placement_status(id).unwrap();
    assert_eq!(none.readable, Readable::None);
    assert_eq!(none.unreadable_object_count, 2);
    assert_eq!(none.unreadable_at, vec![lid(0), lid(1)]);
    m.set_offline(0, false);
    m.set_offline(1, false);

    // 要求三份而只有两个存储位置：缺一份。
    m.set_policy(copies(3));
    let short = m.layer.placement_status(id).unwrap();
    let c = &short.clauses[0];
    assert!(c.have < c.needed, "{c:?}");

    // 一个 object 丢了一份副本：按最差的 object 算。
    m.set_policy(copies(2));
    let (object, _) = m.replicas().into_iter().next().unwrap();
    m.meta
        .with(|c| {
            c.execute(
                "DELETE FROM replica WHERE object_id=?1 AND location_id=?2",
                rusqlite::params![object.0.as_slice(), lid(0).0.as_slice()],
            )?;
            Ok(())
        })
        .unwrap();
    let worst = m.layer.placement_status(id).unwrap();
    assert_eq!((worst.clauses[0].needed, worst.clauses[0].have), (2, 1));
    m.set_policy(copies_min(2, 2));
    let worst = m.layer.placement_status(id).unwrap();
    assert_eq!(floor(&worst), (2, 1, 0));
    assert_eq!(worst.protected_cache_object_count, 0);
}

#[test]
fn placement_status_reports_min_copies_by_the_count_key_and_how_much_of_it_is_cache() {
    let floor = |m: &Multi, id: BlobId| {
        let s = m.layer.placement_status(id).unwrap();
        (
            s.min_copies.required,
            s.min_copies.have,
            s.min_copies.cache,
            s.protected_cache_object_count,
        )
    };
    // 持久副本要求一份（b 盘）、写缓存一份（a 盘）一起写，保底 2 份。
    let mut p = cached(false, true);
    p.write.concurrent_copies = Count::All;
    p.min_copies = MinCopies::of(2);
    let m = Multi::new(4, p.clone());
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    // 两份，其中一份是缓存副本；这个 object 靠它才达到保底。
    assert_eq!(floor(&m, id), (2, 2, 1, 1));
    assert_eq!(m.layer.survey().unwrap().protected_cache, (1, 6));
    assert_eq!(m.layer.survey().unwrap().cache_only, (0, 0));
    assert_eq!(
        m.layer.placement_status(id).unwrap().min_copies.count_by,
        None
    );

    // 保底 1 份：持久副本自己就够，缓存副本不再受保护。
    p.min_copies = MinCopies::of(1);
    m.set_policy(p.clone());
    assert_eq!(floor(&m, id), (1, 2, 1, 0));
    assert_eq!(m.layer.survey().unwrap().protected_cache, (0, 0));

    // 保底 3 份：加上缓存副本也不够，缓存副本照样受保护。
    p.min_copies = MinCopies::of(3);
    m.set_policy(p.clone());
    assert_eq!(floor(&m, id), (3, 2, 1, 1));
    assert_eq!(m.layer.survey().unwrap().protected_cache.0, 1);

    // 按盘计、持久副本要求两份都在 b 盘：三份副本只算两份，a 盘那份靠缓存副本。
    p.durable_requirement = vec![ReplicaRequirementClause::n_of(
        2,
        Selector::tag("disk", "b"),
    )];
    p.min_copies = MinCopies::of(2).counted_by("disk");
    m.set_policy(p.clone());
    m.layer.reconcile().unwrap();
    assert_eq!(roles(&m), vec![(1, 2)]);
    assert_eq!(floor(&m, id), (2, 2, 1, 1));
    assert_eq!(
        m.layer.placement_status(id).unwrap().min_copies.count_by,
        Some("disk".to_string())
    );
    // b 盘上的一份也变成缓存副本：它和持久副本在同一块盘上，那一份不算靠缓存副本。
    m.meta
        .with(|c| {
            Ok(c.execute(
                "UPDATE replica SET expire_at=1 WHERE location_id=?1",
                rusqlite::params![lid(3).0.as_slice()],
            )?)
        })
        .unwrap();
    assert_eq!(roles(&m), vec![(2, 1)]);
    assert_eq!(floor(&m, id), (2, 2, 1, 1));

    // 只有缓存副本的 object 也算靠缓存副本达到保底；按最差的 object 报。
    let m = Multi::new(4, cached(false, true));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    m.layer.reconcile().unwrap();
    m.layer.write_at(id, 6, b"ghijkl").unwrap();
    m.flush(id).unwrap();
    // 第一个 object 有持久副本了，第二个还只有写缓存那份。
    assert_eq!(floor(&m, id), (1, 1, 1, 1));
    assert_eq!(m.layer.survey().unwrap().protected_cache.0, 1);
    assert_eq!(m.layer.survey().unwrap().cache_only.0, 1);
    m.layer.reconcile().unwrap();
    assert_eq!(floor(&m, id), (1, 2, 1, 0));
    assert_eq!(m.layer.survey().unwrap().protected_cache, (0, 0));
}

#[test]
fn a_file_with_data_on_an_offline_location_is_partly_readable_tile_by_tile() {
    use crate::data::Readable;
    let m = Multi::new(2, copies(1));
    let id = m.layer.create().unwrap();
    // 第一个 tile 写到 loc0，第二个 tile 写到 loc1。
    m.edit_location(1, |l| l.desired = DesiredState::ReadOnly);
    m.layer.write_at(id, 0, b"aaaa").unwrap();
    m.flush(id).unwrap();
    m.edit_location(1, |l| l.desired = DesiredState::Enabled);
    m.edit_location(0, |l| l.desired = DesiredState::ReadOnly);
    m.layer.write_at(id, 16, b"bbbb").unwrap();
    m.flush(id).unwrap();
    m.edit_location(0, |l| l.desired = DesiredState::Enabled);

    m.set_offline(0, true);
    let s = m.layer.blob_structure(id).unwrap();
    let readable: Vec<_> = s.tiles.iter().map(|t| (t.index, t.readable)).collect();
    assert_eq!(readable, vec![(0, Readable::None), (1, Readable::All)]);
    let p = m.layer.placement_status(id).unwrap();
    assert_eq!(p.readable, Readable::Partial);
    assert_eq!(p.unreadable_at, vec![lid(0)]);
    let t0 = m.layer.tile_detail(id, 0).unwrap();
    assert!(t0.objects[0].replicas.iter().all(|r| !r.available));

    // 被完全遮住的 object 读不到也不影响：把第一个 tile 整个重写到在线的存储位置上。
    m.layer.write_at(id, 0, b"cccc").unwrap();
    m.flush(id).unwrap();
    let s = m.layer.blob_structure(id).unwrap();
    assert!(s.tiles.iter().all(|t| t.readable == Readable::All));
    assert_eq!(
        m.layer.placement_status(id).unwrap().readable,
        Readable::All
    );
}

#[test]
fn data_that_only_has_cache_replicas_is_reported_until_durable_copies_exist() {
    let m = Multi::new(4, cached(false, true));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"hello").unwrap();
    m.flush(id).unwrap();
    let p = m.layer.placement_status(id).unwrap();
    assert_eq!((p.object_count, p.cache_only_object_count), (1, 1));
    assert!(p.replicas.iter().all(|r| r.cache));
    assert_eq!(p.clauses[0].have, 0);

    m.layer.reconcile().unwrap();
    let p = m.layer.placement_status(id).unwrap();
    assert_eq!(p.cache_only_object_count, 0);
    assert_eq!((p.clauses[0].needed, p.clauses[0].have), (1, 1));
    assert!(p.replicas.iter().any(|r| r.cache) && p.replicas.iter().any(|r| !r.cache));
}

/// 把一次核对跑到底。
fn run_verify(m: &Multi, runs: &crate::data::VerifyRuns, id: BlobId) {
    let run = runs.begin(&m.layer, id).unwrap().expect("没有在核对");
    while run.step(&m.layer) {}
}

#[test]
fn verifying_one_blob_reads_each_replica_once_and_reports_progress_tile_by_tile() {
    use crate::data::{TileCheck, VerifyPhase, VerifyRuns};
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    // tile 0 有 3 个 object（6+6+4 字节），tile 1 有 1 个；每个两份副本。
    m.layer.write_at(id, 0, b"0123456789abcdef0123").unwrap();
    m.flush(id).unwrap();
    let other = m.layer.create().unwrap();
    m.layer.write_at(other, 0, b"other").unwrap();
    m.flush(other).unwrap();

    let runs = VerifyRuns::default();
    let idle = runs.report(&m.layer, id).unwrap();
    assert_eq!(idle.phase, VerifyPhase::Idle);
    assert_eq!((idle.replica_count, idle.bytes, idle.done), (8, 40, 0));
    assert!(idle.tiles.is_empty());

    let run = runs.begin(&m.layer, id).unwrap().unwrap();
    // 已经在核对的不重新开始。
    assert!(runs.begin(&m.layer, id).unwrap().is_none());
    assert!(run.step(&m.layer));
    let r = runs.report(&m.layer, id).unwrap();
    assert_eq!((r.phase, r.done, r.ok), (VerifyPhase::Running, 1, 1));
    assert_eq!(
        r.tiles,
        vec![(0, TileCheck::Checking), (1, TileCheck::Pending)]
    );
    while run.step(&m.layer) {}

    let r = runs.report(&m.layer, id).unwrap();
    assert_eq!((r.phase, r.done, r.ok), (VerifyPhase::Done, 8, 8));
    assert_eq!((r.corrupt, r.missing, r.unreachable), (0, 0, 0));
    assert_eq!(r.tiles, vec![(0, TileCheck::Ok), (1, TileCheck::Ok)]);
    assert!(r.problems.is_empty());

    // 通过的副本记下了最后核对时间；别的 blob 没有被读。
    let mine: BTreeSet<ObjectId> = (0..2)
        .flat_map(|t| m.layer.tile_detail(id, t).unwrap().objects)
        .map(|o| o.id)
        .collect();
    for ((object, _), at) in m.verified_times() {
        assert_eq!(at.is_some(), mine.contains(&object));
    }

    // 关闭之后回到没有核对过的样子。
    runs.close(id);
    assert_eq!(runs.report(&m.layer, id).unwrap().phase, VerifyPhase::Idle);
}

#[test]
fn verifying_tells_repairable_waiting_and_lost_apart_and_repairs_what_it_can() {
    use crate::data::{ReplicaCheck, TileCheck, VerifyPhase, VerifyRuns};
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789abcdef0123").unwrap();
    m.flush(id).unwrap();
    let t0 = m.layer.tile_detail(id, 0).unwrap();
    let t1 = m.layer.tile_detail(id, 1).unwrap();
    let (a, b, c) = (t0.objects[0].id, t0.objects[1].id, t1.objects[0].id);
    // a 在 loc0 上的文件没了；c 的两份都被改坏。
    assert!(m.controls[0].remove_directly(a));
    m.controls[0].overwrite_directly(c, b"bad!".to_vec());
    m.controls[1].overwrite_directly(c, b"bad?".to_vec());
    let before = m.replicas();

    let runs = VerifyRuns::default();
    run_verify(&m, &runs, id);
    let r = runs.report(&m.layer, id).unwrap();
    assert_eq!(r.phase, VerifyPhase::Done);
    assert_eq!((r.ok, r.missing, r.corrupt, r.unreachable), (5, 1, 2, 0));
    // a 丢的那份已经隔离，等待补齐；c 没有好副本，不动。
    assert_eq!(
        r.tiles,
        vec![(0, TileCheck::Refill), (1, TileCheck::Problem)]
    );
    assert_eq!(r.quarantined, 1);
    let brief: Vec<_> = r
        .problems
        .iter()
        .map(|p| {
            (
                p.tile,
                p.object,
                p.location,
                p.state,
                p.has_good,
                p.waiting,
                p.quarantined,
            )
        })
        .collect();
    assert_eq!(
        brief,
        vec![
            // 另一份是好的：修复了（隔离），结论仍是丢失。
            (0, a, lid(0), ReplicaCheck::Missing, true, false, true),
            // 两份都坏了：已经丢失。
            (1, c, lid(0), ReplicaCheck::Corrupt, false, false, false),
            (1, c, lid(1), ReplicaCheck::Corrupt, false, false, false),
        ]
    );
    let checks = runs.replica_checks(id).unwrap();
    assert_eq!(checks[&(b, lid(0))], ReplicaCheck::Ok);
    assert_eq!(checks[&(a, lid(0))], ReplicaCheck::Quarantined);
    let mut after = before.clone();
    after.get_mut(&a).unwrap().remove(&lid(0));
    assert_eq!(m.replicas(), after);
    assert_eq!(
        m.quarantined().into_iter().collect::<Vec<_>>(),
        [((a, lid(0)), crate::data::QuarantineReason::Missing)]
    );

    // loc1 读不到时再核对：c 剩下的那份没法确认，不能说丢失；被隔离的那份 a 不再核对。
    m.set_offline(1, true);
    run_verify(&m, &runs, id);
    let r = runs.report(&m.layer, id).unwrap();
    assert_eq!((r.ok, r.missing, r.corrupt, r.unreachable), (2, 0, 1, 4));
    assert_eq!(r.unreachable_at, vec![lid(1)]);
    assert!(r.problems.iter().all(|p| p.object == c));
    let of_c = r.problems.iter().find(|p| p.object == c).unwrap();
    assert!(!of_c.has_good && of_c.waiting && !of_c.quarantined);
    assert_eq!(m.quarantined().len(), 1);
}

#[test]
fn a_cancelled_verify_keeps_what_it_found_and_leaves_the_rest_unchecked() {
    use crate::data::{TileCheck, VerifyPhase, VerifyRuns};
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789abcdef0123").unwrap();
    m.flush(id).unwrap();

    let runs = VerifyRuns::default();
    let run = runs.begin(&m.layer, id).unwrap().unwrap();
    assert!(run.step(&m.layer));
    assert!(run.step(&m.layer));
    runs.cancel(id);
    assert!(!run.step(&m.layer));
    assert!(!run.step(&m.layer));

    let r = runs.report(&m.layer, id).unwrap();
    assert_eq!((r.phase, r.done, r.ok), (VerifyPhase::Cancelled, 2, 2));
    assert_eq!((r.replica_count, r.bytes), (8, 40));
    // 第一个 tile 里核对了一个 object 的两份，其余没轮到。
    assert_eq!(
        r.tiles,
        vec![(0, TileCheck::Checking), (1, TileCheck::Pending)]
    );
    // 已经通过的两份记下了核对时间。
    let verified = m.verified_times().values().filter(|v| v.is_some()).count();
    assert_eq!(verified, 2);

    // 取消之后可以重新核对，从头开始。
    run_verify(&m, &runs, id);
    let r = runs.report(&m.layer, id).unwrap();
    assert_eq!((r.phase, r.done, r.ok), (VerifyPhase::Done, 8, 8));
}

#[test]
fn a_verify_skips_fully_covered_objects_and_drops_results_for_replaced_ones() {
    use crate::data::{TileCheck, VerifyPhase, VerifyRuns};
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"aaaa").unwrap();
    m.flush(id).unwrap();
    let old = m.layer.tile_detail(id, 0).unwrap().objects[0].id;
    // 整个盖住上一次写的：旧 object 读不到了，记录还在等回收。
    m.layer.write_at(id, 0, b"bbbb").unwrap();
    m.flush(id).unwrap();
    let new = m
        .layer
        .tile_detail(id, 0)
        .unwrap()
        .objects
        .iter()
        .map(|o| o.id)
        .find(|o| *o != old)
        .unwrap();
    // 被遮住的那个坏了也不算问题：读不到它。
    m.controls[0].overwrite_directly(old, b"junk".to_vec());
    m.controls[1].overwrite_directly(new, b"junk".to_vec());

    let runs = VerifyRuns::default();
    assert_eq!(runs.report(&m.layer, id).unwrap().replica_count, 2);
    run_verify(&m, &runs, id);
    let r = runs.report(&m.layer, id).unwrap();
    assert_eq!((r.done, r.ok, r.corrupt), (2, 1, 1));
    assert_eq!(r.problems.len(), 1);
    assert_eq!(
        (r.problems[0].object, r.problems[0].location),
        (new, lid(1))
    );

    // 核对完之后文件被改写：换掉的 object 的结果丢弃，新写的这次没有核对。
    m.layer.write_at(id, 0, b"cccc").unwrap();
    m.flush(id).unwrap();
    let r = runs.report(&m.layer, id).unwrap();
    assert_eq!(r.phase, VerifyPhase::Done);
    assert_eq!((r.ok, r.corrupt), (0, 0));
    assert!(r.problems.is_empty());
    assert_eq!(r.tiles, vec![(0, TileCheck::Pending)]);
}

#[test]
fn a_cancelled_check_reports_what_it_read_and_draws_no_conclusions() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789abcdef0123").unwrap();
    m.flush(id).unwrap();
    // 一个 object 的两份都坏了：整体检查会报告它丢失，并且修复不动它；另一个 object 坏一份。
    let t0 = m.layer.tile_detail(id, 0).unwrap();
    let (a, b) = (t0.objects[0].id, t0.objects[1].id);
    m.controls[0].overwrite_directly(a, b"bad!".to_vec());
    m.controls[1].overwrite_directly(a, b"bad?".to_vec());
    m.controls[0].overwrite_directly(b, b"bad.".to_vec());
    let before = m.replicas();

    // 进度从 0 报到总数减一；读了 3 份之后取消。
    let mut seen = Vec::new();
    let r = m
        .layer
        .check_with(&mut |done, total| {
            seen.push((done, total));
            done < 3
        })
        .unwrap();
    assert_eq!(seen, vec![(0, 8), (1, 8), (2, 8), (3, 8)]);
    assert!(r.cancelled);
    assert_eq!(r.checked, 3);
    // 只看了一部分，不能说哪个 object 丢了，也不修复。
    assert!(r.lost.is_empty());
    assert_eq!(r.quarantined_count, 0);
    assert_eq!(m.replicas(), before);
    assert!(m.quarantined().is_empty());
    // 没做完的检查不算“上次检查”。
    assert_eq!(m.layer.last_check().unwrap(), None);

    // 不取消：跑完，报告丢失的那个，修复另一个。
    let r = m.layer.check_with(&mut |_, _| true).unwrap();
    assert!(!r.cancelled);
    assert_eq!((r.checked, r.good, r.corrupt.len()), (8, 5, 3));
    assert_eq!(r.lost, vec![a]);
    assert_eq!(r.quarantined_count, 1);
    // 丢失的那个 object 两份都不动；另一个的坏副本被隔离。
    assert_eq!(
        m.quarantined(),
        BTreeMap::from([((b, lid(0)), QuarantineReason::Corrupt)])
    );
    // 做完的检查记进元数据库。
    let last = m.layer.last_check().unwrap().unwrap();
    assert_eq!(
        (last.good, last.corrupt, last.missing, last.unreachable),
        (5, 3, 0, 0)
    );
    assert_eq!((last.lost, last.quarantined_count), (1, 1));
    assert!(last.unreachable_at.is_empty());
}

/// 待删除表里的记录数。
fn queued(m: &Multi) -> i64 {
    m.meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM reclaim_queue", [], |r| r.get(0))?))
        .unwrap()
}

#[test]
fn a_cancelled_reconcile_stops_between_objects_and_a_rerun_does_the_rest() {
    let m = Multi::new(3, copies(1));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789abcdefghij").unwrap();
    m.flush(id).unwrap();
    let objects = m.replicas().len();
    assert!(objects >= 3);
    m.set_policy(copies(3));

    // 调和完两个 object 之后取消：进度从 0 报起，总数是 object 数。
    let mut seen = Vec::new();
    let r = m
        .layer
        .reconcile_with(&mut |done, total| {
            seen.push((done, total));
            done < 2
        })
        .unwrap();
    assert_eq!(seen, vec![(0, objects), (1, objects), (2, objects)]);
    assert!(r.cancelled);
    assert_eq!((r.checked, r.copied), (2, 4));
    // 前两个补齐了，其余的没动；没有做了一半的复制，也没有留下登记。
    let counts: Vec<usize> = m.replicas().values().map(|l| l.len()).collect();
    assert_eq!(counts.iter().filter(|&&n| n == 3).count(), 2);
    assert_eq!(counts.iter().filter(|&&n| n == 1).count(), objects - 2);
    m.check_consistent().unwrap();

    // 再调和一次把剩下的做完。
    let r = m.layer.reconcile().unwrap();
    assert!(!r.cancelled);
    assert_eq!(r.copied, 2 * (objects - 2));
    assert!(m.replicas().values().all(|l| l.len() == 3));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 20).unwrap(), b"0123456789abcdefghij");
}

#[test]
fn a_finished_task_reports_all_units_done() {
    use crate::tasks::{Kind, execute};
    let m = Multi::new(3, copies(1));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789abcdefghij").unwrap();
    m.flush(id).unwrap();
    let objects = m.replicas().len();
    m.set_policy(copies(2));
    // 每份之前报一次，做完再报一次：最后看到的是全部做完。
    let mut seen = Vec::new();
    execute(&m.layer, Kind::Reconcile, &mut |done, total| {
        seen.push((done, total));
        true
    })
    .unwrap();
    assert_eq!(seen.len(), objects + 1);
    assert_eq!(seen.last(), Some(&(objects, objects)));
    // 被取消的停在取消的地方。
    m.set_policy(copies(3));
    let mut seen = Vec::new();
    let r = execute(&m.layer, Kind::Reconcile, &mut |done, total| {
        seen.push((done, total));
        done < 1
    })
    .unwrap();
    assert!(r.cancelled());
    assert_eq!(seen.last(), Some(&(1, objects)));
}

#[test]
fn a_cancelled_reclaim_leaves_the_rest_of_the_records_for_next_time() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789abcdefghij").unwrap();
    m.flush(id).unwrap();
    let objects = m.replicas().len();
    m.set_policy(copies(1));
    assert_eq!(m.layer.reconcile().unwrap().removed, objects);
    assert_eq!(queued(&m), objects as i64);
    let files = || m.controls.iter().map(|c| c.object_count()).sum::<usize>();
    assert_eq!(files(), 2 * objects);

    // 过了宽限期；回收一条之后取消。
    m.clock.advance(Duration::from_secs(3600));
    let mut seen = Vec::new();
    let r = m
        .layer
        .reclaim_with(&mut |done, total| {
            seen.push((done, total));
            done < 1
        })
        .unwrap();
    assert_eq!(seen, vec![(0, objects), (1, objects)]);
    assert!(r.cancelled);
    assert_eq!(r.removed, 1);
    // 删掉了一个文件和它的记录；其余的记录留着，没有被认领，文件也还在。
    assert_eq!(files(), 2 * objects - 1);
    assert_eq!(queued(&m), objects as i64 - 1);
    let claimed: i64 = m
        .meta
        .with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM reclaim_queue WHERE claimed=1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(claimed, 0);

    let r = m.layer.reclaim_with(&mut |_, _| true).unwrap();
    assert_eq!((r.removed, r.cancelled), (objects - 1, false));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 20).unwrap(), b"0123456789abcdefghij");
}

#[test]
fn a_cancelled_eviction_leaves_the_other_expired_cache_replicas_for_next_time() {
    let m = Multi::new(4, cached(true, false));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"hello world").unwrap();
    m.flush(id).unwrap();
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
    assert_eq!(m.layer.run_cache_jobs(10), 2);
    m.clock.advance(Duration::from_secs(1000));

    let mut seen = Vec::new();
    let r = m
        .layer
        .evict_expired_with(&mut |done, total| {
            seen.push((done, total));
            done < 1
        })
        .unwrap();
    assert_eq!(seen, vec![(0, 2), (1, 2)]);
    assert_eq!((r.evicted, r.cancelled), (1, true));
    // 一份的记录去掉了，文件交给回收；另一份原样留着。
    assert_eq!(on_disk(&m, "a"), 1);
    assert_eq!(queued(&m), 1);
    let files = m.controls[0].object_count() + m.controls[1].object_count();
    assert_eq!(files, 2, "文件过了宽限期才删");

    let r = m.layer.evict_expired_with(&mut |_, _| true).unwrap();
    assert_eq!((r.evicted, r.cancelled), (1, false));
    m.reclaim_everything();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (0, 2));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
}

/// 停止时刷出全部：卡住的几个 blob 占不满同时刷出的名额，别的照样写出去。
#[test]
fn flushing_everything_is_not_held_up_by_the_blobs_that_are_stuck() {
    let m = Multi::new(4, copies(1));
    let on = |disk: &str| {
        Policy::new(vec![ReplicaRequirementClause::n_of(
            1,
            Selector::tag("disk", disk),
        )])
    };
    let dirty = |disk: &str| -> Vec<BlobId> {
        (0..12)
            .map(|_| {
                let id = m.layer.create().unwrap();
                m.set_blob_policy(id, Some(on(disk)));
                m.layer.write_at(id, 0, b"abcdef").unwrap();
                id
            })
            .collect()
    };
    let (stuck, fine) = (dirty("a"), dirty("b"));
    assert_eq!(m.layer.unsaved().len(), 24);
    std::thread::scope(|s| {
        let held = [0, 1].map(|i| m.controls[i].hold_until_dropped(Op::Put));
        let all = s.spawn(|| m.layer.flush_all());
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let left = || -> BTreeSet<BlobId> { m.layer.unsaved().iter().map(|(b, _)| *b).collect() };
        while fine.iter().any(|b| left().contains(b)) {
            assert!(std::time::Instant::now() < deadline, "{}", left().len());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(left(), stuck.iter().copied().collect());
        // 每个都有人在写之后，不再有进展：停止时靠它看出剩下的都卡住了。
        while m.controls[0].held() + m.controls[1].held() < stuck.len() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // 写得出去的每个计三次（开始、写完一份、刷完），卡住的只计开始那次。刷完的那次在它不再算未提交
        // 之后才计，要等到。
        let last = (fine.len() * 3 + stuck.len()) as u64;
        while m.layer.flush_progress() < last {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(m.layer.flush_progress(), last);
        assert!(!all.is_finished());
        drop(held);
        assert_eq!(all.join().unwrap(), 0);
    });
    assert!(m.layer.unsaved().is_empty());
}

/// 停止时刷出全部，盘只是慢：一直有写完的 object 就是有进展，不加线程。
#[test]
fn flushing_large_files_to_a_slow_disk_does_not_start_more_threads() {
    let mut m = Multi::new(1, copies(1));
    // 写一份 0.2 秒，刷完一个文件 3.2 秒：时限在两者中间，离两边都远，机器忙时也分得清。
    m.layer.flush_stall = Duration::from_secs(2);
    let step = m.layer.tile_size();
    for _ in 0..5 {
        let id = m.layer.create().unwrap();
        for n in 0..16 {
            m.layer.write_at(id, n * step, b"x").unwrap();
        }
    }
    m.controls[0].set_delay(Duration::from_millis(200));
    std::thread::scope(|s| {
        let all = s.spawn(|| m.layer.flush_all());
        let mut most = 0;
        while !all.is_finished() {
            most = most.max(m.layer.flushing());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(all.join().unwrap(), 0);
        assert_eq!(most, 4);
    });
}

/// 没写出去的照实报告：是哪些 blob、各有多少字节。
#[test]
fn what_could_not_be_flushed_is_reported() {
    let m = Multi::new(1, copies(1));
    let ids: Vec<_> = (0..3)
        .map(|_| {
            let id = m.layer.create().unwrap();
            m.layer.write_at(id, 0, b"abcdef").unwrap();
            id
        })
        .collect();
    m.layer.delete(ids[2]).unwrap();
    m.controls[0].fail_next(Op::Put, StorageError::NoSpace, 1);
    assert_eq!(m.layer.flush_all(), 1);
    let left = m.layer.unsaved();
    assert_eq!(left.len(), 1);
    assert!(ids[..2].contains(&left[0].0) && left[0].1 == 6, "{left:?}");
    assert_eq!(m.layer.flush_all(), 0);
}
