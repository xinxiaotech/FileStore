//! 后台维护：探测存储位置状态、存储位置状态变化时立即调和、定期调和、淘汰缓存和回收。
//!
//! 巡视线程每隔一小段时间在后台核对各存储位置的身份标记、重新查在线的存储位置的空间、
//! 看存储位置状态变没变、有没有存储位置新触到保留空间（马上淘汰缓存副本腾空间）、
//! 写回读取时记下的续期和核对时间，并判断调和、淘汰、回收是不是到时候了；它自己不做
//! 耗时的事。到时候的任务交给这种任务自己的执行线程（调和、淘汰缓存、回收、合并、读到损坏
//! 之后的核对等各一个），所以一种任务暂停着、限速或者卡住时，别的种类照常做。每个都作为常驻进程发起
//! 的后台任务登记在 [`Tasks`] 里：看得到进度，可以取消，和手动开始的同组任务不会同时跑。
//! 同组的任务已经在跑（多半是手动开始的）时，这一次先不做，等它结束再做。
//! 检查修复改动了副本之后，经登记处请求马上调和（见 [`Tasks::request`]），也交给调和的执行
//! 线程，和到时候的调和合并成一次。读取时读到损坏的副本由数据层记下，巡视线程看到有记下的就
//! 让执行线程核对那些 object、按检查的规则修复（读到损坏之后的核对）。
//! 定期检查由第三个线程做：它每隔一会儿看有没有到期的副本（见 [`crate::periodic`]），有就做一轮，
//! 两轮之间至少隔 [`MaintenanceOptions::periodic_gap`]；一轮可能很久，不耽误调和、淘汰和回收。
//! 建读缓存排队的副本由第四个线程做。元数据库是恢复出来的时候，它自己做一次整体检查
//! （见 [`crate::recovery`]）。停止时取消正在做的任务，它在下一个取消点停下；
//! 卡在没有回应的存储位置里的线程等一会儿就不再等。

use std::collections::{BTreeMap, BTreeSet};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::data::{DataLayer, Keeper, MergeAsk};
use crate::keys::KeyId;
use crate::placement::{DesiredState, Locations, ObservedState};
use crate::recovery::HoldCheck;
use crate::storage::LocationId;
use crate::storage::managed::ManagedStore;
use crate::tasks::{Kind, Origin, Report, Schedule, Task, Tasks};
use crate::util::{caught, now_ms};

#[derive(Clone, Debug)]
pub struct MaintenanceOptions {
    /// 检查存储位置状态变化的间隔；离线的存储位置在这里被探测。
    pub probe_every: Duration,
    /// 没有状态变化时，定期全量调和的间隔。
    pub reconcile_every: Duration,
    /// 回收的间隔。
    pub reclaim_every: Duration,
    /// 多久看一次有没有到期要定期检查的副本。
    pub periodic_poll: Duration,
    /// 两轮定期检查之间至少隔多久（从上一轮结束或被取消算起）。
    pub periodic_gap: Duration,
    /// 停止时最多等各线程多久。
    pub stop_timeout: Duration,
    /// 按设置的间隔做元数据库快照。
    pub snapshots: bool,
}

impl Default for MaintenanceOptions {
    fn default() -> Self {
        // 初值，未实测。
        Self {
            probe_every: Duration::from_secs(5),
            reconcile_every: Duration::from_secs(300),
            reclaim_every: Duration::from_secs(60),
            periodic_poll: Duration::from_secs(60),
            periodic_gap: Duration::from_secs(24 * 3600),
            stop_timeout: Duration::from_secs(10),
            snapshots: true,
        }
    }
}

/// 一次后台任务的结果，交给调用方记录。
#[derive(Clone, Debug)]
pub enum Event {
    /// 存储位置状态发生变化，将立即调和。
    ViewChanged,
    Reconciled(crate::data::ReconcileReport),
    Reclaimed(crate::data::ReclaimReport),
    /// 淘汰了过期的缓存副本。
    Evicted(crate::data::EvictReport),
    /// 读到损坏之后核对并修复了。
    Rechecked(crate::data::CheckReport),
    /// 做了一轮定期检查（可能被取消）。
    PeriodicChecked(crate::data::CheckReport),
    /// 元数据库恢复之后自己做了一次整体检查（可能被取消）。
    Checked(crate::data::CheckReport),
    /// 做了一次元数据库快照（可能被取消；一份也没放成的是 [`Event::Failed`]）。
    Snapshot(crate::snapshot::SnapshotReport),
    /// 重写了一些副本（启用、停用加密或换了密钥之后）。
    Rewritten(crate::data::RewriteReport),
    /// 合并了（或者该合并的合并不了）。
    Merged(crate::data::MergeReport),
    /// 新发现的副本完好、却解不开的 object，和所属的 blob；每个只说一次。
    Undecodable(Vec<(Option<crate::data::BlobId>, crate::data::Undecodable)>),
    Failed(String),
    /// 自动做的任务中途崩溃了。一直崩溃的，每次调和都有一条：由收下的一方限制多久记一次。
    Crashed(String),
}

pub struct Maintainer {
    shared: Arc<Shared>,
    layer: Arc<DataLayer>,
    tasks: Arc<Tasks>,
    ticker: Option<JoinHandle<()>>,
    /// 每种自动任务（调和、淘汰缓存、回收、读到损坏之后的核对）一个执行线程。
    workers: Vec<JoinHandle<()>>,
    checker: Option<JoinHandle<()>>,
    /// 建读缓存副本的线程。
    cacher: Option<JoinHandle<()>>,
    /// 加密做到一半的收尾（见 [`crate::encryption::upkeep`]）。
    keeper: Option<JoinHandle<()>>,
    stop_timeout: Duration,
}

/// 各线程共享的状态：要不要停，哪些任务到时候了还没做，执行线程正在做哪些。
#[derive(Default)]
struct Wanted {
    stop: bool,
    reconcile: bool,
    /// 有 blob 等着重新规划（文件标签改了）：只调和它们的 object。要全量调和时不用另做。
    invalidated: bool,
    evict: bool,
    reclaim: bool,
    recheck: bool,
    /// 元数据库快照到时候了。
    snapshot: bool,
    /// 有副本要换成现在的加密方式。
    rewrite: bool,
    /// 有存储位置该合并了。
    merge: bool,
    /// 这时之前、写入用的密钥还是这些时不自己接着重写：刚被用户取消，或者现在做不了更多。
    rewrite_rest: Option<(Instant, Vec<(LocationId, KeyId)>)>,
    /// 元数据库是恢复出来的，要做一次整体检查。
    check: bool,
    /// 什么时候（毫秒）要求的：这之后已经做完过一次（手动的）就不用再做。
    check_asked_ms: u64,
    /// 在线的存储位置各是什么时候上线的（见 [`RecoveryWatch`]）。
    online_since: BTreeMap<LocationId, u64>,
    /// 各执行线程正在做的任务。
    current: Vec<Arc<Task>>,
    /// 定期检查的线程正在做的那一轮。
    checking: Option<Arc<Task>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<Wanted>,
    cv: Condvar,
}

impl Shared {
    /// 只是些“要不要做”的标记：拿着它的线程崩溃过也照样用。
    fn lock(&self) -> MutexGuard<'_, Wanted> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 等 `every` 这么久，要停止时马上返回；返回要不要停止。
    fn stopped_after(&self, every: Duration) -> bool {
        let wait = self.cv.wait_timeout_while(self.lock(), every, |s| !s.stop);
        wait.unwrap_or_else(|e| e.into_inner()).0.stop
    }
}

/// 同样的崩溃隔多久才再说一次。
const SAY_AGAIN: Duration = Duration::from_secs(3600);

/// 后台线程做的事，做到停止为止。中间崩溃了就告诉用户，过 `pause` 接着做：不然这个线程从此没有了，也没有
/// 人知道。
fn keep_going(
    what: &str,
    shared: &Shared,
    pause: Duration,
    on_event: &(dyn Fn(Event) + Send + Sync),
    mut work: impl FnMut(),
) {
    let mut said: Option<(String, Instant)> = None;
    while let Err(why) = caught(&mut work) {
        if !said
            .as_ref()
            .is_some_and(|(s, at)| *s == why && at.elapsed() < SAY_AGAIN)
        {
            let line = format!("{what}遇到程序错误，过一会儿接着做：{why}");
            let _ = caught(|| on_event(Event::Failed(line)));
            said = Some((why, Instant::now()));
        }
        if shared.stopped_after(pause) {
            return;
        }
    }
}

type Signature = Vec<(
    LocationId,
    ObservedState,
    DesiredState,
    Vec<(String, String)>,
)>;

fn signature(view: &dyn Locations) -> Signature {
    let mut v: Signature = view
        .locations()
        .into_iter()
        .map(|l| (l.id, l.observed, l.desired, l.tags.into_iter().collect()))
        .collect();
    v.sort_by_key(|x| x.0);
    v
}

