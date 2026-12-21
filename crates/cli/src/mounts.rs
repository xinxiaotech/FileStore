//! 常驻进程里的挂载：可以同时有多个，把文件系统（或其中一个子目录）挂到不同的目录
//! （Windows 上是盘符），共用同一个文件系统对象。挂载的状态以系统里实际的为准：
//! 用户在外面卸载了，它仍留在列表里，标为“被外部卸载”，可以按原来的选项重新挂载，
//! 或清除记录。列表只在内存里，常驻进程退出就没有了。
//!
//! 各平台的差别都在下面的 `sys` 模块里：Linux 和 macOS 用 FUSE，Windows 用 WinFsp。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use filestore_core::naming::path::resolve;
use filestore_core::naming::{Ctx, Fs, Kind};

/// 列表里一个挂载的状态：挂着，或者被外部卸载了（现在没有挂着，记录还在）。
pub use filestore_web::MountStatus as Status;

/// 列表里的一个挂载：挂载点、挂载时的选项和现在的状态。
pub struct Info {
    pub mountpoint: PathBuf,
    pub subtree: String,
    pub read_only: bool,
    /// 是否允许其他用户访问。Windows 的挂载没有这个选项，总是 false。
    pub allow_other: bool,
    pub status: Status,
}

/// 一个挂载的记录：挂载点和挂载时的选项。重新挂载时照它再挂一次。
struct Record {
    mountpoint: PathBuf,
    /// 记的是路径，每次挂载时再找这个目录：它要是改了名或删了，重新挂载会失败并说明。
    subtree: String,
    read_only: bool,
    allow_other: bool,
}

struct Entry {
    record: Record,
    /// 挂着时才有。发现被外部卸载时交给 `sys::discard` 放手，只留记录；放手时不按路径卸载，
    /// 因为从被卸载到被发现之间，这个目录上可能已经挂了别的东西。
    handle: Option<sys::Handle>,
    /// 这一次是什么时候挂上的。
    since: Instant,
}

/// 刚挂上的这段时间里不判断挂载是否还在：有的系统挂载点要过一会儿才在系统里显示出来。
const SETTLE: Duration = Duration::from_secs(3);

pub struct Mounts {
    fs: Arc<Fs>,
    list: Mutex<Vec<Entry>>,
}

/// 挂载点的规范写法：Linux 和 macOS 是绝对路径，Windows 的盘符写成 `Z:`。
/// 命令行和常驻进程的当前目录不同，所以发请求之前要先规范化。
pub fn normalize(p: &Path) -> Result<PathBuf, String> {
    sys::normalize(p)
}

impl Mounts {
    pub fn new(fs: Arc<Fs>) -> Self {
        Self {
            fs,
            list: Mutex::new(Vec::new()),
        }
    }

    pub fn supported(&self) -> bool {
        sys::SUPPORTED
    }

    /// 按系统里实际的状态更新列表：已经不在的挂载是被外部卸载了，留下记录。
    fn refresh(list: &mut [Entry]) {
        for e in list {
            if e.handle.is_some()
                && e.since.elapsed() >= SETTLE
                && !sys::alive(&e.record.mountpoint)
                && let Some(h) = e.handle.take()
            {
                sys::discard(h);
            }
        }
    }

    /// 卸载一个挂着的挂载。卸载失败时再看一眼它还在不在：刚挂上的几秒内被外部卸载的，
    /// 列表还没发现，卸载会因为“没有挂着”而失败；它已经不在了，结果和卸载成功一样，放手。
    fn take_down(mountpoint: &Path, handle: &mut Option<sys::Handle>) -> Result<(), String> {
        let Some(h) = handle else {
            return Ok(());
        };
        match sys::unmount(h) {
            Err(_) if !sys::alive(mountpoint) => {
                if let Some(h) = handle.take() {
                    sys::discard(h);
                }
                Ok(())
            }
            r => r,
        }
    }

