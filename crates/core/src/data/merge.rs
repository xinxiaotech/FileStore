//! 合并：腾出删掉了、还占着的空间（见段文件驱动设计）。驱动每次只做一步，什么时候做、做到什么程度、让着
//! 别的读写、和用户说什么，在这里决定。删掉就腾出空间的驱动和这里无关。
//!
//! 除了腾空间，还有一件事靠它：启用加密、或者密钥可能泄露之后，删掉了的旧内容要合并掉才真的不在了。
//! 每个存储位置在元数据库里记着（`location.old_content`）：
//!
//! - `0`：没有这样的旧内容。
//! - `1`：可能有。每次要删这样的文件之前记下，所以不会漏。
//! - `2`：副本都换过了、旧的都删掉了，正在做一遍彻底的合并。期间又有旧的要删就回到 `1`。
//!
//! 只有从 `2` 开始、全部做完、期间没有变过，而且驱动明说没有了（[`ObjectStore::residue`]），才回到 `0`；
//! 中断、重启、重新接入之后从头再做一遍。另外只有从来没有放过东西的存储位置换密钥时直接是 `0`
//! （[`clear_if_never_used`]）。显示用的“还占着多少”不能用来判断：它不算合并不了的。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};

use super::cache::eviction_margin;
use super::{DataError, DataLayer, rewrite};
use crate::keys::{KeyId, write_key};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo};
use crate::reserve::size_text;
use crate::storage::{
    LocationId, MergeBlocked, MergeUrgency, ObjectId, ObjectStore, Residue, Stat, StorageError,
};

/// 每一步最多抄多少：机械硬盘上也只要一两百毫秒，暂停、取消、下线都等得起。
const STEP: u64 = 8 << 20;
/// 有别处在用这个存储位置时，每做一步歇这一步用时的这么多倍；快没有空间时歇得少。
const GIVE_WAY: u32 = 3;
const GIVE_WAY_LOW_SPACE: u32 = 1;
/// 一次最多歇这么久，歇的时候每隔一会儿看一次要不要停。
const LONGEST_WAIT: Duration = Duration::from_secs(2);
const WAIT_POLL: Duration = Duration::from_millis(50);
/// 用户取消之后，和没有别的变化时，过多久自己再试。
const REST: Duration = Duration::from_secs(3600);
/// 出错之后过多久再试。
const RETRY: Duration = Duration::from_secs(300);
/// 抄了一阵却什么也没有腾出来：至少歇 [`RETRY`]，再来一次就加倍，最多这么久。
const LONGEST_RETRY: Duration = Duration::from_secs(24 * 3600);
/// 连着这么多步什么也没有做成，就不再做：驱动说还有，又做不了。
const MAX_IDLE: u32 = 16;
/// 算放不放得下刚才没写成的时，给驱动自己的余量多留的，最多这么多。
const SLACK: u64 = 1 << 20;
/// 没有空间白抄了的，下一次至少要比这次多出这么多倍的 [`STEP`]：越试越多，最多到这里。
const MOST_ROOM: u64 = 1 << 30;

/// 合并哪些。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeAsk {
    /// 到时候该合并的：平时用不着的占到一半，快没有空间时占一成，和要去掉的旧内容。
    Due,
    /// 用户要求的：删掉了的全部腾出来，只这一个存储位置，或者全部。
    Now(Option<LocationId>),
}

/// 合并到什么程度，越急的在前。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum How {
    LowSpace,
    /// 为腾空间淘汰的缓存副本已经够了，但零散地分在各个段文件里：全部腾出来才拿得到。
    Evicted,
    /// 删掉了的全部腾出来。
    All,
    Routine,
}

/// 一个存储位置上合并的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedAt {
    pub name: String,
    pub copied: u64,
    pub freed: u64,
    /// 没有做完的原因。
    pub why: Option<String>,
}

/// 一次合并的统计。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeReport {
    pub at: Vec<MergedAt>,
    pub cancelled: bool,
}

impl How {
    /// 快没有空间了才做的：别的让着它。
    fn urgent(self) -> bool {
        matches!(self, How::LowSpace | How::Evicted)
    }
}

impl MergeReport {
    pub fn freed(&self) -> u64 {
        self.at.iter().map(|a| a.freed).sum()
    }

    /// 给人看的一句话（不含“已取消”）。
    pub fn message(&self) -> String {
        if self.at.is_empty() {
            return "合并：没有要合并的".into();
        }
        let one = |a: &MergedAt| {
            let mut s = format!("{} 腾出 {}", a.name, size_text(a.freed));
            if a.copied > 0 {
                s += &format!("（抄了 {}）", size_text(a.copied));
            }
            if let Some(why) = &a.why {
                s += &format!("，没有做完：{why}");
            }
            s
        };
        let all: Vec<String> = self.at.iter().map(one).collect();
        format!("合并：{}", all.join("；"))
    }
}

/// 后台合并谁在管：常驻进程的维护循环告诉数据层。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Keeper {
    /// 没有常驻进程：不会自己合并。
    #[default]
    Absent,
    Ready,
    /// 用户暂停了合并的任务。
    Paused,
}

/// 问现在谁在管。
type AskKeeper = Arc<dyn Fn() -> Keeper + Send + Sync>;

/// 删掉了、还占着的，现在是哪种情形：什么时候腾出来，为什么现在不腾。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MergeCase {
    /// 没有还占着的。
    #[default]
    Nothing,
    Running,
    /// 做到一半，先做插进来的这一个（正在做的）。`both`：这里也快没有空间了，它有空间了就轮到这里。
    GaveWay {
        to: Option<String>,
        both: bool,
    },
    /// 该合并了，正在做别的这一个。`urgent`：这里快没有空间了，它有空间了就轮到这里。
    Waiting {
        to: String,
        urgent: bool,
    },
    Paused,
    /// 没有常驻进程。
    NoDaemon,
    /// 正在排空，或者还没有启用：不自己合并。
    NotInUse,
    /// 该合并了，后台很快会做。
    Soon,
    /// 平时占到一半才合并。
    UntilHalf,
    /// 快没有空间了，但每个段文件里都占不到一成：只在用户要求时做。
    Scattered,
    /// 要去掉旧内容，先等旧的副本都换完、删掉。
    AfterRewrite,
    /// 用户取消了，过这么久才自己再做。
    Cancelled(Duration),
    /// 没有地方抄，还要先腾出这么多。
    NoRoom(u64),
    /// 上次出错了，过这么久再试；没有时是白抄了一遍，有变化才再试。
    Failed(String, Option<Duration>),
}

impl MergeCase {
    /// 接口里用的名字。
    pub fn name(&self) -> &'static str {
        match self {
            MergeCase::Nothing => "nothing",
            MergeCase::Running => "running",
            MergeCase::GaveWay { .. } => "gave_way",
            MergeCase::Waiting { .. } => "waiting",
            MergeCase::Paused => "paused",
            MergeCase::NoDaemon => "no_daemon",
            MergeCase::NotInUse => "not_in_use",
            MergeCase::Soon => "soon",
            MergeCase::UntilHalf => "until_half",
            MergeCase::Scattered => "scattered",
            MergeCase::AfterRewrite => "after_rewrite",
            MergeCase::Cancelled(_) => "cancelled",
            MergeCase::NoRoom(_) => "no_room",
            MergeCase::Failed(..) => "failed",
        }
    }
}

