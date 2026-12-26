//! 网页界面的服务端：本地 HTTP + JSON 接口，页面内嵌在二进制里。
//!
//! 写操作（非 GET）要带 `X-Requested-With: filestore` 头。没有设置登录时，只接受来自本机的
//! 连接，而且 `Host`、`Origin` 必须是本机地址，防止别的网页借浏览器发请求。设置环境变量 `FILESTORE_AUTH=用户名:密码` 后，所有请求（界面、接口、
//! WebDAV）都要通过 HTTP Basic 认证，认证通过的请求可以从别处访问和管理。

mod accounts_api;
mod admin_api;
mod auth;
mod benchmark_api;
mod confirm_api;
mod counts;
mod dav;
mod drivers_api;
mod encryption_api;
mod file_info_api;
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
mod service_api;
mod setup;
mod snapshot_api;
mod status_api;
mod tasks_api;
mod transfer_api;
mod webdav_api;

pub use auth::{check_login, login_from_file};
pub use filestore_core::events::Events;
pub use mounts_api::{MountControl, MountFlags, MountInfo, MountStatus};
pub use server::Server;
pub use service_api::{Registered, ServiceControl, ServiceState};
pub use setup::{CreateFn, CreateRequest, serve_setup};
pub use webdav_api::Webdav;

use std::sync::{Arc, Mutex};

use filestore_core::data::DataLayer;
use filestore_core::locations::LiveLocations;
use filestore_core::meta::Meta;
use filestore_core::naming::Fs;
use filestore_core::storage::external::Registry;

use crate::auth::guard;
use crate::http::{Request, Response};
use crate::reply::R;
use crate::server::spawn;

const INDEX: &str = include_str!("../assets/index.html");

/// FileStore 自己的许可。
pub const LICENSE: &str = include_str!("../../../LICENSE");
/// 编进程序和网页界面的第三方组件和它们的许可文本，由 `licenses/generate.py` 生成。
pub const THIRD_PARTY_LICENSES: &str = include_str!("../../../licenses/THIRD-PARTY-LICENSES.txt");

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
    /// 看、改自动启动的登记。
    pub service: Box<dyn ServiceControl>,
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

/// 界面里“第三方组件的许可”链接到这里。
fn licenses_page() -> Response {
    Response {
        status: 200,
        content_type: "text/plain; charset=utf-8".into(),
        extra: vec![],
        body: THIRD_PARTY_LICENSES.as_bytes().to_vec(),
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
    if req.path == "/third-party-licenses.txt" {
        return licenses_page();
    }
    let result = route(svc, &mut req);
    match result {
        Ok(r) => r,
        Err((code, msg)) => Response::error(code, &msg),
    }
}

fn route(svc: &Services, req: &mut Request) -> R {
    match req.path.as_str() {
        "/api/status" => Ok(status_api::status(svc)),
        "/api/locations" => location_api::list(svc),
        "/api/events" => Ok(status_api::events(svc)),
        "/api/location/desired" => location_api::set_desired(svc, req),
        "/api/location/cancel-drain" => location_api::cancel_drain(svc, req),
        "/api/location/online" => location_api::online(svc, req),
        "/api/setup" => Ok(Response::json(
            200,
            json::object(&[("needed", "false".into())]),
        )),
        "/api/mounts" => mounts_api::mounts(svc),
        "/api/mounts/mount" => mounts_api::mount(svc, req),
        "/api/mounts/umount" => mounts_api::umount(svc, req),
        "/api/mounts/remount" => mounts_api::remount(svc, req),
        "/api/mounts/forget" => mounts_api::forget(svc, req),
        "/api/mounts/auto-mount" => mounts_api::auto_mount(svc, req),
        "/api/webdav" => webdav_api::switch(svc, req),
        "/api/browse" => mounts_api::browse(req),
        "/api/browse/mkdir" => mounts_api::make_dir(req),
        "/api/location/usage" => location_api::usage(svc, req),
        "/api/location/benchmark" => benchmark_api::start(svc, req),
        "/api/location/merge" => location_api::merge(svc, req),
        "/api/location/segments" => location_api::segments(svc, req),
        "/api/location/preview" => location_preview_api::get(svc, req),
        "/api/location/preview/progress" => location_preview_api::progress(svc, req),
        "/api/location/preview/cancel" => location_preview_api::cancel(svc, req),
        "/api/location/remove" => location_api::remove(svc, req),
        "/api/location/reserve" => location_api::set_reserve(svc, req),
        "/api/fs/reserve" => fs_api::reserve(svc, req),
        "/api/fs/compression" => fs_api::compression(svc, req),
        "/api/fs/check-valid-for" => confirm_api::window(svc, req),
        "/api/waiting" => confirm_api::waiting(svc, req),
        "/api/waiting/delete" => confirm_api::delete_waiting(svc, req),
        "/api/periodic-check" => periodic_api::periodic(svc, req),
        "/api/location/check-every" => periodic_api::location(svc, req),
        "/api/location/auto-online" => location_api::set_auto_online(svc, req),
        "/api/location/rename" => location_api::rename(svc, req),
        "/api/location/tags" => location_api::set_tags(svc, req),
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
        "/api/location/add" => location_api::add(svc, req),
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
        "/api/maintain" => tasks_api::maintain(svc, req),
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
        "/api/file" => file_info_api::file(svc, req),
        "/api/file/tags" => file_info_api::set_tags(svc, req),
        "/api/file/tile" => file_info_api::tile(svc, req),
        "/api/file/verify" => file_info_api::verify(svc, req),
        "/api/file/verify/start" => file_info_api::verify_control(svc, req, "start"),
        "/api/file/verify/cancel" => file_info_api::verify_control(svc, req, "cancel"),
        "/api/file/verify/close" => file_info_api::verify_control(svc, req, "close"),
        "/api/du" => files_api::du(svc, req),
        "/api/download/check" => transfer_api::download_check(svc, req),
        "/api/download" => transfer_api::download(svc, req),
        "/api/upload" => transfer_api::upload(svc, req),
        "/api/mkdir" => files_api::mkdir(svc, req),
        "/api/delete" => files_api::delete(svc, req),
        "/api/rename" => files_api::rename(svc, req),
        "/api/metadata/check" => admin_api::metadata_check(svc, req),
        "/api/metadata/backup" => admin_api::metadata_backup(svc, req),
        "/api/metadata/snapshots" => snapshot_api::snapshots(svc, req),
        "/api/metadata/snapshot/settings" => snapshot_api::settings(svc, req),
        "/api/fs/name" => admin_api::fs_name(svc, req),
        "/api/fs/root-owner" => accounts_api::set_root_owner(svc, req),
        "/api/account" => accounts_api::account(req),
        "/api/service" => service_api::state(svc),
        "/api/service/register" => service_api::register(svc, req),
        "/api/stop" => admin_api::stop(svc, req),
        _ => Err((404, "not found".into())),
    }
}
