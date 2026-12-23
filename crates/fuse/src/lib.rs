//! 把命名层挂载成 FUSE 文件系统。
//!
//! 内核通过 inode 编号访问：根目录编号 1，与命名层一致。读目录的偏移是目录项的位置
//! （见 [`Fs::readdir_from`]），不依赖这一次打开。每次 `flush`（对应应用的 close）和 `fsync` 都把数据刷出。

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
    AccessFlags, Config, Errno, FileAttr, FileHandle, FileType, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request, SessionACL,
    TimeOrNow, WriteFlags,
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

/// 挂载选项。
#[derive(Clone, Default)]
pub struct MountOptions {
    /// 让其他用户也能访问（需要 /etc/fuse.conf 里启用 user_allow_other，除非以超级用户运行）。
    pub allow_other: bool,
    pub read_only: bool,
    /// 文件一直打开着时，在别处改了的内容也马上读得到；只读的挂载总是这样。只在 Linux 上有。
    ///
    /// 平常不开：内核只看修改时间变没变，不分是谁改的，自己每写一次，这个文件缓存着的内容也全部作废。
    pub fresh_contents: bool,
    /// 挂载文件系统里的哪个目录（inode 号）；0 表示整个文件系统。
    pub root: u64,
}

fn config(o: &MountOptions) -> Config {
    let mut cfg = Config::default();
    cfg.mount_options = vec![
        MountOption::FSName("filestore".into()),
        MountOption::Subtype("filestore".into()),
        // 权限由内核查，不能去掉：见 [`CHECKED_BY_KERNEL`]。
        MountOption::DefaultPermissions,
    ];
    if o.read_only {
        cfg.mount_options.push(MountOption::RO);
    }
    if o.allow_other {
        cfg.acl = SessionACL::All;
    }
    cfg.n_threads = Some(4);
    cfg
}

/// 挂载并阻塞，直到被卸载（例如 `fusermount3 -u`）。
pub fn mount(fs: Arc<Fs>, mountpoint: &Path, allow_other: bool) -> std::io::Result<()> {
    let opts = MountOptions {
        allow_other,
        ..Default::default()
    };
    fuser::mount(FuseFs::new(fs.clone()), mountpoint, &config(&opts))?;
    fs.flush_all();
    Ok(())
}

/// 一个在后台运行的挂载。
pub struct Mounted {
    session: Option<fuser::BackgroundSession>,
    fs: Arc<Fs>,
    mountpoint: std::path::PathBuf,
    detacher: Detacher,
}

/// 只撤挂载点、别的什么也不管的句柄：进程马上要直接退出时用。见 [`Detacher::detach`]。
#[derive(Clone)]
pub struct Detacher(Arc<Detach>);

struct Detach {
    /// 挂载之前就解析好的挂载点：之后不用再去访问它，它的会话可能已经没有线程能回答了。
    path: std::path::PathBuf,
    /// 系统给这个挂载的标识，认出同一个目录上现在的是不是它；看不到时是 `None`。
    id: Option<String>,
    /// 已经卸载、放手，或者会话已经结束（在外面被卸载了）。标识会马上被系统给下一个挂载用，所以光看
    /// 标识不够。
    gone: Arc<AtomicBool>,
}

impl Detacher {
    /// 挂载点，挂载时解析好的。
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// 会话结束了：挂载已经不在，这个目录上再有什么都不是它。
    pub fn ended(&self) -> bool {
        self.0.gone.load(Ordering::SeqCst)
    }

    /// 请系统撤掉挂载点，不等会话结束，不写出数据；正被使用的，让它先从目录树上消失（macOS 上
    /// 强制卸载）。挂载点上现在的不是这个挂载时什么也不做。最多等 `limit`。
    ///
    /// 正被使用、里面又挂着别的文件系统时不撤，返回它们的挂载点：撤掉会把它们一起撤掉。`siblings` 是
    /// 同一个进程的全部挂载，它们反正都要没了，挂在里面不算。
    pub fn detach(
        &self,
        limit: Duration,
        siblings: &[Detacher],
    ) -> std::io::Result<Vec<std::path::PathBuf>> {
        let d = &*self.0;
        let ours = || !d.gone.load(Ordering::SeqCst) && mount_id(&d.path) == d.id && d.id.is_some();
        if !ours() {
            return Ok(vec![]);
        }
        #[cfg(target_os = "linux")]
        let busy = ["-u", "-z"].as_slice();
        #[cfg(target_os = "macos")]
        let busy = ["-f"].as_slice();
        if umount_command(&d.path, UNMOUNT, limit / 2).is_ok() || !ours() {
            return Ok(vec![]);
        }
        let sibling = |m: &Below| {
            let same = |s: &Detacher| s.0.path == m.path && s.0.id.as_ref() == Some(&m.id);
            siblings.iter().any(same)
        };
        let mut below = mounts_below(&d.path);
        below.retain(|m| !sibling(m));
        if below.is_empty() {
            umount_command(&d.path, busy, limit / 2)?;
        }
        Ok(below.into_iter().map(|m| m.path).collect())
    }
}

