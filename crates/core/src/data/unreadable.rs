//! 为确认读过、没有读出好的内容（丢失、损坏、读出错）的副本。
//!
//! 删副本前的核对（见 `confirm` 模块）读到这样的副本，这份就先不删。淘汰每分钟来一次，不记着的话，每次
//! 都要把同一份坏的再读一遍，永远读不完。所以记下来，一段时间里不再为确认去读它，当作现在读不到：读
//! 出错的（超时、盘上那一块坏了、没有权限）可能是一时的，一小时；丢了、内容坏了的不会自己好，一天。
//! 每份副本各记各的时间。副本记录、策略、副本所在的存储位置上线，有一样变了就不算数了，马上再试。只
//! 记在内存里：重启之后也再试。用户做的检查、照常修复照样读，读出来是好的就忘掉。
//!
//! 因此没有删的既不是在等哪个存储位置上线，也没有确认，要让用户看到：[`DataLayer::unconfirmed`]。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use super::confirm::Confirming;
use super::verify::ReplicaCheck;
use super::{DataError, DataLayer, ObjectReplicas, replicas_of};
use crate::clock::Timestamp;
use crate::placement::Policy;
use crate::storage::{LocationId, ObjectId};

/// 读出错的多久之后再试。
const RETRY_ERROR: Duration = Duration::from_secs(3600);
/// 丢失、损坏的多久之后再试。
const RETRY_BROKEN: Duration = Duration::from_secs(24 * 3600);
/// 该再试了、还没轮到的，再给用户看这么久：调和每隔几分钟才来一次，免得说着说着没了又有。
const SHOWN_LONGER: Duration = Duration::from_secs(600);
/// 最多记这么多个 object（每个约 100 字节）。
const MAX: usize = if cfg!(test) { 20 } else { 100_000 };
/// 记满之后，隔这么久看一遍有没有已经不算数的可以去掉。
const PRUNE_EVERY: Duration = Duration::from_secs(600);

/// 读不出来的一份。
struct Bad {
    loc: LocationId,
    /// 最近一次读的时间。
    at: Timestamp,
    /// 读出错，说不定是一时的；假的是丢失、损坏。
    passing: bool,
}

impl Bad {
    /// 读过之后又过了该再试的时间加上 `more`。
    fn stale(&self, now: Timestamp, more: Duration) -> bool {
        let wait = if self.passing {
            RETRY_ERROR
        } else {
            RETRY_BROKEN
        };
        // 时钟往回走过的也算过期：最多多读一次。
        self.at > now || self.at.plus(wait + more) <= now
    }
}

struct Tried {
    /// 读的时候的副本记录、策略、各存储位置上线过几次（见 [`Unreadable::depends_on`]）。
    on: u64,
    bad: Vec<Bad>,
    /// 因此没有删成时，object 的大小。
    blocked: Option<u64>,
}

/// 现在不用再读的几份。
#[derive(Default)]
pub(super) struct KnownBad {
    pub at: BTreeSet<LocationId>,
    /// 其中有读出错的：不用多久就再试。
    pub passing: bool,
}

#[derive(Default)]
pub(crate) struct Unreadable {
    of: HashMap<ObjectId, Tried>,
    /// 记满之后又读到问题的存储位置：腾出地方之前，不为确认去读那里的任何副本。
    too_many: BTreeSet<LocationId>,
    pruned: Option<Timestamp>,
    /// 各存储位置现在读不读得到、上线过几次。
    seen: BTreeMap<LocationId, (bool, u64)>,
    /// 各存储位置最近一次接入、上线是什么时候。
    since: BTreeMap<LocationId, Timestamp>,
}

impl Unreadable {
    /// 接入了一个存储位置：可能换了盘、修好了。
    pub(super) fn came_online(&mut self, loc: LocationId, now: Timestamp) {
        self.since.insert(loc, now);
        self.seen.entry(loc).or_default().1 += 1;
        self.too_many.remove(&loc);
    }

    /// 这个存储位置最近一次接入、上线是什么时候；这次启动时就接入着的没有。
    pub(super) fn online_since(&self, loc: LocationId) -> Option<Timestamp> {
        self.since.get(&loc).copied()
    }

    /// `loc` 上那份从设备上读出来是好的。返回原来记着它没有。
    pub(super) fn forget(&mut self, object: ObjectId, loc: LocationId) -> bool {
        let Some(t) = self.of.get_mut(&object) else {
            return false;
        };
        let before = t.bad.len();
        t.bad.retain(|b| b.loc != loc);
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
        let asked = (&policy.durable_requirement, &policy.min_copies);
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
        let now = self.clock.now();
        let mut u = self.unreadable.lock().unwrap();
        for l in &view {
            let was = u.seen.get(&l.id).map(|s| s.0);
            if l.available() && was == Some(false) {
                u.came_online(l.id, now);
            }
            u.seen.entry(l.id).or_default().0 = l.available();
        }
    }

    /// 这个 object 的哪几份不久前为确认读过、没有读出好的内容，现在不用再读。
    pub(super) fn known_unreadable(&self, of: &Confirming, replicas: &ObjectReplicas) -> KnownBad {
        {
            let u = self.unreadable.lock().unwrap();
            if u.too_many.is_empty() && !u.of.contains_key(&of.object) {
                return KnownBad::default();
            }
        }
        self.notice_online();
        let mut u = self.unreadable.lock().unwrap();
        // 记不下了的存储位置：最近核对过的照样算，只是不去读。
        let unread = replicas.counted.iter().filter(|r| !r.recent);
        let mut out = KnownBad {
            at: unread
                .map(|r| r.loc)
                .filter(|l| u.too_many.contains(l))
                .collect(),
            passing: false,
        };
        let on = u.depends_on(&of.policy, replicas);
        let now = self.clock.now();
        if let Some(t) = u.of.get_mut(&of.object) {
            t.bad
                .retain(|b| t.on == on && !b.stale(now, Duration::ZERO));
            out.at.extend(t.bad.iter().map(|b| b.loc));
            out.passing = t.bad.iter().any(|b| b.passing);
            if t.bad.is_empty() {
                u.of.remove(&of.object);
            }
        }
        out
    }

    /// 为确认读了 `loc` 上那份，没有读出好的内容（`found`）：记下来。
    pub(super) fn remember_unreadable(
        &self,
        of: &Confirming,
        loc: LocationId,
        found: ReplicaCheck,
    ) -> Result<(), DataError> {
        self.notice_online();
        let replicas = self.meta.with(|c| replicas_of(c, of.object))?;
        let new = Bad {
            loc,
            at: self.clock.now(),
            passing: !matches!(found, ReplicaCheck::Missing | ReplicaCheck::Corrupt),
        };
        let mut u = self.unreadable.lock().unwrap();
        let on = u.depends_on(&of.policy, &replicas);
        let full = u.of.len() >= MAX;
        match u.of.get_mut(&of.object) {
            Some(t) if t.on == on => {
                t.bad.retain(|b| b.loc != loc);
                t.bad.push(new);
            }
            None if full => {
                u.too_many.insert(loc);
            }
            _ => {
                let tried = Tried {
                    on,
                    bad: vec![new],
                    blocked: None,
                };
                u.of.insert(of.object, tried);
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
            Some((on, valid)) if *on == t.on => {
                t.bad.retain(|b| *valid && !b.stale(now, SHOWN_LONGER));
                !t.bad.is_empty()
            }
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
            for b in &t.bad {
                *out.at.entry(b.loc).or_default() += 1;
            }
        }
        Ok(out)
    }
}
