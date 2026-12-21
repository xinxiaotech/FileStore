//! 后台任务：在常驻进程里执行的维护（调和、回收、淘汰缓存、完整性检查）的登记处。
//!
//! 进行中的任务带着进度和取消的请求；结束的任务留最近若干条。同一组的任务同时只有一个：
//! 已经有一个在跑时，再开始一个会被拒绝。网页、命令行和常驻进程共用一个登记处。
//! 记录只在内存里，常驻进程重启后没有了；上次检查的结果由数据层记在元数据库里。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::data::{CheckReport, DataError, DataLayer};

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

    /// 能不能中途取消：只有检查能，它在两份副本之间停下。
    pub fn cancellable(self) -> bool {
        matches!(self, Kind::Check | Kind::Repair)
    }
}

/// 一个进行中的任务。
#[derive(Debug)]
pub struct Task {
    pub id: u64,
    pub kind: Kind,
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

#[derive(Debug, PartialEq, Eq)]
pub enum CancelError {
    /// 没有这个进行中的任务（可能已经结束）。
    NotRunning,
    /// 这种任务不能中途取消。
    NotCancellable,
}

/// 一个任务做完的结果：给人看的一句话，检查另外给出完整的报告。
#[derive(Clone, Debug)]
pub struct Outcome {
    pub message: String,
    pub cancelled: bool,
    pub check: Option<CheckReport>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    running: Vec<Arc<Task>>,
    finished: VecDeque<Finished>,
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
    pub fn begin(&self, kind: Kind) -> Result<Arc<Task>, Busy> {
        let mut st = self.state.lock().unwrap();
        if st.running.iter().any(|t| t.kind.group() == kind.group()) {
            return Err(Busy);
        }
        st.next_id += 1;
        let task = Arc::new(Task {
            id: st.next_id,
            kind,
            started_at_ms: now_ms(),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
        });
        st.running.push(task.clone());
        Ok(task)
    }

    /// 任务结束：从进行中移到结束的列表里。
    pub fn end(&self, task: &Task, result: &Result<Outcome, DataError>) {
        let (ok, cancelled, message) = match result {
            Ok(o) => (true, o.cancelled, o.message.clone()),
            Err(e) => (false, false, e.to_string()),
        };
        let mut st = self.state.lock().unwrap();
        st.running.retain(|t| t.id != task.id);
        st.finished.push_back(Finished {
            id: task.id,
            kind: task.kind,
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

    /// 要求一个进行中的任务停下。
    pub fn cancel(&self, id: u64) -> Result<(), CancelError> {
        let st = self.state.lock().unwrap();
        let task = st
            .running
            .iter()
            .find(|t| t.id == id)
            .ok_or(CancelError::NotRunning)?;
        if !task.kind.cancellable() {
            return Err(CancelError::NotCancellable);
        }
        task.cancel.store(true, Ordering::Relaxed);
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
}

/// 执行一个任务：每处理一份之前调用 `progress(已处理的份数, 总数)`，它返回假时在下一个取消点停下。
pub fn execute(
    layer: &DataLayer,
    kind: Kind,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Outcome, DataError> {
    Ok(match kind {
        Kind::Reconcile => {
            let r = layer.reconcile()?;
            Outcome {
                message: format!(
                    "调和：检查 {}，复制 {}，移除 {}，未满足 {}，出错 {}{}",
                    r.checked,
                    r.copied,
                    r.removed,
                    r.unsatisfied,
                    r.failed,
                    r.protected_note()
                ),
                cancelled: false,
                check: None,
            }
        }
        Kind::Reclaim => Outcome {
            message: format!("回收了 {} 个 object", layer.reclaim()?),
            cancelled: false,
            check: None,
        },
        Kind::Evict => Outcome {
            message: format!("淘汰了 {} 份过期的缓存副本", layer.evict_expired()?),
            cancelled: false,
            check: None,
        },
        Kind::Check | Kind::Repair => {
            let r = layer.check_with(kind == Kind::Repair, progress)?;
            Outcome {
                message: format!(
                    "{}核对 {} 份副本：丢失 {}，损坏 {}，接入不上 {}",
                    if r.cancelled { "已取消，" } else { "" },
                    r.checked,
                    r.missing.len(),
                    r.corrupt.len(),
                    r.unreachable
                ),
                cancelled: r.cancelled,
                check: Some(r),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_task_of_the_same_group_is_refused_until_the_first_ends() {
        let tasks = Tasks::default();
        let check = tasks.begin(Kind::Check).unwrap();
        // 检查和修复算同一组。
        assert!(tasks.begin(Kind::Repair).is_err());
        let reconcile = tasks.begin(Kind::Reconcile).unwrap();
        assert_ne!(check.id, reconcile.id);
        assert_eq!(tasks.running().len(), 2);
        tasks.end(
            &check,
            &Ok(Outcome {
                message: "好".into(),
                cancelled: false,
                check: None,
            }),
        );
        assert_eq!(tasks.running().len(), 1);
        tasks.begin(Kind::Repair).unwrap();
        let f = tasks.finished();
        assert_eq!(f.len(), 1);
        assert!(f[0].ok && f[0].message == "好" && f[0].kind == Kind::Check);
    }

    #[test]
    fn the_finished_list_keeps_only_the_latest() {
        let tasks = Tasks::default();
        for _ in 0..KEEP_FINISHED + 5 {
            let t = tasks.begin(Kind::Reclaim).unwrap();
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
        let t = tasks.begin(Kind::Check).unwrap();
        assert!(t.progress(1, 10));
        assert_eq!(tasks.cancel(t.id + 1), Err(CancelError::NotRunning));
        tasks.cancel(t.id).unwrap();
        assert!(t.cancelling());
        assert!(!t.progress(2, 10));
        assert_eq!((t.done(), t.total()), (2, 10));
        let r = tasks.begin(Kind::Reconcile).unwrap();
        assert_eq!(tasks.cancel(r.id), Err(CancelError::NotCancellable));
    }
}
