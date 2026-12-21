//! 后台任务：在常驻进程里执行的维护（调和、回收、淘汰缓存、完整性检查）的登记处。
//!
//! 进行中的任务带着进度和取消的请求；结束的任务留最近若干条。同一组的任务同时只有一个：
//! 已经有一个在跑时，再开始一个会被拒绝，不论哪一个是手动开始的、哪一个是常驻进程自己
//! 发起的。网页、命令行和常驻进程的维护循环共用一个登记处；维护循环还在这里登记它定期做的
//! 任务多久做一次、下次什么时候做。
//! 记录只在内存里，常驻进程重启后没有了；上次检查的结果由数据层记在元数据库里。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::data::{
    CheckReport, DataError, DataLayer, EvictReport, ReclaimReport, ReconcileReport, ResumeReport,
};

/// 留多少条已经结束的任务。
const KEEP_FINISHED: usize = 20;

/// 任务的种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Reconcile,
    Reclaim,
    Evict,
    Check,
    /// 照常修复一个暂停了自动修复的存储位置。要指定存储位置，不经 [`execute`] 执行。
    ResumeRepair,
    /// 读到损坏之后的核对：常驻进程核对读取时读到损坏的副本的那些 object，按检查的规则修复。
    Recheck,
    /// 一轮定期检查：常驻进程核对到期的副本，按检查的规则修复。
    PeriodicCheck,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "reconcile" => Kind::Reconcile,
            "reclaim" => Kind::Reclaim,
            "evict" => Kind::Evict,
            "check" => Kind::Check,
            "resume-repair" => Kind::ResumeRepair,
            "recheck" => Kind::Recheck,
            "periodic-check" => Kind::PeriodicCheck,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Reconcile => "reconcile",
            Kind::Reclaim => "reclaim",
            Kind::Evict => "evict",
            Kind::Check => "check",
            Kind::ResumeRepair => "resume-repair",
            Kind::Recheck => "recheck",
            Kind::PeriodicCheck => "periodic-check",
        }
    }

    /// 给人看的名字。常驻进程发起的调和叫“调和”，手动开始的叫“重新规划”。
    pub fn label(self, origin: Origin) -> &'static str {
        match (self, origin) {
            (Kind::Reconcile, Origin::Manual) => "重新规划",
            (Kind::Reconcile, Origin::Auto) => "调和",
            (Kind::Reclaim, _) => "回收",
            (Kind::Evict, _) => "淘汰缓存",
            (Kind::Check, _) => "完整性检查",
            (Kind::ResumeRepair, _) => "照常修复",
            (Kind::Recheck, _) => "读到损坏之后的核对",
            (Kind::PeriodicCheck, _) => "定期检查",
        }
    }

    /// 同一组的任务不同时跑：检查、定期检查、照常修复和读到损坏之后的核对都会隔离副本、改暂停
    /// 的状态，算一组。
    fn group(self) -> u8 {
        match self {
            Kind::Reconcile => 0,
            Kind::Reclaim => 1,
            Kind::Evict => 2,
            Kind::Check | Kind::ResumeRepair | Kind::Recheck | Kind::PeriodicCheck => 3,
        }
    }
}

/// 谁发起的任务。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// 用户手动开始的（网页、接口）。
    Manual,
    /// 常驻进程的维护循环自己发起的。
    Auto,
}

impl Origin {
    pub fn name(self) -> &'static str {
        match self {
            Origin::Manual => "manual",
            Origin::Auto => "auto",
        }
    }
}

/// 常驻进程定期做的一种任务：多久做一次，下次什么时候做。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    pub kind: Kind,
    pub every_ms: u64,
    /// 下次做的时间（毫秒）。已经过了的表示到期了，在等同一组的任务结束。
    pub next_at_ms: u64,
}

/// 一个进行中的任务。
#[derive(Debug)]
pub struct Task {
    pub id: u64,
    pub kind: Kind,
    pub origin: Origin,
    /// 开始的时间（毫秒）。
    pub started_at_ms: u64,
    /// 进度：已经处理的份数和总数；总数为 0 表示这种任务不报进度。
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
}

