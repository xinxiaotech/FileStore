//! 常驻进程（serve、mount）：独占元数据库的锁、后台维护、网页界面和命令行接口。

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Parser;
use filestore_core::clock::SystemClock;
use filestore_core::data::DataLayer;
use filestore_core::locations::{AutoEvent, LiveLocations, Waiting};
use filestore_core::meta::Meta;
use filestore_core::storage::LocationId;
use filestore_core::tasks::Kind;
use filestore_web::MountFlags;

use crate::blob::blob;
use crate::cli::*;
use crate::open::*;
use crate::tasks_cmd::print_tasks;
use crate::{files, mounts, remote};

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

pub(crate) struct Daemon {
    pub(crate) _lock: DaemonLock,
    pub(crate) listener: remote::Listener,
    pub(crate) mounts: Arc<mounts::Mounts>,
    pub(crate) fs: Arc<filestore_core::naming::Fs>,
    pub(crate) maintainer: filestore_core::maintenance::Maintainer,
    pub(crate) tasks: Arc<filestore_core::tasks::Tasks>,
    pub(crate) web: Option<filestore_web::Server>,
    pub(crate) live: Arc<LiveLocations>,
    layer: Arc<DataLayer>,
    meta: Arc<Meta>,
    db_path: PathBuf,
    /// 停止时：数据都写出去了，剩下的收尾都有时限。
    stopped: Arc<AtomicBool>,
}

/// 停止时隔多久看一次是不是只剩卡住的调用；连着这么多次都是、期间也没有任何进展，就不再等。
const STUCK_POLL: std::time::Duration = std::time::Duration::from_secs(5);
const STUCK_TIMES: u32 = 3;

/// 停止时关闭元数据库最多等多久（有别的操作在做时要等它做完）；不再等没有回应的存储位置、直接退出时
/// 只等短的那个。
const CLOSE_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
const CLOSE_LIMIT_FORCED: std::time::Duration = std::time::Duration::from_secs(5);

impl Daemon {
    /// 开始停止：后台任务（检查、调和、快照……）都要求停下，不再开始新的，然后看着是不是只剩卡住的
    /// 调用。
    ///
    /// 写出没写完的数据、卸载、等后台的写入都没有时限（盘慢的时候要等它写完），但卡在没有回应的
    /// 存储位置里的调用可能永远不返回：剩下的都是这样的调用时，说明原因和丢了哪些文件的数据，
    /// 然后退出。
    fn begin_stop(&self) {
        self.tasks.cancel_all();
        self.maintainer.request_stop();
        // 迁移预览可能还在读，读完要好几秒，读着时元数据库关不上。
        self.meta.stop_reading();
        self.live.stop_auto_online();
        // 从这里起不再释放存储位置的实例：关掉没有回应的存储位置里的文件（锁文件）也会卡住，
        // 停到一半、最后的话还没说就动不了了。留给系统在进程退出时关。
        std::mem::forget((self.live.clone(), self.layer.clone()));
        let db_path = self.db_path.clone();
        let (live, mounts, fs, layer, meta, stopped) = (
            self.live.clone(),
            self.mounts.clone(),
            self.fs.clone(),
            self.layer.clone(),
            self.meta.clone(),
            self.stopped.clone(),
        );
        std::thread::spawn(move || {
            let progress = || (live.calls_done(), layer.flush_progress());
            let (mut times, mut done) = (0, progress());
            loop {
                std::thread::sleep(STUCK_POLL);
                // 后台维护停了：在这里接着核对，没有回应的才会判定离线。
                for m in live.managed() {
                    m.check_in_background();
                }
                live.check_released();
                let stuck = live.stuck();
                let progressed = std::mem::replace(&mut done, progress()) != done;
                times = if stuck.is_empty() || progressed {
                    0
                } else {
                    times + 1
                };
                if times < STUCK_TIMES {
                    continue;
                }
                // 数据都写出去了、只剩有时限的收尾：不用抢着退出。
                if stopped.load(Ordering::SeqCst) {
                    continue;
                }
                let lost = lost_text(&fs.unsaved_files());
                eprintln!(
                    "错误：存储位置 {} 一直没有回应，不再等它，直接退出。{}",
                    stuck.join("、"),
                    lost.as_deref().unwrap_or("没有数据因此丢失")
                );
                // 还挂着的都撤掉：进程没了它们就成了断开的挂载点。
                for f in mounts.detach_all(STUCK_POLL) {
                    eprintln!("没能卸载 {f}");
                }
                close_down(&db_path, &meta, &layer, CLOSE_LIMIT_FORCED);
                let _ = std::fs::remove_file(remote::endpoint_path(&db_path));
                filestore_core::storage::external::kill_all();
                std::process::exit(1);
            }
        });
    }

