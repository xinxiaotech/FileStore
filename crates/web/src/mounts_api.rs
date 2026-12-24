//! 网页里管理挂载：挂载、卸载、列表（被外部卸载的也在里面，可以重新挂载或清除记录），
//! 以及选挂载点用的服务端目录浏览。
//!
//! 这些操作会在运行服务的这台机器上做事，所以只对“可信的请求”开放：设置了登录
//! （`FILESTORE_AUTH`）并且通过了认证，或者连接本身来自本机。浏览器的文件选择器拿不到真实路径，
//! 也不是服务器上的路径，所以选目录由服务端列出子目录，页面自己画选择框。

use std::path::{Path, PathBuf};

use crate::http::{Request, Response};
use crate::params::{need_post, param};
use crate::reply::{R, bad};
use crate::{Services, json};

/// 列表里一个挂载的状态，以系统里实际的为准。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MountStatus {
    /// 挂着。
    Mounted,
    /// 不是经常驻进程卸载的（用户在终端里卸载了，或系统把它卸了）：现在没有挂着，记录还在。
    UnmountedExternally,
    /// 要自动挂载、常驻进程启动时没能挂上（原因另给）：现在没有挂着，记录还在。
    NotMounted,
}

impl MountStatus {
    /// 接口里的写法。
    pub fn name(self) -> &'static str {
        match self {
            MountStatus::Mounted => "mounted",
            MountStatus::UnmountedExternally => "unmounted-externally",
            MountStatus::NotMounted => "not-mounted",
        }
    }
}

/// 挂载时可以开关的选项。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MountFlags {
    pub read_only: bool,
    /// 是否允许其他用户访问。Windows 的挂载没有这个选项，总是 false。
    pub allow_other: bool,
    /// 文件一直打开着时，在别处改了的内容也马上读得到。只在 Linux 上有，别的系统总是 false。
    pub fresh_contents: bool,
}

/// 列表里的一个挂载：挂载点、挂载时的选项和现在的状态。
pub struct MountInfo {
    pub mountpoint: String,
    pub subtree: String,
    pub flags: MountFlags,
    /// 记在本机配置里，常驻进程启动时自动挂载。
    pub auto_mount: bool,
    /// 前台运行的 mount 在命令行上给的挂载：只在这次运行里有效，不能自动挂载。
    pub this_run_only: bool,
    pub status: MountStatus,
    /// 没有挂上的原因（状态是 `NotMounted` 时才有）。
    pub error: Option<String>,
}

/// 由运行服务的程序提供：真正的挂载在它那里完成。
pub trait MountControl: Send + Sync {
    /// 这个版本在这个系统上能不能挂载。
    fn supported(&self) -> bool;
    /// 列表里的全部挂载，没有挂着的也在里面。
    fn list(&self) -> Vec<MountInfo>;
    /// 自动挂载的记录在本机配置的哪个文件里，和用不了的原因。
    fn config(&self) -> (Option<String>, Option<String>);
    /// 挂载；`auto_mount`：记进本机配置，常驻进程启动时自动挂载。
    fn mount(
        &self,
        mountpoint: &str,
        subtree: &str,
        flags: MountFlags,
        auto_mount: bool,
    ) -> Result<(), String>;
    /// 让列表里的一个挂载自动挂载，或不再自动挂载（只改本机配置里的记录）。
    fn set_auto_mount(&self, mountpoint: &str, on: bool) -> Result<(), String>;
    /// 卸载并从列表里去掉（自动挂载的记录也去掉）。
    fn umount(&self, mountpoint: &str) -> Result<(), String>;
    /// 把一个没有挂着的挂载按原来的选项重新挂上。
    fn remount(&self, mountpoint: &str) -> Result<(), String>;
    /// 清除一个没有挂着的挂载的记录。
    fn forget(&self, mountpoint: &str) -> Result<(), String>;
}

/// 请求可信吗：设置了登录就已经在入口处验证过了；没有登录时只信本机的连接。
pub fn trusted(req: &Request) -> bool {
    crate::auth::auth_configured() || req.peer_loopback
}

