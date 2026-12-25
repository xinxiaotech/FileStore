//! 等待确认的副本：该移除、该淘汰，但剩下的副本现在确认不了完好（所在的存储位置读不到、最近又没有核对
//! 过），要等存储位置上线的。按在等哪个存储位置汇总，不另外记，每次按现在的副本记录、策略和存储位置
//! 的状态现算，和真的调和、淘汰用同一套判断（见 `forecast`）。
//!
//! 用户也可以不等：[`DataLayer::delete_waiting_with`] 把只等某个存储位置的那一批删掉，那里的副本不经
//! 核对就算数，别的规则都不变。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use super::cache::{Evicted, drained_in, short_at, short_of_space};
use super::confirm::Confirming;
use super::forecast::{Fate, RoomViews};
use super::reconcile::Removal;
use super::replica_stream::{ReplicaStream, id_at};
use super::survey::Amount;
use super::{BlobId, DataError, DataLayer, ObjectReplicas, ts};
use crate::check_valid_for::Recent;
use crate::digest::Digest;
use crate::placement::{
    DesiredState, LocationInfo, ObservedState, Policy, needing_room, plan_avoiding,
};
use crate::storage::{LocationId, ObjectId};

/// 等待确认的副本是哪一类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitKind {
    /// 到期的缓存副本，包括排空中的存储位置上的、为腾空间要淘汰的。
    Cache,
    /// 多余的持久副本。
    Surplus,
}

/// 在等一个存储位置上线的副本。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitingAt {
    /// 份数和字节数，分两类。
    pub cache: Amount,
    pub surplus: Amount,
    /// 其中只有它上线还不够、要和 `others` 一起上线的。
    pub with_others: Amount,
    pub others: BTreeSet<LocationId>,
    /// 这些副本现在在哪些存储位置上。
    pub on: BTreeMap<LocationId, Amount>,
    /// 涉及几个文件，和其中几个（最多 [`LISTED`]）。
    pub files: usize,
    pub listed: Vec<BlobId>,
    /// 只等它的那一批，用户可以选不等。
    pub batch: Batch,
}

/// 只等一个存储位置的那一批副本。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    pub cache: Amount,
    pub surplus: Amount,
    /// 只删缓存副本、只删多余的、两类都删之后，各有几个文件（里的 object）只剩那个存储位置上的副本。
    pub only_there: [usize; 3],
    /// 有哪几份、`only_there` 是多少。
    pub digest: Digest,
}

impl Batch {
    /// 确认删掉其中的这几类时要带回的摘要：看的是一种勾法，不能拿去确认另一种。
    pub fn confirm(&self, cache: bool, surplus: bool) -> Digest {
        self.digest.for_kinds(cache, surplus)
    }
}

/// 每个在等的存储位置最多列出几个文件。
pub const LISTED: usize = 20;

/// 现在等待确认的副本。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Waits {
    /// 按在等哪个存储位置。要几个一起上线的，每个里都有。
    pub at: BTreeMap<LocationId, WaitingAt>,
    /// 触到保留空间的存储位置上，有多少在等，和在等哪些存储位置。
    pub short: BTreeMap<LocationId, (Amount, BTreeSet<LocationId>)>,
}

/// 一个 object 上等待确认的：在等哪些存储位置（都要上线），要删哪几份。
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    needs: Vec<LocationId>,
    drops: Vec<Going>,
    /// 现在算数、没有查出问题的副本在哪里。
    counted: Vec<LocationId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Going {
    at: LocationId,
    kind: WaitKind,
    /// 没有到期，只为腾空间。
    for_space: bool,
}

struct Item {
    object: ObjectId,
    blob: BlobId,
    size: u64,
    outcome: Rc<Outcome>,
    /// 为腾空间淘汰的里到期最早的时间：先淘汰到期早的。
    expires: i64,
    /// `outcome.drops` 里真的要删的：为腾空间的够了就不要。
    drops: Vec<Going>,
}

/// 能淘汰的一份缓存副本。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Evictable {
    at: LocationId,
    for_space: bool,
}

/// 要问的一个 object。
struct Candidate {
    object: ObjectId,
    blob: BlobId,
    size: u64,
    shape: usize,
    expires: i64,
}

fn add(a: &mut Amount, bytes: u64) {
    a.0 += 1;
    a.1 += bytes;
}