    /// 停止。有文件的数据没能写到存储位置上时返回错误，说明是哪些。
    ///
    /// 之前有操作中途崩溃过、或者这里的某一步崩溃了，后面的每一步照样做（见 [`step`]）。
    pub(crate) fn stop(mut self) -> Result<(), Failure> {
        step("叫停后台任务", || self.begin_stop());
        step("写出数据", || save_all(&self.fs, &self.live));
        step("关闭命令行接口", || self.listener.stop());
        for f in step("卸载", || self.mounts.unmount_all()).unwrap_or_default() {
            eprintln!("没能卸载 {f}");
        }
        if let Some(w) = self.web.take() {
            step("关闭网页接口", || w.stop());
        }
        // 上面的停下之前可能又写进了数据。
        step("写出数据", || save_all(&self.fs, &self.live));
        // 回报之后还在写的副本也等它们写完：盘慢没有时限，只剩离线的存储位置里的才不等。
        step("等副本写完", || {
            self.layer.wait_background_writes_or_lost()
        });
        self.stopped.store(true, Ordering::SeqCst);
        // 停止期间从网页手动开始的任务也要求停下。
        step("叫停后台任务", || self.tasks.cancel_all());
        if step("停止后台维护", || self.maintainer.stop()) == Some(false) {
            eprintln!(
                "后台维护 10 秒内没有停下（多半是有存储位置没有回应），不再等它；没做完的下次启动后再做"
            );
        }
        // 手动开始的任务在自己的线程里：等它们停下、记下结果。等不到的，下次启动时记成被中断。
        let limit = std::time::Duration::from_secs(10);
        if step("等后台任务停下", || self.tasks.wait_idle(limit)) == Some(false) {
            eprintln!("有后台任务 10 秒内没有停下，不再等它；下次启动时记成被中断");
        }
        // 停下的任务（整理）可能也留下了还在写的副本。
        let left = step("等副本写完", || {
            self.layer.wait_background_writes_or_lost()
        });
        let lost = step("查看有没有没写下的数据", || {
            lost_text(&self.fs.unsaved_files())
        })
        .unwrap_or_else(|| Some("不知道有没有数据没能写到存储位置上：查看时出错了".into()));
        if let Some(left) = left.filter(|l| !l.is_empty()) {
            eprintln!("{}", unfinished_text(&self.meta, &left, lost.is_none()));
        }
        // 数据层和元数据库都还有别处拿着（上面不释放的、没停下的后台任务），不会因为丢掉引用而收尾：
        // 该做的都在这里明着做。
        close_down(&self.db_path, &self.meta, &self.layer, CLOSE_LIMIT);
        let live = self.live.clone();
        within(CLOSE_LIMIT_FORCED, move || live.close_idle());
        lost.map_or(Ok(()), Err)
    }
}

/// 停止时还没写完、不再等的副本：`left` 是它们各写往的存储位置。`saved`：没有丢失的数据，这些都只是
/// 多出的几份；有丢失的（由 [`lost_text`] 说）时分不清，不说会补上。
fn unfinished_text(meta: &Meta, left: &[LocationId], saved: bool) -> String {
    let names: std::collections::BTreeSet<String> = {
        let names = filestore_core::locations::names(meta).unwrap_or_default();
        left.iter().map(|id| names.show(*id)).collect()
    };
    format!(
        "存储位置 {} 离线了，不再等往那里写的 {} 份副本{}",
        names.into_iter().collect::<Vec<_>>().join("、"),
        left.len(),
        if saved {
            "；还缺的副本以后由调和补上"
        } else {
            ""
        }
    )
}

/// 在另一个线程里做 `f`，最多等 `limit`；等不到时返回 `None`，它自己接着做。
fn within<T: Send + 'static>(
    limit: std::time::Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    rx.recv_timeout(limit).ok()
}

/// 停止的一步。它中途崩溃也只说一声，后面的照样要做：没写下的数据、还挂着的挂载，不能因为别处的错误就不管。
fn step<T>(what: &str, f: impl FnOnce() -> T) -> Option<T> {
    filestore_core::util::caught(f)
        .inspect_err(|why| eprintln!("停止时{what}中途崩溃（{why}），接着做后面的"))
        .ok()
}

/// 停止的最后一步：把只记在内存里的写进元数据库，清掉取快照的临时文件（取快照的任务可能卡着没停下），
/// 关闭元数据库，让它是单独一个完整的文件（见 [`Meta::close`]）。最多等 `limit`：等不到、没关成的说
/// 一声就算了，改动都已经提交在它旁边的 WAL 里。
fn close_down(
    db: &std::path::Path,
    meta: &Arc<Meta>,
    layer: &Arc<DataLayer>,
    limit: std::time::Duration,
) {
    let (path, m, layer) = (db.to_path_buf(), meta.clone(), layer.clone());
    let closed = within(limit, move || {
        layer.persist_notes();
        filestore_core::recovery::clean_leftovers(&path, None);
        m.close()
    });
    let why = match closed {
        Some(Ok(())) => return,
        Some(Err(e)) => e.to_string(),
        None => format!("{} 秒内没有关上", limit.as_secs()),
    };
    eprintln!(
        "元数据库没有收尾（{why}）：旁边如果留着 -wal 和 -shm 文件，里面有最近的改动，和它一起留着，下次启动时会接着用"
    );
}

