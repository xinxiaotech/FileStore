//! 网页界面的服务端：本地 HTTP + JSON 接口，页面内嵌在二进制里。
//!
//! 写操作（非 GET）要带 `X-Requested-With: filestore` 头。没有设置登录时，`Host`、`Origin`
//! 必须是本机地址，防止别的网页借浏览器发请求；会在服务器上做事的操作（挂载、浏览目录）
//! 只接受来自本机的连接。设置环境变量 `FILESTORE_AUTH=用户名:密码` 后，所有请求（界面、接口、
//! WebDAV）都要通过 HTTP Basic 认证，认证通过的请求可以从别处访问和管理。

mod admin_api;
mod confirm_api;
mod counts;
mod dav;
mod drivers_api;
mod encryption_api;
mod files_api;
pub mod http;
mod json;
mod location_api;
mod mounts_api;
mod periodic_api;
mod policy_api;
mod quarantine_api;
mod repair_api;
pub mod rules_api;
mod snapshot_api;
mod speed_api;
mod tasks_api;
mod webdav_api;

pub use mounts_api::{MountControl, MountFlags, MountInfo, MountStatus};
pub use webdav_api::Webdav;

use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use filestore_core::data::{DataError, DataLayer};
use filestore_core::keys::KeyError;
use filestore_core::locations::{self, ControlError, LiveLocations, LossDigest};
use filestore_core::meta::Meta;
use filestore_core::naming::path::{PathError, parent_of};
use filestore_core::naming::{Ctx, Fs, FsError, Ino, Kind, ROOT};
use filestore_core::placement::{DesiredState, LocationNames, Locations, ObservedState, Tags};
use filestore_core::reserve::Reserve;
use filestore_core::storage::Config;
use filestore_core::storage::external::Registry;
use filestore_core::util::caught;

use http::{Request, Response};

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
    pub location_previews: location_api::Previews,
    /// 数好的份数、大小，留着再用一会儿。
    pub counts: counts::PageCounts,
}

