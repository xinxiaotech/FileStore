//! 自动启动：服务有没有登记给操作系统，和把正在运行的这个登记上（登录后启动）。
//!
//! 只登记，不启动、停止，也不去掉登记：那些会停掉正在回答的这个服务，用命令行做。

use crate::http::{Request, Response};
use crate::params::need_post;
use crate::reply::{R, ok};
use crate::{Services, json};

/// 登记着的。
pub struct Registered {
    /// 开机就启动，不等登录。
    pub boot: bool,
    /// 登记在哪里、日志在哪里，给用户看的。
    pub place: String,
    pub log: String,
    /// 登记的监听地址：和正在运行的可能不一样。
    pub listen: String,
    /// 改成开机就启动要运行的命令；这里不能改时没有。
    pub boot_command: Option<String>,
    /// 登记的程序不在了，启动不了。
    pub missing_program: Option<String>,
    /// 登记的是另一个文件系统：它的元数据库。
    pub other_db: Option<String>,
}

pub enum ServiceState {
    Registered(Registered),
    NotRegistered,
    /// 没有登记，在这里也登记不了：原因和可以改用什么。
    Unsupported(String),
}

/// 由运行服务的程序提供：登记是它写的。
pub trait ServiceControl: Send + Sync {
    /// 出错是看不出来：登记的不是它写的，或者读不出来。
    fn state(&self) -> Result<ServiceState, String>;
    /// 登记成登录后启动，用正在运行的这个的监听地址、WebDAV 选项和登录。不影响正在运行的。
    fn register(&self, listen: &str, webdav: bool, login: Option<String>) -> Result<(), String>;
}

pub fn state(svc: &Services) -> R {
    let name = |s| ("state", json::string(s));
    let fields = match svc.service.state() {
        Ok(ServiceState::Registered(r)) => vec![
            name("registered"),
            ("boot", r.boot.to_string()),
            ("place", json::string(&r.place)),
            ("log", json::string(&r.log)),
            ("listen", json::string(&r.listen)),
            ("boot_command", json::opt_string(r.boot_command.as_deref())),
            (
                "missing_program",
                json::opt_string(r.missing_program.as_deref()),
            ),
            ("other_db", json::opt_string(r.other_db.as_deref())),
        ],
        Ok(ServiceState::NotRegistered) => vec![name("not-registered")],
        Ok(ServiceState::Unsupported(why)) => {
            vec![name("unsupported"), ("reason", json::string(&why))]
        }
        Err(why) => vec![name("unknown"), ("reason", json::string(&why))],
    };
    Ok(Response::json(200, json::object(&fields)))
}

pub fn register(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let listen = svc.listen.get().ok_or((409, "服务还没有启动完".into()))?;
    // 在网页上打开的记在本机配置里，不用带。
    let w = &svc.webdav;
    let webdav = w.on() && w.by_flag() && !w.recorded();
    svc.service
        .register(listen, webdav, crate::auth::login())
        .map_err(|e| (409, e))?;
    Ok(ok())
}