/// 一个存储位置的合并现在怎样，给人看。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeState {
    pub case: MergeCase,
    /// 这一次已经腾出多少、还能腾出多少。
    pub freed: u64,
    pub remaining: u64,
    /// 合并不了的原因：有读不出来、留着没有动的段文件。
    pub problem: Option<String>,
    /// 可能还有该去掉的旧内容：没有还占着的，也还要完整地合并一遍。
    pub old: bool,
}

impl MergeState {
    /// 删掉了、还占着的什么时候腾出来，现在为什么不腾。命令行、网页、写入失败的错误里都是这一句。
    pub fn text(&self) -> Option<String> {
        let minutes = |d: &Duration| d.as_secs().div_ceil(60).max(1);
        Some(match &self.case {
            MergeCase::Nothing => return None,
            MergeCase::Running => format!("正在合并，已腾出 {}", size_text(self.freed)),
            MergeCase::GaveWay { to: None, .. } => {
                "合并到一半停着，先合并快没有空间的存储位置，之后接着做".into()
            }
            MergeCase::GaveWay {
                to: Some(to),
                both: false,
            } => format!(
                "合并到一半停着，先合并存储位置 {to}（它快没有空间时插了队），之后接着做"
            ),
            MergeCase::GaveWay {
                to: Some(to),
                both: true,
            } => format!(
                "合并到一半停着：这里和存储位置 {to} 都快没有空间，轮流合并，它有空间了就接着做这里"
            ),
            MergeCase::Waiting { to, urgent: true } => {
                format!("该合并了，正在合并存储位置 {to}，它有空间了就轮到这里")
            }
            MergeCase::Waiting { to, urgent: false } => {
                format!("该合并了，等存储位置 {to} 合并完就做")
            }
            MergeCase::Paused => "合并的任务暂停着，继续之后才腾出来".into(),
            MergeCase::NoDaemon => {
                "没有 serve 或 mount 在运行，不会自己合并；想腾出来可以要求现在就合并".into()
            }
            MergeCase::NotInUse => {
                "正在排空或者没有启用，不自己合并；想腾出来可以要求现在就合并".into()
            }
            MergeCase::Soon => "该合并了，后台很快会做".into(),
            MergeCase::UntilHalf => "段文件里用不着的占到一半、或者快没有空间时才自己合并；想早点腾出来可以要求现在就合并".into(),
            MergeCase::Scattered => "零散地分在各个段文件里，每个都占不到一成，不会自己合并；要求现在就合并才腾得出来".into(),
            MergeCase::AfterRewrite => {
                "里面可能有旧内容，等旧的副本都换完、删掉之后完整地合并一遍".into()
            }
            MergeCase::Cancelled(d) => format!(
                "合并取消了，约 {} 分钟后自己再做；也可以要求现在就合并",
                minutes(d)
            ),
            MergeCase::NoRoom(need) => format!(
                "合并要先有地方抄，还要先腾出 {}，腾出来了自己接着做",
                size_text(*need)
            ),
            MergeCase::Failed(why, Some(d)) => {
                format!("上次合并没有做成（{why}），约 {} 分钟后再试", minutes(d))
            }
            MergeCase::Failed(why, None) => format!(
                "上次合并没有做成（{why}），抄了也没有腾出来，有变化或者重新接入之后再试；也可以要求现在就合并"
            ),
        })
    }

    /// 已经在做，或者排着、暂停着：不用再要求。
    pub fn under_way(&self) -> bool {
        matches!(
            self.case,
            MergeCase::Running
                | MergeCase::GaveWay { .. }
                | MergeCase::Waiting { .. }
                | MergeCase::Paused
        )
    }

    /// 用户要求现在就合并的话会早些腾出来。
    pub fn by_hand(&self) -> bool {
        matches!(
            self.case,
            MergeCase::NoDaemon
                | MergeCase::NotInUse
                | MergeCase::UntilHalf
                | MergeCase::Scattered
                | MergeCase::Cancelled(_)
                | MergeCase::Failed(_, None)
        )
    }

    /// 过多久自己再试；不是在等时间的没有。
    pub fn retry(&self) -> Option<Duration> {
        match &self.case {
            MergeCase::Cancelled(d) | MergeCase::Failed(_, Some(d)) => Some(*d),
            _ => None,
        }
    }
}

/// 上一次没有做成，这之前不再试。
#[derive(Clone, Copy, Debug)]
struct Rest {
    until: Instant,
    cancelled: bool,
    /// 那时已经快没有空间了。原来不是、现在是的，不等到时候；用户取消的除外。
    short: bool,
    /// 在等空间：可用空间到了这么多、或者又删掉了一些（`reclaimable` 多了），就不用等到时候。
    space: Option<(u64, u64)>,
}

impl Rest {
    fn over(&self, now: Instant, st: &Stat, short: bool) -> bool {
        now >= self.until
            || (short && !self.short && !self.cancelled)
            || self.space.is_some_and(|(free, reclaimable)| {
                st.free.is_some_and(|f| f >= free) || st.reclaimable.unwrap_or(0) > reclaimable
            })
    }
}

/// 上一次抄了一阵，什么也没有腾出来。状况没有变就不再开始，不管过了多久：不然没有人动这块盘，它也一直在写。
/// 变了也要歇够，一次比一次久：可用空间忽多忽少时，每次都像是变了。
///
/// 等的那件事有了结果，就不用歇够：有了要的那么多空间，或者从不缺空间变成快没有空间。这两样都不会来回地
/// 触发：再白抄一次，要的空间只会更多；快没有空间时也白抄过的，要不缺了再缺、又歇够了，才再算一次。
#[derive(Clone, Copy, Debug)]
struct Fruitless {
    times: u32,
    until: Instant,
    shape: Shape,
    /// 可用空间到了这么多，就是有空间了。
    free: Option<u64>,
    /// 快没有空间的时候也白抄过；那之后不缺过。
    short: bool,
    eased: bool,
}

impl Fruitless {
    fn holds(&self, now: Instant, st: &Stat, shape: Shape, short: bool) -> bool {
        let room = self.free.zip(st.free).is_some_and(|(want, f)| f >= want);
        let rested = now >= self.until;
        let pressed = short && (!self.short || (self.eased && rested));
        !room && !pressed && (!rested || self.shape == shape)
    }
}

/// 决定要不要合并的那些数，一样就是状况没有变。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    reclaimable: Option<u64>,
    gain: Option<u64>,
    due: bool,
    old: bool,
}

impl Shape {
    fn of(st: &Stat, old: bool) -> Self {
        Self {
            reclaimable: st.reclaimable,
            gain: st.merge.map(|m| m.gain),
            due: st.merge.is_some_and(|m| m.due),
            old,
        }
    }
}