    /// 照记录挂上：挂载点要可用，子目录要还在。
    fn attach(&self, r: &Record) -> Result<sys::Handle, String> {
        sys::check_mountpoint(&r.mountpoint)?;
        let ino = resolve(&self.fs, &Ctx::root(), &r.subtree)?;
        if self.fs.getattr(ino).map_err(|e| e.to_string())?.kind != Kind::Dir {
            return Err(format!("{} 不是目录", r.subtree));
        }
        sys::mount(&self.fs, &r.mountpoint, ino, r.read_only, r.allow_other)
    }

    /// 挂载。这个挂载点上要是留着一条被外部卸载的记录，挂上之后新的选项取代它；
    /// 没挂上时那条记录不动。
    pub fn mount(
        &self,
        mountpoint: &Path,
        subtree: &str,
        read_only: bool,
        allow_other: bool,
    ) -> Result<(), String> {
        if !sys::SUPPORTED {
            return Err(sys::UNSUPPORTED.into());
        }
        let record = Record {
            mountpoint: sys::normalize(mountpoint)?,
            subtree: subtree.to_string(),
            read_only,
            allow_other: allow_other && sys::HAS_ALLOW_OTHER,
        };
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        let old = list
            .iter()
            .position(|e| e.record.mountpoint == record.mountpoint);
        if old.is_some_and(|i| list[i].handle.is_some()) {
            return Err(format!("{} 已经挂载了", record.mountpoint.display()));
        }
        let entry = Entry {
            handle: Some(self.attach(&record)?),
            record,
            since: Instant::now(),
        };
        match old {
            Some(i) => list[i] = entry,
            None => list.push(entry),
        }
        Ok(())
    }

    /// 卸载并从列表里去掉。
    pub fn umount(&self, mountpoint: &Path) -> Result<(), String> {
        let mountpoint = sys::normalize(mountpoint)?;
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        let Some(i) = list.iter().position(|e| e.record.mountpoint == mountpoint) else {
            return Err(format!("{} 不是这个服务挂载的", mountpoint.display()));
        };
        if list[i].handle.is_none() {
            return Err(format!(
                "{} 已经被外部卸载，现在没有挂着；可以重新挂载它，或清除它的记录",
                mountpoint.display()
            ));
        }
        Self::take_down(&mountpoint, &mut list[i].handle).map_err(|e| {
            format!(
                "卸载 {} 失败：{e}（可能有程序正在使用它，关掉后再试）",
                mountpoint.display()
            )
        })?;
        list.remove(i);
        Ok(())
    }

    /// 把一个被外部卸载的挂载按原来的选项重新挂上。没挂上时记录不动。
    pub fn remount(&self, mountpoint: &Path) -> Result<(), String> {
        if !sys::SUPPORTED {
            return Err(sys::UNSUPPORTED.into());
        }
        let mountpoint = sys::normalize(mountpoint)?;
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        let Some(e) = list.iter_mut().find(|e| e.record.mountpoint == mountpoint) else {
            return Err(format!("{} 不在挂载列表里", mountpoint.display()));
        };
        if e.handle.is_some() {
            return Err(format!("{} 还挂着，不用重新挂载", mountpoint.display()));
        }
        e.handle = Some(self.attach(&e.record)?);
        e.since = Instant::now();
        Ok(())
    }

    /// 清除一个被外部卸载的挂载的记录。还挂着的不能清除，要先卸载。
    pub fn forget(&self, mountpoint: &Path) -> Result<(), String> {
        let mountpoint = sys::normalize(mountpoint)?;
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        let Some(i) = list.iter().position(|e| e.record.mountpoint == mountpoint) else {
            return Err(format!("{} 不在挂载列表里", mountpoint.display()));
        };
        if list[i].handle.is_some() {
            return Err(format!(
                "{} 还挂着；要把它从列表里去掉，请卸载它",
                mountpoint.display()
            ));
        }
        list.remove(i);
        Ok(())
    }

