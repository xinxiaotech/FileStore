//! 后台任务的网页接口：手动开始（在后台线程里跑，接口立刻返回）、取消、列出进行中的任务
//! （包括常驻进程自己发起的）、进度、最近的结果、定期任务的安排和上次检查的结果。
//! 任务本身登记在核心库的 `tasks` 里。

use filestore_core::locations;
use filestore_core::tasks::{Kind, NotRunning, Origin, Status, Submitted, execute};

use crate::http::{Request, Response};
use crate::{R, Services, bad, flag, json, need_post, ok, param};

/// 能从任务接口开始的任务。照常修复要指定存储位置，走 `/api/repair/resume`；读到损坏之后的
/// 核对只由常驻进程发起；对已有文件应用新文件规则要先列出改动、带着挑选开始，走
/// `/api/rules/apply/plan` 和 `/api/rules/apply/start`；测速走 `/api/location/speed-test`。
pub(crate) fn parse_kind(req: &Request) -> Result<Kind, (u16, String)> {
    match Kind::parse(param(req, "task")?) {
        Some(Kind::ResumeRepair) => Err(bad("照常修复要指定存储位置，用 /api/repair/resume")),
        Some(Kind::DropWaiting) => Err(bad("不等了直接删要说是哪一批，用 /api/waiting/drop")),
        Some(Kind::Recheck) => Err(bad("读到损坏之后的核对由常驻进程自己发起")),
        Some(Kind::ApplyRules) => Err(bad(
            "对已有文件应用新文件规则要先列出改动再挑选开始，用 /api/rules/apply/plan 和 /api/rules/apply/start",
        )),
        Some(Kind::SpeedTest) => Err(bad("测速要指定存储位置，用 /api/location/speed-test")),
        Some(k) => Ok(k),
        None => Err(bad("未知任务")),
    }
}

/// 执行一个任务并等它做完（`/api/maintain`，给脚本用）。和在后台开始的一样登记：同组的任务
/// 在进行时排在后面。结果同样记进事件。
pub(crate) fn run_blocking(svc: &Services, kind: Kind) -> Result<String, (u16, String)> {
    let id = submit(svc, kind, Origin::Manual).id;
    loop {
        match svc.tasks.wait(id, std::time::Duration::from_secs(3600)) {
            Status::Finished(f) if f.ok => return Ok(f.message),
            Status::Finished(f) => return Err((500, f.message)),
            Status::Unknown => return Err((500, "任务的记录已经不在了".into())),
            Status::Queued(_) | Status::Running(_) => {}
        }
    }
}

/// 交给登记处一个手动开始的任务：同组的任务在进行时排在后面。做完把结果记进事件。
pub(crate) fn submit(svc: &Services, kind: Kind, origin: Origin) -> Submitted {
    let (layer, events) = (svc.layer.clone(), svc.events.clone());
    svc.tasks.submit(
        kind,
        origin,
        None,
        Box::new(move |task| {
            let result = execute(&layer, kind, &mut |done, total| task.progress(done, total));
            events.push(match &result {
                Ok(r) => r.message(),
                Err(e) => format!("{}失败：{e}", kind.label(origin)),
            });
            result
        }),
    )
}

/// 交来的任务的编号、是不是排着、是不是并进了原来排着的那一次（JSON）。
pub(crate) fn submitted_json(s: Submitted) -> Response {
    Response::json(
        200,
        json::object(&[
            ("id", s.id.to_string()),
            ("queued", s.queued.to_string()),
            ("merged", s.merged.to_string()),
        ]),
    )
}

/// 开始一个任务，立刻返回它的编号。同组的任务在进行时排在它后面，和排着的一模一样的合并。
pub(crate) fn start(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let kind = parse_kind(req)?;
    Ok(submitted_json(submit(svc, kind, Origin::Manual)))
}

/// 不等宽限期，现在就删等着删除的文件：把它们改成已到期，接着开始一次回收，立刻返回。正在读它们的
/// 程序会读到错误，界面要先说明。`name`：只改这个存储位置上的。`until` 必须给：只改到期
/// 不晚于这个时间（毫秒）的，也就是调用方列出来过的那些。恢复保护期间、它离线时拒绝。
pub(crate) fn delete_now(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let only = match req.query.get("name") {
        None => None,
        Some(name) => Some(
            locations::list(&svc.meta)
                .map_err(|e| (500, e.to_string()))?
                .into_iter()
                .find(|l| l.name == *name)
                .map(|l| l.id)
                .ok_or((404, format!("没有名为 {name} 的存储位置")))?,
        ),
    };
    let until: u64 = param(req, "until")?
        .parse()
        .map_err(|_| bad("until 要是毫秒时间戳"))?;
    svc.layer
        .end_grace_now(only, Some(until))
        .map_err(|e| match e {
            filestore_core::data::DataError::Invalid(m) => (409, m),
            e => (500, e.to_string()),
        })?;
    Ok(submitted_json(submit(svc, Kind::Reclaim, Origin::Manual)))
}

