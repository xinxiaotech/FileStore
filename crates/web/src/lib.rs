//! 网页界面的服务端：本地 HTTP + JSON 接口，页面内嵌在二进制里。
//!
//! 写操作（非 GET）要带 `X-Requested-With: filestore` 头。没有设置登录时，`Host`、`Origin`
//! 必须是本机地址，防止别的网页借浏览器发请求；会在服务器上做事的操作（挂载、浏览目录）
//! 只接受来自本机的连接。设置环境变量 `FILESTORE_AUTH=用户名:密码` 后，所有请求（界面、接口、
//! WebDAV）都要通过 HTTP Basic 认证，认证通过的请求可以从别处访问和管理。

mod admin_api;
mod auth;
mod benchmark_api;
mod confirm_api;
mod counts;
mod dav;
mod drivers_api;
mod encryption_api;
mod files_api;
mod fs_api;
pub mod http;
mod json;
mod location_api;
mod location_preview_api;
mod mounts_api;
mod params;
mod periodic_api;
mod policy_api;
mod quarantine_api;
mod repair_api;
mod reply;
pub mod rules_api;
mod server;
mod setup;
mod snapshot_api;
mod status_api;
mod tasks_api;
mod webdav_api;

pub use filestore_core::events::Events;
pub use mounts_api::{MountControl, MountFlags, MountInfo, MountStatus};
pub use server::Server;
pub use setup::{CreateFn, CreateRequest, serve_setup};
pub use webdav_api::Webdav;

use std::sync::{Arc, Mutex};

use filestore_core::data::DataLayer;
use filestore_core::locations::{self, LiveLocations, LossDigest};
use filestore_core::meta::Meta;
use filestore_core::naming::path::parent_of;
use filestore_core::naming::{Fs, Kind};
use filestore_core::placement::DesiredState;
use filestore_core::storage::Config;
use filestore_core::storage::external::Registry;

use crate::auth::guard;
use crate::files_api::remove_tree;
use crate::fs_api::reserve_json;
use crate::http::{Request, Response};
use crate::json::strings;
use crate::location_api::{locations_json, tags_param};
use crate::params::{flag, need_post, param, reserve_param};
use crate::reply::{R, bad, fs_err, ok, uncounted};
use crate::server::spawn;
use crate::status_api::{events_json, status};

const INDEX: &str = include_str!("../assets/index.html");

/// 界面用到的各部分。
pub struct Services {
    pub fs: Arc<Fs>,
    pub meta: Arc<Meta>,
    pub layer: Arc<DataLayer>,
    pub live: Arc<LiveLocations>,
    /// 内置的和这台机器上装着的驱动。
    pub drivers: Arc<Registry>,
    /// 界面里最近的后台事件（新的在后）。
    pub events: Arc<Events>,
    /// 元数据库文件的路径，界面里提醒用户备份。
    pub db_path: String,
    /// 管理挂载的能力；没有就没有挂载功能。
    pub mounts: Option<Arc<dyn MountControl>>,
    /// `/dav/` 下的 WebDAV 开不开。
    pub webdav: Webdav,
    /// 网页实际监听的地址，界面里显示；`serve` 绑定端口之后填上，创建时留空。
    pub listen: std::sync::OnceLock<String>,
    /// 对单个文件的核对：进行中的和留着的结果。
    pub verify: filestore_core::data::VerifyRuns,
    /// 让常驻进程像收到退出信号一样停止（卸载全部挂载再退出）；没有就不能从网页停止。
    pub stop: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 这次启动以来最近一次检查元数据库的结果。
    pub db_check: Mutex<Option<admin_api::DbCheck>>,
    /// 后台任务的登记处：进行中的、最近结束的。常驻进程创建，和命令行接口共用。
    pub tasks: Arc<filestore_core::tasks::Tasks>,
    /// “对已有文件应用”列出的改动：等用户挑选、开始。
    pub apply_plans: Mutex<rules_api::Plans>,
    /// 正在算的存储位置改动的预览，用来问进度和取消。
    pub location_previews: location_preview_api::Previews,
    /// 数好的份数、大小，留着再用一会儿。
    pub counts: counts::PageCounts,
}

