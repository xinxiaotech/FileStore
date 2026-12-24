//! 把恢复出的元数据库放到它的位置上：从快照恢复和从备份恢复共用。
//!
//! 恢复是数据丢失之前的最后一道，所以：不碰旧的元数据库留下的任何文件（旁边还有它的 WAL 时
//! 拒绝，见 [`refuse_leftovers`]），不覆盖已有的文件，打开并核对通过之后才算成功，没通过就只
//! 删掉自己刚建的（见 [`install`]）。调用方在整个过程里持有常驻进程的锁，期间没有别的进程用这个
//! 路径。
//!
//! 恢复出的元数据库是旧的，它说的不一定对：副本后来搬过家，它说多余、待删除的那份可能已经是最后
//! 一份好的。所以恢复时记下**恢复保护**（[`RecoveryHold`]）：整体检查查过全部存储
//! 位置之前，不删任何 object 文件、不移除任何副本，只允许复制。

use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::data::DataError;
use crate::meta::{Meta, SCHEMA_VERSION};
use crate::storage::LocationId;

/// 路径后面加上 `suffix`。
pub(crate) fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// SQLite 在数据库旁边放的文件的后缀。
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// `target` 旁边有以前那个数据库留下的 WAL、共享内存或回滚日志时拒绝在这里新建数据库：SQLite 会把
/// 它们重放进新文件里，新的坏掉，旧的里面最新的数据也没了。不替用户删：WAL 里可能有快照和备份都
/// 还没有的改动。
pub fn refuse_leftovers(target: &Path) -> Result<(), String> {
    let left: Vec<String> = SIDECARS
        .iter()
        .map(|s| beside(target, s))
        .filter(|p| p.symlink_metadata().is_ok())
        .map(|p| p.display().to_string())
        .collect();
    if left.is_empty() {
        return Ok(());
    }
    Err(format!(
        "旁边还有原来的元数据库留下的文件：{}。它们里面可能有最新的改动，也会弄坏在这里新建的元数据库，\
         所以什么也没有写。请把它们和原来的元数据库（如果还在）一起挪到别的目录里留着，再重试",
        left.join("、")
    ))
}

/// 取快照和恢复用的临时文件的名字里，元数据库的名字后面的一段。之后是用途和 32 个十六进制字符：
/// 用户给自己的备份起名（日期最常见）不会碰巧是这个样子，清理时才认得准。
const TEMP: &str = ".filestore-tmp-";
/// 临时文件的用途：取快照的拷贝、恢复到一半的元数据库。
pub(crate) const SNAPSHOT: &str = "snapshot";
pub(crate) const RECOVER: &str = "recover";

/// 取快照和恢复用的临时文件：放在元数据库旁边（同一个盘），丢掉时连同 SQLite 在它旁边放的文件一起删。
pub(crate) struct TempFile(pub PathBuf);

impl TempFile {
    /// `<beside>.filestore-tmp-<what>-<32 个十六进制字符>`；`what` 是 [`SNAPSHOT`] 或 [`RECOVER`]。
    pub(crate) fn beside(path: &Path, what: &str) -> TempFile {
        let tag = crate::util::hex(&crate::util::random16());
        TempFile(beside(path, &format!("{TEMP}{what}-{tag}")))
    }
}

/// 清掉崩溃时留在元数据库 `db` 旁边的、取快照和恢复用的临时文件（和 SQLite 在它们旁边放的），返回
/// 清掉的个数。只认自己起的名字；`source` 是用户给出的、接下来要从它恢复的文件，再像也不清。只能在
/// 独占着常驻进程的锁时调用：没有别的进程正在用它们。
pub fn clean_leftovers(db: &Path, source: Option<&Path>) -> usize {
    let dir = db.parent().filter(|p| !p.as_os_str().is_empty());
    let (Some(name), Ok(entries)) = (
        db.file_name().and_then(|n| n.to_str()),
        std::fs::read_dir(dir.unwrap_or(Path::new("."))),
    ) else {
        return 0;
    };
    let source = source.and_then(|s| std::fs::canonicalize(s).ok());
    entries
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let Some(base) = n.to_str().and_then(|n| leftover(name, n)) else {
                return false;
            };
            // 来源旁边 SQLite 的文件（WAL 里可能有数据）和它自己一样留着。
            let is_source = source.is_some()
                && std::fs::canonicalize(e.path().with_file_name(base)).ok() == source;
            !is_source && std::fs::remove_file(e.path()).is_ok()
        })
        .count()
}

