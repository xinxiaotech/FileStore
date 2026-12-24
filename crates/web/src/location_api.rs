//! 存储位置：列出来，添加、改设置、上线下线、移除。
//!
//! 改之前的预览在 `location_preview_api`，加密在 `encryption_api`，多久核对一遍在 `periodic_api`。

use filestore_core::locations;
use filestore_core::placement::{DesiredState, LocationNames, Tags};

use crate::fs_api::reserve_json;
use crate::http::Request;
use crate::json::strings;
use crate::params::param;
use crate::reply::{bad, uncounted};
use crate::{Services, benchmark_api, counts, json};

/// 参数 `tags`：存储位置标签，写成 `键=值`，用逗号分隔。
pub(crate) fn tags_param(req: &Request) -> Result<Tags, (u16, String)> {
    let mut tags = Tags::new();
    for kv in param(req, "tags")?.split(',').filter(|s| !s.is_empty()) {
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| bad("标签写成 键=值，用逗号分隔"))?;
        tags.insert(k.to_string(), v.to_string());
    }
    Ok(tags)
}

pub(crate) fn locations_json(svc: &Services) -> Result<String, (u16, String)> {
    let survey = counts::survey(svc, false).ok_or_else(uncounted)?;
    let pending = counts::pending(svc).ok_or_else(uncounted)?;
    let records = locations::list(&svc.meta).unwrap_or_default();
    let global = filestore_core::reserve::global(&svc.meta).ok().flatten();
    let check_global = filestore_core::periodic::global(&svc.meta).ok().flatten();
    let policy = filestore_core::policy_store::config(&svc.meta)
        .and_then(|c| Ok((c, filestore_core::policy_store::fallback(&svc.meta)?)));
    let names: LocationNames = records.iter().map(|r| (r.id, r.name.clone())).collect();
    let waiting = svc.live.waiting();
    // 判定离线之后还记着离线之前的数：不当成现在的。
    let online = |l| svc.live.health_of(l).is_some_and(|h| h.online());
    let mut disks = svc.layer.filesystems();
    disks.retain(|(l, _)| online(*l));
    let mut out = Vec::new();
    for r in records {
        let waiting = waiting.iter().find(|w| w.id == r.id);
        let auto = waiting.and_then(|w| w.auto.as_ref());
        let health = svc.live.health_of(r.id);
        let occ = survey
            .value
            .locations
            .get(&r.id)
            .cloned()
            .unwrap_or_default();
        // 排空中的：这次排空用不用备用存储位置，和挡着排空完成的副本（别处放不下的、等
        // 别的存储位置上线的、受保护的缓存副本）。
        let draining = r.desired == DesiredState::Drained;
        // 刚开始排空、还没有重新数完的是 null。
        let blockers = survey.value.drains.get(&r.id).filter(|_| draining);
        let (protected, waits) = (
            blockers.map(|b| b.protected),
            blockers.map(|b| b.waits.clone()),
        );
        let problem = svc.live.problem_of(r.id);
        let (total, free) = health.as_ref().map_or((None, None), |h| h.space());
        let free = free.filter(|_| online(r.id));
        let (setting, layer, reserve) = locations::effective_reserve(r.reserve, global, total);
        let (check_every, check_from) =
            filestore_core::periodic::resolve(r.check_every, check_global);
        // 按生效的周期现在到期的副本：份数和大小（不定期检查的、读不出来的是 null）。设置周期的
        // 对话框要说明。
        let check_due = check_every
            .ms()
            .map(|_| survey.value.due.get(&r.id).copied().unwrap_or_default());
        // 生效的设置里有比例，总空间却不知道：比例这部分暂按 0 算。
        let share_unknown = setting.percent.is_some_and(|p| p > 0.0) && total.is_none();
        // 和存储位置视图同一个判断：可用空间不高于保留空间。
        let reserve_hit = reserve > 0 && free.is_some_and(|f| f <= reserve);
        let last_error = health.as_ref().and_then(|h| h.last_error());
        let tags: Vec<String> = r
            .tags
            .iter()
            .map(|(k, v)| format!("{}:{}", json::string(k), json::string(v)))
            .collect();
        out.push(json::object(&[
            ("id", json::string(&r.id.to_string())),
            ("name", json::string(&r.name)),
            // 点名它的设置，移除之前要先改掉；设置读不出来时是 null。
            (
                "named_by",
                policy.as_ref().map_or("null".into(), |(c, f)| {
                    strings(&filestore_core::policy_store::naming(c, f.as_ref(), r.id))
                }),
            ),
            ("driver", json::string(&r.driver)),
            // 新写进去的加不加密；还没有换过来的有多少见 `/api/encryption`。
            ("encrypted", r.encrypted().to_string()),
            ("desired", json::string(locations::desired_name(r.desired))),
            (
                "drain_fallback",
                if draining {
                    r.drain_fallback.to_string()
                } else {
                    "null".into()
                },
            ),
            (
                "protected_count",
                json::opt_u64(protected.map(|p| p.0 as u64)),
            ),
            ("protected_bytes", json::opt_u64(protected.map(|p| p.1))),
            (
                "unplaced_count",
                json::opt_u64(waits.as_ref().map(|w| w.unplaced.0 as u64)),
            ),
            (
                "unplaced_bytes",
                json::opt_u64(waits.as_ref().map(|w| w.unplaced.1)),
            ),
            // 其中因为设置点名了它、又没有别的存储位置可选才放不下的，和是哪些设置。
            (
                "unplaced_named_count",
                json::opt_u64(waits.as_ref().map(|w| w.named.0 as u64)),
            ),
            (
                "unplaced_named_by",
                match (&waits, &policy) {
                    (Some(w), Ok((c, _))) => strings(
                        &filestore_core::policy_store::placements_text(c, &w.named_placements),
                    ),
                    _ => "null".into(),
                },
            ),
            // 别处的份数够了，但有的在这几个读不到的存储位置上。
            (
                "unreachable_count",
                json::opt_u64(waits.as_ref().map(|w| w.unreachable.0 as u64)),
            ),
            (
                "unreachable_bytes",
                json::opt_u64(waits.as_ref().map(|w| w.unreachable.1)),
            ),
            (
                "unreachable_at",
                waits.as_ref().map_or("null".into(), |w| {
                    strings(
                        &w.unreachable_at
                            .iter()
                            .map(|l| names.show(*l))
                            .collect::<Vec<_>>(),
                    )
                }),
            ),
            ("tags", format!("{{{}}}", tags.join(","))),
            // 下线或排空中：上线、取消排空之后回到的期望状态（启用或只读）。
            (
                "resume_desired",
                if matches!(r.desired, DesiredState::Offline | DesiredState::Drained) {
                    json::string(locations::desired_name(r.resume_desired))
                } else {
                    "null".into()
                },
            ),
            // 定期检查：生效的周期（毫秒，0 是不定期检查）、来自哪一层、存储位置自己的设置
            // （没有是 null，用整个文件系统的）。
            ("check_every", check_every.api_ms().to_string()),
            ("check_every_from", json::string(check_from.name())),
            (
                "check_every_setting",
                json::opt_u64(r.check_every.map(|c| c.api_ms())),
            ),
            (
                "check_due_count",
                json::opt_u64(check_due.map(|d| d.0 as u64)),
            ),
            ("check_due_bytes", json::opt_u64(check_due.map(|d| d.1))),
            (
                "online",
                health.as_ref().is_some_and(|h| h.online()).to_string(),
            ),
            ("attached", health.is_some().to_string()),
            // 判定离线、或者没有接入之后，又能访问了（读到了它自己的身份标记）。
            (
                "reachable",
                waiting.is_some_and(|w| w.reachable).to_string(),
            ),
            // 离线后自动上线的开关；现在离线、会自动上线的，还有又能访问之后要连着多久都能访问
            // （毫秒），和又能访问了的大约还有多久恢复。不会自动上线的是 null。
            ("auto_online", r.auto_online.to_string()),
            (
                "auto_back_wait",
                json::opt_u64(auto.map(|a| a.wait.as_millis() as u64)),
            ),
            (
                "auto_back_in",
                json::opt_u64(auto.and_then(|a| a.back_in).map(|d| d.as_millis() as u64)),
            ),
            // 这次离线之后试过、上一次失败的原因；和正在接入、过了好一会儿还没有回应。
            (
                "auto_back_failed",
                json::opt_string(auto.and_then(|a| a.failed.as_deref())),
            ),
            ("auto_back_stuck", auto.is_some_and(|a| a.stuck).to_string()),
            // 接连访问不到，正在确认是不是离线了：几秒后回到在线，或者判定离线。
            (
                "confirming",
                health.as_ref().is_some_and(|h| h.confirming()).to_string(),
            ),
            // 份数和大小是什么时候的（毫秒）：副本很多时不是每次都现数。
            ("counted_at", survey.at_ms.to_string()),
            ("replica_count", occ.replica_count.to_string()),
            ("replica_bytes", occ.replica_bytes.to_string()),
            // 这些副本解开之后多大：减去 replica_bytes 是压缩省下的。
            ("content_bytes", occ.content_bytes.to_string()),
            ("only_copy_count", occ.only_copy_count.to_string()),
            ("only_copy_bytes", occ.only_copy_bytes.to_string()),
            // 等着删除的文件；没有是 null。上面的份数含进行中的写入的登记，这里不含。
            (
                "pending_delete",
                pending.value.get(&r.id).map_or("null".into(), pending_json),
            ),
            ("pending_delete_count", occ.pending_delete_count.to_string()),
            ("quarantined_count", occ.quarantined_count.to_string()),
            (
                "fallback_replica_count",
                occ.fallback_replica_count.to_string(),
            ),
            (
                "fallback_replica_bytes",
                occ.fallback_replica_bytes.to_string(),
            ),
            // 测速：上次的结果、正在测的、现在能不能测。
            ("benchmark", benchmark_api::of_location(svc, r.id, &r.name)),
            ("total", json::opt_u64(total)),
            ("free", json::opt_u64(free)),
            // 和它在同一块盘上、因此共用上面两个数的别的存储位置。离线的、驱动给不出的不知道，不在里面。
            (
                "same_disk",
                strings(
                    &filestore_core::reserve::same_filesystem(&disks, r.id)
                        .map(|l| names.show(l))
                        .collect::<Vec<_>>(),
                ),
            ),
            // 保留空间：生效的字节数（0 是不保留），来自哪一层，这个存储位置自己的设置，
            // 是否已经触到。
            ("reserve", reserve.to_string()),
            ("reserve_from", json::string(layer.name())),
            (
                "reserve_setting",
                r.reserve.map_or("null".into(), |x| reserve_json(&x)),
            ),
            ("reserve_hit", reserve_hit.to_string()),
            ("reserve_share_unknown", share_unknown.to_string()),
            (
                "error",
                last_error
                    .as_ref()
                    .map(|e| e.message.clone())
                    .or(problem.map(|p| p.text))
                    .map_or("null".into(), |e| json::string(&e)),
            ),
            (
                "error_at",
                json::opt_u64(last_error.as_ref().map(|e| e.at_ms)),
            ),
            (
                "error_resolved",
                last_error.as_ref().is_some_and(|e| e.resolved).to_string(),
            ),
        ]));
    }
    Ok(json::array(out))
}

/// 等着删除的文件：份数，说得出大小的一共多大、说不出的有几份，最早和最晚什么时候可以删。
fn pending_json(p: &filestore_core::data::PendingDeletes) -> String {
    json::object(&[
        ("count", p.count.to_string()),
        ("bytes", p.bytes.to_string()),
        ("unsized_count", p.unsized_count.to_string()),
        ("first_due_at", p.first_due_ms.to_string()),
        ("last_due_at", p.last_due_ms.to_string()),
    ])
}