pub fn serve(svc: Arc<Services>, addr: &str) -> std::io::Result<Server> {
    let handler = svc.clone();
    let events = svc.events.clone();
    let server = spawn(
        addr,
        Arc::new(move |req| handle(&handler, req)),
        Arc::new(move |line| {
            events.push_crash(line);
        }),
    )?;
    let _ = svc.listen.set(server.addr.to_string());
    Ok(server)
}

fn index_page() -> Response {
    Response {
        status: 200,
        content_type: "text/html; charset=utf-8".into(),
        extra: vec![],
        body: INDEX.as_bytes().to_vec(),
        stream: None,
    }
}

fn handle(svc: &Services, mut req: Request) -> Response {
    if let Some(r) = guard(&req) {
        return r;
    }
    if req.path == "/dav" || req.path.starts_with("/dav/") {
        if !svc.webdav.on() {
            return Response::error(
                404,
                "WebDAV 没有开启：在网页的“访问方式”页打开，或者启动时加 --webdav",
            );
        }
        return dav::handle(svc, req);
    }
    if req.method != "GET"
        && req.headers.get("x-requested-with").map(String::as_str) != Some("filestore")
    {
        return Response::error(403, "missing X-Requested-With");
    }
    if req.method != "GET" && req.method != "POST" {
        return Response::error(405, "method not allowed");
    }
    if req.path == "/" {
        return index_page();
    }
    let result = route(svc, &mut req);
    match result {
        Ok(r) => r,
        Err((code, msg)) => Response::error(code, &msg),
    }
}

