//! 一次调和会对一个 object 做什么：移除哪些副本、往备用存储位置放哪几份。
//!
//! 这里只有判断，不读写存储位置，也不看是哪个数据层：策略、存储位置视图、副本都由调用方给，可以是
//! 现在的，也可以是假设的（设置改了、某个存储位置改了状态之后的）。调和器和各种预览用同一套
//! 判断，预览因此说得出调和真会移除哪些副本。要读存储位置才知道的条件（复制是否成功等）
//! 由调和器在这些判断之后另外核对，只会让移除更少。

use std::collections::{BTreeMap, BTreeSet};

use super::{ObjectReplicas, Replica};
use crate::placement::{
    DesiredState, LocationInfo, MinCopies, Plan, Policy, Selector, fallback_targets, needing_room,
    plan_avoiding,
};
use crate::storage::LocationId;

/// 一份多余的副本这次调和怎么处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fate {
    /// 移除。
    Remove,
    /// 去掉它剩下的不够保底份数：转成缓存副本留着。
    Protect,
    /// 先不移除：剩下的副本现在确认不了完好（所在的存储位置读不到、最近又没有核对过），要等
    /// 它们上线。
    Wait,
    /// 不动：现在不能移除，或者排空中的存储位置上这份还没有副本接下它的角色。
    Keep,
}

impl ObjectReplicas {
    /// 持久副本所在的存储位置：规划只看它们。
    pub(crate) fn durable(&self) -> Vec<LocationId> {
        self.counted
            .iter()
            .filter(|r| !r.cache)
            .map(|r| r.loc)
            .collect()
    }

    /// 有没有算数的副本在 `loc` 上。
    fn has(&self, loc: LocationId) -> bool {
        self.counted.iter().any(|r| r.loc == loc)
    }

    /// 去掉 `loc` 上那份之后，剩下的副本按计数键算是几份；`fallback` 为假时不含备用副本。
    /// 持久副本和缓存副本都算，不看所在的存储位置现在是否读得到。暂缓修复的和确认丢失的
    /// 不算：检查发现它们有问题，不能靠它们让别的副本被删。只数 `sure` 说算的。
    fn count_without(
        &self,
        min: &MinCopies,
        view: &[LocationInfo],
        loc: LocationId,
        fallback: bool,
        sure: impl Fn(&Replica) -> bool,
    ) -> usize {
        let counts = |r: &&Replica| r.loc != loc && !r.held && (fallback || !r.fallback) && sure(r);
        let left = self.counted.iter().filter(counts);
        min.count(view, left.map(|r| r.loc))
    }

    /// 去掉 `loc` 上那份之后，剩下的副本够不够保底份数（至少一份）。淘汰缓存副本、移除多余的副本
    /// 之前，在删副本记录的同一个事务里读出副本再问它：不够就不能删。`view` 是所有存储位置
    /// （用来按计数键分组），不只是已接入的。
    ///
    /// `loc` 正在排空、而这次排空不用备用存储位置时，备用副本不算：这里的副本不能靠备用存储
    /// 位置上的副本凑够保底份数而去掉，要别处有了才去掉。
    pub(crate) fn min_copies_kept_without(
        &self,
        min: &MinCopies,
        view: &[LocationInfo],
        loc: LocationId,
    ) -> bool {
        self.kept_by(min, view, loc, |_| true)
    }

    /// 同 [`Self::min_copies_kept_without`]，剩下的副本只数 `sure` 说算的（例如确认完好的）。
    pub(crate) fn kept_by(
        &self,
        min: &MinCopies,
        view: &[LocationInfo],
        loc: LocationId,
        sure: impl Fn(&Replica) -> bool,
    ) -> bool {
        let fallback = fallback_counts(view, loc);
        self.count_without(min, view, loc, fallback, sure) >= min.required()
    }

    /// 去掉 `loc` 上那份之前，剩下的副本有没有可能确认够保底份数：最近核对过的，和现在读得到的
    /// （假定读出来都好）。不可能时不用去读，等读不到的上线。
    pub(crate) fn confirmable_without(
        &self,
        min: &MinCopies,
        view: &[LocationInfo],
        loc: LocationId,
    ) -> bool {
        let read = |id| view.iter().any(|l| l.id == id && l.available());
        self.kept_by(min, view, loc, |r| r.recent || read(r.loc))
    }

