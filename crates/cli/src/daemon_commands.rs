//! 常驻进程执行命令行转来的命令（哪些会转来见 `Command::way`）。

use std::ffi::OsString;
use std::io::{Read, Write};
use std::sync::Arc;

use clap::Parser;
use filestore_core::data::DataLayer;
use filestore_core::locations::LiveLocations;
use filestore_core::meta::Meta;
use filestore_core::tasks::Kind;
use filestore_web::MountFlags;

use crate::blob::blob;
use crate::cli::*;
use crate::open::*;
use crate::tasks_cmd::print_tasks;
use crate::{files, mounts, remote};

/// 执行命令行转来的命令要用的各部分。
pub(crate) struct Service {
    pub(crate) fs: Arc<filestore_core::naming::Fs>,
    pub(crate) layer: Arc<DataLayer>,
    pub(crate) mounts: Arc<mounts::Mounts>,
    pub(crate) tasks: Arc<filestore_core::tasks::Tasks>,
    pub(crate) meta: Arc<Meta>,
    pub(crate) events: Arc<filestore_core::events::Events>,
    pub(crate) live: Arc<LiveLocations>,
    pub(crate) drivers: Arc<dyn filestore_core::storage::DriverSource>,
    /// 像收到退出信号一样停止。
    pub(crate) stop: Arc<dyn Fn() + Send + Sync>,
}

impl Service {
    /// 命令行接口用它执行转来的命令；执行时崩溃的只算这条命令失败，也记成事件。
    pub(crate) fn into_handler(self) -> Arc<remote::Handler> {
        Arc::new(
            move |args: Vec<OsString>,
                  stdin: &mut dyn Read,
                  out: &mut dyn Write,
                  client: &remote::Client<'_>| {
                let cli = Cli::try_parse_from(std::iter::once("filestore".into()).chain(args))
                    .map_err(|e| e.to_string())?;
                let mut io = files::Io { stdin, out };
                let run = || self.run(cli.command, &mut io, client);
                filestore_core::util::caught(run).unwrap_or_else(|why| {
                    let line = format!("执行命令时遇到程序错误：{why}");
                    self.events.push_crash(line.clone());
                    Err(line)
                })
            },
        )
    }

    /// 命令里本机的相对路径按 `client` 的当前目录算。
    pub(crate) fn run(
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
            stop,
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
            Command::Location(LocationCommand::Status) => {
                write_locations(io.out, meta, layer, live, true)
            }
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
            Command::Maintain(MaintainCommand::Merge { location, wait }) => {
                let Some(name) = location else {
                    return crate::tasks_cmd::run_in_daemon(
                        tasks,
                        layer,
                        meta,
                        events,
                        Kind::Merge,
                        wait.no_wait,
                        io.out,
                    );
                };
                let s = tasks
                    .start_merge(layer, events, &name)
                    .map_err(|e| e.to_string())?;
                if let Some(f) =
                    crate::tasks_cmd::follow(tasks, s, Kind::Merge, wait.no_wait, io.out)?
                {
                    files::outln!(io, "{}", f.message);
                }
                Ok(())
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
            Command::Service(crate::service::ServiceCommand::Stop) => {
                stop();
                Ok(())
            }
            // 不转来的（见 `Command::way`）。
            Command::Fs(_)
            | Command::Policy(_)
            | Command::Driver(_)
            | Command::Serve { .. }
            | Command::Service(_)
            | Command::Licenses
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
