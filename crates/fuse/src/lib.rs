//! 把命名层挂载成 FUSE 文件系统。
//!
//! 内核通过 inode 编号访问：根目录编号 1，与命名层一致。读目录的偏移是目录项的位置
//! （见 [`Fs::readdir_from`]），不依赖这一次打开。每次 `flush`（对应应用的 close）和 `fsync` 都把数据刷出。

mod mount;
mod mount_table;

pub use mount::{Dead, Detacher, MountOptions, Mounted, detach_dead, mount, prepare, spawn};
pub use mount_table::is_mounted;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use filestore_core::clock::Timestamp;
use filestore_core::naming::{
    Attr, Ctx, DirEntry, Entry, Fs, FsError, Kind, RenameFlags as NameRenameFlags, SetAttr, Watch,
    XattrFlag,
};
use fuser::{
    AccessFlags, Errno, FileAttr, FileHandle, FileType, FopenFlags, Generation, INodeNo, LockOwner,
    OpenFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request, TimeOrNow, WriteFlags,
};

/// 内核缓存属性和目录项的时间：在别的入口（别的挂载、网页、命令行）做的修改，最多过这么久看得到。
const TTL: Duration = Duration::from_secs(1);
const BLOCK: u32 = 4096;
/// inode 的“代”，用来区分先后用过同一个编号的两个文件。编号从不重复使用，所以是个常数，
/// 重启之后也不变。
const GENERATION: Generation = Generation(0);

/// 读目录一次从元数据库取多少项。内核一次只要几十到几百项，剩下的留给下一次。
const DIR_BATCH: usize = 1000;

/// 打开的目录：从 `after` 这个位置往后取来、还没有读完的一批。
#[derive(Default)]
struct DirHandle {
    after: u64,
    entries: Vec<DirEntry>,
}

impl DirHandle {
    /// 位置 `offset` 之后的几项；手里没有接得上的是 `None`。
    fn rest(&self, offset: u64) -> Option<&[DirEntry]> {
        let last = self.entries.last()?.pos;
        if offset < self.after || offset >= last {
            return None;
        }
        Some(&self.entries[self.entries.partition_point(|e| e.pos <= offset)..])
    }
}

struct FileHandleState {
    written: bool,
}

pub struct FuseFs {
    fs: Arc<Fs>,
    /// 这个挂载的根对应文件系统里的哪个目录；整个文件系统就是根目录。
    root: u64,
    next_fh: AtomicU64,
    files: Mutex<HashMap<u64, FileHandleState>>,
    dirs: Mutex<HashMap<u64, DirHandle>>,
    /// 会话结束了：挂载已经不在（见 [`Detach::gone`]）。
    gone: Arc<AtomicBool>,
    /// 在别处改了的 inode，要告诉这个挂载的内核（见 [`tell_kernel`]）。
    watch: Arc<Watch>,
    /// 见 [`MountOptions::fresh_contents`]。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fresh_contents: bool,
}

impl Drop for FuseFs {
    fn drop(&mut self) {
        self.fs.unwatch(&self.watch);
    }
}

impl FuseFs {
    pub fn new(fs: Arc<Fs>) -> Self {
        Self::with_root(fs, 1)
    }

    /// 只暴露 `root` 这个目录以下的部分，它在挂载点上就是根目录。
    pub fn with_root(fs: Arc<Fs>, root: u64) -> Self {
        FuseFs {
            watch: fs.watch(),
            fs,
            root,
            next_fh: AtomicU64::new(1),
            files: Mutex::default(),
            dirs: Mutex::default(),
            gone: Arc::default(),
            fresh_contents: false,
        }
    }

    /// 内核的 inode 号换成文件系统里的：内核的根（1）是这个挂载的根目录。
    fn i(&self, n: INodeNo) -> u64 {
        if n.0 == 1 { self.root } else { n.0 }
    }

    /// 文件系统里的 inode 号换成给内核的。
    fn out(&self, ino: u64) -> u64 {
        if ino == self.root { 1 } else { ino }
    }

    /// 按内核给的编号找回一个 inode，或者它（目录）的上一级。只找得到这个挂载里的；不检查权限，
    /// 能这样问的只有内核里的导出代码，拿到之后的访问照常检查。
    fn by_number(&self, n: INodeNo, parent: bool) -> Result<Attr, FsError> {
        // 这个挂载的根目录给内核的编号总是 1，用别的编号来问的是以前按别的子目录挂载时留下的。
        if n.0 == self.root && self.root != 1 {
            return Err(FsError::NotFound);
        }
        let ino = self.i(n);
        if parent {
            self.fs.parent_by_number(self.root, ino)
        } else {
            self.fs.by_number(self.root, ino)
        }
    }