fn route(svc: &Services, req: &mut Request) -> R {
    let ctx = svc.fs.admin_ctx();
    match req.path.as_str() {
        "/api/status" => Ok(status(svc)),
        "/api/locations" => Ok(Response::json(200, locations_json(svc)?)),
        "/api/events" => Ok(Response::json(200, events_json(&svc.events))),
        "/api/location/desired" => {
            need_post(req)?;
            let desired =
                locations::parse_settable_desired(param(req, "desired")?).map_err(fs_err)?;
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
        "/api/location/cancel-drain" => {
            need_post(req)?;
            let back = locations::cancel_drain(&svc.meta, param(req, "name")?).map_err(fs_err)?;
            svc.live.invalidate();
            Ok(Response::json(
                200,
                json::object(&[("desired", json::string(locations::desired_name(back)))]),
            ))
        }
        "/api/location/online" => {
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
        "/api/setup" => Ok(Response::json(
            200,
            json::object(&[("needed", "false".into())]),
        )),
        "/api/mounts" => mounts_api::mounts(svc, req),
        "/api/mounts/mount" => mounts_api::mount(svc, req),
        "/api/mounts/umount" => mounts_api::umount(svc, req),
        "/api/mounts/remount" => mounts_api::remount(svc, req),
        "/api/mounts/forget" => mounts_api::forget(svc, req),
        "/api/mounts/auto-mount" => mounts_api::auto_mount(svc, req),
        "/api/webdav" => webdav_api::switch(svc, req),
        "/api/browse" => mounts_api::browse(req),
        "/api/browse/mkdir" => mounts_api::make_dir(req),
        "/api/location/usage" => {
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
        "/api/location/benchmark" => benchmark_api::start(svc, req),
        "/api/location/preview" => location_preview_api::get(svc, req),
        "/api/location/preview/progress" => location_preview_api::progress(svc, req),
        "/api/location/preview/cancel" => location_preview_api::cancel(svc, req),
        "/api/location/remove" => {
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
        "/api/location/reserve" => {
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
        "/api/fs/reserve" => {
            if req.method == "POST" {
                // builtin=1：去掉整个文件系统的设置，用内置默认。
                let setting = if flag(req, "builtin")? {
                    None
                } else {
                    Some(reserve_param(req)?)
                };
                filestore_core::reserve::set_global(&svc.meta, setting).map_err(fs_err)?;
                svc.live.invalidate();
            }
            let global = filestore_core::reserve::global(&svc.meta).map_err(fs_err)?;
            Ok(Response::json(
                200,
                json::object(&[
                    (
                        "setting",
                        global.map_or("null".into(), |r| reserve_json(&r)),
                    ),
                    (
                        "builtin",
                        reserve_json(&filestore_core::reserve::BUILTIN_RESERVE),
                    ),
                ]),
            ))
        }
        // 压缩的总开关：查看（GET）或设置（POST，`state` 是 on 或 off；或 `builtin=1` 改回内置默认）。
        "/api/fs/compression" => {
            use filestore_core::compression;
            if req.method == "POST" {
                let on = match flag(req, "builtin")? {
                    true => None,
                    false => match param(req, "state")? {
                        "on" => Some(true),
                        "off" => Some(false),
                        _ => return Err(bad("state 只能是 on 或 off")),
                    },
                };
                compression::set(&svc.meta, on).map_err(fs_err)?;
            }
            let now = compression::get(&svc.meta).map_err(fs_err)?;
            Ok(Response::json(
                200,
                json::object(&[
                    ("on", now.value.to_string()),
                    ("set", (!now.builtin).to_string()),
                    ("builtin", compression::BUILTIN.to_string()),
                ]),
            ))
        }
        "/api/fs/check-valid-for" => confirm_api::window(svc, req),
        "/api/waiting" => confirm_api::waiting(svc, req),
        "/api/waiting/delete" => confirm_api::delete_waiting(svc, req),
        "/api/periodic-check" => periodic_api::periodic(svc, req),
        "/api/location/check-every" => periodic_api::location(svc, req),
        // 离线后自动上线：`state` 是 on 或 off，要明说。
        "/api/location/auto-online" => {
            need_post(req)?;
            let on = match param(req, "state")? {
                "on" => true,
                "off" => false,
                _ => return Err(bad("state 只能是 on 或 off")),
            };
            locations::set_auto_online(&svc.meta, param(req, "name")?, on).map_err(fs_err)?;
            Ok(ok())
        }
        "/api/location/rename" => {
            need_post(req)?;
            locations::rename(&svc.meta, param(req, "name")?, param(req, "new_name")?)
                .map_err(fs_err)?;
            svc.live.invalidate();
            Ok(ok())
        }
        "/api/location/tags" => {
            need_post(req)?;
            let tags = tags_param(req)?;
            locations::set_tags(&svc.meta, param(req, "name")?, &tags).map_err(fs_err)?;
            svc.live.invalidate();
            Ok(ok())
        }
        "/api/encryption" => encryption_api::status(svc),
        "/api/encryption/master/prepare" => encryption_api::prepare(svc, req),
        "/api/encryption/master/export" => encryption_api::export(svc, req),
        "/api/encryption/master/confirm" => encryption_api::confirm(svc, req),
        "/api/encryption/master/import" => encryption_api::import(svc, req),
        "/api/encryption/master/change" => encryption_api::change(svc, req),
        "/api/location/encryption" => encryption_api::location(svc, req),
        "/api/drivers" => drivers_api::list(svc),
        "/api/drivers/info" => drivers_api::info(svc, req),
        "/api/drivers/enable" => drivers_api::enable(svc, req),
        "/api/drivers/disable" => drivers_api::disable(svc, req),
        "/api/location/add" => {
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
        "/api/policy" => policy_api::get(svc),
        "/api/policy/change" => policy_api::change(svc, req),
        "/api/rules" => rules_api::list(svc),
        "/api/rules/dir" => rules_api::of_dir(svc, req),
        "/api/rules/set" => rules_api::set(svc, req),
        "/api/rules/delete" => rules_api::delete(svc, req),
        "/api/rules/attach" => rules_api::attach(svc, req),
        "/api/rules/apply/plan" => rules_api::plan(svc, req),
        "/api/rules/apply/view" => rules_api::view(svc, req),
        "/api/rules/apply/start" => rules_api::start(svc, req),
        "/api/maintain" => {
            need_post(req)?;
            let kind = tasks_api::parse_kind(req)?;
            let msg = tasks_api::run_blocking(svc, kind)?;
            Ok(Response::json(
                200,
                json::object(&[("message", json::string(&msg))]),
            ))
        }
        "/api/tasks" => tasks_api::list(svc),
        "/api/tasks/start" => tasks_api::start(svc, req),
        "/api/reclaim/now" => tasks_api::delete_now(svc, req),
        "/api/tasks/cancel" => tasks_api::cancel(svc, req),
        "/api/tasks/pause" => tasks_api::pause(svc, req),
        "/api/tasks/pause-all" => tasks_api::pause_all(svc, req),
        "/api/tasks/limit" => tasks_api::limit(svc, req),
        "/api/quarantine" => quarantine_api::list(svc),
        "/api/quarantine/delete" => quarantine_api::delete(svc, req),
        "/api/repair/resume" => repair_api::resume(svc, req),
        "/api/recovery-hold/release" => repair_api::release_hold(svc, req),
        "/api/ls" => files_api::ls(svc, req),
        "/api/file" => files_api::file(svc, req),
        "/api/file/tags" => files_api::set_tags(svc, req),
        "/api/file/tile" => files_api::tile(svc, req),
        "/api/file/verify" => files_api::verify(svc, req),
        "/api/file/verify/start" => files_api::verify_control(svc, req, "start"),
        "/api/file/verify/cancel" => files_api::verify_control(svc, req, "cancel"),
        "/api/file/verify/close" => files_api::verify_control(svc, req, "close"),
        "/api/du" => files_api::du(svc, req),
        "/api/download/check" => files_api::download_check(svc, req),
        "/api/download" => files_api::download(svc, req),
        "/api/upload" => files_api::upload(svc, req),
        "/api/mkdir" => {
            need_post(req)?;
            let (dir, name) = parent_of(&svc.fs, &ctx, param(req, "path")?).map_err(fs_err)?;
            svc.fs
                .mkdir(&ctx, dir, &name, 0o755, 0o022)
                .map_err(fs_err)?;
            Ok(ok())
        }
        "/api/delete" => {
            need_post(req)?;
            let path = param(req, "path")?;
            if path.trim_matches('/').is_empty() {
                return Err(bad("不能删除根目录"));
            }
            let (dir, name) = parent_of(&svc.fs, &ctx, path).map_err(fs_err)?;
            let attr = svc.fs.lookup(&ctx, dir, &name).map_err(fs_err)?;
            if attr.kind == Kind::Dir {
                if !flag(req, "recursive")? {
                    svc.fs.rmdir(&ctx, dir, &name).map_err(fs_err)?;
                } else {
                    remove_tree(&svc.fs, &ctx, dir, &name, attr.ino).map_err(fs_err)?;
                }
            } else {
                svc.fs.unlink(&ctx, dir, &name).map_err(fs_err)?;
            }
            Ok(ok())
        }
        "/api/rename" => {
            need_post(req)?;
            let (sd, sn) = parent_of(&svc.fs, &ctx, param(req, "from")?).map_err(fs_err)?;
            let (dd, dn) = parent_of(&svc.fs, &ctx, param(req, "to")?).map_err(fs_err)?;
            svc.fs
                .rename(
                    &ctx,
                    sd,
                    &sn,
                    dd,
                    &dn,
                    filestore_core::naming::RenameFlags {
                        no_replace: true,
                        exchange: false,
                    },
                )
                .map_err(fs_err)?;
            Ok(ok())
        }
        "/api/metadata/check" => admin_api::metadata_check(svc, req),
        "/api/metadata/backup" => admin_api::metadata_backup(svc, req),
        "/api/metadata/snapshots" => snapshot_api::snapshots(svc, req),
        "/api/metadata/snapshot/settings" => snapshot_api::settings(svc, req),
        "/api/fs/name" => admin_api::fs_name(svc, req),
        "/api/stop" => admin_api::stop(svc, req),
        _ => Err((404, "not found".into())),
    }
}