/// 挂载并立即返回；同一个进程里可以同时有多个挂载，共用同一个文件系统。
pub fn spawn(fs: Arc<Fs>, mountpoint: &Path, opts: &MountOptions) -> std::io::Result<Mounted> {
    let root = if opts.root == 0 { 1 } else { opts.root };
    let path = std::fs::canonicalize(mountpoint)?;
    let mut front = FuseFs::with_root(fs.clone(), root);
    front.fresh_contents = opts.fresh_contents || opts.read_only;
    let gone = front.gone.clone();
    #[cfg(target_os = "linux")]
    let watch = front.watch.clone();
    let session = fuser::spawn_mount(front, mountpoint, &config(opts))?;
    #[cfg(target_os = "linux")]
    tell_kernel(session.notifier(), watch, root)?;
    Ok(Mounted {
        session: Some(session),
        fs,
        mountpoint: mountpoint.to_path_buf(),
        detacher: Detacher(Arc::new(Detach {
            id: mount_id(&path),
            path,
            gone,
        })),
    })
}

/// 起一个线程，把在别处改了的 inode 告诉这个挂载的内核，让它丢掉缓存的属性，下次用到时重新来取；挂载
/// 结束时线程也结束。
///
/// 不在处理请求的线程里做：内核处理通知时可能要等正在进行的请求。
///
/// 只丢属性，这不用等任何请求。改了的名字不通知（最多过 [`TTL`] 看得到），因为没有稳妥的办法：
/// 单独作废一个名字，内核要先拿目录的锁，锁可能正被等着本进程答复的程序拿着，这个等待打断不了，这时
/// 本进程被强杀就收不走，挂载断不开，那个程序也一直等下去；让全部名字一起过期的，会把挂在里面的别的
/// 文件系统撤掉。
///
/// 文件内容也不在这里作废：内核要先拿到缓存着的每一页的锁，正在读的页要等本进程答复才放开，等待同样
/// 打断不了。答复不了的时候（存储位置没有回应、还没轮到）本进程被强杀，这个线程收不走，挂载断不开，
/// 等着的程序也一直等下去（试过）。[`MountOptions::fresh_contents`] 换一头来做：这里照常只丢属性，
/// 读文件的程序读之前重新取，看到修改时间变了，由它自己丢掉旧的内容；本进程从不等，没了也只是它收到错误。
///
/// 只在 Linux 上做：macFUSE 没有核对过，那里命名层自己再查一遍权限。
#[cfg(target_os = "linux")]
fn tell_kernel(notifier: fuser::Notifier, watch: Arc<Watch>, root: u64) -> std::io::Result<()> {
    std::thread::Builder::new().spawn(move || {
        while let Some(changed) = watch.wait() {
            for ino in changed {
                let ino = match ino {
                    i if i == root => 1,
                    // 整个文件系统的根不在这个挂载里，它的编号在这里是别的目录。
                    1 => continue,
                    i => i,
                };
                // 失败了也没有关系：缓存很快自己过期。
                let _ = notifier.inval_inode(INodeNo(ino), -1, 0);
            }
        }
    })?;
    Ok(())
}

impl Mounted {
    pub fn detacher(&self) -> Detacher {
        self.detacher.clone()
    }

    /// 卸载，并把没刷出的数据写出去。挂载点正忙（有程序在里面）时返回错误，挂载保持原样，
    /// 之后可以再试。
    pub fn unmount(&mut self) -> std::io::Result<()> {
        // 先让系统卸载：失败时挂载和这个句柄都还在，不会丢掉对它的控制。
        system_unmount(&self.mountpoint)?;
        self.detacher.0.gone.store(true, Ordering::SeqCst);
        // 内核那边已经断开，会话线程随之结束；丢掉句柄时它会再试一次卸载，那次会失败，无妨。
        self.session.take();
        self.fs.flush_all();
        Ok(())
    }

