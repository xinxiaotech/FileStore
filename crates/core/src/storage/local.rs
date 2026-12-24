//! 本地目录驱动：把 object 存成一个目录下的文件。
//!
//! 目录布局：
//! ```text
//! <根目录>/
//!   .location                  身份标记，内容是 location_id
//!   .lock                      独占锁文件
//!   incoming/                  写入中、尚未放到最终位置的文件
//!   object/ab/<object_id>      object 文件
//!   metadata/<名字>            快照区：元数据库快照
//! ```

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::util::{hex, parse_hex16, random16};

use super::{
    Capabilities, Config, Driver, DriverInfo, Limits, LocationId, ObjectId, ObjectStore, Stat,
    StorageError,
};

const MIB: u64 = 1024 * 1024;

/// 平台相关的几件事：新建的文件和目录只有属主能访问（Windows 上不设权限位）、
/// 设备号、目录落盘、可用空间。
mod sys {
    use std::fs::{DirBuilder, Metadata, OpenOptions};
    use std::io;
    use std::path::Path;

    pub trait Private {
        fn private(&mut self) -> &mut Self;
    }

    #[cfg(unix)]
    impl Private for OpenOptions {
        fn private(&mut self) -> &mut Self {
            std::os::unix::fs::OpenOptionsExt::mode(self, 0o600)
        }
    }
    #[cfg(unix)]
    impl Private for DirBuilder {
        fn private(&mut self) -> &mut Self {
            std::os::unix::fs::DirBuilderExt::mode(self, 0o700)
        }
    }
    #[cfg(not(unix))]
    impl Private for OpenOptions {
        fn private(&mut self) -> &mut Self {
            self
        }
    }
    #[cfg(not(unix))]
    impl Private for DirBuilder {
        fn private(&mut self) -> &mut Self {
            self
        }
    }

    /// 所在设备的编号，用来发现盘被换掉。Windows 上拿不到，恒为 0，
    /// 这时只在接入时核对身份标记。
    #[cfg(unix)]
    pub fn device_of(meta: &Metadata) -> u64 {
        std::os::unix::fs::MetadataExt::dev(meta)
    }
    #[cfg(not(unix))]
    pub fn device_of(_: &Metadata) -> u64 {
        0
    }

    /// 是不是本进程（或整个系统）打开的文件太多、内存不够：说明不了存储位置有问题。
    pub fn process_limit(e: &io::Error) -> bool {
        #[cfg(unix)]
        let too_many = {
            use rustix::io::Errno;
            [Errno::MFILE.raw_os_error(), Errno::NFILE.raw_os_error()]
        };
        // ERROR_TOO_MANY_OPEN_FILES
        #[cfg(windows)]
        let too_many = [4];
        #[cfg(not(any(unix, windows)))]
        let too_many: [i32; 0] = [];
        e.kind() == io::ErrorKind::OutOfMemory
            || e.raw_os_error().is_some_and(|c| too_many.contains(&c))
    }

    /// 之后从 `f` 读到的来自设备，不是系统缓存里以前读过的。Linux 上丢掉这个文件干净的缓存页；
    /// macOS 上让这个句柄的读写不经过缓存；别的系统没有做。是提示，做不成也照常读。
    pub fn skip_cache(f: &std::fs::File) {
        #[cfg(target_os = "linux")]
        let _ = rustix::fs::fadvise(f, 0, None, rustix::fs::Advice::DontNeed);
        #[cfg(target_os = "macos")]
        let _ = rustix::fs::fcntl_nocache(f, true);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = f;
    }

    /// 把一个已经落盘的文件从系统的缓存里去掉。只有 Linux 上做得到（[`skip_cache`] 对别的句柄之后
    /// 的读也有效）；macOS 上只能管自己的句柄，已经在缓存里的仍可能从缓存读。
    pub fn drop_cache(path: &Path) -> bool {
        cfg!(target_os = "linux") && std::fs::File::open(path).map(|f| skip_cache(&f)).is_ok()
    }

    /// 文件的内容在盘上从哪里开始（字节）。只有 Linux 上问得到，要文件系统支持（ext4、XFS、Btrfs、NTFS
    /// 可以，exFAT、FAT 不行）；空文件、还没有定下位置的也说不出。
    #[cfg(target_os = "linux")]
    pub fn position(path: &Path) -> Option<u64> {
        use rustix::ioctl::{Updater, ioctl, opcode};
        /// 见内核文档 filesystems/fiemap：要问的范围，后面跟着放回答的地方（这里只放一段）。
        #[repr(C)]
        #[derive(Default)]
        struct Request {
            start: u64,
            length: u64,
            flags: u32,
            mapped: u32,
            room: u32,
            reserved: u32,
        }
        #[repr(C)]
        #[derive(Default)]
        struct Extent {
            logical: u64,
            physical: u64,
            length: u64,
            reserved64: [u64; 2],
            flags: u32,
            reserved: [u32; 3],
        }
        #[repr(C)]
        #[derive(Default)]
        struct Fiemap(Request, Extent);
        const UNKNOWN: u32 = 2;
        const FS_IOC_FIEMAP: rustix::ioctl::Opcode = opcode::read_write::<Request>(b'f', 11);

        let file = std::fs::File::open(path).ok()?;
        let mut map = Fiemap::default();
        map.0.length = u64::MAX;
        map.0.room = 1;
        // SAFETY: 内核读写 `Request` 和它后面 `room` 个 `Extent`，`map` 正好这么大、布局相同。
        unsafe { ioctl(&file, Updater::<FS_IOC_FIEMAP, Fiemap>::new(&mut map)) }.ok()?;
        (map.0.mapped > 0 && map.1.flags & UNKNOWN == 0).then_some(map.1.physical)
    }
    #[cfg(not(target_os = "linux"))]
    pub fn position(_: &Path) -> Option<u64> {
        None
    }

