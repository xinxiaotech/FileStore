//! 常驻进程里的挂载：可以同时有多个，把文件系统（或其中一个子目录）挂到不同的目录
//! （Windows 上是盘符），共用同一个文件系统对象。挂载的状态以系统里实际的为准：
//! 用户在外面卸载了，它仍留在列表里，标为“被外部卸载”，可以按原来的选项重新挂载，
//! 或清除记录。勾了“自动挂载”的记在本机配置里，常驻进程启动时挂上；没挂上的留在列表里，
//! 写明原因，可以重试。没勾的只在这次运行里有效，常驻进程退出就没有了。
//!
//! 各平台的差别都在下面的 `sys` 模块里：Linux 和 macOS 用 FUSE，Windows 用 WinFsp。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use filestore_core::naming::path::resolve;
use filestore_core::naming::{Ctx, Fs, Kind};
use filestore_core::util::{caught, even_if_poisoned};

use crate::local_config::{AutoMount, AutoMounts};

/// 挂载时可以开关的选项。
pub use filestore_web::MountFlags as Flags;
/// 列表里一个挂载的状态：挂着；被外部卸载了（现在没有挂着，记录还在）；或者没有挂上
/// （常驻进程启动时自动挂载失败）。
pub use filestore_web::MountStatus as Status;

/// 列表里的一个挂载：挂载点、挂载时的选项和现在的状态。
pub struct Info {
    pub mountpoint: PathBuf,
    pub subtree: String,
    pub flags: Flags,
    /// 记在本机配置里，常驻进程启动时自动挂载。
    pub auto_mount: bool,
    /// 前台运行的 mount 在命令行上给的挂载：只在这次运行里有效，不能自动挂载。
    pub this_run_only: bool,
    pub status: Status,
    /// 没有挂上的原因（状态是“没有挂上”时才有）。
    pub error: Option<String>,
}

/// 一个挂载的记录：挂载点和挂载时的选项。重新挂载时照它再挂一次。
struct Record {
    mountpoint: PathBuf,
    /// 记的是路径，每次挂载时再找这个目录：它要是改了名或删了，重新挂载会失败并说明。
    subtree: String,
    flags: Flags,
    /// 记在本机配置里。
    auto: bool,
    /// 前台运行的 mount 在命令行上给的：只在这次运行里有效，不能自动挂载。
    this_run_only: bool,
}

impl Record {
    fn saved(&self) -> AutoMount {
        AutoMount {
            mountpoint: self.mountpoint.clone(),
            subtree: self.subtree.clone(),
            flags: self.flags,
        }
    }
}

struct Entry {
    record: Record,
    /// 挂着时才有。发现被外部卸载时交给 `sys::discard` 放手，只留记录；放手时不按路径卸载，
    /// 因为从被卸载到被发现之间，这个目录上可能已经挂了别的东西。
    handle: Option<sys::Handle>,
    /// 这一次是什么时候挂上的。
    since: Instant,
    /// 自动挂载没挂上的原因。没有挂着、又没有原因的，是被外部卸载了。
    failure: Option<String>,
}

impl Entry {
    fn status(&self) -> Status {
        match (&self.handle, &self.failure) {
            (Some(_), _) => Status::Mounted,
            (None, Some(_)) => Status::NotMounted,
            (None, None) => Status::UnmountedExternally,
        }
    }
}

/// 刚挂上的这段时间里不判断挂载是否还在：有的系统挂载点要过一会儿才在系统里显示出来。
const SETTLE: Duration = Duration::from_secs(3);

pub struct Mounts {
    fs: Arc<Fs>,
    list: Mutex<Vec<Entry>>,
    /// 这个文件系统在本机配置里的自动挂载记录；用不了时是原因（找不到配置目录，
    /// 或者启动时读不了、看不懂那个文件）。用不了时不能勾选自动挂载，那个文件也不会被改写。
    config: Mutex<Result<AutoMounts, String>>,
    /// 直接退出时撤掉挂载点用的，每个挂载点一个（见 [`Mounts::detach_all`]）。锁只拿一瞬间。
    detachers: Mutex<Vec<(PathBuf, sys::Detacher)>>,
}

/// `mounts` 命令里的一行：挂载点、状态（没有运行中的常驻进程时不写）、子目录和选项。
pub fn line(
    mountpoint: &Path,
    status: Option<(Status, Option<&str>)>,
    subtree: &str,
    flags: Flags,
    auto_mount: bool,
    this_run_only: bool,
) -> String {
    let mut s = mountpoint.display().to_string();
    if let Some((status, _)) = status {
        s.push_str(match status {
            Status::Mounted => "  已挂载",
            Status::UnmountedExternally => "  被外部卸载",
            Status::NotMounted => "  没有挂上",
        });
    }
    s.push_str(&format!("  文件系统的 {subtree}"));
    if flags.read_only {
        s.push_str("  只读");
    }
    if flags.allow_other {
        s.push_str("  允许其他用户访问");
    }
    if flags.fresh_contents {
        s.push_str("  内容保持最新");
    }
    if auto_mount {
        s.push_str("  自动挂载");
    }
    if this_run_only {
        s.push_str("  只在这次运行里有效");
    }
    if let Some((_, Some(e))) = status {
        s.push_str(&format!("  原因：{e}"));
    }
    s
}