    /// 列表里的全部挂载，被外部卸载的也在里面。
    pub fn list(&self) -> Vec<Info> {
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        list.iter()
            .map(|e| Info {
                mountpoint: e.record.mountpoint.clone(),
                subtree: e.record.subtree.clone(),
                read_only: e.record.read_only,
                allow_other: e.record.allow_other,
                status: match e.handle {
                    Some(_) => Status::Mounted,
                    None => Status::UnmountedExternally,
                },
            })
            .collect()
    }

    /// 退出前卸载全部；忙的卸不掉，返回它们的说明。
    pub fn unmount_all(&self) -> Vec<String> {
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        let mut failed = Vec::new();
        for mut e in list.drain(..) {
            if let Err(err) = Self::take_down(&e.record.mountpoint, &mut e.handle) {
                failed.push(format!("{}：{err}", e.record.mountpoint.display()));
            }
        }
        failed
    }
}

impl filestore_web::MountControl for Mounts {
    fn supported(&self) -> bool {
        Mounts::supported(self)
    }

    fn list(&self) -> Vec<filestore_web::MountInfo> {
        Mounts::list(self)
            .into_iter()
            .map(|m| filestore_web::MountInfo {
                mountpoint: m.mountpoint.display().to_string(),
                subtree: m.subtree,
                read_only: m.read_only,
                allow_other: m.allow_other,
                status: m.status,
            })
            .collect()
    }

    fn mount(
        &self,
        mountpoint: &str,
        subtree: &str,
        read_only: bool,
        allow_other: bool,
    ) -> Result<(), String> {
        Mounts::mount(self, Path::new(mountpoint), subtree, read_only, allow_other)
    }

    fn umount(&self, mountpoint: &str) -> Result<(), String> {
        Mounts::umount(self, Path::new(mountpoint))
    }

    fn remount(&self, mountpoint: &str) -> Result<(), String> {
        Mounts::remount(self, Path::new(mountpoint))
    }

    fn forget(&self, mountpoint: &str) -> Result<(), String> {
        Mounts::forget(self, Path::new(mountpoint))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys {
    use super::*;

    pub const SUPPORTED: bool = true;
    pub const UNSUPPORTED: &str = "";
    pub const HAS_ALLOW_OTHER: bool = true;
    pub type Handle = filestore_fuse::Mounted;

    pub fn normalize(p: &Path) -> Result<PathBuf, String> {
        std::path::absolute(p).map_err(|e| e.to_string())
    }

    pub fn check_mountpoint(p: &Path) -> Result<(), String> {
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{} 不是目录", p.display())),
            Err(e) => return Err(format!("挂载点 {}：{e}", p.display())),
        }
        // 挂在有内容的目录上，里面原来的东西会被盖住，看起来像丢了。
        match std::fs::read_dir(p) {
            Ok(mut d) => {
                if d.next().is_some() {
                    Err(format!("{} 不是空目录", p.display()))
                } else {
                    Ok(())
                }
            }
            Err(e) => Err(format!("挂载点 {}：{e}", p.display())),
        }
    }

    pub fn alive(p: &Path) -> bool {
        filestore_fuse::is_mounted(p)
    }

    pub fn mount(
        fs: &Arc<Fs>,
        p: &Path,
        root: u64,
        read_only: bool,
        allow_other: bool,
    ) -> Result<Handle, String> {
        let opts = filestore_fuse::MountOptions {
            allow_other,
            read_only,
            root,
        };
        filestore_fuse::spawn(fs.clone(), p, &opts).map_err(|e| {
            format!(
                "挂载 {} 失败：{e}（需要安装 FUSE：Linux 的 fuse3，macOS 的 macFUSE）",
                p.display()
            )
        })
    }

    pub fn unmount(h: &mut Handle) -> Result<(), String> {
        h.unmount().map_err(|e| e.to_string())
    }

    /// 已经不在的挂载：放手，不按路径卸载。
    pub fn discard(h: Handle) {
        h.abandon();
    }
}

#[cfg(all(windows, feature = "winfsp"))]
mod sys {
    use super::*;