pub struct Server {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Server {
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn serve(svc: Arc<Services>, addr: &str) -> std::io::Result<Server> {
    let handler = svc.clone();
    let events = svc.events.clone();
    let server = spawn(
        addr,
        Arc::new(move |req| handle(&handler, req)),
        Arc::new(move |line| events.push_crash(line)),
    )?;
    let _ = svc.listen.set(server.addr.to_string());
    Ok(server)
}

/// 创建页提交的内容。
pub struct CreateRequest {
    /// tile 大小（字节）。
    pub tile_size: u64,
    /// 用户在页面上改过的元数据库路径；没改时是 `None`，用默认的。
    pub path: Option<String>,
    /// 文件系统名称；没填时是 `None`。
    pub name: Option<String>,
    /// 所有者（uid, gid）；没填时是 `None`，用运行服务的用户。
    pub owner: Option<(u32, u32)>,
}

/// 创建文件系统的回调。
pub type CreateFn = Arc<dyn Fn(CreateRequest) -> Result<(), String> + Send + Sync>;

/// 所有者写成 `UID` 或 `UID:GID`（只写 UID 时 GID 同它）。
fn parse_owner(s: &str) -> Option<(u32, u32)> {
    match s.split_once(':') {
        Some((u, g)) => Some((u.trim().parse().ok()?, g.trim().parse().ok()?)),
        None => {
            let u = s.trim().parse().ok()?;
            Some((u, u))
        }
    }
}

/// 监听地址是不是本机：只有本机的页面才允许改元数据库的路径。
fn listen_is_loopback(addr: &str) -> bool {
    let host = addr.rsplit_once(':').map_or(addr, |(h, _)| h);
    let host = host.trim_matches(['[', ']']);
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// 还没有文件系统时的服务：只有一个创建页面。`create` 成功后由调用方停掉它，
/// 换成正常的服务；页面会一直等到正常的服务起来再刷新。
/// `db_path` 是默认的元数据库路径，页面上显示它。
pub fn serve_setup(addr: &str, db_path: String, create: CreateFn) -> std::io::Result<Server> {
    let can_choose = listen_is_loopback(addr);
    spawn(
        addr,
        Arc::new(move |req| handle_setup(&create, &db_path, can_choose, req)),
        Arc::new(|_| {}),
    )
}

pub const DEFAULT_TILE_SIZE: u64 = 64 * 1024 * 1024;

fn handle_setup(create: &CreateFn, db_path: &str, can_choose: bool, req: Request) -> Response {
    if let Some(r) = guard(&req) {
        return r;
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => index_page(),
        ("GET", "/api/setup") => Response::json(
            200,
            json::object(&[
                ("needed", "true".into()),
                ("default_tile_size", DEFAULT_TILE_SIZE.to_string()),
                ("db_path", json::string(db_path)),
                ("can_choose_path", can_choose.to_string()),
            ]),
        ),
        ("POST", "/api/setup/create") => {
            if req.headers.get("x-requested-with").map(String::as_str) != Some("filestore") {
                return Response::error(403, "missing X-Requested-With");
            }
            let tile = match param(&req, "tile_size").map(|s| s.parse::<u64>()) {
                Ok(Ok(n)) if n > 0 => n,
                Ok(_) => return Response::error(400, "tile 大小必须是正整数"),
                Err((c, m)) => return Response::error(c, &m),
            };
            let path = param(&req, "path").ok().filter(|p| !p.is_empty());
            if path.is_some() && !can_choose {
                return Response::error(403, "服务没有监听在本机地址，不能在页面上改路径");
            }
            let name = param(&req, "name")
                .ok()
                .map(str::trim)
                .filter(|n| !n.is_empty());
            let owner = match param(&req, "owner").ok().map(str::trim) {
                None | Some("") => None,
                Some(o) => match parse_owner(o) {
                    Some(o) => Some(o),
                    None => {
                        return Response::error(400, "所有者要写成 UID 或 UID:GID，都是数字");
                    }
                },
            };
            match create(CreateRequest {
                tile_size: tile,
                path: path.map(str::to_string),
                name: name.map(str::to_string),
                owner,
            }) {
                Ok(()) => ok(),
                Err(e) => Response::error(500, &e),
            }
        }
        _ => Response::error(503, "还没有创建文件系统"),
    }
}

/// 处理一个请求时崩溃了，只这个请求失败：回答 500（响应还没开始发时），并用 `crashed` 告诉用户。
fn spawn(
    addr: &str,
    handler: Arc<dyn Fn(Request) -> Response + Send + Sync>,
    crashed: Arc<dyn Fn(String) + Send + Sync>,
) -> std::io::Result<Server> {
    let listener = TcpListener::bind(addr)?;
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() && !auth_configured() {
        eprintln!(
            "警告：界面监听在 {addr}，没有登录保护，同网络的人都能管理你的文件；可设置环境变量 FILESTORE_AUTH=用户名:密码"
        );
    }
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    let (handler, crashed) = (handler.clone(), crashed.clone());
                    std::thread::spawn(move || {
                        let crashed = |why| {
                            let line = format!("处理网页请求时遇到程序错误：{why}");
                            crashed(line.clone());
                            Response::error(500, &line)
                        };
                        let resp = match http::read_request(&stream) {
                            Ok(req) => caught(|| handler(req)).unwrap_or_else(crashed),
                            Err(code) => Response::error(code, "bad request"),
                        };
                        // 发到一半崩溃的，连接就这样断开，对方收到的比说好的短。
                        if let Err(why) = caught(|| http::write_response(&stream, resp)) {
                            crashed(why);
                        }
                        // 请求体没读完就关连接，系统会发 RST，客户端可能读不到响应：
                        // 先关写端，再把对方还在发的内容有限地读掉。
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = std::io::copy(&mut (&stream).take(1 << 20), &mut std::io::sink());
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    Ok(Server {
        addr,
        stop,
        handle: Some(handle),
    })
}

fn is_local_host(h: &str) -> bool {
    let host = h.rsplit_once(':').map_or(h, |(a, p)| {
        if p.chars().all(|c| c.is_ascii_digit()) {
            a
        } else {
            h
        }
    });
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Host 和 Origin 检查，拒绝时返回响应。
/// 是否设置了登录（环境变量 `FILESTORE_AUTH=用户名:密码`）。
pub(crate) fn auth_configured() -> bool {
    std::env::var("FILESTORE_AUTH").is_ok_and(|v| !v.is_empty())
}

fn authorized(req: &Request) -> bool {
    let Ok(want) = std::env::var("FILESTORE_AUTH") else {
        return true;
    };
    let Some(v) = req.headers.get("authorization") else {
        return false;
    };
    let Some(b64) = v.strip_prefix("Basic ") else {
        return false;
    };
    base64_decode(b64.trim()).is_some_and(|got| got == want.as_bytes())
}

pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn guard(req: &Request) -> Option<Response> {
    if auth_configured() {
        // 有登录保护时，没有通过认证的请求一律拒绝；通过的可以从任何地址访问，
        // Host 和 Origin 的限制不再需要。
        if authorized(req) {
            return None;
        }
        let mut r = Response::error(401, "需要登录");
        r.extra.push((
            "WWW-Authenticate".into(),
            "Basic realm=\"FileStore\"".into(),
        ));
        return Some(r);
    }
    if svc_is_loopback_required() {
        match req.headers.get("host") {
            Some(h) if is_local_host(h) => {}
            _ => return Some(Response::error(403, "host not allowed")),
        }
        if let Some(o) = req.headers.get("origin") {
            let host = o.split("://").nth(1).unwrap_or("");
            if !is_local_host(host) {
                return Some(Response::error(403, "origin not allowed"));
            }
        }
    }
    None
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

/// Host 校验始终开启（监听在非本机地址时用户也是用自己的地址访问，这时放开）。
fn svc_is_loopback_required() -> bool {
    std::env::var("FILESTORE_WEB_ANY_HOST").is_err()
}

type R = Result<Response, (u16, String)>;

fn bad(msg: impl ToString) -> (u16, String) {
    (400, msg.to_string())
}

/// 没有做成的原因属于哪一种，决定回答哪个状态码：1. 给的东西不对 400，没有它 404；2. 现在的状态不允许
/// 409；3. 读写不了存储位置 503，没有空间 507；4. 别的（元数据库出错、内容坏了）500。
trait Status: ToString {
    fn status(&self) -> u16;
}

impl Status for DataError {
    fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) => 400,
            Self::BlobNotFound => 404,
            Self::NotNow(_) => 409,
            Self::BufferFull | Self::MinCopiesNotMet { no_space: true, .. } => 507,
            Self::ObjectUnavailable(_)
            | Self::Storage(_)
            | Self::NoLocation
            | Self::MinCopiesNotMet { .. }
            | Self::Quarantined(_) => 503,
            Self::Corrupt(_) | Self::Undecodable(..) | Self::RegistrationLost | Self::Meta(_) => {
                500
            }
        }
    }
}

impl Status for FsError {
    fn status(&self) -> u16 {
        match self {
            Self::Rejected(_) | Self::Invalid | Self::NameTooLong | Self::NotDir | Self::IsDir => {
                400
            }
            Self::Access | Self::Perm => 403,
            Self::NoSuch(_) | Self::NotFound | Self::NoAttr => 404,
            Self::Exists | Self::NotEmpty => 409,
            Self::Data(e) => e.status(),
            Self::Meta(_) => 500,
        }
    }
}

impl Status for PathError {
    fn status(&self) -> u16 {
        self.why.status()
    }
}

impl Status for ControlError {
    fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) => 400,
            Self::NoSuch(_) => 404,
            Self::StillNamed(_) | Self::NotNow(_) => 409,
            Self::Data(e) => e.status(),
        }
    }
}

impl Status for KeyError {
    fn status(&self) -> u16 {
        match self {
            Self::NoMaster(_) | Self::Other(_) => 409,
            Self::Control(e) => e.status(),
            Self::Damaged(_) => 500,
        }
    }
}

fn fs_err(e: impl Status) -> (u16, String) {
    (e.status(), e.to_string())
}

fn param<'a>(req: &'a Request, name: &str) -> Result<&'a str, (u16, String)> {
    req.query
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| bad(format!("缺少参数 {name}")))
}