    /// 挂载已经被外部卸载了：放手，不再卸载。丢掉句柄会按路径再卸载一次，可那时挂在这个
    /// 目录上的可能已经是别的文件系统（macOS 上总会卸；Linux 上懒卸载后还有程序开着里面的
    /// 东西时也会卸）。所以这里不让它运行收尾：会话线程等内核连接断开后自己结束，结束时把
    /// 没刷出的数据写出去；留下的只有一个设备句柄和一点内存，到进程退出为止。
    pub fn abandon(mut self) {
        self.detacher.0.gone.store(true, Ordering::SeqCst);
        std::mem::forget(self.session.take());
    }
}

/// 系统的卸载命令，和平常卸载时的参数。
#[cfg(target_os = "linux")]
const PROG: &str = "fusermount3";
#[cfg(target_os = "linux")]
const UNMOUNT: &[&str] = &["-u"];
#[cfg(target_os = "macos")]
const PROG: &str = "umount";
#[cfg(target_os = "macos")]
const UNMOUNT: &[&str] = &[];

/// 在专门的线程里运行外部命令，等它做完，返回它的结果。
///
/// 存储位置里打开着的文件（例如锁文件）会跟着文件描述符表复制给子进程，子进程开始运行程序之前要把
/// 它们关掉；所在的用户态文件系统或网络文件系统没有回应时，这一步就卡住，卸载命令根本没有运行。
/// 所以运行命令的线程用自己的描述符表，里面只有标准输入输出。
fn run_clean<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let job: Job = Box::new(move || {
        let _ = tx.send(f());
    });
    clean_threads()
        .lock()
        .unwrap()
        .send(job)
        .expect("专门的线程不会退出");
    rx.recv().expect("命令的线程没有正常结束")
}

/// 告诉内核：别的程序写的数据要靠这个进程才能落盘，它要内存时不要让它反过来等那些数据写完。
///
/// 内核腾内存时会让要内存的进程等脏数据写出去。同一台机器上又挂着经 NFS 导出的这个文件系统时，
/// 那些脏数据正等着本进程处理，就互相等住了。只对调用它的线程和它之后起的线程有效，所以要最先做。
/// 需要 `CAP_SYS_RESOURCE`（root 有）；没有时做不成，照常运行，不提示：只有上面那种用法才需要它。
#[cfg(target_os = "linux")]
fn declare_io_flusher() {
    // `linux/prctl.h` 里的 PR_SET_IO_FLUSHER，Linux 5.6 起有；更早的内核返回错误。
    const PR_SET_IO_FLUSHER: libc::c_int = 57;
    // SAFETY: 只改本线程的一个标志，没有指针参数。
    unsafe { libc::prctl(PR_SET_IO_FLUSHER, 1, 0, 0, 0) };
}

/// 常驻进程一启动就调用，在起别的线程、接入存储位置之前：声明自己替别人写数据（见
/// [`declare_io_flusher`]），准备好运行卸载命令的线程（见 [`run_clean`]；接入存储位置之后再准备，
/// 已经打开的文件要先从新的描述符表里关掉，照样会卡住）。
pub fn prepare() {
    #[cfg(target_os = "linux")]
    declare_io_flusher();
    run_clean(|| ());
}

type Job = Box<dyn FnOnce() + Send>;

fn clean_threads() -> &'static Mutex<std::sync::mpsc::Sender<Job>> {
    static THREADS: std::sync::OnceLock<Mutex<std::sync::mpsc::Sender<Job>>> =
        std::sync::OnceLock::new();
    THREADS.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::spawn(move || {
            #[cfg(target_os = "linux")]
            // SAFETY: 只让这个线程换用一张自己的描述符表，关掉新表里 3 以上的；它和它起的线程不用
            // 别处打开的描述符。做不成（旧内核）时照旧共用。
            unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    libc::CLOSE_RANGE_UNSHARE,
                );
            }
            // 每件事一个线程，用的是和这里同一张表。
            for job in rx {
                std::thread::spawn(job);
            }
        });
        Mutex::new(tx)
    })
}