/// `name` 是不是元数据库 `db` 的临时文件，或者 SQLite 在临时文件旁边放的；是的话返回那个临时文件的
/// 名字。
fn leftover<'a>(db: &str, name: &'a str) -> Option<&'a str> {
    let base = SIDECARS
        .iter()
        .find_map(|s| name.strip_suffix(s))
        .unwrap_or(name);
    let (what, tag) = base.strip_prefix(db)?.strip_prefix(TEMP)?.split_once('-')?;
    let ours = matches!(what, SNAPSHOT | RECOVER)
        && tag.len() == 32
        && tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    ours.then_some(base)
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for s in SIDECARS {
            let _ = std::fs::remove_file(beside(&self.0, s));
        }
    }
}

/// 只读地打开用户给的一个数据库文件，不改动它，也不在它旁边留下文件。旁边没有 WAL 时说明没有别的
/// 连接在用，当作不会变的文件打开（只读的盘上也行）；有 WAL 时照常只读打开，里面的改动也读得到；
/// 有回滚日志时也照常打开，由 SQLite 说它没有写完。
pub(crate) fn open_untouched(path: &Path) -> rusqlite::Result<Connection> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let pending = ["-wal", "-journal"]
        .iter()
        .any(|s| beside(path, s).exists());
    if let (false, Some(p)) = (pending, absolute.to_str()) {
        let p = p.replace('\\', "/");
        let mut uri = String::from(if p.starts_with('/') {
            "file://"
        } else {
            "file:///"
        });
        for b in p.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b':') {
                uri.push(b as char);
            } else {
                uri += &format!("%{b:02X}");
            }
        }
        uri += "?immutable=1";
        // Windows 的 UNC 路径之类写不成 URI 的，用下面平常的办法。
        if let Ok(c) = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        ) {
            return Ok(c);
        }
    }
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

/// 目标那一侧做不成（写不进去、盘满了、不支持等）的说法，和“这份快照不好”分开。
fn at(target: &Path, e: impl std::fmt::Display) -> String {
    format!("{}：{e}", target.display())
}

/// 把 `source`（完整的一份元数据库）从备份恢复成 `target`。不改动 `source`。
pub fn restore(source: &Path, target: &Path) -> Result<(), String> {
    if target.exists() {
        return Err(format!("{} 已存在，不覆盖", target.display()));
    }
    refuse_leftovers(target)?;
    let from = |e: DataError| at(source, e);
    let c = open_untouched(source).map_err(|e| at(source, e))?;
    Meta::check_connection(&c).map_err(from)?;
    let version = version_of(&c).map_err(|e| at(source, e))?;
    if version > SCHEMA_VERSION {
        return Err(at(source, newer_schema(version)));
    }
    let tmp = TempFile::beside(target, RECOVER);
    crate::meta::copy_database(&c, &tmp.0).map_err(|e| at(&tmp.0, e))?;
    drop(c);
    prepare(&tmp.0, Origin::Backup, None, 0).map_err(|e| at(source, e))?;
    install(&tmp.0, target)
}

/// 元数据库是从哪里恢复的。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Snapshot,
    Backup,
}

impl Origin {
    pub fn name(self) -> &'static str {
        match self {
            Origin::Snapshot => "snapshot",
            Origin::Backup => "backup",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Origin::Snapshot => "快照",
            Origin::Backup => "备份",
        }
    }
}