/// 开关参数：不给是假，`1` 或 `true` 是真，别的值拒绝（免得 `0`、`false` 被当成给了）。
pub(crate) fn flag(req: &Request, name: &str) -> Result<bool, (u16, String)> {
    match req.query.get(name).map(String::as_str) {
        None => Ok(false),
        Some("1" | "true") => Ok(true),
        Some(v) => Err(bad(format!(
            "参数 {name} 只能是 1 或 true，不要关时不给：{v}"
        ))),
    }
}

/// 参数 `tags`：存储位置标签，写成 `键=值`，用逗号分隔。
fn tags_param(req: &Request) -> Result<Tags, (u16, String)> {
    let mut tags = Tags::new();
    for kv in param(req, "tags")?.split(',').filter(|s| !s.is_empty()) {
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| bad("标签写成 键=值，用逗号分隔"))?;
        tags.insert(k.to_string(), v.to_string());
    }
    Ok(tags)
}

/// 保留空间的一层设置：`bytes`（字节数）和 `percent`（占总空间的百分比）至少给一个，
/// 都给时取较大者；不保留要明说（`bytes=0`）。两个都不给的拒绝：漏了参数不能当成不保留。
fn reserve_param(req: &Request) -> Result<Reserve, (u16, String)> {
    let get = |name: &str| req.query.get(name).filter(|v| !v.is_empty());
    let bytes = get("bytes")
        .map(|v| {
            v.parse::<u64>()
                .map_err(|_| bad(format!("bytes 要是非负整数：{v}")))
        })
        .transpose()?;
    let percent = get("percent")
        .map(|v| {
            v.parse::<f64>()
                .map_err(|_| bad(format!("percent 要是数：{v}")))
        })
        .transpose()?;
    let text = match (bytes, percent) {
        (Some(b), Some(p)) => format!("{b},{p}%"),
        (Some(b), None) => b.to_string(),
        (None, Some(p)) => format!("{p}%"),
        (None, None) => {
            return Err(bad(
                "要给 bytes 或 percent（不保留写 bytes=0）；改回沿用、用内置默认分别用 inherit=1、builtin=1",
            ));
        }
    };
    Reserve::parse(&text).map_err(bad)
}