/// 这种自动任务要不要做的标记；不是执行线程做的种类是 `None`。
fn flag(st: &mut Wanted, kind: Kind) -> Option<&mut bool> {
    match kind {
        Kind::Reconcile => Some(&mut st.reconcile),
        Kind::Evict => Some(&mut st.evict),
        Kind::Reclaim => Some(&mut st.reclaim),
        Kind::Recheck => Some(&mut st.recheck),
        Kind::Snapshot => Some(&mut st.snapshot),
        Kind::Check => Some(&mut st.check),
        Kind::Rewrite => Some(&mut st.rewrite),
        Kind::Merge => Some(&mut st.merge),
        Kind::ResumeRepair
        | Kind::PeriodicCheck
        | Kind::Compact
        | Kind::ApplyRules
        | Kind::DeleteWaiting
        | Kind::Benchmark => None,
    }
}

/// 这种自动任务有没有要做的（调和还看有没有 blob 等着重新规划）。
fn wanted(st: &mut Wanted, kind: Kind) -> bool {
    (kind == Kind::Reconcile && st.invalidated) || flag(st, kind).is_some_and(|f| *f)
}

/// 记下这种任务要做。
fn mark(st: &mut Wanted, kind: Kind) {
    if let Some(f) = flag(st, kind) {
        *f = true;
    }
}

/// 重写副本被用户取消之后，或者只剩打不开的，过多久自己再看一次。
const REWRITE_AFTER_CANCEL: Duration = Duration::from_secs(3600);
/// 一份也没有重写成（没有空间、旧的有问题）时，过多久再试：等旧的文件回收、检查修复。
const REWRITE_RETRY: Duration = Duration::from_secs(300);
/// 加密的收尾多久做一次；存储位置的状态、写入用的密钥变了就马上做。
const UPKEEP_EVERY: Duration = Duration::from_secs(60);

/// 恢复之后的检查被取消或者没做成，过多久自己再试。
const RECOVERY_CHECK_RETRY: Duration = Duration::from_secs(3600);

/// 恢复后保护（见 [`crate::recovery`]）期间，看着什么时候该再做一次整体检查。
#[derive(Default)]
struct RecoveryWatch {
    /// 现在在线的存储位置，和看到它上线的时间（毫秒；启动时已经接上的，是启动后第一次看的时间）。
    online: BTreeMap<LocationId, u64>,
    /// 这次运行里上一次要求检查的时间（毫秒）。
    tried: Option<u64>,
}

/// 上一次检查 `c` 没查全的存储位置里，在它开始之后才上线的（那次可能没有查到它）中最晚的一个是
/// 什么时候上线的；没有是 `None`。
fn came_online_since(c: &HoldCheck, online: &BTreeMap<LocationId, u64>) -> Option<u64> {
    c.missing
        .iter()
        .filter_map(|l| online.get(l).copied())
        .filter(|at| *at >= c.started_ms)
        .max()
}

impl RecoveryWatch {
    /// 现在该不该做：恢复之后还没有做完过检查的（被取消、没做成的过一会儿再试）；做完过、但有没查全
    /// 的存储位置的，其中有一个在那次检查开始之后上线（或者这次启动时已经接上）就再做一次。一直
    /// 在线、只是有副本读不出来的，隔 `gap` 才再做一次：整体检查要读出全部副本。
    fn due(&mut self, layer: &DataLayer, view: &dyn Locations, gap: Duration) -> bool {
        let now = now_ms();
        self.online = view
            .locations()
            .into_iter()
            // 待启用的不查，启用时算刚上线。
            .filter(|l| l.observed == ObservedState::Online && l.desired != DesiredState::Pending)
            .map(|l| (l.id, self.online.get(&l.id).copied().unwrap_or(now)))
            .collect();
        let hold = match layer.recovery_hold() {
            Ok(Some(h)) => h,
            // 没有保护（解除了），还有没查过的存储位置：它在线就查。读过、有副本读不出来的隔 `gap` 再查。
            Ok(None) => {
                let marks = crate::unchecked::all(layer.meta()).unwrap_or_default();
                let due = marks.iter().any(|u| {
                    let since = |t: u64| now.saturating_sub(t);
                    let Some(at) = self.online.get(&u.location).copied() else {
                        return false;
                    };
                    let waited =
                        |d: Duration| self.tried.is_none_or(|t| since(t) >= d.as_millis() as u64);
                    match u.read_at_ms {
                        None => self.tried < Some(at) || waited(RECOVERY_CHECK_RETRY),
                        Some(t) => since(t) >= gap.as_millis() as u64 && waited(gap),
                    }
                });
                if due || marks.is_empty() {
                    self.tried = due.then_some(now);
                }
                return due;
            }
            Err(_) => {
                self.tried = None;
                return false;
            }
        };
        let waited = |d: Duration| {
            self.tried
                .is_none_or(|t| now.saturating_sub(t) >= d.as_millis() as u64)
        };
        let due = match &hold.checked {
            None => waited(RECOVERY_CHECK_RETRY),
            Some(c) => {
                came_online_since(c, &self.online)
                    .is_some_and(|at| self.tried < Some(at) || waited(RECOVERY_CHECK_RETRY))
                    || (c.missing.iter().any(|l| self.online.contains_key(l))
                        && now.saturating_sub(c.at_ms) >= gap.as_millis() as u64
                        && waited(gap))
            }
        };
        if due {
            self.tried = Some(now);
        }
        due
    }
}

/// 记下一种定期任务的安排：`every` 之后再做。
fn schedule(tasks: &Tasks, kind: Kind, every: Duration) {
    let every_ms = every.as_millis() as u64;
    tasks.set_schedule(Schedule {
        kind,
        every_ms,
        next_at_ms: now_ms().saturating_add(every_ms),
    });
}