    /// 目录是不是在网络文件系统里，或者经 FUSE 挂载的目录里（可能是网盘，也可能不是）。只在 Linux
    /// 上分得出，别的系统上算不在。
    #[cfg(target_os = "linux")]
    pub fn on_network(path: &Path) -> bool {
        // NFS、SMB（三个）、CephFS、9p、AFS、FUSE，见 statfs(2)。
        const KINDS: [u32; 8] = [
            0x6969,
            0x517b,
            0xff53_4d42,
            0xfe53_4d42,
            0x00c3_6400,
            0x0102_1997,
            0x5346_414f,
            0x6573_5546,
        ];
        rustix::fs::statfs(path).is_ok_and(|s| KINDS.contains(&(s.f_type as u32)))
    }
    #[cfg(not(target_os = "linux"))]
    pub fn on_network(_: &Path) -> bool {
        false
    }

    /// 把目录项落盘。Windows 不能对目录做这件事，文件系统自己的日志保证目录项的顺序。
    #[cfg(unix)]
    pub fn sync_dir(path: &Path) -> io::Result<()> {
        std::fs::File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    pub fn sync_dir(_: &Path) -> io::Result<()> {
        Ok(())
    }

    /// 改名，目标已存在时失败、不覆盖。系统或者文件系统没有这样的操作时返回别的错误。
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
    }
    #[cfg(windows)]
    pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
        let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
        let (from, to) = (wide(from), wide(to));
        // SAFETY: 两个路径都以 0 结尾。没有给“替换已有的”，目标存在时失败。
        match unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
    pub fn rename_new(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// 目录所在的文件系统的标识：Unix 上是设备号，Windows 上是卷的序列号。
    #[cfg(unix)]
    pub fn filesystem_of(path: &Path) -> Option<u64> {
        std::fs::metadata(path)
            .ok()
            .map(|m| std::os::unix::fs::MetadataExt::dev(&m))
    }
    #[cfg(windows)]
    pub fn filesystem_of(path: &Path) -> Option<u64> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut volume = [0u16; 1024];
        // SAFETY: `wide` 以 0 结尾；`volume` 的长度如实传入。
        let ok =
            unsafe { GetVolumePathNameW(wide.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) };
        if ok == 0 {
            return None;
        }
        let mut serial = 0u32;
        // SAFETY: `volume` 由上一步填成以 0 结尾的卷路径；不要的输出传空指针和 0 长度。
        let ok = unsafe {
            GetVolumeInformationW(
                volume.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        (ok != 0).then_some(u64::from(serial))
    }

    /// （总空间，普通用户可用空间），单位字节。
    #[cfg(unix)]
    pub fn space(path: &Path) -> io::Result<(u64, u64)> {
        let s = rustix::fs::statvfs(path).map_err(io::Error::from)?;
        Ok((
            s.f_blocks.saturating_mul(s.f_frsize),
            s.f_bavail.saturating_mul(s.f_frsize),
        ))
    }
    #[cfg(windows)]
    pub fn space(path: &Path) -> io::Result<(u64, u64)> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: `wide` 以 0 结尾，三个输出指针指向有效的局部变量。
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((total, avail))
    }
}
use sys::{Private, device_of};
pub(crate) use sys::{rename_new, sync_dir};

/// `path` 所在的盘的可用空间。
pub(crate) fn disk_free(path: &Path) -> io::Result<u64> {
    Ok(sys::space(path)?.1)
}

/// 把一个已经落盘的文件从系统的缓存里去掉；做不到时返回假。
pub(crate) fn drop_file_cache(path: &Path) -> bool {
    sys::drop_cache(path)
}

fn default_limits() -> Limits {
    Limits {
        min: 0,
        max: 1024 * MIB,
        preferred: 8 * MIB,
    }
}

/// 把 object 放到最终路径的方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkMode {
    /// 硬链接再删除临时文件：目标存在则失败，不会覆盖。
    HardLink,
    /// 文件系统不支持硬链接时：在实例内按 id 串行，确认目标不存在再改名。
    Rename,
}

/// 本地目录驱动。配置项：
/// - `path`（必填）：根目录，必须已经存在；
/// - `max_object_size`（可选）：object 大小的硬上限，字节；
/// - `link`（可选）：`hardlink`（默认）或 `rename`，放置文件的方式。
#[derive(Default)]
pub struct LocalDirDriver;

struct Parsed {
    path: PathBuf,
    limits: Limits,
    link: LinkMode,
}

fn parse(config: &Config) -> Result<Parsed, String> {
    let path = config
        .get("path")
        .filter(|p| !p.is_empty())
        .ok_or("缺少配置项 path")?;
    let mut limits = default_limits();
    if let Some(v) = config.get("max_object_size") {
        limits.max = v
            .parse()
            .map_err(|_| format!("max_object_size 不是整数：{v}"))?;
        limits.preferred = limits.preferred.min(limits.max);
    }
    let link = match config.get("link") {
        None | Some("hardlink") => LinkMode::HardLink,
        Some("rename") => LinkMode::Rename,
        Some(other) => return Err(format!("link 只能是 hardlink 或 rename：{other}")),
    };
    Ok(Parsed {
        path: PathBuf::from(path),
        limits,
        link,
    })
}

/// 把 I/O 错误归入存储层的错误分类。
fn classify(e: &io::Error) -> StorageError {
    use io::ErrorKind::*;
    if sys::process_limit(e) {
        return StorageError::ProcessLimit(e.to_string());
    }
    match e.kind() {
        NotFound => StorageError::Unavailable,
        StorageFull | QuotaExceeded => StorageError::NoSpace,
        ReadOnlyFilesystem => StorageError::ReadOnly,
        PermissionDenied => StorageError::NeedsAttention(format!("没有权限：{e}")),
        Interrupted | TimedOut | WouldBlock => StorageError::Transient(e.to_string()),
        _ => StorageError::Transient(e.to_string()),
    }
}