pub(crate) fn need_trusted(req: &Request) -> Result<(), (u16, String)> {
    if trusted(req) {
        Ok(())
    } else {
        Err((
            403,
            "没有设置登录时，只有本机能管理挂载、开关 WebDAV 和浏览目录；要从别处使用，请先设置环境变量 FILESTORE_AUTH=用户名:密码"
                .into(),
        ))
    }
}

pub(crate) fn host_name() -> String {
    for k in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(k)
            && !v.is_empty()
        {
            return v;
        }
    }
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_default()
}

/// 运行服务的这台机器是什么系统。
pub(crate) fn platform() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// Windows 上还没被占用的盘符。
fn free_drives() -> Vec<String> {
    if !cfg!(windows) {
        return vec![];
    }
    ('D'..='Z')
        .filter(|c| !Path::new(&format!("{c}:\\")).exists())
        .map(|c| format!("{c}:"))
        .collect()
}

fn mount_json(m: &MountInfo) -> String {
    json::object(&[
        ("mountpoint", json::string(&m.mountpoint)),
        ("subtree", json::string(&m.subtree)),
        ("read_only", m.flags.read_only.to_string()),
        ("allow_other", m.flags.allow_other.to_string()),
        ("fresh_contents", m.flags.fresh_contents.to_string()),
        ("auto_mount", m.auto_mount.to_string()),
        ("this_run_only", m.this_run_only.to_string()),
        ("status", json::string(m.status.name())),
        ("error", json::opt_string(m.error.as_deref())),
    ])
}

pub fn mounts(svc: &Services, req: &Request) -> R {
    let platform = platform();
    let supported = svc.mounts.as_ref().is_some_and(|m| m.supported());
    let allowed = trusted(req);
    let (list, (config_file, config_error)) = match (&svc.mounts, allowed) {
        (Some(m), true) => (m.list(), m.config()),
        _ => (vec![], (None, None)),
    };
    let items = list.iter().map(mount_json).collect();
    Ok(Response::json(
        200,
        json::object(&[
            ("supported", supported.to_string()),
            ("allowed", allowed.to_string()),
            ("platform", json::string(platform)),
            ("host", json::string(&host_name())),
            ("mounts", json::array(items)),
            ("config_file", json::opt_string(config_file.as_deref())),
            ("config_error", json::opt_string(config_error.as_deref())),
            (
                "free_drives",
                json::array(free_drives().iter().map(|d| json::string(d)).collect()),
            ),
        ]),
    ))
}

fn control(svc: &Services) -> Result<&dyn MountControl, (u16, String)> {
    match &svc.mounts {
        Some(m) if m.supported() => Ok(m.as_ref()),
        _ => Err((501, "这个版本在这个系统上还不能挂载".into())),
    }
}

pub fn mount(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    let subtree = req.query.get("subtree").map_or("/", String::as_str);
    control(svc)?
        .mount(
            param(req, "mountpoint")?,
            if subtree.is_empty() { "/" } else { subtree },
            MountFlags {
                read_only: crate::params::flag(req, "read_only")?,
                allow_other: crate::params::flag(req, "allow_other")?,
                fresh_contents: crate::params::flag(req, "fresh_contents")?,
            },
            crate::params::flag(req, "auto_mount")?,
        )
        .map_err(|e| (409, e))?;
    Ok(crate::reply::ok())
}

/// 让列表里的一个挂载自动挂载（`auto_mount=1`），或不再自动挂载（不给 `auto_mount`）。
pub fn auto_mount(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    control(svc)?
        .set_auto_mount(
            param(req, "mountpoint")?,
            crate::params::flag(req, "auto_mount")?,
        )
        .map_err(|e| (409, e))?;
    Ok(crate::reply::ok())
}

pub fn umount(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    control(svc)?
        .umount(param(req, "mountpoint")?)
        .map_err(|e| (409, e))?;
    Ok(crate::reply::ok())
}