/// 一条自动挂载的记录和这些选项是不是同一个挂载（这个系统上没有的选项不算）。
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    all(windows, feature = "winfsp")
))]
pub fn same_options(r: &AutoMount, subtree: &str, flags: Flags) -> bool {
    r.subtree == subtree && r.flags == available(flags)
}

/// 去掉这个系统上没有的选项。
fn available(flags: Flags) -> Flags {
    Flags {
        allow_other: flags.allow_other && sys::HAS_ALLOW_OTHER,
        fresh_contents: flags.fresh_contents && cfg!(target_os = "linux"),
        ..flags
    }
}

/// 常驻进程一启动就调用，在起别的线程、接入存储位置之前：准备好卸载要用的东西，之后有存储位置
/// 没有回应也卸载得了。
pub fn prepare() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    filestore_fuse::prepare();
}

/// 挂载点的规范写法：Linux 和 macOS 是绝对路径，Windows 的盘符写成 `Z:`。
/// 命令行给的相对路径，常驻进程先按命令行的当前目录算好（见 [`crate::remote::Client::path`]），再给这里。
pub fn normalize(p: &Path) -> Result<PathBuf, String> {
    sys::normalize(p)
}

impl Mounts {
    /// `config`：这个文件系统在本机配置里的自动挂载记录，或者找不到它的原因。
    pub fn new(fs: Arc<Fs>, config: Result<AutoMounts, String>) -> Self {
        Self {
            fs,
            list: Mutex::new(Vec::new()),
            config: Mutex::new(config),
            detachers: Mutex::default(),
        }
    }

    /// 自动挂载的记录在哪个文件，和现在能不能用（不能用时是原因）。
    pub fn config(&self) -> (Option<PathBuf>, Option<String>) {
        match &*self.config.lock().unwrap() {
            Ok(c) => (Some(c.file.clone()), None),
            Err(e) => (None, Some(e.clone())),
        }
    }

    /// 改本机配置里的记录；用不了时返回原因。
    fn with_config(&self, f: impl FnOnce(&AutoMounts) -> Result<(), String>) -> Result<(), String> {
        match &*self.config.lock().unwrap() {
            Ok(c) => f(c),
            Err(e) => Err(format!("自动挂载现在用不了：{e}")),
        }
    }

    /// 本机配置里记着 WebDAV 打开吗。读不了时算没有，原因由 `mount_recorded` 报告。
    pub fn webdav_recorded(&self) -> bool {
        match &*self.config.lock().unwrap() {
            Ok(c) => c.load_all().is_ok_and(|s| s.webdav),
            Err(_) => false,
        }
    }

    /// 在本机配置里记下 WebDAV 开不开。
    pub fn record_webdav(&self, on: bool) -> Result<(), String> {
        match &*self.config.lock().unwrap() {
            Ok(c) => c.set_webdav(on),
            Err(e) => Err(e.clone()),
        }
    }

    /// 常驻进程启动时：照本机配置里的记录挂上。没挂上的留在列表里，写明原因。
    /// 返回要告诉用户的话（挂上了哪些、哪些没挂上、记录读不了）。
    ///
    /// 这时网页和命令行接口已经开着，可能已经有请求挂上了同一个挂载点：那次挂载和在一条
    /// 没有挂着的记录上再挂载一样，它的选项（包括勾没勾自动挂载）取代记录，这里不再挂。
    /// 整个过程拿着列表的锁，和挂载请求一个一个来。
    pub fn mount_recorded(&self) -> Vec<String> {
        let mut list = self.list.lock().unwrap();
        let records = {
            let mut config = self.config.lock().unwrap();
            let loaded = match &*config {
                Ok(c) => c.load(),
                Err(_) => return Vec::new(),
            };
            match loaded {
                Ok(r) => r,
                Err(e) => {
                    let msg = format!("没有自动挂载，也没有按记录打开 WebDAV：{e}");
                    *config = Err(e);
                    return vec![msg];
                }
            }
        };
        let mut said = Vec::new();
        for r in records {
            if let Some(e) = list.iter().find(|e| e.record.mountpoint == r.mountpoint) {
                let shown = r.mountpoint.display().to_string();
                // 勾了自动挂载的，挂载时已经把记录换成了它的选项。
                if !e.record.auto {
                    said.push(match self.with_config(|c| c.remove(&r.mountpoint)) {
                        Ok(()) => format!(
                            "{shown} 在自动挂载之前已经按请求挂上，没有勾自动挂载，它的自动挂载记录去掉了"
                        ),
                        Err(err) => format!(
                            "{shown} 在自动挂载之前已经按请求挂上，没有勾自动挂载，但去掉它的自动挂载记录失败：{err}"
                        ),
                    });
                }
                continue;
            }
            let record = Record {
                mountpoint: r.mountpoint,
                subtree: r.subtree,
                flags: r.flags,
                auto: true,
                this_run_only: false,
            };
            let shown = record.mountpoint.display().to_string();
            // 有而撤不掉的，下面挂载时会说明。
            if sys::clear_dead(&record.mountpoint) == Ok(true) {
                said.push(format!(
                    "上次没有正常退出，{shown} 上留着断开的旧挂载，已经撤掉"
                ));
            }
            let attached = if sys::SUPPORTED {
                self.attach(&record)
            } else {
                Err(sys::UNSUPPORTED.to_string())
            };
            let (handle, failure) = match attached {
                Ok(h) => {
                    said.push(format!("已自动挂载 {shown}"));
                    (Some(h), None)
                }
                Err(e) => {
                    said.push(format!("自动挂载 {shown} 没有挂上：{e}"));
                    (None, Some(e))
                }
            };
            list.push(Entry {
                record,
                handle,
                since: Instant::now(),
                failure,
            });
        }
        said
    }