/// 恢复之后做完的一次整体检查，但有存储位置没查到。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldCheck {
    pub at_ms: u64,
    /// 这次检查开始的时间：在这之后才上线的存储位置，这次可能没有查到。
    pub started_ms: u64,
    /// 没有接入、离线，或者有副本读不出来的存储位置。
    pub missing: Vec<LocationId>,
}

/// 恢复保护：元数据库恢复之后，整体检查还没有查到全部存储位置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryHold {
    /// 恢复的时间（毫秒）。
    pub since_ms: u64,
    pub origin: Origin,
    /// 快照取于什么时候（毫秒）；从备份恢复的不知道。
    pub data_at_ms: Option<u64>,
    /// 做完过检查、但有存储位置没查到；还没有做完过时没有。
    pub checked: Option<HoldCheck>,
}

const HOLD_KEY: &str = "recovery_hold";

/// 恢复保护期间，会删文件或移除副本的操作不做时的说法。
pub const HELD: &str = "元数据库是恢复出来的，恢复之后还没有查完全部存储位置，查完之前不删除任何 object 文件、不移除任何副本（恢复保护）";

impl RecoveryHold {
    /// 第一行：恢复的时间、来源、快照的时间（没有写 `-`）；做完过检查时第二行：检查做完的时间、没查到
    /// 的存储位置（逗号分隔）、开始的时间。
    fn encode(&self) -> String {
        let mut out = format!(
            "{} {} {}",
            self.since_ms,
            self.origin.name(),
            self.data_at_ms.map_or("-".to_string(), |t| t.to_string())
        );
        if let Some(c) = &self.checked {
            let ids: Vec<String> = c.missing.iter().map(|l| l.to_string()).collect();
            out += &format!("\n{} {} {}", c.at_ms, ids.join(","), c.started_ms);
        }
        out
    }

    /// 读不懂的写法按“刚恢复、还没检查”算：宁可多查一次，不能当成没有保护。
    fn decode(s: &str) -> RecoveryHold {
        let mut lines = s.lines();
        let head: Vec<&str> = lines.next().unwrap_or("").split(' ').collect();
        let number = |i: usize| head.get(i).and_then(|v| v.parse::<u64>().ok());
        let checked = lines.next().and_then(|l| {
            let mut f = l.split(' ');
            let (at, ids) = (f.next()?.parse().ok()?, f.next()?);
            Some(HoldCheck {
                at_ms: at,
                started_ms: f.next().map_or(Some(at), |s| s.parse().ok())?,
                missing: ids
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(LocationId::parse)
                    .collect::<Option<_>>()?,
            })
        });
        RecoveryHold {
            since_ms: number(0).unwrap_or(0),
            origin: if head.get(1) == Some(&"backup") {
                Origin::Backup
            } else {
                Origin::Snapshot
            },
            data_at_ms: number(2),
            checked,
        }
    }

    /// 保护开始的时间（毫秒）；记录读不懂、不知道时是 `None`，这时不能凭核对时间跳过任何副本。
    pub(crate) fn started(&self) -> Option<u64> {
        (self.since_ms > 0).then_some(self.since_ms)
    }