    /// 这次调和怎么处理 `loc` 上多余的那份。`plan` 是按这些副本（和规划里已经复制好的）做的
    /// 规划，`self` 是现在的副本。
    ///
    /// 分到的副本有读不到的、有暂缓修复的副本（规划把它当成好副本，可能留下它、删掉好的）时
    /// 都不动。要求满足了才移除，受保底份数保护。没有满足时只有一种例外：它在排空中的
    /// 存储位置上，这次排空可以用备用存储位置，而且去掉它之后保底份数靠备用副本才够。
    ///
    /// 可以移除、只是要等存储位置上线的（分到的副本读不到，或者剩下的确认不够保底份数）是
    /// [`Fate::Wait`]。[`Fate::Remove`] 的也要先读出剩下的副本确认完好才真的移除，见 `confirm` 模块。
    pub(crate) fn fate(
        &self,
        plan: &Plan,
        min: &MinCopies,
        view: &[LocationInfo],
        loc: LocationId,
    ) -> Fate {
        if self.any_held {
            return Fate::Keep;
        }
        let kept = || self.min_copies_kept_without(min, view, loc);
        if plan.unavailable() > 0 {
            return if plan.full() && kept() {
                Fate::Wait
            } else {
                Fate::Keep
            };
        }
        let remove = || {
            if self.confirmable_without(min, view, loc) {
                Fate::Remove
            } else {
                Fate::Wait
            }
        };
        if plan.full() {
            return if kept() { remove() } else { Fate::Protect };
        }
        let replaced = view
            .iter()
            .any(|l| l.id == loc && leaving(l))
            .then(|| [true, false].map(|f| self.count_without(min, view, loc, f, |_| true)))
            .is_some_and(|[with, without]| with >= min.required() && without < min.required());
        if replaced { remove() } else { Fate::Keep }
    }

    /// 规划里的复制都做完之后，这次调和对各份多余副本的处理，不动的不列。一份一份地看：前一份
    /// 去掉了，后一份的保底份数就少算一份。
    pub(crate) fn removals(
        &self,
        plan: &Plan,
        min: &MinCopies,
        view: &[LocationInfo],
    ) -> Vec<(LocationId, Fate)> {
        let mut left = self.clone();
        let mut out = Vec::new();
        for &loc in &plan.surplus {
            let fate = left.fate(plan, min, view, loc);
            match fate {
                Fate::Remove => left.counted.retain(|r| r.loc != loc),
                Fate::Protect => {
                    for r in left.counted.iter_mut().filter(|r| r.loc == loc) {
                        r.cache = true;
                    }
                }
                Fate::Wait => {}
                Fate::Keep => continue,
            }
            out.push((loc, fate));
        }
        out
    }

    /// 副本少于保底份数时往哪几个备用存储位置各放一份，能放几份放几份。
    ///
    /// 可以用备用存储位置的、排空中的存储位置上的副本要搬走，不算：缓存副本会被淘汰，持久
    /// 副本在 `settled`（这一轮能移除副本）时会被移除（预期位置放不下它时，正是因为备用副本
    /// 接下了它才移除）；不能移除时它照旧算，等能移除的那一轮再复制，免得复制出的备用副本因为
    /// 它还在又被淘汰。不用备用存储位置的排空中的存储位置上的副本照旧算：它们要别处放得下
    /// 才搬走。所在存储位置离线的照旧算。
    pub(crate) fn fallback_picks(
        &self,
        selector: &Selector,
        min: &MinCopies,
        view: &[LocationInfo],
        settled: bool,
    ) -> Vec<LocationId> {
        let moving =
            |r: &Replica| (r.cache || settled) && view.iter().any(|l| l.id == r.loc && leaving(l));
        let staying: Vec<LocationId> = self
            .counted
            .iter()
            .filter(|r| !moving(r))
            .map(|r| r.loc)
            .collect();
        if min.count(view, staying.iter().copied()) >= min.required() {
            return Vec::new();
        }
        // 已经有副本的（包括要搬走的）、有被隔离的副本的不放。
        let exclude: BTreeSet<LocationId> = self
            .quarantined
            .iter()
            .copied()
            .chain(self.counted.iter().map(|r| r.loc))
            .collect();
        fallback_targets(selector, min, view, &staying, &exclude, min.required())
    }
}

/// 现在调和一个 object，会做什么。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Forecast {
    /// 往哪些存储位置复制（包括备用存储位置），不含把已有的缓存副本直接转成持久副本的。
    pub copy: Vec<LocationId>,
    /// 从哪些存储位置移除。
    pub remove: Vec<LocationId>,
    /// 哪些存储位置上的要等别的存储位置上线、确认剩下的副本完好之后才移除。
    pub wait: Vec<LocationId>,
    /// 做完之后留下的副本在哪里：持久副本、备用副本，和这次为保底份数转成缓存副本留下的。
    /// 别的缓存副本会过期，不算。
    pub remain: BTreeSet<LocationId>,
    /// 做完之后的副本记录：复制成的加上了，移除的去掉了，为保底份数转成缓存副本的转了。
    pub after: ObjectReplicas,
}