/// 取消一个进行中或者排着的任务。
pub(crate) fn cancel(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let id: u64 = param(req, "id")?.parse().map_err(|_| bad("id 要是数字"))?;
    svc.tasks
        .cancel(id)
        .map_err(|NotRunning| (404, "没有这个进行中或排着的任务（可能已经结束）".into()))?;
    Ok(ok())
}

/// 暂停（`paused=1`）或继续（不给 `paused`）一个进行中的任务：它在下一个取消点（两份之间）等着，
/// 只在这次运行里有效。
pub(crate) fn pause(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let id: u64 = param(req, "id")?.parse().map_err(|_| bad("id 要是数字"))?;
    svc.tasks
        .pause(id, flag(req, "paused")?)
        .map_err(|NotRunning| (404, "没有这个进行中的任务（可能已经结束）".into()))?;
    Ok(ok())
}

/// 暂停（`paused=1`）或继续（不给 `paused`）所有进行中的任务。
pub(crate) fn pause_all(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    svc.tasks.pause_all(flag(req, "paused")?);
    Ok(ok())
}

/// 设置一种任务的限速：`bytes` 是每秒最多读写的字节数，0 是不限；不给 `bytes` 的请求拒绝
/// （和保留空间的接口一样，免得漏了参数被当成不限）。记在文件系统的设置里，进行中的这种任务
/// 马上按它限速。回收只删东西，不能限速。
pub(crate) fn limit(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let kind = Kind::parse(param(req, "task")?).ok_or_else(|| bad("未知任务"))?;
    let bytes = param(req, "bytes")?
        .parse::<u64>()
        .map_err(|_| bad("bytes 要是非负整数（每秒字节数，0 是不限）"))?;
    svc.tasks
        .set_limit(kind, Some(bytes).filter(|&b| b > 0))
        .map_err(|e| match e {
            filestore_core::data::DataError::Invalid(m) => bad(m),
            e => (500, e.to_string()),
        })?;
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

/// 进行中的任务、排着的任务（先交来的在前）、最近结束的任务（旧的在前）、常驻进程定期做的任务的安排、待删除表里的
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
                ("target", json::opt_string(t.target.as_deref())),
                ("started_at", t.started_at_ms.to_string()),
                ("done", t.done().to_string()),
                ("total", t.total().to_string()),
                // 现在各种任务都能取消；字段留着，界面按它决定显示不显示“取消”。
                ("cancellable", "true".into()),
                ("cancelling", t.cancelling().to_string()),
                ("paused", t.paused().to_string()),
                // 暂停已经生效（停在了两份之间）；暂停之后、手上那一份做完之前是假。
                ("pause_reached", t.pause_reached().to_string()),
                ("limit", json::opt_u64(t.limit())),
                ("moved", t.moved().to_string()),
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
                ("target", json::opt_string(t.target.as_deref())),
                ("started_at", t.started_at_ms.to_string()),
                ("finished_at", t.finished_at_ms.to_string()),
                ("ok", t.ok.to_string()),
                ("cancelled", t.cancelled.to_string()),
                ("interrupted", t.interrupted.to_string()),
                ("message", json::string(&t.message)),
            ])
        })
        .collect();
    let queued = svc
        .tasks
        .queued()
        .iter()
        .map(|q| {
            json::object(&[
                ("id", q.id.to_string()),
                ("task", json::string(q.kind.name())),
                ("origin", json::string(q.origin.name())),
                ("target", json::opt_string(q.target.as_deref())),
                ("queued_at", q.queued_at_ms.to_string()),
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
    // 调和被暂停时，副本不足的 object 有多少（概览据此提醒）；没有暂停的调和时不算（要数全部
    // object，不在每次刷新时做）。
    let reconcile_paused = svc
        .tasks
        .running()
        .iter()
        .any(|t| t.kind == Kind::Reconcile && t.paused());
    let paused_short = if reconcile_paused {
        let copies = filestore_core::policy_store::get(&svc.meta)
            .ok()
            .and_then(|p| p.expected_placement.first().map(|r| r.count))
            .map_or(1, |c| match c {
                filestore_core::placement::Count::N(n) => n,
                _ => 1,
            });
        let survey = crate::counts::survey(svc, false).ok_or_else(crate::uncounted)?;
        survey.value.short_of(copies).to_string()
    } else {
        "null".into()
    };
    Ok(Response::json(
        200,
        json::object(&[
            ("running", json::array(running)),
            ("queued", json::array(queued)),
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
            ("reconcile_paused_short", paused_short),
            (
                "limits",
                json::array(
                    svc.tasks
                        .limits()
                        .iter()
                        .map(|(k, l)| {
                            json::object(&[
                                ("task", json::string(k.name())),
                                ("bytes_per_sec", l.to_string()),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("repair_paused", crate::repair_api::paused_json(svc)?),
        ]),
    ))
}