/// 在 `root` 里创建目录 `sub`（可以有几级）。`root` 自己不在时失败，绝不把它建出来：存储位置的目录被
/// 移走（盘被拔掉、改了名）时，建出来的空目录会占着原来的路径。新建出来的每一级都要把它的名字写进
/// 上一级并落盘，否则崩溃后新目录里已经落盘的 object 会因为目录项丢失而找不到。
fn make_dir(root: &Path, sub: &Path) -> io::Result<()> {
    if root.join(sub).is_dir() {
        return Ok(());
    }
    let mut parent = root.to_path_buf();
    for level in sub.components() {
        let dir = parent.join(level);
        // 只建这一级：上一级（包括 `root`）不在时系统报“不存在”，不看一眼再建，免得中间被移走。
        match DirBuilder::new().private().create(&dir) {
            Ok(()) => sync_dir(&parent)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        parent = dir;
    }
    Ok(())
}

impl Driver for LocalDirDriver {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: "local-dir".into(),
            description: "把 object 存成本地目录下的文件".into(),
            default_limits: default_limits(),
            capabilities: Capabilities::default(),
        }
    }

    fn check(&self, config: &Config) -> Result<(), String> {
        let p = parse(config)?;
        let meta =
            fs::metadata(&p.path).map_err(|e| format!("无法访问 {}：{e}", p.path.display()))?;
        if !meta.is_dir() {
            return Err(format!("{} 不是目录", p.path.display()));
        }
        fs::read_dir(&p.path).map_err(|e| format!("目录不可读：{e}"))?;
        // 已有身份标记的目录只能只读接入，这里不再要求可写。
        if p.path.join(".location").exists() {
            return Ok(());
        }
        probe_writable(&p.path).map_err(|e| format!("目录不可写，或文件系统缺少需要的操作：{e}"))
    }

    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError> {
        let p = parse(config).map_err(StorageError::NeedsAttention)?;
        Ok(Box::new(LocalStore::open(p)?))
    }
}

