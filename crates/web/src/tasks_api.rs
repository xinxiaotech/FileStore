//! 后台任务的网页接口：手动开始（在后台线程里跑，接口立刻返回）、取消、列出进行中的任务
//! （包括常驻进程自己发起的）、进度、最近的结果、定期任务的安排和上次检查的结果。
//! 任务本身登记在核心库的 `tasks` 里。

use filestore_core::locations;
use filestore_core::tasks::{Busy, Kind, NotRunning, Origin, execute};

use crate::http::{Request, Response};
use crate::{R, Services, bad, json, need_post, ok, param};

/// 能从任务接口开始的任务。照常修复要指定存储位置，走 `/api/repair/resume`；读到损坏之后的
/// 核对只由常驻进程发起。
pub(crate) fn parse_kind(req: &Request) -> Result<Kind, (u16, String)> {
    match Kind::parse(param(req, "task")?) {
        Some(Kind::ResumeRepair) => Err(bad("照常修复要指定存储位置，用 /api/repair/resume")),
        Some(Kind::Recheck) => Err(bad("读到损坏之后的核对由常驻进程自己发起")),
        Some(k) => Ok(k),
        None => Err(bad("未知任务")),
    }
}

/// 同组的任务正在进行：说清是哪一个（检查、照常修复和读到损坏之后的核对算一组）。
pub(crate) fn busy(b: Busy) -> (u16, String) {
    (409, b.to_string())
}

/// 执行一个任务并等它做完（`/api/maintain`，给脚本用）。和在后台开始的一样登记，同一种任务
/// 已经在跑时同样拒绝。结果同样记进事件。
pub(crate) fn run_blocking(svc: &Services, kind: Kind) -> Result<String, (u16, String)> {
    let msg = svc
        .tasks
        .run(&svc.layer, kind, Origin::Manual)
        .map_err(busy)?
        .map_err(|e| (500, e.to_string()))?
        .message();
    svc.events.push(msg.clone());
    Ok(msg)
}

/// 开始一个任务，立刻返回它的编号。同一种任务已经在跑时拒绝。
pub(crate) fn start(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let kind = parse_kind(req)?;
    let task = svc.tasks.begin(kind, Origin::Manual).map_err(busy)?;
    let (layer, events) = (svc.layer.clone(), svc.events.clone());
    let id = task.id;
    // 这个线程异常退出时，`task` 被丢掉，登记处把它记成失败，不会一直占着“进行中”。
    std::thread::spawn(move || {
        let result = execute(&layer, kind, &mut |done, total| task.progress(done, total));
        events.push(match &result {
            Ok(r) => r.message(),
            Err(e) => format!("{} 失败：{e}", kind.name()),
        });
        task.end(&result);
    });
    Ok(Response::json(200, json::object(&[("id", id.to_string())])))
}

/// 取消一个进行中的任务。
pub(crate) fn cancel(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let id: u64 = param(req, "id")?.parse().map_err(|_| bad("id 要是数字"))?;
    svc.tasks
        .cancel(id)
        .map_err(|NotRunning| (404, "没有这个进行中的任务（可能已经结束）".into()))?;
    Ok(ok())
}

/// 上一次做完的整体检查的结果（JSON），没有做完过是 `null`；任务页和整体状态都用它。
pub(crate) fn last_check_json(svc: &Services) -> Result<String, (u16, String)> {
    let last = svc.layer.last_check().map_err(|e| (500, e.to_string()))?;
    check_json(svc, last)
}

/// 一次做完的检查（整体检查或一轮定期检查）的结果（JSON），没有是 `null`。
pub(crate) fn check_json(
    svc: &Services,
    last: Option<filestore_core::data::LastCheck>,
) -> Result<String, (u16, String)> {
    let names: std::collections::HashMap<_, _> = locations::list(&svc.meta)
        .map_err(|e| (500, e.to_string()))?
        .into_iter()
        .map(|l| (l.id, l.name))
        .collect();
    Ok(last.map_or("null".into(), |c| {
        json::object(&[
            ("at", c.at_ms.to_string()),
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

/// 进行中的任务、最近结束的任务（旧的在前）、常驻进程定期做的任务的安排、待删除表里的
/// 记录数、上次检查的结果和暂停了自动修复的存储位置。
/// `origin` 是谁发起的：`manual` 手动开始，`auto` 常驻进程自己发起。
pub(crate) fn list(svc: &Services) -> R {
    let running = svc
        .tasks
        .running()
        .iter()
        .map(|t| {
            json::object(&[
                ("id", t.id.to_string()),
                ("task", json::string(t.kind.name())),
                ("origin", json::string(t.origin.name())),
                ("started_at", t.started_at_ms.to_string()),
                ("done", t.done().to_string()),
                ("total", t.total().to_string()),
                // 现在各种任务都能取消；字段留着，界面按它决定显示不显示“取消”。
                ("cancellable", "true".into()),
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
                ("origin", json::string(t.origin.name())),
                ("started_at", t.started_at_ms.to_string()),
                ("finished_at", t.finished_at_ms.to_string()),
                ("ok", t.ok.to_string()),
                ("cancelled", t.cancelled.to_string()),
                ("message", json::string(&t.message)),
            ])
        })
        .collect();
    let scheduled = svc
        .tasks
        .schedules()
        .iter()
        .map(|s| {
            json::object(&[
                ("task", json::string(s.kind.name())),
                ("every", s.every_ms.to_string()),
                ("next_at", s.next_at_ms.to_string()),
            ])
        })
        .collect();
    let last_check = last_check_json(svc)?;
    Ok(Response::json(
        200,
        json::object(&[
            ("running", json::array(running)),
            ("finished", json::array(finished)),
            ("scheduled", json::array(scheduled)),
            (
                "pending_delete_count",
                svc.layer
                    .pending_delete_count()
                    .map_err(|e| (500, e.to_string()))?
                    .to_string(),
            ),
            ("last_check", last_check),
            ("repair_paused", crate::repair_api::paused_json(svc)?),
        ]),
    ))
}
