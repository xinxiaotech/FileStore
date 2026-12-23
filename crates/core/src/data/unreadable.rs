//! 为确认读过、没有读出好的内容（丢失、损坏、读出错）的副本。
//!
//! 删副本前的核对（见 `confirm` 模块）读到这样的副本，这份就先不删。淘汰每分钟来一次，不记着的话，每次
//! 都要把同一份坏的再读一遍，永远读不完。所以记下来，一天之内不再为确认去读它，当作现在读不到。副本
//! 记录、策略、副本所在的存储位置上线，有一样变了就不算数了，马上再试。只记在内存里：重启之后也再试。
//! 用户做的检查、照常修复照样读，读出来是好的就忘掉。
//!
//! 因此没有删的既不是在等哪个存储位置上线，也没有确认，要让用户看到：[`DataLayer::unconfirmed`]。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use super::confirm::Confirming;
use super::{DataError, DataLayer, ObjectReplicas, replicas_of};
use crate::clock::Timestamp;
use crate::placement::Policy;
use crate::storage::{LocationId, ObjectId};

/// 多久之后再试。
const RETRY_AFTER: Duration = Duration::from_secs(24 * 3600);
/// 最多记这么多个 object（每个约 100 字节）。
const MAX: usize = if cfg!(test) { 20 } else { 100_000 };
/// 记满之后，隔这么久看一遍有没有已经不算数的可以去掉。
const PRUNE_EVERY: Duration = Duration::from_secs(600);

struct Tried {
    /// 最近一次读的时间。
    at: Timestamp,
    /// 那时的副本记录、策略、各存储位置上线过几次（见 [`depends_on`]）。
    on: u64,
    bad: Vec<LocationId>,
    /// 因此没有删成时，object 的大小。
    blocked: Option<u64>,
}

impl Tried {
    fn stale(&self, now: Timestamp) -> bool {
        // 时钟往回走过的也算过期：最多多读一次。
        self.at > now || self.at.plus(RETRY_AFTER) <= now
    }
}

#[derive(Default)]
pub(crate) struct Unreadable {
    of: HashMap<ObjectId, Tried>,
    /// 记满之后又读到问题的存储位置：腾出地方之前，不为确认去读那里的任何副本。
    too_many: BTreeSet<LocationId>,
    pruned: Option<Timestamp>,
    /// 各存储位置现在读不读得到、上线过几次。
    seen: BTreeMap<LocationId, (bool, u64)>,
}

impl Unreadable {
    /// 接入了一个存储位置：可能换了盘、修好了。
    pub(super) fn came_online(&mut self, loc: LocationId) {
        self.seen.entry(loc).or_default().1 += 1;
        self.too_many.remove(&loc);
    }

    /// `loc` 上那份从设备上读出来是好的。返回原来记着它没有。
    pub(super) fn forget(&mut self, object: ObjectId, loc: LocationId) -> bool {
        let Some(t) = self.of.get_mut(&object) else {
            return false;
        };
        let before = t.bad.len();
        t.bad.retain(|l| *l != loc);
        let known = t.bad.len() < before;
        if t.bad.is_empty() {
            self.of.remove(&object);
        }
        known
    }

    /// 因为有副本读不出来，这个 object 有一份没有删成。
    pub(super) fn block(&mut self, object: ObjectId, size: u64) {
        if let Some(t) = self.of.get_mut(&object) {
            t.blocked = Some(size);
        }
    }

    /// 各存储位置一共上线过几次。
    pub(super) fn times_all_online(&self) -> u64 {
        self.seen.values().map(|s| s.1).sum()
    }

    fn times_online(&self, loc: LocationId) -> u64 {
        self.seen.get(&loc).map_or(0, |s| s.1)
    }

    /// 上次读出问题时依据的是什么，变了就该再试。
    fn depends_on(&self, policy: &Policy, replicas: &ObjectReplicas) -> u64 {
        let mut h = DefaultHasher::new();
        for r in &replicas.counted {
            (r.loc, r.cache, r.fallback, r.held).hash(&mut h);
            self.times_online(r.loc).hash(&mut h);
        }
        (&replicas.quarantined, replicas.any_held).hash(&mut h);
        let asked = (&policy.expected_placement, &policy.min_copies);
        format!("{asked:?}").hash(&mut h);
        h.finish()
    }
}

/// 多余或到期、但别的副本读不出来，因而留着的 object。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unconfirmed {
    pub objects: usize,
    /// 这些 object 的大小之和（各算一份）。
    pub bytes: u64,
    /// 读不出来的副本在哪里，各几份。
    pub at: BTreeMap<LocationId, usize>,
    /// 读不出来的太多、记不下了的存储位置：那里的副本暂时都不读来确认。
    pub too_many: BTreeSet<LocationId>,
}

