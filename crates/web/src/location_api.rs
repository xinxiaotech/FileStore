//! 存储位置：列出来，添加、改设置、上线下线、移除。
//!
//! 改之前的预览在 `location_preview_api`，加密在 `encryption_api`，多久核对一遍在 `periodic_api`。

use filestore_core::locations::{self, LossDigest};
use filestore_core::placement::{DesiredState, LocationNames, Tags};
use filestore_core::storage::{Config, SegmentInfo, StorageError};

use crate::fs_api::reserve_json;
use crate::http::{Request, Response};
use crate::json::strings;
use crate::params::{flag, need_post, param, reserve_param};
use crate::reply::{R, bad, fs_err, ok, uncounted};
use crate::{Services, benchmark_api, counts, http, json};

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
        let stat = health.as_ref().map(|h| h.stat()).unwrap_or_default();
        let merge = stat.merge.unwrap_or_default();
        let total = stat.total;
        // 正在合并的占着的，做完就还回来。
        let free = stat.free.map(|f| f.saturating_add(merge.copied));
        let free = free.filter(|_| online(r.id));
        let (setting, layer, reserve) =
            filestore_core::reserve::effective(r.reserve, global, total, merge.keep_free);
        // 删掉了、还占着的，和合并得怎样；不用合并的驱动没有。
        let merging = svc.layer.merge_state(r.id).filter(|_| online(r.id));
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
            // 删掉了、还占着的字节数，合并之后才腾出来；删掉就腾出空间的驱动是 null。
            (
                "reclaimable",
                json::opt_u64(stat.reclaimable.filter(|_| online(r.id))),
            ),
            (
                "merge",
                merging.map_or("null".into(), |m| {
                    json::object(&[
                        // 现在是哪种情形，和给人看的一句（没有还占着的是 null）。
                        ("case", json::string(m.case.name())),
                        ("text", json::opt_string(m.text().as_deref())),
                        // 过多久自己再试；不是在等时间的是 null。
                        (
                            "retry_ms",
                            json::opt_u64(m.retry().map(|d| d.as_millis() as u64)),
                        ),
                        ("freed", m.freed.to_string()),
                        ("remaining", m.remaining.to_string()),
                        ("problem", json::opt_string(m.problem.as_deref())),
                        // 可能还有该去掉的旧内容：没有还占着的，也还要合并一遍。
                        ("old_content", m.old.to_string()),
                        // 有几个段文件有读不出来、认不出来的地方。
                        ("damaged", merge.damaged.to_string()),
                    ])
                }),
            ),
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
        // 有的一直删不掉：给人看的一句（和命令行一样）、驱动说的原因、从什么时候起；没有是 null。
        (
            "problem",
            p.problem.as_ref().map_or("null".into(), |x| {
                use filestore_core::clock::{Clock as _, SystemClock};
                let now = SystemClock.now().0;
                json::object(&[
                    ("text", json::string(&x.text(now))),
                    ("why", json::string(&x.why)),
                    ("since", x.since_ms.to_string()),
                ])
            }),
        ),
    ])
}

/// `GET /api/locations`：每个存储位置的设置、状态、空间和上面有多少数据。
pub(crate) fn list(svc: &Services) -> R {
    Ok(Response::json(200, locations_json(svc)?))
}

/// `POST /api/location/desired`：启用、设为只读、下线、排空。
pub(crate) fn set_desired(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let desired = locations::parse_settable_desired(param(req, "desired")?).map_err(fs_err)?;
    let name = param(req, "name")?;
    // no_fallback=1：这次排空不用备用存储位置。只和排空一起用。
    let no_fallback = flag(req, "no_fallback")?;
    if desired == DesiredState::Drained {
        locations::drain(&svc.meta, name, !no_fallback).map_err(fs_err)?;
    } else if no_fallback {
        return Err(bad("no_fallback 只能和 desired=drained 一起用"));
    } else {
        locations::set_desired(&svc.meta, name, desired).map_err(fs_err)?;
    }
    // 下线的不再接入：放开它，进行中的调用结束后目录上的锁随之放开。
    svc.live.release_taken_offline(&svc.layer);
    svc.live.invalidate();
    Ok(ok())
}

/// `POST /api/location/merge`：现在就合并 `name`，把删掉了、还占着的全部腾出来，立刻返回任务的编号。
pub(crate) fn merge(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let s = svc
        .tasks
        .start_merge(&svc.layer, &svc.events, param(req, "name")?)
        .map_err(fs_err)?;
    Ok(crate::tasks_api::submitted_json(s))
}