/// 只在内存里的。
#[derive(Debug, Default)]
struct Note {
    /// 写入因为没有空间失败过：可用空间到这么多，那一次才写得成。没有到之前算快没有空间。
    asked: Option<u64>,
    /// 上一次以为写得成了的时候，可用空间有这么多。又没有写成，就是还不够。
    seemed: Option<u64>,
    rest: Option<Rest>,
    fruitless: Option<Fruitless>,
    /// 去掉旧内容的那一遍歇着，不影响腾空间的。
    old_rest: Option<Rest>,
    /// 放不下，还要先腾出多少。
    need: Option<u64>,
    /// 上次没有做成的原因。
    why: Option<String>,
    /// 做到一半，先让别的做。
    gave_way: bool,
    running: bool,
    /// 为腾空间淘汰了、还等着回收的缓存副本，各多大。
    evicted: HashMap<ObjectId, u64>,
    /// 其中已经回收、还没有合并出来的一共多少；和 `need` 定下之后的。
    held: u64,
    held_since: u64,
    /// 为腾空间能淘汰的都淘汰了。
    no_more: bool,
    state: MergeState,
}

/// 为腾空间淘汰时，合并那边的情形（见 [`super::cache::short_of_space`]）。
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Outlook {
    /// 合并放不下，要先腾出这么多。
    pub need: Option<u64>,
    /// 定下 `need` 之后已经淘汰、回收了的。
    pub held_since: u64,
    /// 现在就能合并出来的。
    pub gain: u64,
    /// 已经为腾空间淘汰、回收了，还占着的。
    pub held: u64,
    pub reclaimable: u64,
}

/// 该合并哪些，和现在能不能动手。
struct Judged {
    want: Option<How>,
    /// 还在歇着。
    resting: bool,
}

impl Note {
    fn judge(&mut self, l: &LocationInfo, st: &Stat, old: bool, now: Instant) -> Judged {
        let m = st.merge.unwrap_or_default();
        if let Some(free) = l.free
            && self.asked.take_if(|need| free >= *need).is_some()
        {
            self.seemed = Some(free);
        }
        let short = self.short(l);
        for rest in [&mut self.rest, &mut self.old_rest] {
            rest.take_if(|r| r.over(now, st, short));
        }
        if let Some(f) = &mut self.fruitless {
            f.eased |= !short;
        }
        let shape = Shape::of(st, old);
        let holds = |f: Fruitless| f.holds(now, st, shape, short);
        let resting = self.rest.is_some() || self.fruitless.is_some_and(holds);
        let held = self.held.min(st.reclaimable.unwrap_or(0));
        let enough = |free: u64| {
            let after = free.saturating_add(held);
            free <= l.reserve && (after >= line(l) || (self.no_more && after > l.reserve))
        };
        let want = if short && m.gain > 0 {
            Some(How::LowSpace)
        } else if held > 0 && l.free.is_some_and(enough) {
            Some(How::Evicted)
        } else if old && self.old_rest.is_none() {
            Some(How::All)
        } else {
            m.due.then_some(How::Routine)
        };
        Judged { want, resting }
    }

    /// 现在快没有空间了。只看现在：写入失败过的，有了那次要的空间就不算了。
    fn short(&self, l: &LocationInfo) -> bool {
        l.free.is_some_and(|f| f <= line(l))
            || self
                .asked
                .is_some_and(|need| l.free.is_none_or(|f| f < need))
    }

    /// 往 `l` 写 `size` 字节，没有空间。
    fn ask(&mut self, l: &LocationInfo, size: u64) {
        let need = line(l)
            .saturating_add(size + size / 8)
            .saturating_add(l.reserve.min(SLACK));
        let more = self.seemed.map(|f| f.saturating_add(size.max(1)));
        self.asked = self.asked.max(Some(need)).max(more);
    }

    /// 不用再为写入失败过急着做了。
    fn unask(&mut self) {
        (self.asked, self.seemed) = (None, None);
    }
}

/// 可用空间到了这里，就算快没有空间了。
fn line(l: &LocationInfo) -> u64 {
    l.reserve.saturating_add(eviction_margin(l.reserve))
}

#[derive(Default)]
pub(super) struct Notes {
    at: HashMap<LocationId, Note>,
    keeper: Option<AskKeeper>,
    /// 测试用：装作又过了这么久。
    #[cfg(test)]
    later: Duration,
}

/// 一个存储位置上的合并停在哪里。
enum Ended {
    Done,
    Cancelled,
    /// 先让这一个快没有空间的做。
    GaveWay(How, LocationInfo),
    /// 存储位置不在线了、不该再动它了：不算错，之后再看。
    Left(String),
    Blocked(MergeBlocked),
    /// 这一步出错了，出错之前可能已经抄了一些。
    Broke(String),
    Failed(String),
}

/// 一个存储位置上的合并，可以做到一半先让别的做。
struct Job {
    how: How,
    loc: LocationId,
    at: MergedAt,
    /// 一开始用的那个实例：做到一半重新接入过的，从头再来。没有时是还没有开始。
    ///
    /// 只认得出它，不拿着它：暂停、限速、让着别处时都可能停很久，这期间下线、移除要马上放开那块盘。
    store: Option<Weak<dyn ObjectStore>>,
    urgency: Option<MergeUrgency>,
    /// 做完之后去掉旧内容的记号。
    old: bool,
    remaining: u64,
    seen: Option<u64>,
    idle: u32,
}

impl Job {
    fn new(how: How, l: &LocationInfo) -> Self {
        Self {
            how,
            loc: l.id,
            at: MergedAt {
                name: l.name.clone(),
                copied: 0,
                freed: 0,
                why: None,
            },
            store: None,
            urgency: None,
            old: false,
            remaining: 0,
            seen: None,
            idle: 0,
        }
    }

    /// 停着的这一个快没有空间了，改成先做它。
    fn hurry(&mut self, how: How) {
        if self.how != How::All && self.how != how {
            (self.how, self.urgency) = (how, None);
        }
    }

    /// 扔掉做到一半的；那个实例已经放开了的，关掉时扔掉了。
    fn abandon(&self) {
        if let Some(s) = self.store.as_ref().and_then(Weak::upgrade) {
            s.abandon_merge();
        }
    }
}

impl DataLayer {
    /// 常驻进程开始管合并了，`ask` 问它现在怎样；不管了给 `None`。
    pub fn set_merge_keeper(&self, ask: Option<AskKeeper>) {
        let mut notes = self.merging.lock().unwrap_or_else(|e| e.into_inner());
        notes.keeper = ask;
    }

    fn merge_keeper(&self) -> Keeper {
        let ask = {
            let notes = self.merging.lock().unwrap_or_else(|e| e.into_inner());
            notes.keeper.clone()
        };
        ask.map_or(Keeper::Absent, |f| f())
    }

    fn merge_note<T>(&self, loc: LocationId, f: impl FnOnce(&mut Note) -> T) -> T {
        let mut notes = self.merging.lock().unwrap_or_else(|e| e.into_inner());
        f(notes.at.entry(loc).or_default())
    }