/// 一层保留空间的设置：`{"bytes": 字节数或 null, "percent": 百分比或 null}`。
fn reserve_json(r: &Reserve) -> String {
    json::object(&[
        ("bytes", json::opt_u64(r.bytes)),
        (
            "percent",
            r.percent.map_or("null".into(), |p| p.to_string()),
        ),
    ])
}

fn need_post(req: &Request) -> Result<(), (u16, String)> {
    if req.method == "POST" {
        Ok(())
    } else {
        Err((405, "需要 POST".into()))
    }
}

pub use filestore_core::events::Events;

/// 留着的后台事件（旧的在前）的 JSON。
fn events_json(events: &Events) -> String {
    json::array(
        events
            .list()
            .iter()
            .map(|e| json::object(&[("at", e.at_ms.to_string()), ("text", json::string(&e.text))]))
            .collect(),
    )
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
        "/api/location/speed-test" => speed_api::start(svc, req),
        "/api/location/preview" => location_api::get(svc, req),
        "/api/location/preview/progress" => location_api::progress(svc, req),
        "/api/location/preview/cancel" => location_api::cancel(svc, req),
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
            // inherit=1：去掉这个存储位置自己的设置，沿用文件系统级的。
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
                // builtin=1：去掉文件系统级的设置，用内置默认。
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
        "/api/fs/confirm-window" => confirm_api::window(svc, req),
        "/api/waiting" => confirm_api::waiting(svc, req),
        "/api/waiting/drop" => confirm_api::drop_waiting(svc, req),
        "/api/periodic-check" => periodic_api::periodic(svc, req),
        "/api/location/check-every" => periodic_api::location(svc, req),
        // 意外离线后自动恢复：`state` 是 on 或 off，要明说。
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
        "/api/recovery-hold/lift" => repair_api::lift_hold(svc, req),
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
        "/api/metadata/verify" => admin_api::metadata_verify(svc, req),
        "/api/metadata/backup" => admin_api::metadata_backup(svc, req),
        "/api/metadata/snapshots" => snapshot_api::snapshots(svc, req),
        "/api/metadata/snapshot/settings" => snapshot_api::settings(svc, req),
        "/api/fs/name" => admin_api::fs_name(svc, req),
        "/api/stop" => admin_api::stop(svc, req),
        _ => Err((404, "not found".into())),
    }
}

fn ok() -> Response {
    Response::json(200, "{\"ok\":true}".into())
}

fn remove_tree(fs: &Fs, ctx: &Ctx, dir: Ino, name: &str, ino: Ino) -> Result<(), FsError> {
    let mut after: Option<String> = None;
    loop {
        let page = fs.readdir(ctx, ino, after.as_deref(), 1000)?;
        if page.is_empty() {
            break;
        }
        for e in &page {
            if e.name == "." || e.name == ".." {
                continue;
            }
            if e.kind == Kind::Dir {
                remove_tree(fs, ctx, ino, &e.name, e.ino)?;
            } else {
                fs.unlink(ctx, ino, &e.name)?;
            }
        }
        // 删掉的条目已不在目录里，从头再读。
        after = None;
        if page.iter().all(|e| e.name == "." || e.name == "..") {
            break;
        }
    }
    fs.rmdir(ctx, dir, name)
}

