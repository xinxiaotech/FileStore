//! 命名层：inode、目录项、属性、权限、扩展属性、打开的文件。设计见命名层文档。
//!
//! 每个修改元数据的操作在一个元数据库事务里完成。加锁顺序：打开文件表的锁，然后元数据库；
//! 不在持有元数据库连接时去取打开文件表的锁。

mod apply;
mod error;
mod ops;
pub mod path;
mod policy;
mod position;
mod rules;
pub(crate) use rules::dir_path;
mod tags;
mod watch;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::clock::{Clock, Timestamp};
use crate::data::{BlobId, DataError, DataLayer};
use crate::meta::Meta;

pub use apply::{
    ApplyGroup, ApplyItem, ApplyOutcome, ApplyPlan, ApplyReport, Selection, TagChange,
};
pub use policy::TagPolicy;
pub use rules::{
    NewFileRule, RuleCounts, RuleId, RuleLine, check_lines, extension_of, extensions_text,
    parse_extensions, parse_rule_tags,
};
pub use tags::{Entry, FileTag, RuleTag, TAG_XATTR_PREFIX, TagOrigin, TagSource};

pub use error::FsError;
pub use watch::Watch;

pub type Ino = u64;
pub const ROOT: Ino = 1;
pub const MAX_NAME: usize = 255;
pub const MAX_SYMLINK: usize = 4096;
const MAX_XATTR_VALUE: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Fifo,
    Socket,
    CharDev,
    BlockDev,
}

impl Kind {
    fn code(self) -> i64 {
        match self {
            Kind::File => 1,
            Kind::Dir => 2,
            Kind::Symlink => 3,
            Kind::Fifo => 4,
            Kind::Socket => 5,
            Kind::CharDev => 6,
            Kind::BlockDev => 7,
        }
    }

    fn from_code(c: i64) -> Result<Kind, FsError> {
        match c {
            1 => Ok(Kind::File),
            2 => Ok(Kind::Dir),
            3 => Ok(Kind::Symlink),
            4 => Ok(Kind::Fifo),
            5 => Ok(Kind::Socket),
            6 => Ok(Kind::CharDev),
            7 => Ok(Kind::BlockDev),
            _ => Err(FsError::Meta(format!("未知的 inode 类型 {c}"))),
        }
    }
}

/// 调用方的身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ctx {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    /// 新建项的属主（uid、gid）；没有时就是调用方自己。
    /// 用来把“检查权限用的身份”和“新建项归谁”分开：管理类入口以超级用户身份操作，
    /// 但新建的文件和目录归文件系统的所有者。
    pub owner: Option<(u32, u32)>,
    /// 调用方已经按完整的身份（附加组、内核权限）查过这次访问，这里不再查；身份只用来决定
    /// 新建项归谁、要不要清除 setuid 和 setgid 位，以及改属性的是不是现在的属主（见
    /// [`Fs::setattr`]）。
    pub access_checked: bool,
    /// 经哪个挂载来的（[`Watch::id`]）：改动不用再告诉它。不经挂载的没有。
    pub via: Option<u64>,
}

impl Ctx {
    pub fn root() -> Self {
        Ctx {
            uid: 0,
            gid: 0,
            groups: vec![],
            owner: None,
            access_checked: false,
            via: None,
        }
    }

    /// 超级用户的权限，新建项归 `uid`:`gid`。
    pub fn administrator(uid: u32, gid: u32) -> Self {
        Ctx {
            owner: Some((uid, gid)),
            ..Ctx::root()
        }
    }

    pub fn user(uid: u32, gid: u32) -> Self {
        Ctx {
            uid,
            gid,
            groups: vec![],
            owner: None,
            access_checked: false,
            via: None,
        }
    }