    /// 列表里这个挂载点现在的状态，不在列表里时是 `None`。前台运行的 mount 用它，
    /// 不带挂载的版本里没有。
    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        all(windows, feature = "winfsp")
    ))]
    pub fn status_of(&self, mountpoint: &Path) -> Option<Status> {
        let mountpoint = sys::normalize(mountpoint).ok()?;
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        list.iter()
            .find(|e| e.record.mountpoint == mountpoint)
            .map(Entry::status)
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
        sys::clear_dead(&r.mountpoint)?;
        sys::check_mountpoint(&r.mountpoint)?;
        let ino = resolve(&self.fs, &Ctx::root(), &r.subtree)?;
        if self.fs.getattr(ino).map_err(|e| e.to_string())?.kind != Kind::Dir {
            return Err(format!("{} 不是目录", r.subtree));
        }
        let h = sys::mount(&self.fs, &r.mountpoint, ino, r.flags)?;
        let mut all = self.detachers.lock().unwrap();
        // 同一个挂载点上一次的已经不在了，否则挂不上。
        all.retain(|(p, _)| *p != r.mountpoint);
        all.push((r.mountpoint.clone(), sys::detacher(&h)));
        Ok(h)
    }

    /// 挂载。`auto`：记进本机配置，常驻进程启动时自动挂载。这个挂载点上要是留着一条
    /// 没有挂着的记录，挂上之后新的选项（包括自动挂载）取代它；没挂上时那条记录不动。
    pub fn mount(
        &self,
        mountpoint: &Path,
        subtree: &str,
        flags: Flags,
        auto: bool,
    ) -> Result<(), String> {
        self.add(Record {
            mountpoint: sys::normalize(mountpoint)?,
            subtree: subtree.to_string(),
            flags: available(flags),
            auto,
            this_run_only: false,
        })
    }

    /// 前台运行的 mount 在命令行上给的挂载：只在这次运行里有效，不记进本机配置，
    /// 之后也不能勾选自动挂载。前台运行的 mount 用它，不带挂载的版本里没有。
    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        all(windows, feature = "winfsp")
    ))]
    pub fn mount_this_run(
        &self,
        mountpoint: &Path,
        subtree: &str,
        flags: Flags,
    ) -> Result<(), String> {
        self.add(Record {
            mountpoint: sys::normalize(mountpoint)?,
            subtree: subtree.to_string(),
            flags: available(flags),
            auto: false,
            this_run_only: true,
        })
    }

    fn add(&self, record: Record) -> Result<(), String> {
        if !sys::SUPPORTED {
            return Err(sys::UNSUPPORTED.into());
        }
        let auto = record.auto;
        let shown = record.mountpoint.display().to_string();
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        let old = list
            .iter()
            .position(|e| e.record.mountpoint == record.mountpoint);
        if old.is_some_and(|i| list[i].handle.is_some()) {
            return Err(format!("{shown} 已经挂载了"));
        }
        let was_auto = old.is_some_and(|i| list[i].record.auto);
        // 要改本机配置却改不了的，先不挂。
        if auto || was_auto {
            self.with_config(|_| Ok(()))?;
        }
        let mut entry = Entry {
            handle: Some(self.attach(&record)?),
            record,
            since: Instant::now(),
            failure: None,
        };
        let saved = if auto {
            self.with_config(|c| c.set(entry.record.saved()))
        } else if was_auto {
            self.with_config(|c| c.remove(&entry.record.mountpoint))
        } else {
            Ok(())
        };
        // 没改成时，列表里如实写本机配置里现在的样子。
        if saved.is_err() {
            entry.record.auto = was_auto;
        }
        match old {
            Some(i) => list[i] = entry,
            None => list.push(entry),
        }
        saved.map_err(|e| {
            if auto {
                format!("记进本机配置失败：{e}（{shown} 已经挂上，但服务下次启动时不会自动挂载它）")
            } else {
                format!("从本机配置里去掉原来的自动挂载记录失败：{e}（{shown} 已经挂上，服务下次启动时仍会按原来的记录自动挂载它）")
            }
        })
    }

    /// 让列表里的一个挂载在常驻进程启动时自动挂载（`on`），或者不再自动挂载。
    /// 只改本机配置里的记录，不挂载也不卸载。启动时没有挂上的取消之后，既没有挂着也没有
    /// 记录，从列表里去掉，这时返回 true。
    pub fn set_auto(&self, mountpoint: &Path, on: bool) -> Result<bool, String> {
        let mountpoint = sys::normalize(mountpoint)?;
        let mut list = self.list.lock().unwrap();
        let Some(i) = list.iter().position(|e| e.record.mountpoint == mountpoint) else {
            return Err(format!("{} 不在挂载列表里", mountpoint.display()));
        };
        let e = &mut list[i];
        if e.record.auto == on {
            return Ok(false);
        }
        if on && e.record.this_run_only {
            return Err(format!(
                "{0} 是前台运行的 mount 在命令行上给的挂载，只在这次运行里有效，不能自动挂载；\
                 要自动挂载它，请停下这个 mount，用 serve 启动服务，再用 mount {0} --auto-mount 请它挂载",
                mountpoint.display()
            ));
        }
        self.with_config(|c| {
            if on {
                c.set(e.record.saved())
            } else {
                c.remove(&mountpoint)
            }
        })?;
        e.record.auto = on;
        if e.status() == Status::NotMounted {
            list.remove(i);
            return Ok(true);
        }
        Ok(false)
    }

    /// 卸载并从列表里去掉；勾了自动挂载的，本机配置里的记录也去掉，之后不再自动挂载。
    pub fn umount(&self, mountpoint: &Path) -> Result<(), String> {
        let mountpoint = sys::normalize(mountpoint)?;
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        let Some(i) = list.iter().position(|e| e.record.mountpoint == mountpoint) else {
            return Err(format!("{} 不是这个服务挂载的", mountpoint.display()));
        };
        if list[i].handle.is_none() {
            return Err(format!(
                "{} {}，现在没有挂着；可以重新挂载它，或清除它的记录",
                mountpoint.display(),
                if list[i].failure.is_some() {
                    "启动时自动挂载没有挂上"
                } else {
                    "已经被外部卸载"
                }
            ));
        }
        Self::take_down(&mountpoint, &mut list[i].handle).map_err(|e| {
            format!(
                "卸载 {} 失败：{e}（可能有程序正在使用它，关掉后再试）",
                mountpoint.display()
            )
        })?;
        let e = list.remove(i);
        if e.record.auto {
            self.with_config(|c| c.remove(&mountpoint)).map_err(|err| {
                format!(
                    "已卸载 {}，但从本机配置里去掉它的自动挂载记录失败：{err}（服务下次启动时还会自动挂载它）",
                    mountpoint.display()
                )
            })?;
        }
        Ok(())
    }

    /// 把一个没有挂着的挂载（被外部卸载的，或者自动挂载没挂上的）按原来的选项重新挂上。
    /// 没挂上时记录不动，自动挂载没挂上的换成这次的原因。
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
        match self.attach(&e.record) {
            Ok(h) => {
                e.handle = Some(h);
                e.since = Instant::now();
                e.failure = None;
                Ok(())
            }
            Err(err) => {
                if e.failure.is_some() {
                    e.failure = Some(err.clone());
                }
                Err(err)
            }
        }
    }

    /// 清除一个没有挂着的挂载的记录（自动挂载的，本机配置里的也去掉）。还挂着的不能清除，
    /// 要先卸载。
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
        if list[i].record.auto {
            self.with_config(|c| c.remove(&mountpoint)).map_err(|e| {
                format!("从本机配置里去掉 {} 的记录失败：{e}", mountpoint.display())
            })?;
        }
        list.remove(i);
        Ok(())
    }

    /// 列表里的全部挂载，没有挂着的也在里面。
    pub fn list(&self) -> Vec<Info> {
        let mut list = self.list.lock().unwrap();
        Self::refresh(&mut list);
        list.iter()
            .map(|e| Info {
                mountpoint: e.record.mountpoint.clone(),
                subtree: e.record.subtree.clone(),
                flags: e.record.flags,
                auto_mount: e.record.auto,
                this_run_only: e.record.this_run_only,
                status: e.status(),
                error: e.failure.clone(),
            })
            .collect()
    }

    /// 不再等没有回应的存储位置、马上要直接退出时：只请系统撤掉还是自己的每个挂载点，免得进程
    /// 没了留下断开的挂载点。不拿列表的锁（可能正有人拿着它卡在写数据里），不等会话结束，不写出
    /// 数据；各在各的线程里做，一共最多等 `limit`。里面还挂着别的文件系统的不撤。返回没撤掉的说明。
    pub fn detach_all(&self, limit: Duration) -> Vec<String> {
        let all = even_if_poisoned(&self.detachers).clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut left: Vec<PathBuf> = Vec::new();
        let siblings: Vec<_> = all.iter().map(|(_, d)| d.clone()).collect();
        for (path, d) in all {
            left.push(path.clone());
            let (tx, siblings) = (tx.clone(), siblings.clone());
            std::thread::spawn(move || tx.send((path, d.detach(limit, &siblings))));
        }
        let deadline = Instant::now() + limit + Duration::from_secs(1);
        let mut failed = Vec::new();
        while !left.is_empty()
            && let Ok((path, r)) =
                rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            left.retain(|p| *p != path);
            if let Err(e) = r {
                failed.push(format!("{}：{e}", path.display()));
            }
        }
        failed.extend(left.iter().map(|p| format!("{}：没有回应", p.display())));
        failed
    }

    /// 退出前卸载全部；忙的卸不掉，返回它们的说明。本机配置里的记录不动，下次启动时照样自动挂载。
    pub fn unmount_all(&self) -> Vec<String> {
        let mut list = even_if_poisoned(&self.list);
        Self::refresh(&mut list);
        let mut failed = Vec::new();
        let siblings: Vec<_> = {
            let all = even_if_poisoned(&self.detachers);
            all.iter().map(|(_, d)| d.clone()).collect()
        };
        // 自己的挂载可能一个挂在另一个里面：先卸里面的。
        list.sort_by_key(|e| std::cmp::Reverse(e.record.mountpoint.components().count()));
        for mut e in list.drain(..) {
            // 卸载一个时崩溃，别的照样要卸。
            let done = caught(|| Self::take_down(&e.record.mountpoint, &mut e.handle));
            if let Err(err) = done.unwrap_or_else(Err) {
                // 正被使用：先让它从目录树上消失，免得进程没了留下断开的挂载点。
                let gone = e
                    .handle
                    .take()
                    .map_or(Ok(()), |h| sys::let_go(h, &siblings));
                failed.push(format!(
                    "{}：{err}（{}）",
                    e.record.mountpoint.display(),
                    gone.err().unwrap_or_else(|| {
                        "已经从目录上撤下，还开着里面文件的程序之后读写会失败".into()
                    })
                ));
            }
        }
        failed
    }
}