/// 在目录里实测创建、`fsync`、硬链接、改名和删除，完成后清理。
fn probe_writable(root: &Path) -> io::Result<()> {
    let name = format!(".probe-{}", hex(&random16()));
    make_dir(root, Path::new(&name))?;
    let dir = root.join(name);
    let result = (|| {
        let a = dir.join("a");
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open(&a)?;
        f.write_all(b"probe")?;
        f.sync_all()?;
        fs::hard_link(&a, dir.join("b"))?;
        fs::rename(dir.join("b"), dir.join("c"))?;
        sync_dir(&dir)?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

/// 实例拿着根目录的哪种权利。
enum Hold {
    /// 刚打开，还没有确认这里就是要用的那个存储位置：什么也不建、不删，只能查看。用
    /// [`ObjectStore::claim`] 接入，或者用 [`ObjectStore::init`] 新建之后才能存取。
    Unclaimed,
    /// 持有独占锁。
    Locked(File),
    /// 只读地看一眼（[`LocalStore::read_only`]）：不上锁，什么也不写。
    ReadOnly,
    Closed,
}

/// 写入时在 incoming/ 里起的临时文件名的开头：object 的和快照的。之后是 `.` 和 32 个十六进制字符。
/// 目录成为存储位置之前里面就可能有别人的文件，用日期、校验和起的名字不能和它一样。
const OBJECT: &str = "filestore-object";
const SNAPSHOT: &str = "filestore-snapshot";

/// 一个新的临时文件名：每次写入各用各的，互不冲突。
fn temp_name(what: &str) -> String {
    format!("{what}.{}", hex(&random16()))
}

/// 是不是 [`temp_name`] 起的名字。
fn is_temp_name(name: &str) -> bool {
    name.split_once('.').is_some_and(|(what, tag)| {
        matches!(what, OBJECT | SNAPSHOT)
            && tag.len() == 32
            && tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

struct Inner {
    hold: Hold,
    /// 接入时读到的身份标记，用于设备变化时重新核对。
    expected: Option<LocationId>,
}

pub struct LocalStore {
    root: PathBuf,
    limits: Limits,
    link: LinkMode,
    device: u64,
    /// 打开时看的，见 [`ObjectStore::network`]。
    network: bool,
    inner: Mutex<Inner>,
    /// `Rename` 方式下，保证“确认不存在再改名”不被同一实例内的并发打断。
    place: Mutex<()>,
}

impl LocalStore {
    fn open(p: Parsed) -> Result<Self, StorageError> {
        let meta = fs::metadata(&p.path).map_err(|e| classify(&e))?;
        if !meta.is_dir() {
            return Err(StorageError::NeedsAttention(format!(
                "{} 不是目录",
                p.path.display()
            )));
        }
        Ok(Self {
            network: sys::on_network(&p.path),
            root: p.path,
            limits: p.limits,
            link: p.link,
            device: device_of(&meta),
            inner: Mutex::new(Inner {
                hold: Hold::Unclaimed,
                expected: None,
            }),
            place: Mutex::new(()),
        })
    }

    /// 只读地打开一个目录，恢复元数据库时读里面的身份标记和快照用：什么也不建、不删，不要求目录
    /// 可写，也不要求它是存储位置。正被另一个实例使用时照样能读（见 [`LocalStore::in_use`]）。
    pub fn read_only(path: &Path) -> Result<Self, StorageError> {
        let store = Self::open(Parsed {
            path: path.to_path_buf(),
            limits: default_limits(),
            link: LinkMode::HardLink,
        })?;
        store.inner.lock().unwrap().hold = Hold::ReadOnly;
        Ok(store)
    }

    /// 目录是不是正被另一个实例独占着。只看已有的锁文件，没有就不建。
    pub fn in_use(&self) -> bool {
        File::open(self.root.join(".lock"))
            .is_ok_and(|f| matches!(f.try_lock_shared(), Err(fs::TryLockError::WouldBlock)))
    }

    /// 上独占锁。
    fn take_lock(&self, inner: &mut Inner) -> Result<(), StorageError> {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .private()
            .open(self.root.join(".lock"))
            .map_err(|e| classify(&e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(StorageError::Busy(String::new()));
            }
            Err(fs::TryLockError::Error(e)) => return Err(classify(&e)),
        }
        inner.hold = Hold::Locked(lock);
        Ok(())
    }

    /// 清掉崩溃时留在 incoming/ 里的临时文件。只在持有独占锁、确认是自己的存储位置之后调用，这时
    /// 遗留的必是崩溃留下的。只删驱动自己起的名字：目录成为存储位置之前里面就可能有别人的文件。
    fn clean_incoming(&self) {
        if let Ok(entries) = fs::read_dir(self.root.join("incoming")) {
            for entry in entries.flatten() {
                if entry.file_name().to_str().is_some_and(is_temp_name) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    fn marker(&self) -> PathBuf {
        self.root.join(".location")
    }

    fn read_identity(&self, from_device: bool) -> Result<Option<LocationId>, StorageError> {
        let read = || {
            let mut f = File::open(self.marker())?;
            if from_device {
                sys::skip_cache(&f);
            }
            io::read_to_string(&mut f)
        };
        match read() {
            Ok(s) => parse_hex16(&s)
                .map(|b| Some(LocationId(b)))
                .ok_or_else(|| StorageError::NeedsAttention("身份标记内容无法识别".into())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // 标记不存在，区分“目录不见了”和“这个目录没有标记”。
                if self.root.is_dir() {
                    Ok(None)
                } else {
                    Err(StorageError::Unavailable)
                }
            }
            Err(e) => Err(classify(&e)),
        }
    }

    /// 存取数据之前的检查：已经接入或新建，加上 [`LocalStore::guard_present`]。
    fn guard(&self) -> Result<(), StorageError> {
        if matches!(self.inner.lock().unwrap().hold, Hold::Unclaimed) {
            return Err(StorageError::NeedsAttention("还没有核对身份标记".into()));
        }
        self.guard_present()
    }

    /// 写入和删除之前的检查：不是只读打开的，加上 [`LocalStore::guard`]。
    fn guard_write(&self) -> Result<(), StorageError> {
        if matches!(self.inner.lock().unwrap().hold, Hold::ReadOnly) {
            return Err(StorageError::ReadOnly);
        }
        self.guard()
    }

    fn check_identity(&self, from_device: bool) -> Result<Option<LocationId>, StorageError> {
        self.guard_present()?;
        let id = self.read_identity(from_device)?;
        self.inner.lock().unwrap().expected = id;
        Ok(id)
    }

    /// 没有关闭，目录还在，所在设备没有变（盘没被换掉或没挂载）。
    ///
    /// 访问目录时不拿着 `inner` 的锁：目录所在的文件系统卡住时，`close` 还能马上放开独占锁。
    fn guard_present(&self) -> Result<(), StorageError> {
        let expected = {
            let inner = self.inner.lock().unwrap();
            if matches!(inner.hold, Hold::Closed) {
                return Err(StorageError::Unavailable);
            }
            inner.expected
        };
        let meta = fs::metadata(&self.root).map_err(|e| classify(&e))?;
        if device_of(&meta) != self.device {
            // 设备变了：重新核对标记，和接入时一致才继续。
            let now = self.read_identity(false)?;
            if expected.is_none() || now != expected {
                return Err(StorageError::IdentityMismatch);
            }
        }
        Ok(())
    }

    /// 建好根目录里面的目录 `dir`；根目录不在时失败（见 [`make_dir`]）。
    fn make_parent(&self, dir: &Path) -> io::Result<()> {
        let sub = dir.strip_prefix(&self.root).expect("在根目录里面");
        make_dir(&self.root, sub)
    }

    fn object_path(&self, id: ObjectId) -> PathBuf {
        let h = hex(&id.0);
        self.root.join("object").join(&h[0..2]).join(&h)
    }
}

impl ObjectStore for LocalStore {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        self.guard_write()?;
        let target = self.object_path(id);
        let incoming = self.root.join("incoming");
        make_dir(&self.root, Path::new("incoming")).map_err(|e| classify(&e))?;
        let tmp = incoming.join(temp_name(OBJECT));
        let written = (|| {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .private()
                .open(&tmp)?;
            f.write_all(data)?;
            f.sync_all()
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(classify(&e));
        }
        let parent = target.parent().expect("object 路径总有父目录");
        if let Err(e) = self.make_parent(parent) {
            let _ = fs::remove_file(&tmp);
            return Err(classify(&e));
        }
        let placed = match self.link {
            LinkMode::HardLink => match fs::hard_link(&tmp, &target) {
                Ok(()) => {
                    let _ = fs::remove_file(&tmp);
                    Ok(())
                }
                Err(e) => Err(e),
            },
            LinkMode::Rename => {
                let _serial = self.place.lock().unwrap();
                if target.exists() {
                    Err(io::Error::from(io::ErrorKind::AlreadyExists))
                } else {
                    fs::rename(&tmp, &target)
                }
            }
        };
        match placed {
            Ok(()) => sync_dir(parent).map_err(|e| classify(&e)),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Err(StorageError::AlreadyExists)
                } else {
                    Err(classify(&e))
                }
            }
        }
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.read_object(id, false)
    }

    fn get_from_device(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.read_object(id, true)
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.guard_write()?;
        match fs::remove_file(self.object_path(id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.guard_root_present()?;
                Err(StorageError::NotFound)
            }
            Err(e) => Err(classify(&e)),
        }
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        self.guard()?;
        let (total, free) = sys::space(&self.root).map_err(|e| classify(&e))?;
        Ok(Stat {
            total: Some(total),
            free: Some(free),
            filesystem: sys::filesystem_of(&self.root),
        })
    }

    fn limits(&self) -> Limits {
        self.limits
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn drop_cache(&self, id: ObjectId) -> bool {
        sys::drop_cache(&self.object_path(id))
    }

    /// 网络上的不问：多半说不出，白打开一次文件。
    fn position(&self, id: ObjectId) -> Option<u64> {
        if self.network {
            return None;
        }
        sys::position(&self.object_path(id))
    }

    fn network(&self) -> bool {
        self.network
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.check_identity(false)
    }

    fn identity_from_device(&self) -> Result<Option<LocationId>, StorageError> {
        self.check_identity(true)
    }

    fn claim(&self, expected: LocationId) -> Result<(), StorageError> {
        let matches = || Ok::<_, StorageError>(self.identity()? == Some(expected));
        if !matches()? {
            return Err(StorageError::IdentityMismatch);
        }
        {
            let mut inner = self.inner.lock().unwrap();
            match inner.hold {
                Hold::Unclaimed => self.take_lock(&mut inner)?,
                Hold::Locked(_) => return Ok(()),
                Hold::ReadOnly => return Err(StorageError::ReadOnly),
                Hold::Closed => return Err(StorageError::Unavailable),
            }
        }
        // 上锁期间盘可能刚被换掉：再核对一次，才动里面的文件。
        if !matches()? {
            self.close()?;
            return Err(StorageError::IdentityMismatch);
        }
        self.clean_incoming();
        Ok(())
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.guard_present()?;
        let fresh = {
            let mut inner = self.inner.lock().unwrap();
            match inner.hold {
                Hold::Unclaimed => {
                    self.take_lock(&mut inner)?;
                    true
                }
                Hold::ReadOnly => return Err(StorageError::ReadOnly),
                Hold::Locked(_) | Hold::Closed => false,
            }
        };
        let mut f = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open(self.marker())
        {
            Ok(f) => f,
            Err(e) => {
                // 没有新建成：不留着上面刚拿到的权利，放开锁。
                if fresh {
                    self.inner.lock().unwrap().hold = Hold::Unclaimed;
                }
                return Err(if e.kind() == io::ErrorKind::AlreadyExists {
                    StorageError::AlreadyExists
                } else {
                    classify(&e)
                });
            }
        };
        f.write_all(hex(&id.0).as_bytes())
            .map_err(|e| classify(&e))?;
        f.sync_all().map_err(|e| classify(&e))?;
        make_dir(&self.root, Path::new("incoming")).map_err(|e| classify(&e))?;
        make_dir(&self.root, Path::new("object")).map_err(|e| classify(&e))?;
        sync_dir(&self.root).map_err(|e| classify(&e))?;
        self.inner.lock().unwrap().expected = Some(id);
        Ok(())
    }

    fn close(&self) -> Result<(), StorageError> {
        let mut inner = self.inner.lock().unwrap();
        if let Hold::Locked(lock) = std::mem::replace(&mut inner.hold, Hold::Closed) {
            let _ = lock.unlock();
        }
        Ok(())
    }

    fn put_snapshot(&self, name: &str, src: &mut dyn Read, _len: u64) -> Result<(), StorageError> {
        self.guard_write()?;
        let target = self.snapshot_path(name)?;
        let incoming = self.root.join("incoming");
        make_dir(&self.root, Path::new("incoming")).map_err(|e| classify(&e))?;
        let tmp = incoming.join(temp_name(SNAPSHOT));
        let written = (|| {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .private()
                .open(&tmp)?;
            io::copy(src, &mut f)?;
            f.sync_all()
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(classify(&e));
        }
        let parent = target.parent().expect("快照路径总有父目录");
        if let Err(e) = self.make_parent(parent) {
            let _ = fs::remove_file(&tmp);
            return Err(classify(&e));
        }
        let placed = self.place_new(&tmp, &target);
        match placed {
            Ok(()) => sync_dir(parent).map_err(|e| classify(&e)),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Err(StorageError::AlreadyExists)
                } else {
                    Err(classify(&e))
                }
            }
        }
    }

    fn get_snapshot(&self, name: &str, dst: &mut dyn Write) -> Result<u64, StorageError> {
        self.guard()?;
        let mut f = match File::open(self.snapshot_path(name)?) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.guard_root_present()?;
                return Err(StorageError::NotFound);
            }
            Err(e) => return Err(classify(&e)),
        };
        // 读出的错误按存储位置的问题分类；写不进 `dst` 是调用方那一侧的问题，也只能这样报。
        io::copy(&mut f, dst).map_err(|e| classify(&e))
    }

    fn list_snapshots(&self) -> Result<Vec<String>, StorageError> {
        self.guard()?;
        let entries = match fs::read_dir(self.root.join("metadata")) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.guard_root_present()?;
                return Ok(Vec::new());
            }
            Err(e) => return Err(classify(&e)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| classify(&e))?;
            if entry.file_type().is_ok_and(|t| t.is_file())
                && let Some(n) = entry.file_name().to_str()
                && super::snapshot_name_ok(n)
            {
                names.push(n.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    fn delete_snapshot(&self, name: &str) -> Result<(), StorageError> {
        self.guard_write()?;
        match fs::remove_file(self.snapshot_path(name)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.guard_root_present()?;
                Err(StorageError::NotFound)
            }
            Err(e) => Err(classify(&e)),
        }
    }
}

impl LocalStore {
    fn read_object(&self, id: ObjectId, from_device: bool) -> Result<Vec<u8>, StorageError> {
        self.guard()?;
        let mut f = match File::open(self.object_path(id)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // 目录整个不见了是不可用，只是这个 object 不在才是不存在。
                self.guard_root_present()?;
                return Err(StorageError::NotFound);
            }
            Err(e) => return Err(classify(&e)),
        };
        if from_device {
            sys::skip_cache(&f);
        }
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(|e| classify(&e))?;
        Ok(buf)
    }

    /// 快照区里名叫 `name` 的文件的路径；名字不合法时拒绝，免得写到快照区外面。
    fn snapshot_path(&self, name: &str) -> Result<PathBuf, StorageError> {
        if !super::snapshot_name_ok(name) {
            return Err(StorageError::NeedsAttention(format!(
                "快照的名字不合法：{name}"
            )));
        }
        Ok(self.root.join("metadata").join(name))
    }

    /// 把写好的临时文件放到 `target`，目标已存在则失败（错误种类是已存在），不覆盖。
    fn place_new(&self, tmp: &Path, target: &Path) -> io::Result<()> {
        match self.link {
            LinkMode::HardLink => {
                fs::hard_link(tmp, target)?;
                let _ = fs::remove_file(tmp);
                Ok(())
            }
            LinkMode::Rename => {
                let _serial = self.place.lock().unwrap();
                if target.exists() {
                    Err(io::Error::from(io::ErrorKind::AlreadyExists))
                } else {
                    fs::rename(tmp, target)
                }
            }
        }
    }

    fn guard_root_present(&self) -> Result<(), StorageError> {
        if self.root.is_dir() {
            Ok(())
        } else {
            Err(StorageError::Unavailable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 16])
    }

    fn lid(n: u8) -> LocationId {
        LocationId([n; 16])
    }

    fn open(dir: &Path, extra: &[(&str, &str)]) -> Result<Box<dyn ObjectStore>, StorageError> {
        let mut config = Config::new().with("path", dir.to_str().unwrap());
        for (k, v) in extra {
            config = config.with(k, v);
        }
        LocalDirDriver.open(&config)
    }

    fn fresh() -> (tempfile::TempDir, Box<dyn ObjectStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path(), &[]).unwrap();
        store.init(lid(1)).unwrap();
        (dir, store)
    }

    #[test]
    fn the_snapshot_area_is_separate_from_objects_and_never_overwrites() {
        for link in ["hardlink", "rename"] {
            let dir = tempfile::tempdir().unwrap();
            let s = open(dir.path(), &[("link", link)]).unwrap();
            s.init(lid(1)).unwrap();
            assert!(s.list_snapshots().unwrap().is_empty());
            let big = vec![7u8; 3 * 1024 * 1024 + 5];
            s.put_snapshot("fs-a.db", &mut &big[..], big.len() as u64)
                .unwrap();
            assert_eq!(
                s.put_snapshot("fs-a.db", &mut &b"other"[..], 5),
                Err(StorageError::AlreadyExists)
            );
            let mut back = Vec::new();
            assert_eq!(
                s.get_snapshot("fs-a.db", &mut back).unwrap(),
                big.len() as u64
            );
            assert_eq!(back, big);
            assert!(dir.path().join("metadata").join("fs-a.db").is_file());
            // 不留临时文件，object 目录里没有它。
            assert_eq!(
                fs::read_dir(dir.path().join("incoming")).unwrap().count(),
                0
            );
            assert!(!dir.path().join("object").join("fs-a.db").exists());
            // 快照区里别的东西：目录和读不懂的名字不列出。
            fs::create_dir(dir.path().join("metadata").join("sub")).unwrap();
            fs::write(dir.path().join("metadata").join(".hidden"), b"x").unwrap();
            assert_eq!(s.list_snapshots().unwrap(), ["fs-a.db"]);
            // 不合法的名字不能逃出快照区。
            assert!(matches!(
                s.put_snapshot("../escape", &mut &b"x"[..], 1),
                Err(StorageError::NeedsAttention(_))
            ));
            assert!(!dir.path().join("escape").exists());
            s.delete_snapshot("fs-a.db").unwrap();
            assert_eq!(s.delete_snapshot("fs-a.db"), Err(StorageError::NotFound));
            assert_eq!(
                s.get_snapshot("fs-a.db", &mut Vec::new()),
                Err(StorageError::NotFound)
            );
        }
    }

    #[test]
    fn round_trip_and_layout() {
        let (dir, s) = fresh();
        s.put(oid(0xab), b"hello").unwrap();
        assert_eq!(s.get(oid(0xab)).unwrap(), b"hello");
        let name = hex(&[0xab; 16]);
        let path = dir.path().join("object").join("ab").join(&name);
        assert!(path.is_file(), "{path:?}");
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&path).unwrap().permissions())
                & 0o777,
            0o600
        );
        // 写完之后 incoming 里不留文件。
        assert_eq!(
            fs::read_dir(dir.path().join("incoming")).unwrap().count(),
            0
        );
        s.delete(oid(0xab)).unwrap();
        assert_eq!(s.get(oid(0xab)), Err(StorageError::NotFound));
    }

    #[test]
    fn put_is_create_only_and_leaves_nothing_behind() {
        let (dir, s) = fresh();
        s.put(oid(1), b"first").unwrap();
        assert_eq!(s.put(oid(1), b"second"), Err(StorageError::AlreadyExists));
        assert_eq!(s.get(oid(1)).unwrap(), b"first");
        assert_eq!(
            fs::read_dir(dir.path().join("incoming")).unwrap().count(),
            0
        );
    }

    #[test]
    fn rename_mode_behaves_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[("link", "rename")]).unwrap();
        s.init(lid(1)).unwrap();
        s.put(oid(1), b"first").unwrap();
        assert_eq!(s.put(oid(1), b"second"), Err(StorageError::AlreadyExists));
        assert_eq!(s.get(oid(1)).unwrap(), b"first");
        assert_eq!(
            fs::read_dir(dir.path().join("incoming")).unwrap().count(),
            0
        );
    }

    #[test]
    fn a_read_only_instance_reads_and_never_writes() {
        let (dir, s) = fresh();
        s.put(oid(1), b"x").unwrap();
        s.put_snapshot("fs-a.db", &mut &b"snap"[..], 4).unwrap();
        // 另一个实例正拿着锁也读得到。
        let ro = LocalStore::read_only(dir.path()).unwrap();
        assert!(ro.in_use());
        assert_eq!(ro.identity().unwrap(), Some(lid(1)));
        assert_eq!(ro.get(oid(1)).unwrap(), b"x");
        assert_eq!(ro.list_snapshots().unwrap(), ["fs-a.db"]);
        assert_eq!(ro.put(oid(2), b"y"), Err(StorageError::ReadOnly));
        assert_eq!(ro.delete(oid(1)), Err(StorageError::ReadOnly));
        assert_eq!(ro.delete_snapshot("fs-a.db"), Err(StorageError::ReadOnly));
        assert_eq!(
            ro.put_snapshot("fs-b.db", &mut &b"y"[..], 1),
            Err(StorageError::ReadOnly)
        );
        assert_eq!(ro.init(lid(2)), Err(StorageError::ReadOnly));
        s.close().unwrap();
        assert!(!ro.in_use());
        let plain = tempfile::tempdir().unwrap();
        let ro = LocalStore::read_only(plain.path()).unwrap();
        assert!(!ro.in_use());
        assert_eq!(ro.identity().unwrap(), None);
        assert!(ro.list_snapshots().unwrap().is_empty());
        assert_eq!(fs::read_dir(plain.path()).unwrap().count(), 0);
    }

    #[test]
    fn identity_is_written_once() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        assert_eq!(s.identity().unwrap(), None);
        s.init(lid(7)).unwrap();
        assert_eq!(s.identity().unwrap(), Some(lid(7)));
        assert_eq!(s.init(lid(8)), Err(StorageError::AlreadyExists));
        s.close().unwrap();
        // 重新接入读到同一个标记。
        let again = open(dir.path(), &[]).unwrap();
        assert_eq!(again.identity().unwrap(), Some(lid(7)));
        // 核对过才能存取：不是记录里的那个时拒绝。
        assert!(again.put(oid(1), b"x").is_err());
        assert_eq!(again.claim(lid(8)), Err(StorageError::IdentityMismatch));
        again.claim(lid(7)).unwrap();
        again.put(oid(1), b"x").unwrap();
    }

    /// 目录已经是别人的存储位置：新建不成之后，这个实例还是什么也不能动，也不占着锁。
    #[test]
    fn a_refused_init_leaves_the_instance_without_any_rights() {
        let (dir, first) = fresh();
        first.put(oid(1), b"theirs").unwrap();
        first.close().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        assert_eq!(s.init(lid(2)), Err(StorageError::AlreadyExists));
        assert!(s.put(oid(2), b"x").is_err());
        assert!(s.delete(oid(1)).is_err());
        assert!(s.get(oid(1)).is_err());
        let owner = open(dir.path(), &[]).unwrap();
        owner.claim(lid(1)).unwrap();
        assert_eq!(owner.get(oid(1)).unwrap(), b"theirs");
    }

    #[test]
    fn second_instance_is_refused_until_the_first_closes() {
        let dir = tempfile::tempdir().unwrap();
        let first = open(dir.path(), &[]).unwrap();
        first.init(lid(1)).unwrap();
        let second = open(dir.path(), &[]).unwrap();
        assert!(matches!(second.claim(lid(1)), Err(StorageError::Busy(_))));
        first.close().unwrap();
        second.claim(lid(1)).unwrap();
    }

    #[test]
    fn closed_store_is_unavailable() {
        let (_dir, s) = fresh();
        s.close().unwrap();
        assert_eq!(s.get(oid(1)), Err(StorageError::Unavailable));
        assert_eq!(s.put(oid(1), b"x"), Err(StorageError::Unavailable));
    }

    #[test]
    fn leftovers_in_incoming_are_removed_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        s.init(lid(1)).unwrap();
        s.close().unwrap();
        let incoming = dir.path().join("incoming");
        let ours = [
            incoming.join(format!("filestore-object.{}", "0a".repeat(16))),
            incoming.join(format!("filestore-snapshot.{}", "0a".repeat(16))),
        ];
        // 不是驱动自己起的名字：别人放进来的，不动。
        let theirs = [
            incoming.join("photo.jpg"),
            incoming.join("snapshot.zip"),
            // 日期、校验和起的名字。
            incoming.join("snapshot.20261222"),
            incoming.join("filestore-snapshot.20261222"),
            incoming.join(format!("{}.20261222", "ab".repeat(16))),
            incoming.join(format!("filestore-backup.{}", "0a".repeat(16))),
        ];
        for p in ours.iter().chain(&theirs) {
            fs::write(p, b"half written").unwrap();
        }
        let s = open(dir.path(), &[]).unwrap();
        assert!(ours.iter().all(|p| p.exists()), "核对之前不清理");
        s.claim(lid(1)).unwrap();
        for p in &theirs {
            assert!(p.exists(), "删掉了 {}", p.display());
        }
        assert!(ours.iter().all(|p| !p.exists()));
        // 大写的也不认。只比名字：macOS 和 Windows 的文件名不分大小写，放不下只差大小写的两个文件。
        assert!(!is_temp_name(&format!(
            "filestore-object.{}",
            "0A".repeat(16)
        )));
    }

    /// 写入时用的名字就是清理认的名字：写到一半崩溃留下的才清得掉。
    #[test]
    fn what_a_write_leaves_in_incoming_has_a_name_that_is_cleaned() {
        struct Look(PathBuf, Vec<String>);
        impl Read for Look {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                let names = fs::read_dir(&self.0)?.flatten();
                self.1
                    .extend(names.map(|e| e.file_name().to_str().unwrap().to_string()));
                Ok(0)
            }
        }
        let (dir, s) = fresh();
        let mut look = Look(dir.path().join("incoming"), Vec::new());
        s.put_snapshot("fs-a.db", &mut look, 0).unwrap();
        assert_eq!(look.1.len(), 1);
        assert!(is_temp_name(&look.1[0]), "{}", look.1[0]);
        assert!(is_temp_name(&temp_name(OBJECT)));
    }

    #[test]
    fn opening_a_directory_that_is_not_a_storage_location_changes_nothing_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("incoming").join("photo.jpg");
        fs::create_dir(dir.path().join("incoming")).unwrap();
        fs::write(&photo, b"mine").unwrap();
        let s = open(dir.path(), &[]).unwrap();
        assert_eq!(s.identity().unwrap(), None);
        assert_eq!(fs::read(&photo).unwrap(), b"mine");
        assert!(!dir.path().join(".lock").exists());
        // 还不是存储位置：不收数据。
        assert!(s.put(oid(1), b"x").is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        // 明确添加之后才锁住、写标记；用户原来的文件还在，之后再打开也不删。
        s.init(lid(1)).unwrap();
        s.put(oid(1), b"x").unwrap();
        s.close().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        s.claim(lid(1)).unwrap();
        assert_eq!(s.get(oid(1)).unwrap(), b"x");
        assert_eq!(fs::read(&photo).unwrap(), b"mine");
    }

    // Windows 不允许改名正被占用的目录，也拿不到设备号。
    #[cfg(unix)]
    #[test]
    fn a_vanished_directory_is_unavailable_not_missing() {
        let (dir, s) = fresh();
        s.put(oid(1), b"x").unwrap();
        let moved = dir.path().with_extension("moved");
        fs::rename(dir.path(), &moved).unwrap();
        assert_eq!(s.get(oid(1)), Err(StorageError::Unavailable));
        assert_eq!(s.put(oid(2), b"y"), Err(StorageError::Unavailable));
        assert_eq!(s.stat(), Err(StorageError::Unavailable));
        fs::rename(&moved, dir.path()).unwrap();
        assert_eq!(s.get(oid(1)).unwrap(), b"x");
    }

    /// 写到一半目录被移走：写入失败，原来的路径上不留下空架子，目录挪得回来、照样能用。
    #[cfg(unix)]
    #[test]
    fn a_write_never_recreates_a_directory_that_was_moved_away() {
        /// 读第一次时把存储位置的目录移走。
        struct MoveAway(PathBuf, PathBuf);
        impl Read for MoveAway {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                if self.0.exists() {
                    fs::rename(&self.0, &self.1)?;
                }
                Ok(0)
            }
        }
        for link in ["hardlink", "rename"] {
            let outer = tempfile::tempdir().unwrap();
            let (root, moved) = (outer.path().join("disk"), outer.path().join("moved"));
            fs::create_dir(&root).unwrap();
            let s = open(&root, &[("link", link)]).unwrap();
            s.init(lid(1)).unwrap();
            // 快照第一次写时要建 `metadata/`：正好在移走之后。
            let mut src = MoveAway(root.clone(), moved.clone());
            assert_eq!(
                s.put_snapshot("fs-a.db", &mut src, 0),
                Err(StorageError::Unavailable)
            );
            assert!(!root.exists(), "{link}：把移走的目录又建了出来");
            assert_eq!(s.put(oid(1), b"x"), Err(StorageError::Unavailable));
            assert!(!root.exists(), "{link}");
            fs::rename(&moved, &root).unwrap();
            s.put(oid(1), b"x").unwrap();
            s.put_snapshot("fs-a.db", &mut &b"y"[..], 1).unwrap();
        }
    }

    #[test]
    fn directories_are_made_level_by_level_but_never_the_root_itself() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("disk");
        let sub = Path::new("object").join("ab");
        let e = make_dir(&root, &sub).unwrap_err();
        assert_eq!(classify(&e), StorageError::Unavailable);
        assert!(!root.exists());
        fs::create_dir(&root).unwrap();
        make_dir(&root, &sub).unwrap();
        make_dir(&root, &sub).unwrap();
        assert!(root.join(&sub).is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn too_many_open_files_is_about_this_process_not_the_location() {
        for code in [
            rustix::io::Errno::MFILE.raw_os_error(),
            rustix::io::Errno::NFILE.raw_os_error(),
        ] {
            let e = classify(&io::Error::from_raw_os_error(code));
            assert!(matches!(e, StorageError::ProcessLimit(_)), "{e:?}");
        }
        let e = classify(&io::Error::from_raw_os_error(
            rustix::io::Errno::IO.raw_os_error(),
        ));
        assert!(matches!(e, StorageError::Transient(_)), "{e:?}");
    }

    /// 说不说得出要看文件系统；说得出的，两个 object 不会在同一个地方，问了也不改变什么。
    #[test]
    fn the_position_on_the_disk_is_told_where_the_file_system_can() {
        let (_dir, s) = fresh();
        s.put(oid(1), &[1; 9000]).unwrap();
        s.put(oid(2), &[2; 9000]).unwrap();
        let (a, b) = (s.position(oid(1)), s.position(oid(2)));
        assert_eq!(a.is_some(), b.is_some());
        assert!(a.is_none() || a != b);
        assert_eq!(s.position(oid(1)), a);
        assert_eq!(s.position(oid(3)), None);
        assert_eq!(s.get(oid(1)).unwrap(), [1; 9000]);
    }

    #[test]
    fn stat_reports_real_space() {
        let (_dir, s) = fresh();
        let st = s.stat().unwrap();
        assert!(st.total.unwrap() > 0);
        assert!(st.free.unwrap() <= st.total.unwrap());
        // 同一个文件系统上的另一个目录：标识相同。
        let (_other, t) = fresh();
        assert!(st.filesystem.is_some());
        assert_eq!(t.stat().unwrap().filesystem, st.filesystem);
    }

    #[test]
    fn check_validates_config() {
        let dir = tempfile::tempdir().unwrap();
        let d = LocalDirDriver;
        let ok = Config::new().with("path", dir.path().to_str().unwrap());
        assert!(d.check(&ok).is_ok());
        assert!(d.check(&Config::new()).is_err());
        assert!(
            d.check(&Config::new().with("path", "/no/such/dir/at/all"))
                .is_err()
        );
        let file = dir.path().join("a_file");
        fs::write(&file, b"x").unwrap();
        assert!(
            d.check(&Config::new().with("path", file.to_str().unwrap()))
                .is_err()
        );
        assert!(d.check(&ok.clone().with("link", "magic")).is_err());
        assert!(d.check(&ok.with("max_object_size", "big")).is_err());
        // 检查不会在目录里留下任何东西。
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn limits_follow_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[("max_object_size", "1000")]).unwrap();
        assert_eq!(s.limits().max, 1000);
    }

    #[test]
    fn concurrent_puts_of_one_id_have_one_winner() {
        let (_dir, s) = fresh();
        let s: Arc<dyn ObjectStore> = Arc::from(s);
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || s.put(oid(1), &[i as u8]))
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter(|r| r.is_err())
                .all(|r| *r == Err(StorageError::AlreadyExists))
        );
    }

    #[test]
    fn matches_the_reference_model() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config as PConfig, TestRunner};
        let dir = tempfile::tempdir().unwrap();
        let counter = std::cell::Cell::new(0u32);
        let mut runner = TestRunner::new(PConfig::with_cases(40));
        runner
            .run(
                &crate::testkit::object_store::actions_strategy(),
                |actions| {
                    // 每个用例用自己的子目录，互不影响。
                    counter.set(counter.get() + 1);
                    let sub = dir.path().join(format!("case{}", counter.get()));
                    fs::create_dir(&sub).unwrap();
                    let mode = if counter.get().is_multiple_of(2) {
                        "rename"
                    } else {
                        "hardlink"
                    };
                    let store = open(&sub, &[("link", mode)]).unwrap();
                    store.init(lid(1)).unwrap();
                    crate::testkit::object_store::run_actions(store.as_ref(), &actions)
                        .map_err(TestCaseError::fail)
                },
            )
            .unwrap();
    }
}