/// 预测现在调和这个 object 会做什么，不改变任何状态。
///
/// 策略、备用存储位置（`fallback`）和存储位置视图（`view`，用 [`RoomViews`] 按这个 object 的大小给出）
/// 都可以是假设的。`on_hold` 是恢复保护期间，不移除任何副本。假定读写存储位置都成功；
/// 一份读得到的副本都没有时复制不成，随之也不移除。正在后台写的副本不知道，当作没有。
pub(crate) fn forecast(
    policy: &Policy,
    fallback: Option<&Selector>,
    view: &[LocationInfo],
    replicas: &ObjectReplicas,
    on_hold: bool,
) -> Forecast {
    let min = &policy.min_copies;
    let plan = plan_avoiding(policy, view, &replicas.durable(), &replicas.quarantined);
    let readable = replicas
        .counted
        .iter()
        .any(|r| view.iter().any(|l| l.id == r.loc && l.available()));
    let mut out = Forecast::default();
    let mut after = replicas.clone();
    let mut place = |after: &mut ObjectReplicas, loc: LocationId, fallback: bool| {
        out.copy.push(loc);
        if readable {
            after.counted.push(Replica {
                loc,
                cache: fallback,
                fallback,
                held: false,
                recent: false,
                key: crate::keys::KeyId::PLAIN,
            });
        }
    };
    for &loc in &plan.add {
        match after.counted.iter_mut().find(|r| r.loc == loc) {
            Some(r) => (r.cache, r.fallback) = (false, false),
            None => place(&mut after, loc, false),
        }
    }
    if let Some(selector) = fallback {
        let settled = plan.unavailable() == 0 && plan.add.iter().all(|l| after.has(*l));
        for loc in after.fallback_picks(selector, min, view, settled) {
            place(&mut after, loc, true);
        }
    }
    let all_copied = out.copy.iter().all(|l| after.has(*l));
    let mut protected = BTreeSet::new();
    if all_copied && !on_hold {
        for (loc, fate) in after.removals(&plan, min, view) {
            match fate {
                Fate::Remove => out.remove.push(loc),
                Fate::Wait => out.wait.push(loc),
                Fate::Protect => _ = protected.insert(loc),
                Fate::Keep => {}
            }
        }
    }
    after.counted.retain(|r| !out.remove.contains(&r.loc));
    out.remain = after
        .counted
        .iter()
        .filter(|r| !r.cache || r.fallback)
        .map(|r| r.loc)
        .collect();
    for r in &mut after.counted {
        r.cache |= protected.contains(&r.loc);
    }
    out.after = after;
    out
}

/// 放不同大小的 object 时用的存储位置视图（见 [`needing_room`]）：放下之后会低于保留空间的
/// 存储位置算没有空间。各存储位置放不放得下都一样的大小共用一份。
pub(crate) struct RoomViews<'a> {
    base: &'a [LocationInfo],
    made: BTreeMap<Vec<bool>, Vec<LocationInfo>>,
}

impl<'a> RoomViews<'a> {
    pub(crate) fn new(base: &'a [LocationInfo]) -> Self {
        Self {
            base,
            made: BTreeMap::new(),
        }
    }

    /// 各存储位置放不放得下这么大的 object。
    pub(crate) fn fits(&self, size: u64) -> Vec<bool> {
        let least = |l: &LocationInfo| l.reserve.saturating_add(size.saturating_sub(1));
        self.base
            .iter()
            .map(|l| l.free.is_none_or(|f| f > least(l)))
            .collect()
    }

    /// 有没有还没触到保留空间、但放不下这么大的 object 的存储位置。
    pub(crate) fn tight(&self, size: u64) -> bool {
        self.fits(size) != self.fits(0)
    }

    pub(crate) fn get(&mut self, size: u64) -> &[LocationInfo] {
        self.made
            .entry(self.fits(size))
            .or_insert_with(|| needing_room(self.base, size, |_| 0))
    }
}

/// 看能不能去掉 `loc` 上的那份时，剩下的里面备用副本算不算（见
/// [`ObjectReplicas::min_copies_kept_without`]）。
pub(super) fn fallback_counts(view: &[LocationInfo], loc: LocationId) -> bool {
    !view
        .iter()
        .any(|l| l.id == loc && l.drains_without_fallback())
}

/// 正在排空，而且可以用备用存储位置：这里的副本要搬走。
fn leaving(l: &LocationInfo) -> bool {
    l.desired == DesiredState::Drained && l.drain_fallback
}