    fn attr(&self, a: &Attr) -> FileAttr {
        if self.fresh_contents {
            self.fs.shown(a);
        }
        let mut x = attr(a);
        x.ino = INodeNo(self.out(a.ino));
        x
    }

    fn fh(&self) -> u64 {
        self.next_fh.fetch_add(1, Ordering::Relaxed)
    }
}

/// 内核在把请求发过来之前已经查过权限，这里不再查。
///
/// 请求里只有 uid 和 gid，没有附加组，也没有调用者的内核权限；内核手里才是完整的身份（挂载时总是带
/// `default_permissions`，见 [`config`]），再按不完整的查一遍只会错拒靠附加组才有权限的人。附加组也不能
/// 从 `/proc/<pid>/status` 补：调用者在别的 PID 命名空间里时编号对不上，是内核里的 NFS 服务时那里写的
/// 是服务线程自己的，不是客户端的。
///
/// 代价：内核按它缓存的属性判断，在别的入口（网页、命令行）改的权限最多过 [`TTL`] 才对新的打开和按路径的
/// 访问生效。经已经打开的文件改属性时它不管缓存多旧，所以那时命名层再对一遍属主（见 [`Fs::setattr`]）。
///
/// 只在 Linux 上这样做；macFUSE 是不是查得同样全没有核对过，那里仍然再查一遍，附加组当作没有。
const CHECKED_BY_KERNEL: bool = cfg!(target_os = "linux");

impl FuseFs {
    fn ctx(&self, req: &Request) -> Ctx {
        Ctx {
            uid: req.uid().unwrap_or(0),
            gid: req.gid().unwrap_or(0),
            groups: vec![],
            owner: None,
            access_checked: CHECKED_BY_KERNEL,
            via: Some(self.watch.id()),
        }
    }

    /// 读写扩展属性用的身份：内核只对这几类名字查权限，别的（`system.`）留给文件系统查。
    fn ctx_xattr(&self, req: &Request, name: &str) -> Ctx {
        let by_kernel = ["user.", "trusted.", "security."];
        let mut c = self.ctx(req);
        c.access_checked &= by_kernel.iter().any(|p| name.starts_with(p));
        c
    }
}

// macOS 上同样的两个意思叫 RENAME_EXCL 和 RENAME_SWAP。
#[cfg(target_os = "macos")]
const NO_REPLACE: fuser::RenameFlags = fuser::RenameFlags::RENAME_EXCL;
#[cfg(target_os = "macos")]
const EXCHANGE: fuser::RenameFlags = fuser::RenameFlags::RENAME_SWAP;
#[cfg(not(target_os = "macos"))]
const NO_REPLACE: fuser::RenameFlags = fuser::RenameFlags::RENAME_NOREPLACE;
#[cfg(not(target_os = "macos"))]
const EXCHANGE: fuser::RenameFlags = fuser::RenameFlags::RENAME_EXCHANGE;

fn err(e: &FsError) -> Errno {
    Errno::from_i32(e.errno())
}

/// 按编号（而不是按名字）操作的错误：inode 已经不在了是 `ESTALE`。内核收到它会按名字重新找一次，
/// 真没有了再告诉程序“不存在”；经 NFS 访问的机器也据此知道手里的文件作废了。
fn gone(e: &FsError) -> Errno {
    match e {
        FsError::NotFound => Errno::ESTALE,
        e => err(e),
    }
}

fn time(t: Timestamp) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(t.0)
}

fn file_type(k: Kind) -> FileType {
    match k {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
        Kind::Fifo => FileType::NamedPipe,
        Kind::Socket => FileType::Socket,
        Kind::CharDev => FileType::CharDevice,
        Kind::BlockDev => FileType::BlockDevice,
    }
}

fn attr(a: &Attr) -> FileAttr {
    let more = Duration::from_nanos(a.time_nanos.into());
    FileAttr {
        ino: INodeNo(a.ino),
        size: a.length,
        blocks: a.length.div_ceil(512),
        atime: time(a.atime),
        mtime: time(a.mtime) + more,
        ctime: time(a.ctime) + more,
        crtime: time(a.ctime),
        kind: file_type(a.kind),
        perm: a.mode & 0o7777,
        nlink: a.nlink,
        uid: a.uid,
        gid: a.gid,
        rdev: a.rdev,
        blksize: BLOCK,
        flags: 0,
    }
}