    pub const SUPPORTED: bool = true;
    pub const UNSUPPORTED: &str = "";
    /// WinFsp 的挂载对所有人开放，没有“允许其他用户访问”这个选项。
    pub const HAS_ALLOW_OTHER: bool = false;
    pub struct Handle(Option<filestore_winfsp::Mounted>);

    fn drive(p: &Path) -> Option<String> {
        let s = p.to_str()?.trim_end_matches(['\\', '/']);
        let b = s.as_bytes();
        (b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| s.to_ascii_uppercase())
    }

    /// 盘符写成 `Z:`；目录写成绝对路径。
    pub fn normalize(p: &Path) -> Result<PathBuf, String> {
        match drive(p) {
            Some(d) => Ok(PathBuf::from(d)),
            None => std::path::absolute(p).map_err(|e| e.to_string()),
        }
    }

    fn root_of(p: &Path) -> PathBuf {
        match drive(p) {
            Some(d) => PathBuf::from(format!("{d}\\")),
            None => p.to_path_buf(),
        }
    }

    /// WinFsp 的挂载点是一个还不存在的盘符或目录。
    pub fn check_mountpoint(p: &Path) -> Result<(), String> {
        if root_of(p).exists() {
            return Err(match drive(p) {
                Some(d) => format!("盘符 {d} 已被占用，请换一个"),
                None => format!(
                    "{} 已经存在；Windows 上挂载到目录要求它还不存在",
                    p.display()
                ),
            });
        }
        Ok(())
    }

    pub fn alive(p: &Path) -> bool {
        root_of(p).exists()
    }

    pub fn mount(
        fs: &Arc<Fs>,
        p: &Path,
        root: u64,
        read_only: bool,
        _allow_other: bool,
    ) -> Result<Handle, String> {
        use std::sync::OnceLock;
        static INIT: OnceLock<Result<(), String>> = OnceLock::new();
        INIT.get_or_init(|| filestore_winfsp::init().map_err(|e| format!("{e}；请先安装 WinFsp")))
            .clone()?;
        let opts = filestore_winfsp::MountOptions { root, read_only };
        filestore_winfsp::mount(fs.clone(), p.to_str(), &opts).map(|m| Handle(Some(m)))
    }

    pub fn unmount(h: &mut Handle) -> Result<(), String> {
        if let Some(m) = h.0.take() {
            m.stop();
        }
        Ok(())
    }
    /// 看起来已经不在的挂载：停掉它。WinFsp 的挂载丢掉句柄不会撤掉，而“盘符或目录不存在”
    /// 也可能只是一次读根目录出错，这时直接丢掉会留下一个还挂着、却不在列表里的盘符。
    /// 停掉时撤的是这个挂载自己的挂载点，不是按路径找，不会碰到别的东西。
    pub fn discard(mut h: Handle) {
        let _ = unmount(&mut h);
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    all(windows, feature = "winfsp")
)))]
mod sys {
    use super::*;

    pub const SUPPORTED: bool = false;
    pub const UNSUPPORTED: &str = "这个版本不带挂载；请用 WebDAV（/dav/）。Windows 上要挂载需要安装 WinFsp 并使用带 winfsp 特性的版本";
    pub const HAS_ALLOW_OTHER: bool = false;
    pub struct Handle;

    pub fn normalize(p: &Path) -> Result<PathBuf, String> {
        Ok(p.to_path_buf())
    }
    pub fn check_mountpoint(_: &Path) -> Result<(), String> {
        Ok(())
    }
    pub fn alive(_: &Path) -> bool {
        false
    }
    pub fn mount(_: &Arc<Fs>, _: &Path, _: u64, _: bool, _: bool) -> Result<Handle, String> {
        Err(UNSUPPORTED.into())
    }
    pub fn unmount(_: &mut Handle) -> Result<(), String> {
        Ok(())
    }
    pub fn discard(_: Handle) {}
}