impl Maintainer {
    pub fn start(
        layer: Arc<DataLayer>,
        stores: impl Fn() -> Vec<Arc<ManagedStore>> + Send + 'static,
        view: Arc<dyn Locations>,
        tasks: Arc<Tasks>,
        opts: MaintenanceOptions,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        let on_event = Arc::new(on_event);
        // 别处（修复之后）请求尽快做的任务，和到时候的一样交给执行线程。
        {
            let shared = shared.clone();
            tasks.set_requester(Some(Arc::new(move |kind| {
                let mut st = shared.lock();
                if let Some(f) = flag(&mut st, kind) {
                    *f = true;
                    shared.cv.notify_all();
                }
            })));
        }
        {
            let tasks = Arc::downgrade(&tasks);
            layer.set_merge_keeper(Some(Arc::new(move || {
                let running = tasks.upgrade().map(|t| t.running()).unwrap_or_default();
                let paused = |t: &Arc<Task>| t.kind == Kind::Merge && t.paused();
                match running.iter().any(paused) {
                    true => Keeper::Paused,
                    false => Keeper::Ready,
                }
            })));
        }
        // 一开始先不做：和以前一样，过了间隔才第一次调和、淘汰、回收。
        schedule(&tasks, Kind::Reconcile, opts.reconcile_every);
        schedule(&tasks, Kind::Evict, opts.reclaim_every);
        schedule(&tasks, Kind::Reclaim, opts.reclaim_every);
        let ticker = {
            let (shared, layer, tasks, on_event) = (
                shared.clone(),
                layer.clone(),
                tasks.clone(),
                on_event.clone(),
            );
            std::thread::spawn(move || {
                let mut last_sig = signature(view.as_ref());
                let mut last_reconcile = Instant::now();
                let mut last_reclaim = Instant::now();
                let mut last_evict = Instant::now();
                // 上一次看到的触到保留空间的存储位置：新触到的马上淘汰缓存副本腾空间，不等定期的。
                let mut last_hit: Vec<LocationId> = Vec::new();
                let mut recovery = RecoveryWatch::default();
                // 到时候了、还没交给执行线程的；中途崩溃时留到下一轮。
                let mut due = BTreeSet::new();
                let patrol = || {
                    while !shared.stopped_after(opts.probe_every) {
                        // 在线的核对身份标记、重新查一次空间（保留空间的判断要用），离线的看是不是又
                        // 能访问了。都在后台做，不等：一个存储位置卡住不耽误这里。用完一个放开一个
                        // 句柄，不多占着正在下线的。
                        for s in stores() {
                            s.check_in_background();
                        }
                        let sig = signature(view.as_ref());
                        let changed = sig != last_sig;
                        if changed {
                            last_sig = sig;
                            on_event(Event::ViewChanged);
                        }
                        // 设置改了（可能是别的进程改的）要求尽快全量调和：和到时候的一样做，
                        // 做完才清掉请求。已经有调和在做或排着时不再叫：它开始之后才来的请求
                        // 留着，它做完之后这里再看到。
                        let reconciling = shared.lock().reconcile
                            || tasks.running().iter().any(|t| t.kind == Kind::Reconcile);
                        let requested = !reconciling && layer.full_reconcile_requested();
                        if changed || last_reconcile.elapsed() >= opts.reconcile_every || requested
                        {
                            last_reconcile = Instant::now();
                            schedule(&tasks, Kind::Reconcile, opts.reconcile_every);
                            due.insert(Kind::Reconcile);
                        }
                        // 给读过的缓存副本续期；写回核对时间。
                        layer.flush_touches();
                        layer.flush_verified();
                        layer.release_idle_memory();
                        let news = layer.take_undecodable_news();
                        if !news.is_empty() {
                            on_event(Event::Undecodable(news));
                        }
                        let hit: Vec<LocationId> = view
                            .locations()
                            .into_iter()
                            .filter(|l| l.reserve_hit())
                            .map(|l| l.id)
                            .collect();
                        let newly_hit = hit.iter().any(|id| !last_hit.contains(id));
                        last_hit = hit;
                        if newly_hit || last_evict.elapsed() >= opts.reclaim_every {
                            last_evict = Instant::now();
                            schedule(&tasks, Kind::Evict, opts.reclaim_every);
                            due.insert(Kind::Evict);
                        }
                        if last_reclaim.elapsed() >= opts.reclaim_every {
                            last_reclaim = Instant::now();
                            schedule(&tasks, Kind::Reclaim, opts.reclaim_every);
                            due.insert(Kind::Reclaim);
                        }
                        // 读取时读到了损坏的副本：尽快核对。
                        if layer.has_suspects() {
                            due.insert(Kind::Recheck);
                        }
                        // 元数据库快照：按设置的间隔（可能被别处改过，每次都重新读）。还没有启用
                        // 过的存储位置时不做。
                        if opts.snapshots
                            && snapshot_due(&layer, &tasks, crate::snapshot::wanted(&*view))
                        {
                            due.insert(Kind::Snapshot);
                        }
                        // 启用、停用了加密或者换了密钥：把已有的副本换过去。
                        if layer.wants_rewrite() && !rewrite_resting(&shared, &layer) {
                            due.insert(Kind::Rewrite);
                        }
                        // 删掉了、还占着的该腾出来了；没有的话不碰存储位置。
                        if layer.wants_merge() {
                            due.insert(Kind::Merge);
                        }
                        // 元数据库是恢复出来的：自己做整体检查，查全之后恢复后保护才解除。
                        if recovery.due(&layer, view.as_ref(), opts.periodic_gap) {
                            due.insert(Kind::Check);
                        }
                        let invalidated = layer.has_invalidated();
                        if !due.is_empty() || invalidated {
                            let mut st = shared.lock();
                            if due.contains(&Kind::Check) && !st.check {
                                st.check_asked_ms = now_ms();
                            }
                            st.online_since.clone_from(&recovery.online);
                            for kind in std::mem::take(&mut due) {
                                mark(&mut st, kind);
                            }
                            st.invalidated |= invalidated;
                            shared.cv.notify_all();
                        }
                    }
                };
                keep_going("后台巡视", &shared, opts.probe_every, &*on_event, patrol);
            })
        };
        // 建排队的读缓存副本要读写存储位置：在自己的线程里做，卡住时不耽误巡视线程。
        let cacher = {
            let (shared, layer, on_event) = (shared.clone(), layer.clone(), on_event.clone());
            let every = opts.probe_every;
            std::thread::spawn(move || {
                keep_going("建读缓存副本", &shared, every, &*on_event, || {
                    while !shared.stopped_after(every) {
                        layer.run_cache_jobs(16);
                    }
                })
            })
        };
        // 加密的收尾也要读写存储位置，同样在自己的线程里做。
        let keeper = {
            let (shared, layer, on_event) = (shared.clone(), layer.clone(), on_event.clone());
            let every = opts.probe_every;
            std::thread::spawn(move || {
                keep_going("加密的收尾", &shared, every, &*on_event, || {
                    keep_encryption(&shared, &layer, every, &*on_event)
                })
            })
        };
        let checker = {
            let (shared, layer, tasks, on_event, opts) = (
                shared.clone(),
                layer.clone(),
                tasks.clone(),
                on_event.clone(),
                opts.clone(),
            );
            std::thread::spawn(move || {
                keep_going(
                    "定期检查",
                    &shared,
                    opts.periodic_poll,
                    &*on_event,
                    || periodic_checks(&shared, &layer, &tasks, &opts, &*on_event),
                );
            })
        };
        // 每种自动任务一个执行线程：一种任务被暂停、限速或者卡住时，别的种类照常做（触到保留
        // 空间时的淘汰不等暂停着的调和）。
        let workers = [
            Kind::Reconcile,
            Kind::Evict,
            Kind::Reclaim,
            Kind::Recheck,
            Kind::Snapshot,
            Kind::Check,
            Kind::Rewrite,
            Kind::Merge,
        ]
        .into_iter()
        .map(|kind| {
            let (shared, layer, tasks, on_event) = (
                shared.clone(),
                layer.clone(),
                tasks.clone(),
                on_event.clone(),
            );
            let probe_every = opts.probe_every;
            std::thread::spawn(move || {
                let what = kind.label();
                keep_going(what, &shared, probe_every, &*on_event, || {
                    auto_worker(kind, &shared, &layer, &tasks, probe_every, &*on_event)
                })
            })
        })
        .collect();
        Maintainer {
            shared,
            layer,
            tasks,
            ticker: Some(ticker),
            workers,
            checker: Some(checker),
            cacher: Some(cacher),
            keeper: Some(keeper),
            stop_timeout: opts.stop_timeout,
        }
    }

    /// 不再开始新的任务，进行中的要求停下；不等。之后还要用 [`stop`](Self::stop)。存储位置的定期
    /// 核对也随之停了，要接着核对的自己做。
    pub fn request_stop(&self) {
        let mut st = self.shared.lock();
        st.stop = true;
        for t in st.current.iter().chain(st.checking.iter()) {
            t.request_cancel();
        }
        self.shared.cv.notify_all();
    }

    /// 停止：取消正在做的任务，等各线程结束。有线程一直不结束（卡在没有回应的存储位置里）时
    /// 等满 [`MaintenanceOptions::stop_timeout`] 就不再等，返回假；没做完的下次启动后照常再做。
    pub fn stop(mut self) -> bool {
        self.shutdown()
    }