fn name(s: &OsStr) -> Result<&str, Errno> {
    s.to_str().ok_or(Errno::EINVAL)
}

fn timestamp(t: TimeOrNow, now: Timestamp) -> Timestamp {
    match t {
        TimeOrNow::Now => now,
        TimeOrNow::SpecificTime(s) => Timestamp(
            s.duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        ),
    }
}

impl fuser::Filesystem for FuseFs {
    /// 声明能按编号找回 inode（见 [`FuseFs::by_number`]）。不声明时，内核里没有记录的编号一律算失效：
    /// 重启之后，经 NFS 访问的机器手里的文件和目录就全部作废，要重新挂载。
    #[cfg(target_os = "linux")]
    fn init(&mut self, _req: &Request, config: &mut fuser::KernelConfig) -> std::io::Result<()> {
        // 内核不支持时照常挂载，只是不能这样恢复。
        let _ = config.add_capabilities(fuser::InitFlags::FUSE_EXPORT_SUPPORT);
        if self.fresh_contents {
            // 内核每次读之前核对修改时间，变了就丢掉这个文件缓存着的内容（见 [`tell_kernel`]）。
            let _ = config.add_capabilities(fuser::InitFlags::FUSE_AUTO_INVAL_DATA);
        }
        Ok(())
    }