    fn in_group(&self, gid: u32) -> bool {
        self.gid == gid || self.groups.contains(&gid)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attr {
    /// 设备文件的设备号，其他类型是 0。
    pub rdev: u32,
    pub ino: Ino,
    pub kind: Kind,
    /// 权限位，含 setuid、setgid、粘滞位（0o7777）。
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub atime: Timestamp,
    pub mtime: Timestamp,
    pub ctime: Timestamp,
    /// 给内核看的 `mtime` 和 `ctime` 再加上这么多纳秒，平常是 0（见 [`Fs::shown`]）。
    pub time_nanos: u32,
    pub nlink: u32,
    /// 普通文件是内容长度；目录和符号链接是 0 或目标长度。
    pub length: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub ino: Ino,
    pub kind: Kind,
    /// 在目录里的位置（见 [`Fs::readdir_from`]），大于 2，小于 2 的 31 次方。
    pub pos: u64,
}

#[derive(Clone, Debug, Default)]
pub struct SetAttr {
    /// 通过已经打开且可写的句柄截断：打开时已经检查过权限，这里不再检查。
    pub opened_for_write: bool,
    /// 时间都是“现在”（touch 之类）：有写权限就可以，不必是所有者。
    pub times_now: bool,
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<Timestamp>,
    pub mtime: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenameFlags {
    /// 目标必须不存在。
    pub no_replace: bool,
    /// 两个名字互换，都必须存在。
    pub exchange: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XattrFlag {
    /// 有则覆盖，没有就新建。
    Any,
    /// 必须是新建。
    Create,
    /// 必须已存在。
    Replace,
}

pub(crate) struct Inode {
    pub ino: Ino,
    pub kind: Kind,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub atime: Timestamp,
    pub mtime: Timestamp,
    pub ctime: Timestamp,
    pub nlink: u32,
    pub parent: Ino,
    pub blob: Option<BlobId>,
    pub target: Option<String>,
    pub rdev: u32,
}

const INODE_COLS: &str =
    "ino, kind, mode, uid, gid, atime, mtime, ctime, nlink, parent, blob_id, target, rdev";

pub(crate) fn load(c: &Connection, ino: Ino) -> Result<Option<Inode>, FsError> {
    let row = c
        .prepare_cached(&format!("SELECT {INODE_COLS} FROM inode WHERE ino=?1"))?
        .query_row(params![ino as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, Option<Vec<u8>>>(10)?,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, i64>(12)?,
            ))
        })
        .optional()?;
    let Some((ino, kind, mode, uid, gid, at, mt, ct, nlink, parent, blob, target, rdev)) = row
    else {
        return Ok(None);
    };
    let blob = match blob {
        Some(b) => Some(BlobId(
            b.try_into()
                .map_err(|_| FsError::Meta("blob id 长度不对".into()))?,
        )),
        None => None,
    };
    Ok(Some(Inode {
        ino: ino as u64,
        kind: Kind::from_code(kind)?,
        mode: mode as u16,
        uid: uid as u32,
        gid: gid as u32,
        atime: Timestamp(at as u64),
        mtime: Timestamp(mt as u64),
        ctime: Timestamp(ct as u64),
        nlink: nlink as u32,
        parent: parent as u64,
        blob,
        target,
        rdev: rdev as u32,
    }))
}

pub(crate) fn require(c: &Connection, ino: Ino) -> Result<Inode, FsError> {
    load(c, ino)?.ok_or(FsError::NotFound)
}

pub(crate) fn dentry(c: &Connection, parent: Ino, name: &str) -> Result<Option<Ino>, FsError> {
    Ok(c.query_row(
        "SELECT ino FROM dentry WHERE parent=?1 AND name=?2",
        params![parent as i64, name],
        |r| r.get::<_, i64>(0),
    )
    .optional()?
    .map(|i| i as u64))
}

pub(crate) const READ_MASK: u8 = 4;
pub(crate) const WRITE_MASK: u8 = 2;
pub(crate) const EXEC_MASK: u8 = 1;

/// 按权限位检查。`mask` 是要求的 读(4)/写(2)/执行(1) 的组合。
pub(crate) fn allowed(ctx: &Ctx, node: &Inode, mask: u8) -> bool {
    if ctx.access_checked {
        return true;
    }
    if ctx.uid == 0 {
        // 超级用户不受读写限制；执行要求至少有一个执行位（目录除外）。
        return mask & EXEC_MASK == 0 || node.kind == Kind::Dir || node.mode & 0o111 != 0;
    }
    let shift = if ctx.uid == node.uid {
        6
    } else if ctx.in_group(node.gid) {
        3
    } else {
        0
    };
    let have = ((node.mode >> shift) & 7) as u8;
    have & mask == mask
}

pub(crate) fn check_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err(FsError::Invalid);
    }
    if name.len() > MAX_NAME {
        return Err(FsError::NameTooLong);
    }
    Ok(())
}