/// 把没写出的数据都写到存储位置上。有存储位置正在确认是不是离线了时，往它的写马上失败：等它
/// 确认完（几秒到二十几秒），回到在线的再写一次，离线的换别处写。
fn save_all(fs: &filestore_core::naming::Fs, live: &LiveLocations) {
    while fs.flush_all() > 0 && live.confirming() {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// 停止时有数据没写到存储位置上的文件；没有时是 `None`。
fn lost_text(files: &[String]) -> Option<String> {
    (!files.is_empty()).then(|| {
        format!(
            "{} 个文件有数据没能写到存储位置上，这些数据已经丢失：\n  {}",
            files.len(),
            files.join("\n  ")
        )
    })
}

/// 新发现的解不开的 object 写成日志里的几行，说出是哪个文件；很多时只列前几个。
fn undecodable_lines(
    meta: &Meta,
    news: &[(
        Option<filestore_core::data::BlobId>,
        filestore_core::data::Undecodable,
    )],
) -> Vec<String> {
    const SHOWN: usize = 10;
    let blobs: Vec<_> = news.iter().take(SHOWN).filter_map(|n| n.0).collect();
    let files = filestore_core::naming::path::files_of_blobs(meta, &blobs).unwrap_or_default();
    let mut out: Vec<String> = news
        .iter()
        .take(SHOWN)
        .map(|(blob, (object, why))| {
            let file = blob
                .and_then(|b| files.get(&b).map(|f| f.path.clone()))
                .unwrap_or("（没有找到所属的文件）".into());
            format!("{file} 有内容读不出来：object {object} 的副本完好，但解不开（{why}）。不是存储位置的问题")
        })
        .collect();
    if news.len() > SHOWN {
        out.push(format!(
            "另有 {} 个 object 也解不开，运行一次检查看全部",
            news.len() - SHOWN
        ));
    }
    out
}

/// 新出现的等着上线的存储位置各说一句，又能访问了时、自动接入很久没有回应时再说一句；没有变化的
/// 不重复。
/// `seen` 是上一次看到的。
fn new_waiting(seen: &mut Vec<Waiting>, now: Vec<Waiting>) -> Vec<String> {
    let stuck = |w: &Waiting| w.auto.as_ref().is_some_and(|a| a.stuck);
    let lines = now
        .iter()
        .filter(|w| {
            !seen
                .iter()
                .any(|s| s.id == w.id && (s.reachable || !w.reachable) && (stuck(s) || !stuck(w)))
        })
        .map(Waiting::describe)
        .collect();
    *seen = now;
    lines
}

/// 执行命令行转来的命令要用的各部分。
struct Service {
    fs: Arc<filestore_core::naming::Fs>,
    layer: Arc<DataLayer>,
    mounts: Arc<mounts::Mounts>,
    tasks: Arc<filestore_core::tasks::Tasks>,
    meta: Arc<Meta>,
    events: Arc<filestore_core::events::Events>,
    live: Arc<LiveLocations>,
    drivers: Arc<dyn filestore_core::storage::DriverSource>,
}

impl Service {
    /// 命令里本机的相对路径按 `client` 的当前目录算。
    fn run(
        &self,
        command: Command,
        io: &mut files::Io<'_>,
        client: &remote::Client<'_>,
    ) -> Result<(), Failure> {
        let Self {
            fs,
            layer,
            mounts,
            tasks,
            meta,
            events,
            live,
            drivers,
        } = self;
        let mountpoint_at = |p: &std::path::Path| mounts::normalize(&client.path(p)?);
        match command {
            Command::File(files::FileCommand::Benchmark {
                dir,
                yes,
                mounted: _,
            }) => {
                // 读完（空的）标准输入，之后才看得出命令行还在不在：不在了就停下、清理。
                let _ = std::io::copy(io.stdin, &mut std::io::sink());
                crate::benchmark_cmd::dir_in_daemon(fs, live, tasks, &dir, yes, io.out, client)
            }
            Command::Location(LocationCommand::Benchmark {
                name,
                last: _,
                yes,
                wait,
            }) => {
                // 可能刚添加，下一次探测还没到：先接入。
                live.attach_added(layer, drivers);
                crate::benchmark_cmd::location_in_daemon(
                    meta, tasks, layer, live, events, &name, yes, wait, io.out,
                )
            }
            // 本地文件由命令行那一侧读写，内容经输入输出传过来。
            Command::File(mut cmd) => {
                if let files::FileCommand::Put { source, .. } = &mut cmd {
                    *source = "-".into();
                }
                files::run(fs, cmd, io)
            }
            Command::Debug(DebugCommand::Blob(mut cmd)) => {
                match &mut cmd {
                    BlobCommand::Write { file, .. } => *file = None,
                    BlobCommand::Read { out, .. } => *out = None,
                    _ => {}
                }
                blob(layer, cmd, io)
            }
            Command::Mount {
                mountpoint,
                allow_other,
                fresh_contents,
                listen,
                webdav: _,
                subtree,
                read_only,
                auto_mount,
            } => {
                if listen.is_some() {
                    return Err("服务已经在运行，网页界面请用它自己的地址".into());
                }
                let flags = MountFlags {
                    read_only,
                    allow_other,
                    fresh_contents,
                };
                let mountpoint = mountpoint_at(&mountpoint)?;
                mounts.mount(&mountpoint, &subtree, flags, auto_mount)?;
                files::outln!(
                    io,
                    "已挂载 {}{}",
                    mountpoint.display(),
                    if auto_mount {
                        "，以后 serve 或 mount 启动时自动挂载"
                    } else {
                        ""
                    }
                );
                Ok(())
            }
            Command::Umount { mountpoint } => {
                let mountpoint = mountpoint_at(&mountpoint)?;
                mounts.umount(&mountpoint)?;
                files::outln!(io, "已卸载 {}", mountpoint.display());
                Ok(())
            }
            Command::Mounts { action: None } => {
                let list = mounts.list();
                if list.is_empty() {
                    files::outln!(io, "没有挂载");
                }
                // 一个挂载一行。
                for m in list {
                    files::outln!(
                        io,
                        "{}",
                        mounts::line(
                            &m.mountpoint,
                            Some((m.status, m.error.as_deref())),
                            &m.subtree,
                            m.flags,
                            m.auto_mount,
                            m.this_run_only
                        )
                    );
                }
                if let (_, Some(e)) = mounts.config() {
                    files::outln!(io, "自动挂载现在用不了：{e}");
                }
                Ok(())
            }
            Command::Mounts {
                action: Some(MountsCommand::Remount { mountpoint }),
            } => {
                let mountpoint = mountpoint_at(&mountpoint)?;
                mounts.remount(&mountpoint)?;
                files::outln!(io, "已重新挂载 {}", mountpoint.display());
                Ok(())
            }
            Command::Mounts {
                action: Some(MountsCommand::Forget { mountpoint }),
            } => {
                let mountpoint = mountpoint_at(&mountpoint)?;
                mounts.forget(&mountpoint)?;
                files::outln!(io, "已清除 {} 的记录", mountpoint.display());
                Ok(())
            }
            Command::Mounts {
                action: Some(MountsCommand::Auto { mountpoint, to }),
            } => {
                let mountpoint = mountpoint_at(&mountpoint)?;
                let dropped = mounts.set_auto(&mountpoint, to == OnOff::On)?;
                files::outln!(
                    io,
                    "{} {}",
                    mountpoint.display(),
                    if dropped {
                        "不再自动挂载；它启动时没有挂上，也就从列表里去掉了"
                    } else if to == OnOff::Off {
                        "不再自动挂载"
                    } else {
                        "以后 serve 或 mount 启动时自动挂载"
                    }
                );
                Ok(())
            }
            // 命令行那一侧只转来预览，改是它自己改元数据库里的记录。
            Command::Location(
                c @ (LocationCommand::Set { dry_run: true, .. }
                | LocationCommand::Enable { dry_run: true, .. }
                | LocationCommand::Drain { dry_run: true, .. }
                | LocationCommand::Remove { dry_run: true, .. }
                | LocationCommand::Remove {
                    force: true,
                    yes: false,
                    ..
                }),
            ) => {
                if matches!(c, LocationCommand::Remove { .. }) {
                    crate::location_cmd::refuse_removal_while_held(meta)?;
                }
                // 可能刚添加，下一次探测还没到：先接入，才看得到它的空间。
                live.attach_added(layer, drivers);
                live.invalidate();
                // 读完（空的）标准输入，之后才看得出命令行还在不在。
                let _ = std::io::copy(io.stdin, &mut std::io::sink());
                let mut told = crate::location_cmd::told_now_and_then(|t| client.note(&t));
                crate::location_cmd::preview_location(layer, &c, io.out, &mut |at| {
                    told(at);
                    !client.gone()
                })?;
                if let LocationCommand::Remove { name, .. } = &c {
                    files::outln!(
                        io,
                        "没有移除 {name}。看过上面这些，确认要移除：在网页上强制移除，或者停下 serve、mount 之后运行 {}",
                        crate::location_cmd::force_remove(name)
                    );
                }
                Ok(())
            }
            Command::Task(TaskCommand::List) => print_tasks(Some(tasks), layer, meta, io.out),
            Command::Location(LocationCommand::Status) => write_locations(io.out, meta, live, true),
            Command::Location(LocationCommand::Show { name }) => {
                // 可能刚添加，下一次探测还没到：先接入，才看得到它的空间。
                live.attach_added(layer, drivers);
                live.invalidate();
                crate::location_cmd::show_location(io.out, meta, layer, live, &name, true)
            }
            Command::Status => crate::status_cmd::print_status(io.out, meta, layer, live, true),
            Command::Check { wait } => crate::tasks_cmd::run_in_daemon(
                tasks,
                layer,
                meta,
                events,
                Kind::Check,
                wait.no_wait,
                io.out,
            ),
            Command::Location(LocationCommand::Online { name }) => {
                let line = crate::location_cmd::bring_online(live, layer, &name)?;
                files::outln!(io, "{line}");
                Ok(())
            }
            Command::Maintain(
                c @ (MaintainCommand::Reconcile { wait }
                | MaintainCommand::Reclaim { wait, .. }
                | MaintainCommand::Rewrite { wait }
                | MaintainCommand::Compact { wait }),
            ) => {
                let kind = match c {
                    MaintainCommand::Reconcile { .. } => Kind::Reconcile,
                    MaintainCommand::Compact { .. } => Kind::Compact,
                    MaintainCommand::Rewrite { .. } => Kind::Rewrite,
                    _ => Kind::Reclaim,
                };
                if let MaintainCommand::Reclaim {
                    now: true,
                    location,
                    yes,
                    until,
                    ..
                } = &c
                    && !crate::maintain_cmd::end_grace(
                        layer,
                        meta,
                        location.as_deref(),
                        yes.then_some(*until),
                        io.out,
                    )?
                {
                    return Ok(());
                }
                crate::tasks_cmd::run_in_daemon(
                    tasks,
                    layer,
                    meta,
                    events,
                    kind,
                    wait.no_wait,
                    io.out,
                )
            }
            Command::Maintain(MaintainCommand::Waiting(WaitingCommand::List)) => {
                crate::waiting_cmd::print_waiting(layer, meta, io.out)
            }
            Command::Maintain(MaintainCommand::Waiting(WaitingCommand::Delete {
                location,
                surplus,
                no_cache,
                confirm,
            })) => {
                let what = crate::waiting_cmd::delete_waiting_of(
                    layer, meta, &location, !no_cache, surplus, confirm, io.out,
                )?;
                let Some(what) = what else { return Ok(()) };
                let s = tasks.start_delete_waiting(layer, events, &location, what);
                crate::tasks_cmd::follow_to_end(tasks, s, Kind::DeleteWaiting, io.out)
            }
            Command::Maintain(MaintainCommand::Quarantine(c)) => {
                crate::quarantine_cmd::quarantine(layer, meta, c, io.out)
            }
            Command::Maintain(MaintainCommand::ResumeRepair { location }) => {
                let s = tasks
                    .start_resume_repair(layer, events, &location)
                    .map_err(|e| e.to_string())?;
                crate::tasks_cmd::follow_to_end(tasks, s, Kind::ResumeRepair, io.out)
            }
            Command::Metadata(MetadataCommand::Snapshot(SnapshotCommand::Create { wait })) => {
                crate::tasks_cmd::run_in_daemon(
                    tasks,
                    layer,
                    meta,
                    events,
                    Kind::Snapshot,
                    wait.no_wait,
                    io.out,
                )
            }
            Command::Metadata(MetadataCommand::Backup { dest, plain }) => {
                let dest = std::path::absolute(client.path(&dest)?)
                    .map_err(|e| format!("{}：{e}", dest.display()))?;
                crate::metadata_cmd::backup(meta, &dest, plain, io.out)
            }
            Command::Location(LocationCommand::Encrypt { name, to, yes }) => {
                // 可能刚添加，下一次探测还没到：先接入。
                live.attach_added(layer, drivers);
                live.invalidate();
                let r = crate::key_cmd::encrypt(layer, &name, to, yes, io.out);
                live.invalidate();
                r
            }
            Command::Key(c) => crate::key_cmd::in_daemon(meta, live, layer, c, io.stdin, io.out),
            Command::Metadata(MetadataCommand::Snapshot(SnapshotCommand::List { .. })) => {
                crate::metadata_cmd::print_snapshots(Some(tasks), layer, meta, io.out)
            }
            // 不转来的（见 `Command::way`）。
            Command::Fs(_)
            | Command::Policy(_)
            | Command::Driver(_)
            | Command::Serve { .. }
            | Command::Location(
                LocationCommand::Add { .. }
                | LocationCommand::List
                | LocationCommand::Rename { .. }
                | LocationCommand::Enable { .. }
                | LocationCommand::ReadOnly { .. }
                | LocationCommand::Offline { .. }
                | LocationCommand::Drain { .. }
                | LocationCommand::CancelDrain { .. }
                | LocationCommand::Set { .. }
                | LocationCommand::Remove { .. },
            )
            | Command::Maintain(MaintainCommand::ReleaseRecoveryHold { .. })
            | Command::Metadata(
                MetadataCommand::Path
                | MetadataCommand::Restore { .. }
                | MetadataCommand::Check { .. }
                | MetadataCommand::Snapshot(SnapshotCommand::Restore { .. }),
            ) => Err("这条命令不能转给运行中的服务".into()),
        }
    }
}

/// 启动后台维护，可选地启动网页界面。
/// `stop`：让这个进程像收到退出信号一样停止，网页上的“停止”用它。
pub(crate) fn start_daemon(
    o: Opened,
    web: Option<&str>,
    webdav: bool,
    stop: Arc<dyn Fn() + Send + Sync>,
) -> Result<Daemon, Failure> {
    use filestore_core::maintenance::Event;
    let lock = DaemonLock::acquire(&o.db_path)?;
    filestore_core::recovery::clean_leftovers(&o.db_path, None);
    let snapshots = match filestore_core::snapshot::every(&o.meta) {
        Ok(every) if every.value == filestore_core::snapshot::Every::Off => {
            "快照设成了不定期做，只在手动时做：filestore metadata snapshot create".to_string()
        }
        Ok(every) => format!(
            "{}把快照放到各存储位置一次，见 filestore metadata snapshot list",
            every.value.describe()
        ),
        Err(e) => format!("读不出快照的设置：{e}"),
    };
    eprintln!(
        "元数据库：{}（记录文件名、目录和文件在哪些存储位置；{snapshots}；另外也可以备份到别处：filestore metadata backup）",
        o.db_path.display()
    );
    for w in filestore_core::reserve::unreadable(&o.meta).unwrap_or_default() {
        eprintln!("注意：{w}");
    }
    if let Some(w) = crate::status_cmd::exposed_text(&o.meta) {
        eprintln!("注意：{w}");
    }
    if let Some(h) = crate::status_cmd::hold_text(&o.meta)? {
        eprintln!("注意：{h}");
    }
    let fs = Arc::new(
        filestore_core::naming::Fs::new(o.meta.clone(), o.layer.clone(), Arc::new(SystemClock))
            .map_err(|e| e.to_string())?,
    );
    // 上次目录测速中途退出留下的临时子目录。
    if let Err(e) = filestore_core::benchmark::dir::clean_leftover(&fs) {
        eprintln!("注意：上次测速留下的临时目录没能删掉，下次启动时再试：{e}");
    }
    // 后台任务的登记处：不开网页界面时也有，维护循环、网页和命令行接口共用。
    // 任务的记录和后台事件记在元数据库里，重启后还在；上次没来得及记下结果的任务记成被中断。
    let tasks = Arc::new(
        filestore_core::tasks::Tasks::open(o.meta.clone())
            .map_err(|e| format!("读不出后台任务的记录：{e}"))?,
    );
    let events = Arc::new(
        filestore_core::events::Events::open(o.meta.clone())
            .map_err(|e| format!("读不出后台事件：{e}"))?,
    );
    // 命令行在发现常驻进程时，把文件和 blob 命令转给它执行。
    let mounts = Arc::new(mounts::Mounts::new(
        fs.clone(),
        crate::local_config::AutoMounts::for_db(&o.db_path),
    ));
    let service = Service {
        fs: fs.clone(),
        layer: o.layer.clone(),
        mounts: mounts.clone(),
        tasks: tasks.clone(),
        meta: o.meta.clone(),
        events: events.clone(),
        live: o.live.clone(),
        drivers: o.drivers.clone(),
    };
    let handler: Arc<remote::Handler> = Arc::new(
        move |args: Vec<OsString>,
              stdin: &mut dyn Read,
              out: &mut dyn Write,
              client: &remote::Client<'_>| {
            let cli = Cli::try_parse_from(std::iter::once("filestore".into()).chain(args))
                .map_err(|e| e.to_string())?;
            let mut io = files::Io { stdin, out };
            let run = || service.run(cli.command, &mut io, client);
            filestore_core::util::caught(run).unwrap_or_else(|why| {
                let line = format!("执行命令时遇到程序错误：{why}");
                service.events.push_crash(line.clone());
                Err(line)
            })
        },
    );
    let listener = remote::Listener::start(&o.db_path, handler)
        .map_err(|e| format!("无法开启命令行接口：{e}"))?;
    let log = events.clone();
    let notes = events.clone();
    let maintainer = filestore_core::maintenance::Maintainer::start(
        o.layer.clone(),
        {
            let (live, layer, log) = (o.live.clone(), o.layer.clone(), events.clone());
            let added = events.clone();
            let drivers = o.drivers;
            let recovered: Arc<dyn Fn(AutoEvent) + Send + Sync> = {
                let log = events.clone();
                Arc::new(move |e| {
                    let line = e.describe();
                    eprintln!("{line}");
                    log.push(line);
                })
            };
            let seen = std::sync::Mutex::new(Vec::new());
            let note = move |live: &LiveLocations| {
                let now = live.waiting();
                for line in new_waiting(&mut seen.lock().unwrap(), now) {
                    eprintln!("{line}");
                    log.push(line);
                }
            };
            live.start_auto_online();
            // 启动时没接入的，马上说明。
            note(&live);
            // 每次探测之前，先放开期望状态改成了下线的（可能是命令行在别的进程里改的）。
            move || {
                live.release_taken_offline(&layer);
                live.check_released();
                // 命令行在别的进程里添加的：接入它们，不用重新启动。
                for name in live.attach_added(&layer, &drivers) {
                    let line = format!("接入了新添加的存储位置 {name}");
                    eprintln!("{line}");
                    added.push(line);
                }
                // 意外离线的又能访问够久了，自动上线。
                live.auto_online(&layer, &drivers, std::time::Instant::now(), &recovered);
                note(&live);
                live.managed()
            }
        },
        o.live.clone(),
        tasks.clone(),
        Default::default(),
        {
            let meta = o.meta.clone();
            move |e| {
                if let Event::Undecodable(news) = &e {
                    for line in undecodable_lines(&meta, news) {
                        eprintln!("{line}");
                        log.push(line);
                    }
                    return;
                }
                if let Event::Crashed(m) = &e {
                    let line = format!("后台任务出错：{m}");
                    if log.push_crash(line.clone()) {
                        eprintln!("{line}");
                    }
                    return;
                }
                let cancelled = |c: bool| if c { "（已取消）" } else { "" };
                let line = match e {
                    Event::ViewChanged => Some("存储位置状态有变化，开始调和".to_string()),
                    Event::Reconciled(r)
                        if r.cancelled || r.copied + r.removed + r.protected + r.failed > 0 =>
                    {
                        Some(format!(
                            "调和{}：复制 {}，移除 {}，未达成 {}，出错 {}{}",
                            cancelled(r.cancelled),
                            r.copied,
                            r.removed,
                            r.unsatisfied,
                            r.failed,
                            r.protected_note()
                        ))
                    }
                    // 什么也没改的不记（和任务页的最近结束的任务一样）。
                    Event::Rechecked(r) => {
                        let report = filestore_core::tasks::Report::Recheck(r);
                        (report.cancelled() || report.changed_anything()).then(|| report.message())
                    }
                    Event::PeriodicChecked(r) => {
                        let report = filestore_core::tasks::Report::PeriodicCheck(r);
                        (report.cancelled() || report.changed_anything()).then(|| report.message())
                    }
                    Event::Checked(r) => Some(filestore_core::tasks::Report::Check(r).message()),
                    Event::Reclaimed(r) if r.cancelled || r.removed > 0 => Some(format!(
                        "回收了 {} 个 object{}",
                        r.removed,
                        cancelled(r.cancelled)
                    )),
                    Event::Evicted(r) if r.cancelled || r.evicted > 0 => {
                        Some(format!("{}{}", r.message(), cancelled(r.cancelled)))
                    }
                    Event::Snapshot(r) => Some(r.message()),
                    Event::Rewritten(r) => {
                        (r.rewritten + r.damaged + r.failed > 0).then(|| r.message())
                    }
                    Event::Failed(m) => Some(format!("后台任务出错：{m}")),
                    _ => None,
                };
                if let Some(line) = line {
                    eprintln!("{line}");
                    log.push(line);
                }
            }
        },
    );
    let web = match web {
        Some(addr) => {
            let svc = Arc::new(filestore_web::Services {
                fs: fs.clone(),
                meta: o.meta.clone(),
                layer: o.layer.clone(),
                live: o.live.clone(),
                drivers: crate::drivers_cmd::drivers(),
                events,
                db_path: o.db_path.display().to_string(),
                mounts: Some(mounts.clone()),
                webdav: filestore_web::Webdav::new(webdav, mounts.webdav_recorded(), {
                    let mounts = mounts.clone();
                    Box::new(move |on| mounts.record_webdav(on))
                }),
                listen: Default::default(),
                verify: Default::default(),
                stop: Some(stop),
                db_check: Default::default(),
                tasks: tasks.clone(),
                apply_plans: Default::default(),
                location_previews: Default::default(),
                counts: Default::default(),
            });
            let server =
                filestore_web::serve(svc.clone(), addr).map_err(|e| format!("{addr}：{e}"))?;
            eprintln!("网页界面：http://{}/", server.addr);
            if svc.webdav.on() {
                eprintln!("WebDAV：http://{}/dav/", server.addr);
            }
            Some(server)
        }
        None => None,
    };
    // 本机配置里要自动挂载的：网页和命令行接口都开好之后再挂，没挂上的也能马上看到、重试。
    for line in mounts.mount_recorded() {
        eprintln!("{line}");
        notes.push(line);
    }
    Ok(Daemon {
        _lock: lock,
        listener,
        mounts,
        fs,
        maintainer,
        tasks,
        web,
        live: o.live,
        layer: o.layer,
        meta: o.meta,
        db_path: o.db_path,
        stopped: Arc::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use filestore_core::storage::memory::{MemoryDriver, Op};
    use filestore_core::storage::{Config, Driver};

    /// 有两个内存里的存储位置 a、b，要两份副本（保底一份）的常驻进程。
    fn daemon(dir: &std::path::Path) -> (Daemon, Arc<MemoryDriver>) {
        let db = dir.join("fs.db");
        create_fs(&db, 4096, None, None).unwrap();
        let cli = Cli::try_parse_from(["filestore", "policy", "set", "--copies", "2"]).unwrap();
        let Command::Policy(policy) = cli.command else {
            unreachable!()
        };
        let meta = Arc::new(Meta::open(&db).unwrap());
        crate::policy_cmd::policy(&meta, policy).unwrap();
        drop(meta);
        let mem = Arc::new(MemoryDriver::new());
        let drivers: Vec<Arc<dyn Driver>> = vec![mem.clone()];
        let meta = Meta::open(&db).unwrap();
        for name in ["a", "b"] {
            let config = Config::new().with("name", name);
            filestore_core::locations::add(&meta, &drivers, &SystemClock, name, "memory", config)
                .unwrap();
            let enabled = filestore_core::placement::DesiredState::Enabled;
            filestore_core::locations::set_desired(&meta, name, enabled).unwrap();
        }
        drop(meta);
        let o = open_with(&Some(db), Need::Daemon, Arc::new(drivers)).unwrap();
        (start_daemon(o, None, false, Arc::new(|| {})).unwrap(), mem)
    }

    fn count(db: &std::path::Path, table: &str) -> i64 {
        Meta::open(db)
            .unwrap()
            .with(|c| Ok(c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?))
            .unwrap()
    }

    /// 回报之后还在往慢的存储位置写的副本：正常停止时等它写完、记成副本，再关闭元数据库。
    #[test]
    fn a_clean_stop_waits_for_copies_still_being_written() {
        let dir = tempfile::tempdir().unwrap();
        let (d, mem) = daemon(dir.path());
        let slow = mem.control("b").unwrap();
        let held = slow.hold_until_dropped(Op::Put);
        let id = d.layer.create().unwrap();
        d.layer.write_at(id, 0, b"hello").unwrap();
        d.layer.flush(id).unwrap();
        slow.wait_held(1);
        // 核对过一份：时间还只记在内存里。取快照的任务卡住时留下的临时文件。
        let runs = filestore_core::data::VerifyRuns::default();
        assert!(runs.begin(&d.layer, id).unwrap().unwrap().step(&d.layer));
        let temp = format!("fs.db.filestore-tmp-snapshot-{}", "0a".repeat(16));
        let temp = dir.path().join(temp);
        std::fs::write(&temp, b"x").unwrap();
        std::thread::scope(|s| {
            let stop = s.spawn(|| d.stop());
            std::thread::sleep(std::time::Duration::from_secs(1));
            assert!(!stop.is_finished(), "没有等还在写的副本");
            drop(held);
            assert_eq!(stop.join().unwrap(), Ok(()));
        });
        assert_eq!(slow.object_count(), 1);
        let db = dir.path().join("fs.db");
        assert_eq!((count(&db, "replica"), count(&db, "reclaim_queue")), (2, 0));
        assert_eq!(count(&db, "replica WHERE verified_at NOT NULL"), 1);
        assert!(!temp.exists() && !remote::endpoint_path(&db).exists());
    }

    /// 有操作中途崩溃过、留下坏掉的锁：停止时照样写下数据、卸载、关闭元数据库，做完每一步。
    #[test]
    fn a_stop_after_a_crash_still_does_every_step() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let dir = tempfile::tempdir().unwrap();
        let (d, _mem) = daemon(dir.path());
        let [a, b] = [0, 1].map(|_| {
            let id = d.layer.create().unwrap();
            d.layer.write_at(id, 0, b"hello").unwrap();
            id
        });
        let hook: &filestore_core::data::CommitHook = &|_| panic!("测试：崩溃");
        let crashed = catch_unwind(AssertUnwindSafe(|| d.layer.flush_with(a, Some(hook))));
        assert!(crashed.is_err());
        d.mounts.crash_while_listing();
        assert_eq!(d.layer.unsaved().len(), 2);
        assert_eq!(d.stop(), Ok(()));
        let db = dir.path().join("fs.db");
        for id in [a, b] {
            let slices = format!("slice WHERE hex(blob_id)=upper('{id}')");
            assert_eq!(count(&db, &slices), 1);
        }
        assert!(!remote::endpoint_path(&db).exists());
        assert!(!dir.path().join("fs.db-wal").exists());
    }

    #[test]
    fn a_step_of_stopping_that_crashes_is_only_told() {
        assert_eq!(step("测试", || 1), Some(1));
        assert_eq!(step("测试", || -> i32 { panic!("测试：崩溃") }), None);
    }

    #[test]
    fn a_location_waiting_for_the_user_is_logged_when_that_is_news() {
        let w = |attached: bool, reachable: bool, reason: Option<&str>| Waiting {
            id: filestore_core::storage::LocationId([1; 16]),
            name: "d1".into(),
            attached,
            reachable,
            auto: None,
            reason: reason.map(Into::into),
        };
        let mut seen = Vec::new();
        let mut log = |now: Vec<Waiting>| new_waiting(&mut seen, now).join("|");
        assert_eq!(log(vec![]), "");
        let lost = log(vec![w(true, false, Some("拔掉了"))]);
        assert!(
            lost.contains("d1 离线了（拔掉了）") && lost.contains("location online d1"),
            "{lost}"
        );
        // 没有变化的不重复；又能访问了再说一句，只说一次。
        assert_eq!(log(vec![w(true, false, Some("拔掉了"))]), "");
        assert!(log(vec![w(true, true, None)]).contains("又能访问了"));
        assert_eq!(log(vec![w(true, true, None)]), "");
        assert_eq!(log(vec![w(true, false, None)]), "");
        // 上线之后又丢了：重新说。没有接入的说法不同。
        assert_eq!(log(vec![]), "");
        assert!(log(vec![w(false, false, Some("没有挂载"))]).contains("没有接入（没有挂载）"));
        assert_eq!(log(vec![]), "");
        assert!(log(vec![w(false, false, None)]).contains("改期望状态不会接入它"));
        // 自动接入很久没有回应：说一次。
        assert_eq!(log(vec![]), "");
        let coming = |stuck: bool| Waiting {
            auto: Some(filestore_core::locations::AutoBack {
                wait: std::time::Duration::from_secs(10),
                back_in: Some(std::time::Duration::ZERO),
                failed: None,
                stuck,
            }),
            ..w(false, true, None)
        };
        assert!(log(vec![coming(false)]).contains("马上自动上线"));
        assert!(log(vec![coming(true)]).contains("还没有回应"));
        assert_eq!(log(vec![coming(true)]), "");
    }
}