    fn merge_clock(&self) -> Instant {
        #[cfg(test)]
        return Instant::now() + self.merging.lock().unwrap().later;
        #[cfg(not(test))]
        Instant::now()
    }

    /// 重新接入了：上次没有腾出来的原因可能不在了。
    pub(super) fn merging_reattached(&self, loc: LocationId) {
        self.merge_note(loc, |n| n.fruitless = None);
    }

    /// 放开了：做到一半的没有了。
    pub(super) fn merging_detached(&self, loc: LocationId) {
        self.merge_note(loc, |n| (n.running, n.gave_way) = (false, false));
    }

    /// 除了 `but`，现在正在合并的那一个的名字。
    fn merging_now(&self, view: &[LocationInfo], but: LocationId) -> Option<String> {
        let notes = self.merging.lock().unwrap_or_else(|e| e.into_inner());
        let running = |l: &&LocationInfo| notes.at.get(&l.id).is_some_and(|n| n.running);
        let l = view.iter().filter(|l| l.id != but).find(running)?;
        Some(l.name.clone())
    }

    /// 这里现在能不能合并：在线，而且用户没有要停用它。排空中的本来就要搬空，只在要求时做。
    fn may_merge(l: &LocationInfo, asked: bool) -> bool {
        l.available()
            && match l.desired {
                DesiredState::Enabled | DesiredState::ReadOnly => true,
                DesiredState::Drained => asked,
                DesiredState::Pending | DesiredState::Offline => false,
            }
    }

    /// 到时候该合并的。只看记着的数，不碰存储位置：没有事做时不吵醒、不磨损它。
    fn merges_due(&self) -> Vec<(How, LocationInfo)> {
        let mut out = Vec::new();
        let now = self.merge_clock();
        for l in self.view() {
            let Some(store) = self.store(l.id).filter(|_| Self::may_merge(&l, false)) else {
                continue;
            };
            if !store.merges() {
                continue;
            }
            let st = store.recorded_stat();
            if st.merge.is_none() {
                continue;
            }
            let old = self.old_content_due(l.id);
            let how = self.merge_note(l.id, |n| {
                let judged = n.judge(&l, &st, old, now);
                if !judged.want.is_some_and(How::urgent) {
                    // 没有能腾的：不用再记着。
                    n.unask();
                }
                judged.want.filter(|_| !judged.resting)
            });
            out.extend(how.map(|h| (h, l)));
        }
        out.sort_by_key(|(how, _)| *how);
        out
    }

    /// 有没有该合并的：常驻进程的维护循环问。
    pub fn wants_merge(&self) -> bool {
        self.record_old_bytes();
        !self.merges_due().is_empty()
    }

    /// 往 `loc` 写 `size` 字节，因为没有空间没有成：不等到触到保留空间，尽快合并。返回给人看的说明；没有还占着的
    /// 是 `None`。
    pub(crate) fn short_so_merge(&self, loc: LocationId, size: u64) -> Option<String> {
        let st = self.store(loc).filter(|s| s.merges())?.recorded_stat();
        let held = st.reclaimable.filter(|b| *b > 0)?;
        let l = self.view().into_iter().find(|l| l.id == loc)?;
        self.merge_note(loc, |n| n.ask(&l, size));
        let state = self.merge_state(loc)?;
        let how = match state.by_hand() {
            true => "（maintain merge，或者存储位置页面上的“现在就合并”）",
            false => "",
        };
        let (held, text) = (size_text(held), state.text()?);
        Some(format!("另有 {held} 删掉了、还占着：{text}{how}"))
    }

    /// 为腾空间淘汰 `l` 上的缓存副本时，合并那边算多少。
    pub(super) fn merge_outlook(&self, l: &LocationInfo) -> Outlook {
        let Some(st) = self.store(l.id).filter(|s| s.merges()) else {
            return Outlook::default();
        };
        let st = st.recorded_stat();
        let (now, old) = (self.merge_clock(), self.old_content_due(l.id));
        // 暂停着、歇着、在排空：现在合并不出来，不能算。没有常驻进程时是用户自己在做，合并也由他来。
        let able = Self::may_merge(l, false) && self.merge_keeper() != Keeper::Paused;
        self.merge_note(l.id, |n| {
            let able = able && !n.judge(l, &st, old, now).resting;
            Outlook {
                need: n.need.filter(|_| l.merge_gain > 0),
                held_since: n.held_since,
                gain: if able { l.merge_gain } else { 0 },
                held: n.held,
                reclaimable: st.reclaimable.unwrap_or(0),
            }
        })
    }

    /// 为腾空间淘汰了一份。删掉就腾出空间的不用记。
    pub(super) fn evicted_for_space(&self, loc: LocationId, object: ObjectId, size: u64) {
        if self.store(loc).is_some_and(|s| s.merges()) {
            self.merge_note(loc, |n| n.evicted.insert(object, size));
        }
    }

    /// 为腾空间淘汰了一轮，能淘汰的是不是都淘汰了还不够。
    pub(super) fn eviction_ended(&self, loc: LocationId, no_more: bool) {
        self.merge_note(loc, |n| n.no_more = no_more);
    }

    /// 回收删掉了一个文件。
    pub(super) fn reclaimed_evicted(&self, loc: LocationId, object: ObjectId) {
        self.merge_note(loc, |n| {
            if let Some(size) = n.evicted.remove(&object) {
                n.held = n.held.saturating_add(size);
                n.held_since = n.held_since.saturating_add(size);
            }
        });
    }