    fn shutdown(&mut self) -> bool {
        self.tasks.set_requester(None);
        self.layer.set_merge_keeper(None);
        self.request_stop();
        let joined = self.ticker.is_some();
        let mut left: Vec<_> = [
            self.ticker.take(),
            self.checker.take(),
            self.cacher.take(),
            self.keeper.take(),
        ]
        .into_iter()
        .flatten()
        .chain(std::mem::take(&mut self.workers))
        .collect();
        let deadline = Instant::now() + self.stop_timeout;
        loop {
            left.retain(|h| !h.is_finished());
            if left.is_empty() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if joined {
            self.layer.persist_notes();
        }
        left.is_empty()
    }
}

/// 一种自动任务的执行线程：等到这种任务要做（到时候了，或者别处请求），登记成常驻进程发起的
/// 后台任务并做完。同组的任务在跑（多半是手动开始的）时这一次先不做，过 `probe_every` 再试。
fn auto_worker(
    kind: Kind,
    shared: &Shared,
    layer: &DataLayer,
    tasks: &Tasks,
    probe_every: Duration,
    on_event: &(dyn Fn(Event) + Send + Sync),
) {
    // 上一次因为同组的任务在跑而没做：过一会儿再试，不必等巡视线程再叫。
    let mut retry = false;
    loop {
        let (task, only_invalidated) = {
            let guard = shared.lock();
            let mut guard = if retry {
                // 留着没做的不算新的请求：等满这一段时间（或者要停止）再试。
                shared
                    .cv
                    .wait_timeout_while(guard, probe_every, |s| !s.stop)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            } else {
                shared
                    .cv
                    .wait_while(guard, |s| !s.stop && !wanted(s, kind))
                    .unwrap_or_else(|e| e.into_inner())
            };
            retry = false;
            if guard.stop {
                break;
            }
            let Some(f) = flag(&mut guard, kind) else {
                return;
            };
            let full = std::mem::take(f);
            // 调和：没有要全量调和、只有 blob 等着重新规划时，只调和它们；全量调和会把它们
            // 一起做掉。
            let only_invalidated = kind == Kind::Reconcile && !full && guard.invalidated;
            if kind == Kind::Reconcile {
                guard.invalidated = false;
            }
            if !full && !only_invalidated {
                continue;
            }
            // 快照：巡视线程叫了之后可能已经做过一次（手动的刚做完），不再到期就不做。
            if kind == Kind::Snapshot
                && !crate::snapshot::due_at(layer)
                    .ok()
                    .flatten()
                    .is_some_and(|next| next <= now_ms())
            {
                continue;
            }
            // 恢复之后的检查：等着的时候已经做完了一次（比如用户手动的），就不用再做；做着的时候
            // 又有没查全的存储位置上线的除外。
            if kind == Kind::Check
                && match layer.recovery_hold().ok().flatten() {
                    Some(h) => h.checked.is_some_and(|c| {
                        c.at_ms >= guard.check_asked_ms
                            && came_online_since(&c, &guard.online_since).is_none()
                    }),
                    None => crate::unchecked::all(layer.meta())
                        .unwrap_or_default()
                        .iter()
                        .all(|u| u.read_at_ms.is_some_and(|t| t >= guard.check_asked_ms)),
                }
            {
                continue;
            }
            // 登记和记下“正在做”在同一把锁里，停止时一定取消得到它。
            match tasks.begin(kind, Origin::Auto) {
                Ok(t) => {
                    guard.current.push(t.task().clone());
                    (t, only_invalidated)
                }
                Err(_) => {
                    // 同组的任务在跑：等它结束再做这一次。
                    if only_invalidated {
                        guard.invalidated = true;
                    } else {
                        mark(&mut guard, kind);
                    }
                    retry = true;
                    continue;
                }
            }
        };
        let id = task.id;
        // 一个任务异常退出不连累这个线程：之后照常做。登记处里它记成失败（见 `Running` 被丢掉时）。
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let mut progress = |done, total| task.progress(done, total);
            if only_invalidated {
                layer
                    .reconcile_invalidated_with(&mut progress)
                    .map(Report::Reconcile)
            } else if kind == Kind::Check {
                // 自己发起的整体检查只有恢复之后的那一种。
                layer
                    .check_after_recovery_with(&mut progress)
                    .map(Report::Check)
            } else if kind == Kind::Snapshot {
                crate::snapshot::take_with(layer, true, &mut progress).map(Report::Snapshot)
            } else if kind == Kind::Merge {
                layer
                    .merge_with(MergeAsk::Due, &mut progress)
                    .map(Report::Merge)
            } else {
                crate::tasks::execute(layer, kind, &mut progress)
            }
        }));
        let result = match result {
            Ok(result) => {
                task.end(&result);
                Ok(result)
            }
            Err(_) => {
                drop(task);
                Err(crate::tasks::ABORTED)
            }
        };
        {
            // 先查再拿锁：拿着它时不等元数据库。
            let keys = (kind == Kind::Rewrite).then(|| layer.write_keys());
            let mut st = shared.lock();
            st.current.retain(|t| t.id != id);
            if let Some(keys) = keys {
                let rest = match &result {
                    Ok(Ok(Report::Rewrite(r))) if r.cancelled => Some(REWRITE_AFTER_CANCEL),
                    Ok(Ok(Report::Rewrite(r))) if r.rewritten > 0 => None,
                    // 剩下的只是打不开的，等用户找到主密钥。
                    Ok(Ok(Report::Rewrite(r))) if r.no_key > 0 && r.damaged + r.failed == 0 => {
                        Some(REWRITE_AFTER_CANCEL)
                    }
                    _ => Some(REWRITE_RETRY),
                };
                st.rewrite_rest = rest.map(|d| (Instant::now() + d, keys));
            }
        }
        let what = kind.label();
        let Ok(result) = result else {
            on_event(Event::Crashed(format!("{what}：{}", crate::tasks::ABORTED)));
            continue;
        };
        on_event(match result {
            Ok(Report::Reconcile(r)) => Event::Reconciled(r),
            Ok(Report::Evict(r)) => Event::Evicted(r),
            Ok(Report::Reclaim(r)) => Event::Reclaimed(r),
            Ok(Report::Recheck(r)) => Event::Rechecked(r),
            Ok(Report::Snapshot(r)) => Event::Snapshot(r),
            Ok(Report::Check(r)) => Event::Checked(r),
            Ok(Report::Rewrite(r)) => Event::Rewritten(r),
            Ok(Report::Merge(r)) => Event::Merged(r),
            Ok(
                Report::ResumeRepair(_)
                | Report::PeriodicCheck(_)
                | Report::Compact(_)
                | Report::ApplyRules(_)
                | Report::DeleteWaiting(_)
                | Report::Benchmark(_),
            ) => {
                unreachable!("执行线程不做这些")
            }
            Err(e) => Event::Failed(format!("{what}：{e}")),
        });
    }
}

/// 重写副本这时先歇着（见 [`Wanted::rewrite_rest`]）；写入用的密钥又变了的不歇。
fn rewrite_resting(shared: &Shared, layer: &DataLayer) -> bool {
    let rest = shared.lock().rewrite_rest.clone();
    rest.is_some_and(|(until, keys)| Instant::now() < until && layer.write_keys() == keys)
}

/// 加密的收尾的线程：每隔一会儿，或者存储位置的状态、写入用的密钥变了，做一次
/// [`crate::encryption::upkeep`]。同样的错误只说一次。
fn keep_encryption(
    shared: &Shared,
    layer: &DataLayer,
    every: Duration,
    on_event: &(dyn Fn(Event) + Send + Sync),
) {
    /// 各存储位置写入用的密钥，和在不在线。
    type Seen = Vec<(LocationId, KeyId, bool)>;
    let mut last: Option<(Instant, Seen)> = None;
    let mut said = Vec::new();
    while !shared.stopped_after(every) {
        let online: Vec<LocationId> = layer
            .location_view()
            .iter()
            .filter(|l| l.available())
            .map(|l| l.id)
            .collect();
        let now: Vec<_> = layer
            .write_keys()
            .into_iter()
            .map(|(l, k)| (l, k, online.contains(&l)))
            .collect();
        let due = last
            .as_ref()
            .is_none_or(|(at, was)| at.elapsed() >= UPKEEP_EVERY || *was != now);
        if !due {
            continue;
        }
        last = Some((Instant::now(), now));
        let problems = crate::encryption::upkeep(layer);
        for (what, why) in &problems {
            if !said.contains(&(what.clone(), why.clone())) {
                on_event(Event::Failed(format!("{what}：{why}")));
            }
        }
        said = problems;
    }
}

/// 更新元数据库快照的排程，返回现在是不是该做了。不定期做时、还没有存储位置（`any` 是假）时去掉排程。
fn snapshot_due(layer: &DataLayer, tasks: &Tasks, any: bool) -> bool {
    let meta = layer.meta();
    let (true, Ok(Some(next)), Ok(every)) = (
        any,
        crate::snapshot::due_at(layer),
        crate::snapshot::every(meta),
    ) else {
        tasks.remove_schedule(Kind::Snapshot);
        return false;
    };
    let now = now_ms();
    tasks.set_schedule(Schedule {
        kind: Kind::Snapshot,
        every_ms: every.value.api_ms(),
        // 从来没做过（0）的写成现在：已经到期。
        next_at_ms: if next == 0 { now } else { next },
    });
    next <= now && !tasks.running().iter().any(|t| t.kind == Kind::Snapshot)
}

/// 定期检查的线程：每隔 `periodic_poll` 看一次在线的存储位置上有没有到期的副本，有、并且离
/// 上一轮结束已经过了 `periodic_gap`，就做一轮（常驻进程发起的后台任务）。同组的任务（检查、
/// 继续修复、读到损坏之后的核对）正在进行时这次不做，下次再看。也在登记处记下下一轮的时间。
fn periodic_checks(
    shared: &Shared,
    layer: &DataLayer,
    tasks: &Tasks,
    opts: &MaintenanceOptions,
    on_event: &(dyn Fn(Event) + Send + Sync),
) {
    let gap = opts.periodic_gap.as_millis() as u64;
    // 上一轮结束（做完或被取消）的时间：做完的记在元数据库里，重启之后也算。
    let mut last_end = layer
        .last_periodic_check()
        .ok()
        .flatten()
        .map_or(0, |c| c.at_ms);
    while !shared.stopped_after(opts.periodic_poll) {
        let Some((due, next)) = periodic_schedule(layer, tasks, last_end, gap, on_event) else {
            continue;
        };
        if next > now_ms() || due.count == 0 {
            continue;
        }
        let task = {
            let mut st = shared.lock();
            if st.stop {
                break;
            }
            match tasks.begin(Kind::PeriodicCheck, Origin::Auto) {
                Ok(t) => {
                    st.checking = Some(t.task().clone());
                    t
                }
                // 同组的任务在跑：下次再看。
                Err(_) => continue,
            }
        };
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            crate::tasks::execute(layer, Kind::PeriodicCheck, &mut |done, total| {
                task.progress(done, total)
            })
        }));
        let result = match result {
            Ok(result) => {
                task.end(&result);
                Ok(result)
            }
            Err(_) => {
                drop(task);
                Err(crate::tasks::ABORTED)
            }
        };
        shared.lock().checking = None;
        last_end = now_ms();
        // 马上更新排程，不等下一次查看：界面上的“下一轮”不该停在刚做完的这一轮。
        periodic_schedule(layer, tasks, last_end, gap, on_event);
        on_event(match result {
            Ok(Ok(Report::PeriodicCheck(r))) => Event::PeriodicChecked(r),
            Ok(Ok(_)) => unreachable!("只做定期检查"),
            Ok(Err(e)) => Event::Failed(format!("定期检查：{e}")),
            Err(e) => Event::Crashed(format!("定期检查：{e}")),
        });
    }
}

