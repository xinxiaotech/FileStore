//! 后台任务：在常驻进程里执行的维护（调和、回收、淘汰缓存、完整性检查）的登记处。
//!
//! 进行中的任务带着进度和取消的请求；结束的任务留最近若干条。同一组的任务同时只有一个：
//! 已经有一个在跑时，再开始一个会被拒绝，不论哪一个是手动开始的、哪一个是常驻进程自己
//! 发起的。网页、命令行和常驻进程的维护循环共用一个登记处；维护循环还在这里登记它定期做的
//! 任务多久做一次、下次什么时候做。
//! 记录只在内存里，常驻进程重启后没有了；上次检查的结果由数据层记在元数据库里。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::data::{CheckReport, DataError, DataLayer, EvictReport, ReclaimReport, ReconcileReport};

/// 留多少条已经结束的任务。
const KEEP_FINISHED: usize = 20;

/// 任务的种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Reconcile,
    Reclaim,
    Evict,
    Check,
    Repair,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "reconcile" => Kind::Reconcile,
            "reclaim" => Kind::Reclaim,
            "evict" => Kind::Evict,
            "check" => Kind::Check,
            "repair" => Kind::Repair,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Reconcile => "reconcile",
            Kind::Reclaim => "reclaim",
            Kind::Evict => "evict",
            Kind::Check => "check",
            Kind::Repair => "repair",
        }
    }

    /// 检查和修复读的是同一批副本，算同一件事，不同时跑两个。
    fn group(self) -> u8 {
        match self {
            Kind::Reconcile => 0,
            Kind::Reclaim => 1,
            Kind::Evict => 2,
            Kind::Check | Kind::Repair => 3,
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

/// 同一组的任务已经在进行。
#[derive(Debug)]
pub struct Busy;

/// 没有这个进行中的任务（可能已经结束）。
#[derive(Debug, PartialEq, Eq)]
pub struct NotRunning;

/// 一个任务做完的结果。
#[derive(Clone, Debug)]
pub enum Report {
    Reconcile(ReconcileReport),
    Reclaim(ReclaimReport),
    Evict(EvictReport),
    Check(CheckReport),
    /// 检查并修复：结果和检查一样，另外说隔离了几份。
    Repair(CheckReport),
}

impl Report {
    /// 中途被取消，只做了一部分。
    pub fn cancelled(&self) -> bool {
        match self {
            Report::Reconcile(r) => r.cancelled,
            Report::Reclaim(r) => r.cancelled,
            Report::Evict(r) => r.cancelled,
            Report::Check(r) | Report::Repair(r) => r.cancelled,
        }
    }

    /// 改动了什么：复制、移除、删除、淘汰了东西，或者调和时有 object 出错。检查总算改动了
    /// （它记下了“上次检查”）。
    pub fn changed_anything(&self) -> bool {
        match self {
            Report::Reconcile(r) => r.copied + r.removed + r.protected + r.failed > 0,
            Report::Reclaim(r) => r.removed > 0,
            Report::Evict(r) => r.evicted > 0,
            Report::Check(_) | Report::Repair(_) => true,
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
            Report::Evict(r) => format!("{cancelled}淘汰了 {} 份过期的缓存副本", r.evicted),
            Report::Check(r) => format!(
                "{cancelled}核对 {} 份副本：丢失 {}，损坏 {}，接入不上 {}",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable
            ),
            Report::Repair(r) => format!(
                "{cancelled}核对 {} 份副本：丢失 {}，损坏 {}，接入不上 {}，隔离 {}",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable,
                r.repaired
            ),
        }
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    running: Vec<Arc<Task>>,
    finished: VecDeque<Finished>,
    schedules: Vec<Schedule>,
}

#[derive(Default)]
pub struct Tasks {
    state: Mutex<State>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Tasks {
    /// 登记一个开始的任务。同一组的任务已经在进行时拒绝。
    pub fn begin(&self, kind: Kind, origin: Origin) -> Result<Arc<Task>, Busy> {
        let mut st = self.state.lock().unwrap();
        if st.running.iter().any(|t| t.kind.group() == kind.group()) {
            return Err(Busy);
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
        Ok(task)
    }

    /// 任务结束：从进行中移到结束的列表里。常驻进程发起、做完了却什么也没改的不留：它们每隔
    /// 一两分钟就有一次，留着会把手动开始的任务的结果挤出列表。
    pub fn end(&self, task: &Task, result: &Result<Report, DataError>) {
        let (ok, cancelled, message) = match result {
            Ok(r) => (true, r.cancelled(), r.message()),
            Err(e) => (false, false, e.to_string()),
        };
        let mut st = self.state.lock().unwrap();
        st.running.retain(|t| t.id != task.id);
        let idle_run = task.origin == Origin::Auto
            && matches!(result, Ok(r) if !r.cancelled() && !r.changed_anything());
        if idle_run {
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

    /// 在当前线程里执行一个任务并登记，做完才返回。同一组的任务已经在进行时拒绝。
    pub fn run(
        &self,
        layer: &DataLayer,
        kind: Kind,
        origin: Origin,
    ) -> Result<Result<Report, DataError>, Busy> {
        let task = self.begin(kind, origin)?;
        let result = execute(layer, kind, &mut |done, total| task.progress(done, total));
        self.end(&task, &result);
        Ok(result)
    }

    /// 要求一个进行中的任务停下。
    /// 各种任务都能取消，都在两份之间停下，停下时没有做了一半的事。
    pub fn cancel(&self, id: u64) -> Result<(), NotRunning> {
        let st = self.state.lock().unwrap();
        let task = st.running.iter().find(|t| t.id == id).ok_or(NotRunning)?;
        task.request_cancel();
        Ok(())
    }

    /// 进行中的任务，先开始的在前。
    pub fn running(&self) -> Vec<Arc<Task>> {
        self.state.lock().unwrap().running.clone()
    }

    /// 最近结束的任务，旧的在前。
    pub fn finished(&self) -> Vec<Finished> {
        self.state
            .lock()
            .unwrap()
            .finished
            .iter()
            .cloned()
            .collect()
    }

    /// 记下常驻进程定期做的一种任务的安排，取代这种任务原来的。
    pub fn set_schedule(&self, schedule: Schedule) {
        let mut st = self.state.lock().unwrap();
        st.schedules.retain(|s| s.kind != schedule.kind);
        st.schedules.push(schedule);
        st.schedules.sort_by_key(|s| s.kind);
    }

    /// 常驻进程定期做的任务的安排；没有维护循环时是空的。
    pub fn schedules(&self) -> Vec<Schedule> {
        self.state.lock().unwrap().schedules.clone()
    }
}

/// 执行一个任务：每处理一份之前调用 `progress(已处理的份数, 总数)`，它返回假时在下一个取消点停下。
pub fn execute(
    layer: &DataLayer,
    kind: Kind,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Report, DataError> {
    Ok(match kind {
        Kind::Reconcile => Report::Reconcile(layer.reconcile_with(progress)?),
        Kind::Reclaim => Report::Reclaim(layer.reclaim_with(progress)?),
        Kind::Evict => Report::Evict(layer.evict_expired_with(progress)?),
        Kind::Check => Report::Check(layer.check_with(false, progress)?),
        Kind::Repair => Report::Repair(layer.check_with(true, progress)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_task_of_the_same_group_is_refused_until_the_first_ends() {
        let tasks = Tasks::default();
        let check = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        // 检查和修复算同一组；手动开始的和常驻进程发起的一样算。
        assert!(tasks.begin(Kind::Repair, Origin::Auto).is_err());
        let reconcile = tasks.begin(Kind::Reconcile, Origin::Auto).unwrap();
        assert_ne!(check.id, reconcile.id);
        assert_eq!(tasks.running().len(), 2);
        tasks.end(
            &check,
            &Ok(Report::Reclaim(ReclaimReport {
                removed: 2,
                cancelled: false,
            })),
        );
        assert_eq!(tasks.running().len(), 1);
        tasks.begin(Kind::Repair, Origin::Auto).unwrap();
        let f = tasks.finished();
        assert_eq!(f.len(), 1);
        assert!(f[0].ok && f[0].message == "回收了 2 个 object" && f[0].kind == Kind::Check);
    }

    #[test]
    fn the_finished_list_keeps_only_the_latest() {
        let tasks = Tasks::default();
        for _ in 0..KEEP_FINISHED + 5 {
            let t = tasks.begin(Kind::Reclaim, Origin::Manual).unwrap();
            tasks.end(&t, &Err(DataError::NoLocation));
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
        tasks.end(&t, &nothing);
        assert!(tasks.finished().is_empty());
        assert!(tasks.running().is_empty());
        // 手动开始的照样留着；常驻进程发起、删了东西、被取消或者失败的也留着。
        let t = tasks.begin(Kind::Reclaim, Origin::Manual).unwrap();
        tasks.end(&t, &nothing);
        let some = Ok(Report::Reclaim(ReclaimReport {
            removed: 1,
            cancelled: false,
        }));
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        tasks.end(&t, &some);
        let cancelled = Ok(Report::Reclaim(ReclaimReport {
            removed: 0,
            cancelled: true,
        }));
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        tasks.end(&t, &cancelled);
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        tasks.end(&t, &Err(DataError::NoLocation));
        assert_eq!(tasks.finished().len(), 4);
    }
}