    /// 一个存储位置的合并现在怎样；不用合并的驱动没有。
    pub fn merge_state(&self, loc: LocationId) -> Option<MergeState> {
        let store = self.store(loc).filter(|s| s.merges())?;
        let view = self.view();
        let other = self.merging_now(&view, loc);
        let l = view.into_iter().find(|l| l.id == loc)?;
        let st = store.recorded_stat();
        let held = st.reclaimable.unwrap_or(0);
        let (now, keeper) = (self.merge_clock(), self.merge_keeper());
        let (old, has_old) = (
            self.old_content_due(loc),
            self.has_old_content(loc).unwrap_or(false),
        );
        let problem = self.merge_problem(loc);
        Some(self.merge_note(loc, |n| {
            let judged = n.judge(&l, &st, old, now);
            let left = |r: &Rest| r.until.saturating_duration_since(now);
            let urgent = judged.want.is_some_and(How::urgent) && !judged.resting;
            let case = if (n.running || n.gave_way) && keeper == Keeper::Paused {
                // 停在暂停上的，不说正在做。
                MergeCase::Paused
            } else if n.running {
                MergeCase::Running
            } else if n.gave_way {
                MergeCase::GaveWay {
                    to: other,
                    both: urgent,
                }
            } else if held == 0 && !has_old {
                MergeCase::Nothing
            } else if !Self::may_merge(&l, false) {
                MergeCase::NotInUse
            } else if keeper == Keeper::Absent {
                MergeCase::NoDaemon
            } else {
                match (judged.want, judged.resting) {
                    (None, _) if n.short(&l) && held > 0 => MergeCase::Scattered,
                    (None, _) if has_old && !old => MergeCase::AfterRewrite,
                    // 别的都做完了，只剩读不出来的。
                    (None, _) if let Some(r) = n.old_rest.filter(|_| old) => {
                        let why = problem.clone().unwrap_or_else(|| "没有进展".into());
                        MergeCase::Failed(why, Some(left(&r)))
                    }
                    (None, _) => MergeCase::UntilHalf,
                    (Some(_), _) if keeper == Keeper::Paused => MergeCase::Paused,
                    (Some(_), false) if let Some(to) = other => MergeCase::Waiting { to, urgent },
                    (Some(_), false) => MergeCase::Soon,
                    (Some(_), true) => match (n.rest, n.need) {
                        (Some(r), _) if r.cancelled => MergeCase::Cancelled(left(&r)),
                        (r, Some(need)) => {
                            // 到了这么多才接着做，现在还差多少。
                            let rest = r.and_then(|r| Some(r.space?.0));
                            let want = rest.max(n.fruitless.and_then(|f| f.free));
                            let left = want.zip(st.free).map(|(w, f)| w.saturating_sub(f));
                            MergeCase::NoRoom(left.unwrap_or(need).max(1))
                        }
                        (r, None) => {
                            // 白抄了一遍的，时间到了也不一定再试。
                            let r = r.filter(|_| n.fruitless.is_none());
                            let why = n.why.clone().unwrap_or_else(|| "没有进展".into());
                            MergeCase::Failed(why, r.map(|r| left(&r)))
                        }
                    },
                }
            };
            let doing = n.running || n.gave_way;
            MergeState {
                case,
                problem,
                freed: if doing { n.state.freed } else { 0 },
                remaining: if doing { n.state.remaining } else { 0 },
                old: has_old,
            }
        }))
    }

