//! 常驻进程的锁：同一个元数据库只能有一个常驻进程，会改动数据的命令和它互斥。

use std::path::PathBuf;

use crate::cli::*;
use crate::remote;

/// 常驻进程（serve、mount）运行期间持有的锁：同一个元数据库只能有一个常驻进程，
/// 其他命令靠它判断能不能改动文件和目录。放在元数据库旁边的一个小文件里。
pub(crate) struct DaemonLock(#[allow(dead_code)] std::fs::File);

pub(crate) fn daemon_lock_path(db: &std::path::Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".daemon");
    PathBuf::from(name)
}

pub(crate) const DAEMON_RUNNING: &str = "serve 或 mount 正在使用这个元数据库，现在不能从命令行改动文件和目录\
    （会和它内存里的状态冲突）。请通过它的网页界面或 WebDAV 操作，或先停止它；查看类的命令不受影响。";

/// 有没有常驻进程（或正在改动数据的命令）拿着这个元数据库的锁。只看已有的锁文件，不建。
pub(crate) fn held(db: &std::path::Path) -> bool {
    std::fs::File::open(daemon_lock_path(db))
        .is_ok_and(|f| matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)))
}

/// 元数据库的文件不在了、常驻进程还在运行时的说法：它还开着那个文件，数据都在，停了才真的没有。
pub(crate) fn still_held(db: &std::path::Path) -> Failure {
    let db = db.display();
    format!(
        "{db} 不在了，但 serve 或 mount 还在运行，还拿着完整的元数据库。先不要停止它，停了就只剩快照和备份了。\n\
         现在就把它保存出来：filestore --db {db} metadata backup <别处的新文件>（或者在网页的设置页备份），\
         也可以用 filestore --db {db} metadata snapshot create 往存储位置里放一份快照。\n\
         保存好了再停止它，把 {db} 旁边留下的 -wal、-shm 文件挪开，用 filestore --db {db} metadata restore <那个文件> 恢复"
    )
}

impl DaemonLock {
    pub(crate) fn acquire(db: &std::path::Path) -> Result<Self, Failure> {
        let path = daemon_lock_path(db);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("{}：{e}", path.display()))?;
        match f.try_lock() {
            Ok(()) => {
                // 上一个常驻进程崩溃时可能留下连接信息，新的会在启动后重新写入。
                let _ = std::fs::remove_file(remote::endpoint_path(db));
                Ok(Self(f))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                Err("另一个 serve、mount 或正在改动数据的命令正在使用这个元数据库".into())
            }
            Err(std::fs::TryLockError::Error(e)) => Err(format!("{}：{e}", path.display())),
        }
    }

    /// 命令要改动文件和目录之前调用：有常驻进程在运行就拒绝。返回的锁要持有到命令结束，
    /// 这样命令执行期间常驻进程也起不来，不会出现“检查完才启动”的空档。
    pub(crate) fn hold_while_modifying(
        db: &std::path::Path,
    ) -> Result<Option<std::fs::File>, Failure> {
        if !db.exists() {
            return match held(db) {
                true => Err(still_held(db)),
                false => Ok(None),
            };
        }
        let path = daemon_lock_path(db);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("{}：{e}", path.display()))?;
        match f.try_lock_shared() {
            Ok(()) => Ok(Some(f)),
            Err(std::fs::TryLockError::WouldBlock) => Err(DAEMON_RUNNING.into()),
            Err(std::fs::TryLockError::Error(e)) => Err(format!("{}：{e}", path.display())),
        }
    }
}