/// `GET /api/location/segments`：`name` 的全部段文件，照写下的先后。离线的、不用段文件的报错。
pub(crate) fn segments(svc: &Services, req: &Request) -> R {
    let l = locations::by_name(&svc.meta, param(req, "name")?).map_err(fs_err)?;
    // 离线的也说得出用不用。
    if l.driver != "local-segments" {
        return Err(bad("这个存储位置不用段文件"));
    }
    let all = svc.layer.segments_of(l.id).map_err(|e| match e {
        StorageError::Unavailable => (503, "它现在离线，看不到段文件".to_string()),
        e => (503, e.to_string()),
    })?;
    let one = |s: &SegmentInfo| {
        json::object(&[
            ("name", json::string(&s.name)),
            // 整个读不懂的不知道多大，是 null。
            ("bytes", json::opt_u64(s.len)),
            ("objects", s.objects.to_string()),
            ("live_bytes", s.live.to_string()),
            ("unused_bytes", s.unused.to_string()),
            ("state", json::string(s.state.name())),
            ("why", json::opt_string(s.state.why())),
        ])
    };
    Ok(Response::json(
        200,
        json::array(all.iter().map(one).collect()),
    ))
}

/// `POST /api/location/cancel-drain`：取消排空，回答回到了哪个期望状态。
pub(crate) fn cancel_drain(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let back = locations::cancel_drain(&svc.meta, param(req, "name")?).map_err(fs_err)?;
    svc.live.invalidate();
    Ok(Response::json(
        200,
        json::object(&[("desired", json::string(locations::desired_name(back)))]),
    ))
}

/// `POST /api/location/online`：上线，核对身份标记。
pub(crate) fn online(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    match svc
        .live
        .bring_online(&svc.layer, svc.drivers.as_ref(), param(req, "name")?)
    {
        Ok(r) => Ok(Response::json(
            200,
            json::object(&[
                (
                    "already",
                    (r == locations::BroughtOnline::Already).to_string(),
                ),
                // 上线之后的期望状态：下线的回到下线之前的（启用或只读）。
                (
                    "desired",
                    match r {
                        locations::BroughtOnline::Online(d) => {
                            json::string(locations::desired_name(d))
                        }
                        locations::BroughtOnline::Already => "null".into(),
                    },
                ),
            ]),
        )),
        // 身份标记不符：界面要说明读到的像是哪个存储位置。
        Err(
            ref e @ locations::OnlineError::Mismatch {
                expected,
                found,
                ref found_name,
                ref path,
            },
        ) => Ok(Response::json(
            409,
            json::object(&[
                ("error", json::string(&e.to_string())),
                ("expected_id", json::string(&expected.to_string())),
                ("found_id", json::string(&found.to_string())),
                (
                    "found_name",
                    found_name.as_deref().map_or("null".into(), json::string),
                ),
                ("path", path.as_deref().map_or("null".into(), json::string)),
            ]),
        )),
        Err(locations::OnlineError::Control(e)) => Err(fs_err(e)),
        Err(e) => Err((409, e.to_string())),
    }
}

/// `GET /api/location/usage`：上面有多少数据。
pub(crate) fn usage(svc: &Services, req: &Request) -> R {
    let name = param(req, "name")?;
    let id = locations::by_name(&svc.meta, name).map_err(fs_err)?.id;
    // 下线、移除之前要现数的，宁可等：`fresh=1`。
    let survey = counts::survey(svc, flag(req, "fresh")?).ok_or_else(uncounted)?;
    let o = survey.value.locations.get(&id).cloned().unwrap_or_default();
    Ok(Response::json(
        200,
        json::object(&[
            ("counted_at", survey.at_ms.to_string()),
            ("replica_count", o.replica_count.to_string()),
            ("only_copy_count", o.only_copy_count.to_string()),
            ("only_copy_bytes", o.only_copy_bytes.to_string()),
            ("pending_delete_count", o.pending_delete_count.to_string()),
            ("quarantined_count", o.quarantined_count.to_string()),
            ("quarantined_bytes", o.quarantined_bytes.to_string()),
            (
                "fallback_replica_count",
                o.fallback_replica_count.to_string(),
            ),
            (
                "fallback_replica_bytes",
                o.fallback_replica_bytes.to_string(),
            ),
        ]),
    ))
}