#[cfg(test)]
impl Mounts {
    /// 拿着列表的锁时崩溃：锁坏了。
    pub(crate) fn crash_while_listing(&self) {
        let _ = filestore_core::util::caught(|| {
            let _list = self.list.lock().unwrap();
            panic!("测试：崩溃");
        });
        assert!(self.list.is_poisoned());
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
                flags: m.flags,
                auto_mount: m.auto_mount,
                this_run_only: m.this_run_only,
                status: m.status,
                error: m.error,
            })
            .collect()
    }

    fn config(&self) -> (Option<String>, Option<String>) {
        let (file, error) = Mounts::config(self);
        (file.map(|f| f.display().to_string()), error)
    }

    fn mount(
        &self,
        mountpoint: &str,
        subtree: &str,
        flags: Flags,
        auto_mount: bool,
    ) -> Result<(), String> {
        Mounts::mount(self, Path::new(mountpoint), subtree, flags, auto_mount)
    }

    fn set_auto_mount(&self, mountpoint: &str, on: bool) -> Result<(), String> {
        Mounts::set_auto(self, Path::new(mountpoint), on).map(|_| ())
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
    #[derive(Clone)]
    pub struct Detacher(filestore_fuse::Detacher);

    impl Detacher {
        /// 里面还挂着别的（不是 `siblings` 里的）文件系统时不撤，算失败，说明是哪些、怎么办。
        pub fn detach(&self, limit: Duration, siblings: &[Detacher]) -> Result<(), String> {
            let siblings: Vec<_> = siblings.iter().map(|d| d.0.clone()).collect();
            let below = self.0.detach(limit, &siblings).map_err(|e| e.to_string())?;
            if below.is_empty() {
                return Ok(());
            }
            Err(format!(
                "它里面还挂着别的文件系统：{}。撤掉它会把它们一起撤掉，所以留着，退出之后访问这里只会报错。{}",
                names(&below),
                how_to_clear(self.0.path())
            ))
        }

        #[cfg(all(test, target_os = "linux"))]
        pub fn ended(&self) -> bool {
            self.0.ended()
        }
    }

    pub fn detacher(h: &Handle) -> Detacher {
        Detacher(h.detacher())
    }

    pub fn normalize(p: &Path) -> Result<PathBuf, String> {
        std::path::absolute(p).map_err(|e| e.to_string())
    }

    fn names(paths: &[PathBuf]) -> String {
        let all: Vec<_> = paths.iter().map(|p| p.display().to_string()).collect();
        all.join("、")
    }

    /// 断开的挂载里面还挂着别的时，用户要做什么。断开之后里面的路径走不通，里面的没法一个个单独卸载。
    fn how_to_clear(p: &Path) -> String {
        let command = if cfg!(target_os = "linux") {
            "umount -l"
        } else {
            "umount -f"
        };
        format!(
            "请先停掉正在用它们的程序，再运行 {command} {}（要有系统管理员的权限），重新挂载这里，然后把它们再挂上",
            p.display()
        )
    }

    /// 撤掉这里留着的、本程序的断开的旧挂载（上次被强杀时留下的），返回撤掉了没有。里面还挂着别的时
    /// 不撤，返回说明；别的原因撤不掉的不报错，接下来的检查会说明挂载点用不了。
    pub fn clear_dead(p: &Path) -> Result<bool, String> {
        use filestore_fuse::Dead;
        let below = match filestore_fuse::detach_dead(p) {
            Ok(Dead::Covered(below)) => below,
            done => return Ok(matches!(done, Ok(Dead::Detached))),
        };
        Err(format!(
            "{} 上留着断开的旧挂载，它里面还挂着别的文件系统：{}。撤掉它会把它们一起撤掉，所以没有动。{}",
            p.display(),
            names(&below),
            how_to_clear(p)
        ))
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

    pub fn mount(fs: &Arc<Fs>, p: &Path, root: u64, flags: Flags) -> Result<Handle, String> {
        let opts = filestore_fuse::MountOptions {
            allow_other: flags.allow_other,
            read_only: flags.read_only,
            fresh_contents: flags.fresh_contents,
            root,
        };
        filestore_fuse::spawn(fs.clone(), p, &opts).map_err(|e| {
            let e = e.to_string();
            // Ubuntu 25.04 以后带着一份 AppArmor 配置，只让 fusermount3 挂载到这几个目录下面。
            let hint = if cfg!(target_os = "linux") && e.contains("mount failed: Permission denied") {
                "系统的安全设置可能不允许挂载到这里：较新的 Ubuntu 上，普通用户只能挂载到家目录、/mnt、/media、/tmp 下面的目录"
            } else {
                "需要安装 FUSE：Linux 的 fuse3，macOS 的 macFUSE"
            };
            format!("挂载 {} 失败：{e}（{hint}）", p.display())
        })
    }

    pub fn unmount(h: &mut Handle) -> Result<(), String> {
        h.unmount().map_err(|e| e.to_string())
    }

    /// 卸载不掉（正被使用）、又马上要退出：从目录树上撤下就放手，不等会话结束。没有撤的说明为什么，
    /// 见 [`Detacher::detach`]。
    pub fn let_go(h: Handle, siblings: &[Detacher]) -> Result<(), String> {
        let r = detacher(&h).detach(Duration::from_secs(5), siblings);
        h.abandon();
        r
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
    /// 和 [`Detacher`] 共用：谁先取走谁停掉它。
    pub struct Handle(Arc<Mutex<Option<filestore_winfsp::Mounted>>>);

    #[derive(Clone)]
    pub struct Detacher(Arc<Mutex<Option<filestore_winfsp::Mounted>>>);

    pub fn detacher(h: &Handle) -> Detacher {
        Detacher(h.0.clone())
    }

    impl Detacher {
        /// WinFsp 的绑定没有只撤挂载点的操作，只能停掉整个挂载：要等进行中的操作结束，等不等由
        /// 调用方决定。正被别人停着的不管。
        pub fn detach(&self, _: Duration, _: &[Detacher]) -> Result<(), String> {
            let taken = self.0.lock().unwrap().take();
            if let Some(m) = taken {
                m.stop();
            }
            Ok(())
        }
    }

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

    /// 进程没了，WinFsp 的驱动会自己撤掉挂载，没有断开的留下。
    pub fn clear_dead(_: &Path) -> Result<bool, String> {
        Ok(false)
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

    pub fn mount(fs: &Arc<Fs>, p: &Path, root: u64, flags: Flags) -> Result<Handle, String> {
        use std::sync::OnceLock;
        static INIT: OnceLock<Result<(), String>> = OnceLock::new();
        INIT.get_or_init(|| filestore_winfsp::init().map_err(|e| format!("{e}；请先安装 WinFsp")))
            .clone()?;
        let opts = filestore_winfsp::MountOptions {
            root,
            read_only: flags.read_only,
        };
        filestore_winfsp::mount(fs.clone(), p.to_str(), &opts)
            .map(|m| Handle(Arc::new(Mutex::new(Some(m)))))
    }

    pub fn unmount(h: &mut Handle) -> Result<(), String> {
        let taken = h.0.lock().unwrap().take();
        if let Some(m) = taken {
            m.stop();
        }
        Ok(())
    }
    /// 停掉不会因为正被使用而失败，不会走到这里。
    pub fn let_go(h: Handle, _: &[Detacher]) -> Result<(), String> {
        discard(h);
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
    #[derive(Clone)]
    pub struct Detacher;

    pub fn detacher(_: &Handle) -> Detacher {
        Detacher
    }

    impl Detacher {
        pub fn detach(&self, _: Duration, _: &[Detacher]) -> Result<(), String> {
            Ok(())
        }
    }

    pub fn normalize(p: &Path) -> Result<PathBuf, String> {
        Ok(p.to_path_buf())
    }
    pub fn clear_dead(_: &Path) -> Result<bool, String> {
        Ok(false)
    }
    pub fn check_mountpoint(_: &Path) -> Result<(), String> {
        Ok(())
    }
    pub fn alive(_: &Path) -> bool {
        false
    }
    pub fn mount(_: &Arc<Fs>, _: &Path, _: u64, _: Flags) -> Result<Handle, String> {
        Err(UNSUPPORTED.into())
    }
    pub fn unmount(_: &mut Handle) -> Result<(), String> {
        Ok(())
    }
    pub fn discard(_: Handle) {}
    pub fn let_go(_: Handle, _: &[Detacher]) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::local_config::AutoMounts;
    use crate::open::{Need, create_fs, open_all};
    use filestore_core::clock::SystemClock;

    fn fuse_available() -> bool {
        Path::new("/dev/fuse").exists()
            && std::process::Command::new("fusermount3")
                .arg("-V")
                .output()
                .is_ok_and(|o| o.status.success())
    }

    /// 自动挂载在网页和命令行接口开好之后才做：这中间先来了一个挂载同一个挂载点的请求时，
    /// 照记录挂载时不再挂它，列表里只有一条；那次挂载的选项取代记录，没勾自动挂载的记录去掉。
    #[test]
    fn a_mount_requested_before_the_recorded_ones_are_mounted_takes_their_place() {
        if !fuse_available() {
            eprintln!("没有 FUSE，跳过");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("fs.db");
        create_fs(&db, 4096, None, None).unwrap();
        let o = open_all(&Some(db.clone()), Need::Nothing).unwrap();
        let fs = Arc::new(Fs::new(o.meta.clone(), o.layer.clone(), Arc::new(SystemClock)).unwrap());
        let conf = d.path().join("conf");
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let config = AutoMounts::in_dir(&conf, &db).unwrap();
        for m in [&a, &b] {
            config
                .set(AutoMount {
                    mountpoint: m.clone(),
                    subtree: "/".into(),
                    flags: Flags {
                        read_only: true,
                        ..Flags::default()
                    },
                })
                .unwrap();
        }
        let mounts = Mounts::new(fs, AutoMounts::in_dir(&conf, &db));
        // a：挂上，不勾自动挂载；b：挂上，勾了自动挂载、读写。
        mounts.mount(&a, "/", Flags::default(), false).unwrap();
        mounts.mount(&b, "/", Flags::default(), true).unwrap();
        let said = mounts.mount_recorded();
        let list = mounts.list();
        let got: Vec<_> = list
            .iter()
            .map(|m| {
                (
                    m.mountpoint.clone(),
                    m.status,
                    m.flags.read_only,
                    m.auto_mount,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (a.clone(), Status::Mounted, false, false),
                (b.clone(), Status::Mounted, false, true),
            ],
            "{said:?}"
        );
        let left = config.load().unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].mountpoint, b);
        assert!(!left[0].flags.read_only);
        assert!(mounts.unmount_all().is_empty());
    }

    /// 不再等没有回应的存储位置、直接退出之前：不管有没有人拿着列表的锁，每个自己的挂载点都撤掉，
    /// 正被使用的也一样；同一个目录上后来挂的别的文件系统不动。
    #[test]
    fn leaving_in_a_hurry_takes_down_our_mountpoints_and_nothing_else() {
        if !fuse_available() {
            eprintln!("没有 FUSE，跳过");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let mounts_of = |name: &str| {
            let db = d.path().join(name);
            create_fs(&db, 4096, None, None).unwrap();
            let o = open_all(&Some(db.clone()), Need::Nothing).unwrap();
            let fs = Fs::new(o.meta.clone(), o.layer.clone(), Arc::new(SystemClock)).unwrap();
            Mounts::new(
                Arc::new(fs),
                AutoMounts::in_dir(&d.path().join("conf"), &db),
            )
        };
        let (ours, other) = (mounts_of("fs.db"), mounts_of("other.db"));
        let points = ["idle", "busy", "taken"].map(|n| d.path().join(n));
        for p in &points {
            std::fs::create_dir(p).unwrap();
            ours.mount(p, "/", Flags::default(), false).unwrap();
        }
        let [idle, busy, taken] = &points;
        // 用户在外面卸载了一个，另一个文件系统挂在了同一个目录上，这里还没有发现。
        let st = std::process::Command::new("fusermount3")
            .arg("-u")
            .arg(taken)
            .status()
            .unwrap();
        assert!(st.success());
        // 会话随之结束，要一小会儿；结束之前设备号可能已经给了新的挂载，分不清是谁的。
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ours
            .detachers
            .lock()
            .unwrap()
            .iter()
            .any(|(p, d)| p == taken && d.ended())
        {
            assert!(Instant::now() < deadline, "会话没有结束");
            std::thread::sleep(Duration::from_millis(5));
        }
        other.mount(taken, "/", Flags::default(), false).unwrap();
        let _open = std::fs::File::open(busy).unwrap();
        {
            let _held = ours.list.lock().unwrap();
            let failed = ours.detach_all(Duration::from_secs(10));
            assert!(failed.is_empty(), "{failed:?}");
        }
        assert!(!sys::alive(idle) && !sys::alive(busy));
        assert!(sys::alive(taken), "别人的不能动");
        std::fs::write(idle.join("x"), b"").unwrap();
        assert!(other.unmount_all().is_empty());
    }

    /// 要退出时，里面还挂着别的文件系统的挂载不撤，不管是正常退出还是直接退出；里面只有自己的别的
    /// 挂载时，一起撤掉。
    #[test]
    fn leaving_keeps_a_mount_with_someone_elses_inside() {
        // SAFETY: 只取本进程的用户编号。
        if !fuse_available() || unsafe { libc::geteuid() } != 0 {
            eprintln!("没有 FUSE，或者不能在挂载里面再挂载（要以 root 运行），跳过");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let mounts_of = |name: &str| {
            let db = d.path().join(name);
            create_fs(&db, 4096, None, None).unwrap();
            let o = open_all(&Some(db.clone()), Need::Nothing).unwrap();
            let fs = Fs::new(o.meta.clone(), o.layer.clone(), Arc::new(SystemClock)).unwrap();
            Mounts::new(
                Arc::new(fs),
                AutoMounts::in_dir(&d.path().join("conf"), &db),
            )
        };
        let (ours, other) = (mounts_of("fs.db"), mounts_of("other.db"));
        let mut hold = Vec::new();
        for hurry in [true, false] {
            let at = |n: &str| d.path().join(format!("{n}{hurry}"));
            let (theirs_in, ours_in) = (at("a"), at("b"));
            let (theirs, nested) = (theirs_in.join("x/y"), ours_in.join("z"));
            for p in [&theirs_in, &ours_in] {
                std::fs::create_dir(p).unwrap();
                ours.mount(p, "/", Flags::default(), false).unwrap();
            }
            std::fs::create_dir_all(&theirs).unwrap();
            std::fs::create_dir_all(&nested).unwrap();
            other.mount(&theirs, "/", Flags::default(), false).unwrap();
            ours.mount(&nested, "/", Flags::default(), false).unwrap();
            std::fs::write(theirs.join("f"), b"").unwrap();
            hold.push(std::fs::File::open(nested.join("x")).unwrap());
            let failed = if hurry {
                ours.detach_all(Duration::from_secs(10))
            } else {
                ours.unmount_all()
            };
            let about = |p: &Path| {
                let start = format!("{}：", p.display());
                failed.iter().find(|f| f.starts_with(&start))
            };
            let said = about(&theirs_in).unwrap_or_else(|| panic!("{failed:?}"));
            assert!(said.contains(theirs.to_str().unwrap()), "{said}");
            assert!(theirs.join("f").exists(), "{failed:?}");
            assert!(sys::alive(&theirs));
            assert!(!sys::alive(&nested) && !sys::alive(&ours_in), "{failed:?}");
            other.umount(&theirs).unwrap();
            // 没有撤的那个还在，测试完撤掉。
            let st = std::process::Command::new("fusermount3")
                .arg("-u")
                .arg(&theirs_in)
                .status();
            assert!(st.unwrap().success());
        }
    }

    /// 启动时没挂上的自动挂载取消勾选后，既没有挂着，也没有记录，从列表里去掉；
    /// 不会留下一条“没有挂上”、却不是自动挂载的。
    #[test]
    fn turning_auto_mount_off_for_one_that_did_not_come_up_drops_it_from_the_list() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("fs.db");
        create_fs(&db, 4096, None, None).unwrap();
        let o = open_all(&Some(db.clone()), Need::Nothing).unwrap();
        let fs = Arc::new(Fs::new(o.meta.clone(), o.layer.clone(), Arc::new(SystemClock)).unwrap());
        let conf = d.path().join("conf");
        // 挂载点不存在：启动时挂不上，用不着 FUSE。
        let gone = d.path().join("gone");
        AutoMounts::in_dir(&conf, &db)
            .unwrap()
            .set(AutoMount {
                mountpoint: gone.clone(),
                subtree: "/".into(),
                flags: Flags::default(),
            })
            .unwrap();
        let mounts = Mounts::new(fs, AutoMounts::in_dir(&conf, &db));
        mounts.mount_recorded();
        let list = mounts.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].status, Status::NotMounted);
        assert!(mounts.set_auto(&gone, false).unwrap(), "说它从列表里去掉了");
        assert!(mounts.list().is_empty());
        assert!(
            AutoMounts::in_dir(&conf, &db)
                .unwrap()
                .load()
                .unwrap()
                .is_empty()
        );
    }

    /// 本机配置看不懂：自动挂载和 WebDAV 都没有照记录做，启动时的话里两样都要说。
    #[test]
    fn an_unreadable_record_says_that_webdav_was_not_opened_either() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("fs.db");
        create_fs(&db, 4096, None, None).unwrap();
        let o = open_all(&Some(db.clone()), Need::Nothing).unwrap();
        let fs = Arc::new(Fs::new(o.meta.clone(), o.layer.clone(), Arc::new(SystemClock)).unwrap());
        let config = AutoMounts::in_dir(&d.path().join("conf"), &db).unwrap();
        config.set_webdav(true).unwrap();
        std::fs::write(&config.file, "garbage\n").unwrap();
        let mounts = Mounts::new(fs, Ok(config));
        assert!(!mounts.webdav_recorded());
        let said = mounts.mount_recorded();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].starts_with("没有自动挂载，也没有按记录打开 WebDAV：")
                && said[0].contains("看不懂"),
            "{said:?}"
        );
    }
}
