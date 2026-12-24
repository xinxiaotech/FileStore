//! 看一遍全部副本数出来的数：各存储位置上有多少、挡着排空的有多少，整个文件系统里还差多少。
//!
//! 界面每隔几秒就要这些数，副本很多时逐个存储位置、逐项去数太慢。这里在一个只读的连接上把 object 和
//! 副本各按 id 排好、并着走一遍，一次全数出来，期间不占着元数据库的锁，占的内存也和副本多少无关
//! （挡着排空的、靠缓存副本的要记下来再问策略）。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::forecast::RoomViews;
use super::replica_stream::{ReplicaStream, id_at};
use super::{BlobId, DataError, DataLayer, MinCopiesStatus, ObjectReplicas};
use crate::check_valid_for::Recent;
use crate::locations::Occupancy;
use crate::meta::Meta;
use crate::placement::{
    DesiredState, LocationInfo, MinCopies, Policy, ReplicaRequirementClause, by_configuration,
    drain_stuck_by_naming, plan, plan_avoiding,
};
use crate::storage::{LocationId, ObjectId};

/// 份数（或 object 数）和字节数。
pub type Amount = (usize, u64);

fn add(a: &mut Amount, bytes: u64) {
    a.0 += 1;
    a.1 += bytes;
}

/// 挡着一个存储位置排空完成的副本。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrainBlockers {
    /// 受保护的缓存副本：去掉它剩下的副本就少于保底份数，淘汰不会去掉它。和淘汰用同一个判断，所以
    /// 在不用备用存储位置的排空中的存储位置上，备用副本不算进剩下的。
    pub protected: Amount,
    /// 持久副本，按原因分开。
    pub waits: DrainWaits,
}

/// 排空中的存储位置上挡着排空完成的持久副本：份数和字节数。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrainWaits {
    /// 别处放不下的：条目凑不满（符合条件的存储位置不够、分散不开、离线或写满）。调和不移除
    /// 它们。
    pub unplaced: (usize, u64),
    /// `unplaced` 里因为条目点名了这个存储位置、点名的里面又没有别的可选才放不下的（见
    /// [`drain_stuck_by_naming`]）：不改设置就搬不走。
    pub named: (usize, u64),
    /// `named` 涉及的持久副本要求的条目，去重。
    pub named_placements: Vec<Vec<ReplicaRequirementClause>>,
    /// 条目凑得满，但分到的副本里有的在读不到的存储位置上，或者剩下的副本要等读不到的存储位置上线才
    /// 确认得了完好：在那之前不移除。这里的缓存副本为同样的原因淘汰不了的也算。
    pub unreachable: (usize, u64),
    /// `unreachable` 在等的存储位置。
    pub unreachable_at: BTreeSet<LocationId>,
}

/// 一份副本为什么还留在排空中的存储位置上。`Unreachable` 里是空的时没有挡着，下次调和就移除。
enum Wait {
    Unplaced,
    Unreachable(Vec<LocationId>),
}

/// 策略相同、副本不足的 object：持久副本要求有条目还缺份数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Short {
    pub policy: Policy,
    pub object_count: usize,
    /// 它们解开之后一共多大。
    pub bytes: u64,
    /// 按配置（存储位置都在线、可写、有空间）也凑不满：调和补不齐，要改持久副本要求或者添加、启用存储位置。
    pub unfillable: bool,
}

/// 一次数出来的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Survey {
    /// object 有几个，解开之后一共多大；一个 object 只算一次，不管有几份副本。
    pub objects: Amount,
    /// 存下的（压缩之后的）一共多大，一份副本。
    pub stored_bytes: u64,
    /// 每个存储位置上有多少。什么都没有的不在里面。
    pub locations: BTreeMap<LocationId, Occupancy>,
    /// 排空中的存储位置各被什么挡着。
    pub drains: BTreeMap<LocationId, DrainBlockers>,
    /// 按生效的周期现在到期、要核对的副本；不定期检查的不在里面。
    pub due: BTreeMap<LocationId, Amount>,
    /// 只有缓存副本（没有任何持久副本）的 object。
    pub cache_only: Amount,
    /// 靠缓存副本才达到保底份数的 object：持久副本按计数键算不够保底份数，有缓存副本补着（补上之后
    /// 够不够都算）。这些缓存副本受保护，过了有效期也不淘汰。只有缓存副本的 object 也在其中。
    pub protected_cache: Amount,
    /// 有备用副本的 object。
    pub fallback: Amount,
    /// 副本不足的 object，按策略分开。每个 object 按它自己文件的策略，用调和的那个规划算；没有
    /// 被引用、等着回收的不算。
    pub short: Vec<Short>,
}