/// `POST /api/location/remove`：移除。
pub(crate) fn remove(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let name = param(req, "name")?;
    let id = locations::by_name(&svc.meta, name).map_err(fs_err)?.id;
    // 强制移除必须带上 confirm，照抄用户看过的那次预览给的：会读不到的数据和那时不一样就拒绝。
    // 不带就不移除，不能让人没看过就丢数据。
    let force = flag(req, "force")?;
    let confirmed = if force {
        let shown = req.query.get("confirm").and_then(|v| LossDigest::parse(v));
        Some(shown.ok_or_else(|| {
            bad("强制移除要带上预览给的 confirm（见 /api/location/preview?change=remove）")
        })?)
    } else {
        None
    };
    svc.live.invalidate();
    let removed = locations::remove_confirmed(
        &svc.meta,
        name,
        force,
        &svc.layer.location_view(),
        confirmed,
    )
    .map_err(fs_err)?;
    svc.live.detach(&svc.layer, id);
    Ok(Response::json(
        200,
        json::object(&[
            ("lost", removed.lost.to_string()),
            ("unreadable", removed.unreadable.to_string()),
            ("quarantined", removed.quarantined.to_string()),
            // 还点名它的设置（强制移除时可能有）：从此显示“已移除的存储位置”。
            ("named_by", strings(&removed.named_by)),
        ]),
    ))
}

/// `POST /api/location/reserve`：它自己的保留空间。
pub(crate) fn set_reserve(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    // inherit=1：去掉这个存储位置自己的设置，用整个文件系统的。
    let setting = if flag(req, "inherit")? {
        None
    } else {
        Some(reserve_param(req)?)
    };
    locations::set_reserve(&svc.meta, param(req, "name")?, setting).map_err(fs_err)?;
    svc.live.invalidate();
    Ok(ok())
}

/// 离线后自动上线：`state` 是 on 或 off，要明说。
pub(crate) fn set_auto_online(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let on = match param(req, "state")? {
        "on" => true,
        "off" => false,
        _ => return Err(bad("state 只能是 on 或 off")),
    };
    locations::set_auto_online(&svc.meta, param(req, "name")?, on).map_err(fs_err)?;
    Ok(ok())
}

/// `POST /api/location/rename`：改名。
pub(crate) fn rename(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    locations::rename(&svc.meta, param(req, "name")?, param(req, "new_name")?).map_err(fs_err)?;
    svc.live.invalidate();
    Ok(ok())
}

/// `POST /api/location/tags`：整组换掉标签。
pub(crate) fn set_tags(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let tags = tags_param(req)?;
    locations::set_tags(&svc.meta, param(req, "name")?, &tags).map_err(fs_err)?;
    svc.live.invalidate();
    Ok(ok())
}

/// `POST /api/location/add`：添加并接入。
pub(crate) fn add(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    let mut cfg = Config::new();
    // 里面可能有密钥，地址会被别的程序记下来：可以放在表单编码的请求体里。
    let config = if req.body_len > 0 {
        let form = http::read_form(req)?;
        let config = form.into_iter().find(|(k, _)| k == "config");
        config.ok_or_else(|| bad("请求体里缺少 config"))?.1
    } else {
        param(req, "config")?.to_string()
    };
    for line in config.lines().filter(|l| !l.trim().is_empty()) {
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| bad("配置项要写成 键=值，一行一个"))?;
        cfg = cfg.with(k.trim(), v.trim());
    }
    let name = param(req, "name")?;
    // 添加之后是待启用；enable=1 马上启用。
    let enable = flag(req, "enable")?;
    let driver = param(req, "driver")?;
    // 没有说要不要加密时，网络上的驱动默认加密。
    let encrypt = match req.query.get("encrypt").map(String::as_str) {
        Some("1" | "true") => true,
        Some("0" | "false") => false,
        Some(v) => return Err(bad(format!("参数 encrypt 只能是 1 或 0：{v}"))),
        None => filestore_core::storage::DriverSource::find(&*svc.drivers, driver)
            .is_ok_and(|d| d.network()),
    };
    locations::add_with(
        &svc.meta,
        svc.drivers.as_ref(),
        &filestore_core::clock::SystemClock,
        name,
        driver,
        cfg,
        encrypt,
    )
    .map_err(fs_err)?;
    if enable {
        locations::set_desired(&svc.meta, name, DesiredState::Enabled).map_err(fs_err)?;
    }
    // 添加成功后立即接入，不用重启：待启用的也要看得到空间。
    svc.live
        .attach_new(&svc.layer, svc.drivers.as_ref(), name)
        .map_err(|e| (500, format!("已经添加了“{name}”，但现在接入不上：{e}")))?;
    Ok(ok())
}