impl Task {
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// 已经要求取消，等它停下。
    pub fn cancelling(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// 要求它停下：它在下一个取消点停下。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// 交给数据层的进度回调：记下进度，返回假表示要求取消。
    pub fn progress(&self, done: usize, total: usize) -> bool {
        self.done.store(done as u64, Ordering::Relaxed);
        self.total.store(total as u64, Ordering::Relaxed);
        !self.cancelling()
    }
}

/// 一个结束了的任务。
#[derive(Clone, Debug)]
pub struct Finished {
    pub id: u64,
    pub kind: Kind,
    pub origin: Origin,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    pub ok: bool,
    pub cancelled: bool,
    /// 结果的一句话；失败时是原因。
    pub message: String,
}

/// 同一组的任务已经在进行：是哪一种、谁发起的。
#[derive(Debug)]
pub struct Busy {
    pub kind: Kind,
    pub origin: Origin,
}

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}正在进行，等它结束", self.kind.label(self.origin))
    }
}

/// 没有这个进行中的任务（可能已经结束）。
#[derive(Debug, PartialEq, Eq)]
pub struct NotRunning;

/// 一个任务做完的结果。
#[derive(Clone, Debug)]
pub enum Report {
    Reconcile(ReconcileReport),
    Reclaim(ReclaimReport),
    Evict(EvictReport),
    /// 检查，做完时已经修复。
    Check(CheckReport),
    ResumeRepair(ResumeReport),
    /// 读到损坏之后的核对，做完时已经修复。
    Recheck(CheckReport),
    /// 一轮定期检查，做完时已经修复。
    PeriodicCheck(CheckReport),
}

impl Report {
    /// 中途被取消，只做了一部分。
    pub fn cancelled(&self) -> bool {
        match self {
            Report::Reconcile(r) => r.cancelled,
            Report::Reclaim(r) => r.cancelled,
            Report::Evict(r) => r.cancelled,
            Report::Check(r) | Report::Recheck(r) | Report::PeriodicCheck(r) => r.cancelled,
            Report::ResumeRepair(r) => r.cancelled,
        }
    }

    /// 改动了什么：复制、移除、删除、淘汰了东西，或者调和时有 object 出错。检查总算改动了
    /// （它记下了“上次检查”）。读到损坏之后的核对只在隔离或恢复了副本、暂缓修复了副本或者
    /// 发现了丢失的 object 时算：只是核对了一遍、结论和原来一样的不算。
    pub fn changed_anything(&self) -> bool {
        match self {
            Report::Reconcile(r) => r.copied + r.removed + r.protected + r.failed > 0,
            Report::Reclaim(r) => r.removed > 0,
            Report::Evict(r) => r.evicted > 0,
            Report::Check(_) => true,
            // 只在有到期的副本时才做，核对了就留着（一天最多一轮）。
            Report::PeriodicCheck(r) => r.checked + r.unreachable > 0,
            Report::ResumeRepair(r) => r.checked > 0,
            Report::Recheck(r) => r.changed_replicas() || r.held > 0 || !r.lost.is_empty(),
        }
    }

    /// 做完之后要马上调和：检查隔离或恢复了副本，要补齐或移除多余的副本。
    pub fn wants_reconcile(&self) -> bool {
        match self {
            Report::Check(r) | Report::Recheck(r) | Report::PeriodicCheck(r) => {
                !r.cancelled && r.changed_replicas()
            }
            // 取消之前隔离了的也要补。
            Report::ResumeRepair(r) => r.changed_replicas(),
            _ => false,
        }
    }

