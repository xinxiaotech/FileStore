//! 暂停了自动修复的存储位置：列出（任务页和整体状态都给），照常修复。

use filestore_core::locations;
use filestore_core::tasks::{Kind, Origin, Report};

use crate::http::{Request, Response};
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

/// 照常修复一个存储位置（`location` 是名字）：在后台按修复的规则处理它上面暂缓修复的副本，
/// 立刻返回任务编号。它没有暂停时、检查或另一次照常修复在进行时拒绝。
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
    let task = svc
        .tasks
        .begin(Kind::ResumeRepair, Origin::Manual)
        .map_err(|_| (409, "检查或照常修复正在进行，等它结束".to_string()))?;
    let (layer, events) = (svc.layer.clone(), svc.events.clone());
    let task_id = task.id;
    let name = name.to_string();
    std::thread::spawn(move || {
        let result = layer
            .resume_repair_with(id, &mut |done, total| task.progress(done, total))
            .map(Report::ResumeRepair);
        events.push(match &result {
            Ok(r) => format!("{name}：{}", r.message()),
            Err(e) => format!("照常修复 {name} 失败：{e}"),
        });
        task.end(&result);
    });
    Ok(Response::json(
        200,
        json::object(&[("id", task_id.to_string())]),
    ))
}