    /// 给人看的说明：为什么保护着，怎样结束。没查到的里面，还没有启用的另外说：接着也不在那里找。
    pub fn describe(&self, records: &[crate::locations::LocationRecord]) -> String {
        let from = self.origin.label();
        let Some(c) = &self.checked else {
            return format!(
                "元数据库是从{from}恢复的，还没有做完恢复之后的完整性检查。做完之前不删除任何 object 文件、不移除任何副本（恢复保护）。serve 或 mount 运行时会自己开始这次检查，也可以运行 maintain check；被打断了会接着查，已经核对过的不重读"
            );
        };
        let record = |id: &LocationId| records.iter().find(|r| r.id == *id);
        let pending = |id: &&LocationId| {
            record(id).is_some_and(|r| r.desired == crate::placement::DesiredState::Pending)
        };
        let names = |ids: &[&LocationId]| {
            let names = ids
                .iter()
                .map(|id| record(id).map_or_else(|| "已移除的存储位置".into(), |r| r.name.clone()));
            names.collect::<Vec<String>>().join("、")
        };
        let (unused, absent): (Vec<_>, Vec<_>) = c.missing.iter().partition(pending);
        let mut unchecked = Vec::new();
        let mut then = Vec::new();
        if !absent.is_empty() {
            unchecked.push(format!(
                "{}（没有接入、离线，或者有副本读不出来）",
                names(&absent)
            ));
            then.push("serve 或 mount 运行时接上没有接入的、上线之后会自己再检查一次（没有运行时，接上再启动它也一样）");
        }
        if !unused.is_empty() {
            unchecked.push(format!(
                "{}（还没有启用，启用之前不在那里找）",
                names(&unused)
            ));
            then.push(
                "启用还没有启用的（location set 名字 --desired enabled）之后，serve 或 mount 运行时会自己再检查一次",
            );
        }
        format!(
            "元数据库是从{from}恢复的，恢复之后的完整性检查没有查全这些存储位置：{}。快照或备份之后可能有副本搬到了那里，所以仍然不删除任何 object 文件、不移除任何副本（恢复保护）。{}；确定不等它们了，运行 maintain lift-recovery-hold",
            unchecked.join("；"),
            then.join("；")
        )
    }
}

/// 现在的恢复保护；没有是 `None`。
pub fn hold(meta: &Meta) -> Result<Option<RecoveryHold>, DataError> {
    Ok(meta
        .get_param(HOLD_KEY)?
        .as_deref()
        .map(RecoveryHold::decode))
}

/// 同 [`hold`]，已经在一次元数据库访问里，只问有没有。
pub(crate) fn on_hold(c: &rusqlite::Connection) -> Result<bool, DataError> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM param WHERE key=?1)",
        [HOLD_KEY],
        |r| r.get(0),
    )?)
}

/// 恢复保护期间返回错误，说明为什么不能做。
pub(crate) fn refuse_while_held(meta: &Meta) -> Result<(), DataError> {
    match hold(meta)? {
        Some(_) => Err(DataError::Invalid(HELD.into())),
        None => Ok(()),
    }
}

/// 恢复之后的一次整体检查做完了：全部存储位置都查到了就解除保护，否则记下没查到的。没有保护时
/// 什么也不做。
pub(crate) fn note_checked(
    meta: &Meta,
    started_ms: u64,
    at_ms: u64,
    missing: Vec<LocationId>,
) -> Result<(), DataError> {
    let Some(mut h) = hold(meta)? else {
        return Ok(());
    };
    if missing.is_empty() {
        return clear(meta);
    }
    h.checked = Some(HoldCheck {
        at_ms,
        started_ms,
        missing,
    });
    // 只改还在的：检查期间被用户解除了的，不再放回去。
    meta.with(|c| {
        c.execute(
            "UPDATE param SET value=?2 WHERE key=?1",
            rusqlite::params![HOLD_KEY, h.encode()],
        )?;
        Ok(())
    })
}

/// 解除保护，同时请求一次全量调和：保护期间该移除的多余副本没有移除。
fn clear(meta: &Meta) -> Result<(), DataError> {
    meta.with(|c| {
        let tx = c.transaction()?;
        tx.execute("DELETE FROM param WHERE key=?1", [HOLD_KEY])?;
        crate::data::request_full_reconcile(&tx)?;
        tx.commit()?;
        Ok(())
    })
}

/// 用户决定不等没查到的存储位置：解除保护。恢复之后还没有做完过检查时拒绝。返回解除前的保护。
pub fn lift(meta: &Meta) -> Result<RecoveryHold, DataError> {
    let h = hold(meta)?.ok_or_else(|| DataError::Invalid("现在没有恢复保护，不用解除".into()))?;
    if h.checked.is_none() {
        return Err(DataError::Invalid(
            "恢复之后还没有做完过一次完整性检查，不能解除恢复保护：先检查（maintain check，或等 serve 做完）".into(),
        ));
    }
    clear(meta)?;
    Ok(h)
}