    /// 给人看的一句话。
    pub fn message(&self) -> String {
        let cancelled = if self.cancelled() { "已取消，" } else { "" };
        match self {
            Report::Reconcile(r) => format!(
                "{cancelled}调和：检查 {}，复制 {}，移除 {}，未满足 {}，出错 {}{}",
                r.checked,
                r.copied,
                r.removed,
                r.unsatisfied,
                r.failed,
                r.protected_note()
            ),
            Report::Reclaim(r) => format!("{cancelled}回收了 {} 个 object", r.removed),
            Report::Evict(r) => format!("{cancelled}{}", r.message()),
            Report::Check(r) => format!(
                "{cancelled}核对 {} 份副本：丢失 {}，损坏 {}，接入不上 {}，隔离 {}{}{}",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable,
                r.repaired,
                if r.restored > 0 {
                    format!("，{} 份被隔离的副本又通过核对，已恢复", r.restored)
                } else {
                    String::new()
                },
                paused_note(r)
            ),
            Report::Recheck(r) => format!(
                "{cancelled}读到损坏之后核对 {} 份副本：丢失 {}，损坏 {}，接入不上 {}，隔离 {}{}",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable,
                r.repaired,
                paused_note(r)
            ),
            Report::PeriodicCheck(r) => format!(
                "{cancelled}定期检查核对 {} 份到期的副本：丢失 {}，损坏 {}，接入不上 {}，隔离 {}{}{}",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable,
                r.repaired,
                if r.lost.is_empty() {
                    String::new()
                } else {
                    format!("；{} 个 object 没有好副本，数据已丢失", r.lost.len())
                },
                paused_note(r)
            ),
            Report::ResumeRepair(r) => format!(
                "{cancelled}照常修复：处理 {} 份暂缓修复的副本，隔离 {}，又通过核对 {}，没有另一份好副本 {}，接入不上 {}",
                r.checked, r.repaired, r.fine, r.unrepairable, r.unreachable
            ),
        }
    }
}

/// 检查之后有存储位置暂停了自动修复时补的一句。
fn paused_note(r: &CheckReport) -> String {
    if r.paused.is_empty() {
        return String::new();
    }
    format!(
        "；{} 个存储位置一次丢失大量副本，暂停了对它们的自动修复，{} 份有问题的副本没有隔离",
        r.paused.len(),
        r.held
    )
}

/// 请常驻进程的维护循环尽快做一种任务。
pub type Requester = Arc<dyn Fn(Kind) + Send + Sync>;

#[derive(Default)]
struct State {
    next_id: u64,
    running: Vec<Arc<Task>>,
    finished: VecDeque<Finished>,
    schedules: Vec<Schedule>,
    /// 维护循环在运行时，由它登记。
    requester: Option<Requester>,
}

#[derive(Default)]
pub struct Tasks {
    state: Arc<Mutex<State>>,
}

/// 任务异常退出（比如程序错误导致执行它的线程中止）时记下的原因。
pub const ABORTED: &str = "中途异常退出";

/// 不管别的线程在持锁时有没有异常退出都照样取用：登记处的每次改动都在锁里一步做完，
/// 不会留下做了一半的状态。
fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一个正在执行的任务，由 [`Tasks::begin`] 交给执行它的一方。用 [`Running::end`] 记下结果；
/// 没有记下结果就被丢掉（执行它的线程异常退出）时，记成失败，原因是 [`ABORTED`]，
/// 这样它不会一直占着“进行中”，同组的任务也能再开始。
pub struct Running {
    task: Arc<Task>,
    state: Arc<Mutex<State>>,
    ended: bool,
}

impl std::ops::Deref for Running {
    type Target = Task;
    fn deref(&self) -> &Task {
        &self.task
    }
}

impl Running {
    /// 任务结束：从进行中移到结束的列表里。
    pub fn end(mut self, result: &Result<Report, DataError>) {
        self.ended = true;
        let (ok, cancelled, message) = match result {
            Ok(r) => (true, r.cancelled(), r.message()),
            Err(e) => (false, false, e.to_string()),
        };
        // 常驻进程发起、做完了却什么也没改的不留：它们每隔一两分钟就有一次，留着会把手动
        // 开始的任务的结果挤出列表。
        let idle_run = self.task.origin == Origin::Auto
            && matches!(result, Ok(r) if !r.cancelled() && !r.changed_anything());
        finish(&self.state, &self.task, ok, cancelled, message, idle_run);
        // 修复改动了副本表：马上调和，不等下一轮。在登记处的锁外面请求，维护循环收到请求时
        // 要拿它自己的锁。
        if matches!(result, Ok(r) if r.wants_reconcile()) {
            request(&self.state, Kind::Reconcile);
        }
    }

    /// 要求取消的句柄，给要在别处取消它的一方（常驻进程停止时）。
    pub fn task(&self) -> &Arc<Task> {
        &self.task
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.ended {
            finish(
                &self.state,
                &self.task,
                false,
                false,
                ABORTED.to_string(),
                false,
            );
        }
    }
}