impl DataLayer {
    /// 看一眼哪些存储位置刚上线。每一轮调和、淘汰开始时，和用到记下的之前都看。
    pub(super) fn notice_online(&self) {
        let view = self.view();
        let mut u = self.unreadable.lock().unwrap();
        for l in &view {
            let was = u.seen.get(&l.id).map(|s| s.0);
            if l.available() && was == Some(false) {
                u.came_online(l.id);
            }
            u.seen.entry(l.id).or_default().0 = l.available();
        }
    }

    /// 这个 object 的哪几份不久前为确认读过、没有读出好的内容，现在不用再读。
    pub(super) fn known_unreadable(
        &self,
        of: &Confirming,
        replicas: &ObjectReplicas,
    ) -> BTreeSet<LocationId> {
        {
            let u = self.unreadable.lock().unwrap();
            if u.too_many.is_empty() && !u.of.contains_key(&of.object) {
                return BTreeSet::new();
            }
        }
        self.notice_online();
        let mut u = self.unreadable.lock().unwrap();
        // 记不下了的存储位置：最近核对过的照样算，只是不去读。
        let unread = replicas.counted.iter().filter(|r| !r.recent);
        let mut out: BTreeSet<LocationId> = unread
            .map(|r| r.loc)
            .filter(|l| u.too_many.contains(l))
            .collect();
        let on = u.depends_on(&of.policy, replicas);
        if let Some(t) = u.of.get(&of.object) {
            if t.on == on && !t.stale(self.clock.now()) {
                out.extend(&t.bad);
            } else {
                u.of.remove(&of.object);
            }
        }
        out
    }

    /// 为确认读了 `loc` 上那份，没有读出好的内容：记下来。
    pub(super) fn remember_unreadable(
        &self,
        of: &Confirming,
        loc: LocationId,
    ) -> Result<(), DataError> {
        self.notice_online();
        let replicas = self.meta.with(|c| replicas_of(c, of.object))?;
        let now = self.clock.now();
        let mut u = self.unreadable.lock().unwrap();
        let on = u.depends_on(&of.policy, &replicas);
        let full = u.of.len() >= MAX;
        match u.of.get_mut(&of.object) {
            Some(t) if t.on == on => {
                t.at = now;
                if !t.bad.contains(&loc) {
                    t.bad.push(loc);
                }
            }
            None if full => {
                u.too_many.insert(loc);
            }
            _ => {
                let new = Tried {
                    at: now,
                    on,
                    bad: vec![loc],
                    blocked: None,
                };
                u.of.insert(of.object, new);
            }
        }
        Ok(())
    }

    /// 记满时，隔一阵子去掉已经不算数的。
    pub(super) fn make_room_for_unreadable(&self) -> Result<(), DataError> {
        let now = self.clock.now();
        {
            let u = self.unreadable.lock().unwrap();
            let lately = |t: Timestamp| t <= now && t.plus(PRUNE_EVERY) > now;
            if u.too_many.is_empty() || u.pruned.is_some_and(lately) {
                return Ok(());
            }
        }
        self.unconfirmed().map(|_| ())
    }

    /// 因为别的副本读不出来而留着的 object，只算到现在还是这样的；已经不算数的顺便去掉。只知道这个进程里
    /// 试过的。
    pub fn unconfirmed(&self) -> Result<Unconfirmed, DataError> {
        self.notice_online();
        let now = self.clock.now();
        let known: Vec<(ObjectId, u64)> = {
            let u = self.unreadable.lock().unwrap();
            u.of.iter().map(|(o, t)| (*o, t.on)).collect()
        };
        // 看过的：那时依据的是什么，还算不算数。
        let mut judged: HashMap<ObjectId, (u64, bool)> = HashMap::new();
        for (object, on) in known {
            let valid = match self.object_info(object)? {
                Some(info) => {
                    let policy = self.policy.policy_of(info.blob)?;
                    let replicas = self.meta.with(|c| replicas_of(c, object))?;
                    let u = self.unreadable.lock().unwrap();
                    u.depends_on(&policy, &replicas) == on
                }
                None => false,
            };
            judged.insert(object, (on, valid));
        }
        let mut u = self.unreadable.lock().unwrap();
        // 看的时候新记下的留着。
        u.of.retain(|o, t| match judged.get(o) {
            Some((on, valid)) if *on == t.on => *valid && !t.stale(now),
            _ => true,
        });
        u.pruned = Some(now);
        if u.of.len() < MAX && !u.too_many.is_empty() {
            // 那里的副本又可以读来确认了。
            u.too_many.clear();
            self.backlog.lock().unwrap().reset();
        }
        let mut out = Unconfirmed {
            too_many: u.too_many.clone(),
            ..Default::default()
        };
        for t in u.of.values() {
            let Some(size) = t.blocked else { continue };
            out.objects += 1;
            out.bytes += size;
            for l in &t.bad {
                *out.at.entry(*l).or_default() += 1;
            }
        }
        Ok(out)
    }
}
