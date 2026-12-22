//! 暂停了自动修复的存储位置：列出（任务页和整体状态都给），照常修复。恢复保护：查看和解除。

use filestore_core::locations;
use filestore_core::tasks::{Kind, Origin, Report};

use crate::http::Request;
use crate::{R, Services, fs_err, json, need_post, param};

/// 暂停了自动修复的存储位置（JSON 数组）：名字、id、暂缓修复的副本里丢失和损坏的份数、
/// 最近一次发现其中的副本有问题的时间。
pub(crate) fn paused_json(svc: &Services) -> Result<String, (u16, String)> {
    let names: std::collections::HashMap<_, _> = locations::list(&svc.meta)
        .map_err(fs_err)?
        .into_iter()
        .map(|l| (l.id, l.name))
        .collect();
    let pauses = svc.layer.repair_pauses().map_err(fs_err)?;
    Ok(json::array(
        pauses
            .iter()
            .map(|p| {
                json::object(&[
                    (
                        "location",
                        json::string(
                            names
                                .get(&p.location)
                                .map_or("已移除的存储位置", |n| n.as_str()),
                        ),
                    ),
                    ("location_id", json::string(&p.location.to_string())),
                    ("missing", p.missing.to_string()),
                    ("corrupt", p.corrupt.to_string()),
                    ("found_at", p.found_at.to_string()),
                ])
            })
            .collect(),
    ))
}

/// 恢复保护（JSON）：恢复的时间、来源（snapshot 或 backup）、快照取于什么时候、恢复之后做完过的
/// 检查的时间（没有是 null）和没查全的存储位置；没有保护时是 `null`。
pub(crate) fn hold_json(svc: &Services) -> Result<String, (u16, String)> {
    let Some(h) = svc.layer.recovery_hold().map_err(fs_err)? else {
        return Ok("null".into());
    };
    let records = locations::list(&svc.meta).map_err(fs_err)?;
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
                    .map(|id| {
                        json::string(
                            records
                                .iter()
                                .find(|r| r.id == *id)
                                .map_or("已移除的存储位置", |r| r.name.as_str()),
                        )
                    })
                    .collect(),
            ),
        ),
    ]))
}

/// 解除恢复保护，不等没查全的存储位置。没有保护、恢复之后还没有做完过检查时拒绝。
pub(crate) fn lift_hold(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    filestore_core::recovery::lift(&svc.meta).map_err(|e| (409, e.to_string()))?;
    svc.events
        .push("用户解除了恢复保护，不再等没查全的存储位置：照常回收和移除多余的副本".into());
    Ok(crate::ok())
}

/// 照常修复一个存储位置（`location` 是名字）：在后台按修复的规则处理它上面暂缓修复的副本，
/// 立刻返回任务编号。它没有暂停时拒绝；检查、另一次照常修复或读到损坏之后的核对在进行时排在
/// 后面，同一个存储位置的照常修复已经排着时并进那一次。
/// 隔离了副本的，做完之后调和马上开始（由任务登记处发起）。
pub(crate) fn resume(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let name = param(req, "location")?;
    let id = locations::list(&svc.meta)
        .map_err(fs_err)?
        .into_iter()
        .find(|l| l.name == name)
        .map(|l| l.id)
        .ok_or_else(|| (404, format!("没有名为 {name} 的存储位置")))?;
    if !svc.layer.repair_paused_at(id).map_err(fs_err)? {
        return Err((409, format!("{name} 没有暂停自动修复")));
    }
    let (layer, events) = (svc.layer.clone(), svc.events.clone());
    let target = name.to_string();
    let name = target.clone();
    let submitted = svc.tasks.submit(
        Kind::ResumeRepair,
        Origin::Manual,
        Some(target),
        Box::new(move |task| {
            let result = layer
                .resume_repair_with(id, &mut |done, total| task.progress(done, total))
                .map(Report::ResumeRepair);
            events.push(match &result {
                Ok(r) => format!("{name}：{}", r.message()),
                Err(e) => format!("照常修复 {name} 失败：{e}"),
            });
            result
        }),
    );
    Ok(crate::tasks_api::submitted_json(submitted))
}
