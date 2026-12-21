//! 手动执行的维护任务（检查、修复、重新规划、回收、淘汰缓存）：在后台线程里跑，接口立刻返回；
//! 任务页用这里的接口看进行中的任务、进度、最近的结果和上次检查的结果。
//! 任务的记录只在内存里，常驻进程重启后没有了；上次检查的结果由数据层记在元数据库里。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use filestore_core::data::{CheckReport, DataLayer};
use filestore_core::locations;

use crate::http::{Request, Response};
use crate::{R, Services, bad, json, need_post, ok, param};

/// 留多少条已经结束的任务。
const KEEP_FINISHED: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Reconcile,
    Reclaim,
    Evict,
    Check,
    Repair,
}

impl Kind {
    pub(crate) fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "reconcile" => Kind::Reconcile,
            "reclaim" => Kind::Reclaim,
            "evict" => Kind::Evict,
            "check" => Kind::Check,
            "repair" => Kind::Repair,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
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
    fn cancellable(self) -> bool {
        matches!(self, Kind::Check | Kind::Repair)
    }
}

struct Running {
    id: u64,
    kind: Kind,
    started_at: u64,
    /// 进度：已经处理的份数和总数；总数为 0 表示这种任务不报进度。
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
}

struct Finished {
    id: u64,
    kind: Kind,
    started_at: u64,
    finished_at: u64,
    ok: bool,
    cancelled: bool,
    message: String,
}