impl Survey {
    /// 副本不足的 object 有几个，其中按配置也凑不满的有几个。
    pub fn short_count(&self) -> (usize, usize) {
        let of = |only: bool| {
            let counted = self.short.iter().filter(|s| s.unfillable || !only);
            counted.map(|s| s.object_count).sum()
        };
        (of(false), of(true))
    }

    /// 副本不足的 object 解开之后一共多大。
    pub fn short_bytes(&self) -> u64 {
        self.short.iter().map(|s| s.bytes).sum()
    }
}

/// 只看元数据库就数得出来的。被隔离的副本不算副本，另外计数。
#[derive(Default)]
struct Tally {
    /// 有几个，解开之后一共多大。
    objects: Amount,
    /// 存下的一共多大（一份副本）。
    stored_bytes: u64,
    locations: BTreeMap<LocationId, Occupancy>,
    due: BTreeMap<LocationId, Amount>,
    cache_only: Amount,
    fallback: Amount,
    /// 要问策略才知道的：每个 object 的副本分布是 `shapes` 里的第几种，大小，所属的 blob。没有被引用
    /// 的等着被回收，不在里面。
    asked: Vec<(u32, u64, BlobId)>,
    shapes: Vec<ObjectReplicas>,
}

/// `due_before`：各存储位置上最后核对时间不晚于它的算到期。`ask`：要不要记下 [`Tally::asked`]；给出现在的时间（毫秒）和现在读不到的存储位置，那里的副本
/// 说得出最近核对过没有。
fn tally(
    meta: &Meta,
    due_before: &BTreeMap<LocationId, i64>,
    ask: Option<(u64, BTreeSet<LocationId>)>,
) -> Result<Tally, DataError> {
    meta.read(|c| {
        let mut out = Tally::default();
        let mut numbers: HashMap<ObjectReplicas, u32> = HashMap::new();
        let mut pending =
            c.prepare("SELECT location_id, COUNT(*) FROM reclaim_queue GROUP BY 1")?;
        let mut rows = pending.query([])?;
        while let Some(r) = rows.next()? {
            let n = r.get::<_, i64>(1)? as usize;
            let l = out.locations.entry(LocationId(id_at(r, 0)?)).or_default();
            l.pending_delete_count = n;
        }
        // 各 object 属于哪个 blob，也按 object 的先后读。
        let mut owners = c.prepare("SELECT object_id, blob_id FROM slice ORDER BY +object_id")?;
        let mut owners = owners.query([])?;
        let mut owner = None;
        // 加号让 SQLite 顺着表读、自己排序：按主键的索引走要在表里来回跳。
        let mut objects =
            c.prepare("SELECT object_id, stored_size, size FROM object ORDER BY +object_id")?;
        let mut objects = objects.query([])?;
        let mut replicas = ReplicaStream::open(c)?;
        let asked = ask.is_some();
        if let Some((now, absent)) = ask {
            replicas = replicas.judging(Recent::at(c, now)?, absent);
        }
        let mut replicas = replicas.start()?;
        while let Some(row) = objects.next()? {
            let object = ObjectId(id_at(row, 0)?);
            let size = row.get::<_, i64>(1)?.max(0) as u64;
            out.objects.0 += 1;
            let content = row.get::<_, i64>(2)?.max(0) as u64;
            out.objects.1 += content;
            out.stored_bytes += size;
            let of = replicas.of(object)?;
            for l in &of.quarantined {
                let o = out.locations.entry(*l).or_default();
                o.quarantined_count += 1;
                o.quarantined_bytes += size;
            }
            for (r, verified) in of.counted.iter().zip(replicas.verified()) {
                let o = out.locations.entry(r.loc).or_default();
                // 加密的副本在这里占的比存下的字节多一点。
                let size = size + r.key.copy_overhead();
                o.replica_count += 1;
                o.replica_bytes += size;
                o.content_bytes += content;
                if of.counted.len() == 1 {
                    o.only_copy_count += 1;
                    o.only_copy_bytes += size;
                }
                if r.fallback {
                    o.fallback_replica_count += 1;
                    o.fallback_replica_bytes += size;
                }
                if let Some(before) = due_before.get(&r.loc)
                    && verified.is_none_or(|at| at <= *before)
                {
                    add(out.due.entry(r.loc).or_default(), size);
                }
            }
            let durable = of.counted.iter().filter(|r| !r.cache).count();
            if durable == 0 && !of.counted.is_empty() {
                add(&mut out.cache_only, size);
            }
            if of.counted.iter().any(|r| r.fallback) {
                add(&mut out.fallback, size);
            }
            if asked {
                while owner.is_none_or(|(o, _)| o < object) {
                    let Some(r) = owners.next()? else { break };
                    owner = Some((ObjectId(id_at(r, 0)?), id_at(r, 1)?));
                }
                if let Some((_, blob)) = owner.filter(|(o, _)| *o == object) {
                    let shape = *numbers.entry(of).or_insert_with_key(|of| {
                        out.shapes.push(of.clone());
                        out.shapes.len() as u32 - 1
                    });
                    out.asked.push((shape, size, BlobId(blob)));
                }
            }
        }
        Ok(out)
    })
}

