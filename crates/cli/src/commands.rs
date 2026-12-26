//! 分派命令：有常驻进程时转给它，没有时拿好锁、交给各条命令自己的文件（见 `main.rs` 开头）。
//!
//! 这里还有没有常驻进程时的 `mounts`，和给 `file`、`debug blob` 打开它们要用的部分。

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use filestore_core::clock::SystemClock;
use filestore_web::MountFlags;

use crate::check_cmd::check;
use crate::cli::*;
use crate::client::{forward, running_daemon};
use crate::daemon_lock::DaemonLock;
use crate::fs_cmd::fs;
use crate::location_cmd::location;
use crate::maintain_cmd::maintain;
use crate::metadata_cmd::metadata;
use crate::open::*;
use crate::status_cmd::status;
use crate::tasks_cmd::print_tasks;
use crate::{blob, files, serve};

/// 两份文件原样写出去；管道的另一头不读了（`| head`）不算失败。
fn licenses() -> Result<(), Failure> {
    let text = format!(
        "{}\n{}",
        filestore_web::LICENSE,
        filestore_web::THIRD_PARTY_LICENSES
    );
    match std::io::stdout().write_all(text.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}

pub(crate) fn run(cli: Cli) -> Result<(), Failure> {
    let way = cli.command.way();
    if matches!(way, Way::Daemon | Way::DaemonOrAlone)
        && let Some(db) = &cli.db
        && let Some(ep) = running_daemon(db)?
    {
        return forward(&cli.command, &ep);
    }
    if let Command::Check { wait }
    | Command::Maintain(
        MaintainCommand::Reconcile { wait }
        | MaintainCommand::Reclaim { wait, .. }
        | MaintainCommand::Compact { wait }
        | MaintainCommand::Rewrite { wait }
        | MaintainCommand::Merge { wait, .. },
    )
    | Command::Metadata(MetadataCommand::Snapshot(SnapshotCommand::Create { wait }))
    | Command::Location(LocationCommand::Benchmark { wait, .. }) = &cli.command
        && wait.no_wait
    {
        return Err(
            "没有运行中的 serve 或 mount：--no-wait 只在把任务交给它们时可用，这里会直接执行并等它做完"
                .into(),
        );
    }
    if let Command::Mount {
        auto_mount: true, ..
    } = &cli.command
    {
        return Err("没有运行中的 serve 或 mount：前台运行的 mount 给的挂载只在这次运行里有效，不能自动挂载。\
            要自动挂载，请先启动 serve（或另一个 mount），再用 mount --auto-mount 请它挂载"
            .into());
    }
    // 上次取快照中途退出留下的临时文件：独占得了锁才清，说明没有别的进程在用。
    if let (Command::Metadata(MetadataCommand::Snapshot(SnapshotCommand::Create { .. })), Some(db)) =
        (&cli.command, &cli.db)
        && db.exists()
        && let Ok(_lock) = DaemonLock::acquire(db)
    {
        filestore_core::recovery::clean_leftovers(db, None);
    }
    let _guard = match &cli.db {
        Some(db) if matches!(way, Way::HereAlone | Way::DaemonOrAlone) => {
            DaemonLock::hold_while_modifying(db)?
        }
        _ => None,
    };
    let db = &cli.db;
    match cli.command {
        Command::Status => status(db),
        Command::Check { .. } => check(db),
        Command::Task(TaskCommand::List) => {
            // 有常驻进程时已经转给它了，到这里说明没有。
            let o = open_all(db, Need::Nothing)?;
            print_tasks(None, &o.layer, &o.meta, &mut std::io::stdout().lock())
        }
        Command::Fs(c) => fs(db, c),
        Command::Policy(c) => crate::policy_cmd::policy(&open_meta(db, true)?, c),
        Command::Location(c) => location(db, c),
        Command::Driver(c) => crate::drivers_cmd::driver(db, c),
        Command::Metadata(c) => metadata(db, c),
        Command::Maintain(c) => maintain(db, c),
        Command::Key(c) => crate::key_cmd::key(db, c),
        Command::File(c) => file(db, c),
        Command::Debug(DebugCommand::Blob(c)) => blob_command(db, c),
        Command::Licenses => licenses(),
        Command::Serve {
            listen,
            webdav,
            auth_file,
        } => {
            if let Some(file) = auth_file {
                filestore_web::login_from_file(&file)?;
            }
            let _running = crate::service::hold_lock()?;
            serve::serve(db, listen, webdav)
        }
        Command::Service(c) => crate::service::service(db, c),
        Command::Mount {
            mountpoint,
            allow_other,
            fresh_contents,
            listen,
            webdav,
            subtree,
            read_only,
            auto_mount: _,
        } => {
            let flags = MountFlags {
                read_only,
                allow_other,
                fresh_contents,
            };
            serve::mount(db, mountpoint, flags, listen, webdav, subtree)
        }
        // 到这里说明没有常驻进程。
        Command::Mounts { action: None } => recorded_mounts(db),
        Command::Mounts {
            action:
                Some(MountsCommand::Auto {
                    mountpoint,
                    to: OnOff::Off,
                }),
        } => drop_recorded_mount(db, &mountpoint),
        Command::Umount { .. } | Command::Mounts { .. } => {
            Err("没有运行中的 serve 或 mount".into())
        }
    }
}

/// 没有运行中的常驻进程时的 `mounts`：列出本机配置里要自动挂载的挂载。
fn recorded_mounts(db: &Option<PathBuf>) -> Result<(), Failure> {
    let db = db
        .as_ref()
        .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?;
    if !db.exists() {
        return Err(format!("{} 不存在", db.display()));
    }
    let records = crate::local_config::AutoMounts::for_db(db)?.load()?;
    if records.is_empty() {
        println!("没有运行中的 serve 或 mount，这台机器上也没有要自动挂载的挂载");
        return Ok(());
    }
    println!(
        "没有运行中的 serve 或 mount。下面这些记在这台机器的本机配置里，serve 或 mount 启动时自动挂载："
    );
    for m in records {
        println!(
            "{}",
            crate::mounts::line(&m.mountpoint, None, &m.subtree, m.flags, true, false)
        );
    }
    Ok(())
}

/// 没有运行中的常驻进程时的 `mounts auto <目录> off`：直接从本机配置里去掉这条记录。
fn drop_recorded_mount(db: &Option<PathBuf>, mountpoint: &std::path::Path) -> Result<(), Failure> {
    let db = db
        .as_ref()
        .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?;
    if !db.exists() {
        return Err(format!("{} 不存在", db.display()));
    }
    let mountpoint = crate::mounts::normalize(mountpoint)?;
    let config = crate::local_config::AutoMounts::for_db(db)?;
    if !config.load()?.iter().any(|m| m.mountpoint == mountpoint) {
        return Err(format!(
            "没有运行中的 serve 或 mount，本机配置里也没有 {} 的自动挂载记录",
            mountpoint.display()
        ));
    }
    config.remove(&mountpoint)?;
    println!(
        "{} 不再自动挂载（已从本机配置里去掉它的记录）",
        mountpoint.display()
    );
    Ok(())
}

pub(crate) fn file(db: &Option<PathBuf>, cmd: files::FileCommand) -> Result<(), Failure> {
    if let files::FileCommand::Benchmark {
        dir, mounted: true, ..
    } = &cmd
    {
        return crate::benchmark_cmd::os_dir(dir);
    }
    // 只有读写文件内容的命令才需要存储位置；ls、stat、mkdir、rm 等只动元数据。
    let need = if matches!(
        cmd,
        files::FileCommand::Put { .. }
            | files::FileCommand::Cat { .. }
            | files::FileCommand::Truncate { .. }
            | files::FileCommand::Benchmark { .. }
    ) {
        Need::Data
    } else if matches!(
        cmd,
        files::FileCommand::Rule(crate::rules_cmd::RuleCommand::Apply { .. })
    ) {
        // 要按存储位置现在的状态估算对放置的影响；不接入就都成了离线。
        Need::Report
    } else {
        Need::Nothing
    };
    let o = open_all(db, need)?;
    let layer = o.layer.clone();
    let fs = filestore_core::naming::Fs::new(o.meta, o.layer, Arc::new(SystemClock))
        .map_err(|e| e.to_string())?;
    if let files::FileCommand::Benchmark { dir, yes, .. } = &cmd {
        return crate::benchmark_cmd::dir_here(&fs, &o.live, dir, *yes);
    }
    let result = files::run(
        &fs,
        cmd,
        &mut files::Io {
            stdin: &mut std::io::stdin(),
            out: &mut std::io::stdout().lock(),
        },
    );
    // 改了标签的文件要重新规划：没有常驻进程接着做，记成全量调和的请求留给下一个。
    layer.persist_invalidated().map_err(|e| e.to_string())?;
    result?;
    Ok(())
}

pub(crate) fn blob_command(db: &Option<PathBuf>, cmd: BlobCommand) -> Result<(), Failure> {
    let need = match cmd {
        BlobCommand::Read { .. } | BlobCommand::Write { .. } | BlobCommand::Truncate { .. } => {
            Need::Data
        }
        _ => Need::Nothing,
    };
    let layer = open_layer(db, need)?;
    blob::blob(
        &layer,
        cmd,
        &mut files::Io {
            stdin: &mut std::io::stdin(),
            out: &mut std::io::stdout().lock(),
        },
    )?;
    Ok(())
}
