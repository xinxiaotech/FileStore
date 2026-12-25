//! 平台相关的几件事：新建的文件和目录只有属主能访问（Windows 上不设权限位）、设备号、目录落盘、
//! 可用空间、文件在盘上哪里。

use std::fs::{DirBuilder, Metadata, OpenOptions};
use std::io;
use std::path::Path;
use std::time::Duration;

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

/// Windows 上拒绝了、多半过一会儿就行的：文件正被删掉（名字要到都关掉了才没有），或者被别的程序（杀毒、索引、
/// 备份）占着。正被删掉的和真的没有权限是同一个错误，分不开，所以只等一会儿，见 [`patiently`]。
pub fn is_passing(e: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED，ERROR_SHARING_VIOLATION，ERROR_LOCK_VIOLATION，ERROR_DELETE_PENDING
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33 | 303))
}

/// 做 `op`，碰到 `passing` 说会过去的错误时等一会儿（用 `pause`）再做，一共不到十分之一秒。
pub fn patiently_if<T>(
    passing: impl Fn(&io::Error) -> bool,
    pause: impl Fn(Duration),
    mut op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    for wait in [1, 5, 20, 60] {
        match op() {
            Err(e) if passing(&e) => pause(Duration::from_millis(wait)),
            r => return r,
        }
    }
    op()
}

/// 同上，会过去的是 [`is_passing`] 说的那些；别的系统上就是做一次。
pub fn patiently<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    patiently_if(is_passing, std::thread::sleep, op)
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

/// 同 [`skip_cache`]，只管从 `at` 起的 `len` 字节；返回做没做到。Linux 上按整页丢，两头不满一页的也丢。
pub fn skip_cache_of(f: &std::fs::File, at: u64, len: u64) -> bool {
    #[cfg(target_os = "linux")]
    {
        const PAGE: u64 = 1 << 16;
        let from = at / PAGE * PAGE;
        let len = std::num::NonZeroU64::new((at + len).next_multiple_of(PAGE) - from);
        rustix::fs::fadvise(f, from, len, rustix::fs::Advice::DontNeed).is_ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (at, len);
        skip_cache(f);
        false
    }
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

/// 目录是不是经 FUSE 挂载的：可能是网盘，也可能是本机的盘（例如 ntfs-3g 挂载的 NTFS）。只在 Linux 上
/// 分得出，别的系统上算不是。
pub fn on_fuse(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        rustix::fs::statfs(path).is_ok_and(|s| s.f_type as u32 == 0x6573_5546)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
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
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) };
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

/// `path` 所在的盘的可用空间。
pub fn disk_free(path: &Path) -> io::Result<u64> {
    Ok(space(path)?.1)
}
