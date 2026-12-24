//! 元数据库（SQLite）。访问集中在这里和数据层的少数几处。
//!
//! 单进程写入：所有语句通过同一个连接串行执行。

use std::path::Path;
use std::sync::{Condvar, Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, params};

use crate::data::DataError;

/// 元数据库的结构版本。改了表结构就加一，并在 `migrate` 里加上从上一版升级的步骤。
pub const SCHEMA_VERSION: i64 = 26;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS param(
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS blob(
    blob_id BLOB PRIMARY KEY,
    length INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    delete_started_at INTEGER
);
CREATE TABLE IF NOT EXISTS slice(
    blob_id BLOB NOT NULL,
    tile_idx INTEGER NOT NULL,
    blob_offset INTEGER NOT NULL,
    length INTEGER NOT NULL,
    object_id BLOB NOT NULL,
    object_offset INTEGER NOT NULL,
    seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS slice_by_tile ON slice(blob_id, tile_idx, seq);
CREATE INDEX IF NOT EXISTS slice_by_object ON slice(object_id);
CREATE TABLE IF NOT EXISTS tile_state(
    blob_id BLOB NOT NULL,
    tile_idx INTEGER NOT NULL,
    version INTEGER NOT NULL,
    last_write INTEGER NOT NULL,
    PRIMARY KEY(blob_id, tile_idx)
);
CREATE TABLE IF NOT EXISTS object(
    object_id BLOB PRIMARY KEY,
    size INTEGER NOT NULL,
    stored_size INTEGER NOT NULL,
    checksum INTEGER NOT NULL,
    codec TEXT NOT NULL,
    live_bytes INTEGER NOT NULL,
    incompressible INTEGER NOT NULL DEFAULT 0,
    undecodable TEXT
);
CREATE INDEX IF NOT EXISTS object_undecodable ON object(object_id)
    WHERE undecodable IS NOT NULL;
CREATE TABLE IF NOT EXISTS replica(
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
CREATE INDEX IF NOT EXISTS replica_encrypted ON replica(location_id, key_id)
    WHERE key_id <> x'00000000000000000000000000000000';
CREATE INDEX IF NOT EXISTS replica_quarantined ON replica(location_id, object_id)
    WHERE quarantined_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS replica_verified ON replica(location_id, verified_at)
    WHERE quarantined_at IS NULL;
CREATE TABLE IF NOT EXISTS location(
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
    key_file_stale INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS master_key(
    key_id BLOB PRIMARY KEY,
    algorithm TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    locked_by BLOB,
    locked BLOB,
    leaked INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS data_key(
    key_id BLOB PRIMARY KEY,
    location_id BLOB NOT NULL,
    algorithm TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    locked_by BLOB NOT NULL,
    locked BLOB NOT NULL,
    leaked INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS data_key_by_location ON data_key(location_id);
CREATE TABLE IF NOT EXISTS inode(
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
CREATE TABLE IF NOT EXISTS dentry(
    parent INTEGER NOT NULL,
    name TEXT NOT NULL,
    ino INTEGER NOT NULL,
    pos INTEGER NOT NULL,
    PRIMARY KEY(parent, name)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS dentry_by_ino ON dentry(ino);
CREATE INDEX IF NOT EXISTS dentry_by_pos ON dentry(parent, pos, ino);
CREATE TABLE IF NOT EXISTS xattr(
    ino INTEGER NOT NULL,
    name TEXT NOT NULL,
    value BLOB NOT NULL,
    PRIMARY KEY(ino, name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS repair_held(
    object_id BLOB NOT NULL,
    location_id BLOB NOT NULL,
    reason TEXT NOT NULL,
    found_at INTEGER NOT NULL,
    PRIMARY KEY(location_id, object_id)
);
CREATE INDEX IF NOT EXISTS inode_by_blob ON inode(blob_id);
CREATE TABLE IF NOT EXISTS file_tag(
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
CREATE INDEX IF NOT EXISTS file_tag_by_value ON file_tag(key, value);
CREATE INDEX IF NOT EXISTS file_tag_by_rule ON file_tag(rule_id) WHERE rule_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS file_rule(
    rule_id INTEGER PRIMARY KEY AUTOINCREMENT,
    dir_ino INTEGER UNIQUE,
    last_path TEXT NOT NULL DEFAULT '',
    orphaned_at INTEGER
);
CREATE TABLE IF NOT EXISTS file_rule_line(
    rule_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    extensions TEXT NOT NULL,
    tags TEXT NOT NULL,
    PRIMARY KEY(rule_id, position)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS replica_requirement(
    requirement_id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS replica_requirement_clause(
    requirement_id INTEGER NOT NULL,
    position INTEGER NOT NULL,
    count INTEGER,
    selector TEXT NOT NULL,
    spread_by TEXT,
    PRIMARY KEY(requirement_id, position)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS binding(
    binding_id INTEGER PRIMARY KEY AUTOINCREMENT,
    position INTEGER NOT NULL,
    condition TEXT NOT NULL,
    expected_placement INTEGER,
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
CREATE TABLE IF NOT EXISTS fs_level_settings(
    id INTEGER PRIMARY KEY CHECK(id = 1),
    expected_placement INTEGER,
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
CREATE TABLE IF NOT EXISTS gc_queue(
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
CREATE TABLE IF NOT EXISTS task_record(
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    origin TEXT NOT NULL,
    target TEXT,
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    outcome TEXT,
    message TEXT
);
CREATE TABLE IF NOT EXISTS event(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    text TEXT NOT NULL
);
";

/// 版本 4 之前的表名（复数）和现在的表名。
const RENAMED_IN_4: [(&str, &str); 9] = [
    ("params", "param"),
    ("blobs", "blob"),
    ("slices", "slice"),
    ("objects", "object"),
    ("replicas", "replica"),
    ("locations", "location"),
    ("inodes", "inode"),
    ("dentries", "dentry"),
    ("xattrs", "xattr"),
];

fn has_table(conn: &Connection, name: &str) -> Result<bool, DataError> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        params![name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, DataError> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name=?2",
        params![table, column],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// 从 `from` 版本逐版升级到当前版本，在建表之前执行：旧库里的表这时还是旧的名字和结构，
/// 旧库里没有的表由之后的建表补上。全新的库 `from` 是 0，什么也不做。
fn migrate(conn: &mut Connection, from: i64) -> Result<(), DataError> {
    let tx = conn.transaction()?;
    // 版本 2：inode 增加设备号，用来支持设备文件。
    if from == 1 && has_table(&tx, "inodes")? && !has_column(&tx, "inodes", "rdev")? {
        tx.execute_batch("ALTER TABLE inodes ADD COLUMN rdev INTEGER NOT NULL DEFAULT 0")?;
    }
    // 版本 3：副本记录最后核对时间。
    if (1..3).contains(&from)
        && has_table(&tx, "replicas")?
        && !has_column(&tx, "replicas", "verified_at")?
    {
        tx.execute_batch("ALTER TABLE replicas ADD COLUMN verified_at INTEGER")?;
    }
    // 版本 4：表名不变复数，和代码里的名字一致；索引跟着改名，由建表重新建出。
    if (1..4).contains(&from) {
        for (old, new) in RENAMED_IN_4 {
            if has_table(&tx, old)? {
                tx.execute_batch(&format!("ALTER TABLE {old} RENAME TO {new}"))?;
            }
        }
        tx.execute_batch(
            "DROP INDEX IF EXISTS slices_by_tile;
             DROP INDEX IF EXISTS slices_by_object;
             DROP INDEX IF EXISTS dentries_ino;",
        )?;
    }
    // 版本 5：存储位置的“意图”改叫“期望状态”，排空的值从进行时改成目标状态。
    if (1..5).contains(&from)
        && has_table(&tx, "location")?
        && has_column(&tx, "location", "intent")?
    {
        tx.execute_batch(
            "ALTER TABLE location RENAME COLUMN intent TO desired;
             UPDATE location SET desired='drained' WHERE desired='draining';",
        )?;
    }
    // 版本 6：副本记录增加隔离的时间和原因；被隔离的副本另有索引，由建表建出。
    if (1..6).contains(&from)
        && has_table(&tx, "replica")?
        && !has_column(&tx, "replica", "quarantined_at")?
    {
        tx.execute_batch(
            "ALTER TABLE replica ADD COLUMN quarantined_at INTEGER;
             ALTER TABLE replica ADD COLUMN quarantine_reason TEXT;",
        )?;
    }
    // 版本 7：副本记录增加备用副本的标记；已有的副本都不是。
    if (1..7).contains(&from)
        && has_table(&tx, "replica")?
        && !has_column(&tx, "replica", "fallback")?
    {
        tx.execute_batch("ALTER TABLE replica ADD COLUMN fallback INTEGER NOT NULL DEFAULT 0")?;
    }
    // 版本 8：存储位置记下排空时可不可以用备用存储位置，只在排空时有值。已经在排空的
    // 照旧可以用（这一版之前的排空都是这样）。
    if (1..8).contains(&from)
        && has_table(&tx, "location")?
        && !has_column(&tx, "location", "drain_fallback")?
    {
        tx.execute_batch(
            "ALTER TABLE location ADD COLUMN drain_fallback INTEGER;
             UPDATE location SET drain_fallback=1 WHERE desired='drained';",
        )?;
    }
    // 版本 9：暂停了自动修复的存储位置上没有隔离的有问题的副本（`repair_held`），新表由建表建出。
    // 版本 10：存储位置自己的保留空间（`reserve`），空表示沿用文件系统级的设置；已有的都沿用。
    if (1..10).contains(&from)
        && has_table(&tx, "location")?
        && !has_column(&tx, "location", "reserve")?
    {
        tx.execute_batch("ALTER TABLE location ADD COLUMN reserve TEXT")?;
    }
    // 版本 11：待删除表标出进行中的写入和复制的登记（`lease`）。升级时没有进行中的操作，
    // 已有的记录都是要删的文件。
    if (1..11).contains(&from)
        && has_table(&tx, "gc_queue")?
        && !has_column(&tx, "gc_queue", "lease")?
    {
        tx.execute_batch("ALTER TABLE gc_queue ADD COLUMN lease INTEGER NOT NULL DEFAULT 0")?;
    }
    // 版本 20：目录项记下它在目录里的位置（`pos`），读目录按它往下读；它的索引由建表建出。
    // 要在版本 12 那一步之前：那里会按现在的结构建表和索引。
    if (1..20).contains(&from) && has_table(&tx, "dentry")? && !has_column(&tx, "dentry", "pos")? {
        tx.execute_batch("ALTER TABLE dentry ADD COLUMN pos INTEGER NOT NULL DEFAULT 0")?;
        crate::naming::place_all(&tx)?;
    }
    // 版本 22：object 记下试过、压不动，手动整理不再一遍遍读它。已有的都没有试过。
    if (1..22).contains(&from)
        && has_table(&tx, "object")?
        && !has_column(&tx, "object", "incompressible")?
    {
        tx.execute_batch(
            "ALTER TABLE object ADD COLUMN incompressible INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    // 版本 23：object 记下存下的字节完好却解不开的原因；它的索引由建表建出，所以也要在版本 12 之前。
    if (1..23).contains(&from)
        && has_table(&tx, "object")?
        && !has_column(&tx, "object", "undecodable")?
    {
        tx.execute_batch("ALTER TABLE object ADD COLUMN undecodable TEXT")?;
    }
    // 版本 24：加密。副本、待删除的记录和存储位置记着数据密钥（`key_id`，全 0 是没有加密），已有的都没有
    // 加密；待删除表的主键因此多一列，要重建；锁好的密钥的两张新表由建表建出。原来预留、从来没有用过的
    // `object.key_id` 去掉。索引由建表建出，所以也要在版本 12 之前。
    if (1..24).contains(&from) {
        const PLAIN: &str = "BLOB NOT NULL DEFAULT x'00000000000000000000000000000000'";
        for table in ["replica", "location"] {
            if has_table(&tx, table)? && !has_column(&tx, table, "key_id")? {
                tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN key_id {PLAIN}"))?;
            }
        }
        if has_table(&tx, "location")? && !has_column(&tx, "location", "key_file_seq")? {
            tx.execute_batch(
                "ALTER TABLE location ADD COLUMN key_file_seq INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE location ADD COLUMN key_file_master BLOB;
                 ALTER TABLE location ADD COLUMN settled_key BLOB;",
            )?;
        }
        if has_table(&tx, "object")? && has_column(&tx, "object", "key_id")? {
            tx.execute_batch("ALTER TABLE object DROP COLUMN key_id")?;
        }
        if has_table(&tx, "gc_queue")? && !has_column(&tx, "gc_queue", "key_id")? {
            // 大小：object 的记录还在的说得出，别的不知道。
            let known_size = match has_table(&tx, "object")? {
                true => "(SELECT o.stored_size FROM object o WHERE o.object_id = g.object_id)",
                false => "NULL",
            };
            tx.execute_batch(&format!(
                "ALTER TABLE gc_queue RENAME TO gc_queue_before_24;
                 CREATE TABLE gc_queue(
                     object_id BLOB NOT NULL,
                     location_id BLOB NOT NULL,
                     due_at INTEGER NOT NULL,
                     claimed INTEGER NOT NULL DEFAULT 0,
                     lease INTEGER NOT NULL DEFAULT 0,
                     key_id {PLAIN},
                     file_size INTEGER,
                     PRIMARY KEY(object_id, location_id, key_id)
                 );
                 INSERT INTO gc_queue(object_id, location_id, due_at, claimed, lease, file_size)
                     SELECT g.object_id, g.location_id, g.due_at, g.claimed, g.lease,
                            {known_size}
                     FROM gc_queue_before_24 g;
                 DROP TABLE gc_queue_before_24;"
            ))?;
        }
    }
    // 版本 25：密钥记下是不是怀疑泄露时已经有的（`leaked`），存储位置记下密钥文件要不要重新写；版本 24 刚有时待删除表还没有文件的大小，
    // 那时升级的补上。
    if (1..25).contains(&from) {
        for (table, column, kind) in [
            ("gc_queue", "file_size", "INTEGER"),
            ("location", "settled_key", "BLOB"),
            ("location", "key_file_stale", "INTEGER NOT NULL DEFAULT 0"),
            ("data_key", "leaked", "INTEGER NOT NULL DEFAULT 0"),
            ("master_key", "leaked", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            if has_table(&tx, table)? && !has_column(&tx, table, column)? {
                tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
            }
        }
    }
    // 版本 26：待删除表记下用户说了不等哪个存储位置（`trusted`）。已有的不知道，照没有说过算。
    if (1..26).contains(&from)
        && has_table(&tx, "gc_queue")?
        && !has_column(&tx, "gc_queue", "trusted")?
    {
        tx.execute_batch("ALTER TABLE gc_queue ADD COLUMN trusted BLOB")?;
    }
    // 版本 12：文件标签（`file_tag`）、起了名字的副本要求、绑定和文件系统级设置的表。
    // 原来存在 `param` 里的全局策略变成文件系统级设置：预期位置、读缓存、写缓存改成引用
    // 自动生成的副本要求；没有存过的部分不设置，用内置默认（和原来没有存过时的默认值相同）。
    if (1..12).contains(&from) && has_table(&tx, "param")? {
        tx.execute_batch(SCHEMA)?;
        crate::policy_store::migrate_params(&tx)?;
    }
    // 版本 13：存储位置自己的定期检查周期（`check_every`），空表示跟随文件系统级的设置；
    // 已有的都跟随。
    if (1..13).contains(&from)
        && has_table(&tx, "location")?
        && !has_column(&tx, "location", "check_every")?
    {
        tx.execute_batch("ALTER TABLE location ADD COLUMN check_every TEXT")?;
    }
    // 版本 14：后台任务的记录（`task_record`）和后台事件（`event`）记进元数据库。两张都是新表，
    // 由建表补上，升级时没有要改的。
    // 版本 15：算定期检查到期的副本用的索引（`replica_verified`），由建表建出。
    // 版本 16：新文件规则（`file_rule`、`file_rule_line`，新表由建表建出）；文件标签记下类别
    // （`by_rule`）和打它的规则（`rule_id`）。已有的标签都是非规则的。
    if (1..16).contains(&from)
        && has_table(&tx, "file_tag")?
        && !has_column(&tx, "file_tag", "by_rule")?
    {
        tx.execute_batch(
            "ALTER TABLE file_tag ADD COLUMN by_rule INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE file_tag ADD COLUMN rule_id INTEGER;",
        )?;
    }
    // 版本 17：存储位置记下下线或排空之前的期望状态（`resume_desired`，启用或只读），上线和
    // 取消排空时回到它。已经下线或排空的不知道之前是什么，按启用算（和以前一样）。
    if (1..17).contains(&from)
        && has_table(&tx, "location")?
        && !has_column(&tx, "location", "resume_desired")?
    {
        tx.execute_batch("ALTER TABLE location ADD COLUMN resume_desired TEXT")?;
    }
    // 版本 18：存储位置的期望状态多了“待启用”（`desired` 的新值 `pending`），新添加的才有。表不变，
    // 已有的存储位置照旧；加版本号是为了让不认识它的旧程序拒绝打开，而不是读到一半出错。
    // 版本 19：存储位置记下意外离线后要不要自动恢复（`auto_online`），已有的都要。
    if (1..19).contains(&from)
        && has_table(&tx, "location")?
        && !has_column(&tx, "location", "auto_online")?
    {
        tx.execute_batch("ALTER TABLE location ADD COLUMN auto_online INTEGER NOT NULL DEFAULT 1")?;
    }
    // 版本 21：object 可以是压缩过的（`object.codec` 的新值 `zstd`）。表不变，已有的都是原样存的；加版本号
    // 是为了让不认识它的旧程序拒绝打开，而不是把压缩过的字节当成内容。
    tx.commit()?;
    Ok(())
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
        create_private(path);
        Self::setup(Connection::open(path)?, Some(path.to_path_buf()))
    }

    fn setup(mut conn: Connection, path: Option<std::path::PathBuf>) -> Result<Self, DataError> {
        // 别的进程正在写时等一下（默认只等 5 秒：盘很忙时一次落盘就可能要几秒）。
        conn.busy_timeout(BUSY_WAIT)?;
        // 内存数据库不支持 WAL，这条对它是空操作。
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        conn.execute_batch("PRAGMA synchronous=FULL;")?;
        // 事务一开始就拿写锁：先读后写的，读了之后别的进程（命令行改设置）提交过，再写就一定失败。
        conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let existing = has_table(&conn, "params")? || has_table(&conn, "param")?;
        if version > SCHEMA_VERSION {
            return Err(DataError::Meta(format!(
                "元数据库是更新的版本创建的（结构版本 {version}，本程序支持到 {SCHEMA_VERSION}），请升级程序"
            )));
        }
        // 没有版本号但已有表：第一版之前创建的，结构就是版本 1。
        let from = if existing && version == 0 { 1 } else { version };
        migrate(&mut conn, from)?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION}"))?;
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
    /// 较早创建、还没有它的元数据库在这里补上。
    pub fn fs_id(&self) -> Result<String, DataError> {
        if let Some(id) = self
            .param("fs_id")?
            .filter(|v| crate::util::parse_hex16(v).is_some())
        {
            return Ok(id);
        }
        let id = crate::util::hex(&crate::util::random16());
        self.with(|c| {
            // 只在还没有（或者读不懂）时写，两个调用同时补时以先写下的为准。
            c.execute(
                "INSERT INTO param(key, value) VALUES('fs_id', ?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value
                 WHERE length(param.value) != 32",
                params![id],
            )?;
            Ok(())
        })?;
        self.param("fs_id")?
            .ok_or_else(|| DataError::Meta("记不下文件系统 id".into()))
    }

    /// 读一个文件系统设置（`param` 表）。同一个库里别的模块（快照的设置）用。
    pub(crate) fn get_param(&self, key: &str) -> Result<Option<String>, DataError> {
        self.param(key)
    }

    /// 写一个文件系统设置；`None` 删掉它。
    pub(crate) fn put_param(&self, key: &str, value: Option<&str>) -> Result<(), DataError> {
        match value {
            Some(v) => self.set_param(key, v),
            None => self.with(|c| {
                c.execute("DELETE FROM param WHERE key=?1", [key])?;
                Ok(())
            }),
        }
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

    /// 检查 `path` 是不是一个完整的元数据库：能打开、通过完整性检查、已经创建过文件系统。不改动它，
    /// 也不在旁边留下 WAL 和共享内存。
    pub fn verify(path: &Path) -> Result<(), DataError> {
        Self::check_connection(&crate::recovery::open_untouched(path)?)
    }

    /// 同 [`Meta::verify`]，用已经打开的连接。
    pub(crate) fn check_connection(c: &Connection) -> Result<(), DataError> {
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

    /// 在连接上执行一段操作。需要事务的由调用方自己开。
    pub fn with<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let mut conn: MutexGuard<'_, Option<Connection>> = self.conn.lock().unwrap();
        match conn.as_mut() {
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
        let Some(conn) = self.conn.lock().unwrap().take() else {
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

    /// 写入创建文件系统时定下、之后不可改的参数。已经写过则返回错误。
    pub fn init_tile_size(&self, tile_size: u64) -> Result<(), DataError> {
        self.with(|c| {
            let n = c.execute(
                "INSERT OR IGNORE INTO param(key, value) VALUES('tile_size', ?1)",
                params![tile_size.to_string()],
            )?;
            if n == 0 {
                return Err(DataError::Meta("参数已经初始化".into()));
            }
            Ok(())
        })?;
        // 文件系统 id 也在创建时定下。
        self.fs_id().map(|_| ())
    }

    fn param(&self, key: &str) -> Result<Option<String>, DataError> {
        self.with(|c| {
            Ok(
                c.query_row("SELECT value FROM param WHERE key=?1", [key], |r| r.get(0))
                    .optional()?,
            )
        })
    }

    fn set_param(&self, key: &str, value: &str) -> Result<(), DataError> {
        self.with(|c| {
            c.execute(
                "INSERT INTO param(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, value],
            )?;
            Ok(())
        })
    }

    /// 文件系统名称：只用来显示，可以随时改；没起过名字时是 `None`。
    pub fn fs_name(&self) -> Result<Option<String>, DataError> {
        Ok(self.param("name")?.filter(|n| !n.is_empty()))
    }

    /// 设置文件系统名称；首尾的空白去掉，空串表示清除。
    pub fn set_fs_name(&self, name: &str) -> Result<(), DataError> {
        self.set_param("name", name.trim())
    }

    /// 记下文件系统的创建时间（毫秒）；已经记过的不改。
    pub fn init_created_at(&self, now_ms: u64) -> Result<(), DataError> {
        if self.param("created_at")?.is_none() {
            self.set_param("created_at", &now_ms.to_string())?;
        }
        Ok(())
    }

    /// 文件系统的创建时间（毫秒）；较早创建的元数据库没有记，是 `None`。
    pub fn created_at(&self) -> Result<Option<u64>, DataError> {
        Ok(self.param("created_at")?.and_then(|v| v.parse().ok()))
    }

    /// 记下一次成功的备份：时间（毫秒）和备份到的文件。界面据此提醒多久没备份了。
    pub fn record_backup(&self, now_ms: u64, target: &str) -> Result<(), DataError> {
        self.set_param("last_backup_at", &now_ms.to_string())?;
        self.set_param("last_backup_target", target)
    }

    /// 上一次备份的时间（毫秒）和目标；没有备份过是 `None`。
    pub fn last_backup(&self) -> Result<Option<(u64, String)>, DataError> {
        let at = self.param("last_backup_at")?.and_then(|v| v.parse().ok());
        let target = self.param("last_backup_target")?;
        Ok(at.map(|at| (at, target.unwrap_or_default())))
    }

    /// 记下一次整体检查的结果（数据层编码的一行文字）。
    pub(crate) fn record_check(&self, line: &str) -> Result<(), DataError> {
        self.set_param("last_check", line)
    }

    pub(crate) fn last_check(&self) -> Result<Option<String>, DataError> {
        self.param("last_check")
    }

    /// 记下一轮做完的定期检查的结果（写法和整体检查的一样）。
    pub(crate) fn record_periodic_check(&self, line: &str) -> Result<(), DataError> {
        self.set_param("last_periodic_check", line)
    }

    pub(crate) fn last_periodic_check(&self) -> Result<Option<String>, DataError> {
        self.param("last_periodic_check")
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
mod version_tests {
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

    #[test]
    fn a_version_1_database_is_upgraded_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 1 的 inodes 表：没有 rdev。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE params(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE inodes(ino INTEGER PRIMARY KEY AUTOINCREMENT, kind INTEGER NOT NULL,
                   mode INTEGER NOT NULL, uid INTEGER NOT NULL, gid INTEGER NOT NULL,
                   atime INTEGER NOT NULL, mtime INTEGER NOT NULL, ctime INTEGER NOT NULL,
                   nlink INTEGER NOT NULL, parent INTEGER NOT NULL DEFAULT 0, blob_id BLOB, target TEXT);
                 INSERT INTO inodes(kind, mode, uid, gid, atime, mtime, ctime, nlink) VALUES(1, 420, 0, 0, 1, 1, 1, 1);
                 PRAGMA user_version=1;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, rdev): (i64, i64) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT rdev FROM inode", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((v, rdev), (SCHEMA_VERSION, 0));
    }

    #[test]
    fn a_version_2_database_gets_the_verified_time_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE params(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE replicas(object_id BLOB NOT NULL, location_id BLOB NOT NULL,
                   expire_at INTEGER, PRIMARY KEY(object_id, location_id));
                 INSERT INTO replicas VALUES(x'01', x'02', NULL);
                 PRAGMA user_version=2;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, at): (i64, Option<i64>) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT verified_at FROM replica", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((v, at), (SCHEMA_VERSION, None));
    }

    const DENTRY_BY_POS: &str =
        "CREATE INDEX IF NOT EXISTS dentry_by_pos ON dentry(parent, pos, ino);\n";

    #[test]
    fn a_version_19_database_gets_positions_for_its_directory_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE dentry(parent INTEGER NOT NULL, name TEXT NOT NULL, ino INTEGER NOT NULL,
                   PRIMARY KEY(parent, name)) WITHOUT ROWID;
                 INSERT INTO dentry VALUES(1, 'a', 2), (1, 'b', 3), (2, 'a', 4);
                 PRAGMA user_version=19;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, rows): (i64, Vec<(i64, i64)>) = m
            .with(|c| {
                let mut st = c.prepare("SELECT ino, pos FROM dentry ORDER BY ino")?;
                let rows = st
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                Ok((c.query_row("PRAGMA user_version", [], |r| r.get(0))?, rows))
            })
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        // 都有了位置；同一个名字在不同的目录里位置相同，和新建时一样由名字决定。
        assert!(rows.iter().all(|r| r.1 > 2), "{rows:?}");
        assert!(rows[0].1 == rows[2].1 && rows[0].1 != rows[1].1, "{rows:?}");
    }

    #[test]
    fn a_version_3_database_gets_singular_table_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 3 的结构：表名是复数，索引是旧名字。
            let old = SCHEMA
                .replace(DENTRY_BY_POS, "")
                .replace(
                    "    pos INTEGER NOT NULL,\n    PRIMARY KEY(parent, name)",
                    "    PRIMARY KEY(parent, name)",
                )
                .replace("param(", "params(")
                .replace("blob(", "blobs(")
                .replace("slice(", "slices(")
                .replace("slice_by_tile", "slices_by_tile")
                .replace("slice_by_object", "slices_by_object")
                .replace("object(", "objects(")
                .replace("replica(", "replicas(")
                .replace("location(", "locations(")
                .replace("inode(", "inodes(")
                .replace("dentry(", "dentries(")
                .replace("dentry_by_ino", "dentries_ino")
                .replace("xattr(", "xattrs(");
            let c = Connection::open(&path).unwrap();
            c.execute_batch(&old).unwrap();
            c.execute_batch(
                "INSERT INTO params VALUES('tile_size', '65536');
                 INSERT INTO replicas(object_id, location_id) VALUES(x'01', x'02');
                 INSERT INTO dentries VALUES(1, 'a', 2);
                 PRAGMA user_version=3;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        assert_eq!(m.tile_size().unwrap(), Some(65536));
        let names = |kind: &str| -> Vec<String> {
            m.with(|c| {
                let mut st = c.prepare(
                    "SELECT name FROM sqlite_master WHERE type=?1 AND name NOT LIKE 'sqlite_%' ORDER BY name",
                )?;
                let v = st
                    .query_map(params![kind], |r| r.get(0))?
                    .collect::<Result<Vec<String>, _>>()?;
                Ok(v)
            })
            .unwrap()
        };
        assert_eq!(
            names("table"),
            [
                "binding",
                "blob",
                "data_key",
                "dentry",
                "event",
                "file_rule",
                "file_rule_line",
                "file_tag",
                "fs_level_settings",
                "gc_queue",
                "inode",
                "location",
                "master_key",
                "object",
                "param",
                "repair_held",
                "replica",
                "replica_requirement",
                "replica_requirement_clause",
                "slice",
                "task_record",
                "tile_state",
                "xattr"
            ]
        );
        assert_eq!(
            names("index"),
            [
                "data_key_by_location",
                "dentry_by_ino",
                "dentry_by_pos",
                "file_tag_by_rule",
                "file_tag_by_value",
                "inode_by_blob",
                "object_undecodable",
                "replica_encrypted",
                "replica_quarantined",
                "replica_verified",
                "slice_by_object",
                "slice_by_tile"
            ]
        );
        let (v, replicas, dentries): (i64, i64, i64) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT COUNT(*) FROM replica", [], |r| r.get(0))?,
                    c.query_row("SELECT COUNT(*) FROM dentry", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((v, replicas, dentries), (SCHEMA_VERSION, 1, 1));
    }

    #[test]
    fn a_version_4_database_gets_the_desired_state_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 4 的 location 表：期望状态那一列叫 intent，排空存成 draining。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE location(location_id BLOB PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                   driver TEXT NOT NULL, config TEXT NOT NULL, created_at INTEGER NOT NULL,
                   tags TEXT NOT NULL DEFAULT '', intent TEXT NOT NULL DEFAULT 'enabled');
                 INSERT INTO location VALUES(x'01', 'a', 'local', '', 1, '', 'draining');
                 INSERT INTO location VALUES(x'02', 'b', 'local', '', 2, '', 'read-only');
                 PRAGMA user_version=4;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, desired): (i64, Vec<String>) = m
            .with(|c| {
                let mut st = c.prepare("SELECT desired FROM location ORDER BY name")?;
                let d = st
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<Vec<String>, _>>()?;
                Ok((c.query_row("PRAGMA user_version", [], |r| r.get(0))?, d))
            })
            .unwrap();
        assert_eq!(
            (v, desired),
            (SCHEMA_VERSION, vec!["drained".into(), "read-only".into()])
        );
    }

    #[test]
    fn a_version_5_database_gets_the_quarantine_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 5 的 replica 表：没有隔离的时间和原因。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE replica(object_id BLOB NOT NULL, location_id BLOB NOT NULL,
                   expire_at INTEGER, verified_at INTEGER, PRIMARY KEY(object_id, location_id));
                 INSERT INTO replica VALUES(x'01', x'02', NULL, 7);
                 PRAGMA user_version=5;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        type Row = (i64, Option<i64>, Option<i64>, Option<String>, i64);
        let (v, verified, at, reason, indexed): Row = m
            .with(|c| {
                let (verified, at, reason) = c.query_row(
                    "SELECT verified_at, quarantined_at, quarantine_reason FROM replica",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    verified,
                    at,
                    reason,
                    c.query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='replica_quarantined'",
                        [],
                        |r| r.get(0),
                    )?,
                ))
            })
            .unwrap();
        // 已有的副本照旧算数：隔离的时间为空。
        assert_eq!(
            (v, verified, at, reason, indexed),
            (SCHEMA_VERSION, Some(7), None, None, 1)
        );
    }

    #[test]
    fn a_version_6_database_gets_the_fallback_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 6 的 replica 表：没有备用副本的标记。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE replica(object_id BLOB NOT NULL, location_id BLOB NOT NULL,
                   expire_at INTEGER, verified_at INTEGER, quarantined_at INTEGER,
                   quarantine_reason TEXT, PRIMARY KEY(object_id, location_id));
                 INSERT INTO replica VALUES(x'01', x'02', 5, 7, NULL, NULL);
                 PRAGMA user_version=6;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, expire, fallback): (i64, Option<i64>, i64) = m
            .with(|c| {
                let (expire, fallback) =
                    c.query_row("SELECT expire_at, fallback FROM replica", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    expire,
                    fallback,
                ))
            })
            .unwrap();
        // 已有的缓存副本不是备用副本。
        assert_eq!((v, expire, fallback), (SCHEMA_VERSION, Some(5), 0));
    }

    #[test]
    fn a_version_9_database_leaves_every_storage_location_on_the_shared_reserve() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 9 的 location 表：没有保留空间的列。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE location(location_id BLOB PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                   driver TEXT NOT NULL, config TEXT NOT NULL, created_at INTEGER NOT NULL,
                   tags TEXT NOT NULL DEFAULT '', desired TEXT NOT NULL DEFAULT 'enabled',
                   drain_fallback INTEGER);
                 INSERT INTO location VALUES(x'01', 'a', 'local', '', 1, '', 'enabled', NULL);
                 PRAGMA user_version=9;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, reserve): (i64, Option<String>) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT reserve FROM location", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        // 已有的存储位置没有自己的设置，沿用文件系统级的。
        assert_eq!((v, reserve), (SCHEMA_VERSION, None));
    }

    #[test]
    fn a_version_12_database_leaves_every_storage_location_on_the_shared_check_period() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 12 的 location 表：没有定期检查周期的列。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE location(location_id BLOB PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                   driver TEXT NOT NULL, config TEXT NOT NULL, created_at INTEGER NOT NULL,
                   tags TEXT NOT NULL DEFAULT '', desired TEXT NOT NULL DEFAULT 'enabled',
                   drain_fallback INTEGER, reserve TEXT);
                 INSERT INTO location VALUES(x'01', 'a', 'local', '', 1, '', 'enabled', NULL, '0');
                 PRAGMA user_version=12;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, row): (i64, (Option<String>, Option<String>)) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT reserve, check_every FROM location", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?,
                ))
            })
            .unwrap();
        // 已有的存储位置没有自己的周期，跟随文件系统级的；别的列不动。
        assert_eq!((v, row), (SCHEMA_VERSION, (Some("0".into()), None)));
    }

    #[test]
    fn a_version_10_database_marks_every_pending_deletion_as_a_file_to_delete() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 10 的待删除表：没有 lease 列。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE gc_queue(object_id BLOB NOT NULL, location_id BLOB NOT NULL,
                   due_at INTEGER NOT NULL, claimed INTEGER NOT NULL DEFAULT 0,
                   PRIMARY KEY(object_id, location_id));
                 INSERT INTO gc_queue VALUES(x'01', x'02', 5, 0);
                 PRAGMA user_version=10;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, row): (i64, (i64, i64)) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT due_at, lease FROM gc_queue", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?,
                ))
            })
            .unwrap();
        assert_eq!((v, row), (SCHEMA_VERSION, (5, 0)));
    }

    #[test]
    fn a_version_11_database_turns_the_global_policy_into_file_system_level_settings() {
        use crate::placement::{Count, MinCopies, ReplicaRequirementClause, Selector};
        use crate::policy_store;
        let open = |params: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("m.db");
            {
                let c = Connection::open(&path).unwrap();
                c.execute_batch(&format!(
                    "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                     {params}
                     PRAGMA user_version=11;"
                ))
                .unwrap();
            }
            (dir, Meta::open(&path).unwrap())
        };
        let (_dir, m) = open(
            "INSERT INTO param VALUES('policy.copies', '2');
             INSERT INTO param VALUES('policy.spread', 'disk');
             INSERT INTO param VALUES('policy.min_copies', '2');
             INSERT INTO param VALUES('policy.count_by', '');
             INSERT INTO param VALUES('policy.concurrent_copies', '0');
             INSERT INTO param VALUES('policy.read_cache', 'tier=ssd');
             INSERT INTO param VALUES('policy.write_cache', 'tier=ssd');
             INSERT INTO param VALUES('policy.cache_ttl', '60');
             INSERT INTO param VALUES('fallback_locations', 'spare=y');",
        );
        let v: i64 = m
            .with(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let config = policy_store::config(&m).unwrap();
        let fs = &config.fs_level;
        let clauses = |id: Option<i64>| config.requirement(id.unwrap()).unwrap().clauses.clone();
        assert_eq!(
            clauses(fs.expected_placement),
            vec![ReplicaRequirementClause::n_of(2, Selector::any()).spread_over("disk")]
        );
        assert_eq!(fs.min_copies, Some(MinCopies::of(2)));
        let ssd = vec![ReplicaRequirementClause::n_of(
            1,
            Selector::tag("tier", "ssd"),
        )];
        // 读缓存和写缓存引用同一个自动生成的副本要求。
        let read = fs.read.clone().unwrap();
        assert_eq!((clauses(read.cache), read.ttl), (ssd.clone(), 60));
        let write = fs.write.clone().unwrap();
        assert_eq!(write.cache, read.cache);
        assert_eq!((write.concurrent_copies, write.ttl), (Count::N(0), 60));
        assert_eq!(config.requirements.len(), 2);
        // 原来的参数去掉了，备用存储位置不变。
        let left: Vec<String> = m
            .with(|c| {
                let mut st = c.prepare("SELECT key FROM param WHERE key LIKE 'policy.%'")?;
                let v = st
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(v)
            })
            .unwrap();
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(
            policy_store::fallback(&m)
                .unwrap()
                .and_then(|s| s.conditions_text())
                .as_deref(),
            Some("spare=y")
        );

        // 没有存过的部分不设置，用内置默认。
        let (_dir, m) = open("INSERT INTO param VALUES('policy.min_copies', '3');");
        let config = policy_store::config(&m).unwrap();
        assert_eq!(
            config.fs_level,
            policy_store::PolicyParts {
                min_copies: Some(MinCopies::of(3)),
                ..Default::default()
            }
        );
        assert!(config.requirements.is_empty());
        let (_dir, m) = open("");
        assert_eq!(policy_store::config(&m).unwrap(), Default::default());
    }

    #[test]
    fn a_version_11_cache_setting_whose_value_has_a_comma_keeps_its_meaning() {
        use crate::placement::{ReplicaRequirementClause, Selector};
        use crate::policy_store;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 原来的缓存设置是一个 标签=值，值里可以有逗号和反斜杠。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                r"CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO param VALUES('policy.read_cache', 'tier=ssd,fast');
                 INSERT INTO param VALUES('policy.write_cache', 'tier=ssd,place=home\');
                 INSERT INTO param VALUES('fallback_locations', 'disk=a\,b=c');
                 PRAGMA user_version=11;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let config = policy_store::config(&m).unwrap();
        let clauses = |id: Option<i64>| config.requirement(id.unwrap()).unwrap().clauses.clone();
        let one = |v: &str| vec![ReplicaRequirementClause::n_of(1, Selector::tag("tier", v))];
        assert_eq!(
            clauses(config.fs_level.read.clone().unwrap().cache),
            one("ssd,fast")
        );
        assert_eq!(
            clauses(config.fs_level.write.clone().unwrap().cache),
            one(r"ssd,place=home\")
        );
        // 备用存储位置原来就按逗号分成几个条件，意思不变。
        let fallback = policy_store::fallback(&m).unwrap().unwrap();
        assert_eq!(fallback, Selector::tag("disk", r"a\").and("b", "c"));
    }

    #[test]
    fn a_version_7_database_records_that_ongoing_drains_may_use_fallback_locations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 7 的 location 表：没有排空时用不用备用存储位置的记录。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE location(location_id BLOB PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                   driver TEXT NOT NULL, config TEXT NOT NULL, created_at INTEGER NOT NULL,
                   tags TEXT NOT NULL DEFAULT '', desired TEXT NOT NULL DEFAULT 'enabled');
                 INSERT INTO location VALUES(x'01', 'a', 'local', '', 1, '', 'drained');
                 INSERT INTO location VALUES(x'02', 'b', 'local', '', 2, '', 'enabled');
                 INSERT INTO location VALUES(x'03', 'c', 'local', '', 3, '', 'offline');
                 PRAGMA user_version=7;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, rows): (i64, Vec<(String, Option<i64>)>) = m
            .with(|c| {
                let mut st =
                    c.prepare("SELECT desired, drain_fallback FROM location ORDER BY name")?;
                let rows = st
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((c.query_row("PRAGMA user_version", [], |r| r.get(0))?, rows))
            })
            .unwrap();
        // 正在排空的照旧可以用备用存储位置；没有在排空的没有这一项。
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(
            rows,
            vec![
                ("drained".to_string(), Some(1)),
                ("enabled".to_string(), None),
                ("offline".to_string(), None),
            ]
        );
    }

    #[test]
    fn upgrading_from_version_8_adds_the_table_of_replicas_held_from_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 PRAGMA user_version=8;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, rows): (i64, i64) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT COUNT(*) FROM repair_held", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((v, rows), (SCHEMA_VERSION, 0));
    }

    #[test]
    fn a_version_13_database_gets_empty_task_records_and_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 PRAGMA user_version=13;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, tasks, events): (i64, i64, i64) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT COUNT(*) FROM task_record", [], |r| r.get(0))?,
                    c.query_row("SELECT COUNT(*) FROM event", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((v, tasks, events), (SCHEMA_VERSION, 0, 0));
    }

    #[test]
    fn a_version_14_database_gets_the_index_for_due_replicas() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE replica(object_id BLOB NOT NULL, location_id BLOB NOT NULL,
                   expire_at INTEGER, verified_at INTEGER, quarantined_at INTEGER,
                   quarantine_reason TEXT, fallback INTEGER NOT NULL DEFAULT 0,
                   PRIMARY KEY(object_id, location_id));
                 INSERT INTO replica(object_id, location_id, verified_at) VALUES(x'01', x'02', 7);
                 PRAGMA user_version=14;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, index, rows): (i64, i64, i64) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row(
                        "SELECT COUNT(*) FROM sqlite_master
                         WHERE type = 'index' AND name = 'replica_verified'",
                        [],
                        |r| r.get(0),
                    )?,
                    c.query_row("SELECT COUNT(*) FROM replica", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((v, index, rows), (SCHEMA_VERSION, 1, 1));
    }

    /// 从版本 16 一次升到现在：17 加的列在，18 只改版本号。升上来的存储位置照旧，排空、取消排空、
    /// 待启用都能用。
    #[test]
    fn a_version_16_database_is_upgraded_past_both_later_steps() {
        use crate::locations;
        use crate::placement::DesiredState::{Drained, Enabled, Pending, ReadOnly};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let m = Meta::open(&path).unwrap();
            m.with(|c| {
                Ok(c.execute_batch(
                    "INSERT INTO location(location_id, name, driver, config, created_at, desired)
                     VALUES(x'01010101010101010101010101010101', 'a', 'memory', '', 1, 'enabled'),
                           (x'02020202020202020202020202020202', 'b', 'memory', '', 2, 'read-only'),
                           (x'03030303030303030303030303030303', 'c', 'memory', '', 3, 'drained');
                     ALTER TABLE location DROP COLUMN resume_desired;
                     PRAGMA user_version=16;",
                )?)
            })
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let v: i64 = m
            .with(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
            .unwrap();
        // 版本 16、17 的程序看到更高的版本号就拒绝打开。
        assert!(v == SCHEMA_VERSION && v >= 18);
        let desired = || -> Vec<_> {
            let list = locations::list(&m).unwrap();
            list.iter().map(|l| (l.desired, l.resume_desired)).collect()
        };
        assert_eq!(
            desired(),
            [(Enabled, Enabled), (ReadOnly, Enabled), (Drained, Enabled)]
        );
        // 记得住排空之前的；升级之前就在排空的不知道，回到启用。
        locations::drain(&m, "b", true).unwrap();
        assert_eq!(desired()[1], (Drained, ReadOnly));
        assert_eq!(locations::cancel_drain(&m, "b").unwrap(), ReadOnly);
        assert_eq!(locations::cancel_drain(&m, "c").unwrap(), Enabled);
        let drivers: Vec<std::sync::Arc<dyn crate::storage::Driver>> = vec![std::sync::Arc::new(
            crate::storage::memory::MemoryDriver::new(),
        )];
        let config = crate::storage::Config::new().with("name", "d");
        let clock = crate::clock::SystemClock;
        locations::add(&m, &drivers, &clock, "d", "memory", config).unwrap();
        assert_eq!(desired()[3], (Pending, Enabled));
        assert!(locations::cancel_drain(&m, "d").is_err());
    }

    #[test]
    fn a_version_15_database_gets_rules_and_its_tags_stay_non_rule_tags() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE file_tag(ino INTEGER NOT NULL, key TEXT NOT NULL,
                   value TEXT NOT NULL, source_name TEXT NOT NULL DEFAULT '',
                   entry TEXT NOT NULL, note TEXT NOT NULL DEFAULT '', at INTEGER NOT NULL,
                   PRIMARY KEY(ino, key)) WITHOUT ROWID;
                 CREATE INDEX file_tag_by_value ON file_tag(key, value);
                 INSERT INTO file_tag(ino, key, value, entry, at) VALUES(5, '类型', '照片', 'web', 7);
                 PRAGMA user_version=15;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, row, rules): (i64, (i64, Option<i64>, String), i64) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT by_rule, rule_id, value FROM file_tag", [], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })?,
                    c.query_row("SELECT COUNT(*) FROM file_rule", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(
            (v, row, rules),
            (SCHEMA_VERSION, (0, None, "照片".to_string()), 0)
        );
    }

    #[test]
    fn a_version_16_database_remembers_no_state_to_go_back_to() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 16 的 location 表：没有记下回到的期望状态的列。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE location(location_id BLOB PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                   driver TEXT NOT NULL, config TEXT NOT NULL, created_at INTEGER NOT NULL,
                   tags TEXT NOT NULL DEFAULT '', desired TEXT NOT NULL DEFAULT 'enabled',
                   drain_fallback INTEGER, reserve TEXT, check_every TEXT);
                 INSERT INTO location VALUES(x'01', 'a', 'local', '', 1, '', 'offline', NULL, NULL, NULL);
                 PRAGMA user_version=16;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, row): (i64, (String, Option<String>)) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT desired, resume_desired FROM location", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?,
                ))
            })
            .unwrap();
        assert_eq!((v, row), (SCHEMA_VERSION, ("offline".to_string(), None)));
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

    /// 版本 22：已有的 object 都算没有试过压缩。
    #[test]
    fn objects_from_before_version_22_count_as_not_tried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE object(object_id BLOB PRIMARY KEY, size INTEGER NOT NULL,
                   stored_size INTEGER NOT NULL, checksum INTEGER NOT NULL, codec TEXT NOT NULL,
                   key_id TEXT, live_bytes INTEGER NOT NULL);
                 INSERT INTO object VALUES(x'01', 9, 5, 7, 'zstd', NULL, 9);
                 PRAGMA user_version=21;",
            )
            .unwrap();
        let m = Meta::open(&path).unwrap();
        let row: (i64, i64, String, i64) = m
            .with(|c| {
                Ok(c.query_row(
                    "SELECT size, stored_size, codec, incompressible FROM object",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?)
            })
            .unwrap();
        assert_eq!(row, (9, 5, "zstd".into(), 0));
    }

    /// 版本 24 刚有时建的库没有文件大小一列，密钥也没有泄露没有的记号：补上，记录都在。
    #[test]
    fn a_version_25_database_remembers_whom_the_user_did_not_wait_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        drop(Meta::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "ALTER TABLE gc_queue DROP COLUMN trusted;
                 INSERT INTO gc_queue(object_id, location_id, due_at) VALUES(x'01', x'02', 5);
                 PRAGMA user_version=25;",
            )
            .unwrap();
        let row: (i64, Option<Vec<u8>>) = Meta::open(&path)
            .unwrap()
            .with(|c| {
                Ok(
                    c.query_row("SELECT due_at, trusted FROM gc_queue", [], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?,
                )
            })
            .unwrap();
        assert_eq!(row, (5, None));
    }

    #[test]
    fn an_early_version_24_database_gets_the_columns_it_lacks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        drop(Meta::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "ALTER TABLE gc_queue DROP COLUMN file_size;
                 ALTER TABLE location DROP COLUMN settled_key;
                 ALTER TABLE location DROP COLUMN key_file_stale;
                 ALTER TABLE data_key DROP COLUMN leaked;
                 ALTER TABLE master_key DROP COLUMN leaked;
                 INSERT INTO gc_queue(object_id, location_id, due_at) VALUES(x'01', x'02', 5);
                 INSERT INTO data_key VALUES(x'01', x'02', 'x', 1, x'03', x'04');
                 PRAGMA user_version=24;",
            )
            .unwrap();
        let m = Meta::open(&path).unwrap();
        let row: (Option<i64>, bool) = m
            .with(|c| {
                Ok(c.query_row(
                    "SELECT g.file_size, d.leaked FROM gc_queue g, data_key d",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(row, (None, false));
        // 列出副本、重写都要读它。
        m.with(|c| {
            Ok(
                c.prepare("SELECT settled_key, key_file_stale FROM location")?
                    .column_count(),
            )
        })
        .unwrap();
    }

    /// 版本 24：已有的副本、待删除的记录、存储位置都是没有加密的；待删除表换了主键，记录一条不少，同一个
    /// object 用不同密钥的两个文件都记得下。
    #[test]
    fn a_version_23_database_becomes_ready_for_encryption_without_losing_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        // 从现在的结构退回版本 23 的样子。
        drop(Meta::open(&path).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "DROP INDEX replica_encrypted; DROP TABLE data_key; DROP TABLE master_key;
                 ALTER TABLE replica DROP COLUMN key_id;
                 ALTER TABLE location DROP COLUMN key_id;
                 ALTER TABLE location DROP COLUMN key_file_seq;
                 ALTER TABLE location DROP COLUMN key_file_master;
                 ALTER TABLE location DROP COLUMN settled_key;
                 ALTER TABLE object ADD COLUMN key_id TEXT;
                 DROP TABLE gc_queue;
                 CREATE TABLE gc_queue(object_id BLOB NOT NULL, location_id BLOB NOT NULL,
                   due_at INTEGER NOT NULL, claimed INTEGER NOT NULL DEFAULT 0,
                   lease INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(object_id, location_id));
                 INSERT INTO gc_queue VALUES(x'01', x'02', 5, 1, 0);
                 INSERT INTO gc_queue VALUES(x'03', x'02', 6, 0, 1);
                 INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes)
                   VALUES(x'01', 9, 8, 0, 'none', 9);
                 INSERT INTO replica(object_id, location_id, verified_at) VALUES(x'01', x'02', 7);
                 INSERT INTO location(location_id, name, driver, config, created_at)
                   VALUES(x'02', 'a', 'local', '', 1);
                 PRAGMA user_version=23;",
            )
            .unwrap();
        let m = Meta::open(&path).unwrap();
        m.with(|c| {
            let mut st = c.prepare(
                "SELECT object_id, due_at, claimed, lease, key_id FROM gc_queue ORDER BY due_at",
            )?;
            type Row = (Vec<u8>, i64, i64, i64, Vec<u8>);
            let rows: Vec<Row> = st
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<Result<_, _>>()?;
            let plain = vec![0u8; 16];
            assert_eq!(
                rows,
                [(vec![1], 5, 1, 0, plain.clone()), (vec![3], 6, 0, 1, plain.clone())]
            );
            let sizes: Vec<Option<i64>> = c
                .prepare("SELECT file_size FROM gc_queue ORDER BY due_at")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            assert_eq!(sizes, [Some(8), None]);
            for table in ["replica", "location"] {
                let k: Vec<u8> =
                    c.query_row(&format!("SELECT key_id FROM {table}"), [], |r| r.get(0))?;
                assert_eq!(k, plain, "{table}");
            }
            c.execute(
                "INSERT INTO gc_queue(object_id, location_id, due_at, key_id) VALUES(x'01', x'02', 9, x'aa')",
                [],
            )?;
            assert!(!has_column(c, "object", "key_id")?);
            Ok(())
        })
        .unwrap();
    }

    /// 版本 18 不改表，19 加一列：从 16、17、18 升上来的，和在没有“待启用”的程序上直接升到 19 的，
    /// 都读得出已有的存储位置（自动恢复，期望状态照旧），也都能记下待启用的。
    #[test]
    fn databases_from_before_and_after_the_pending_state_open() {
        use crate::placement::DesiredState::{Drained, Enabled, Pending};
        for from in 16..=19 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("m.db");
            {
                let c = Connection::open(&path).unwrap();
                c.execute_batch(
                    "CREATE TABLE param(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                     CREATE TABLE location(location_id BLOB PRIMARY KEY, name TEXT NOT NULL UNIQUE,
                       driver TEXT NOT NULL, config TEXT NOT NULL, created_at INTEGER NOT NULL,
                       tags TEXT NOT NULL DEFAULT '', desired TEXT NOT NULL DEFAULT 'enabled',
                       drain_fallback INTEGER, reserve TEXT, check_every TEXT);",
                )
                .unwrap();
                if from >= 17 {
                    c.execute_batch("ALTER TABLE location ADD COLUMN resume_desired TEXT")
                        .unwrap();
                }
                if from >= 19 {
                    c.execute_batch(
                        "ALTER TABLE location ADD COLUMN auto_online INTEGER NOT NULL DEFAULT 1",
                    )
                    .unwrap();
                }
                c.execute_batch(&format!(
                    "INSERT INTO location(location_id, name, driver, config, created_at, desired)
                       VALUES(zeroblob(16), 'a', 'local-dir', '', 1, 'enabled'),
                             (x'01010101010101010101010101010101', 'b', 'local-dir', '', 2, 'drained');
                     PRAGMA user_version={from};"
                ))
                .unwrap();
            }
            for _ in 0..2 {
                let m = Meta::open(&path).unwrap();
                let version: i64 = m
                    .with(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
                    .unwrap();
                assert_eq!(version, SCHEMA_VERSION, "{from}");
                let all = crate::locations::list(&m).unwrap();
                assert!(all.iter().all(|r| r.auto_online), "{from}");
                let desired: Vec<_> = all.iter().map(|r| r.desired).collect();
                assert_eq!(desired, [Enabled, Drained], "{from}");
                m.close().unwrap();
            }
            let m = Meta::open(&path).unwrap();
            crate::locations::set_desired(&m, "a", Pending).unwrap();
            assert_eq!(crate::locations::list(&m).unwrap()[0].desired, Pending);
        }
    }

    #[test]
    fn new_databases_get_the_current_version_and_newer_ones_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let m = Meta::open(&path).unwrap();
            let v: i64 = m
                .with(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
                .unwrap();
            assert_eq!(v, SCHEMA_VERSION);
        }
        // 没有版本号的旧库按版本 1 接受。
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA user_version=0").unwrap();
        }
        Meta::open(&path).unwrap();
        // 更新的版本创建的库拒绝打开，并且不改动它。
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(&format!("PRAGMA user_version={}", SCHEMA_VERSION + 1))
                .unwrap();
        }
        let err = match Meta::open(&path) {
            Ok(_) => panic!("应该拒绝"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("更新的版本"), "{err}");
        let c = Connection::open(&path).unwrap();
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION + 1);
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
}