/// 每个存储位置上有多少；什么都没有的不在里面。
pub(crate) fn occupancies(meta: &Meta) -> Result<BTreeMap<LocationId, Occupancy>, DataError> {
    Ok(tally(meta, &BTreeMap::new(), None)?.locations)
}

impl DataLayer {
    /// 看一遍全部副本，数出各存储位置和整个文件系统的数。副本很多时要几秒，期间别的操作照常。
    pub fn survey(&self) -> Result<Survey, DataError> {
        let draining: Vec<LocationId> = self
            .view()
            .iter()
            .filter(|l| l.desired == DesiredState::Drained)
            .map(|l| l.id)
            .collect();
        self.survey_draining(&draining)
    }

    /// 是什么挡着 `loc` 排空完成（它现在没有在排空也按在排空看）。
    pub fn drain_blockers(&self, loc: LocationId) -> Result<DrainBlockers, DataError> {
        let mut s = self.survey_draining(&[loc])?;
        Ok(s.drains.remove(&loc).unwrap_or_default())
    }

    fn survey_draining(&self, draining: &[LocationId]) -> Result<Survey, DataError> {
        let now = self.clock.now().0 as i64;
        let due_before = crate::periodic::effective(&self.meta)?
            .into_iter()
            .filter_map(|(l, every)| Some((l, now - every.ms()? as i64)))
            .collect();
        let view = self.view();
        let absent = view.iter().filter(|l| !l.available()).map(|l| l.id);
        let ask = Some((self.now_ms(), absent.collect()));
        let t = tally(&self.meta, &due_before, ask)?;
        let mut drains: BTreeMap<LocationId, DrainBlockers> = draining
            .iter()
            .map(|l| (*l, DrainBlockers::default()))
            .collect();
        let mut protected_cache = (0, 0);
        // 很多 object 的策略和副本分布相同：同样的只算一次。
        let mut policies: Vec<Policy> = Vec::new();
        let blobs: HashSet<BlobId> = t.asked.iter().map(|(_, _, blob)| *blob).collect();
        let blobs: Vec<BlobId> = blobs.into_iter().collect();
        let mut policy_of: HashMap<BlobId, usize> = HashMap::with_capacity(blobs.len());
        self.policy.policies_of(&blobs, &mut |blob, p| {
            let k = policies.iter().position(|q| *q == p).unwrap_or_else(|| {
                policies.push(p);
                policies.len() - 1
            });
            policy_of.insert(blob, k);
        })?;
        // 各个策略下，这样分布的 object 是不是副本不足；各有几个不足。
        let mut shorts: HashMap<(usize, u32), bool> = HashMap::new();
        let mut short_counts: BTreeMap<usize, Amount> = BTreeMap::new();
        let mut leans: HashMap<(usize, u32), bool> = HashMap::new();
        let mut protects: HashMap<(usize, u32, LocationId), bool> = HashMap::new();
        let mut rooms = RoomViews::new(&view);
        let mut waits: HashMap<(usize, u32, LocationId, Vec<bool>), Wait> = HashMap::new();
        // 各个策略是不是因为点名了排空的存储位置才凑不满。
        let mut named: HashMap<(usize, LocationId), bool> = HashMap::new();
        for (shape, size, blob) in t.asked {
            let k = policy_of[&blob];
            let (policy, replicas) = (&policies[k], &t.shapes[shape as usize]);
            if *shorts
                .entry((k, shape))
                .or_insert_with(|| short(policy, &view, replicas))
            {
                add(short_counts.entry(k).or_default(), size);
            }
            let min = &policy.min_copies;
            if *leans
                .entry((k, shape))
                .or_insert_with(|| leans_on_cache(min, &view, replicas))
            {
                add(&mut protected_cache, size);
            }
            for r in &replicas.counted {
                let Some(d) = drains.get_mut(&r.loc) else {
                    continue;
                };
                if !r.cache {
                    // 和调和用同一个规划、同一个视图。
                    let wait = waits
                        .entry((k, shape, r.loc, rooms.fits(size)))
                        .or_insert_with(|| wait_of(policy, rooms.get(size), replicas, r.loc));
                    let by_name = || {
                        let of = named.entry((k, r.loc));
                        *of.or_insert_with(|| drain_stuck_by_naming(policy, &view, r.loc))
                    };
                    d.waits.count(wait, size, policy, by_name);
                } else if *protects
                    .entry((k, shape, r.loc))
                    .or_insert_with(|| !replicas.min_copies_kept_without(min, &view, r.loc))
                {
                    add(&mut d.protected, size);
                } else {
                    let wait = Wait::Unreachable(unconfirmed(min, &view, replicas, r.loc));
                    d.waits.count(&wait, size, policy, || false);
                }
            }
        }
        let ideal = by_configuration(&view);
        let short = short_counts
            .into_iter()
            .map(|(k, (object_count, bytes))| Short {
                unfillable: !plan(&policies[k], &ideal, &[]).full(),
                policy: policies[k].clone(),
                object_count,
                bytes,
            });
        Ok(Survey {
            objects: t.objects,
            stored_bytes: t.stored_bytes,
            locations: t.locations,
            drains,
            due: t.due,
            cache_only: t.cache_only,
            protected_cache,
            fallback: t.fallback,
            short: short.collect(),
        })
    }
}