#[derive(Default)]
struct OpenState {
    count: usize,
    /// 还没写进元数据库的修改时间。
    dirty_time: Option<Timestamp>,
    /// 靠修改时间认内容变没变的挂载看到过的修改时间（见 [`Fs::shown`]），和之后要加上的纳秒数。
    shown: Option<Timestamp>,
    nanos: u32,
}

impl OpenState {
    /// 内容改了、或者修改时间被设成了 `t`：和看到过的分不开时让它差一点。
    fn retime(&mut self, t: Timestamp) {
        if self.shown.is_some_and(|s| s >= t) {
            self.nanos = (self.nanos + 1) % 1_000_000;
        }
    }
}

/// 创建根目录（已存在则不动）。文件系统创建时用创建者的身份调用，
/// 这样创建者挂载之后能直接在根目录下写入。
pub fn init_root(meta: &Meta, uid: u32, gid: u32, now: Timestamp) -> Result<(), FsError> {
    meta.with(|c| {
        c.execute(
            "INSERT OR IGNORE INTO inode(ino, kind, mode, uid, gid, atime, mtime, ctime, nlink, parent)
             VALUES(1, 2, 493, ?1, ?2, ?3, ?3, ?3, 2, 1)",
            params![uid as i64, gid as i64, now.0 as i64],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 所有者写成 `UID` 或 `UID:GID`，只写 UID 时 GID 同它。
pub fn parse_owner(s: &str) -> Result<(u32, u32), String> {
    let (uid, gid) = s.split_once(':').unwrap_or((s, s));
    match (uid.trim().parse(), gid.trim().parse()) {
        (Ok(uid), Ok(gid)) => Ok((uid, gid)),
        _ => Err("所有者要写成 UID 或 UID:GID，都是数字".into()),
    }
}

/// 根目录的属主，也就是文件系统的所有者；根目录还不存在时是 `None`。
pub fn root_owner(meta: &Meta) -> Result<Option<(u32, u32)>, FsError> {
    Ok(meta.with(|c| {
        use rusqlite::OptionalExtension;
        Ok(
            c.query_row("SELECT uid, gid FROM inode WHERE ino=1", [], |r| {
                Ok((r.get::<_, i64>(0)? as u32, r.get::<_, i64>(1)? as u32))
            })
            .optional()?,
        )
    })?)
}

pub struct Fs {
    pub(crate) meta: Arc<Meta>,
    pub(crate) data: Arc<DataLayer>,
    pub(crate) clock: Arc<dyn Clock>,
    open: Mutex<HashMap<Ino, OpenState>>,
    /// 正在上传的文件：网页上传、WebDAV 写入先写成临时名，写完再改名为最终的名字。记着临时
    /// 文件的 inode → （所在目录，最终的名字），在建它的事务里记下，改名或删除它的事务里去掉。
    /// 只在内存里：进程重启后，没写完的临时文件就只是普通文件。
    pub(crate) uploads: Mutex<HashMap<Ino, (Ino, String)>>,
    /// 要知道哪些 inode 改了的挂载（见 [`Fs::watch`]）。
    watches: Mutex<watch::Watches>,
}

impl Fs {
    /// 确保根目录存在，并回收上次遗留的孤儿 inode（链接数为 0 的）。
    pub fn new(
        meta: Arc<Meta>,
        data: Arc<DataLayer>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, FsError> {
        init_root(&meta, 0, 0, clock.now())?;
        let fs = Fs {
            meta,
            data,
            clock,
            open: Mutex::default(),
            uploads: Mutex::default(),
            watches: Mutex::default(),
        };
        fs.purge_orphans()?;
        Ok(fs)
    }

    pub(crate) fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// 在一个事务里执行；返回 `Err` 则回滚。
    pub(crate) fn txn<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, FsError>,
    ) -> Result<T, FsError> {
        self.meta
            .with(|c| {
                let tx = c.transaction()?;
                let r = f(&tx);
                Ok(match r {
                    Ok(v) => tx.commit().map(|_| v).map_err(FsError::from),
                    Err(e) => Err(e),
                })
            })
            .map_err(FsError::from)?
    }

    pub(crate) fn read_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, FsError>,
    ) -> Result<T, FsError> {
        self.meta.with(|c| Ok(f(c))).map_err(FsError::from)?
    }

    fn attr_of(&self, node: &Inode) -> Result<Attr, FsError> {
        let mut time_nanos = 0;
        let (length, mtime) = match node.kind {
            Kind::File => {
                let blob = node
                    .blob
                    .ok_or_else(|| FsError::Meta("文件没有 blob".into()))?;
                let len = match self.data.length(blob) {
                    Ok(l) => l,
                    // 记录指向不存在的 blob 是严重的不一致，由检查工具报告；这里当作空文件。
                    Err(DataError::BlobNotFound) => 0,
                    Err(e) => return Err(e.into()),
                };
                let dirty = self.open.lock().unwrap().get(&node.ino).and_then(|s| {
                    time_nanos = s.nanos;
                    s.dirty_time
                });
                (len, dirty.map_or(node.mtime, |d| d.max(node.mtime)))
            }
            Kind::Symlink => (
                node.target.as_ref().map_or(0, |t| t.len() as u64),
                node.mtime,
            ),
            Kind::Dir | Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => {
                (0, node.mtime)
            }
        };
        Ok(Attr {
            ino: node.ino,
            kind: node.kind,
            mode: node.mode,
            uid: node.uid,
            gid: node.gid,
            atime: node.atime,
            mtime,
            ctime: node.ctime.max(mtime),
            time_nanos,
            nlink: node.nlink,
            rdev: node.rdev,
            length,
        })
    }

    /// 文件系统的容量：（总字节，可用字节，inode 数）。
    pub fn statfs(&self) -> Result<(u64, u64, u64), FsError> {
        let (total, free) = self.data.capacity();
        let inodes: i64 =
            self.read_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM inode", [], |r| r.get(0))?))?;
        Ok((total, free, inodes as u64))
    }

    /// 刷出所有未提交的数据，返回失败的个数。
    pub fn flush_all(&self) -> usize {
        self.data.flush_all()
    }

    /// 还有数据没写到存储位置上的文件（路径，有几个名字的写第一个）；不是文件内容的 blob 写成
    /// `blob <id>`。已经删除、只是还开着的文件不算。停止时用它说明丢了什么。
    pub fn unsaved_files(&self) -> Vec<String> {
        let blobs: Vec<BlobId> = self.data.unsaved().into_iter().map(|(b, _)| b).collect();
        let files = path::files_of_blobs(&self.meta, &blobs).unwrap_or_default();
        let deleted = |b: &BlobId| {
            self.read_conn(|c| {
                Ok(c.query_row(
                    "SELECT EXISTS (SELECT 1 FROM inode WHERE blob_id=?1)",
                    params![b.0.as_slice()],
                    |r| r.get::<_, bool>(0),
                )?)
            })
            .unwrap_or(false)
        };
        let mut out: Vec<String> = blobs
            .iter()
            .filter_map(|b| match files.get(b) {
                Some(f) => Some(f.path.clone()),
                None if deleted(b) => None,
                None => Some(format!("blob {b}")),
            })
            .collect();
        out.sort();
        out
    }

    /// 管理类入口（网页、WebDAV、命令行、Windows 挂载）用的身份：有超级用户的权限，
    /// 新建的文件和目录归根目录的属主（也就是文件系统的所有者）。
    pub fn admin_ctx(&self) -> Ctx {
        match self.getattr(ROOT) {
            Ok(a) => Ctx::administrator(a.uid, a.gid),
            Err(_) => Ctx::root(),
        }
    }

    pub fn getattr(&self, ino: Ino) -> Result<Attr, FsError> {
        let node = self.read_conn(|c| require(c, ino))?;
        self.attr_of(&node)
    }

    /// 把这些属性告诉一个靠修改时间认内容变没变的挂载之前调用。
    ///
    /// 时间只到毫秒：它看到之后，同一毫秒里内容又变了，时间却一样，它就一直不知道。记下它看到过什么，
    /// 之后分不开的改动让时间多出一点纳秒。只在文件开着时记、只在内存里：重新打开时它本来就重读。
    pub fn shown(&self, a: &Attr) {
        if let Some(s) = self.open.lock().unwrap().get_mut(&a.ino) {
            s.shown = s.shown.max(Some(a.mtime));
        }
    }

    // ---- 打开的文件 ----

    /// 打开普通文件，检查权限；每次打开都要对应一次 `close`。
    pub fn open(&self, ctx: &Ctx, ino: Ino, read: bool, write: bool) -> Result<(), FsError> {
        // 先持有打开文件表的锁再看 inode：回收孤儿时同样先取这把锁，
        // 所以要么这里看到 inode 已经没了，要么回收看到这次打开。
        let mut open = self.open.lock().unwrap();
        let node = self.read_conn(|c| require(c, ino))?;
        match node.kind {
            Kind::Dir => return Err(FsError::IsDir),
            Kind::Symlink | Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => {
                return Err(FsError::Invalid);
            }
            Kind::File => {}
        }
        let mask = if read { READ_MASK } else { 0 } | if write { WRITE_MASK } else { 0 };
        if !allowed(ctx, &node, mask) {
            return Err(FsError::Access);
        }
        open.entry(ino).or_default().count += 1;
        Ok(())
    }

    /// 关闭一次打开：最后一次关闭时写下修改时间，链接数为 0 的 inode 此时回收。
    pub fn close(&self, ino: Ino) -> Result<(), FsError> {
        let pending = {
            let mut open = self.open.lock().unwrap();
            let Some(st) = open.get_mut(&ino) else {
                return Ok(());
            };
            st.count = st.count.saturating_sub(1);
            if st.count == 0 {
                open.remove(&ino).and_then(|s| s.dirty_time)
            } else {
                None
            }
        };
        if let Some(t) = pending {
            self.persist_time(ino, t)?;
        }
        self.maybe_purge(ino)
    }

    fn persist_time(&self, ino: Ino, t: Timestamp) -> Result<(), FsError> {
        self.txn(|tx| {
            tx.execute(
                "UPDATE inode SET mtime=MAX(mtime, ?1), ctime=MAX(ctime, ?1) WHERE ino=?2",
                params![t.0 as i64, ino as i64],
            )?;
            Ok(())
        })
    }

    /// 普通文件的内容所在的 blob；不是普通文件时是 `None`。
    pub fn blob_of(&self, ino: Ino) -> Result<Option<BlobId>, FsError> {
        let node = self.read_conn(|c| require(c, ino))?;
        Ok(match node.kind {
            Kind::File => node.blob,
            _ => None,
        })
    }

    fn file_blob(&self, ino: Ino) -> Result<(Inode, BlobId), FsError> {
        let node = self.read_conn(|c| require(c, ino))?;
        match node.kind {
            Kind::Dir => Err(FsError::IsDir),
            Kind::Symlink | Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => {
                Err(FsError::Invalid)
            }
            Kind::File => {
                let blob = node
                    .blob
                    .ok_or_else(|| FsError::Meta("文件没有 blob".into()))?;
                Ok((node, blob))
            }
        }
    }

    pub fn read(&self, ino: Ino, offset: u64, len: u64) -> Result<Vec<u8>, FsError> {
        let (_, blob) = self.file_blob(ino)?;
        Ok(self.data.read_at(blob, offset, len)?)
    }

    /// 写入。非超级用户写入带 setuid 或 setgid 位的文件会清除这两位。
    pub fn write(&self, ctx: &Ctx, ino: Ino, offset: u64, data: &[u8]) -> Result<(), FsError> {
        let (node, blob) = self.file_blob(ino)?;
        self.data.write_at(blob, offset, data)?;
        // 没有内容的写什么也不改，时间和权限位也不变。
        if data.is_empty() {
            return Ok(());
        }
        {
            let mut open = self.open.lock().unwrap();
            let (s, now) = (open.entry(ino).or_default(), self.now());
            s.dirty_time = Some(now);
            s.retime(now);
        }
        if ctx.uid != 0 && node.mode & 0o6000 != 0 {
            self.txn(|tx| {
                tx.execute(
                    "UPDATE inode SET mode = mode & ?1 WHERE ino=?2",
                    params![!0o6000i64 & 0o7777, ino as i64],
                )?;
                Ok(())
            })?;
        }
        self.changed(ctx, &[ino]);
        Ok(())
    }

    /// 刷出数据并写下修改时间。接口层在关闭文件和 fsync 时调用。
    pub fn flush(&self, ino: Ino) -> Result<(), FsError> {
        let (_, blob) = self.file_blob(ino)?;
        // 先取走待写的修改时间，和数据的提交放进同一个事务（少一次落盘）；失败则放回去。
        let pending = self
            .open
            .lock()
            .unwrap()
            .get_mut(&ino)
            .and_then(|s| s.dirty_time.take());
        let result = match pending {
            Some(t) => self
                .data
                .flush_with(
                    blob,
                    Some(&move |tx: &rusqlite::Transaction<'_>| {
                        tx.execute(
                            "UPDATE inode SET mtime=MAX(mtime, ?1), ctime=MAX(ctime, ?1) WHERE ino=?2",
                            params![t.0 as i64, ino as i64],
                        )?;
                        Ok(())
                    }),
                )
                .map(|_| ()),
            None => self.data.flush(blob),
        };
        let mut open = self.open.lock().unwrap();
        if let (Err(_), Some(t)) = (&result, pending) {
            let s = open.entry(ino).or_default();
            s.dirty_time = Some(s.dirty_time.map_or(t, |d| d.max(t)));
        }
        if open
            .get(&ino)
            .is_some_and(|s| s.count == 0 && s.dirty_time.is_none())
        {
            open.remove(&ino);
        }
        drop(open);
        result?;
        Ok(())
    }

    // ---- 回收 ----

    fn purge_orphans(&self) -> Result<(), FsError> {
        let orphans: Vec<Ino> = self.read_conn(|c| {
            let mut stmt = c.prepare("SELECT ino FROM inode WHERE nlink=0")?;
            let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(row? as u64);
            }
            Ok(v)
        })?;
        for ino in orphans {
            self.maybe_purge(ino)?;
        }
        Ok(())
    }

    /// 链接数为 0 且没有打开的句柄：删除 inode 记录、扩展属性和文件标签，再删 blob。
    pub(crate) fn maybe_purge(&self, ino: Ino) -> Result<(), FsError> {
        let open = self.open.lock().unwrap();
        if open.get(&ino).is_some_and(|s| s.count > 0) {
            return Ok(());
        }
        let blob = self.txn(|tx| {
            let Some(node) = load(tx, ino)? else {
                return Ok(None);
            };
            if node.nlink != 0 {
                return Ok(None);
            }
            tx.execute("DELETE FROM xattr WHERE ino=?1", params![ino as i64])?;
            tx.execute("DELETE FROM file_tag WHERE ino=?1", params![ino as i64])?;
            tx.execute("DELETE FROM inode WHERE ino=?1", params![ino as i64])?;
            Ok(node.blob)
        })?;
        drop(open);
        // 先删记录再删 blob：中间崩溃只会留下没人引用的 blob，不会有记录指向不存在的 blob。
        if let Some(b) = blob {
            match self.data.delete(b) {
                Ok(()) | Err(DataError::BlobNotFound) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    // ---- 扩展属性 ----

    fn xattr_name(name: &str) -> Result<(), FsError> {
        if name.is_empty() || name.contains('\0') {
            return Err(FsError::Invalid);
        }
        if name.len() > MAX_NAME {
            return Err(FsError::NameTooLong);
        }
        Ok(())
    }

    /// 扩展属性名里的文件标签：前缀之后是键。键的写法不对时是 [`FsError::Invalid`]。
    fn tag_key(name: &str) -> Result<Option<&str>, FsError> {
        match name.strip_prefix(TAG_XATTR_PREFIX) {
            Some(key) => {
                crate::policy_store::check_tag_key(key).map_err(|_| FsError::Invalid)?;
                Ok(Some(key))
            }
            None => Ok(None),
        }
    }

    /// 带 [`TAG_XATTR_PREFIX`] 的是文件标签，值是标签的值。
    pub fn get_xattr(&self, ctx: &Ctx, ino: Ino, name: &str) -> Result<Vec<u8>, FsError> {
        Self::xattr_name(name)?;
        if let Some(key) = Self::tag_key(name)? {
            return Ok(self.tag(ctx, ino, key)?.value.into_bytes());
        }
        self.read_conn(|c| {
            let node = require(c, ino)?;
            if !allowed(ctx, &node, READ_MASK) {
                return Err(FsError::Access);
            }
            c.query_row(
                "SELECT value FROM xattr WHERE ino=?1 AND name=?2",
                params![ino as i64, name],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
            .ok_or(FsError::NoAttr)
        })
    }

    /// 带 [`TAG_XATTR_PREFIX`] 的是打文件标签，来源记成从 `entry` 写入；值要是合乎写法的文本，
    /// 否则是 [`FsError::Invalid`]。
    pub fn set_xattr(
        &self,
        ctx: &Ctx,
        ino: Ino,
        name: &str,
        value: &[u8],
        flag: XattrFlag,
        entry: Entry,
    ) -> Result<(), FsError> {
        Self::xattr_name(name)?;
        if let Some(key) = Self::tag_key(name)? {
            let value = std::str::from_utf8(value).map_err(|_| FsError::Invalid)?;
            crate::policy_store::check_tag_value(value).map_err(|_| FsError::Invalid)?;
            return self.set_tag(ctx, ino, key, value, flag, &TagOrigin::new(entry));
        }
        if value.len() > MAX_XATTR_VALUE {
            return Err(FsError::Invalid);
        }
        let now = self.now().0 as i64;
        self.txn(|tx| {
            let node = require(tx, ino)?;
            if !allowed(ctx, &node, WRITE_MASK) {
                return Err(FsError::Access);
            }
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM xattr WHERE ino=?1 AND name=?2",
                    params![ino as i64, name],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            match flag {
                XattrFlag::Create if exists => return Err(FsError::Exists),
                XattrFlag::Replace if !exists => return Err(FsError::NoAttr),
                _ => {}
            }
            tx.execute(
                "INSERT OR REPLACE INTO xattr(ino, name, value) VALUES(?1, ?2, ?3)",
                params![ino as i64, name, value],
            )?;
            tx.execute(
                "UPDATE inode SET ctime=?1 WHERE ino=?2",
                params![now, ino as i64],
            )?;
            Ok(())
        })?;
        self.changed(ctx, &[ino]);
        Ok(())
    }

    /// 扩展属性的名字，文件标签以 [`TAG_XATTR_PREFIX`] 加键的形式列在里面，按名字排序。
    pub fn list_xattr(&self, ino: Ino) -> Result<Vec<String>, FsError> {
        self.read_conn(|c| {
            require(c, ino)?;
            let mut stmt = c.prepare("SELECT name FROM xattr WHERE ino=?1 ORDER BY name")?;
            let rows = stmt.query_map(params![ino as i64], |r| r.get::<_, String>(0))?;
            let mut names = rows.collect::<Result<Vec<_>, _>>()?;
            let mut stmt = c.prepare("SELECT key FROM file_tag WHERE ino=?1")?;
            let rows = stmt.query_map(params![ino as i64], |r| r.get::<_, String>(0))?;
            for key in rows {
                names.push(format!("{TAG_XATTR_PREFIX}{}", key?));
            }
            names.sort();
            Ok(names)
        })
    }

    /// 带 [`TAG_XATTR_PREFIX`] 的是去掉文件标签。
    pub fn remove_xattr(&self, ctx: &Ctx, ino: Ino, name: &str) -> Result<(), FsError> {
        Self::xattr_name(name)?;
        if let Some(key) = Self::tag_key(name)? {
            return self.remove_tag(ctx, ino, key);
        }
        let now = self.now().0 as i64;
        self.txn(|tx| {
            let node = require(tx, ino)?;
            if !allowed(ctx, &node, WRITE_MASK) {
                return Err(FsError::Access);
            }
            let n = tx.execute(
                "DELETE FROM xattr WHERE ino=?1 AND name=?2",
                params![ino as i64, name],
            )?;
            if n == 0 {
                return Err(FsError::NoAttr);
            }
            tx.execute(
                "UPDATE inode SET ctime=?1 WHERE ino=?2",
                params![now, ino as i64],
            )?;
            Ok(())
        })?;
        self.changed(ctx, &[ino]);
        Ok(())
    }
}