    fn lookup(&self, req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEntry) {
        // 平常走路径时 `.` 和 `..` 由内核处理，不会发到这里；发来的是按编号找回 inode。
        if n == "." || n == ".." {
            return match self.by_number(parent, n == "..") {
                Ok(a) => reply.entry(&TTL, &self.attr(&a), GENERATION),
                Err(e) => reply.error(gone(&e)),
            };
        }
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.lookup(&self.ctx(req), self.i(parent), n) {
            Ok(a) => reply.entry(&TTL, &self.attr(&a), GENERATION),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.fs.getattr(self.i(ino)) {
            Ok(a) => reply.attr(&TTL, &self.attr(&a)),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let now = Timestamp(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        );
        let set = SetAttr {
            // 通过文件句柄截断（ftruncate）：内核已经按打开时的模式放行。
            opened_for_write: fh.is_some() && size.is_some(),
            times_now: (atime.is_some() || mtime.is_some())
                && !matches!(atime, Some(TimeOrNow::SpecificTime(_)))
                && !matches!(mtime, Some(TimeOrNow::SpecificTime(_))),
            mode: mode.map(|m| (m & 0o7777) as u16),
            uid,
            gid,
            size,
            atime: atime.map(|t| timestamp(t, now)),
            mtime: mtime.map(|t| timestamp(t, now)),
        };
        // 内核为了清掉 setuid/setgid 位发来的只带模式的请求，不是用户的 chmod，不查所有者。
        let only_mode = set.mode.is_some()
            && set.uid.is_none()
            && set.gid.is_none()
            && set.size.is_none()
            && set.atime.is_none()
            && set.mtime.is_none();
        // 只是在清掉 setuid/setgid 位（内核写文件时发来的）：新模式等于现模式去掉这两位。
        let only_clears_priv_bits = only_mode
            && self.fs.getattr(self.i(ino)).is_ok_and(|cur| {
                let new = set.mode.unwrap_or(0);
                new != cur.mode && new == cur.mode & !0o6000
            });
        let c = if only_mode && (kill_suid_gid || only_clears_priv_bits) {
            Ctx {
                via: Some(self.watch.id()),
                ..Ctx::root()
            }
        } else {
            self.ctx(req)
        };
        match self.fs.setattr(&c, self.i(ino), &set) {
            Ok(a) => reply.attr(&TTL, &self.attr(&a)),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.fs.readlink(self.i(ino)) {
            Ok(t) => reply.data(t.as_bytes()),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        // S_IF* 在 macOS 上是 u16，Linux 上是 u32，所以这里的转换在 Linux 上是多余的。
        #[allow(clippy::unnecessary_cast)]
        let kind = match mode & libc::S_IFMT as u32 {
            m if m == libc::S_IFREG as u32 => Kind::File,
            m if m == libc::S_IFIFO as u32 => Kind::Fifo,
            m if m == libc::S_IFSOCK as u32 => Kind::Socket,
            m if m == libc::S_IFCHR as u32 => Kind::CharDev,
            m if m == libc::S_IFBLK as u32 => Kind::BlockDev,
            _ => return reply.error(Errno::EINVAL),
        };
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let (m, u) = ((mode & 0o7777) as u16, umask as u16);
        let r = if kind == Kind::File {
            self.fs.create(&self.ctx(req), self.i(parent), n, m, u)
        } else {
            self.fs
                .mknod(&self.ctx(req), self.i(parent), n, kind, m, u, rdev)
        };
        match r {
            Ok(a) => reply.entry(&TTL, &self.attr(&a), GENERATION),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.mkdir(
            &self.ctx(req),
            self.i(parent),
            n,
            (mode & 0o7777) as u16,
            umask as u16,
        ) {
            Ok(a) => reply.entry(&TTL, &self.attr(&a), GENERATION),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn unlink(&self, req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.unlink(&self.ctx(req), self.i(parent), n) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.rmdir(&self.ctx(req), self.i(parent), n) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let (n, t) = match (name(link_name), target.to_str()) {
            (Ok(n), Some(t)) => (n, t),
            _ => return reply.error(Errno::EINVAL),
        };
        match self.fs.symlink(&self.ctx(req), self.i(parent), n, t) {
            Ok(a) => reply.entry(&TTL, &self.attr(&a), GENERATION),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        n: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: fuser::RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        let (n, nn) = match (name(n), name(newname)) {
            (Ok(a), Ok(b)) => (a, b),
            _ => return reply.error(Errno::EINVAL),
        };
        let f = NameRenameFlags {
            no_replace: flags.contains(NO_REPLACE),
            exchange: flags.contains(EXCHANGE),
        };
        match self
            .fs
            .rename(&self.ctx(req), self.i(parent), n, self.i(newparent), nn, f)
        {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn link(
        &self,
        req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let n = match name(newname) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self
            .fs
            .link(&self.ctx(req), self.i(ino), self.i(newparent), n)
        {
            Ok(a) => reply.entry(&TTL, &self.attr(&a), GENERATION),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let acc = flags.0 & libc::O_ACCMODE;
        let (read, write) = (
            acc == libc::O_RDONLY || acc == libc::O_RDWR,
            acc != libc::O_RDONLY,
        );
        match self.fs.open(&self.ctx(req), self.i(ino), read, write) {
            Ok(()) => {
                let fh = self.fh();
                self.files
                    .lock()
                    .unwrap()
                    .insert(fh, FileHandleState { written: false });
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        _kill: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let c = self.ctx(req);
        let a = match self
            .fs
            .create(&c, self.i(parent), n, (mode & 0o7777) as u16, umask as u16)
        {
            Ok(a) => a,
            Err(e) => return reply.error(err(&e)),
        };
        // 刚创建的文件，权限位可能不允许创建者按请求的方式打开（例如只读权限的新文件）：
        // 按 POSIX，create 的打开不受新文件权限位限制，所以以超级用户身份登记打开。
        match self.fs.open(&Ctx::root(), a.ino, true, true) {
            Ok(()) => {
                let fh = self.fh();
                self.files
                    .lock()
                    .unwrap()
                    .insert(fh, FileHandleState { written: false });
                reply.created(
                    &TTL,
                    &self.attr(&a),
                    GENERATION,
                    FileHandle(fh),
                    FopenFlags::empty(),
                );
            }
            Err(e) => reply.error(err(&e)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.fs.read(self.i(ino), offset, size as u64) {
            Ok(d) => reply.data(&d),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn write(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _wf: WriteFlags,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.fs.write(&self.ctx(req), self.i(ino), offset, data) {
            Ok(()) => {
                if let Some(h) = self.files.lock().unwrap().get_mut(&fh.0) {
                    h.written = true;
                }
                reply.written(data.len() as u32);
            }
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _lock: LockOwner,
        reply: ReplyEmpty,
    ) {
        let written = self
            .files
            .lock()
            .unwrap()
            .get(&fh.0)
            .is_some_and(|h| h.written);
        if !written {
            return reply.ok();
        }
        match self.fs.flush(self.i(ino)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.fs.flush(self.i(ino)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.files.lock().unwrap().remove(&fh.0);
        match self.fs.close(self.i(ino)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn opendir(&self, req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        // 只确认是目录、能读（打开目录只需要读权限）。内容等读的时候再取：NFS 服务每次请求都重新打开、
        // 从上次的位置接着读，在这里取全部的话，目录越大每次请求越慢。
        match self.fs.readdir_from(&self.ctx(req), self.i(ino), 0, 0) {
            Ok(_) => {
                let fh = self.fh();
                self.dirs.lock().unwrap().insert(fh, DirHandle::default());
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        // 内核对同一个打开的目录一次只读一处；取元数据库时不占着整张表的锁。
        let Some(mut d) = self.dirs.lock().unwrap().get_mut(&fh.0).map(std::mem::take) else {
            return reply.error(Errno::EBADF);
        };
        let i = self.i(ino);
        let filled = (|| -> Result<(), FsError> {
            // 从头读（包括 rewinddir）要看到现在的样子。
            if offset == 0 {
                d = DirHandle::default();
            }
            // `.` 和 `..` 的位置是 1 和 2，目录项的都比它们大。
            if offset < 1 && reply.add(INodeNo(self.out(i)), 1, FileType::Directory, ".") {
                return Ok(());
            }
            if offset < 2 {
                let up = if i == self.root {
                    i
                } else {
                    self.fs.parent_of_dir(i)?
                };
                if reply.add(INodeNo(self.out(up)), 2, FileType::Directory, "..") {
                    return Ok(());
                }
            }
            let mut offset = offset.max(2);
            loop {
                if d.rest(offset).is_none() {
                    // 打开时查过权限了。
                    let entries = self.fs.readdir_from(&Ctx::root(), i, offset, DIR_BATCH)?;
                    if entries.is_empty() {
                        return Ok(());
                    }
                    d = DirHandle {
                        after: offset,
                        entries,
                    };
                }
                for e in d.rest(offset).unwrap_or_default() {
                    let ino = INodeNo(self.out(e.ino));
                    if reply.add(ino, e.pos, file_type(e.kind), &e.name) {
                        return Ok(());
                    }
                    offset = e.pos;
                }
            }
        })();
        if let Some(slot) = self.dirs.lock().unwrap().get_mut(&fh.0) {
            *slot = d;
        }
        match filled {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.dirs.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        match self.fs.statfs() {
            Ok((total, free, inodes)) => {
                let b = BLOCK as u64;
                reply.statfs(
                    total / b,
                    free / b,
                    free / b,
                    inodes + (free / b),
                    free / b,
                    BLOCK,
                    255,
                    BLOCK,
                );
            }
            Err(e) => reply.error(err(&e)),
        }
    }

    fn access(&self, _req: &Request, ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        // 权限由内核按 default_permissions 检查；这里只确认 inode 存在。
        match self.fs.getattr(self.i(ino)) {
            Ok(_) => reply.ok(),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn setxattr(
        &self,
        req: &Request,
        ino: INodeNo,
        n: &OsStr,
        value: &[u8],
        flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let flag = if flags & libc::XATTR_CREATE != 0 {
            XattrFlag::Create
        } else if flags & libc::XATTR_REPLACE != 0 {
            XattrFlag::Replace
        } else {
            XattrFlag::Any
        };
        match self.fs.set_xattr(
            &self.ctx_xattr(req, n),
            self.i(ino),
            n,
            value,
            flag,
            Entry::Mount,
        ) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn getxattr(&self, req: &Request, ino: INodeNo, n: &OsStr, size: u32, reply: ReplyXattr) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.get_xattr(&self.ctx_xattr(req, n), self.i(ino), n) {
            Ok(v) if size == 0 => reply.size(v.len() as u32),
            Ok(v) if v.len() <= size as usize => reply.data(&v),
            Ok(_) => reply.error(Errno::ERANGE),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        match self.fs.list_xattr(self.i(ino)) {
            Ok(names) => {
                let mut buf = Vec::new();
                for n in names {
                    buf.extend_from_slice(n.as_bytes());
                    buf.push(0);
                }
                if size == 0 {
                    reply.size(buf.len() as u32);
                } else if buf.len() <= size as usize {
                    reply.data(&buf);
                } else {
                    reply.error(Errno::ERANGE);
                }
            }
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn removexattr(&self, req: &Request, ino: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self
            .fs
            .remove_xattr(&self.ctx_xattr(req, n), self.i(ino), n)
        {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(gone(&e)),
        }
    }

    fn fallocate(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        _length: u64,
        _mode: i32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn destroy(&mut self) {
        self.gone.store(true, Ordering::SeqCst);
        // 卸载时把还没刷出的数据写出去。
        self.fs.flush_all();
    }
}