/// 运行卸载命令，最多等 `limit`；等不到就结束它，算失败。
fn umount_command(path: &Path, args: &[&str], limit: Duration) -> std::io::Result<()> {
    let path = path.to_path_buf();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    run_clean(move || run_umount(&path, &args, limit))
}

fn run_umount(path: &Path, args: &[String], limit: Duration) -> std::io::Result<()> {
    let mut child = std::process::Command::new(PROG)
        .args(args)
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + limit;
    loop {
        if let Some(st) = child.try_wait()? {
            return if st.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!("{PROG} 没有成功：{st}")))
            };
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            return Err(std::io::Error::other(format!("{PROG} 没有回应")));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn system_unmount(path: &Path) -> std::io::Result<()> {
    let mut command = std::process::Command::new(PROG);
    command.args(UNMOUNT).arg(path);
    let out = run_clean(move || command.output())
        .map_err(|e| std::io::Error::new(e.kind(), format!("{PROG}：{e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

/// 这个路径现在是不是一个 FUSE 挂载点。以系统的实际状态为准：用户在外面卸载了，
/// 这里就变成 false。
#[cfg(target_os = "linux")]
pub fn is_mounted(mountpoint: &Path) -> bool {
    let Ok(want) = std::fs::canonicalize(mountpoint) else {
        // 路径已经访问不了：挂载点失效（例如进程被杀后留下的断开连接）也算没挂着。
        return false;
    };
    mounted_paths().contains(&want)
}

/// macOS：问系统这个路径所在文件系统的类型和挂载点，不去解析 `mount` 命令的文本。
/// macFUSE 的文件系统类型名里带 `fuse`（`macfuse` 或旧版的 `osxfuse`）。
#[cfg(target_os = "macos")]
pub fn is_mounted(mountpoint: &Path) -> bool {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    let Ok(want) = std::fs::canonicalize(mountpoint) else {
        return false;
    };
    let Ok(c) = CString::new(want.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `st` 是全零的普通结构体，`statfs` 只往里写；两个名字字段由系统保证以 NUL 结尾。
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(c.as_ptr(), &mut st) != 0 {
            return false;
        }
        let ty = CStr::from_ptr(st.f_fstypename.as_ptr()).to_string_lossy();
        let on = CStr::from_ptr(st.f_mntonname.as_ptr()).to_string_lossy();
        ty.contains("fuse") && std::path::Path::new(&*on) == want
    }
}

/// [`detach_dead`] 做了什么。
#[derive(Debug, PartialEq, Eq)]
pub enum Dead {
    /// 没有断开的旧挂载。
    None,
    /// 有，撤掉了。
    Detached,
    /// 有，但它下面还挂着这些：撤掉它会把它们一起撤掉，所以没有动。
    Covered(Vec<std::path::PathBuf>),
}

/// 挂载它的进程已经没了（被强杀、断电之外的崩溃），挂载点还留着、访问它只会报“没有连接”的，撤掉它。
/// 只撤本程序的：系统的挂载表里这个路径最上面的是本程序的挂载，**并且**已经断开；别的程序的、还有进程
/// 在服务的，都不动。里面又挂着别的文件系统的也不动：它们自己还好好的，可能正有程序在用。
pub fn detach_dead(mountpoint: &Path) -> std::io::Result<Dead> {
    // 断开的挂载点自己可能解析不了，上一级可以。
    let path = std::fs::canonicalize(mountpoint).or_else(|e| {
        match (mountpoint.parent(), mountpoint.file_name()) {
            (Some(dir), Some(name)) => Ok(std::fs::canonicalize(dir)?.join(name)),
            _ => Err(e),
        }
    })?;
    #[cfg(target_os = "linux")]
    let (dead, lazily) = ([libc::ENOTCONN].as_slice(), ["-u", "-z"].as_slice());
    #[cfg(target_os = "macos")]
    let (dead, lazily) = ([libc::ENOTCONN, libc::ENXIO].as_slice(), ["-f"].as_slice());
    let is_dead = || {
        std::fs::read_dir(&path)
            .err()
            .and_then(|e| e.raw_os_error())
            .is_some_and(|n| dead.contains(&n))
    };
    // 上几次都没有正常退出时可能叠着几层。
    let mut done = Dead::None;
    for _ in 0..16 {
        if !(is_dead() && is_ours(&path)) {
            break;
        }
        let below = mounts_below(&path);
        if !below.is_empty() {
            return Ok(Dead::Covered(below.into_iter().map(|m| m.path).collect()));
        }
        umount_command(&path, lazily, Duration::from_secs(5))?;
        done = Dead::Detached;
    }
    Ok(done)
}

/// 挂在一个挂载里面的另一个挂载，`id` 和 [`mount_id`] 给的是同一种标识。
#[derive(Debug, PartialEq, Eq)]
struct Below {
    path: std::path::PathBuf,
    id: String,
}

/// 挂在这个路径最上面的那个挂载里面的（包括更深的）。
#[cfg(target_os = "linux")]
fn mounts_below(path: &Path) -> Vec<Below> {
    std::fs::read_to_string("/proc/self/mountinfo").map_or(vec![], |t| below_in(&t, path))
}

/// 从 mountinfo 的内容里找，按“挂在哪个挂载里”找，不按路径：被盖在下面的不算。
#[cfg(target_os = "linux")]
fn below_in(mountinfo: &str, path: &Path) -> Vec<Below> {
    // 编号，上一级的编号，设备号，挂载点。
    let all: Vec<(&str, &str, &str, std::path::PathBuf)> = mountinfo
        .lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            let (id, parent, device) = (f.next()?, f.next()?, f.next()?);
            Some((id, parent, device, unescape(f.nth(1)?).into()))
        })
        .collect();
    let Some(top) = all.iter().rfind(|m| m.3 == path) else {
        return vec![];
    };
    let mut inside = vec![top.0];
    let mut out = Vec::new();
    let mut next = 0;
    while let Some(&id) = inside.get(next) {
        next += 1;
        for m in all.iter().filter(|m| m.1 == id && m.0 != id) {
            inside.push(m.0);
            out.push(Below {
                path: m.3.clone(),
                id: m.2.into(),
            });
        }
    }
    out
}

/// macOS：系统记着的挂载列表里，挂载点在这个路径下面的。
#[cfg(target_os = "macos")]
fn mounts_below(path: &Path) -> Vec<Below> {
    let all = mount_table().into_iter();
    all.filter(|(p, ..)| p != path && p.starts_with(path))
        .map(|(path, _, id)| Below { path, id })
        .collect()
}

/// 这个路径上最上面的是不是本程序的挂载。不访问这个路径本身。
fn is_ours(path: &Path) -> bool {
    let id = mount_id(path);
    // macOS 上的标识就是挂载的来源，任何 FUSE 文件系统都有。
    if cfg!(target_os = "macos") {
        id.as_deref() == Some("filestore")
    } else {
        id.is_some()
    }
}

/// 这个路径上现在最上面的挂载的标识；不是本程序的挂载时是 `None`。不访问这个路径本身。
#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> Option<String> {
    top_mount(&std::fs::read_to_string("/proc/self/mountinfo").ok()?, path)
}

/// macOS：列表按挂载的先后排，最后一个是最上面的。
#[cfg(target_os = "macos")]
fn mount_id(path: &Path) -> Option<String> {
    let (_, kind, from) = mount_table().into_iter().rfind(|m| m.0 == path)?;
    kind.contains("fuse").then_some(from)
}

/// macOS：问系统记着的挂载列表，不去访问它们。每一项是挂载点、类型和来源。
#[cfg(target_os = "macos")]
fn mount_table() -> Vec<(std::path::PathBuf, String, String)> {
    use std::ffi::CStr;
    // SAFETY: 第一次只问个数；第二次如实传入缓冲区的大小，系统只往里写，返回写了几项。
    unsafe {
        let n = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
        let room = usize::try_from(n).unwrap_or(0) + 8;
        let mut all: Vec<libc::statfs> = vec![std::mem::zeroed(); room];
        let size = (all.len() * size_of::<libc::statfs>()) as libc::c_int;
        let n = libc::getfsstat(all.as_mut_ptr(), size, libc::MNT_NOWAIT);
        all.truncate(usize::try_from(n).unwrap_or(0));
        let text = |s: *const libc::c_char| CStr::from_ptr(s).to_string_lossy().into_owned();
        all.iter()
            .map(|m| {
                (
                    text(m.f_mntonname.as_ptr()).into(),
                    text(m.f_fstypename.as_ptr()),
                    text(m.f_mntfromname.as_ptr()),
                )
            })
            .collect()
    }
}

/// mountinfo 里 `path` 上最后一个（最上面的）挂载的设备号；它不是本程序的挂载时是 `None`。
#[cfg(target_os = "linux")]
fn top_mount(mountinfo: &str, path: &Path) -> Option<String> {
    let at = |l: &&str| {
        l.split(' ')
            .nth(4)
            .is_some_and(|p| Path::new(&unescape(p)) == path)
    };
    let top = mountinfo.lines().rfind(at)?;
    if filestore_mounts(top).is_empty() {
        return None;
    }
    top.split(' ').nth(2).map(str::to_string)
}

#[cfg(target_os = "linux")]
fn mounted_paths() -> Vec<std::path::PathBuf> {
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return vec![];
    };
    filestore_mounts(&text)
}

