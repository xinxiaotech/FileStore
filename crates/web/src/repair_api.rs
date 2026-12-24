//! 暂停了自动修复的存储位置：列出（任务页和整体状态都给），继续修复。恢复后保护：查看和解除。

use filestore_core::locations;

use crate::http::Request;
use crate::params::{need_post, param};
use crate::reply::{R, fs_err};
use crate::{Services, json};

/// 暂停了自动修复的存储位置（JSON 数组）：名字、id、暂缓修复的副本里丢失和损坏的份数、
/// 最近一次发现其中的副本有问题的时间。
pub(crate) fn paused_json(svc: &Services) -> Result<String, (u16, String)> {
    let names = locations::names(&svc.meta).map_err(fs_err)?;
    let pauses = svc.layer.repair_pauses().map_err(fs_err)?;
    Ok(json::array(
        pauses
            .iter()
            .map(|p| {
                json::object(&[
                    ("location", json::string(&names.show(p.location))),
                    ("location_id", json::string(&p.location.to_string())),
                    ("missing", p.missing.to_string()),
                    ("corrupt", p.corrupt.to_string()),
                    ("found_at", p.found_at.to_string()),
                ])
            })
            .collect(),
    ))
}

/// 恢复后保护（JSON）：恢复的时间、来源（snapshot 或 backup）、快照取于什么时候、恢复之后做完过的
/// 检查的时间（没有是 null）和没查全的存储位置；没有保护时是 `null`。
pub(crate) fn hold_json(svc: &Services) -> Result<String, (u16, String)> {
    let Some(h) = svc.layer.recovery_hold().map_err(fs_err)? else {
        return Ok("null".into());
    };
    let names = locations::names(&svc.meta).map_err(fs_err)?;
    let missing = h.checked.as_ref().map_or(&[][..], |c| &c.missing);
    Ok(json::object(&[
        ("since", h.since_ms.to_string()),
        ("origin", json::string(h.origin.name())),
        ("data_at", json::opt_u64(h.data_at_ms)),
        (
            "checked_at",
            json::opt_u64(h.checked.as_ref().map(|c| c.at_ms)),
        ),
        (
            "missing",
            json::array(
                missing
                    .iter()
                    .map(|id| json::string(&names.show(*id)))
                    .collect(),
            ),
        ),
    ]))
}

/// 解除恢复后保护，不等没查全的存储位置。没有保护、恢复之后还没有做完过检查时拒绝。
pub(crate) fn release_hold(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    filestore_core::recovery::release(&svc.meta).map_err(fs_err)?;
    svc.events
        .push("用户解除了恢复后保护，不再等没查全的存储位置：照常回收和移除多余的副本".into());
    Ok(crate::reply::ok())
}

/// 继续修复一个存储位置（`location` 是名字）：在后台按修复的规则处理它上面暂缓修复的副本，
/// 立刻返回任务编号。它没有暂停时拒绝；检查、另一次继续修复或读到损坏之后的核对在进行时排在
/// 后面，同一个存储位置的继续修复已经排着时并进那一次。
/// 隔离了副本的，做完之后调和马上开始（由任务登记处发起）。
pub(crate) fn resume(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let name = param(req, "location")?;
    let submitted = svc
        .tasks
        .start_resume_repair(&svc.layer, &svc.events, name)
        .map_err(fs_err)?;
    Ok(crate::tasks_api::submitted_json(submitted))
}