/// 看看现在有多少到期的副本，更新定期检查的排程。没有要定期检查的副本时去掉排程，
/// 返回 `None`；否则返回到期的情况和下一轮最早什么时候开始（离上一轮结束至少 `gap`）。
fn periodic_schedule(
    layer: &DataLayer,
    tasks: &Tasks,
    last_end: u64,
    gap: u64,
    on_event: &(dyn Fn(Event) + Send + Sync),
) -> Option<(crate::data::PeriodicDue, u64)> {
    let due = match layer.periodic_due() {
        Ok(d) => d,
        Err(e) => {
            on_event(Event::Failed(format!("定期检查：{e}")));
            return None;
        }
    };
    let Some(next) = due.next_at else {
        // 没有要定期检查的副本（都不定期检查、离线，或者还没有数据）。
        tasks.remove_schedule(Kind::PeriodicCheck);
        return None;
    };
    let every = crate::periodic::global(layer.meta())
        .ok()
        .flatten()
        .unwrap_or(crate::periodic::BUILTIN);
    let next = next.max(last_end.saturating_add(gap));
    tasks.set_schedule(Schedule {
        kind: Kind::PeriodicCheck,
        every_ms: every.api_ms(),
        next_at_ms: next,
    });
    Some((due, next))
}

impl Drop for Maintainer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::SystemClock;
    use crate::data::{Options, VerifyRuns};
    use crate::meta::Meta;
    use crate::placement::{LocationInfo, Policy, ReplicaRequirementClause, Selector};
    use crate::storage::ObjectStore;
    use crate::storage::managed::{Health, ManagedOptions};
    use crate::storage::memory::{Control, MemoryStore, Op};

    struct HealthView(Mutex<Vec<(LocationId, Arc<Health>)>>);

    impl Locations for HealthView {
        fn locations(&self) -> Vec<LocationInfo> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(id, h)| {
                    let mut l = LocationInfo::new(*id, "x");
                    l.observed = if h.online() {
                        ObservedState::Online
                    } else {
                        ObservedState::Offline
                    };
                    l
                })
                .collect()
        }
    }

    type Rig = (
        Arc<DataLayer>,
        Vec<Arc<ManagedStore>>,
        Vec<Control>,
        Arc<HealthView>,
        Arc<Mutex<Policy>>,
    );

    fn setup(n: usize, copies: usize) -> Rig {
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.init(16, 0).unwrap();
        let opts = ManagedOptions {
            fail_threshold: 1,
            ..Default::default()
        };
        let mut stores: Vec<(LocationId, Arc<dyn ObjectStore>)> = Vec::new();
        let mut managed = Vec::new();
        let mut controls = Vec::new();
        let mut health = Vec::new();
        for i in 0..n {
            let (s, c) = MemoryStore::standalone(None);
            let id = LocationId([i as u8 + 1; 16]);
            s.init(id).unwrap();
            let m = Arc::new(ManagedStore::new(id, Arc::new(s), opts.clone()));
            health.push((id, m.health()));
            crate::testkit::record_locations(&meta, [(id, format!("l{i}").as_str())]);
            stores.push((id, m.clone()));
            managed.push(m);
            controls.push(c);
        }
        let view = Arc::new(HealthView(Mutex::new(health)));
        let policy = Arc::new(Mutex::new(Policy::new(vec![
            ReplicaRequirementClause::n_of(copies, Selector::any()),
        ])));
        struct P(Arc<Mutex<Policy>>);
        impl crate::placement::PolicyProvider for P {
            fn policy_of(&self, _: crate::data::BlobId) -> Result<Policy, crate::data::DataError> {
                Ok(self.0.lock().unwrap().clone())
            }
        }
        let layer = DataLayer::new(
            meta,
            stores,
            Arc::new(SystemClock),
            Options {
                max_object_size: 6,
                ..Options::default()
            },
        )
        .unwrap()
        .with_policy(Arc::new(P(policy.clone())))
        .with_locations(view.clone());
        (Arc::new(layer), managed, controls, view, policy)
    }

    fn wait_for(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "等待超时：{what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_location_brought_back_online_triggers_reconcile_without_anyone_asking() {
        let (layer, managed, controls, view, policy) = setup(3, 2);
        // 第三个存储位置先离线：一次失败的调用就把它标成离线。
        controls[2].set_offline(true);
        let _ = managed[2].put(crate::storage::ObjectId([0; 16]), b"x");
        wait_for("判定离线", || {
            managed[2].health().offline_for().is_some()
        });
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"0123456789").unwrap();
        layer.flush(id).unwrap();
        // 策略提高到三份：只能放两份，等第三个存储位置。
        policy.lock().unwrap().durable_requirement =
            vec![ReplicaRequirementClause::n_of(3, Selector::any())];

        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let stores = Arc::new(Mutex::new(managed.clone()));
        let m = Maintainer::start(
            layer.clone(),
            {
                let s = stores.clone();
                move || s.lock().unwrap().clone()
            },
            view.clone(),
            Arc::new(Tasks::default()),
            MaintenanceOptions {
                probe_every: Duration::from_millis(20),
                reconcile_every: Duration::from_secs(3600),
                reclaim_every: Duration::from_secs(3600),
                ..quiet()
            },
            move |e| log.lock().unwrap().push(e),
        );
        // 又能访问了：探测发现了，但它保持离线，不往里放数据。
        controls[2].set_offline(false);
        wait_for("探测发现它又能访问了", || {
            managed[2].health().reachable()
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!managed[2].health().online());
        assert_eq!(controls[2].object_count(), 0);
        // 用户上线：换上重新接入的实例。视图变了，不用谁去叫，调和就补上第三份。
        let fresh = Arc::new(managed[2].reopened());
        layer.detach(LocationId([3; 16]));
        layer.attach(LocationId([3; 16]), fresh.clone());
        view.0.lock().unwrap()[2].1 = fresh.health();
        stores.lock().unwrap()[2] = fresh;
        wait_for("第三份副本出现", || controls[2].object_count() > 0);
        m.stop();
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, Event::ViewChanged))
        );
        assert_eq!(layer.read_at(id, 0, 10).unwrap(), b"0123456789");
    }

    /// 巡视里崩溃一次：告诉用户，之后照常巡视、调和。
    #[test]
    fn a_panic_in_the_patrol_is_reported_and_the_patrol_goes_on() {
        let (layer, managed, controls, view, policy) = setup(2, 1);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        layer.wait_background_writes();
        let events = Arc::new(Mutex::new(Vec::new()));
        let (log, rounds) = (events.clone(), std::sync::atomic::AtomicUsize::new(0));
        let m = Maintainer::start(
            layer.clone(),
            move || {
                let n = rounds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(!(2..5).contains(&n), "测试");
                managed.clone()
            },
            view,
            Arc::new(Tasks::default()),
            MaintenanceOptions {
                probe_every: Duration::from_millis(20),
                reconcile_every: Duration::from_millis(400),
                ..quiet()
            },
            move |e| log.lock().unwrap().push(e),
        );
        std::thread::sleep(Duration::from_millis(200));
        policy.lock().unwrap().durable_requirement =
            vec![ReplicaRequirementClause::n_of(2, Selector::any())];
        wait_for("崩溃之后的调和补上第二份", || {
            controls.iter().all(|c| c.object_count() == 1)
        });
        assert!(m.stop());
        let failed =
            |e: &&Event| matches!(e, Event::Failed(m) if m.contains("巡视") && m.contains("测试"));
        // 接连几次一样的只说一次。
        assert_eq!(events.lock().unwrap().iter().filter(failed).count(), 1);
    }

    #[test]
    fn a_hung_location_holds_up_neither_the_loop_nor_stopping() {
        let (layer, managed, controls, view, _policy) = setup(2, 1);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        layer.wait_background_writes();
        // 第一个存储位置卡住：什么调用都不返回。
        for op in [Op::Put, Op::Get, Op::Delete, Op::Stat, Op::Identity] {
            controls[0].hold(op);
        }
        // 删掉文件：回收要在它上面删，会卡住。
        layer.delete(id).unwrap();
        layer
            .meta()
            .with(|c| {
                c.execute(
                    "INSERT OR REPLACE INTO reclaim_queue(object_id, location_id, due_at, claimed)
                     VALUES(x'00112233445566778899aabbccddeeff', ?1, 0, 0)",
                    rusqlite::params![[1u8; 16].as_slice()],
                )?;
                Ok(())
            })
            .unwrap();
        let m = Maintainer::start(
            layer,
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            Arc::new(Tasks::default()),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_secs(3600),
                reclaim_every: Duration::from_millis(20),
                stop_timeout: Duration::from_millis(300),
                ..Default::default()
            },
            |_| {},
        );
        // 巡视照常：另一个存储位置丢了、又接回来，都看得到。
        // 第一个卡着三个调用：读身份标记、查空间、回收的删除。
        controls[0].wait_held(3);
        controls[1].set_offline(true);
        wait_for("第二个判定离线", || {
            managed[1].health().offline_for().is_some()
        });
        controls[1].set_offline(false);
        wait_for("第二个又能访问了", || {
            managed[1].health().reachable()
        });
        let started = Instant::now();
        assert!(!m.stop(), "回收的线程还卡着");
        assert!(started.elapsed() < Duration::from_secs(5));
        for op in [Op::Put, Op::Get, Op::Delete, Op::Stat, Op::Identity] {
            controls[0].release(op);
        }
    }

    #[test]
    fn periodic_reconcile_and_reclaim_run_and_stop_cleanly() {
        let (layer, managed, _controls, view, _policy) = setup(2, 1);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        let count = Arc::new(Mutex::new((0, 0)));
        let c = count.clone();
        let m = Maintainer::start(
            layer,
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            Arc::new(Tasks::default()),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_millis(30),
                reclaim_every: Duration::from_millis(30),
                ..quiet()
            },
            move |e| match e {
                Event::Reconciled(_) => c.lock().unwrap().0 += 1,
                Event::Reclaimed(_) => c.lock().unwrap().1 += 1,
                _ => {}
            },
        );
        wait_for("定期任务运行", || {
            let c = count.lock().unwrap();
            c.0 >= 2 && c.1 >= 2
        });
        let t = Instant::now();
        m.stop();
        assert!(t.elapsed() < Duration::from_secs(1), "停止要及时");
    }

    /// 写一个分成几个 object 的文件，然后把策略提高到三份：调和要复制好几次。
    fn needs_copies(layer: &DataLayer, policy: &Mutex<Policy>) -> crate::data::BlobId {
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"0123456789abcdefghij").unwrap();
        layer.flush(id).unwrap();
        policy.lock().unwrap().durable_requirement =
            vec![ReplicaRequirementClause::n_of(3, Selector::any())];
        id
    }

    /// 默认的选项，只是不做元数据库快照：这里的测试看的是别的任务。
    fn quiet() -> MaintenanceOptions {
        MaintenanceOptions {
            snapshots: false,
            ..Default::default()
        }
    }

    fn fast() -> MaintenanceOptions {
        MaintenanceOptions {
            probe_every: Duration::from_millis(10),
            reconcile_every: Duration::from_millis(10),
            reclaim_every: Duration::from_secs(3600),
            ..quiet()
        }
    }

    #[test]
    fn a_due_metadata_snapshot_is_taken_once_and_scheduled_after_the_interval() {
        let (layer, managed, _controls, view, _) = setup(2, 1);
        let tasks = Arc::new(Tasks::default());
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            MaintenanceOptions {
                snapshots: true,
                ..fast()
            },
            |_| {},
        );
        wait_for("从来没做过：马上做一次", || {
            tasks
                .finished()
                .iter()
                .any(|f| f.kind == Kind::Snapshot && f.origin == Origin::Auto && f.ok)
        });
        // 做完之后排到间隔之后，不再马上做。
        std::thread::sleep(Duration::from_millis(200));
        let done = tasks
            .finished()
            .iter()
            .filter(|f| f.kind == Kind::Snapshot)
            .count();
        assert_eq!(done, 1);
        let s = tasks
            .schedules()
            .into_iter()
            .find(|s| s.kind == Kind::Snapshot)
            .unwrap();
        assert_eq!(s.every_ms, crate::snapshot::BUILTIN_EVERY.api_ms());
        assert!(s.next_at_ms > now_ms() + 5 * 3600 * 1000);
        // 关掉之后不再排。
        crate::snapshot::set_every(layer.meta(), Some(crate::snapshot::Every::Off)).unwrap();
        wait_for("排程去掉", || {
            !tasks.schedules().iter().any(|s| s.kind == Kind::Snapshot)
        });
        m.stop();
        for s in &managed {
            assert_eq!(s.list_snapshots().unwrap().len(), 1);
        }
    }

    #[test]
    fn the_automatic_reconcile_is_listed_and_the_rest_of_the_loop_keeps_going() {
        let (layer, managed, controls, view, policy) = setup(3, 1);
        let id = needs_copies(&layer, &policy);
        // 往第三个存储位置的写入停住：调和卡在第一次复制上。
        controls[2].hold(Op::Put);
        let tasks = Arc::new(Tasks::default());
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            fast(),
            |_| {},
        );
        controls[2].wait_held(1);
        let running = tasks.running();
        assert_eq!(running.len(), 1);
        assert_eq!(
            (running[0].kind, running[0].origin),
            (Kind::Reconcile, Origin::Auto)
        );
        assert!(running[0].total() >= 3, "按 object 报进度");
        // 手动开始的调和和它撞上，被拒绝。
        assert!(tasks.begin(Kind::Reconcile, Origin::Manual).is_err());
        // 巡视照常进行：记下的核对时间被写回元数据库。
        let run = VerifyRuns::default().begin(&layer, id).unwrap().unwrap();
        assert!(run.step(&layer));
        wait_for("核对时间写回", || {
            layer.tile_detail(id, 0).unwrap().objects[0].replicas[0]
                .verified_at
                .is_some()
        });
        assert_eq!(tasks.running().len(), 1, "调和还卡着");
        controls[2].release(Op::Put);
        wait_for("调和做完", || {
            tasks
                .finished()
                .iter()
                .any(|f| f.kind == Kind::Reconcile && f.origin == Origin::Auto && f.ok)
        });
        m.stop();
        assert_eq!(controls[2].object_count(), controls[0].object_count());
    }

    /// 视图：`full` 置上之后第一个存储位置触到保留空间。
    struct Full(Arc<HealthView>, Arc<std::sync::atomic::AtomicBool>);

    impl Locations for Full {
        fn locations(&self) -> Vec<LocationInfo> {
            let mut v = self.0.locations();
            if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                v[0].reserve = 1;
                v[0].free = Some(0);
            }
            v
        }
    }

    #[test]
    fn a_paused_automatic_reconcile_does_not_hold_up_eviction_or_reclaim() {
        let (layer, managed, controls, view, policy) = setup(3, 1);
        needs_copies(&layer, &policy);
        controls[2].hold(Op::Put);
        let full = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tasks = Arc::new(Tasks::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            Arc::new(Full(view, full.clone())),
            tasks.clone(),
            fast(),
            move |e| log.lock().unwrap().push(e),
        );
        // 自动的调和卡在第一次复制上时暂停它，放开之后它停在两份之间。
        controls[2].wait_held(1);
        let reconcile = tasks.running()[0].clone();
        assert_eq!(reconcile.kind, Kind::Reconcile);
        tasks.pause(reconcile.id, true).unwrap();
        controls[2].release(Op::Put);
        let count = |f: fn(&Event) -> bool| events.lock().unwrap().iter().filter(|e| f(e)).count();
        // 触到保留空间：马上淘汰缓存副本，不等暂停着的调和。
        full.store(true, std::sync::atomic::Ordering::SeqCst);
        wait_for("触到保留空间时淘汰", || {
            count(|e| matches!(e, Event::Evicted(_))) > 0
        });
        // 回收也照常做。
        tasks.request(Kind::Reclaim);
        wait_for("回收", || count(|e| matches!(e, Event::Reclaimed(_))) > 0);
        assert!(
            tasks
                .running()
                .iter()
                .any(|t| t.id == reconcile.id && t.paused())
        );
        assert_eq!(count(|e| matches!(e, Event::Reconciled(_))), 0);
        // 继续之后调和做完。
        tasks.pause(reconcile.id, false).unwrap();
        wait_for("调和做完", || {
            count(|e| matches!(e, Event::Reconciled(_))) > 0
        });
        m.stop();
    }

    #[test]
    fn a_requested_full_reconcile_runs_soon_and_clears_the_request() {
        let (layer, managed, controls, view, policy) = setup(3, 1);
        needs_copies(&layer, &policy);
        let tasks = Arc::new(Tasks::default());
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_secs(3600),
                reclaim_every: Duration::from_secs(3600),
                ..quiet()
            },
            |_| {},
        );
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(controls[2].object_count(), 0, "没有请求时等定期的");
        // 别的连接（例如命令行改了设置）记下的请求也看得到。
        layer
            .meta()
            .with(|c| crate::data::request_full_reconcile(c))
            .unwrap();
        wait_for("调和做完", || {
            controls[2].object_count() == controls[0].object_count()
                && !layer.full_reconcile_requested()
        });
        m.stop();
    }

    #[test]
    fn an_invalidated_blob_is_replanned_soon_and_only_it() {
        let (layer, managed, _controls, view, policy) = setup(3, 1);
        let a = layer.create().unwrap();
        layer.write_at(a, 0, b"0123456789").unwrap();
        layer.flush(a).unwrap();
        let b = needs_copies(&layer, &policy);
        let tasks = Arc::new(Tasks::default());
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_secs(3600),
                reclaim_every: Duration::from_secs(3600),
                ..quiet()
            },
            |_| {},
        );
        layer.invalidate(&[b]);
        wait_for("重新规划", || {
            !layer.has_invalidated() && tasks.running().is_empty()
        });
        let count = |blob| {
            layer
                .tile_detail(blob, 0)
                .unwrap()
                .objects
                .iter()
                .map(|o| o.replicas.len())
                .collect::<Vec<_>>()
        };
        assert!(count(b).iter().all(|n| *n == 3), "{:?}", count(b));
        assert!(count(a).iter().all(|n| *n == 1), "别的 blob 等全量调和");
        assert!(tasks.finished().iter().any(|f| f.kind == Kind::Reconcile));
        m.stop();
    }

    #[test]
    fn a_reconcile_waits_for_a_manual_one_of_the_same_kind_and_then_runs() {
        let (layer, managed, _controls, view, policy) = setup(3, 1);
        needs_copies(&layer, &policy);
        let tasks = Arc::new(Tasks::default());
        // 手动开始的调和还没结束。
        let manual = tasks.begin(Kind::Reconcile, Origin::Manual).unwrap();
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            fast(),
            |_| {},
        );
        std::thread::sleep(Duration::from_millis(100));
        assert!(tasks.finished().is_empty(), "同种任务在跑，不做");
        assert_eq!(tasks.running().len(), 1);
        manual.end(&Ok(Report::Reconcile(
            crate::data::ReconcileReport::default(),
        )));
        wait_for("手动的结束之后自己做一次", || {
            tasks.finished().iter().any(|f| f.origin == Origin::Auto)
        });
        m.stop();
    }

    #[test]
    fn a_task_that_panics_is_recorded_and_the_loop_keeps_going() {
        let (layer, managed, _controls, view, policy) = setup(2, 1);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        // 弄坏策略的锁：调和问策略时就会异常退出。
        let p = policy.clone();
        let _ = std::thread::spawn(move || {
            let _g = p.lock().unwrap();
            panic!("弄坏策略的锁");
        })
        .join();
        assert!(policy.is_poisoned());
        let tasks = Arc::new(Tasks::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let m = Maintainer::start(
            layer,
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_millis(30),
                reclaim_every: Duration::from_millis(30),
                ..quiet()
            },
            move |e| log.lock().unwrap().push(e),
        );
        // 调和一次次异常退出，回收照样一次次做：执行线程还活着。
        wait_for("异常退出之后照常做", || {
            let e = events.lock().unwrap();
            let failed = e
                .iter()
                .filter(|e| matches!(e, Event::Crashed(m) if m.contains(crate::tasks::ABORTED)))
                .count();
            let reclaimed = e
                .iter()
                .filter(|e| matches!(e, Event::Reclaimed(_)))
                .count();
            failed >= 2 && reclaimed >= 2
        });
        m.stop();
        assert!(tasks.running().is_empty(), "异常退出的任务不留在进行中");
        assert!(
            tasks
                .finished()
                .iter()
                .any(|f| f.kind == Kind::Reconcile && !f.ok && f.message == crate::tasks::ABORTED)
        );
        // 手动开始的调和也不会被一直拒绝。
        drop(tasks.begin(Kind::Reconcile, Origin::Manual).unwrap());
    }

    #[test]
    fn stopping_cancels_a_slow_automatic_reconcile() {
        let (layer, managed, controls, view, policy) = setup(3, 1);
        needs_copies(&layer, &policy);
        // 每次调用都慢：整轮调和要好几秒。
        for c in &controls {
            c.set_delay(Duration::from_millis(100));
        }
        let tasks = Arc::new(Tasks::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let m = Maintainer::start(
            layer,
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            fast(),
            move |e| log.lock().unwrap().push(e),
        );
        wait_for("调和开始", || {
            tasks.running().iter().any(|t| t.done() >= 1)
        });
        let t = Instant::now();
        m.stop();
        assert!(t.elapsed() < Duration::from_secs(1), "停止要及时");
        // 它被取消了，记成取消的任务。
        let f = tasks.finished();
        assert!(f.iter().any(|f| f.kind == Kind::Reconcile && f.cancelled));
        assert!(tasks.running().is_empty());
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, Event::Reconciled(r) if r.cancelled))
        );
    }

    #[test]
    fn a_check_that_quarantines_starts_a_reconcile_right_away() {
        let (layer, managed, controls, view, _policy) = setup(3, 2);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        // 回报之后第二份还可能在后台写：等它写完，副本表里才有两份。
        layer.wait_background_writes();
        let object = layer.tile_detail(id, 0).unwrap().objects[0].clone();
        let bad = object.replicas[0].location;
        controls[bad.0[0] as usize - 1].overwrite_directly(object.id, b"garbage".to_vec());
        let tasks = Arc::new(Tasks::default());
        // 定期调和要一小时之后：马上出现的调和只能是检查请求的。
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_secs(3600),
                reclaim_every: Duration::from_secs(3600),
                ..quiet()
            },
            |_| {},
        );
        let r = tasks
            .run(&layer, Kind::Check, Origin::Manual)
            .unwrap()
            .unwrap();
        assert!(matches!(&r, Report::Check(c) if c.quarantined_count == 1));
        wait_for("检查之后马上调和", || {
            tasks
                .finished()
                .iter()
                .any(|f| f.kind == Kind::Reconcile && f.origin == Origin::Auto && f.ok)
        });
        m.stop();
        let now = layer.tile_detail(id, 0).unwrap().objects[0].clone();
        assert_eq!(now.replicas.len(), 2, "在第三个存储位置补了一份");
        assert!(now.replicas.iter().all(|r| r.location != bad));
        // 停止之后没有维护循环接收请求了。
        assert!(!tasks.request(Kind::Reconcile));
    }

    #[test]
    fn a_corrupt_replica_met_while_reading_is_checked_and_repaired() {
        let (layer, managed, controls, view, _policy) = setup(3, 2);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        // 回报之后第二份还可能在后台写：等它写完，副本表里才有两份。
        layer.wait_background_writes();
        let object = layer.tile_detail(id, 0).unwrap().objects[0].clone();
        // 改坏读取时先读的那一份：读照样成功（换一份读），损坏的那份记下了。
        let mut bad = None;
        for r in &object.replicas {
            let c = &controls[r.location.0[0] as usize - 1];
            let good = c.read_directly(object.id).unwrap();
            c.overwrite_directly(object.id, b"garbage".to_vec());
            assert_eq!(layer.read_at(id, 0, 6).unwrap(), b"abcdef");
            if layer.has_suspects() {
                bad = Some(r.location);
                break;
            }
            c.overwrite_directly(object.id, good);
        }
        let bad = bad.expect("读取没有碰到损坏的副本");
        let tasks = Arc::new(Tasks::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_secs(3600),
                reclaim_every: Duration::from_secs(3600),
                ..quiet()
            },
            move |e| log.lock().unwrap().push(e),
        );
        wait_for(
            "读到损坏之后核对、隔离，接着调和补齐",
            || {
                tasks
                    .finished()
                    .iter()
                    .any(|f| f.kind == Kind::Reconcile && f.origin == Origin::Auto && f.ok)
            },
        );
        m.stop();
        assert!(!layer.has_suspects());
        let f = tasks.finished();
        let recheck = f.iter().find(|f| f.kind == Kind::Recheck).unwrap();
        assert_eq!(recheck.origin, Origin::Auto);
        assert!(recheck.message.contains("隔离 1"), "{}", recheck.message);
        assert!(events.lock().unwrap().iter().any(
            |e| matches!(e, Event::Rechecked(r) if r.quarantined_count == 1 && r.corrupt.len() == 1)
        ));
        let now = layer.tile_detail(id, 0).unwrap().objects[0].clone();
        assert_eq!(now.replicas.len(), 2);
        assert!(now.replicas.iter().all(|r| r.location != bad));
    }

    #[test]
    fn a_recovered_database_is_checked_by_itself_until_every_location_was_seen() {
        let (layer, managed, controls, view, _policy) = setup(2, 1);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        controls[1].set_offline(true);
        let _ = managed[1].put(crate::storage::ObjectId([0; 16]), b"x");
        wait_for("判定离线", || {
            managed[1].health().offline_for().is_some()
        });
        crate::recovery::begin(layer.meta(), crate::recovery::Origin::Snapshot, None).unwrap();
        let tasks = Arc::new(Tasks::default());
        let checks = || {
            tasks
                .finished()
                .iter()
                .filter(|f| f.kind == Kind::Check && f.origin == Origin::Auto && f.ok)
                .count()
        };
        let stores = Arc::new(Mutex::new(managed.clone()));
        let m = Maintainer::start(
            layer.clone(),
            {
                let s = stores.clone();
                move || s.lock().unwrap().clone()
            },
            view.clone(),
            tasks.clone(),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_secs(3600),
                ..quiet()
            },
            |_| {},
        );
        wait_for("自己做一次检查", || checks() == 1);
        // 有一个没接上：保护还在，也不会一遍遍重查。
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(checks(), 1);
        let h = layer.recovery_hold().unwrap().unwrap();
        assert_eq!(h.checked.unwrap().missing, vec![LocationId([2; 16])]);
        // 用户把它上线了：再查一次，保护解除，之后不再查。
        controls[1].set_offline(false);
        let id = LocationId([2; 16]);
        let fresh = Arc::new(managed[1].reopened());
        layer.detach(id);
        layer.attach(id, fresh.clone());
        view.0.lock().unwrap()[1].1 = fresh.health();
        stores.lock().unwrap()[1] = fresh;
        wait_for("保护解除", || layer.recovery_hold().unwrap().is_none());
        wait_for("第二次检查记下", || checks() == 2);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(checks(), 2);
        m.stop();
    }

    /// 检查做到一半时上线、那次没查全的存储位置：做完之后马上再查一次，不等一天。
    #[test]
    fn a_location_brought_online_during_the_check_after_a_recovery_is_checked_again() {
        let (layer, managed, controls, view, _policy) = setup(2, 1);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        // 恢复出的副本表是旧的：唯一的副本其实已经从第一个搬到了第二个，第二个没有接入。
        let object = controls[0].object_ids()[0];
        let data = controls[0].read_directly(object).unwrap();
        controls[0].remove_directly(object);
        controls[1].overwrite_directly(object, data);
        let second = LocationId([2; 16]);
        controls[1].set_offline(true);
        let _ = managed[1].get(object);
        wait_for("判定离线", || {
            managed[1].health().offline_for().is_some()
        });
        layer.detach(second);
        crate::recovery::begin(layer.meta(), crate::recovery::Origin::Snapshot, None).unwrap();
        controls[0].hold(Op::Get);
        let m = Maintainer::start(
            layer.clone(),
            Vec::new,
            view.clone(),
            Arc::new(Tasks::default()),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_secs(3600),
                ..quiet()
            },
            |_| {},
        );
        // 检查停在读第一个上，这时用户把第二个上线了；接着在它上面找的那一次没读出来。
        controls[0].wait_held(1);
        controls[1].set_offline(false);
        controls[1].fail_next(
            Op::Get,
            crate::storage::StorageError::Transient("x".into()),
            1,
        );
        let fresh = Arc::new(managed[1].reopened());
        layer.attach(second, fresh.clone());
        view.0.lock().unwrap()[1].1 = fresh.health();
        std::thread::sleep(Duration::from_millis(100));
        controls[0].release(Op::Get);
        wait_for("保护解除", || layer.recovery_hold().unwrap().is_none());
        assert_eq!(layer.read_at(id, 0, 6).unwrap(), b"abcdef");
        m.stop();
    }

    /// 有核对时间的副本。
    fn verified(layer: &DataLayer) -> Vec<crate::storage::ObjectId> {
        layer
            .meta()
            .with(|c| {
                let mut s =
                    c.prepare("SELECT object_id FROM replica WHERE verified_at NOT NULL")?;
                let rows = s.query_map([], |r| r.get(0))?;
                Ok(rows.map(|r| crate::storage::ObjectId(r.unwrap())).collect())
            })
            .unwrap()
    }

    /// 恢复之后的检查被打断：已经核对过的记着，重新启动之后只读剩下的，读完就解除保护。
    #[test]
    fn an_interrupted_check_after_recovery_goes_on_where_it_stopped() {
        let (layer, managed, controls, view, _policy) = setup(1, 1);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, &[7; 160]).unwrap();
        layer.flush(id).unwrap();
        let total = controls[0].object_count();
        assert!(total > 24, "{total}");
        crate::recovery::begin(layer.meta(), crate::recovery::Origin::Snapshot, None).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        // 读到一半：进程这时没了，也只丢掉最近的几份。
        let mut kept = 0;
        let r = layer
            .check_with(&mut |n, _| {
                if n == 20 {
                    kept = verified(&layer).len();
                }
                n < 21
            })
            .unwrap();
        assert!(r.cancelled);
        assert!((16..=20).contains(&kept), "{kept}");
        let done = verified(&layer);
        assert_eq!(done.len(), 21, "取消时都写回");
        assert!(layer.recovery_hold().unwrap().is_some());
        // 查过的后来坏了：再读到它们就会报告出来，用来看出读了没有。
        for o in &done {
            controls[0].overwrite_directly(*o, b"broken".to_vec());
        }
        let tasks = Arc::new(Tasks::default());
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view.clone(),
            tasks.clone(),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_secs(3600),
                ..quiet()
            },
            |_| {},
        );
        wait_for("保护解除", || layer.recovery_hold().unwrap().is_none());
        m.stop();
        let last = layer.last_check().unwrap().unwrap();
        assert_eq!((last.good, last.corrupt, last.lost), (total, 0, 0));
        let f = tasks.finished();
        let check = f.iter().find(|f| f.kind == Kind::Check).unwrap();
        assert!(check.message.contains("21 份"), "{}", check.message);
        // 用户自己要求的检查全部重读。
        assert_eq!(layer.check().unwrap().corrupt.len(), done.len());
    }

    /// 能跳过的只有恢复之后确实核对通过的：恢复出的库里记着的核对时间哪怕比恢复还晚（时钟不准）也不
    /// 算；之后又查出有问题、暂缓修复的要重新读。
    #[test]
    fn only_copies_that_passed_after_the_recovery_are_skipped() {
        let (layer, _managed, controls, _view, _policy) = setup(1, 1);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdefghijkl").unwrap();
        layer.flush(id).unwrap();
        let objects = controls[0].object_ids();
        assert_eq!(objects.len(), 2);
        let sql = |s: &str, o: crate::storage::ObjectId| {
            let run = |c: &mut rusqlite::Connection| Ok(c.execute(s, [o.0.as_slice()])?);
            assert_eq!(layer.meta().with(run).unwrap(), 1);
        };
        let later = "UPDATE replica SET verified_at=4000000000000 WHERE object_id=?1";
        for o in &objects {
            sql(later, *o);
            controls[0].remove_directly(*o);
        }
        crate::recovery::begin(layer.meta(), crate::recovery::Origin::Backup, None).unwrap();
        let r = layer.check_after_recovery_with(&mut |_, _| true).unwrap();
        assert_eq!(r.missing.len(), 2);
        crate::recovery::begin(layer.meta(), crate::recovery::Origin::Backup, None).unwrap();
        // 恢复之后核对通过的。
        std::thread::sleep(Duration::from_millis(5));
        let passed = later.replace("4000000000000", &crate::util::now_ms().to_string());
        objects.iter().for_each(|o| sql(&passed, *o));
        sql(
            "INSERT INTO repair_held(object_id, location_id, reason, found_at)
             SELECT object_id, location_id, 'missing', 1 FROM replica WHERE object_id=?1",
            objects[0],
        );
        let r = layer.check_after_recovery_with(&mut |_, _| true).unwrap();
        assert_eq!(r.missing, [(objects[0], LocationId([1; 16]))]);
    }

    /// `setup` 的存储位置的记录按添加的先后列出：定期检查按记录里的周期选副本。
    fn records(layer: &DataLayer, n: usize) {
        layer
            .meta()
            .with(|c| {
                for i in 0..n {
                    c.execute(
                        "INSERT OR REPLACE INTO location(location_id, name, driver, config, created_at)
                         VALUES(?1, ?2, 'memory', '', ?3)",
                        rusqlite::params![[i as u8 + 1; 16].as_slice(), format!("l{i}"), i as i64],
                    )?;
                }
                Ok(())
            })
            .unwrap();
    }

    fn periodic_rounds(tasks: &Tasks) -> usize {
        tasks
            .finished()
            .iter()
            .filter(|f| f.kind == Kind::PeriodicCheck && f.origin == Origin::Auto && f.ok)
            .count()
    }

    #[test]
    fn due_replicas_get_a_periodic_round_and_the_next_one_waits_for_the_gap() {
        let (layer, managed, _controls, view, _policy) = setup(2, 2);
        records(&layer, 2);
        let tasks = Arc::new(Tasks::default());
        // 同组的检查在跑：定期检查不开始。
        let manual = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        layer.wait_background_writes();
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            tasks.clone(),
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_secs(3600),
                reclaim_every: Duration::from_secs(3600),
                periodic_poll: Duration::from_millis(10),
                periodic_gap: Duration::from_secs(3600),
                snapshots: false,
                ..Default::default()
            },
            |_| {},
        );
        wait_for("记下下一轮的时间", || {
            tasks
                .schedules()
                .iter()
                .any(|s| s.kind == Kind::PeriodicCheck)
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(periodic_rounds(&tasks), 0, "同组的任务在跑");
        manual.end(&Ok(Report::Check(Default::default())));
        wait_for("到期的副本做一轮", || periodic_rounds(&tasks) == 1);
        let f = tasks.finished();
        let round = f.iter().find(|f| f.kind == Kind::PeriodicCheck).unwrap();
        assert!(round.message.contains("核对 2 份"), "{}", round.message);
        assert!(
            layer.tile_detail(id, 0).unwrap().objects[0]
                .replicas
                .iter()
                .all(|r| r.verified_at.is_some())
        );
        // 新写的副本又到期了，但离上一轮不到间隔：不做。
        let id2 = layer.create().unwrap();
        layer.write_at(id2, 0, b"ghijkl").unwrap();
        layer.flush(id2).unwrap();
        layer.wait_background_writes();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(periodic_rounds(&tasks), 1);
        let next = tasks
            .schedules()
            .into_iter()
            .find(|s| s.kind == Kind::PeriodicCheck)
            .unwrap()
            .next_at_ms;
        assert!(next > now_ms() + 3000 * 1000, "下一轮在间隔之后");
        m.stop();
    }
}