/// 核对过的恢复用的临时文件，放到目标之前改成能用的样子：升级到现在的结构，开始恢复保护，快照的
/// 序号至少从 `seq` 往下排。
pub(crate) fn prepare(
    tmp: &Path,
    origin: Origin,
    data_at_ms: Option<u64>,
    seq: u64,
) -> Result<(), DataError> {
    let meta = Meta::open(tmp)?;
    begin(&meta, origin, data_at_ms)?;
    crate::snapshot::raise_seq(&meta, seq)?;
    // 收成一个文件：接下来只搬这一个文件。
    meta.with(|c| {
        let _: String = c.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
        Ok(())
    })
}

/// 时钟不准时，恢复之后新的 inode 编号至少跳过多少个：比两次快照之间能新建的多得多。
const INODE_GAP: i64 = 10_000_000;

/// 恢复之后，新的 inode 编号从哪个数之后开始；`seq` 是库里记的最大的。
///
/// 恢复的时间（毫秒）乘 1024：同一份备份恢复几次，每次都在不同的一段。两次恢复之间新建得没有每毫秒
/// 1024 个那么快，所以不会伸进后一次的那一段。到 2248 年都小于 2 的 53 次方，把编号存成双精度浮点数的
/// 程序也不会出错。时钟落在库里的编号后面时（调慢了，或者没有时间），在库里的上面跳过一段；只有这时，
/// 同一份备份恢复两次会分到一样的编号。
fn inode_floor(seq: i64, now_ms: u64) -> i64 {
    let by_time = now_ms.min((1 << 43) - 1) as i64 * 1024;
    by_time.max(seq.saturating_add(INODE_GAP))
}

/// 留下要删的文件的登记（恢复出的可能指着后来又成了最后一份好副本的文件：查过之前不删，删之前也会先看
/// 代替它的那份在不在），记下恢复保护，清掉全部核对时间：它们说的是快照或备份那时候，之后文件可能没了、搬走了，删别的
/// 副本之前不能凭它们算确认过；恢复之后的检查要跳过已经核对过的，也只能凭恢复之后记下的。
pub(crate) fn begin(meta: &Meta, origin: Origin, data_at_ms: Option<u64>) -> Result<(), DataError> {
    let hold = RecoveryHold {
        since_ms: crate::tasks::now_ms(),
        origin,
        data_at_ms,
        checked: None,
    };
    meta.with(|c| {
        let tx = c.transaction()?;
        // 做到一半的写入、复制的登记不要：那些文件之后可能写成了，更新的快照里记着它们。重写到一半的留着，
        // 回收会先看清哪一份是好的。
        tx.execute(
            "DELETE FROM gc_queue WHERE lease=1 AND NOT EXISTS (
               SELECT 1 FROM replica r WHERE r.object_id=gc_queue.object_id
                                         AND r.location_id=gc_queue.location_id)",
            [],
        )?;
        tx.execute("UPDATE gc_queue SET lease=0, claimed=0, trusted=NULL", [])?;
        // 每个存储位置都要查过才说得准：解除保护不去掉这个（见 [`crate::unchecked`]）。
        for loc in crate::locations::ids(&tx)? {
            crate::unchecked::mark(&tx, loc)?;
        }
        // 快照之后分出去的 inode 编号，恢复出的库不知道。跳过它们：别的机器经 NFS 拿着的旧编号
        // 会找不到，而不是指到恢复之后新建的另一个文件。
        let seq = tx
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name='inode'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(seq) = seq {
            tx.execute(
                "UPDATE sqlite_sequence SET seq = ?1 WHERE name='inode'",
                [inode_floor(seq, hold.since_ms)],
            )?;
        }
        tx.execute(
            "UPDATE replica SET verified_at=NULL WHERE verified_at IS NOT NULL",
            [],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
            rusqlite::params![HOLD_KEY, hold.encode()],
        )?;
        tx.commit()?;
        Ok(())
    })
}