    /// 合并 `ask` 说的那些。每一步之前调用 `progress(已经腾出的, 一共能腾出的)`，单位 KiB；它返回假就停下，
    /// 做到一半的扔掉，旧的都没有动。
    pub fn merge_with(
        &self,
        ask: MergeAsk,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<MergeReport, DataError> {
        let todo = match ask {
            MergeAsk::Due => self.merges_due(),
            MergeAsk::Now(only) => self.merges_asked(only)?,
        };
        let mut report = MergeReport::default();
        // 后来的先做：快没有空间的插在做到一半的前面。一个存储位置只有一个，几个都快没有空间时轮流。
        let mut jobs: Vec<Job> = todo.iter().rev().map(|(h, l)| Job::new(*h, l)).collect();
        // 这一次里做过、没有腾出来的：不再为它停下别的。
        let mut useless = HashSet::new();
        while let Some(mut job) = jobs.pop() {
            // 轮到它了：第一步之前也可能因为限速等着。
            self.merge_note(job.loc, |n| {
                (n.gave_way, n.running) = (false, true);
                n.state.freed = job.at.freed;
                n.state.remaining = job.remaining;
            });
            let ended = self.merge_at(&mut job, &useless, progress);
            self.merge_note(job.loc, |n| n.running = false);
            let ended = match ended {
                Ok(Ended::GaveWay(how, to)) => {
                    // 做到一半的留在驱动里，回来接着做。
                    self.merge_note(job.loc, |n| n.gave_way = job.store.is_some());
                    let mut next = match jobs.iter().position(|j| j.loc == to.id) {
                        Some(i) => jobs.remove(i),
                        None => Job::new(how, &to),
                    };
                    next.hurry(how);
                    jobs.push(job);
                    jobs.push(next);
                    continue;
                }
                Ok(ended) => ended,
                Err(e) => {
                    self.drop_halves(&job, &jobs);
                    return Err(e);
                }
            };
            let cancelled = matches!(ended, Ended::Cancelled);
            if job.at.freed == 0 {
                useless.insert(job.loc);
            }
            self.merge_ended(job, ended, &mut report)?;
            if cancelled {
                report.cancelled = true;
                // 让过别人、停在一半的，也是用户取消了的。
                for half in jobs.into_iter().filter(|j| j.store.is_some()) {
                    self.merge_ended(half, Ended::Cancelled, &mut report)?;
                }
                break;
            }
        }
        Ok(report)
    }

    /// 都不做了：扔掉做到一半的。
    fn drop_halves(&self, job: &Job, rest: &[Job]) {
        for j in rest.iter().chain([job]) {
            self.merge_note(j.loc, |n| n.gave_way = false);
            j.abandon();
        }
    }

    /// 一个存储位置上停下了：收拾，记下停在哪里。
    fn merge_ended(
        &self,
        mut job: Job,
        ended: Ended,
        report: &mut MergeReport,
    ) -> Result<(), DataError> {
        self.merge_note(job.loc, |n| n.gave_way = false);
        // 停下来的（不是出错的）都把做到一半的扔掉，空间马上还回来；再看一次现在的空间。
        if let Some(store) = self
            .store(job.loc)
            .filter(|_| !matches!(ended, Ended::Left(_)))
        {
            if !matches!(ended, Ended::Done) {
                store.abandon_merge();
            }
            let _ = store.stat();
        }
        self.note_gain(job.loc, &job.at, &ended);
        job.at.why = self.note_ended(job.loc, job.how, ended)?;
        let at = job.at;
        if at.freed > 0 || at.why.is_some() || at.copied > 0 || job.how == How::All {
            // 一次里又轮到过的，算在一起。
            match report.at.iter_mut().find(|a| a.name == at.name) {
                Some(a) => {
                    (a.copied, a.freed) = (a.copied + at.copied, a.freed + at.freed);
                    a.why = at.why;
                }
                None => report.at.push(at),
            }
        }
        Ok(())
    }

    /// 别处有没有快没有空间、现在就合并得出来的；`useless` 里的试过了。
    fn more_urgent(
        &self,
        than: LocationId,
        useless: &HashSet<LocationId>,
    ) -> Option<(How, LocationInfo)> {
        let mut due = self.merges_due().into_iter();
        due.find(|(how, l)| how.urgent() && l.id != than && !useless.contains(&l.id))
    }

    /// 用户要求合并 `loc` 时，现在能不能做；不能的说明原因。
    pub fn can_merge(&self, loc: LocationId) -> Result<(), DataError> {
        self.merges_asked(Some(loc)).map(drop)
    }

    fn merges_asked(
        &self,
        only: Option<LocationId>,
    ) -> Result<Vec<(How, LocationInfo)>, DataError> {
        let mut out = Vec::new();
        for l in self.view() {
            if only.is_some_and(|o| o != l.id) {
                continue;
            }
            let store = self.store(l.id).filter(|_| Self::may_merge(&l, true));
            let why = match &store {
                None => Some("现在不在线，或者还没有启用"),
                Some(s) if !s.merges() => {
                    Some("用的驱动删掉就腾出空间，不用合并（只有段文件驱动要合并）")
                }
                Some(_) => None,
            };
            match (why, only) {
                (None, _) => out.push((How::All, l)),
                (Some(why), Some(_)) => {
                    return Err(DataError::NotNow(format!("存储位置 {} {why}", l.name)));
                }
                (Some(_), None) => {}
            }
        }
        if out.is_empty() && only.is_some() {
            return Err(DataError::Invalid("没有这个存储位置".into()));
        }
        Ok(out)
    }

    fn merge_at(
        &self,
        job: &mut Job,
        useless: &HashSet<LocationId>,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<Ended, DataError> {
        let loc = job.loc;
        loop {
            let kib = |b: u64| (b >> 10) as usize;
            if !progress(kib(job.at.freed), kib(job.at.freed + job.remaining)) {
                return Ok(Ended::Cancelled);
            }
            // 每一步都看它还在不在、用户有没有要停用它；步与步之间不拿着它。
            let view = self.view();
            let Some(l) = view.iter().find(|l| l.id == loc) else {
                return Ok(Ended::Left("移除了".into()));
            };
            if !l.available() {
                return Ok(Ended::Left("离线了".into()));
            }
            if !Self::may_merge(l, job.how == How::All) {
                return Ok(Ended::Failed(format!("它现在是{}", l.desired.label())));
            }
            let Some(store) = self.store(loc) else {
                return Ok(Ended::Left("离线了".into()));
            };
            // 重新接入过：没来得及落盘的删除又回来了，或者根本是另一块盘，从头再来。
            let same = |s: &Weak<dyn ObjectStore>| Weak::ptr_eq(s, &Arc::downgrade(&store));
            if job.store.as_ref().is_some_and(|s| !same(s)) {
                return Ok(Ended::Left("重新接入了".into()));
            }
            // 每一步都按现在的情形看：自己不缺空间（或者缺，这样做也腾不出来）时，先让缺的做；自己也缺了，
            // 不等占到一半。
            let (st, now) = (store.recorded_stat(), self.merge_clock());
            let mine = self.merge_note(loc, |n| n.judge(l, &st, false, now).want);
            let urgent = mine.is_some_and(How::urgent);
            if !urgent && let Some((how, l)) = self.more_urgent(loc, useless) {
                return Ok(Ended::GaveWay(how, l));
            }
            if urgent && job.how == How::Routine {
                job.hurry(How::LowSpace);
            }
            if job.store.is_none() {
                job.store = Some(Arc::downgrade(&store));
                // 先定下从哪里开始算旧的，再取时刻：这之后删掉的，归下一遍。
                job.old = job.how == How::All && self.begin_old_content_pass(loc)?;
            }
            let gone = |e: StorageError| match e {
                StorageError::Unavailable | StorageError::IdentityMismatch => {
                    Ended::Left("离线了".into())
                }
                StorageError::NoSpace => Ended::Blocked(MergeBlocked::NoSpace { need: None }),
                e => Ended::Broke(e.to_string()),
            };
            let urgency = match (job.urgency, job.how) {
                (Some(u), _) => u,
                (None, How::Routine) => MergeUrgency::Routine,
                (None, How::LowSpace) => MergeUrgency::LowSpace,
                (None, How::Evicted | How::All) => match store.merge_point() {
                    Ok(p) => MergeUrgency::Before(p),
                    Err(e) => return Ok(gone(e)),
                },
            };
            job.urgency = Some(urgency);
            let before = job.seen.unwrap_or_else(|| store.activity().0);
            let began = Instant::now();
            let step = match store.merge_step(STEP, urgency) {
                Ok(s) => s,
                Err(e) => return Ok(gone(e)),
            };
            let took = began.elapsed();
            let (calls, in_flight) = store.activity();
            job.seen = Some(calls);
            job.at.copied += step.copied;
            job.at.freed += step.freed;
            job.remaining = step.remaining;
            self.merge_note(loc, |n| {
                n.state.freed = job.at.freed;
                n.state.remaining = job.remaining;
            });
            if let Some(b) = step.blocked {
                return Ok(Ended::Blocked(b));
            }
            if step.done {
                // 做完了不等于没有了：要驱动明说。
                if job.old {
                    match urgency {
                        MergeUrgency::Before(p) if store.residue(p) != Residue::Possible => {
                            self.end_old_content_pass(loc)?;
                        }
                        _ => {
                            let why = "合并留下的文件删不掉，里面可能还有旧内容".into();
                            return Ok(Ended::Blocked(MergeBlocked::Unreadable(why)));
                        }
                    }
                }
                return Ok(Ended::Done);
            }
            job.idle = if step.copied + step.freed > 0 {
                0
            } else {
                job.idle + 1
            };
            if job.idle >= MAX_IDLE {
                return Ok(Ended::Failed("还有能腾出来的，但合并没有进展".into()));
            }
            // 这一步自己算一次。
            if in_flight > 0 || calls.wrapping_sub(before) > 1 {
                let times = match job.how.urgent() {
                    true => GIVE_WAY_LOW_SPACE,
                    false => GIVE_WAY,
                };
                drop(store);
                let until = Instant::now() + (took * times).min(LONGEST_WAIT);
                loop {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    std::thread::sleep(left.min(WAIT_POLL));
                    if !progress(kib(job.at.freed), kib(job.at.freed + job.remaining)) {
                        return Ok(Ended::Cancelled);
                    }
                }
            }
        }
    }

    /// 记下有没有白抄一遍（见 [`Fruitless`]）。取消的、离线的不是做不成，不算。
    fn note_gain(&self, loc: LocationId, at: &MergedAt, ended: &Ended) {
        if matches!(
            ended,
            Ended::Cancelled | Ended::GaveWay(..) | Ended::Left(_)
        ) {
            return;
        }
        let Some(st) = self.store(loc).map(|s| s.recorded_stat()) else {
            return;
        };
        let more = match ended {
            Ended::Blocked(MergeBlocked::NoSpace { need }) => {
                Some(need.unwrap_or(at.copied).max(STEP))
            }
            _ => None,
        };
        let (now, old) = (self.merge_clock(), self.old_content_due(loc));
        let l = self.view().into_iter().find(|l| l.id == loc);
        self.merge_note(loc, |n| {
            let wrote = at.copied > 0 || matches!(ended, Ended::Broke(_));
            if !wrote || at.freed > 0 {
                if at.freed > 0 || matches!(ended, Ended::Done) {
                    n.fruitless = None;
                }
                return;
            }
            let before = n.fruitless;
            let times = before.map_or(0, |f| f.times) + 1;
            // 越试要的越多：空间一点点多出来时也不会每次都试。
            let more = more.map(|m: u64| m.max((STEP << (times - 1).min(8)).min(MOST_ROOM)));
            let free = st.free.zip(more).map(|(f, m)| f.saturating_add(m));
            let wait = RETRY * 2_u32.saturating_pow(times.min(20) - 1);
            n.fruitless = Some(Fruitless {
                times,
                until: now + wait.min(LONGEST_RETRY),
                shape: Shape::of(&st, old),
                free: free.max(before.and_then(|f| f.free)),
                short: l.is_some_and(|l| n.short(&l)) || before.is_some_and(|f| f.short),
                eased: false,
            });
        });
    }

    /// 记下停在哪里：多久不再试，和用户怎么说。返回没有做完的原因。
    fn note_ended(
        &self,
        loc: LocationId,
        how: How,
        ended: Ended,
    ) -> Result<Option<String>, DataError> {
        let st = self.store(loc).map(|s| s.recorded_stat());
        let now = self.merge_clock();
        let l = self.view().into_iter().find(|l| l.id == loc);
        let short = l.is_some_and(|l| self.merge_note(loc, |n| n.short(&l)));
        let rest = |d: Duration| Rest {
            until: now + d,
            cancelled: false,
            short,
            space: None,
        };
        let mut need = None;
        let (why, resting) = match ended {
            Ended::Done => (None, None),
            Ended::Cancelled => {
                self.merge_note(loc, |n| {
                    n.rest = Some(Rest {
                        cancelled: true,
                        ..rest(REST)
                    });
                    n.need = None;
                    n.unask();
                });
                return Ok(None);
            }
            Ended::Left(why) => return Ok(Some(why)),
            Ended::GaveWay(..) => return Ok(None),
            Ended::Blocked(MergeBlocked::Unreadable(why)) => {
                let why = format!("{why}，留着没有动");
                self.put_merge_problem(loc, Some(&why))?;
                self.merge_note(loc, |n| {
                    n.need = None;
                    if how == How::Evicted {
                        n.held = 0;
                    }
                    // 别的都做完了，只剩它：歇着的只是彻底的那一遍。
                    n.old_rest = Some(rest(REST));
                });
                return Ok(Some(why));
            }
            Ended::Blocked(b @ MergeBlocked::NoSpace { need: n }) => {
                // 说不出差多少的，多出一步那么多再试。
                need = Some(n.unwrap_or(STEP));
                let (free, held) = st.map_or((0, 0), |s| {
                    (s.free.unwrap_or(0), s.reclaimable.unwrap_or(0))
                });
                let space = Some((free.saturating_add(n.unwrap_or(STEP).max(1)), held));
                (
                    Some(b.to_string()),
                    Some(Rest {
                        space,
                        ..rest(REST)
                    }),
                )
            }
            Ended::Broke(e) | Ended::Failed(e) => (Some(e), Some(rest(RETRY))),
        };
        if why.is_none() && (how == How::All || !self.has_old_content(loc)?) {
            self.put_merge_problem(loc, None)?;
        }
        self.merge_note(loc, |n| {
            n.rest = resting;
            n.need = need;
            n.held_since = 0;
            n.why.clone_from(&why);
            if why.is_none() && matches!(how, How::Evicted | How::All) {
                n.held = 0;
            }
            if why.is_none() {
                n.unask();
            }
            if why.is_none() && how == How::All {
                n.old_rest = None;
            }
        });
        Ok(why)
    }

    /// 测试用：不等歇够了，马上再试。
    #[cfg(test)]
    pub(crate) fn forget_merge_rests(&self) {
        let mut notes = self.merging.lock().unwrap();
        for n in notes.at.values_mut() {
            (n.rest, n.old_rest, n.fruitless) = (None, None, None);
        }
    }

    /// 测试用：装作又过了这么久。
    #[cfg(test)]
    pub(crate) fn advance_merges(&self, by: Duration) {
        self.merging.lock().unwrap().later += by;
    }

    // ---- 该去掉的旧内容 ----

    fn has_old_content(&self, loc: LocationId) -> Result<bool, DataError> {
        self.meta.with(|c| Ok(old_content(c, loc)?.is_some()))
    }

    /// 现在能不能做去掉旧内容的那一遍：副本都换过了，旧的文件都删掉了。查不出来的按不能。
    fn old_content_due(&self, loc: LocationId) -> bool {
        self.meta
            .with(|c| Ok(old_content(c, loc)?.is_some() && nothing_old_coming(c, loc)?))
            .unwrap_or(false)
    }

    /// 开始一遍彻底的合并，返回它做完之后算不算去掉了旧内容。
    fn begin_old_content_pass(&self, loc: LocationId) -> Result<bool, DataError> {
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let ready = old_content(&tx, loc)?.is_some() && nothing_old_coming(&tx, loc)?;
            if ready {
                tx.execute(
                    "UPDATE location SET old_content=2 WHERE location_id=?1 AND old_content<>2",
                    [loc.0.as_slice()],
                )?;
                tx.commit()?;
            }
            Ok(ready)
        })
    }

