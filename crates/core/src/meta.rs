//! 元数据库（SQLite）。访问集中在这里和数据层的少数几处。
//!
//! 单进程写入：所有语句通过同一个连接串行执行。

use std::path::Path;
use std::sync::{Condvar, Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, params};

use crate::data::DataError;

/// 元数据库的结构版本，记在 `user_version` 里。改了表结构、或者里面存的内容的写法就加一，从不减小。
pub const SCHEMA_VERSION: i64 = 31;

/// 写在文件开头的 `application_id`：是 FileStore 的元数据库。别的程序的库版本号可能碰巧一样。
const APPLICATION_ID: i64 = i64::from_be_bytes(*b"\0\0\0\0FSMD");

/// 能升级上来的最早的版本；更早的拒绝打开。第一个 release 之前没有要保留的元数据库，它总和
/// [`SCHEMA_VERSION`] 一样：改表只改 [`SCHEMA`]，不写升级步骤。第一个 release 之后它停在那时的版本，每次
/// 改表在 [`upgrade`] 里加一步。
const OLDEST_VERSION: i64 = SCHEMA_VERSION;

/// 全部表和索引，只用来新建：绝不对已有的库执行，那会补出半新半旧的库。
const SCHEMA: &str = "
CREATE TABLE param(
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE blob(
    blob_id BLOB PRIMARY KEY,
    length INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    delete_started_at INTEGER
);
CREATE TABLE slice(
    blob_id BLOB NOT NULL,
    tile_idx INTEGER NOT NULL,
    blob_offset INTEGER NOT NULL,
    length INTEGER NOT NULL,
    object_id BLOB NOT NULL,
    object_offset INTEGER NOT NULL,
    seq INTEGER NOT NULL
);
CREATE INDEX slice_by_tile ON slice(blob_id, tile_idx, seq);
CREATE INDEX slice_by_object ON slice(object_id);
CREATE TABLE tile_state(
    blob_id BLOB NOT NULL,
    tile_idx INTEGER NOT NULL,
    version INTEGER NOT NULL,
    last_write INTEGER NOT NULL,
    PRIMARY KEY(blob_id, tile_idx)
);
CREATE TABLE object(
    object_id BLOB PRIMARY KEY,
    size INTEGER NOT NULL,
    stored_size INTEGER NOT NULL,
    checksum BLOB NOT NULL,
    codec TEXT NOT NULL,
    live_bytes INTEGER NOT NULL,
    incompressible INTEGER NOT NULL DEFAULT 0,
    undecodable TEXT
);
CREATE INDEX object_undecodable ON object(object_id)
    WHERE undecodable IS NOT NULL;
CREATE TABLE replica(
    object_id BLOB NOT NULL,
    location_id BLOB NOT NULL,
    expire_at INTEGER,
    verified_at INTEGER,
    quarantined_at INTEGER,
    quarantine_reason TEXT,
    fallback INTEGER NOT NULL DEFAULT 0,
    key_id BLOB NOT NULL DEFAULT x'00000000000000000000000000000000',
    PRIMARY KEY(object_id, location_id)
);
CREATE INDEX replica_encrypted ON replica(location_id, key_id)
    WHERE key_id <> x'00000000000000000000000000000000';
CREATE INDEX replica_quarantined ON replica(location_id, object_id)
    WHERE quarantined_at IS NOT NULL;
CREATE INDEX replica_verified ON replica(location_id, verified_at)
    WHERE quarantined_at IS NULL;
CREATE TABLE location(
    location_id BLOB PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    driver TEXT NOT NULL,
    config TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    tags TEXT NOT NULL DEFAULT '',
    desired TEXT NOT NULL DEFAULT 'enabled',
    drain_fallback INTEGER,
    reserve TEXT,
    check_every TEXT,
    resume_desired TEXT,
    auto_online INTEGER NOT NULL DEFAULT 1,
    key_id BLOB NOT NULL DEFAULT x'00000000000000000000000000000000',
    key_file_seq INTEGER NOT NULL DEFAULT 0,
    key_file_master BLOB,
    settled_key BLOB,
    key_file_stale INTEGER NOT NULL DEFAULT 0,
    old_content INTEGER NOT NULL DEFAULT 0,
    old_bytes INTEGER,
    merge_problem TEXT,
    delete_problem TEXT,
    delete_problem_since INTEGER,
    delete_problem_again INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE master_key(
    key_id BLOB PRIMARY KEY,
    algorithm TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    locked_by BLOB,
    locked BLOB,
    leaked INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE data_key(
    key_id BLOB PRIMARY KEY,
    location_id BLOB NOT NULL,
    algorithm TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    locked_by BLOB NOT NULL,
    locked BLOB NOT NULL,
    leaked INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX data_key_by_location ON data_key(location_id);
CREATE TABLE inode(
    ino INTEGER PRIMARY KEY AUTOINCREMENT,
    kind INTEGER NOT NULL,
    mode INTEGER NOT NULL,
    uid INTEGER NOT NULL,
    gid INTEGER NOT NULL,
    atime INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    ctime INTEGER NOT NULL,
    nlink INTEGER NOT NULL,
    parent INTEGER NOT NULL DEFAULT 0,
    blob_id BLOB,
    target TEXT,
    rdev INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE dentry(
    parent INTEGER NOT NULL,
    name TEXT NOT NULL,
    ino INTEGER NOT NULL,
    pos INTEGER NOT NULL,
    PRIMARY KEY(parent, name)
) WITHOUT ROWID;
CREATE INDEX dentry_by_ino ON dentry(ino);
CREATE INDEX dentry_by_pos ON dentry(parent, pos, ino);
CREATE TABLE xattr(
    ino INTEGER NOT NULL,
    name TEXT NOT NULL,
    value BLOB NOT NULL,
    PRIMARY KEY(ino, name)
) WITHOUT ROWID;
CREATE TABLE repair_held(
    object_id BLOB NOT NULL,
    location_id BLOB NOT NULL,
    reason TEXT NOT NULL,
    found_at INTEGER NOT NULL,
    PRIMARY KEY(location_id, object_id)
);
CREATE INDEX inode_by_blob ON inode(blob_id);
CREATE TABLE file_tag(
    ino INTEGER NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    source_name TEXT NOT NULL DEFAULT '',
    entry TEXT NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    at INTEGER NOT NULL,
    by_rule INTEGER NOT NULL DEFAULT 0,
    rule_id INTEGER,
    PRIMARY KEY(ino, key)
) WITHOUT ROWID;
CREATE INDEX file_tag_by_value ON file_tag(key, value);
CREATE INDEX file_tag_by_rule ON file_tag(rule_id) WHERE rule_id IS NOT NULL;
CREATE TABLE file_rule(
    rule_id INTEGER PRIMARY KEY AUTOINCREMENT,
    dir_ino INTEGER UNIQUE,
    last_path TEXT NOT NULL DEFAULT '',
    orphaned_at INTEGER
);
CREATE TABLE file_rule_line(
    rule_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    extensions TEXT NOT NULL,
    tags TEXT NOT NULL,
    PRIMARY KEY(rule_id, position)
) WITHOUT ROWID;
CREATE TABLE replica_requirement(
    requirement_id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE
);
CREATE TABLE replica_requirement_clause(
    requirement_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    count INTEGER,
    selector TEXT NOT NULL,
    spread_by TEXT,
    PRIMARY KEY(requirement_id, position)
) WITHOUT ROWID;
CREATE TABLE binding(
    binding_id INTEGER PRIMARY KEY AUTOINCREMENT,
    position INTEGER NOT NULL,
    condition TEXT NOT NULL,
    durable_requirement INTEGER,
    min_copies INTEGER,
    count_by TEXT,
    read_set INTEGER NOT NULL DEFAULT 0,
    read_cache INTEGER,
    read_ttl INTEGER,
    write_set INTEGER NOT NULL DEFAULT 0,
    concurrent_copies TEXT,
    write_cache INTEGER,
    write_ttl INTEGER
);
CREATE TABLE default_policy(
    id INTEGER PRIMARY KEY CHECK(id = 1),
    durable_requirement INTEGER,
    min_copies INTEGER,
    count_by TEXT,
    read_set INTEGER NOT NULL DEFAULT 0,
    read_cache INTEGER,
    read_ttl INTEGER,
    write_set INTEGER NOT NULL DEFAULT 0,
    concurrent_copies TEXT,
    write_cache INTEGER,
    write_ttl INTEGER
);
CREATE TABLE reclaim_queue(
    object_id BLOB NOT NULL,
    location_id BLOB NOT NULL,
    due_at INTEGER NOT NULL,
    claimed INTEGER NOT NULL DEFAULT 0,
    lease INTEGER NOT NULL DEFAULT 0,
    key_id BLOB NOT NULL DEFAULT x'00000000000000000000000000000000',
    file_size INTEGER,
    trusted BLOB,
    PRIMARY KEY(object_id, location_id, key_id)
);
CREATE TABLE task_record(
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    origin TEXT NOT NULL,
    target TEXT,
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    outcome TEXT,
    message TEXT
);
CREATE TABLE event(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    text TEXT NOT NULL
);
";

/// 从 `from`（不早于 [`OLDEST_VERSION`]）逐版升级到现在的结构，在一个事务里。每一步写成
/// `if from < N { … }`，按版本从小到大，并配一个从那一版升上来的测试。
fn upgrade(_tx: &Connection, _from: i64) -> Result<(), DataError> {
    Ok(())
}

pub(crate) fn version_of(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row("PRAGMA user_version", [], |r| r.get(0))
}

/// 这个库的结构版本，能打开的才返回；什么也没有的空库是 0。打开、核对、恢复都先看它，再做别的。
pub(crate) fn usable_version(c: &Connection) -> Result<i64, DataError> {
    let version = version_of(c)?;
    let id: i64 = c.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    if id != APPLICATION_ID {
        let things = "SELECT COUNT(*) FROM sqlite_master";
        let things: i64 = c.query_row(things, [], |r| r.get(0))?;
        return match (id, version, things) {
            (0, 0, 0) => Ok(0),
            _ => Err(DataError::Meta(
                "它不是 FileStore 的元数据库，或者是第一个正式版本之前的程序创建的，打不开。里面的内容没有动".into(),
            )),
        };
    }
    if (OLDEST_VERSION..=SCHEMA_VERSION).contains(&version) {
        return Ok(version);
    }
    let known = format!("结构版本 {version}，本程序用的是 {SCHEMA_VERSION}");
    Err(DataError::Meta(if version > SCHEMA_VERSION {
        format!("它是更新的版本的程序创建的（{known}），请升级程序。里面的内容没有动")
    } else {
        format!(
            "它是更早的版本的程序创建的（{known}），这个版本打不开。里面的内容没有动。要里面的文件，用创建它的那个版本取出来"
        )
    }))
}

/// 还没有就建一个空文件，只有它的属主能读写（Unix）：元数据库、快照和备份里有全部文件名。SQLite 打开
/// 空文件和新建一样，旁边的 WAL 等文件也用它的权限位。已经有的不动；建不了时不管，接着的打开会报错。
fn create_private(path: &Path) {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let _ = o.open(path);
}

/// 新建一个只有属主能读写（Unix）的文件，已经有时报错。
pub(crate) fn new_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

/// 把 `c` 的整个数据库拷成 `dest`（不能已存在）并做完整性检查；失败时删掉写了一半的。
pub(crate) fn copy_database(c: &Connection, dest: &Path) -> Result<(), DataError> {
    let result = (|| {
        create_private(dest);
        let mut out = Connection::open(dest)?;
        {
            let b = rusqlite::backup::Backup::new(c, &mut out)?;
            b.run_to_completion(256, std::time::Duration::from_millis(0), None)?;
        }
        let check: String = out.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(DataError::Meta(format!("备份没有通过完整性检查：{check}")));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result
}

/// 创建文件系统时不指定 tile 大小用的。
pub const DEFAULT_TILE_SIZE: u64 = 64 * 1024 * 1024;

/// 读 `param` 表里的一项（整个文件系统的设置、记着的时间等）。
pub(crate) fn param(c: &Connection, key: &str) -> Result<Option<String>, DataError> {
    Ok(c.prepare_cached("SELECT value FROM param WHERE key=?1")?
        .query_row([key], |r| r.get(0))
        .optional()?)
}

/// 写 `param` 表里的一项；`None` 删掉它。
pub(crate) fn set_param(c: &Connection, key: &str, value: Option<&str>) -> Result<(), DataError> {
    match value {
        Some(v) => c.execute(
            "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
            [key, v],
        )?,
        None => c.execute("DELETE FROM param WHERE key=?1", [key])?,
    };
    Ok(())
}

/// 一项设置现在的值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting<T> {
    pub value: T,
    /// 用户没有设置（或者记着的读不懂），这是内置默认。
    pub builtin: bool,
}

impl<T> Setting<T> {
    pub(crate) fn new(own: Option<T>, builtin: T) -> Self {
        Self {
            builtin: own.is_none(),
            value: own.unwrap_or(builtin),
        }
    }

    /// 跟在值后面的说明：是内置默认时说出来。
    pub fn note(&self) -> &'static str {
        if self.builtin {
            "（内置默认）"
        } else {
            ""
        }
    }
}

pub struct Meta {
    /// 关闭之后是 `None`（见 [`Meta::close`]）。
    conn: Mutex<Option<Connection>>,
    /// 元数据库文件的路径；内存里的是 `None`。取快照时另开只读连接要用。
    path: Option<std::path::PathBuf>,
    /// 打开时路径上的文件是哪一个（见 [`file_id`]）。
    file: Option<(u64, u64)>,
    readers: Readers,
    /// 打开了的密钥，只在内存里。
    pub(crate) keys: crate::keys::Keys,
}

/// 正在 [`Meta::read`] 里读的只读连接：停止时打断它们，不然元数据库收不了尾。
#[derive(Default)]
struct Readers {
    state: Mutex<ReadersState>,
    changed: Condvar,
}

#[derive(Default)]
struct ReadersState {
    stopping: bool,
    next: u64,
    open: Vec<(u64, rusqlite::InterruptHandle)>,
}

/// 停止之后再用元数据库的错误。
fn stopped() -> DataError {
    DataError::Meta("已经关闭，服务正在停止".into())
}

/// 元数据库被别的连接占着时最多等多久。
const BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// 登记着的一个只读连接；丢弃时去掉。
struct Reading<'a>(&'a Readers, u64);

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().open.retain(|r| r.0 != self.1);
        self.0.changed.notify_all();
    }
}

/// 给正在使用的元数据库另开一个只读连接。
fn open_read_only(path: &Path) -> Result<Connection, DataError> {
    let c = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(BUSY_WAIT)?;
    Ok(c)
}

/// 路径上的文件是哪一个：设备号和 inode 号。Windows 上拿不到，也删不掉正开着的文件。
fn file_id(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

impl Meta {
    pub fn open_memory() -> Result<Self, DataError> {
        Self::setup(Connection::open_in_memory()?, None)
    }

    /// 还没有时新建，只有属主能读写。
    pub fn open(path: &Path) -> Result<Self, DataError> {
        // 不能用的在按能写打开之前就拒绝：那样打开、关上会把 WAL 写回去。有 WAL 时 SQLite 可能在旁边建一个
        // -shm。这里读不出来的（有没有写完的回滚日志）接着往下：SQLite 退回那次没写完的改动，再看一次。
        if let Ok(c) = crate::recovery::open_untouched(path)
            && version_of(&c).is_ok()
        {
            usable_version(&c)?;
        }
        create_private(path);
        Self::setup(Connection::open(path)?, Some(path.to_path_buf()))
    }

    fn setup(mut conn: Connection, path: Option<std::path::PathBuf>) -> Result<Self, DataError> {
        // 别的进程正在写时等一下（默认只等 5 秒：盘很忙时一次落盘就可能要几秒）。
        conn.busy_timeout(BUSY_WAIT)?;
        let ready = usable_version(&conn)? == SCHEMA_VERSION;
        // 内存数据库不支持 WAL，这条对它是空操作。
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        conn.execute_batch("PRAGMA synchronous=FULL;")?;
        // 事务一开始就拿写锁：先读后写的，读了之后别的进程（命令行改设置）提交过，再写就一定失败。
        conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
        if !ready {
            let tx = conn.transaction()?;
            // 拿到写锁之后再看一次：别的进程可能刚建好。
            match usable_version(&tx)? {
                0 => tx.execute_batch(SCHEMA)?,
                from => upgrade(&tx, from)?,
            }
            tx.execute_batch(&format!(
                "PRAGMA application_id={APPLICATION_ID}; PRAGMA user_version={SCHEMA_VERSION}"
            ))?;
            tx.commit()?;
        }
        Ok(Self {
            conn: Mutex::new(Some(conn)),
            file: path.as_deref().and_then(file_id),
            path,
            readers: Readers::default(),
            keys: Default::default(),
        })
    }

    /// 元数据库的文件已经不在它的路径上了（被删掉、挪走或者换成了别的），数据只剩这个连接还拿着。
    fn detached(&self) -> bool {
        self.path
            .as_deref()
            .is_some_and(|p| !p.exists() || file_id(p) != self.file)
    }

    /// 把元数据库的一致快照写到 `dest`（不能已存在），并做完整性检查。文件里的元数据库另开一个
    /// 只读连接，在一个读事务里整个写出去（`VACUUM INTO`），读写照常进行、不用等它；内存里的
    /// 和文件已经不在原处的只能在写连接上做，期间别的操作等着。失败时删掉写了一半的 `dest`。
    pub fn snapshot_to(&self, dest: &Path) -> Result<(), DataError> {
        if dest.exists() {
            return Err(DataError::Meta(format!(
                "{} 已存在，不覆盖",
                dest.display()
            )));
        }
        let result = (|| {
            let target = dest
                .to_str()
                .ok_or_else(|| DataError::Meta(format!("路径不是 UTF-8：{}", dest.display())))?;
            create_private(dest);
            match &self.path {
                Some(path) if !self.detached() => {
                    let c = open_read_only(path)?;
                    c.execute("VACUUM INTO ?1", [target])?;
                }
                _ => {
                    self.with(|c| Ok(c.execute("VACUUM INTO ?1", [target])?))?;
                }
            }
            let out = Connection::open(dest)?;
            // 取快照的这个任务自己还在进行：不留在快照里，否则恢复出来总说它“被中断”。
            out.execute(
                "DELETE FROM task_record WHERE outcome IS NULL AND kind = 'snapshot'",
                [],
            )?;
            let check: String = out.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            if check != "ok" {
                return Err(DataError::Meta(format!("快照没有通过完整性检查：{check}")));
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(dest);
        }
        result
    }

    /// 元数据库现在有多大（页数乘页大小）：取快照的临时文件最多这么大。
    pub(crate) fn size(&self) -> Result<u64, DataError> {
        self.with(|c| {
            let pages: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            let page: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            Ok((pages * page) as u64)
        })
    }

    /// 元数据库文件的路径；内存里的是 `None`。
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 这台机器上别的用户读不读得到元数据库（或它的 WAL）：文件的权限位允许，所在的目录也进得去。更上面
    /// 的目录不看。Windows 上不知道，算读不到。
    pub fn readable_by_others(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Some(path) = &self.path else {
                return false;
            };
            let mode = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.mode());
            let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
            let mut wal = path.clone().into_os_string();
            wal.push("-wal");
            let files = mode(path) | mode(Path::new(&wal));
            let dir = mode(dir.unwrap_or(Path::new(".")));
            // 组和其他人各看各的：既能进目录，又能读文件。
            [(0o010, 0o040), (0o001, 0o004)]
                .iter()
                .any(|(enter, read)| dir & enter != 0 && files & read != 0)
        }
        #[cfg(not(unix))]
        false
    }

    /// 文件系统 id：创建文件系统时生成的 128 位随机数，写成 32 个十六进制字符。快照的名字带着它。
    pub fn fs_id(&self) -> Result<String, DataError> {
        self.get_param("fs_id")?
            .filter(|v| crate::util::parse_hex16(v).is_some())
            .ok_or_else(|| DataError::Meta("没有文件系统 id".into()))
    }

    /// 同 [`param`]。
    pub(crate) fn get_param(&self, key: &str) -> Result<Option<String>, DataError> {
        self.with(|c| param(c, key))
    }

    /// 同 [`set_param`]。
    pub(crate) fn put_param(&self, key: &str, value: Option<&str>) -> Result<(), DataError> {
        self.with(|c| set_param(c, key, value))
    }

    /// 把元数据库的一致快照写到 `dest`（不能已存在）。可以在使用中进行：
    /// 备份期间其他操作会等待，备份完成的文件是一个完整可用的数据库。
    pub fn backup_to(&self, dest: &Path) -> Result<(), DataError> {
        if dest.exists() {
            return Err(DataError::Meta(format!(
                "{} 已存在，不覆盖",
                dest.display()
            )));
        }
        self.with(|c| copy_database(c, dest))
    }

    /// 检查 `path` 是不是一个完整的元数据库：这个程序打得开、通过完整性检查、已经创建过文件系统。不改动它
    /// 和它的 WAL（有 WAL 时 SQLite 可能在旁边建一个 -shm）。
    pub fn check(path: &Path) -> Result<(), DataError> {
        Self::check_connection(&crate::recovery::open_untouched(path)?)
    }

    /// 同 [`Meta::check`]，用已经打开的连接。
    pub(crate) fn check_connection(c: &Connection) -> Result<(), DataError> {
        usable_version(c)?;
        let check: String = c
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(|e| DataError::Meta(format!("不是有效的元数据库：{e}")))?;
        if check != "ok" {
            return Err(DataError::Meta(format!("完整性检查失败：{check}")));
        }
        let has: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM param WHERE key='tile_size'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| DataError::Meta(format!("不是文件系统的元数据库：{e}")))?;
        if has == 0 {
            return Err(DataError::Meta("还没有创建过文件系统".into()));
        }
        Ok(())
    }

    /// 拿着连接的操作崩溃过也接着用：没有提交的事务在丢掉时已经退回，不在事务里的一次只做一条语句，所以
    /// 库里没有做了一半的。
    fn conn(&self) -> MutexGuard<'_, Option<Connection>> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 在连接上执行一段操作。需要事务的由调用方自己开；不止一条改动的都要放在事务里。
    pub fn with<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        match self.conn().as_mut() {
            Some(c) => f(c),
            None => Err(stopped()),
        }
    }

    /// 正在停止：打断 [`Meta::read`] 里长时间的读，之后的也都返回错误。
    pub fn stop_reading(&self) {
        let mut readers = self.readers.state.lock().unwrap();
        readers.stopping = true;
        for (_, r) in &readers.open {
            r.interrupt();
        }
    }

    fn stopping(&self) -> bool {
        self.readers.state.lock().unwrap().stopping
    }

    fn start_reading(&self, c: &Connection) -> Result<Reading<'_>, DataError> {
        let mut readers = self.readers.state.lock().unwrap();
        if readers.stopping {
            return Err(stopped());
        }
        let id = readers.next;
        readers.next += 1;
        readers.open.push((id, c.get_interrupt_handle()));
        Ok(Reading(&self.readers, id))
    }

    /// 关闭元数据库：WAL 里的改动都写回元数据库文件，旁边不再留 `-wal` 和 `-shm`。等进行中的操作做完
    /// 才关，之后的操作都返回错误。常驻进程停止时用：那时还有别处拿着它，不能靠丢掉最后一个引用来关。
    ///
    /// 文件已经不在原处时不写回：旁边的 WAL 可能是用户仅剩的，不动它。
    pub fn close(&self) -> Result<(), DataError> {
        self.stop_reading();
        {
            // 被打断的马上就停；等它们放开连接，才写得回去。
            let open = self.readers.state.lock().unwrap();
            let limit = std::time::Duration::from_secs(5);
            let left = |s: &mut ReadersState| !s.open.is_empty();
            drop(self.readers.changed.wait_timeout_while(open, limit, left));
        }
        let detached = self.detached();
        let Some(conn) = self.conn().take() else {
            return Ok(());
        };
        // 还有别的连接（卡住的快照）时，关闭这个连接不会写回：先写回一次。
        let written = if detached {
            Ok(false)
        } else {
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        };
        conn.close().map_err(|(_, e)| e)?;
        match written? {
            true => Err(DataError::Meta("别的连接还在读，没有全部写回".into())),
            false => Ok(()),
        }
    }

    /// 在一个读事务里做一段可能要花些时间的只读的事：从头到尾看到的是同一个时刻的内容。文件里的
    /// 元数据库另开一个只读连接，期间别的操作照常；内存里的和文件已经不在原处的只能在写连接上做，
    /// 期间别的操作等着。
    pub(crate) fn read<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        match &self.path {
            Some(path) if !self.detached() => {
                // 停止之后连打开都不行：打开就会在旁边留下 WAL。
                if self.stopping() {
                    return Err(stopped());
                }
                let mut c = open_read_only(path)?;
                // 排序和来回查索引用，比默认的 2 MiB 多一些；再多也快不了多少，只是多占内存。
                c.execute_batch("PRAGMA cache_size=-16384")?;
                let reading = self.start_reading(&c)?;
                let result = c
                    .transaction()
                    .map_err(DataError::from)
                    .and_then(|tx| f(&tx));
                // 先关掉连接再说读完了：元数据库等的就是没有别的连接。
                drop(c);
                drop(reading);
                // 被打断的说清为什么，不说成元数据库出错。
                match result {
                    Err(_) if self.stopping() => Err(stopped()),
                    r => r,
                }
            }
            _ => self.with(|c| f(c)),
        }
    }

    /// 记下创建文件系统时定下、之后不可改的：tile 大小、创建时间（毫秒）、随机的文件系统 id。已经创建过
    /// 则返回错误。
    pub fn init(&self, tile_size: u64, now_ms: u64) -> Result<(), DataError> {
        let fs_id = crate::util::hex(&crate::util::random16());
        self.with(|c| {
            let tx = c.transaction()?;
            for (key, value) in [
                ("tile_size", tile_size.to_string()),
                ("created_at", now_ms.to_string()),
                ("fs_id", fs_id),
            ] {
                let new = tx.execute(
                    "INSERT OR IGNORE INTO param(key, value) VALUES(?1, ?2)",
                    params![key, value],
                )?;
                if new == 0 {
                    return Err(DataError::Meta("已经创建过文件系统".into()));
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// 文件系统名称：只用来显示，可以随时改；没起过名字时是 `None`。
    pub fn fs_name(&self) -> Result<Option<String>, DataError> {
        Ok(self.get_param("name")?.filter(|n| !n.is_empty()))
    }

    /// 设置文件系统名称；首尾的空白去掉，空串表示清除。
    pub fn set_fs_name(&self, name: &str) -> Result<(), DataError> {
        self.put_param("name", Some(name.trim()))
    }

    /// 文件系统的创建时间（毫秒）。
    pub fn created_at(&self) -> Result<u64, DataError> {
        self.get_param("created_at")?
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| DataError::Meta("没有创建时间".into()))
    }

    /// 记下一次成功的备份：时间（毫秒）和备份到的文件。界面据此提醒多久没备份了。
    pub fn record_backup(&self, now_ms: u64, target: &str) -> Result<(), DataError> {
        self.put_param("last_backup_at", Some(&now_ms.to_string()))?;
        self.put_param("last_backup_target", Some(target))
    }

    /// 上一次备份的时间（毫秒）和目标；没有备份过是 `None`。
    pub fn last_backup(&self) -> Result<Option<(u64, String)>, DataError> {
        let at = self
            .get_param("last_backup_at")?
            .and_then(|v| v.parse().ok());
        let target = self.get_param("last_backup_target")?;
        Ok(at.map(|at| (at, target.unwrap_or_default())))
    }

    /// 记下一次整体检查的结果（数据层编码的一行文字）。
    pub(crate) fn record_check(&self, line: &str) -> Result<(), DataError> {
        self.put_param("last_check", Some(line))
    }

    pub(crate) fn last_check(&self) -> Result<Option<String>, DataError> {
        self.get_param("last_check")
    }

    /// 记下一轮做完的定期检查的结果（写法和整体检查的一样）。
    pub(crate) fn record_periodic_check(&self, line: &str) -> Result<(), DataError> {
        self.put_param("last_periodic_check", Some(line))
    }

    pub(crate) fn last_periodic_check(&self) -> Result<Option<String>, DataError> {
        self.get_param("last_periodic_check")
    }

    pub fn tile_size(&self) -> Result<Option<u64>, DataError> {
        self.with(|c| {
            let v: Option<String> = c
                .query_row("SELECT value FROM param WHERE key='tile_size'", [], |r| {
                    r.get(0)
                })
                .optional()?;
            match v {
                None => Ok(None),
                Some(s) => s
                    .parse()
                    .map(Some)
                    .map_err(|_| DataError::Meta(format!("tile_size 不是整数：{s}"))),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 读 `path` 单独的一份拷贝里的文件系统名称：没有写回、只在 WAL 里的改动看不到。
    fn name_in_file(path: &Path) -> Option<String> {
        let copy = path.with_extension("copy");
        std::fs::copy(path, &copy).unwrap();
        let name = Meta::open(&copy).unwrap().fs_name().unwrap();
        std::fs::remove_file(&copy).unwrap();
        name
    }

    #[test]
    fn closing_leaves_one_complete_file_even_while_others_still_hold_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let m = std::sync::Arc::new(Meta::open(&path).unwrap());
        let elsewhere = m.clone();
        m.set_fs_name("a").unwrap();
        assert_eq!(name_in_file(&path), None, "改动还只在 WAL 里");
        m.close().unwrap();
        assert_eq!(name_in_file(&path).as_deref(), Some("a"));
        assert!(!dir.path().join("m.db-wal").exists() && !dir.path().join("m.db-shm").exists());
        let e = elsewhere.set_fs_name("b").unwrap_err().to_string();
        assert!(e.contains("已经关闭"), "{e}");
        m.close().unwrap();

        // 另一个连接（卡住的快照）还开着：旁边的文件要留给它，改动照样写回了。
        let m = Meta::open(&path).unwrap();
        let other = Connection::open(&path).unwrap();
        let _: i64 = other
            .query_row("SELECT COUNT(*) FROM param", [], |r| r.get(0))
            .unwrap();
        m.set_fs_name("c").unwrap();
        m.close().unwrap();
        assert_eq!(name_in_file(&path).as_deref(), Some("c"));
    }

    /// 文件被挪走了：旁边的 WAL 可能是用户仅剩的，关闭时不动它。
    #[cfg(unix)]
    #[test]
    fn closing_a_database_that_was_moved_away_leaves_its_wal_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let m = Meta::open(&path).unwrap();
        m.set_fs_name("a").unwrap();
        let wal = dir.path().join("m.db-wal");
        let kept = std::fs::read(&wal).unwrap();
        std::fs::rename(&path, dir.path().join("moved.db")).unwrap();
        m.close().unwrap();
        assert!(!kept.is_empty() && std::fs::read(&wal).unwrap() == kept);
    }

    /// 停止时打断长时间的读：不等它读完，元数据库照样收得了尾，旁边不留 WAL。
    #[test]
    fn closing_interrupts_a_long_read_and_leaves_no_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let m = Meta::open(&path).unwrap();
        m.set_fs_name("x").unwrap();
        let (started, wait) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let read = s.spawn(|| {
                m.read(|c| {
                    started.send(()).unwrap();
                    // 永远数不完。
                    let sql = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n)
                               SELECT COUNT(*) FROM n";
                    Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))?)
                })
            });
            wait.recv().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            m.close().unwrap();
            assert_eq!(read.join().unwrap(), Err(stopped()));
        });
        assert!(m.read(|_| Ok(())).is_err(), "关闭之后不再另开连接");
        let wal = path.with_file_name("m.db-wal");
        assert!(!wal.exists());
    }

    /// 新建的是现在的版本，再打开不改它。更早的、更新的、别的程序的都拒绝，一个字节也不动，旁边也不留文件；
    /// 核对、从备份恢复用同一套判断。
    #[test]
    fn only_the_current_version_opens_and_others_are_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let m = Meta::open(&path).unwrap();
        m.init(16, 1).unwrap();
        assert_eq!(m.with(|c| Ok(version_of(c)?)).unwrap(), SCHEMA_VERSION);
        assert!(m.init(16, 1).is_err(), "只能创建一次");
        m.close().unwrap();
        let files = || std::fs::read_dir(dir.path()).unwrap().count();
        for (version, says) in [
            (1, "更早的版本"),
            (SCHEMA_VERSION - 1, "更早的版本"),
            (SCHEMA_VERSION + 1, "请升级程序"),
        ] {
            Connection::open(&path)
                .unwrap()
                .execute_batch(&format!("PRAGMA user_version={version}"))
                .unwrap();
            let before = std::fs::read(&path).unwrap();
            let target = dir.path().join("restored.db");
            for e in [
                Meta::open(&path).map(drop).unwrap_err().to_string(),
                Meta::check(&path).unwrap_err().to_string(),
                crate::recovery::restore(&path, &target).unwrap_err(),
            ] {
                assert!(e.contains(says), "{version}：{e}");
            }
            assert_eq!(std::fs::read(&path).unwrap(), before, "{version}");
            assert_eq!(files(), 1, "{version}");
        }
    }

    /// 别的程序的库，哪怕它的版本号碰巧一样：看得出来，一个字节也不动。
    #[test]
    fn a_database_of_another_program_is_refused_whatever_its_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other.db");
        for version in [0, SCHEMA_VERSION - 1, SCHEMA_VERSION, SCHEMA_VERSION + 1] {
            Connection::open(&path)
                .unwrap()
                .execute_batch(&format!(
                    "CREATE TABLE IF NOT EXISTS param(x); PRAGMA user_version={version}"
                ))
                .unwrap();
            let before = std::fs::read(&path).unwrap();
            for e in [
                Meta::open(&path).map(drop).unwrap_err().to_string(),
                Meta::check(&path).unwrap_err().to_string(),
            ] {
                assert!(e.contains("不是 FileStore 的元数据库"), "{version}：{e}");
            }
            assert_eq!(std::fs::read(&path).unwrap(), before, "{version}");
        }
    }

    /// 还有没写回的 WAL 的旧库：拒绝时 WAL 也不动。
    #[test]
    fn a_refused_database_keeps_its_wal() {
        let dir = tempfile::tempdir().unwrap();
        let (live, path) = (dir.path().join("live.db"), dir.path().join("m.db"));
        let m = Meta::open(&live).unwrap();
        m.with(|c| Ok(c.execute_batch("PRAGMA user_version=5")?))
            .unwrap();
        let wal = |p: &Path| p.with_extension("db-wal");
        std::fs::copy(&live, &path).unwrap();
        std::fs::copy(wal(&live), wal(&path)).unwrap();
        let read = |p: &Path| (std::fs::read(p).unwrap(), std::fs::read(wal(p)).unwrap());
        let before = read(&path);
        let e = Meta::open(&path).map(drop).unwrap_err().to_string();
        assert!(e.contains("更早的版本"), "{e}");
        assert!(read(&path) == before);
    }

    /// 命令行改设置时常驻进程正好也在提交：后来的等一下，不报“database is locked”。先读后写的事务读了
    /// 之后别处提交过，再写就一定失败，等也没用，所以一开始就要拿写锁。
    #[test]
    fn a_transaction_that_reads_first_waits_for_the_other_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fs.db");
        let (a, b) = (Meta::open(&path).unwrap(), Meta::open(&path).unwrap());
        let add = "INSERT INTO param(key, value) VALUES('n', '1')
                   ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1";
        std::thread::scope(|s| {
            a.with(|c| {
                let tx = c.transaction()?;
                let _: i64 = tx.query_row("SELECT COUNT(*) FROM param", [], |r| r.get(0))?;
                let other = s.spawn(|| b.with(|c| Ok(c.execute(add, [])?)).unwrap());
                std::thread::sleep(std::time::Duration::from_millis(200));
                assert!(!other.is_finished());
                tx.execute(add, [])?;
                tx.commit()?;
                Ok(())
            })
            .unwrap()
        });
        let n: String = a
            .with(|c| Ok(c.query_row("SELECT value FROM param WHERE key='n'", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(n, "2");
    }

    /// 事务做到一半崩溃：没有提交的一点不留，之后照常读写、关闭。
    #[test]
    fn a_panic_halfway_through_a_transaction_leaves_nothing_and_does_not_stop_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let m = Meta::open(&dir.path().join("fs.db")).unwrap();
        let count = |c: &Connection| -> Result<i64, DataError> {
            Ok(c.query_row("SELECT COUNT(*) FROM param", [], |r| r.get(0))?)
        };
        let add = "INSERT INTO param(key, value) VALUES(?1, '1')";
        m.with(|c| Ok(c.execute(add, ["a"])?)).unwrap();
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            m.with(|c| -> Result<(), DataError> {
                let tx = c.transaction()?;
                tx.execute(add, ["b"])?;
                tx.execute("DELETE FROM param WHERE key='a'", [])?;
                // 查询读到一半，语句还开着。
                let mut st = tx.prepare_cached("SELECT key FROM param")?;
                let mut rows = st.query([])?;
                rows.next()?;
                panic!("测试");
            })
        }));
        assert!(died.is_err());
        let keys = |c: &mut Connection| {
            let sql = "SELECT group_concat(key) FROM param";
            Ok(c.query_row(sql, [], |r| r.get::<_, String>(0))?)
        };
        assert_eq!(m.with(keys).unwrap(), "a");
        // 能再开事务：上一个没有留着。
        m.with(|c| {
            let tx = c.transaction()?;
            tx.execute(add, ["c"])?;
            Ok(tx.commit()?)
        })
        .unwrap();
        assert_eq!(
            (m.with(|c| count(c)).unwrap(), m.read(count).unwrap()),
            (2, 2)
        );
        m.close().unwrap();
    }
}