pub(crate) fn version_of(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row("PRAGMA user_version", [], |r| r.get(0))
}

pub(crate) fn newer_schema(version: i64) -> String {
    format!(
        "它是更新的版本的程序创建的（结构版本 {version}，本程序支持到 {SCHEMA_VERSION}），请升级程序再恢复"
    )
}

/// 把核对过的 `tmp` 放到 `target`（不覆盖），再像平常使用时那样打开，用同一个连接核对一遍：最后关掉的
/// 是可写的连接，SQLite 才会收掉 WAL 和共享内存，只留下一个文件。没通过时只删掉这里
/// 刚建的 `target`（和这次打开它在旁边放的文件：建之前确认过旁边没有）。返回成功时 `target` 已经
/// 能用了。
pub(crate) fn install(tmp: &Path, target: &Path) -> Result<(), String> {
    refuse_leftovers(target)?;
    place_new(tmp, target, crate::storage::local::rename_new).map_err(|e| at(target, e))?;
    let opened = Meta::open(target)
        .and_then(|m| m.with(|c| Meta::check_connection(c)))
        .map_err(|e| e.to_string())
        .and_then(|()| sync_parent(target).map_err(|e| e.to_string()));
    if let Err(e) = opened {
        drop(TempFile(target.to_path_buf()));
        return Err(at(
            target,
            format!(
                "恢复出的元数据库没有通过核对，没有恢复成，已经删掉它（只删了这次新建的文件）：{e}"
            ),
        ));
    }
    Ok(())
}

/// 把写好的 `tmp` 改名成 `target`，目标已存在时失败，不覆盖。内容先落盘再改名，所以断电之后 `target`
/// 要么没有，要么是完整的，不会是写了一半的。用平台的“目标存在则失败”的改名（`rename`）；系统或者
/// 文件系统没有时先确认目标不在再改名：这期间拿着常驻进程的锁，没有别的 filestore 进程会建它。
fn place_new(
    tmp: &Path,
    target: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(tmp)?
        .sync_all()?;
    match rename(tmp, target) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
        // 各平台说“不支持”的错误号不一样：别的错误都再试一次平常的改名，真有问题它也会报出来。
        Err(_) => {}
    }
    match target.symlink_metadata() {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::rename(tmp, target),
        Err(e) => Err(e),
    }
}