/// 这几个存储位置上线之后的视图。下线的当作只读：读得到，但不往那里放。
fn online(view: &[LocationInfo], at: &[LocationId]) -> Vec<LocationInfo> {
    let mut out = view.to_vec();
    for l in out.iter_mut().filter(|l| at.contains(&l.id)) {
        l.observed = ObservedState::Online;
        if l.desired == DesiredState::Offline {
            l.desired = DesiredState::ReadOnly;
        }
    }
    out
}

/// 按这个视图，调和、淘汰能删哪几份（假定读得到的副本都好），并从 `left` 里去掉。`evictable` 是能淘汰
/// 的缓存副本，按淘汰的先后。
fn deletable(
    policy: &Policy,
    view: &[LocationInfo],
    left: &mut ObjectReplicas,
    evictable: &[Evictable],
) -> Vec<Going> {
    let min = &policy.min_copies;
    let mut out = Vec::new();
    let plan = plan_avoiding(policy, view, &left.durable(), &left.quarantined);
    if plan.add.is_empty() {
        for (at, fate) in left.removals(&plan, min, view) {
            if fate == Fate::Remove {
                out.push(Going {
                    at,
                    kind: WaitKind::Surplus,
                    for_space: false,
                });
                left.counted.retain(|r| r.loc != at);
            }
        }
    }
    for &Evictable { at, for_space } in evictable {
        if left.counted.iter().any(|r| r.loc == at && r.cache)
            && left.min_copies_kept_without(min, view, at)
            && left.confirmable_without(min, view, at)
        {
            out.push(Going {
                at,
                kind: WaitKind::Cache,
                for_space,
            });
            left.counted.retain(|r| r.loc != at);
        }
    }
    out
}

/// 一个 object 有没有等待确认的。`absent` 是现在读不到的存储位置，几个都行时算在前面的名下。返回现在
/// 就能删的，和在等的。
fn outcome(
    policy: &Policy,
    view: &[LocationInfo],
    absent: &[LocationId],
    replicas: &ObjectReplicas,
    evictable: &[Evictable],
) -> (Vec<Going>, Option<Outcome>) {
    let mut left = replicas.clone();
    let now = deletable(policy, view, &mut left, evictable);
    let unsure = |l: &&LocationId| {
        let mut counted = left.counted.iter();
        counted.any(|r| r.loc == **l && !r.held && !r.recent)
    };
    let mut needs: Vec<LocationId> = absent.iter().filter(unsure).copied().collect();
    let with =
        |at: &[LocationId]| deletable(policy, &online(view, at), &mut left.clone(), evictable);
    let mut drops = Vec::new();
    // 一个上线就够的。
    if let Some((one, found)) = needs.iter().find_map(|l| {
        let found = with(&[*l]);
        (!found.is_empty()).then_some((*l, found))
    }) {
        (needs, drops) = (vec![one], found);
    } else if needs.len() > 1 {
        drops = with(&needs);
        // 去掉用不着的。
        let mut i = 0;
        while !drops.is_empty() && i < needs.len() {
            let mut fewer = needs.clone();
            fewer.remove(i);
            let found = with(&fewer);
            if found.is_empty() {
                i += 1;
            } else {
                (needs, drops) = (fewer, found);
            }
        }
    }
    let counted = left.counted.iter().filter(|r| !r.held).map(|r| r.loc);
    let waiting = (!drops.is_empty()).then(|| Outcome {
        needs,
        drops,
        counted: counted.collect(),
    });
    (now, waiting)
}

/// 用户选了不等的一批。
#[derive(Clone, Debug)]
pub struct DeleteWaiting {
    /// 不等哪个存储位置。
    pub location: LocationId,
    /// 删哪几类。
    pub cache: bool,
    pub surplus: bool,
    /// 用户看过的那一批、这样勾时的摘要（见 [`Batch::confirm`]）。
    pub confirm: Digest,
}

/// 不等了直接删的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DroppedReport {
    pub cache: Amount,
    pub surplus: Amount,
    /// 没有删的份数：别的副本这时读不出来、有问题，或者已经不该删了。
    pub kept: usize,
    pub cancelled: bool,
}

impl DroppedReport {
    pub fn message(&self) -> String {
        let mut out = format!(
            "不等了，删了 {} 份到期的缓存副本、{} 份多余的副本（共 {}）",
            self.cache.0,
            self.surplus.0,
            crate::reserve::size_text(self.cache.1 + self.surplus.1)
        );
        if self.kept > 0 {
            out += &format!(
                "；{} 份没有删：别的副本读不出来、有问题，或者情况变了",
                self.kept
            );
        }
        out
    }
}

