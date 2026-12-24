//! 整体状态，和留着的后台事件。

use filestore_core::naming::ROOT;
use filestore_core::placement::{Locations, ObservedState};

use crate::auth::auth_configured;
use crate::http::Response;
use crate::json::strings;
use crate::mounts_api::MountStatus;
use crate::server::listen_is_loopback;
use crate::{
    Events, Services, admin_api, counts, encryption_api, json, mounts_api, repair_api,
    snapshot_api, tasks_api,
};

/// 留着的后台事件（旧的在前）的 JSON。
pub(crate) fn events_json(events: &Events) -> String {
    json::array(
        events
            .list()
            .iter()
            .map(|e| json::object(&[("at", e.at_ms.to_string()), ("text", json::string(&e.text))]))
            .collect(),
    )
}

pub(crate) fn status(svc: &Services) -> Response {
    let owner = filestore_core::naming::root_owner(&svc.meta).ok().flatten();
    let (missing, key_problem) = encryption_api::missing(svc);
    let survey = counts::survey(svc, false);
    // 数不出来的是 null，不当成零。
    let counted = |of: &dyn Fn(&filestore_core::data::Survey) -> u64| {
        json::opt_u64(survey.as_ref().map(|s| of(&s.value)))
    };
    let (total, free) = svc.layer.capacity();
    let locs = svc.live.locations();
    let online = locs
        .iter()
        .filter(|l| l.observed == ObservedState::Online)
        .count();
    Response::json(
        200,
        json::object(&[
            ("dirty_bytes", svc.layer.dirty_bytes().to_string()),
            // 下面几个数是什么时候的（毫秒）：副本很多时不是每次都现数。
            (
                "counted_at",
                json::opt_u64(survey.as_ref().map(|s| s.at_ms)),
            ),
            (
                "cache_only_object_count",
                counted(&|s| s.cache_only.0 as u64),
            ),
            ("cache_only_bytes", counted(&|s| s.cache_only.1)),
            // 副本不足的 object，和其中按现在的存储位置（都在线、可写）也补不齐的。
            ("short_object_count", counted(&|s| s.short_count().0 as u64)),
            ("short_bytes", counted(&|s| s.short_bytes())),
            (
                "unfillable_object_count",
                counted(&|s| s.short_count().1 as u64),
            ),
            // 靠缓存副本才达到保底份数的 object（只有缓存副本的也在其中）。
            (
                "protected_cache_object_count",
                counted(&|s| s.protected_cache.0 as u64),
            ),
            ("protected_cache_bytes", counted(&|s| s.protected_cache.1)),
            ("location_count", locs.len().to_string()),
            ("online_location_count", online.to_string()),
            ("capacity_total", total.to_string()),
            ("capacity_free", free.to_string()),
            ("root", ROOT.to_string()),
            (
                "name",
                json::string(&svc.meta.fs_name().ok().flatten().unwrap_or_default()),
            ),
            ("owner_uid", json::opt_u64(owner.map(|(u, _)| u as u64))),
            ("owner_gid", json::opt_u64(owner.map(|(_, g)| g as u64))),
            ("created_at", json::opt_u64(svc.meta.created_at().ok())),
            ("db_path", json::string(&svc.db_path)),
            (
                "db_bytes",
                json::opt_u64(std::fs::metadata(&svc.db_path).ok().map(|m| m.len())),
            ),
            ("webdav", svc.webdav.on().to_string()),
            // 这次启动带了 --webdav：在网页上关掉，下次带着它启动又会打开。
            ("webdav_by_flag", svc.webdav.by_flag().to_string()),
            // 本机配置里记着打开：不带 --webdav 启动也会打开。
            ("webdav_recorded", svc.webdav.recorded().to_string()),
            ("host", json::string(&mounts_api::host_name())),
            ("platform", json::string(mounts_api::platform())),
            (
                "listen",
                json::string(svc.listen.get().map_or("", String::as_str)),
            ),
            ("auth", auth_configured().to_string()),
            // 只监听本机，别的机器连不上。
            (
                "listen_local",
                svc.listen
                    .get()
                    .is_none_or(|l| listen_is_loopback(l))
                    .to_string(),
            ),
            (
                // 只数挂着的：被外部卸载的留在列表里，但不算。
                "mount_count",
                svc.mounts
                    .as_ref()
                    .map_or(0, |m| {
                        let list = m.list();
                        list.iter()
                            .filter(|m| m.status == MountStatus::Mounted)
                            .count()
                    })
                    .to_string(),
            ),
            (
                "tile_size",
                json::opt_u64(svc.meta.tile_size().ok().flatten()),
            ),
            (
                "schema_version",
                filestore_core::meta::SCHEMA_VERSION.to_string(),
            ),
            // 不再用的数据留多久才删（毫秒）。
            (
                "reclaim_grace",
                svc.layer.reclaim_grace().as_millis().to_string(),
            ),
            ("backup", admin_api::backup_json(svc)),
            ("snapshot", snapshot_api::brief_json(svc)),
            ("db_check", admin_api::db_check_json(svc)),
            ("can_stop", svc.stop.is_some().to_string()),
            // 现在被隔离、还没删除的副本数。
            (
                "quarantined_count",
                svc.layer.quarantined_count().unwrap_or(0).to_string(),
            ),
            // 现在记着的、副本完好却解不开的 object 数（读取或检查发现过的）。
            (
                "undecodable_object_count",
                filestore_core::data::undecodable_count(&svc.meta)
                    .unwrap_or(0)
                    .to_string(),
            ),
            (
                "last_check",
                tasks_api::last_check_json(svc).unwrap_or_else(|_| "null".into()),
            ),
            // 暂停了自动修复的存储位置。
            (
                "repair_paused",
                repair_api::paused_json(svc).unwrap_or_else(|_| "[]".into()),
            ),
            // 点名了已经移除的存储位置的设置，每个这样的存储位置一句；读不出来时是空的。
            (
                "named_removed",
                strings(
                    &svc.meta
                        .with(|c| filestore_core::policy_store::naming_removed(c))
                        .unwrap_or_default(),
                ),
            ),
            // 要用、但这台机器上没有的主密钥的编号；不缺（或者没有用过加密）时是 null。
            ("master_key_missing", json::opt_string(missing.as_deref())),
            // 这台机器上存主密钥的文件读不出来的原因。
            (
                "master_key_problem",
                json::opt_string(key_problem.as_deref()),
            ),
            // 元数据库恢复之后的恢复后保护；没有是 null。
            (
                "recovery_hold",
                repair_api::hold_json(svc).unwrap_or_else(|_| "null".into()),
            ),
        ]),
    )
}

/// `GET /api/events`：留着的后台事件。
pub(crate) fn events(svc: &Services) -> Response {
    Response::json(200, events_json(&svc.events))
}