/// 把 `path` 的目录项落盘。
fn sync_parent(path: &Path) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    crate::storage::local::sync_dir(dir.unwrap_or(Path::new(".")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unsupported(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }

    /// 正式的名字下从不出现没写完的文件：放过去的就是写完、落盘了的那个临时文件本身，不是拷贝。
    #[test]
    fn placing_moves_the_finished_file_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, target) = (dir.path().join("tmp"), dir.path().join("fs.db"));
        for rename in [unsupported, crate::storage::local::rename_new] {
            let _ = std::fs::remove_file(&target);
            std::fs::write(&tmp, b"new").unwrap();
            let same_file = std::fs::File::open(&tmp).unwrap();
            place_new(&tmp, &target, rename).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
            assert!(!tmp.exists());
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(
                    std::fs::metadata(&target).unwrap().ino(),
                    same_file.metadata().unwrap().ino()
                );
            }
            drop(same_file);
            std::fs::write(&tmp, b"newer").unwrap();
            let e = place_new(&tmp, &target, rename).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
            assert_eq!(std::fs::read(&tmp).unwrap(), b"newer");
        }
    }

    #[test]
    fn inode_numbers_start_higher_after_every_restore() {
        let now = 1_800_000_000_000;
        let first = inode_floor(500, now);
        // 同一份备份晚一毫秒再恢复；从恢复之后的库接着恢复。
        assert!(inode_floor(500, now + 1) >= first + 1024);
        assert!(inode_floor(first + 9, now + 1) > first + 9);
        // 时钟倒退、没有时间：仍然比库里的大。
        for clock in [0, now - 1, now] {
            assert_eq!(inode_floor(first, clock), first + INODE_GAP);
        }
        // 几百年以后，和错得离谱的时钟。
        let year_2240 = 8_520_000_000_000;
        assert!(inode_floor(1, year_2240) < 1 << 53);
        assert!((1..1 << 53).contains(&inode_floor(1, u64::MAX)));
        // 以后每次都只能靠跳：几百次也远远没有用完。
        assert!((0..500).fold(1 << 53, |n, _| inode_floor(n, 0)) < 1 << 54);
    }

    #[test]
    fn only_our_own_leftovers_are_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let hex = "0123456789abcdef".repeat(2);
        let ours = [
            format!("fs.db.filestore-tmp-snapshot-{hex}"),
            format!("fs.db.filestore-tmp-snapshot-{hex}-journal"),
            format!("fs.db.filestore-tmp-recover-{hex}"),
            format!("fs.db.filestore-tmp-recover-{hex}-wal"),
            format!("fs.db.filestore-tmp-recover-{hex}-shm"),
        ];
        let theirs = [
            "fs.db".to_string(),
            "fs.db-wal".into(),
            "fs.db.daemon".into(),
            // 日期起的名字。
            "fs.db.snapshot-202612220614".into(),
            "fs.db.recover-202612220614".into(),
            "fs.db.snapshot-20261222".into(),
            "fs.db.filestore-tmp-snapshot-202612220614".into(),
            format!("fs.db.snapshot-{hex}"),
            format!("fs.db.filestore-tmp-backup-{hex}"),
            format!("fs.db.filestore-tmp-snapshot-{hex}.bak"),
            format!("other.db.filestore-tmp-snapshot-{hex}"),
        ];
        for n in ours.iter().chain(&theirs) {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        // 正要从它恢复的那一份和它的 WAL 不清。
        let (db, source) = (dir.path().join("fs.db"), dir.path().join(&ours[2]));
        assert_eq!(clean_leftovers(&db, Some(&source)), 2);
        assert!(ours[2..].iter().all(|n| dir.path().join(n).exists()));
        assert_eq!(clean_leftovers(&db, None), 3);
        assert!(ours.iter().all(|n| !dir.path().join(n).exists()));
        assert!(theirs.iter().all(|n| dir.path().join(n).exists()));
        // 大写的也不认。只比名字：macOS 和 Windows 的文件名不分大小写，放不下只差大小写的两个文件。
        let upper = format!("fs.db.filestore-tmp-snapshot-{}", hex.to_uppercase());
        assert_eq!(leftover("fs.db", &upper), None);
    }

    #[test]
    fn a_database_that_does_not_open_is_taken_away_again_and_nothing_else_is() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, target) = (dir.path().join("tmp"), dir.path().join("fs.db"));
        std::fs::write(&tmp, b"not a database at all").unwrap();
        std::fs::write(dir.path().join("fs.db.daemon"), b"").unwrap();
        let e = install(&tmp, &target).unwrap_err();
        assert!(e.contains("没有恢复成"), "{e}");
        assert!(!target.exists() && !beside(&target, "-wal").exists());
        assert!(dir.path().join("fs.db.daemon").exists());
    }

    #[test]
    fn an_odd_path_is_opened_without_leaving_files_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        // Windows 的文件名里不能有问号。
        let odd = if cfg!(windows) {
            "备份 50%#.db"
        } else {
            "备份 50%?#.db"
        };
        let db = dir.path().join(odd);
        {
            let m = Meta::open(&db).unwrap();
            m.init_tile_size(16).unwrap();
        }
        let before = std::fs::read_dir(dir.path()).unwrap().count();
        let c = open_untouched(&db).unwrap();
        Meta::check_connection(&c).unwrap();
        drop(c);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), before);
    }
}