/// 这一批和用户看过的不一样时的说明。
pub const CHANGED: &str = "等待确认的副本和你看到的不一样了，请重新看过再决定";

impl DataLayer {
    /// 现在等待确认的副本。存储位置都读得到时不用看副本；否则要看一遍，在只读的连接上，副本很多时要
    /// 几秒，期间别的操作照常。恢复后保护期间什么都不删，没有在等的。
    pub fn waits(&self) -> Result<Waits, DataError> {
        Ok(self.sum_up(&self.waiting_items()?))
    }

    /// 按在等哪个存储位置汇总。
    fn sum_up(&self, items: &[Item]) -> Waits {
        let view = self.view();
        let mut out = Waits::default();
        let mut files: BTreeMap<LocationId, [BTreeSet<BlobId>; 4]> = BTreeMap::new();
        for item in items {
            let needs = &item.outcome.needs;
            for need in needs {
                let w = out.at.entry(*need).or_default();
                let blobs = files.entry(*need).or_default();
                if blobs[3].insert(item.blob) && w.listed.len() < LISTED {
                    w.listed.push(item.blob);
                }
                for d in &item.drops {
                    add(w.on.entry(d.at).or_default(), item.size);
                    let alone = needs.len() == 1;
                    if !alone {
                        add(&mut w.with_others, item.size);
                        w.others.extend(needs.iter().filter(|l| *l != need));
                    }
                    let (all, batch) = match d.kind {
                        WaitKind::Cache => (&mut w.cache, &mut w.batch.cache),
                        WaitKind::Surplus => (&mut w.surplus, &mut w.batch.surplus),
                    };
                    add(all, item.size);
                    if alone {
                        add(batch, item.size);
                        w.batch.digest.add(item.tag(d), item.object);
                    }
                }
                if needs.len() == 1 {
                    for (i, kinds) in KINDS.iter().enumerate() {
                        if item.only_left_at(*need, kinds) {
                            blobs[i].insert(item.blob);
                        }
                    }
                }
            }
            for d in &item.drops {
                if view.iter().any(|l| l.id == d.at && l.reserve_hit()) {
                    let s = out.short.entry(d.at).or_default();
                    add(&mut s.0, item.size);
                    s.1.extend(needs);
                }
            }
        }
        for (loc, blobs) in files {
            let w = out.at.get_mut(&loc).unwrap();
            w.files = blobs[3].len();
            for (i, only) in w.batch.only_there.iter_mut().enumerate() {
                *only = blobs[i].len();
            }
            if w.batch.cache.0 + w.batch.surplus.0 > 0 {
                w.batch.digest.add_numbers(w.batch.only_there);
            }
        }
        out
    }

    fn waiting_items(&self) -> Result<Vec<Item>, DataError> {
        let mut view = self.view();
        // 几个都行时算在名字排在最前的那个名下。
        view.sort_by(|a, b| a.name.cmp(&b.name));
        let away = view.iter().filter(|l| !l.available());
        let absent: Vec<LocationId> = away.map(|l| l.id).collect();
        if absent.is_empty() || self.recovery_hold()?.is_some() {
            return Ok(Vec::new());
        }
        // 刚核对过、还没写回的也要看得到。
        self.flush_verified();
        let (candidates, shapes, mut short) = self.waiting_candidates(&view, &absent)?;
        let mut policies: Vec<Policy> = Vec::new();
        let mut policy_of: HashMap<BlobId, usize> = HashMap::new();
        let rooms = RoomViews::new(&view);
        // 很多 object 的策略和副本分布相同：同样的只算一次。
        type Known = (Rc<Vec<Going>>, Option<Rc<Outcome>>);
        let mut known: HashMap<(usize, usize, Vec<bool>), Known> = HashMap::new();
        let mut items = Vec::new();
        for c in candidates {
            let k = match policy_of.get(&c.blob) {
                Some(k) => *k,
                None => {
                    let p = self.policy.policy_of(c.blob)?;
                    let k = policies.iter().position(|q| *q == p).unwrap_or_else(|| {
                        policies.push(p);
                        policies.len() - 1
                    });
                    policy_of.insert(c.blob, k);
                    k
                }
            };
            let (now, waiting) = known
                .entry((k, c.shape, rooms.fits(c.size)))
                .or_insert_with(|| {
                    let sized = needing_room(&view, c.size, |_| 0);
                    let (replicas, evictable) = &shapes[c.shape];
                    let (now, waiting) =
                        outcome(&policies[k], &sized, &absent, replicas, evictable);
                    (Rc::new(now), waiting.map(Rc::new))
                })
                .clone();
            let ready = waiting.iter().flat_map(|o| &o.drops);
            // 现在就能删的、到期了在等的，都先算进要腾的空间里。
            for d in now.iter().chain(ready).filter(|d| !d.for_space) {
                if let Some(s) = short.get_mut(&d.at) {
                    *s = s.saturating_sub(c.size);
                }
            }
            if let Some(outcome) = waiting {
                items.push(Item {
                    object: c.object,
                    blob: c.blob,
                    size: c.size,
                    drops: outcome
                        .drops
                        .iter()
                        .filter(|d| !d.for_space)
                        .copied()
                        .collect(),
                    outcome,
                    expires: c.expires,
                });
            }
        }
        // 为腾空间的：到期早的先，够了为止。
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by_key(|i| (items[*i].expires, items[*i].object));
        for i in order {
            let item = &mut items[i];
            for d in item.outcome.drops.iter().filter(|d| d.for_space) {
                if let Some(s) = short.get_mut(&d.at).filter(|s| **s > 0) {
                    *s = s.saturating_sub(item.size);
                    item.drops.push(*d);
                }
            }
        }
        items.retain(|i| !i.drops.is_empty());
        Ok(items)
    }