fn status(svc: &Services) -> Response {
    let owner = filestore_core::naming::root_owner(&svc.meta).ok().flatten();
    let (missing, key_problem) = encryption_api::missing(svc);
    let survey = counts::survey(svc, false);
    let (cache_only, protected, short) = survey.as_ref().map_or_else(Default::default, |s| {
        let v = &s.value;
        (v.cache_only, v.protected_cache, v.short_count())
    });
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
            ("cache_only_object_count", cache_only.0.to_string()),
            ("cache_only_bytes", cache_only.1.to_string()),
            // 副本不足的 object，和其中按现在的存储位置（都在线、可写）也补不齐的。
            ("short_object_count", short.0.to_string()),
            ("unfillable_object_count", short.1.to_string()),
            // 靠缓存副本才达到保底份数的 object（只有缓存副本的也在其中）。
            ("protected_cache_object_count", protected.0.to_string()),
            ("protected_cache_bytes", protected.1.to_string()),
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
            // 没有登录时也接受用别的地址打开的请求（FILESTORE_WEB_ANY_HOST）。
            ("any_host", (!svc_is_loopback_required()).to_string()),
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
            ("gc_grace", svc.layer.gc_grace().as_millis().to_string()),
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
            // 元数据库恢复之后的恢复保护；没有是 null。
            (
                "recovery_hold",
                repair_api::hold_json(svc).unwrap_or_else(|_| "null".into()),
            ),
        ]),
    )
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

fn strings(list: &[String]) -> String {
    json::array(list.iter().map(|s| json::string(s)).collect())
}

/// 数不出来时的错误。
fn uncounted() -> (u16, String) {
    (
        500,
        "数不出存储位置上有多少副本：元数据库读不出来，或者服务正在停止".into(),
    )
}

fn locations_json(svc: &Services) -> Result<String, (u16, String)> {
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
        // 排空中的：这次排空用不用备用存储位置，和挡着排空完成的副本（预期位置放不下的、等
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
            // （没有是 null，跟随文件系统级的）。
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
            // 意外离线后自动恢复的开关；现在离线、会自动恢复的，还有又能访问之后要连着多久都能访问
            // （毫秒），和又能访问了的大约还有多久恢复。不会自动恢复的是 null。
            ("auto_online", r.auto_online.to_string()),
            (
                "auto_back_wait",
                json::opt_u64(auto.map(|a| a.wait.as_millis() as u64)),
            ),
            (
                "auto_back_in",
                json::opt_u64(auto.and_then(|a| a.back_in).map(|d| d.as_millis() as u64)),
            ),
            // 这次离线之后试过、上一次没有成功的原因；和正在接入、过了好一会儿还没有回应。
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
            ("speed_test", speed_api::of_location(svc, r.id, &r.name)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// 状态码看种类，不看说明里的字：元数据库出错不是用户写错了，也不是没有这个东西。
    #[test]
    fn the_status_code_follows_the_kind_of_error() {
        let meta = || DataError::Meta("no such table：不存在".into());
        assert_eq!(meta().status(), 500);
        assert_eq!(FsError::Data(meta()).status(), 500);
        assert_eq!(KeyError::from(meta()).status(), 500);
        assert_eq!(ControlError::from(meta()).status(), 500);
        let path = PathError {
            path: "/已存在".into(),
            why: FsError::NotFound,
        };
        assert_eq!(fs_err(path), (404, "/已存在：不存在".into()));
        assert_eq!(FsError::Data(DataError::BufferFull).status(), 507);
    }

    /// 一个请求崩溃了：它得到 500，用户被告知，之后的请求照常。
    #[test]
    fn a_request_that_panics_is_answered_reported_and_does_not_stop_the_server() {
        let said = Arc::new(Mutex::new(Vec::new()));
        let log = said.clone();
        let server = spawn(
            "127.0.0.1:0",
            Arc::new(|req| {
                assert!(req.path != "/bad", "测试");
                Response::json(200, "{}".into())
            }),
            Arc::new(move |line| log.lock().unwrap().push(line)),
        )
        .unwrap();
        let get = |path: &str| {
            let mut c = std::net::TcpStream::connect(server.addr).unwrap();
            write!(c, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut answer = String::new();
            c.read_to_string(&mut answer).unwrap();
            answer
        };
        let bad = get("/bad");
        assert!(
            bad.starts_with("HTTP/1.1 500") && bad.contains("程序错误：测试"),
            "{bad}"
        );
        assert!(get("/ok").starts_with("HTTP/1.1 200"));
        assert_eq!(*said.lock().unwrap(), ["处理网页请求时遇到程序错误：测试"]);
    }
}
