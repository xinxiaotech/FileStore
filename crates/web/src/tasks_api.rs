//! 维护任务的网页接口：开始（在后台线程里跑，接口立刻返回）、取消、列出进行中的任务、进度、
//! 最近的结果和上次检查的结果。任务本身登记在核心库的 `tasks` 里。

use filestore_core::locations;
use filestore_core::tasks::{Busy, CancelError, Kind, execute};

use crate::http::{Request, Response};
use crate::{R, Services, bad, json, need_post, ok, param};

pub(crate) fn parse_kind(req: &Request) -> Result<Kind, (u16, String)> {
    Kind::parse(param(req, "task")?).ok_or_else(|| bad("未知任务"))
}

const BUSY: &str = "这个任务已经在进行，等它结束";

fn busy(_: Busy) -> (u16, String) {
    (409, BUSY.into())
}

/// 执行一个任务并等它做完（`/api/maintain`，给脚本用）。结果同样记进事件。
pub(crate) fn run_blocking(svc: &Services, kind: Kind) -> Result<String, (u16, String)> {
    let msg = execute(&svc.layer, kind, &mut |_, _| true)
        .map_err(|e| (500, e.to_string()))?
        .message;
    svc.events.push(msg.clone());
    Ok(msg)
}

/// 开始一个任务，立刻返回它的编号。同一种任务已经在跑时拒绝。
pub(crate) fn start(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let kind = parse_kind(req)?;
    let task = svc.tasks.begin(kind).map_err(busy)?;
    let (layer, events, tasks) = (svc.layer.clone(), svc.events.clone(), svc.tasks.clone());
    let id = task.id;
    std::thread::spawn(move || {
        let result = execute(&layer, kind, &mut |done, total| task.progress(done, total));
        events.push(match &result {
            Ok(o) => o.message.clone(),
            Err(e) => format!("{} 失败：{e}", kind.name()),
        });
        tasks.end(&task, &result);
    });
    Ok(Response::json(200, json::object(&[("id", id.to_string())])))
}

/// 取消一个进行中的任务。
pub(crate) fn cancel(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let id: u64 = param(req, "id")?.parse().map_err(|_| bad("id 要是数字"))?;
    match svc.tasks.cancel(id) {
        Ok(()) => Ok(ok()),
        Err(CancelError::NotRunning) => Err((404, "没有这个进行中的任务（可能已经结束）".into())),
        Err(CancelError::NotCancellable) => Err((409, "这种任务不能中途取消".into())),
    }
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
    let running = svc
        .tasks
        .running()
        .iter()
        .map(|t| {
            json::object(&[
                ("id", t.id.to_string()),
                ("task", json::string(t.kind.name())),
                ("started_at", t.started_at_ms.to_string()),
                ("done", t.done().to_string()),
                ("total", t.total().to_string()),
                ("cancellable", t.kind.cancellable().to_string()),
                ("cancelling", t.cancelling().to_string()),
            ])
        })
        .collect();
    let finished = svc
        .tasks
        .finished()
        .iter()
        .map(|t| {
            json::object(&[
                ("id", t.id.to_string()),
                ("task", json::string(t.kind.name())),
                ("started_at", t.started_at_ms.to_string()),
                ("finished_at", t.finished_at_ms.to_string()),
                ("ok", t.ok.to_string()),
                ("cancelled", t.cancelled.to_string()),
                ("message", json::string(&t.message)),
            ])
        })
        .collect();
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