    /// 副本里有读不到、最近没有核对过的 object，和它们的副本分布；触到保留空间的存储位置各还要腾多少。
    #[allow(clippy::type_complexity)]
    fn waiting_candidates(
        &self,
        view: &[LocationInfo],
        absent: &[LocationId],
    ) -> Result<
        (
            Vec<Candidate>,
            Vec<(ObjectReplicas, Vec<Evictable>)>,
            BTreeMap<LocationId, u64>,
        ),
        DataError,
    > {
        let now = self.now_ms();
        let merging: HashMap<LocationId, _> = (view.iter())
            .map(|l| (l.id, self.merge_outlook(l)))
            .collect();
        self.meta.read(|c| {
            let mut short = BTreeMap::new();
            for l in view.iter().filter(|l| l.available()) {
                if let Some(s) = short_of_space(c, l, &merging[&l.id])? {
                    short.insert(l.id, s);
                }
            }
            let recent = Recent::at(c, now)?;
            let mut out = Vec::new();
            let mut shapes = Vec::new();
            let mut numbers: HashMap<(ObjectReplicas, Vec<Evictable>), usize> = HashMap::new();
            let mut owner = c.prepare("SELECT blob_id FROM slice WHERE object_id=?1 LIMIT 1")?;
            let mut objects =
                c.prepare("SELECT object_id, stored_size FROM object ORDER BY +object_id")?;
            let mut objects = objects.query([])?;
            let mut replicas =
                ReplicaStream::open(c)?.judging(recent, absent.iter().copied().collect());
            let mut replicas = replicas.start()?;
            while let Some(row) = objects.next()? {
                let object = ObjectId(id_at(row, 0)?);
                let of = replicas.of(object)?;
                let unsure = |r: &super::Replica| !r.recent && absent.contains(&r.loc);
                if of.counted.len() < 2 || !of.counted.iter().any(unsure) {
                    continue;
                }
                let blob = owner
                    .query([object.0.as_slice()])?
                    .next()?
                    .map(|r| id_at(r, 0))
                    .transpose()?;
                let Some(blob) = blob else { continue };
                let drained = |at| {
                    view.iter()
                        .any(|l| l.id == at && l.desired == DesiredState::Drained)
                };
                // 按淘汰的先后：排空中的、备用副本、到期早的；为腾空间的在最后。
                let mut evictable: Vec<_> = of
                    .counted
                    .iter()
                    .zip(replicas.expires())
                    .filter_map(|(r, expire)| {
                        let expire = (*expire)?;
                        let due = expire <= now as i64 || drained(r.loc);
                        (due || short.contains_key(&r.loc)).then_some((
                            !due,
                            !drained(r.loc),
                            !r.fallback,
                            expire,
                            r.loc,
                        ))
                    })
                    .collect();
                evictable.sort();
                let expires = evictable.iter().filter(|e| e.0).map(|e| e.3).min();
                let evictable: Vec<Evictable> = evictable
                    .into_iter()
                    .map(|(for_space, _, _, _, at)| Evictable { at, for_space })
                    .collect();
                let shape = *numbers.entry((of, evictable)).or_insert_with_key(|key| {
                    shapes.push(key.clone());
                    shapes.len() - 1
                });
                out.push(Candidate {
                    object,
                    blob: BlobId(blob),
                    size: row.get::<_, i64>(1)?.max(0) as u64,
                    shape,
                    expires: expires.unwrap_or(0),
                });
            }
            Ok((out, shapes, short))
        })
    }

