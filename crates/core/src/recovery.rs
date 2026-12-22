//! 把恢复出的元数据库放到它的位置上：从快照恢复和从备份恢复共用。
//!
//! 恢复是数据丢失之前的最后一道，所以：不碰旧的元数据库留下的任何文件（旁边还有它的 WAL 时
//! 拒绝，见 [`refuse_leftovers`]），不覆盖已有的文件，打开并核对通过之后才算成功，没通过就只
//! 删掉自己刚建的（见 [`install`]）。调用方在整个过程里持有常驻进程的锁，期间没有别的进程用这个
//! 路径。

use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::data::DataError;
use crate::meta::{Meta, SCHEMA_VERSION};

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

/// 恢复用的临时文件：放在目标旁边（同一个盘），丢掉时连同 SQLite 在它旁边放的文件一起删。
pub(crate) struct TempFile(pub PathBuf);

impl TempFile {
    /// `<beside>.<what>-<随机数>`。
    pub(crate) fn beside(path: &Path, what: &str) -> TempFile {
        let tag = &crate::util::hex(&crate::util::random16())[..12];
        TempFile(beside(path, &format!(".{what}-{tag}")))
    }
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
/// 连接在用，当作不会变的文件打开（只读的盘上也行）；有 WAL 时照常只读打开，里面的改动也读得到。
pub(crate) fn open_untouched(path: &Path) -> rusqlite::Result<Connection> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let (false, Some(p)) = (beside(path, "-wal").exists(), absolute.to_str()) {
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
    let tmp = TempFile::beside(target, "recover");
    crate::meta::copy_database(&c, &tmp.0).map_err(|e| at(&tmp.0, e))?;
    drop(c);
    install(&tmp.0, target)
}

pub(crate) fn version_of(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row("PRAGMA user_version", [], |r| r.get(0))
}

pub(crate) fn newer_schema(version: i64) -> String {
    format!(
        "它是更新的版本的程序创建的（结构版本 {version}，本程序支持到 {SCHEMA_VERSION}），请升级程序再恢复"
    )
}

/// 把核对过的 `tmp` 放到 `target`（不覆盖），再像平常使用时那样打开、核对一遍。没通过时只删掉这里
/// 刚建的 `target`（和这次打开它在旁边放的文件：建之前确认过旁边没有）。返回成功时 `target` 已经
/// 能用了。
pub(crate) fn install(tmp: &Path, target: &Path) -> Result<(), String> {
    refuse_leftovers(target)?;
    place_new(tmp, target, |a, b| std::fs::hard_link(a, b)).map_err(|e| at(target, e))?;
    let opened = Meta::open(target)
        .map(drop)
        .and_then(|()| Meta::verify(target))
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

/// 把写好的 `tmp` 放成 `target`，目标已存在时失败，不覆盖。用硬链接；文件系统不支持硬链接（例如
/// exFAT）时，以“目标存在则失败”的方式新建、拷贝、落盘，中途失败删掉拷了一半的。
fn place_new(
    tmp: &Path,
    target: &Path,
    link: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    match link(tmp, target) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
        // 各平台说“不支持”的错误号不一样：别的错误都用拷贝再试，真有问题拷贝也会报出来。
        Err(_) => {}
    }
    let mut src = std::fs::File::open(tmp)?;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let copied = io::copy(&mut src, &mut out).and_then(|_| out.sync_all());
    if copied.is_err() {
        drop(out);
        let _ = std::fs::remove_file(target);
    }
    copied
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

    #[test]
    fn placing_without_hard_links_copies_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, target) = (dir.path().join("tmp"), dir.path().join("fs.db"));
        std::fs::write(&tmp, b"new").unwrap();
        place_new(&tmp, &target, unsupported).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        std::fs::write(&tmp, b"newer").unwrap();
        for link in [unsupported, |a: &Path, b: &Path| std::fs::hard_link(a, b)] {
            let e = place_new(&tmp, &target, link).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
        }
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
        assert!(tmp.exists() && dir.path().join("fs.db.daemon").exists());
    }

    #[test]
    fn an_odd_path_is_opened_without_leaving_files_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("备份 50%?#.db");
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