/// 从 mountinfo 的内容里挑出本程序的挂载点。经 `fusermount` 挂载时文件系统类型是
/// `fuse.filestore`；有权限直接挂载时（例如 root）类型只是 `fuse`，要看来源是不是 `filestore`。
#[cfg(target_os = "linux")]
fn filestore_mounts(mountinfo: &str) -> Vec<std::path::PathBuf> {
    mountinfo
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            let dash = f.iter().position(|x| *x == "-")?;
            let fstype = *f.get(dash + 1)?;
            let source = *f.get(dash + 2)?;
            if !(fstype.starts_with("fuse.filestore") || fstype == "fuse" && source == "filestore")
            {
                return None;
            }
            Some(std::path::PathBuf::from(unescape(f.get(4)?)))
        })
        .collect()
}

/// mountinfo 里的空格、制表符等写成 `\040` 这样的八进制。
#[cfg(target_os = "linux")]
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8)
        {
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{Below, below_in, filestore_mounts, top_mount};
    use std::path::{Path, PathBuf};

    #[test]
    fn only_the_topmost_mount_on_a_path_counts_as_ours() {
        let ours = "87 29 0:45 / /mnt/a\\040b rw - fuse.filestore filestore rw\n";
        let other = "88 87 0:46 / /mnt/a\\040b rw - fuse.sshfs host: rw\n";
        let path = Path::new("/mnt/a b");
        assert_eq!(top_mount(ours, path).as_deref(), Some("0:45"));
        assert_eq!(top_mount(&format!("{ours}{other}"), path), None);
        assert_eq!(
            top_mount(&format!("{other}{ours}"), path).as_deref(),
            Some("0:45")
        );
        assert_eq!(top_mount(ours, Path::new("/mnt/a")), None);
    }

    #[test]
    fn only_what_is_mounted_inside_the_topmost_mount_counts_as_below() {
        let mountinfo = "\
20 1 0:1 / / rw - ext4 /dev/sda1 rw
30 20 0:2 / /mnt/a\\040b/hidden rw - tmpfs t rw
31 20 0:3 / /mnt/a\\040b rw - fuse filestore rw
32 31 0:4 / /mnt/a\\040b/in rw - tmpfs t rw
33 32 0:5 / /mnt/a\\040b/in/deep rw - tmpfs t rw
34 20 0:6 / /mnt/a\\040bc rw - tmpfs t rw
";
        let below = |p: &str| below_in(mountinfo, Path::new(p));
        let inside = [("/mnt/a b/in", "0:4"), ("/mnt/a b/in/deep", "0:5")].map(|(p, id)| Below {
            path: p.into(),
            id: id.into(),
        });
        assert_eq!(below("/mnt/a b"), inside);
        assert_eq!(below("/mnt/a bc"), vec![]);
        assert_eq!(below("/mnt"), vec![]);
    }

    #[test]
    fn finds_our_mounts_however_they_were_mounted() {
        let mountinfo = "\
36 29 0:31 / /home rw,relatime - ext4 /dev/sda2 rw
86 199 0:44 / /mnt/direct rw,nosuid,nodev,relatime - fuse filestore rw,user_id=0,group_id=0
87 29 0:45 / /mnt/via\\040helper rw,nosuid,nodev,relatime - fuse.filestore filestore rw,user_id=1000
88 29 0:46 / /mnt/other rw,nosuid,nodev,relatime - fuse sshfs#host: rw,user_id=1000
89 29 0:47 / /mnt/other2 rw,nosuid,nodev,relatime - fuse.sshfs host: rw,user_id=1000
";
        assert_eq!(
            filestore_mounts(mountinfo),
            vec![
                PathBuf::from("/mnt/direct"),
                PathBuf::from("/mnt/via helper")
            ]
        );
    }
}