    /// 不等 `what.location` 上线，把用户看过的那一批（只等它的）删掉：它上面的副本不经核对就算数，在线
    /// 的照样先读，读出有问题的不删。那一批和用户看到的不一样时什么都不做，返回 [`CHANGED`]。每处理
    /// 一个 object 之前调用 `progress(已处理的个数, 总数)`，它返回假就取消，已经删的不撤回。
    pub fn delete_waiting_with(
        &self,
        what: &DeleteWaiting,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<DroppedReport, DataError> {
        crate::recovery::refuse_while_held(&self.meta)?;
        let mut items = self.waiting_items()?;
        items.retain(|i| i.outcome.needs == [what.location]);
        let batch = self.sum_up(&items).at.remove(&what.location);
        let batch = batch.unwrap_or_default().batch;
        if batch.confirm(what.cache, what.surplus) != what.confirm {
            return Err(DataError::NotNow(CHANGED.into()));
        }
        for i in &mut items {
            i.drops.retain(|d| match d.kind {
                WaitKind::Cache => what.cache,
                WaitKind::Surplus => what.surplus,
            });
        }
        items.retain(|i| !i.drops.is_empty());
        let mut report = DroppedReport::default();
        let total = items.len();
        for (done, item) in items.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            self.delete_waiting_of(&item, what.location, &mut report)?;
        }
        Ok(report)
    }

    fn delete_waiting_of(
        &self,
        item: &Item,
        trusted: LocationId,
        report: &mut DroppedReport,
    ) -> Result<(), DataError> {
        let Some(mut of) = self.confirming(item.object)? else {
            return Ok(());
        };
        of.trust = Some(trusted);
        let of: &mut Confirming = &mut of;
        let policy = of.policy.clone();
        let min = policy.min_copies.clone();
        for d in &item.drops {
            let view = self.room_for(&self.view(), item.size, super::Purpose::Write);
            let gone = match d.kind {
                WaitKind::Cache => {
                    let for_space = d.for_space && short_at(&view, d.at);
                    let until = if for_space || drained_in(&view, d.at) {
                        i64::MAX
                    } else {
                        ts(self.clock.now())
                    };
                    self.evict_one(of, d.at, &view, until, false)? == Evicted::Yes
                }
                WaitKind::Surplus => {
                    let planned = online(&view, &[trusted]);
                    let replicas = self.replicas_with_recent(item.object, of.began)?;
                    let plan = plan_avoiding(
                        &policy,
                        &planned,
                        &replicas.durable(),
                        &replicas.quarantined,
                    );
                    let due = plan.add.is_empty()
                        && plan.surplus.contains(&d.at)
                        && replicas.fate(&plan, &min, &planned, d.at) == Fate::Remove;
                    due && matches!(
                        self.remove_surplus(of, d.at, &plan, &min, &planned, &view)?,
                        Removal::Done(Fate::Remove)
                    )
                }
            };
            match (gone, d.kind) {
                (true, WaitKind::Cache) => add(&mut report.cache, item.size),
                (true, WaitKind::Surplus) => add(&mut report.surplus, item.size),
                (false, _) => report.kept += 1,
            }
        }
        Ok(())
    }
}

/// [`Batch::only_there`] 的三种勾法。
const KINDS: [&[WaitKind]; 3] = [
    &[WaitKind::Cache],
    &[WaitKind::Surplus],
    &[WaitKind::Cache, WaitKind::Surplus],
];

impl Item {
    /// 一份要删的副本在摘要里的记号：在哪里、哪一类。
    fn tag(&self, d: &Going) -> u128 {
        u128::from_le_bytes(d.at.0).rotate_left(1) ^ (d.kind as u128 + 1)
    }

    /// 删掉 `kinds` 这几类之后，算数的副本是不是只剩 `loc` 上的。没有这几类要删的不算。
    fn only_left_at(&self, loc: LocationId, kinds: &[WaitKind]) -> bool {
        let gone = |l: &LocationId| {
            let mut drops = self.drops.iter();
            drops.any(|d| d.at == *l && kinds.contains(&d.kind))
        };
        let counted = &self.outcome.counted;
        counted.iter().any(gone) && counted.iter().all(|l| *l == loc || gone(l))
    }
}