#[derive(Default)]
struct State {
    next_id: u64,
    running: Vec<Arc<Running>>,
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

/// 执行一个任务，返回给人看的一句话；检查另外给出结果。
fn execute(
    layer: &DataLayer,
    kind: Kind,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<(String, Option<CheckReport>), String> {
    let e = |e: filestore_core::data::DataError| e.to_string();
    Ok(match kind {
        Kind::Reconcile => {
            let r = layer.reconcile().map_err(e)?;
            (
                format!(
                    "调和：检查 {}，复制 {}，移除 {}，未满足 {}，出错 {}{}",
                    r.checked,
                    r.copied,
                    r.removed,
                    r.unsatisfied,
                    r.failed,
                    r.protected_note()
                ),
                None,
            )
        }
        Kind::Reclaim => (
            format!("回收了 {} 个 object", layer.reclaim().map_err(e)?),
            None,
        ),
        Kind::Evict => (
            format!(
                "淘汰了 {} 份过期的缓存副本",
                layer.evict_expired().map_err(e)?
            ),
            None,
        ),
        Kind::Check | Kind::Repair => {
            let r = layer
                .check_with(kind == Kind::Repair, progress)
                .map_err(e)?;
            (
                format!(
                    "{}核对 {} 份副本：丢失 {}，损坏 {}，接入不上 {}{}",
                    if r.cancelled { "已取消，" } else { "" },
                    r.checked,
                    r.missing.len(),
                    r.corrupt.len(),
                    r.unreachable,
                    if kind == Kind::Repair {
                        format!("，隔离 {}", r.repaired)
                    } else {
                        String::new()
                    }
                ),
                Some(r),
            )
        }
    })
}

/// 执行一个任务并等它做完（`/api/maintain`，给脚本用）。结果同样记进事件。
pub(crate) fn run_blocking(svc: &Services, kind: Kind) -> Result<String, (u16, String)> {
    let (msg, _) = execute(&svc.layer, kind, &mut |_, _| true).map_err(|e| (500, e))?;
    svc.events.push(msg.clone());
    Ok(msg)
}

/// 开始一个任务，立刻返回它的编号。同一种任务已经在跑时拒绝。
pub(crate) fn start(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let kind = Kind::parse(param(req, "task")?).ok_or_else(|| bad("未知任务"))?;
    let task = {
        let mut st = svc.tasks.state.lock().unwrap();
        if st.running.iter().any(|t| t.kind.group() == kind.group()) {
            return Err((409, "这个任务已经在进行，等它结束".into()));
        }
        st.next_id += 1;
        let task = Arc::new(Running {
            id: st.next_id,
            kind,
            started_at: now_ms(),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
        });
        st.running.push(task.clone());
        task
    };
    let (layer, events, tasks) = (svc.layer.clone(), svc.events.clone(), svc.tasks.clone());
    let id = task.id;
    std::thread::spawn(move || {
        let result = execute(&layer, kind, &mut |done, total| {
            task.done.store(done as u64, Ordering::Relaxed);
            task.total.store(total as u64, Ordering::Relaxed);
            !task.cancel.load(Ordering::Relaxed)
        });
        let (ok, cancelled, message) = match &result {
            Ok((msg, check)) => (
                true,
                check.as_ref().is_some_and(|r| r.cancelled),
                msg.clone(),
            ),
            Err(e) => (false, false, e.clone()),
        };
        events.push(if ok {
            message.clone()
        } else {
            format!("{} 失败：{message}", kind.name())
        });
        let mut st = tasks.state.lock().unwrap();
        st.running.retain(|t| t.id != task.id);
        st.finished.push_back(Finished {
            id: task.id,
            kind,
            started_at: task.started_at,
            finished_at: now_ms(),
            ok,
            cancelled,
            message,
        });
        while st.finished.len() > KEEP_FINISHED {
            st.finished.pop_front();
        }
    });
    Ok(Response::json(200, json::object(&[("id", id.to_string())])))
}

/// 取消一个进行中的任务。不能取消的任务（做的是一连串小事务，本来就很快能停在一致的状态，
/// 但没有取消点）回 409。
pub(crate) fn cancel(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let id: u64 = param(req, "id")?.parse().map_err(|_| bad("id 要是数字"))?;
    let st = svc.tasks.state.lock().unwrap();
    let Some(task) = st.running.iter().find(|t| t.id == id) else {
        return Err((404, "没有这个进行中的任务（可能已经结束）".into()));
    };
    if !task.kind.cancellable() {
        return Err((409, "这种任务不能中途取消".into()));
    }
    task.cancel.store(true, Ordering::Relaxed);
    Ok(ok())
}

/// 上一次做完的整体检查的结果（JSON），没有做完过是 `null`；任务页和整体状态都用它。
pub(crate) fn last_check_json(svc: &Services) -> Result<String, (u16, String)> {
    let names: std::collections::HashMap<_, _> = locations::list(&svc.meta)
        .map_err(|e| (500, e.to_string()))?
        .into_iter()
        .map(|l| (l.id, l.name))
        .collect();
    let last = svc.layer.last_check().map_err(|e| (500, e.to_string()))?;
    Ok(last.map_or("null".into(), |c| {
        json::object(&[
            ("at", c.at_ms.to_string()),
            ("repair", c.repair.to_string()),
            ("good", c.good.to_string()),
            ("corrupt", c.corrupt.to_string()),
            ("missing", c.missing.to_string()),
            ("unreachable", c.unreachable.to_string()),
            ("lost_object_count", c.lost.to_string()),
            ("repaired", c.repaired.to_string()),
            (
                "unreachable_at",
                json::array(
                    c.unreachable_at
                        .iter()
                        .map(|l| json::string(names.get(l).map_or("已移除的存储位置", |n| n)))
                        .collect(),
                ),
            ),
        ])
    }))
}

/// 进行中的任务、最近结束的任务（旧的在前）和上次检查的结果。
pub(crate) fn list(svc: &Services) -> R {
    let st = svc.tasks.state.lock().unwrap();
    let running = st
        .running
        .iter()
        .map(|t| {
            json::object(&[
                ("id", t.id.to_string()),
                ("task", json::string(t.kind.name())),
                ("started_at", t.started_at.to_string()),
                ("done", t.done.load(Ordering::Relaxed).to_string()),
                ("total", t.total.load(Ordering::Relaxed).to_string()),
                ("cancellable", t.kind.cancellable().to_string()),
                ("cancelling", t.cancel.load(Ordering::Relaxed).to_string()),
            ])
        })
        .collect();
    let finished = st
        .finished
        .iter()
        .map(|t| {
            json::object(&[
                ("id", t.id.to_string()),
                ("task", json::string(t.kind.name())),
                ("started_at", t.started_at.to_string()),
                ("finished_at", t.finished_at.to_string()),
                ("ok", t.ok.to_string()),
                ("cancelled", t.cancelled.to_string()),
                ("message", json::string(&t.message)),
            ])
        })
        .collect();
    drop(st);
    let last_check = last_check_json(svc)?;
    Ok(Response::json(
        200,
        json::object(&[
            ("running", json::array(running)),
            ("finished", json::array(finished)),
            ("last_check", last_check),
        ]),
    ))
}