/// 持久副本要求有没有条目还缺份数：现有的持久副本分给各条目，凑不满。
fn short(policy: &Policy, view: &[LocationInfo], replicas: &ObjectReplicas) -> bool {
    let plan = plan_avoiding(policy, view, &replicas.durable(), &replicas.quarantined);
    plan.clauses.iter().any(|c| c.have < c.needed)
}

/// 有没有缓存副本补着保底份数。
fn leans_on_cache(min: &MinCopies, view: &[LocationInfo], replicas: &ObjectReplicas) -> bool {
    let at = replicas.counted.iter().map(|r| (r.loc, r.cache));
    let (have, cache) = MinCopiesStatus::count(min, view, at);
    cache > 0 && have - cache < min.required()
}

/// 去掉 `loc` 上那份之前要确认剩下的副本完好、现在确认不够时，在等哪些读不到的存储位置；确认得了
/// 是空的。
pub(crate) fn unconfirmed(
    min: &MinCopies,
    view: &[LocationInfo],
    replicas: &ObjectReplicas,
    loc: LocationId,
) -> Vec<LocationId> {
    if replicas.confirmable_without(min, view, loc) {
        return Vec::new();
    }
    let read = |id| view.iter().any(|l| l.id == id && l.available());
    let others = replicas.counted.iter().filter(|r| r.loc != loc);
    others
        .filter(|r| !r.held && !r.recent && !read(r.loc))
        .map(|r| r.loc)
        .collect()
}

/// 这个 object 在排空中的存储位置 `loc` 上的持久副本为什么还留着。
fn wait_of(
    policy: &Policy,
    view: &[LocationInfo],
    replicas: &ObjectReplicas,
    loc: LocationId,
) -> Wait {
    let existing = replicas.durable();
    let plan = plan_avoiding(policy, view, &existing, &replicas.quarantined);
    if !plan.full() {
        return Wait::Unplaced;
    }
    let read = |id: &LocationId| view.iter().any(|l| l.id == *id && l.available());
    let assigned = plan.assigned.iter().flatten();
    let unread = assigned.filter(|id| existing.contains(id) && !read(id));
    let unread: Vec<LocationId> = unread.copied().collect();
    Wait::Unreachable(if unread.is_empty() {
        unconfirmed(&policy.min_copies, view, replicas, loc)
    } else {
        unread
    })
}

impl DrainWaits {
    fn count(&mut self, wait: &Wait, size: u64, policy: &Policy, by_name: impl FnOnce() -> bool) {
        match wait {
            Wait::Unplaced => {
                add(&mut self.unplaced, size);
                if by_name() {
                    add(&mut self.named, size);
                    let placement = &policy.durable_requirement;
                    if !self.named_placements.contains(placement) {
                        self.named_placements.push(placement.clone());
                    }
                }
            }
            Wait::Unreachable(at) if !at.is_empty() => {
                add(&mut self.unreachable, size);
                self.unreachable_at.extend(at.iter().copied());
            }
            Wait::Unreachable(_) => {}
        }
    }
}