fn finish(
    state: &Mutex<State>,
    task: &Task,
    ok: bool,
    cancelled: bool,
    message: String,
    drop_record: bool,
) {
    let mut st = lock(state);
    st.running.retain(|t| t.id != task.id);
    if drop_record {
        return;
    }
    st.finished.push_back(Finished {
        id: task.id,
        kind: task.kind,
        origin: task.origin,
        started_at_ms: task.started_at_ms,
        finished_at_ms: now_ms(),
        ok,
        cancelled,
        message,
    });
    while st.finished.len() > KEEP_FINISHED {
        st.finished.pop_front();
    }
}

/// 请维护循环尽快做一次 `kind`。没有维护循环时返回假。
fn request(state: &Mutex<State>, kind: Kind) -> bool {
    let requester = lock(state).requester.clone();
    match requester {
        Some(r) => {
            r(kind);
            true
        }
        None => false,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Tasks {
    /// 登记一个开始的任务。同一组的任务已经在进行时拒绝。
    pub fn begin(&self, kind: Kind, origin: Origin) -> Result<Running, Busy> {
        let mut st = lock(&self.state);
        if let Some(t) = st.running.iter().find(|t| t.kind.group() == kind.group()) {
            return Err(Busy {
                kind: t.kind,
                origin: t.origin,
            });
        }
        st.next_id += 1;
        let task = Arc::new(Task {
            id: st.next_id,
            kind,
            origin,
            started_at_ms: now_ms(),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
        });
        st.running.push(task.clone());
        Ok(Running {
            task,
            state: self.state.clone(),
            ended: false,
        })
    }

    /// 在当前线程里执行一个任务并登记，做完才返回。同一组的任务已经在进行时拒绝。
    pub fn run(
        &self,
        layer: &DataLayer,
        kind: Kind,
        origin: Origin,
    ) -> Result<Result<Report, DataError>, Busy> {
        let task = self.begin(kind, origin)?;
        let result = execute(layer, kind, &mut |done, total| task.progress(done, total));
        task.end(&result);
        Ok(result)
    }

    /// 要求一个进行中的任务停下。
    /// 各种任务都能取消，都在两份之间停下，停下时没有做了一半的事。
    pub fn cancel(&self, id: u64) -> Result<(), NotRunning> {
        let st = lock(&self.state);
        let task = st.running.iter().find(|t| t.id == id).ok_or(NotRunning)?;
        task.request_cancel();
        Ok(())
    }

    /// 要求所有进行中的任务停下（常驻进程停止时）。
    pub fn cancel_all(&self) {
        for t in &lock(&self.state).running {
            t.request_cancel();
        }
    }

    /// 进行中的任务，先开始的在前。
    pub fn running(&self) -> Vec<Arc<Task>> {
        lock(&self.state).running.clone()
    }

    /// 最近结束的任务，旧的在前。
    pub fn finished(&self) -> Vec<Finished> {
        lock(&self.state).finished.iter().cloned().collect()
    }

    /// 记下常驻进程定期做的一种任务的安排，取代这种任务原来的。
    pub fn set_schedule(&self, schedule: Schedule) {
        let mut st = lock(&self.state);
        st.schedules.retain(|s| s.kind != schedule.kind);
        st.schedules.push(schedule);
        st.schedules.sort_by_key(|s| s.kind);
    }

    /// 去掉一种定期任务的安排（定期检查没有要查的副本时）。
    pub fn remove_schedule(&self, kind: Kind) {
        lock(&self.state).schedules.retain(|s| s.kind != kind);
    }

    /// 维护循环登记（或者停止时撤销）接收“尽快做一次”的请求的一方。
    pub fn set_requester(&self, requester: Option<Requester>) {
        lock(&self.state).requester = requester;
    }

    /// 请维护循环尽快做一次 `kind`（现在用于修复之后马上调和）：它登记成常驻进程发起的任务，
    /// 看得到进度；同种任务正在进行时等它结束再做，排着的几次合并成一次。没有维护循环时
    /// 返回假，什么也不做。
    pub fn request(&self, kind: Kind) -> bool {
        request(&self.state, kind)
    }

    /// 常驻进程定期做的任务的安排；没有维护循环时是空的。
    pub fn schedules(&self) -> Vec<Schedule> {
        lock(&self.state).schedules.clone()
    }
}

/// 执行一个任务：每处理一份之前调用 `progress(已处理的份数, 总数)`，它返回假时在下一个取消点停下。
/// 做完（没有被取消）时再调用一次 `progress(总数, 总数)`，进度停在全部做完。
pub fn execute(
    layer: &DataLayer,
    kind: Kind,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Report, DataError> {
    let mut total = None;
    let mut track = |done, n| {
        total = Some(n);
        progress(done, n)
    };
    let report = match kind {
        Kind::Reconcile => Report::Reconcile(layer.reconcile_with(&mut track)?),
        Kind::Reclaim => Report::Reclaim(layer.reclaim_with(&mut track)?),
        Kind::Evict => Report::Evict(layer.evict_with(&mut track)?),
        Kind::Check => Report::Check(layer.check_with(&mut track)?),
        Kind::Recheck => Report::Recheck(layer.recheck_suspects_with(&mut track)?),
        Kind::PeriodicCheck => Report::PeriodicCheck(layer.periodic_check_with(&mut track)?),
        Kind::ResumeRepair => {
            return Err(DataError::Invalid("照常修复要指定存储位置".into()));
        }
    };
    if let (Some(n), false) = (total, report.cancelled()) {
        // 做完了，这时要求取消已经不起作用。
        progress(n, n);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_task_of_the_same_group_is_refused_until_the_first_ends() {
        let tasks = Tasks::default();
        let check = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        // 手动开始的和常驻进程发起的一样算。
        assert!(tasks.begin(Kind::Check, Origin::Auto).is_err());
        // 同组的另一种也拒绝，说的是正在进行的那一种。
        let busy = tasks
            .begin(Kind::ResumeRepair, Origin::Manual)
            .err()
            .unwrap();
        assert_eq!(busy.to_string(), "完整性检查正在进行，等它结束");
        let reconcile = tasks.begin(Kind::Reconcile, Origin::Auto).unwrap();
        assert_ne!(check.id, reconcile.id);
        assert_eq!(tasks.running().len(), 2);
        check.end(&Ok(Report::Reclaim(ReclaimReport {
            removed: 2,
            cancelled: false,
        })));
        assert_eq!(tasks.running().len(), 1);
        let _again = tasks.begin(Kind::Check, Origin::Auto).unwrap();
        let f = tasks.finished();
        assert_eq!(f.len(), 1);
        assert!(f[0].ok && f[0].message == "回收了 2 个 object" && f[0].kind == Kind::Check);
    }

    #[test]
    fn a_task_whose_thread_panics_ends_as_failed_and_frees_its_group() {
        let tasks = Arc::new(Tasks::default());
        let t = tasks.begin(Kind::Reconcile, Origin::Manual).unwrap();
        let id = t.id;
        let h = std::thread::spawn(move || {
            let _t = t;
            panic!("执行任务时出错");
        });
        assert!(h.join().is_err());
        assert!(tasks.running().is_empty());
        let f = tasks.finished();
        assert_eq!(f.len(), 1);
        assert!(f[0].id == id && !f[0].ok && !f[0].cancelled && f[0].message == ABORTED);
        // 同组的任务又能开始了。
        let again = tasks.begin(Kind::Reconcile, Origin::Manual).unwrap();
        again.end(&Ok(Report::Reconcile(Default::default())));
        assert_eq!(tasks.finished().len(), 2);
    }

    #[test]
    fn stopping_cancels_every_running_task() {
        let tasks = Tasks::default();
        let a = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        let b = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        tasks.cancel_all();
        assert!(a.cancelling() && b.cancelling());
    }

    #[test]
    fn the_finished_list_keeps_only_the_latest() {
        let tasks = Tasks::default();
        for _ in 0..KEEP_FINISHED + 5 {
            let t = tasks.begin(Kind::Reclaim, Origin::Manual).unwrap();
            t.end(&Err(DataError::NoLocation));
        }
        let f = tasks.finished();
        assert_eq!(f.len(), KEEP_FINISHED);
        // 旧的在前，最早的几条已经去掉。
        assert_eq!(f[0].id, 6);
        assert_eq!(f.last().unwrap().id, KEEP_FINISHED as u64 + 5);
        assert!(f.iter().all(|t| !t.ok));
    }

    #[test]
    fn cancelling_reaches_the_progress_callback() {
        let tasks = Tasks::default();
        let t = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        assert!(t.progress(1, 10));
        assert_eq!(tasks.cancel(t.id + 1), Err(NotRunning));
        tasks.cancel(t.id).unwrap();
        assert!(t.cancelling());
        assert!(!t.progress(2, 10));
        assert_eq!((t.done(), t.total()), (2, 10));
    }

    #[test]
    fn automatic_runs_that_changed_nothing_are_not_kept() {
        let tasks = Tasks::default();
        let nothing = Ok(Report::Reclaim(ReclaimReport::default()));
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        t.end(&nothing);
        assert!(tasks.finished().is_empty());
        assert!(tasks.running().is_empty());
        // 手动开始的照样留着；常驻进程发起、删了东西、被取消或者失败的也留着。
        let t = tasks.begin(Kind::Reclaim, Origin::Manual).unwrap();
        t.end(&nothing);
        let some = Ok(Report::Reclaim(ReclaimReport {
            removed: 1,
            cancelled: false,
        }));
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        t.end(&some);
        let cancelled = Ok(Report::Reclaim(ReclaimReport {
            removed: 0,
            cancelled: true,
        }));
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        t.end(&cancelled);
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        t.end(&Err(DataError::NoLocation));
        assert_eq!(tasks.finished().len(), 4);
        // 读到损坏之后的核对：核对了，但什么也没改的不留。
        let recheck = |repaired, held| {
            Ok(Report::Recheck(CheckReport {
                checked: 2,
                good: 1,
                repaired,
                held,
                ..Default::default()
            }))
        };
        let t = tasks.begin(Kind::Recheck, Origin::Auto).unwrap();
        t.end(&recheck(0, 0));
        assert_eq!(tasks.finished().len(), 4);
        for (repaired, held) in [(1, 0), (0, 1)] {
            let t = tasks.begin(Kind::Recheck, Origin::Auto).unwrap();
            t.end(&recheck(repaired, held));
        }
        assert_eq!(tasks.finished().len(), 6);
    }

    #[test]
    fn a_check_that_changed_replicas_asks_for_a_reconcile() {
        let tasks = Tasks::default();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let check = |repaired, cancelled| {
            Ok(Report::Check(CheckReport {
                repaired,
                cancelled,
                ..Default::default()
            }))
        };
        // 没有维护循环时什么也不做。
        assert!(!tasks.request(Kind::Reconcile));
        tasks
            .begin(Kind::Check, Origin::Manual)
            .unwrap()
            .end(&check(1, false));
        tasks.set_requester(Some(Arc::new(move |k| log.lock().unwrap().push(k))));
        tasks
            .begin(Kind::Check, Origin::Manual)
            .unwrap()
            .end(&check(0, false));
        assert!(asked.lock().unwrap().is_empty(), "没有隔离也没有恢复");
        tasks
            .begin(Kind::Check, Origin::Manual)
            .unwrap()
            .end(&check(2, true));
        assert!(asked.lock().unwrap().is_empty(), "被取消的检查不修复");
        tasks
            .begin(Kind::Check, Origin::Auto)
            .unwrap()
            .end(&check(2, false));
        assert_eq!(*asked.lock().unwrap(), [Kind::Reconcile]);
        // 照常修复隔离了副本的（取消之前隔离的也算）也要马上调和。
        let resume = |repaired, cancelled| {
            Ok(Report::ResumeRepair(ResumeReport {
                checked: 3,
                repaired,
                cancelled,
                ..Default::default()
            }))
        };
        tasks
            .begin(Kind::ResumeRepair, Origin::Manual)
            .unwrap()
            .end(&resume(0, false));
        assert_eq!(asked.lock().unwrap().len(), 1);
        tasks
            .begin(Kind::ResumeRepair, Origin::Manual)
            .unwrap()
            .end(&resume(1, true));
        assert_eq!(*asked.lock().unwrap(), [Kind::Reconcile, Kind::Reconcile]);
        tasks.set_requester(None);
        assert!(!tasks.request(Kind::Reconcile));
    }
}