    /// 做完了，驱动说没有了，期间也没有新的旧内容：没有了。
    fn end_old_content_pass(&self, loc: LocationId) -> Result<(), DataError> {
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let same: bool = tx.query_row(
                "SELECT COALESCE((SELECT old_content=2 FROM location WHERE location_id=?1), 0)",
                [loc.0.as_slice()],
                |r| r.get(0),
            )?;
            if same && nothing_old_coming(&tx, loc)? {
                clear_old_content(&tx, loc)?;
                tx.commit()?;
            }
            Ok(())
        })
    }

    /// 有旧内容的存储位置，把删掉了、还占着多少记进元数据库：离线、不在常驻进程里时也说得出来。
    fn record_old_bytes(&self) {
        for l in self.view().into_iter().filter(LocationInfo::available) {
            let Some(store) = self.store(l.id).filter(|s| s.merges()) else {
                continue;
            };
            let Some(held) = store.recorded_stat().reclaimable else {
                continue;
            };
            let _ = self.meta.with(|c| {
                Ok(c.execute(
                    "UPDATE location SET old_bytes=?2
                     WHERE location_id=?1 AND old_content<>0 AND old_bytes IS NOT ?2",
                    params![l.id.0.as_slice(), held as i64],
                )?)
            });
        }
    }

    fn merge_problem(&self, loc: LocationId) -> Option<String> {
        self.meta.with(|c| merge_problem(c, loc)).unwrap_or(None)
    }

    fn put_merge_problem(&self, loc: LocationId, why: Option<&str>) -> Result<(), DataError> {
        self.meta.with(|c| {
            c.execute(
                "UPDATE location SET merge_problem=?2
                 WHERE location_id=?1 AND merge_problem IS NOT ?2",
                params![loc.0.as_slice(), why],
            )?;
            Ok(())
        })
    }
}

/// 有段文件读不出来、合并不了时，记着的原因。
fn merge_problem(c: &Connection, loc: LocationId) -> Result<Option<String>, DataError> {
    let sql = "SELECT merge_problem FROM location WHERE location_id=?1";
    let row = c.query_row(sql, [loc.0.as_slice()], |r| r.get(0));
    Ok(row.optional()?.flatten())
}