pub fn remount(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    control(svc)?
        .remount(param(req, "mountpoint")?)
        .map_err(|e| (409, e))?;
    Ok(crate::reply::ok())
}

pub fn forget(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    control(svc)?
        .forget(param(req, "mountpoint")?)
        .map_err(|e| (409, e))?;
    Ok(crate::reply::ok())
}

fn parent_text(p: &Path) -> Option<String> {
    p.parent()
        .filter(|x| !x.as_os_str().is_empty())
        .map(|x| x.display().to_string())
}

/// 列出服务器上一个目录的子目录。不带路径时：Windows 列出盘符，其他系统从用户目录开始。
pub fn browse(req: &Request) -> R {
    need_trusted(req)?;
    let path = req.query.get("path").map_or("", String::as_str);
    if path.is_empty() && cfg!(windows) {
        let drives: Vec<String> = ('A'..='Z')
            .filter(|c| Path::new(&format!("{c}:\\")).exists())
            .map(|c| json::string(&format!("{c}:\\")))
            .collect();
        return Ok(Response::json(
            200,
            json::object(&[
                ("path", json::string("")),
                ("parent", "null".into()),
                ("dirs", json::array(drives)),
                ("empty", "false".into()),
            ]),
        ));
    }
    let start = if path.is_empty() {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"))
    } else {
        PathBuf::from(path)
    };
    if !start.is_absolute() {
        return Err(bad("要写绝对路径"));
    }
    let rd = std::fs::read_dir(&start).map_err(|e| bad(format!("{}：{e}", start.display())))?;
    let mut dirs = Vec::new();
    let mut any = false;
    for e in rd.flatten() {
        any = true;
        let name = e.file_name().to_string_lossy().into_owned();
        // 隐藏的目录不列；符号链接指向目录的也算目录。
        if !name.starts_with('.') && e.path().is_dir() {
            dirs.push(name);
        }
    }
    dirs.sort_by_key(|n| n.to_lowercase());
    Ok(Response::json(
        200,
        json::object(&[
            ("path", json::string(&start.display().to_string())),
            (
                "parent",
                parent_text(&start).map_or("null".into(), |p| json::string(&p)),
            ),
            (
                "dirs",
                json::array(dirs.iter().map(|d| json::string(d)).collect()),
            ),
            ("empty", (!any).to_string()),
        ]),
    ))
}

/// 在服务器上新建一个目录（选挂载点时顺手建）。
pub fn make_dir(req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    let name = param(req, "name")?;
    if name.is_empty() || name.contains(['/', '\\']) || name == "." || name == ".." {
        return Err(bad("目录名不能为空，也不能含路径分隔符"));
    }
    let dir = Path::new(param(req, "path")?);
    if !dir.is_absolute() {
        return Err(bad("要写绝对路径"));
    }
    std::fs::create_dir(dir.join(name)).map_err(|e| bad(e.to_string()))?;
    Ok(crate::reply::ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listed_mount_carries_its_options_and_status() {
        let mut m = MountInfo {
            mountpoint: "/mnt/a b".into(),
            subtree: "/照片".into(),
            flags: MountFlags {
                read_only: true,
                allow_other: true,
                fresh_contents: true,
            },
            auto_mount: true,
            this_run_only: false,
            status: MountStatus::Mounted,
            error: None,
        };
        assert_eq!(
            mount_json(&m),
            r#"{"mountpoint":"/mnt/a b","subtree":"/照片","read_only":true,"allow_other":true,"fresh_contents":true,"auto_mount":true,"this_run_only":false,"status":"mounted","error":null}"#
        );
        m.status = MountStatus::UnmountedExternally;
        assert!(mount_json(&m).ends_with(r#","status":"unmounted-externally","error":null}"#));
        m.status = MountStatus::NotMounted;
        m.error = Some("挂载点 /mnt/a b 不是空目录".into());
        assert!(
            mount_json(&m)
                .ends_with(r#","status":"not-mounted","error":"挂载点 /mnt/a b 不是空目录"}"#)
        );
    }
}