/// 不会再有旧的文件要删：副本都换成了现在的方式，也没有登记着待删除的旧的，这里实际有什么是查过的。
fn nothing_old_coming(c: &Connection, loc: LocationId) -> Result<bool, DataError> {
    if !rewrite::settled(c, loc)? || crate::unchecked::unread(c, loc)? {
        return Ok(false);
    }
    let key = write_key(c, loc)?;
    Ok(!c.query_row(
        "SELECT EXISTS (SELECT 1 FROM reclaim_queue WHERE location_id=?1 AND key_id<>?2)
             OR EXISTS (SELECT 1 FROM replica WHERE location_id=?1 AND key_id<>?2
                          AND quarantined_at IS NULL)",
        params![loc.0.as_slice(), key.0.as_slice()],
        |r| r.get::<_, bool>(0),
    )?)
}

/// 去掉记号。只有两处调用，都先要驱动明说没有了（[`ObjectStore::residue`]）：做完了一遍的，和从来没有放过
/// 东西的。
fn clear_old_content(c: &Connection, loc: LocationId) -> Result<(), DataError> {
    c.execute(
        "UPDATE location SET old_content=0, old_bytes=NULL WHERE location_id=?1",
        [loc.0.as_slice()],
    )?;
    Ok(())
}

/// 刚换了密钥的 `loc` 从来没有放过东西：没有旧内容，不用等合并一遍。驱动说里面什么也没有，问它之前和之后
/// 元数据库也都没有记着什么才算；换了之后写的用新的密钥，不是旧内容。
pub(crate) fn clear_if_never_used(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
) -> Result<(), DataError> {
    let unused = |c: &Connection| -> Result<bool, DataError> {
        let files = c.query_row(
            "SELECT EXISTS (SELECT 1 FROM replica WHERE location_id=?1)
                 OR EXISTS (SELECT 1 FROM reclaim_queue WHERE location_id=?1)",
            [loc.0.as_slice()],
            |r| r.get::<_, bool>(0),
        )?;
        Ok(!files && !crate::unchecked::unread(c, loc)?)
    };
    if !store.merges() || !meta.with(|c| unused(c))? || store.residue(u64::MAX) != Residue::Empty {
        return Ok(());
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        if unused(&tx)? {
            clear_old_content(&tx, loc)?;
            tx.commit()?;
        }
        Ok(())
    })
}

/// 删掉了、可能还留在盘上的旧内容：没有加密的，或者用可能泄露了的密钥加密的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OldContent {
    /// 最多多少字节，连同换下来还没有删的：里面可能也有删掉了的新内容，不含因为 `problem` 去不掉的。还不知道
    /// 时没有。
    pub bytes: Option<u64>,
    /// 去不掉的原因。
    pub problem: Option<String>,
}

impl OldContent {
    /// 给人看的一句。`leaked`：在换掉可能泄露了的密钥；`merge`：那里的合并现在怎样，离线时没有。
    pub fn describe(&self, leaked: bool, merge: Option<&MergeState>) -> String {
        let what = match leaked {
            true => "用泄露之前的密钥加密的旧内容（和没有加密的）",
            false => "没有加密的旧内容",
        };
        let size = match (self.bytes, &self.problem) {
            (Some(0), None) => "算出来是 0 B，完整合并一遍之后才确定没有".into(),
            (Some(b), None) => format!("最多 {}", size_text(b)),
            (Some(0), Some(_)) => "在去不掉的那个文件里，多少不知道".into(),
            (Some(b), Some(_)) => {
                format!("最多 {}，加上去不掉的那个文件里的", size_text(b))
            }
            (None, _) => "多少还不知道".into(),
        };
        let now = merge.and_then(|m| Some((m.text()?, m)));
        let then = match (&self.problem, now) {
            (Some(why), _) => format!("现在去不掉：{why}"),
            (None, Some((text, m))) => format!(
                "旧的都换过来、删掉、完整地合并一遍之后才没有：{text}{}",
                if m.by_hand() {
                    "（maintain merge）"
                } else {
                    ""
                }
            ),
            (None, None) => {
                "旧的都换过来、删掉、合并掉之后才没有，serve 或 mount 运行时会自己做".into()
            }
        };
        format!(
            "删掉了、或者等着删的{what}可能还留在大文件里（{size}），直接看文件就找得到；{then}"
        )
    }
}

/// `loc` 上有没有删掉了、可能还留在盘上的旧内容。没有启用加密、也没有泄露过密钥的存储位置不算有。
pub(crate) fn old_content(
    c: &Connection,
    loc: LocationId,
) -> Result<Option<OldContent>, DataError> {
    let row: Option<(Option<i64>, Option<String>)> = c
        .prepare_cached(
            "SELECT old_bytes, merge_problem FROM location
             WHERE location_id=?1 AND old_content<>0
               AND (key_id<>?2 OR EXISTS (SELECT 1 FROM data_key d
                                          WHERE d.location_id=?1 AND d.leaked=1))",
        )?
        .query_row(params![loc.0.as_slice(), KeyId::PLAIN.0.as_slice()], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    let Some((held, problem)) = row else {
        return Ok(None);
    };
    // 换下来的、还没有删的，也还在里面。
    let waiting: i64 = c.query_row(
        "SELECT COALESCE(SUM(file_size), 0) FROM reclaim_queue
         WHERE location_id=?1 AND lease=0
           AND key_id<>(SELECT key_id FROM location WHERE location_id=?1)",
        [loc.0.as_slice()],
        |r| r.get(0),
    )?;
    Ok(Some(OldContent {
        bytes: held.map(|b| (b + waiting).max(0) as u64),
        problem,
    }))
}

/// 用要合并才腾得出空间的驱动的存储位置，写在 `WHERE` 里。
const MERGING: &str = "driver='local-segments'";

/// 要删 `loc` 上用 `key` 的一个文件了（在同一个事务里）：是旧内容的话记下来，删掉之后还要合并才真的没有了。
pub(super) fn note_old_content(
    c: &Connection,
    loc: LocationId,
    key: KeyId,
) -> Result<(), DataError> {
    c.prepare_cached(&format!(
        "UPDATE location SET old_content=1
         WHERE location_id=?1 AND {MERGING} AND old_content<>1
           AND ((?2=?3 AND key_id<>?3)
                OR EXISTS (SELECT 1 FROM data_key WHERE key_id=?2 AND leaked=1))"
    ))?
    .execute(params![
        loc.0.as_slice(),
        key.0.as_slice(),
        KeyId::PLAIN.0.as_slice()
    ])?;
    Ok(())
}

/// `loc` 上可能有删掉了的旧内容：刚启用加密，或者弄不清上面实际有什么。
pub(crate) fn suspect_old_content(c: &Connection, loc: LocationId) -> Result<(), DataError> {
    c.execute(
        &format!("UPDATE location SET old_content=1 WHERE location_id=?1 AND {MERGING}"),
        [loc.0.as_slice()],
    )?;
    Ok(())
}

/// 密钥可能泄露了：用过这样的密钥的存储位置上，删掉了的内容都算。
pub(crate) fn suspect_leaked_content(c: &Connection) -> Result<(), DataError> {
    c.execute(
        &format!(
            "UPDATE location SET old_content=1
             WHERE {MERGING} AND EXISTS (SELECT 1 FROM data_key d
                                         WHERE d.location_id=location.location_id AND d.leaked=1)"
        ),
        [],
    )?;
    Ok(())
}
