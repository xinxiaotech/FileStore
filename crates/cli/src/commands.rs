//! 各条命令的执行：打开需要的部分，调用核心库，打印结果。

use std::path::PathBuf;
use std::sync::Arc;

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::data::{DataLayer, DrainWaits};
use filestore_core::location_preview::{self, LocationChange, LocationPreview, Progress};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::placement::{DesiredState, LocationNames, Locations as _, Tags};
use filestore_core::policy_store;
use filestore_core::reserve::{self, Reserve};
use filestore_core::snapshot::readable_time;
use filestore_web::MountFlags;

use crate::cli::*;
use crate::client::{forward, running_daemon};
use crate::daemon::{DaemonLock, modifies_files};
use crate::drivers_cmd::{drivers, parse_config};
use crate::open::*;
use crate::{blob, files, serve};

pub(crate) fn run(cli: Cli) -> Result<(), Failure> {
    // 测这台机器上的普通目录：和元数据库没有关系。
    if let Command::File(files::FileCommand::SpeedTest {
        dir, mounted: true, ..
    }) = &cli.command
    {
        return crate::speed_cmd::os_dir(dir);
    }
    if matches!(
        cli.command,
        Command::File(_)
            | Command::Blob(_)
            | Command::Mount { .. }
            | Command::Umount { .. }
            | Command::Mounts { .. }
            | Command::Location(
                LocationCommand::Online { .. }
                    | LocationCommand::Status
                    | LocationCommand::SpeedTest { last: false, .. }
                    | LocationCommand::Encrypt { .. }
            )
            | Command::Key(KeyCommand::Import { .. } | KeyCommand::Change { .. })
            | Command::Maintain(
                MaintainCommand::Status
                    | MaintainCommand::Tasks
                    | MaintainCommand::Check { .. }
                    | MaintainCommand::Reconcile { .. }
                    | MaintainCommand::Reclaim { .. }
                    | MaintainCommand::Compact { .. }
                    | MaintainCommand::Rewrite { .. }
                    | MaintainCommand::Waiting
                    | MaintainCommand::DropWaiting { .. }
                    | MaintainCommand::Quarantine(_)
                    | MaintainCommand::ResumeRepair { .. }
            )
            | Command::Location(
                LocationCommand::Set { dry_run: true, .. }
                    | LocationCommand::Remove { dry_run: true, .. }
            )
            | Command::Metadata(
                MetadataCommand::Backup { .. }
                    | MetadataCommand::Snapshot { .. }
                    | MetadataCommand::Snapshots
            )
    ) && let Some(db) = &cli.db
        && let Some(ep) = running_daemon(db)?
    {
        if let Command::Mount { web: Some(_), .. } = &cli.command {
            return Err("服务已经在运行，网页界面请用它自己的地址".into());
        }
        if let Command::Location(
            c @ (LocationCommand::Set { dry_run: true, .. }
            | LocationCommand::Remove { dry_run: true, .. }),
        ) = &cli.command
        {
            previewed(c)?;
        }
        return forward(&cli.command, &ep);
    }
    if let Command::Mounts { action: None } = &cli.command {
        return recorded_mounts(&cli.db);
    }
    if let Command::Mounts {
        action: Some(MountsCommand::Auto {
            mountpoint,
            off: true,
        }),
    } = &cli.command
    {
        return drop_recorded_mount(&cli.db, mountpoint);
    }
    if matches!(cli.command, Command::Umount { .. } | Command::Mounts { .. }) {
        return Err("没有运行中的 serve 或 mount".into());
    }
    if let Command::Maintain(
        MaintainCommand::Check { wait }
        | MaintainCommand::Reconcile { wait }
        | MaintainCommand::Reclaim { wait, .. }
        | MaintainCommand::Compact { wait }
        | MaintainCommand::Rewrite { wait },
    )
    | Command::Metadata(MetadataCommand::Snapshot { wait })
    | Command::Location(LocationCommand::SpeedTest { wait, .. }) = &cli.command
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
    if let (Command::Metadata(MetadataCommand::Snapshot { .. }), Some(db)) = (&cli.command, &cli.db)
        && db.exists()
        && let Ok(_lock) = DaemonLock::acquire(db)
    {
        filestore_core::recovery::clean_leftovers(db, None);
    }
    let _guard = match &cli.db {
        Some(db) if modifies_files(&cli.command) => DaemonLock::hold_while_modifying(db)?,
        _ => None,
    };
    let db = &cli.db;
    match cli.command {
        Command::Fs(c) => fs(db, c),
        Command::Location(c) => location(db, c),
        Command::Driver(c) => crate::drivers_cmd::driver(db, c),
        Command::Metadata(c) => metadata(db, c),
        Command::Maintain(c) => maintain(db, c),
        Command::Key(c) => crate::key_cmd::key(db, c),
        Command::File(c) => file(db, c),
        Command::Blob(c) => blob_command(db, c),
        Command::Serve { listen, webdav } => serve::serve(db, listen, webdav),
        Command::Mount {
            mountpoint,
            allow_other,
            fresh_contents,
            web,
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
            serve::mount(db, mountpoint, flags, web, webdav, subtree)
        }
        // 上面已经处理：有常驻进程就转给它，没有就报错。
        Command::Umount { .. } | Command::Mounts { .. } => unreachable!(),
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

/// 没有运行中的常驻进程时的 `mounts auto <目录> --off`：直接从本机配置里去掉这条记录。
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

pub(crate) fn fs(db: &Option<PathBuf>, cmd: FsCommand) -> Result<(), Failure> {
    match cmd {
        FsCommand::Create {
            tile_size,
            owner,
            name,
        } => {
            if tile_size == 0 {
                return Err("tile 大小必须大于零".into());
            }
            create_fs(
                db.as_ref()
                    .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?,
                tile_size,
                owner,
                name.as_deref(),
            )?;
            println!("已创建，tile 大小 {tile_size} 字节");
        }
        FsCommand::Name { name } => {
            let meta = open_meta(db, true)?;
            if let Some(name) = name {
                meta.set_fs_name(&name).map_err(|e| e.to_string())?;
            }
            match meta.fs_name().map_err(|e| e.to_string())? {
                Some(n) => println!("{n}"),
                None => println!("（没有起名字）"),
            }
        }
        FsCommand::Info => {
            let meta = open_meta(db, true)?;
            let tile = meta.tile_size().map_err(|e| e.to_string())?;
            let locs = locations::list(&meta).map_err(|e| e.to_string())?;
            println!(
                "名称：{}",
                meta.fs_name()
                    .map_err(|e| e.to_string())?
                    .unwrap_or_else(|| "（没有起名字）".into())
            );
            println!(
                "tile 大小：{}",
                tile.map_or("未初始化".to_string(), |t| t.to_string())
            );
            if let Some((u, g)) =
                filestore_core::naming::root_owner(&meta).map_err(|e| e.to_string())?
            {
                println!("所有者：{u}:{g}（根目录的属主；网页、WebDAV、命令行新建的文件归它）");
            }
            println!("存储位置：{} 个", locs.len());

            let p = policy_store::get(&meta).map_err(|e| e.to_string())?;
            let names = locs.iter().map(|l| (l.id, l.name.clone())).collect();
            println!(
                "预期位置：{}",
                policy_store::clauses_text(&p.expected_placement, &names)
            );
        }
        FsCommand::Reserve { value, builtin } => {
            let meta = open_meta(db, true)?;
            if let Some(v) = value {
                let r = Reserve::parse(&v)?;
                reserve::set_global(&meta, Some(r)).map_err(|e| e.to_string())?;
            } else if builtin {
                reserve::set_global(&meta, None).map_err(|e| e.to_string())?;
            }
            for w in reserve::unreadable(&meta).map_err(|e| e.to_string())? {
                println!("注意：{w}");
            }
            match reserve::global(&meta).map_err(|e| e.to_string())? {
                Some(r) => println!("文件系统级的保留空间：{}", r.describe()),
                None => println!(
                    "文件系统级的保留空间：没有设置，用内置默认（{}）",
                    reserve::BUILTIN_RESERVE.describe()
                ),
            }
        }
        FsCommand::CheckEvery { value, builtin } => {
            use filestore_core::periodic::{self, CheckEvery};
            let meta = open_meta(db, true)?;
            if let Some(v) = value {
                periodic::set_global(&meta, Some(CheckEvery::parse(&v)?))
                    .map_err(|e| e.to_string())?;
            } else if builtin {
                periodic::set_global(&meta, None).map_err(|e| e.to_string())?;
            }
            match periodic::global(&meta).map_err(|e| e.to_string())? {
                Some(c) => println!("文件系统级的定期检查：{}", c.describe()),
                None => println!(
                    "文件系统级的定期检查：没有设置，用内置默认（{}）",
                    periodic::BUILTIN.describe()
                ),
            }
            check_cost(&meta, None)?;
        }
        FsCommand::Compression { value, builtin } => {
            use filestore_core::compression;
            let meta = open_meta(db, true)?;
            let on = match value.as_deref() {
                Some("on") => Some(true),
                Some("off") => Some(false),
                Some(_) => return Err("只能是 on 或 off".into()),
                None => None,
            };
            if on.is_some() || builtin {
                compression::set(&meta, on).map_err(|e| e.to_string())?;
            }
            let (on, own) = compression::get(&meta).map_err(|e| e.to_string())?;
            println!(
                "压缩以后写入的数据：{}{}。已有的数据不动，照样读得出来（以前写的用 maintain compact 压上）",
                if on { "开" } else { "关" },
                if own { "" } else { "（内置默认）" }
            );
        }
        FsCommand::ConfirmWindow { value, builtin } => {
            use filestore_core::confirm_window;
            let meta = open_meta(db, true)?;
            if let Some(v) = value {
                let ms = confirm_window::parse(&v)?;
                confirm_window::set(&meta, Some(ms)).map_err(|e| e.to_string())?;
            } else if builtin {
                confirm_window::set(&meta, None).map_err(|e| e.to_string())?;
            }
            let (ms, own) = confirm_window::get(&meta).map_err(|e| e.to_string())?;
            println!(
                "删副本前，最近多久内核对过的不再重读：{}{}",
                confirm_window::describe(ms),
                if own { "" } else { "（内置默认）" }
            );
        }
        FsCommand::Policy {
            parts,
            fallback,
            fallback_at,
            dry_run,
        } => {
            let meta = open_meta(db, true)?;
            crate::policy_cmd::policy(&meta, *parts, fallback, fallback_at, dry_run)?;
        }
        FsCommand::Requirement(cmd) => {
            let meta = open_meta(db, true)?;
            crate::policy_cmd::requirement(&meta, cmd)?;
        }
        FsCommand::Binding(cmd) => {
            let meta = open_meta(db, true)?;
            crate::policy_cmd::binding(&meta, cmd)?;
        }
    }
    Ok(())
}

pub(crate) fn location(db: &Option<PathBuf>, cmd: LocationCommand) -> Result<(), Failure> {
    match cmd {
        LocationCommand::SpeedTest {
            name, last, yes, ..
        } => {
            if last {
                crate::speed_cmd::print_last(db, &name)?;
            } else {
                // 有常驻进程时已经转给它了，到这里说明没有：在这个进程里直接做。
                crate::speed_cmd::location_here(db, &name, yes)?;
            }
        }
        LocationCommand::Add {
            name,
            enable,
            driver,
            config,
            encrypt,
            no_encrypt,
        } => {
            let meta = open_meta(db, true)?;
            // 路径换成绝对的：之后接入它的常驻进程，当前目录和这里不一样。
            let drivers = drivers();
            let cfg = drivers.absolute(&driver, parse_config(&config)?)?;
            let encrypt =
                crate::key_cmd::encrypt_new(drivers.as_ref(), &driver, encrypt, no_encrypt);
            let rec = locations::add_with(
                &meta,
                drivers.as_ref(),
                &SystemClock,
                &name,
                &driver,
                cfg,
                encrypt,
            )
            .map_err(|e| match encrypt {
                true => format!("{e}。不想加密这个存储位置就加上 --no-encrypt"),
                false => e.to_string(),
            })?;
            println!("{} {}", rec.id, rec.name);
            if encrypt {
                println!("加密：写进去的内容、放到这里的元数据库快照都加密");
            }
            if enable {
                locations::set_desired(&meta, &name, DesiredState::Enabled)
                    .map_err(|e| e.to_string())?;
            } else {
                println!(
                    "待启用：启用之前不往这里放任何数据。要设标签先设好（location set {name} --tag 键=值），再启用：location set {name} --desired enabled"
                );
            }
        }
        LocationCommand::Encrypt { name, to, yes } => {
            // 没有常驻进程：在这个进程里接入它。
            let o = open_all(db, Need::Report)?;
            crate::key_cmd::encrypt(&o.layer, &name, to, yes, &mut std::io::stdout())?;
        }
        LocationCommand::List => {
            let meta = open_meta(db, true)?;
            for r in locations::list(&meta).map_err(|e| e.to_string())? {
                let tags: Vec<String> = r.tags.iter().map(|(k, v)| format!("{k}={v}")).collect();
                // 下线或排空之前是只读的：说出上线、取消排空之后回到只读。
                let resume = match r.desired {
                    DesiredState::Offline | DesiredState::Drained
                        if r.resume_desired == DesiredState::ReadOnly =>
                    {
                        "（之后回到 read-only）"
                    }
                    _ => "",
                };
                println!(
                    "{}  {}  {}  {}{resume}  [{}]",
                    r.id,
                    r.name,
                    r.driver,
                    locations::desired_name(r.desired),
                    tags.join(",")
                );
            }
        }
        LocationCommand::Status => {
            let o = open_all(db, Need::Report)?;
            write_locations(&mut std::io::stdout().lock(), &o.meta, &o.live, false)?;
        }
        LocationCommand::Usage { name } => {
            // 排空中的要按规划算预期位置放不下的副本，规划要看存储位置现在的状态：接入它们，
            // 像 `location status` 一样如实报告接不上的。
            let draining = locations::list(&*open_meta(db, true)?)
                .map_err(|e| e.to_string())?
                .iter()
                .any(|r| r.name == name && r.desired == DesiredState::Drained);
            let opened = open_all(
                db,
                if draining {
                    Need::Report
                } else {
                    Need::Nothing
                },
            )?;
            let o = locations::occupancy(&opened.meta, &name).map_err(|e| e.to_string())?;
            println!(
                "副本 {}，其中只有这一份的 object {}（{} 字节），备用副本 {}（{} 字节），等待删除的文件 {}，被隔离的副本 {}；这些副本占 {} 字节，压缩前是 {} 字节",
                o.replica_count,
                o.only_copy_count,
                o.only_copy_bytes,
                o.fallback_replica_count,
                o.fallback_replica_bytes,
                o.pending_delete_count,
                o.quarantined_count,
                o.replica_bytes,
                o.content_bytes
            );
            let rec = locations::list(&opened.meta)
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|r| r.name == name)
                .ok_or(format!("没有名为 {name} 的存储位置"))?;
            let named = opened
                .meta
                .with(|c| policy_store::named_by(c, rec.id))
                .map_err(|e| e.to_string())?;
            if !named.is_empty() {
                println!("点名它的设置：{}（移除之前要先改掉）", named.join("、"));
            }
            if rec.desired == DesiredState::Drained {
                let blockers = opened
                    .layer
                    .drain_blockers(rec.id)
                    .map_err(|e| e.to_string())?;
                let (protected, waits) = (blockers.protected, blockers.waits);
                let names = locations::names(&opened.meta).map_err(|e| e.to_string())?;
                let config = policy_store::config(&opened.meta).map_err(|e| e.to_string())?;
                let named_by = policy_store::placements_text(&config, &waits.named_placements);
                println!(
                    "{}",
                    drain_note(rec.drain_fallback, protected, &waits, &named_by, &names)
                );
            }
        }
        LocationCommand::Remove {
            name,
            force,
            dry_run,
        } => {
            if dry_run {
                let c = LocationCommand::Remove {
                    name,
                    force,
                    dry_run,
                };
                return preview_first(db, c, true);
            }
            let removed = if force {
                // 会读不到多少总要先说出来，算不出来就不移除。能走到这里说明没有常驻进程。
                let o = open_all(db, Need::Report)?;
                let shown = preview_here(&o, &name, &[LocationChange::Remove])
                    .map_err(|e| format!("没有移除 {name}：算不出会读不到多少数据（{e}）"))?;
                let view = o.layer.location_view();
                locations::remove_confirmed(&o.meta, &name, true, &view, Some(shown.loss_digest))
            } else {
                locations::remove(&*open_meta(db, true)?, &name, false)
            };
            let r = removed.map_err(|e| {
                let e = e.to_string();
                if e.starts_with(locations::STILL_NAMED) {
                    format!(
                        "{e}。副本要求用 fs requirement set（--clause 和 --at）改、fs requirement rm 删；备用存储位置用 fs policy --fallback-at 换，--fallback '' 不用"
                    )
                } else {
                    e
                }
            })?;
            println!("已移除 {name}");
            println!(
                "它里面的文件都没有删：如果有元数据库快照（metadata/ 目录，没有启用过加密的话看得到全部文件名和目录），也留在那里。盘要给别人用时，先删掉它们"
            );
            if r.lost > 0 {
                println!(
                    "有 {} 个 object 在别处没有好的副本，它们的数据现在读不到",
                    r.lost
                );
            }
            if r.unreadable > 0 {
                println!(
                    "另有 {} 个 object 别处的好副本都在现在读不到的存储位置上，它们上线之前读不到",
                    r.unreadable
                );
            }
            if r.quarantined > 0 {
                println!(
                    "这里的 {} 份被隔离的副本的记录一并丢掉了，它们的文件留在存储位置里",
                    r.quarantined
                );
            }
            if !r.named_by.is_empty() {
                let by_requirement = r.named_by.iter().any(|n| n != policy_store::FALLBACK_LABEL);
                let effect = if by_requirement {
                    "预期位置里点名它的条目只看点名的里面剩下的：凑得满份数照常算达成，凑不满的、要求每个各一份的算未达成，不会换到没有点名的存储位置；点名的里面没有别的可放时，凑不够保底份数的新写入会失败"
                } else {
                    "没有点名别的存储位置时等于没有备用存储位置"
                };
                println!(
                    "还点名它的设置：{}。它们从此显示“已移除的存储位置”，{effect}。请改掉它们（fs requirement set、fs policy）",
                    r.named_by.join("、")
                );
            }
        }
        LocationCommand::CancelDrain { name } => {
            let meta = open_meta(db, true)?;
            let back = locations::cancel_drain(&meta, &name).map_err(|e| e.to_string())?;
            println!(
                "已取消排空 {name}，回到 {}；已经搬走的数据不再搬回",
                locations::desired_name(back)
            );
        }
        LocationCommand::Online { name } => {
            // 没有常驻进程：这次接入核对身份标记；下线的回到下线之前的期望状态
            // （启用或只读），之后的命令启动时照常接入它。
            let o = open_all(db, Need::Report)?;
            println!("{}", bring_online(&o.live, &o.layer, &name)?);
        }
        LocationCommand::Rename { name, new_name } => {
            let meta = open_meta(db, true)?;
            locations::rename(&meta, &name, &new_name).map_err(|e| e.to_string())?;
            println!("{name} 已改名为 {new_name}");
        }
        LocationCommand::Set {
            name,
            tags,
            clear_tags,
            desired,
            no_fallback,
            reserve,
            inherit_reserve,
            check_every,
            inherit_check_every,
            dry_run,
            auto_online,
        } => {
            // 先核对全部参数再改：有一项不对时什么都不写。
            let reserve = reserve.map(|v| Reserve::parse(&v)).transpose()?;
            let check_every = check_every
                .map(|v| filestore_core::periodic::CheckEvery::parse(&v))
                .transpose()?;
            let auto_online = auto_online
                .map(|v| match v.as_str() {
                    "on" => Ok(true),
                    "off" => Ok(false),
                    _ => Err("--auto-online 只能是 on 或 off"),
                })
                .transpose()?;
            let desired = desired
                .map(|i| locations::parse_settable_desired(&i).map_err(|e| e.to_string()))
                .transpose()?;
            let map = parse_tags(&tags)?;
            let changes = set_changes(&tags, clear_tags, desired, no_fallback)?;
            if dry_run && changes.is_empty() {
                return Err(NOTHING_TO_PREVIEW.into());
            }
            if !changes.is_empty() {
                let c = LocationCommand::Set {
                    name: name.clone(),
                    tags: tags.clone(),
                    clear_tags,
                    desired: desired
                        .filter(|d| matches!(d, DesiredState::Enabled | DesiredState::Drained))
                        .map(|d| locations::desired_name(d).to_string()),
                    no_fallback,
                    reserve: None,
                    inherit_reserve: false,
                    check_every: None,
                    inherit_check_every: false,
                    dry_run: true,
                    auto_online: None,
                };
                preview_first(db, c, dry_run)?;
            }
            if dry_run {
                return Ok(());
            }
            let meta = open_meta(db, true)?;
            let was_offline = locations::list(&meta)
                .map_err(|e| e.to_string())?
                .iter()
                .any(|r| r.name == name && r.desired == DesiredState::Offline);
            if clear_tags || !tags.is_empty() {
                locations::set_tags(&meta, &name, &map).map_err(|e| e.to_string())?;
            }
            match desired {
                Some(DesiredState::Drained) => {
                    locations::drain(&meta, &name, !no_fallback).map_err(|e| e.to_string())?;
                    if let Some(note) = named_while_draining(&meta, &name)? {
                        println!("{note}");
                    }
                }
                Some(i) => {
                    locations::set_desired(&meta, &name, i).map_err(|e| e.to_string())?;
                }
                None => {}
            }
            if let Some(d) = desired
                && was_offline
                && d != DesiredState::Offline
            {
                println!(
                    "{name} 是下线的，只改期望状态不会接入它：serve 或 mount 在运行时，用 location online {name} 上线；\
                     没有在运行的，下次启动时会接入它{}",
                    if d == DesiredState::Drained {
                        "。上线之前，只有这里有的数据搬不走，排空不会完成"
                    } else {
                        ""
                    }
                );
            }
            if reserve.is_some() || inherit_reserve {
                locations::set_reserve(&meta, &name, reserve).map_err(|e| e.to_string())?;
            }
            if check_every.is_some() || inherit_check_every {
                locations::set_check_every(&meta, &name, check_every).map_err(|e| e.to_string())?;
                check_cost(&meta, Some(&name))?;
            }
            if let Some(on) = auto_online {
                locations::set_auto_online(&meta, &name, on).map_err(|e| e.to_string())?;
                println!(
                    "{name}：意外离线后{}",
                    if on {
                        "自动恢复（又能访问、确认还是它自己，过一会儿就上线）"
                    } else {
                        "不自动恢复，等用户上线"
                    }
                );
            }
        }
    }
    Ok(())
}

fn parse_tags(tags: &[String]) -> Result<Tags, Failure> {
    let mut map = Tags::new();
    for t in tags {
        let (k, v) = t.split_once('=').ok_or(format!("标签要写成 键=值：{t}"))?;
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

const NOTHING_TO_PREVIEW: &str = "--dry-run 只预览改标签（--tag、--clear-tags）、启用（--desired enabled）和排空（--desired drained）；别的改动不会引起数据的复制";

/// `location set` 的参数里会引起复制和移除的改动；参数不合理时说明。
fn set_changes(
    tags: &[String],
    clear_tags: bool,
    desired: Option<DesiredState>,
    no_fallback: bool,
) -> Result<Vec<LocationChange>, Failure> {
    if no_fallback && desired != Some(DesiredState::Drained) {
        return Err("--no-fallback 只能和 --desired drained 一起用".into());
    }
    let mut changes = Vec::new();
    if clear_tags || !tags.is_empty() {
        changes.push(LocationChange::Tags(parse_tags(tags)?));
    }
    match desired {
        Some(DesiredState::Enabled) => changes.push(LocationChange::Enable),
        Some(DesiredState::Drained) => changes.push(LocationChange::Drain {
            fallback: !no_fallback,
        }),
        _ => {}
    }
    Ok(changes)
}

/// 带着 `--dry-run` 的 `location set`、`location remove` 预览哪个存储位置的什么改动。参数不合理、
/// 没有可以预览的改动时说明，转给常驻进程之前就要核对。
fn previewed(c: &LocationCommand) -> Result<(&str, Vec<LocationChange>), Failure> {
    match c {
        LocationCommand::Remove { name, .. } => Ok((name, vec![LocationChange::Remove])),
        LocationCommand::Set {
            name,
            tags,
            clear_tags,
            desired,
            no_fallback,
            ..
        } => {
            let desired = desired
                .as_deref()
                .map(|d| locations::parse_settable_desired(d).map_err(|e| e.to_string()))
                .transpose()?;
            let changes = set_changes(tags, *clear_tags, desired, *no_fallback)?;
            if changes.is_empty() {
                return Err(NOTHING_TO_PREVIEW.into());
            }
            Ok((name, changes))
        }
        _ => Err("这条命令没有预览".into()),
    }
}

/// 改之前先给出预览。`c` 是带着 `--dry-run` 的命令：有常驻进程时转给它（存储位置被它占着，只有它看得
/// 到空间和在不在线），没有时在这里接入存储位置来算。`only` 是用户只要预览：这时算不出来就报错，
/// 否则说一声、照样改。
fn preview_first(db: &Option<PathBuf>, c: LocationCommand, only: bool) -> Result<(), Failure> {
    let result = (|| {
        // 只要预览时能走到这里，说明没有常驻进程：有的话整条命令已经转给它了。
        if let Some(path) = db
            && let Some(ep) = running_daemon(path)?
        {
            return forward(&Command::Location(c), &ep);
        }
        let o = open_all(db, Need::Report)?;
        let (name, changes) = previewed(&c)?;
        preview_here(&o, name, &changes).map(drop)
    })();
    match result {
        Err(e) if !only => {
            println!("注意：没能预览：{e}");
            Ok(())
        }
        r => r,
    }
}

/// 在这个进程里预览并打印，说明哪些存储位置没有接入。
fn preview_here(
    o: &Opened,
    name: &str,
    changes: &[LocationChange],
) -> Result<LocationPreview, Failure> {
    for l in o.live.waiting() {
        let why = l.reason.map_or(String::new(), |r| format!("（{r}）"));
        println!("注意：存储位置 {} 没有接入{why}，预览按它离线估算", l.name);
    }
    let mut told = told_now_and_then(|text| eprintln!("{text}"));
    print_preview(&o.layer, name, changes, &mut std::io::stdout(), &mut |at| {
        told(at);
        true
    })
}

/// 预览的进度隔两秒说一次；两秒内做完的不说。
pub(crate) fn told_now_and_then(tell: impl Fn(String)) -> impl FnMut(Progress) {
    let started = std::time::Instant::now();
    let mut told = 0;
    move |at| {
        let turn = started.elapsed().as_secs() / 2;
        if turn > told {
            told = turn;
            tell(at.to_string());
        }
    }
}

/// 执行带着 `--dry-run` 的 `location set`、`location remove`：打印预览，什么也不改。
pub(crate) fn preview_location(
    layer: &DataLayer,
    c: &LocationCommand,
    out: &mut dyn std::io::Write,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<(), Failure> {
    let (name, changes) = previewed(c)?;
    print_preview(layer, name, &changes, out, progress).map(drop)
}

fn print_preview(
    layer: &DataLayer,
    name: &str,
    changes: &[LocationChange],
    out: &mut dyn std::io::Write,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<LocationPreview, Failure> {
    let p = location_preview::preview(layer, name, changes, progress).map_err(|e| e.to_string())?;
    let p = p.ok_or("预览被取消了")?;
    let mut text = String::from("预览（估算，按现在的副本和存储位置的状态）：\n");
    for line in p.lines(changes) {
        text += &format!("  {line}\n");
    }
    out.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(p)
}

/// 上线一个存储位置，返回报告的一句话。
pub(crate) fn bring_online(
    live: &locations::LiveLocations,
    layer: &filestore_core::data::DataLayer,
    name: &str,
) -> Result<String, Failure> {
    match live.bring_online(layer, drivers().as_ref(), name) {
        Ok(locations::BroughtOnline::Already) => Ok(format!("{name} 已经在线")),
        Ok(locations::BroughtOnline::Online(DesiredState::Pending)) => Ok(format!(
            "{name} 已上线：身份标记核对一致。它还没有启用，启用之前不往那里放任何数据：location set {name} --desired enabled"
        )),
        Ok(locations::BroughtOnline::Online(d)) => Ok(format!(
            "{name} 已上线：身份标记核对一致，恢复使用。现在的期望状态是 {}；要停用它，用 location set {name} --desired offline",
            locations::desired_name(d)
        )),
        Err(e) => Err(format!("{name} 没有上线：{e}")),
    }
}

/// 设置定期检查周期之后的说明：各存储位置（`only` 给了时只说这一个）现在生效的周期和按它
/// 现在到期的副本份数、大小（下一轮要读这么多），定期检查的开销；不定期检查的说明后果。
fn check_cost(meta: &Meta, only: Option<&str>) -> Result<(), Failure> {
    use filestore_core::periodic::{self, CheckEvery};
    let global = periodic::global(meta).map_err(|e| e.to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut periodic_any = false;
    let mut off_any = false;
    for r in locations::list(meta).map_err(|e| e.to_string())? {
        if only.is_some_and(|n| n != r.name) {
            continue;
        }
        let (every, layer) = periodic::resolve(r.check_every, global);
        match every {
            CheckEvery::Off => {
                off_any = true;
                println!("  {}：不定期检查（{}）", r.name, layer.label());
            }
            CheckEvery::Every(ms) => {
                periodic_any = true;
                let (count, bytes, _) =
                    periodic::due_at(meta, r.id, now, ms).map_err(|e| e.to_string())?;
                println!(
                    "  {}：{}（{}），现在到期 {count} 份副本，共 {}",
                    r.name,
                    every.describe(),
                    layer.label(),
                    filestore_core::reserve::size_text(bytes)
                );
            }
        }
    }
    if periodic_any {
        println!(
            "定期检查把到期的副本整份读出来核对（校验和是对整份数据算的）：一轮读的数据量等于到期副本的\
             总大小，在网盘上是流量和时间；离线的存储位置上的等它上线之后再查。新写下、还没核对过的副本\
             也算到期，大约一天内会被读回核对一次。"
        );
    }
    if off_any {
        println!(
            "不定期检查：那里长期不读的数据坏了不会被发现，只有读到它、或者手动检查时才发现；那时如果\
             别处的副本也坏了，就来不及修复了。"
        );
    }
    Ok(())
}

/// 开始排空的存储位置还被点名时要说的话：哪些设置、怎样会让排空完不成。没有被点名时没有。
fn named_while_draining(meta: &Meta, name: &str) -> Result<Option<String>, Failure> {
    let list = locations::list(meta).map_err(|e| e.to_string())?;
    let Some(rec) = list.into_iter().find(|r| r.name == name) else {
        return Ok(None);
    };
    let named = meta
        .with(|c| policy_store::named_by(c, rec.id))
        .map_err(|e| e.to_string())?;
    if named.is_empty() {
        return Ok(None);
    }
    let mut out = format!("点名它的设置：{}（移除之前要先改掉）", named.join("、"));
    if named.iter().any(|n| n != policy_store::FALLBACK_LABEL) {
        out += "。用作预期位置的副本要求里没有别的存储位置可选时，这里的副本搬不走，排空不会完成：用 fs requirement set 换成或加上别的存储位置；搬不走的有多少看 location usage";
    }
    Ok(Some(out))
}

/// 排空中的存储位置在 `location usage` 里多出的一行：这次排空用不用备用存储位置，挡着排空
/// 完成的副本：预期位置放不下的、等别的存储位置上线的副本，和受保护的缓存副本（保底份数还要
/// 它们、别处放不下）。`protected` 是（份数, 字节数），`named_by` 是因为点名了它、让 `waits.named`
/// 放不下的设置。
fn drain_note(
    fallback: bool,
    protected: (usize, u64),
    waits: &DrainWaits,
    named_by: &[String],
    names: &LocationNames,
) -> String {
    let unplaced = waits.unplaced;
    let mut out = if fallback {
        "排空：可以用备用存储位置".to_string()
    } else {
        "排空：不用备用存储位置".to_string()
    };
    if unplaced.0 > 0 {
        let why = if fallback {
            "备用存储位置只接下保底份数需要的副本，它们保底份数不缺，或者没有能放的备用存储位置"
        } else {
            "这次排空不放到备用存储位置；其中保底份数需要的，重新排空并允许用备用存储位置后会放到那里"
        };
        let naming = format!(
            "点名它的设置（{}）没有别的存储位置可选，用 fs requirement set 换成或加上别的存储位置，排空才能完成",
            named_by.join("、")
        );
        out += &format!(
            "；预期位置放不下的副本 {}（{} 字节）：",
            unplaced.0, unplaced.1
        );
        if waits.named.0 == unplaced.0 {
            out += &format!("{naming}。{why}");
        } else {
            out += &format!(
                "按策略别处放不下（符合条件的存储位置不够、离线、写满或触到保留空间，或者条目点名的存储位置已移除），{why}。它们留在这里，能放下之前排空不会完成"
            );
            if waits.named.0 > 0 {
                out += &format!(
                    "。其中 {} 份（{} 字节）是因为{naming}",
                    waits.named.0, waits.named.1
                );
            }
        }
    }
    if waits.unreachable.0 > 0 {
        let at: Vec<String> = waits
            .unreachable_at
            .iter()
            .map(|l| names.show(*l))
            .collect();
        out += &format!(
            "；等存储位置 {} 上线的副本 {}（{} 字节）：策略要的副本里有的在那里，现在读不到；读得到之前这里的先留着，上线之后排空接着进行",
            at.join("、"),
            waits.unreachable.0,
            waits.unreachable.1
        );
    }
    if protected.0 > 0 {
        let why = if fallback {
            "别处放不下，也没有能放的备用存储位置（没有设置、没有符合的、离线、写满或触到保留空间）"
        } else {
            "别处放不下，这次排空不放到备用存储位置；要让排空完成，可以重新排空并允许用备用存储位置"
        };
        out += &format!(
            "；受保护的缓存副本 {}（{} 字节）：保底份数还要它们，{why}。它们留在这里，排空不会完成",
            protected.0, protected.1
        );
    }
    out
}

pub(crate) fn metadata(db: &Option<PathBuf>, cmd: MetadataCommand) -> Result<(), Failure> {
    match cmd {
        MetadataCommand::Path => {
            let path = db.as_ref().ok_or("没有可用的默认位置，请用 --db 指定")?;
            println!("{}", path.display());
        }
        MetadataCommand::Verify {
            file,
            master_key_file,
        } => {
            let path = file
                .or_else(|| db.clone())
                .ok_or("请指定要检查的文件，或用 --db 指定元数据库")?;
            if !path.exists() {
                return Err(format!("{} 不存在", path.display()));
            }
            // 解开的临时文件放在元数据库旁边，不放到备份所在的盘上去；没有时放在系统的临时目录里。
            let beside = db
                .clone()
                .filter(|d| d.parent().is_some_and(|p| p.is_dir()))
                .unwrap_or_else(|| std::env::temp_dir().join("filestore"));
            crate::key_cmd::with_master(master_key_file.as_deref(), |unlock| {
                filestore_core::snapshot::verify_backup(&path, &beside, unlock)
            })?;
            println!("{} 完整", path.display());
        }
        MetadataCommand::Backup { dest, plain } => {
            let meta = open_meta(db, true)?;
            backup(&meta, &dest, plain, &mut std::io::stdout().lock())?;
        }
        MetadataCommand::Restore {
            source,
            master_key_file,
        } => {
            let target = db.as_ref().ok_or("请用 --db 指定要恢复成的元数据库路径")?;
            let _lock = lock_for_recovery(target, Some(&source))?;
            crate::key_cmd::with_master(master_key_file.as_deref(), |unlock| {
                filestore_core::snapshot::restore_backup(&source, target, unlock)
            })?;
            println!("已从 {} 恢复到 {}", source.display(), target.display());
            println!("{}", next_steps(target));
        }
        MetadataCommand::Snapshot { .. } => {
            // 有常驻进程时已经转给它了，到这里说明没有：在这个进程里直接做。
            let o = open_all(db, Need::Data)?;
            let r = filestore_core::snapshot::take(&o.layer, &mut |_, _| true)
                .map_err(|e| format!("元数据库快照失败：{e}"))?;
            println!("{}", r.message());
        }
        MetadataCommand::Snapshots => {
            let o = open_all(db, Need::Report)?;
            print_snapshots(None, &o.layer, &o.meta, &mut std::io::stdout().lock())?;
        }
        MetadataCommand::SnapshotEvery { value, builtin } => {
            use filestore_core::snapshot::{Every, every, set_every};
            let meta = open_meta(db, true)?;
            if builtin {
                set_every(&meta, None).map_err(|e| e.to_string())?;
            } else if let Some(v) = value {
                set_every(&meta, Some(Every::parse(&v)?)).map_err(|e| e.to_string())?;
            }
            let (e, b) = every(&meta).map_err(|e| e.to_string())?;
            println!(
                "元数据库快照：{}{}（serve 或 mount 运行时按它做）",
                e.describe(),
                if b { "（内置默认）" } else { "" }
            );
        }
        MetadataCommand::SnapshotKeep { value, builtin } => {
            use filestore_core::snapshot::{keep, set_keep};
            let meta = open_meta(db, true)?;
            if builtin {
                set_keep(&meta, None).map_err(|e| e.to_string())?;
            } else if let Some(v) = value {
                set_keep(&meta, Some(v)).map_err(|e| e.to_string())?;
            }
            let (n, b) = keep(&meta).map_err(|e| e.to_string())?;
            println!(
                "每个存储位置留最新的 {n} 份元数据库快照{}（下一次放好快照之后清理）",
                if b { "（内置默认）" } else { "" }
            );
        }
        MetadataCommand::Recover {
            from,
            fs,
            snapshot,
            list,
            master_key_file,
        } => recover(
            db,
            &from,
            fs.as_deref(),
            snapshot.as_deref(),
            list,
            master_key_file.as_deref(),
        )?,
    }
    Ok(())
}

/// 快照取于什么时候，给人看；比现在晚的说明取它时时钟不准。
fn taken(now: u64, at: u64) -> String {
    if at > now {
        format!("{}（比现在晚：取它时时钟不准）", readable_time(at))
    } else {
        format!("{}（{}）", readable_time(at), ago(now, at))
    }
}

/// `metadata snapshots` 的输出：设置、最近一次、下一次、各存储位置上的快照。`tasks` 是常驻进程
/// 里的登记处；没有常驻进程时是 `None`，下一次的时间只是“它运行时”的。
pub(crate) fn print_snapshots(
    tasks: Option<&filestore_core::tasks::Tasks>,
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    use filestore_core::snapshot;
    let w = |out: &mut dyn std::io::Write, line: String| {
        writeln!(out, "{line}").map_err(|e| e.to_string())
    };
    let err = |e: filestore_core::data::DataError| e.to_string();
    let now = SystemClock.now().0;
    let (every, every_builtin) = snapshot::every(meta).map_err(err)?;
    let (keep, keep_builtin) = snapshot::keep(meta).map_err(err)?;
    let mark = |b: bool| if b { "（内置默认）" } else { "" };
    w(
        out,
        format!(
            "元数据库快照：{}{}，每个存储位置留最新的 {keep} 份{}",
            every.describe(),
            mark(every_builtin),
            mark(keep_builtin)
        ),
    )?;
    w(out, format!("文件系统 id：{}", meta.fs_id().map_err(err)?))?;
    let (last, last_ok) = snapshot::last(meta).map_err(err)?;
    match &last {
        None => w(out, "最近一次：还没有做过".into())?,
        Some(r) => w(
            out,
            format!("最近一次：{}：{}", taken(now, r.at_ms), r.message()),
        )?,
    }
    match last_ok {
        Some(t) => w(out, format!("最近一次成功：{}", taken(now, t)))?,
        None => w(out, "最近一次成功：没有".into())?,
    }
    let running = tasks.is_some_and(|t| {
        t.running()
            .iter()
            .any(|t| t.kind == filestore_core::tasks::Kind::Snapshot)
    });
    let all = snapshot::list(layer).map_err(err)?;
    let next = match (snapshot::due_at(layer).map_err(err)?, running) {
        (_, true) => "正在做".to_string(),
        (None, _) => "不定期做，只在手动时做（metadata snapshot）".to_string(),
        (Some(_), _) if all.is_empty() => "还没有存储位置，添加之后才做".to_string(),
        (Some(t), _) if t <= now => "已经到期".to_string(),
        (Some(t), _) => format!("{}（{}后）", readable_time(t), length(t - now)),
    };
    w(
        out,
        format!(
            "下一次：{next}{}",
            if tasks.is_none() {
                "。定期快照只在 serve 或 mount 运行时做"
            } else {
                ""
            }
        ),
    )?;
    w(out, "各存储位置上的快照：".into())?;
    if all.is_empty() {
        w(out, "  （还没有存储位置）".into())?;
    }
    for l in all {
        match l.snapshots {
            Err(e) => w(out, format!("  {}：读不出：{e}", l.location))?,
            Ok(v) if v.is_empty() => w(out, format!("  {}：没有", l.location))?,
            Ok(v) => w(
                out,
                format!(
                    "  {}：{} 份，最新的是第 {} 份，取于 {}，{} 字节",
                    l.location,
                    v.len(),
                    v[0].seq,
                    taken(now, v[0].at_ms),
                    v[0].size
                ),
            )?,
        }
    }
    Ok(())
}

/// `metadata backup`：有常驻进程时由它执行，没有时在命令里直接做。
pub(crate) fn backup(
    meta: &Meta,
    dest: &std::path::Path,
    plain: bool,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    let encrypted =
        filestore_core::snapshot::backup(meta, dest, plain).map_err(|e| e.to_string())?;
    // 记下这次备份，界面据此提醒多久没备份了。只是给人看的记录，写不进去不算备份失败。
    let _ = meta.record_backup(SystemClock.now().0, &dest.display().to_string());
    writeln!(
        out,
        "已把元数据库备份到 {}（只有文件名、目录和存储位置记录，不含文件内容）{}",
        dest.display(),
        if encrypted {
            "。它是加密的，恢复时要主密钥"
        } else {
            ""
        }
    )
    .map_err(|e| e.to_string())
}

/// 恢复成 `target` 期间持有常驻进程的锁：没有别的进程在用这个路径（文件被删掉了、常驻进程还
/// 开着它的也算），恢复期间也起不来。什么也还没写时先确认这里能新建。
/// `source` 是要从它恢复的备份：清理以前留下的临时文件时不动它。
fn lock_for_recovery(
    target: &std::path::Path,
    source: Option<&std::path::Path>,
) -> Result<DaemonLock, Failure> {
    if target.exists() {
        return Err(format!("{} 已存在，不覆盖", target.display()));
    }
    // 先看常驻进程：它还开着的话，旁边的 WAL 也还在用，不能叫用户挪走。
    if crate::daemon::held(target) {
        return Err(crate::daemon::still_held(target));
    }
    filestore_core::recovery::refuse_leftovers(target)?;
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}：{e}", parent.display()))?;
    }
    let lock = DaemonLock::acquire(target)?;
    filestore_core::recovery::clean_leftovers(target, source);
    Ok(lock)
}

/// `metadata recover`：元数据库丢失时，从存储位置目录里的快照恢复成 `--db` 指定的新元数据库。
fn recover(
    db: &Option<PathBuf>,
    from: &[PathBuf],
    fs: Option<&str>,
    pick: Option<&str>,
    list: bool,
    master_key_file: Option<&std::path::Path>,
) -> Result<(), Failure> {
    use filestore_core::snapshot::{self, Source};
    use filestore_core::storage::local::LocalStore;
    let mut sources = Vec::new();
    let mut given = std::collections::BTreeSet::new();
    for dir in from {
        // 同一个目录给了几次（或者换了写法）只算一次。
        let real = std::fs::canonicalize(dir).map_err(|e| format!("{}：{e}", dir.display()))?;
        if !given.insert(real) {
            continue;
        }
        // 只读地打开：恢复不能改动里面的任何东西，只读挂载的盘也要能读。
        let store = LocalStore::read_only(dir).map_err(|e| format!("{}：{e}", dir.display()))?;
        if store.in_use() {
            println!(
                "注意：{} 正被运行中的 filestore 使用。如果就是这个文件系统的 serve 或 mount，它可能还拿着完整的元数据库",
                dir.display()
            );
        }
        sources.push(Source {
            label: dir.display().to_string(),
            store: Arc::new(store),
        });
    }
    let now = SystemClock.now().0;
    if list {
        let (by_fs, problems) = snapshot::scan(&sources);
        for (label, why) in &problems {
            println!("{label}：读不出：{why}");
        }
        if by_fs.is_empty() {
            println!("没有找到元数据库快照");
        }
        for (id, found) in by_fs {
            println!("文件系统 {id}：{} 份快照（新的在前）", found.len());
            for f in &found {
                println!(
                    "  第 {} 份，取于 {}，{} 字节，在 {}\n    {}",
                    f.name.seq,
                    taken(now, f.name.at_ms),
                    f.name.size,
                    f.sources.join("、"),
                    f.name.format()
                );
            }
            let later = snapshot::later_than(&found, &found[0].name);
            if let Some(newest) = later.first() {
                println!(
                    "  注意：有 {} 份序号没有第 {} 份大、时间却比它晚（其中最新的是第 {} 份，{}），像是两段历史：以前从旧的快照或备份恢复过，之后又取了新的（也可能只是时钟走错过）。恢复时要用 --snapshot 指定用哪一份",
                    later.len(),
                    found[0].name.seq,
                    newest.name.seq,
                    newest.name.format()
                );
            }
        }
        println!(
            "恢复时用最新的（序号最大的）、核对通过的一份；要用别的，或者像是有两段历史时，加 --snapshot 名字"
        );
        return Ok(());
    }
    let target = db.as_ref().ok_or("请用 --db 指定要恢复成的元数据库路径")?;
    if target.exists() {
        return Err(format!(
            "{} 已存在，不覆盖：恢复只写成一个新的元数据库，请用 --db 给一个还不存在的路径",
            target.display()
        ));
    }
    let _lock = lock_for_recovery(target, None)?;
    let got = crate::key_cmd::with_master(master_key_file, |unlock| {
        snapshot::recover(&sources, fs, pick, target, unlock)
    })?;
    for (name, label, why) in &got.skipped {
        println!("跳过 {label} 上的 {name}：{why}");
    }
    println!(
        "已从 {} 上的第 {} 份快照（取于 {}）恢复到 {}",
        got.source,
        got.name.seq,
        taken(now, got.name.at_ms),
        target.display()
    );
    // 说明恢复出的元数据库里记着哪些存储位置，给出的目录各是其中的哪一个。
    let meta = Meta::open(target).map_err(|e| e.to_string())?;
    let records = locations::list(&meta).map_err(|e| e.to_string())?;
    println!("恢复出的元数据库里记着 {} 个存储位置：", records.len());
    for r in &records {
        let given = sources.iter().find(|s| {
            s.store
                .identity()
                .ok()
                .flatten()
                .is_some_and(|id| id == r.id)
        });
        let path = r.config.get("path").unwrap_or("");
        let same = |given: &str| {
            let canon = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
            canon(path) == canon(given)
        };
        // 别的驱动的配置不是本机的路径，也不用挂载到哪里。
        let local = r.driver == "local-dir";
        let note = match given {
            _ if !local => format!(
                "{}用驱动 {}，这台机器上要装着、启用了它才能接入",
                given.map_or("没有给出，".to_string(), |s| format!(
                    "给出的 {} 是从它里面复制出来的，",
                    s.label
                )),
                r.driver
            ),
            Some(s) if same(&s.label) => {
                format!("就是给出的 {}", s.label)
            }
            Some(s) => format!(
                "就是给出的 {}，但记录里的路径是 {path}：要按记录里的路径接入（挂载到那里或建一个链接）",
                s.label
            ),
            None => format!("没有给出，记录里的路径是 {path}"),
        };
        println!("  {}：{note}", r.name);
    }
    let absent: Vec<&str> = records
        .iter()
        .filter(|r| {
            !sources
                .iter()
                .any(|s| s.store.identity().ok().flatten() == Some(r.id))
        })
        .map(|r| r.name.as_str())
        .collect();
    if !absent.is_empty() {
        println!(
            "注意：没有给出 {}，那里可能有更新的快照，这一份不一定是最新的。能接上的话，先挪开刚恢复出的 {}，把它们也用 --from 给出，重新恢复",
            absent.join("、"),
            target.display()
        );
    }
    for s in &sources {
        match s.store.identity().ok().flatten() {
            Some(id) if records.iter().any(|r| r.id == id) => {}
            Some(_) => println!(
                "注意：{} 不在恢复出的元数据库里：可能是快照之后才添加的，可能已经被移除，也可能属于别的文件系统。如果是快照之后才添加的，请留着它、不要清空：现在还不能把它认回来（重新添加会因为它的身份标记被拒绝），之后放到那里的数据读不出来",
                s.label
            ),
            None => println!("注意：{} 没有身份标记，不是存储位置", s.label),
        }
    }
    println!(
        "快照之后的变化已经丢失：之后写入的数据没有记录；之后删除的文件又出现了，但内容可能已经回收、读不出来；之后被整理过的部分（反复小块改写的文件），内容没变也可能读不出来，因为快照记着的旧 object 已经回收"
    );
    println!("{}", next_steps(target));
    Ok(())
}

/// 恢复成功之后接着做什么。
fn next_steps(target: &std::path::Path) -> String {
    format!(
        "接下来：接上所有的存储位置，启动 serve 或 mount，它会自己做一次完整性检查（也可以运行 filestore --db {} maintain check），认回后来搬过家的副本，找出读不出来的数据。检查查过全部存储位置之前不删除任何 object 文件、不移除任何副本（恢复保护）",
        target.display()
    )
}

/// 恢复保护的说明；没有保护时是 `None`。
pub(crate) fn hold_text(meta: &Meta) -> Result<Option<String>, Failure> {
    let Some(h) = filestore_core::recovery::hold(meta).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let records = locations::list(meta).map_err(|e| e.to_string())?;
    Ok(Some(h.describe(&records)))
}

/// 多久以前，给人看的说法。
pub(crate) fn ago(now_ms: u64, at_ms: u64) -> String {
    let s = now_ms.saturating_sub(at_ms) / 1000;
    match s {
        0..60 => format!("{s} 秒前"),
        60..3600 => format!("{} 分钟前", s / 60),
        3600..86400 => format!("{} 小时前", s / 3600),
        _ => format!("{} 天前", s / 86400),
    }
}

/// 一段时长，给人看的说法。
fn length(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..60 => format!("{s} 秒"),
        60..3600 => format!("{} 分钟", s / 60),
        3600..86400 => format!("{} 小时", s / 3600),
        _ => format!("{} 天", s / 86400),
    }
}

/// `maintain tasks` 的输出。`tasks` 是常驻进程里的登记处；没有常驻进程时是 `None`，只说明这一点
/// 并给出记在元数据库里的上次检查。
/// 任务的进度按什么计。
fn unit(k: filestore_core::tasks::Kind) -> &'static str {
    use filestore_core::tasks::Kind;
    match k {
        Kind::Reconcile => "个 object",
        Kind::Reclaim => "项到期的待删除",
        Kind::Evict => "份过期的缓存副本",
        Kind::Check => "份副本",
        Kind::ResumeRepair => "份暂缓修复的副本",
        Kind::Recheck | Kind::PeriodicCheck => "份副本",
        Kind::Compact => "个 tile",
        Kind::ApplyRules => "个文件",
        Kind::DropWaiting => "个 object",
        Kind::Snapshot => "个存储位置",
        Kind::SpeedTest => "步",
        Kind::Rewrite => "份副本",
    }
}

/// `maintain tasks` 列出几条最近结束的任务。
const FINISHED_SHOWN: usize = 20;

pub(crate) fn print_tasks(
    tasks: Option<&filestore_core::tasks::Tasks>,
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    use filestore_core::tasks::{Kind, Origin};
    let w = |out: &mut dyn std::io::Write, line: String| {
        writeln!(out, "{line}").map_err(|e| e.to_string())
    };
    let now = SystemClock.now().0;
    let name = |k: Kind, o: Origin, target: &Option<String>| match target {
        Some(t) => format!("{} {t}", k.label(o)),
        None => k.label(o).to_string(),
    };
    let who = |o: Origin| match o {
        Origin::Manual => "手动开始",
        Origin::Auto => "常驻进程发起",
    };
    // 最近结束的任务：只列最近的几条，全部的在网页的任务页里。
    let print_finished = |out: &mut dyn std::io::Write,
                          finished: &[filestore_core::tasks::Finished]|
     -> Result<(), Failure> {
        if finished.is_empty() {
            return Ok(());
        }
        w(out, "最近结束的（新的在前）：".into())?;
        for f in finished.iter().rev().take(FINISHED_SHOWN) {
            w(
                out,
                format!(
                    "  [{}] {}（{}，{}结束）：{}{}",
                    f.id,
                    name(f.kind, f.origin, &f.target),
                    who(f.origin),
                    ago(now, f.finished_at_ms),
                    if f.ok || f.interrupted {
                        ""
                    } else {
                        "失败："
                    },
                    f.message
                ),
            )?;
        }
        if finished.len() > FINISHED_SHOWN {
            w(
                out,
                format!(
                    "  更早的 {} 条没有列出（网页的任务页里有）。",
                    finished.len() - FINISHED_SHOWN
                ),
            )?;
        }
        Ok(())
    };
    match tasks {
        None => {
            w(
                out,
                "没有运行中的 serve 或 mount：后台任务只在它们运行时进行。".into(),
            )?;
            let finished =
                filestore_core::tasks::Tasks::recorded(meta).map_err(|e| e.to_string())?;
            print_finished(out, &finished)?;
        }
        Some(tasks) => {
            let running = tasks.running();
            if running.is_empty() {
                w(out, "没有进行中的后台任务。".into())?;
            } else {
                w(out, "进行中：".into())?;
                for t in &running {
                    let progress = if t.total() > 0 {
                        format!("已处理 {} / {} {}", t.done(), t.total(), unit(t.kind))
                    } else {
                        "刚开始".into()
                    };
                    w(
                        out,
                        format!(
                            "  [{}] {}（{}，{}开始）：{progress}{}",
                            t.id,
                            name(t.kind, t.origin, &t.target),
                            who(t.origin),
                            ago(now, t.started_at_ms),
                            if t.cancelling() {
                                "，正在取消"
                            } else if t.paused() && t.pause_reached() {
                                "，已暂停（停在两份之间）"
                            } else if t.paused() {
                                "，正在暂停（手上这一份做完就停）"
                            } else {
                                ""
                            }
                        ),
                    )?;
                }
            }
            let queued = tasks.queued();
            if !queued.is_empty() {
                w(out, "排着的（先交来的在前）：".into())?;
                for q in &queued {
                    w(
                        out,
                        format!(
                            "  [{}] {}（{}，{}交来）：等同组的任务结束",
                            q.id,
                            name(q.kind, q.origin, &q.target),
                            who(q.origin),
                            ago(now, q.queued_at_ms)
                        ),
                    )?;
                }
            }
            let scheduled = tasks.schedules();
            if !scheduled.is_empty() {
                w(out, "定期：".into())?;
                for s in scheduled {
                    let next = if running.iter().any(|t| t.kind == s.kind) {
                        "正在做".to_string()
                    } else if s.next_at_ms > now {
                        format!("下次约 {}后", length(s.next_at_ms - now))
                    } else if s.kind == Kind::PeriodicCheck {
                        // 到期之后要等常驻进程下一次查看，被同组的任务挡着，不只是同种。
                        "已经到期：常驻进程每分钟看一次，看到就开始（同组的检查类任务在进行时等它结束）"
                            .into()
                    } else {
                        "等同种任务结束后就做".into()
                    };
                    let every = if s.kind == Kind::PeriodicCheck {
                        // 各存储位置可以另设周期；两轮之间至少隔一天。
                        format!(
                            "按各存储位置的周期（文件系统级的是{}），到期的副本一轮查完",
                            filestore_core::periodic::CheckEvery::from_api_ms(s.every_ms)
                                .describe()
                        )
                    } else {
                        format!("每 {}一次", length(s.every_ms))
                    };
                    w(
                        out,
                        format!("  {}：{every}，{next}", name(s.kind, Origin::Auto, &None)),
                    )?;
                }
            }
            print_finished(out, &tasks.finished())?;
        }
    }
    let names: std::collections::HashMap<_, _> = locations::list(meta)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|l| (l.id, l.name))
        .collect();
    if let Some(h) = hold_text(meta)? {
        w(out, format!("恢复保护：{h}"))?;
    }
    match layer.last_check().map_err(|e| e.to_string())? {
        None => w(out, "上次检查：还没有做完过一次检查。".into())?,
        Some(c) => {
            let mut line = format!(
                "上次检查（{}）：无误 {}，损坏 {}，丢失 {}，接入不上 {}（按副本计）；数据已丢失的 object {}",
                ago(now, c.at_ms),
                c.good,
                c.corrupt,
                c.missing,
                c.unreachable,
                c.lost
            );
            if c.repaired > 0 {
                line.push_str(&format!("；隔离了 {} 份", c.repaired));
            }
            if !c.unreachable_at.is_empty() {
                let at: Vec<&str> = c
                    .unreachable_at
                    .iter()
                    .map(|l| names.get(l).map_or("已移除的存储位置", |n| n.as_str()))
                    .collect();
                line.push_str(&format!("；接入不上的存储位置：{}", at.join("、")));
            }
            w(out, line)?;
        }
    }
    for p in layer.repair_pauses().map_err(|e| e.to_string())? {
        let name = names
            .get(&p.location)
            .map_or("已移除的存储位置", |n| n.as_str());
        w(
            out,
            format!(
                "暂停了自动修复：{name}（{}发现 {} 份副本丢失、{} 份损坏，没有隔离）。\
                 修好路径或挂载后重新检查；确认真的丢了，用 maintain resume-repair {name} 照常修复",
                ago(now, p.found_at),
                p.missing,
                p.corrupt
            ),
        )?;
    }
    Ok(())
}

/// 概况：存储位置、策略、数据量，以及还有什么要处理。`daemon` 见 [`write_locations`]。
/// 元数据库别的用户读得到时的提醒。
pub(crate) fn exposed_text(meta: &Meta) -> Option<String> {
    let path = meta.path().filter(|_| meta.readable_by_others())?;
    let p = path.display();
    Some(format!(
        "这台机器上别的用户能读元数据库 {p}，里面有全部文件名和目录。只让自己读：chmod 600 {p}*，或者对它所在的目录 chmod 700"
    ))
}

pub(crate) fn maintain_status(
    out: &mut dyn std::io::Write,
    meta: &Meta,
    layer: &filestore_core::data::DataLayer,
    live: &locations::LiveLocations,
    daemon: bool,
) -> Result<(), Failure> {
    writeln!(out, "存储位置：").map_err(|e| e.to_string())?;
    write_locations(out, meta, live, daemon)?;
    let survey = layer.survey().map_err(|e| e.to_string())?;
    let (total, free) = layer.capacity();
    writeln!(
        out,
        "\n策略：{}",
        policy_store::describe(meta, &locations::names(meta).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        out,
        "数据：{} 个 object，{} 字节，存下 {} 字节（压缩之后，一份副本）；可用空间 {free} / {total} 字节\
         （只算能接收新数据的存储位置，扣掉保留空间，同一个文件系统只算一次）",
        survey.objects.0, survey.objects.1, survey.stored_bytes
    )
    .map_err(|e| e.to_string())?;
    if let Some(w) = exposed_text(meta) {
        writeln!(out, "注意：{w}").map_err(|e| e.to_string())?;
    }
    // 备用存储位置上的副本只说明，不算待处理：预期位置补上之后自己会淘汰。
    let (fallback, fallback_bytes) = survey.fallback;
    if fallback > 0 {
        writeln!(
            out,
            "{fallback} 个 object（{fallback_bytes} 字节）有副本临时放在备用存储位置上：\
             预期位置补上之后淘汰"
        )
        .map_err(|e| e.to_string())?;
    }
    let mut todo: Vec<String> = Vec::new();
    todo.extend(hold_text(meta)?);
    for text in meta
        .with(|c| policy_store::naming_removed(c))
        .map_err(|e| e.to_string())?
    {
        todo.push(format!(
            "{text}：用 fs requirement set 或 fs policy 去掉或换掉。预期位置里点名它的条目，剩下的凑得满份数的照常算达成，凑不满的、要求每个各一份的算未达成"
        ));
    }
    for l in live.waiting() {
        todo.push(match (daemon, &l.reason) {
            (true, _) => l.describe(),
            // 一次性的命令每次启动都各接入一次，不用上线。
            (false, Some(r)) => format!(
                "存储位置 {} 没有接入（{r}）：接回或修好之后，下一条命令或 serve 启动时会再接入",
                l.name
            ),
            (false, None) => format!("存储位置 {} 没有接入", l.name),
        });
    }
    let undecodable = filestore_core::data::undecodable_count(meta).map_err(|e| e.to_string())?;
    if undecodable > 0 {
        todo.push(format!(
            "{undecodable} 个 object 的副本完好，但解不开，读不出来：运行 maintain check 看是哪些和原因。\
             先用 metadata verify 看元数据库是否完好；是更新的版本写的就换用那个版本，不然只能从备份找回"
        ));
    }
    for s in &survey.short {
        // 按配置（都在线、可写）也凑不满时，调和补不齐：要先改设置或者添加存储位置。
        let how = if s.unfillable {
            let selectors = s.policy.expected_placement.iter().map(|c| &c.selector);
            let hint = policy_store::pending_hint(selectors, &live.locations());
            let how = if hint.is_empty() {
                "先改预期位置（fs policy、fs binding、fs requirement set），或者添加符合条件的存储位置、取消排空"
            } else {
                &hint
            };
            format!("按现在的存储位置，预期位置凑不满，maintain reconcile 补不齐：{how}")
        } else {
            "运行 maintain reconcile（存储位置都在线时才补得了）".to_string()
        };
        todo.push(format!("{} 个 object 的副本不足：{how}", s.object_count));
    }
    if survey.cache_only.0 > 0 {
        todo.push(format!(
            "{} 个 object 只有缓存副本，还没有持久副本：运行 maintain reconcile",
            survey.cache_only.0
        ));
    }
    let protected = survey.protected_cache.0;
    if protected > 0 {
        todo.push(format!(
                    "{protected} 个 object 靠缓存副本才达到保底份数（只有缓存副本的也算在内）：持久副本补够之前，这些缓存副本过期也不会淘汰"
                ));
    }
    let held = layer.recovery_hold().map_err(|e| e.to_string())?.is_some();
    for p in pending_lines(layer, meta, None)? {
        // 离线的那一行里已经说了等它上线；恢复保护期间什么都不删。
        let what = match (held, p.offline) {
            (true, _) => "：恢复保护解除之后才删",
            (_, true) => "",
            _ => {
                "：到期后运行 maintain reclaim，或让 serve 自动回收；不想等用 maintain reclaim --now"
            }
        };
        todo.push(format!("{}{what}", p.text));
    }
    let quarantined: usize = survey.locations.values().map(|o| o.quarantined_count).sum();
    if quarantined > 0 {
        todo.push(format!(
                    "{quarantined} 份副本被隔离（不算副本，记录和文件留着）：maintain quarantine list 查看，确认没用了用 maintain quarantine delete 删除"
                ));
    }
    let waits = layer.waits().map_err(|e| e.to_string())?;
    if !waits.at.is_empty() {
        let name = location_names(meta)?;
        for (loc, w) in &waits.at {
            todo.push(format!(
                "{} 份副本（到期的缓存副本、多余的副本）等 {} 上线、确认别的副本完好之后才删：接上它就会自动处理，用 maintain waiting 查看",
                w.cache.0 + w.surplus.0,
                name(loc)
            ));
        }
        for (loc, (a, needs)) in &waits.short {
            let needs: Vec<String> = needs.iter().map(&name).collect();
            todo.push(format!(
                "{} 触到了保留空间，那里有 {} 份副本（{}）可以删，要先等 {} 上线，现在腾不出来",
                name(loc),
                a.0,
                filestore_core::reserve::size_text(a.1),
                needs.join("、")
            ));
        }
    }
    let unread = layer.unconfirmed().map_err(|e| e.to_string())?;
    if unread != Default::default() {
        todo.push(unread_text(&unread, &location_names(meta)?));
    }
    let pauses = layer.repair_pauses().map_err(|e| e.to_string())?;
    if !pauses.is_empty() {
        let names: std::collections::HashMap<_, _> = locations::list(meta)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|l| (l.id, l.name))
            .collect();
        for p in pauses {
            let name = names.get(&p.location).map_or("已移除的存储位置", |n| n);
            todo.push(format!(
                        "{name} 暂停了自动修复，它上面 {} 份丢失、{} 份损坏的副本没有隔离：修好路径或挂载之后运行 maintain check 重新检查；确认真的丢了，用 maintain resume-repair {name} 照常修复",
                        p.missing, p.corrupt
                    ));
        }
    }
    if todo.is_empty() {
        writeln!(out, "没有待处理的事。").map_err(|e| e.to_string())?;
    } else {
        writeln!(out, "待处理：").map_err(|e| e.to_string())?;
        for t in todo {
            writeln!(out, "  - {t}").map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub(crate) fn maintain(db: &Option<PathBuf>, cmd: MaintainCommand) -> Result<(), Failure> {
    match cmd {
        MaintainCommand::Tasks => {
            // 有常驻进程时已经转给它了，到这里说明没有。
            let o = open_all(db, Need::Nothing)?;
            print_tasks(None, &o.layer, &o.meta, &mut std::io::stdout().lock())?;
        }
        MaintainCommand::Status => {
            let o = open_all(db, Need::Report)?;
            maintain_status(
                &mut std::io::stdout().lock(),
                &o.meta,
                &o.layer,
                &o.live,
                false,
            )?;
        }
        MaintainCommand::Reclaim {
            now,
            location,
            yes,
            until,
            ..
        } => {
            let need = if now && !yes {
                Need::Report
            } else {
                Need::Data
            };
            let o = open_all(db, need)?;
            let mut out = std::io::stdout().lock();
            let confirmed = yes.then_some(until);
            if now && !end_grace(&o.layer, &o.meta, location.as_deref(), confirmed, &mut out)? {
                return Ok(());
            }
            drop(out);
            let r = o
                .layer
                .reclaim_with(&mut |_, _| true)
                .map_err(|e| e.to_string())?;
            println!("{}", reclaim_line(r));
        }
        MaintainCommand::Check { .. } => {
            let o = open_all(db, Need::Data)?;
            let r = o.layer.check().map_err(|e| e.to_string())?;
            let mut out = std::io::stdout().lock();
            write_check_report(&mut out, &o.layer, &o.meta, &r)?;
            // 修复改动了副本表：马上调和，补齐被隔离的、移除恢复之后多出来的。
            if r.changed_replicas() {
                reconcile_and_repair(&o.layer, &o.meta, "调和：", &mut out)?;
            }
            failed_check(&r)?;
        }
        MaintainCommand::Waiting => {
            let o = open_all(db, Need::Report)?;
            print_waiting(&o.layer, &o.meta, &mut std::io::stdout().lock())?;
        }
        MaintainCommand::DropWaiting {
            location,
            surplus,
            no_cache,
            confirm,
        } => {
            let need = if confirm.is_some() {
                Need::Data
            } else {
                Need::Report
            };
            let o = open_all(db, need)?;
            let mut out = std::io::stdout().lock();
            let out: &mut dyn std::io::Write = &mut out;
            let what = drop_waiting_of(
                &o.layer, &o.meta, &location, !no_cache, surplus, confirm, out,
            )?;
            if let Some(what) = what {
                let r = o
                    .layer
                    .drop_waiting_with(&what, &mut |_, _| true)
                    .map_err(|e| e.to_string())?;
                writeln!(out, "{}", r.message()).map_err(|e| e.to_string())?;
            }
        }
        MaintainCommand::Quarantine(c) => {
            // 补齐了没有要按接入的存储位置现算，所以和别的维护命令一样要接入存储位置。
            let o = open_all(db, Need::Data)?;
            quarantine(&o.layer, &o.meta, c, &mut std::io::stdout().lock())?;
        }
        MaintainCommand::LiftRecoveryHold { yes } => {
            let meta = open_meta(db, true)?;
            let h = filestore_core::recovery::hold(&meta).map_err(|e| e.to_string())?;
            if let (Some(h), false) = (&h, yes)
                && h.checked.is_some()
            {
                return Err(format!(
                    "{}。解除之后照常回收和移除多余的副本：如果有数据只在没查全的存储位置上（快照或备份之后搬过去的），元数据库不知道它在那里，别处记着的旧副本可能被当成多余的移除。确认要解除就加上 --yes",
                    hold_text(&meta)?.unwrap_or_default()
                ));
            }
            filestore_core::recovery::lift(&meta).map_err(|e| e.to_string())?;
            println!("恢复保护已解除：照常回收和移除多余的副本");
        }
        MaintainCommand::ResumeRepair { location } => {
            let o = open_all(db, Need::Data)?;
            let id = paused_location(&o.layer, &o.meta, &location)?;
            let r = o
                .layer
                .resume_repair_with(id, &mut |_, _| true)
                .map_err(|e| e.to_string())?;
            println!(
                "照常修复 {location}：处理 {} 份暂缓修复的副本，隔离 {}，又通过核对 {}，没有另一份好副本 {}，接入不上 {}",
                r.checked, r.repaired, r.fine, r.unrepairable, r.unreachable
            );
            if r.unreachable > 0 {
                println!(
                    "接入不上的副本仍然暂缓修复，{location} 仍然暂停自动修复：等它能访问后再照常修复"
                );
            }
            if r.changed_replicas() {
                let mut out = std::io::stdout().lock();
                reconcile_and_repair(&o.layer, &o.meta, "调和：", &mut out)?;
            }
        }
        MaintainCommand::Compact { .. } => {
            let layer = open_layer(db, Need::Data)?;
            let r = layer
                .compact_all_with(&mut |_, _| true)
                .map_err(|e| e.to_string())?;
            println!("{}", filestore_core::tasks::Report::Compact(r).message());
        }
        MaintainCommand::Rewrite { .. } => {
            let layer = open_layer(db, Need::Data)?;
            let r = filestore_core::tasks::execute(
                &layer,
                filestore_core::tasks::Kind::Rewrite,
                &mut |_, _| true,
            )
            .map_err(|e| e.to_string())?;
            println!("{}", r.message());
        }
        MaintainCommand::Reconcile { .. } => {
            let o = open_all(db, Need::Data)?;
            let mut out = std::io::stdout().lock();
            reconcile_and_repair(&o.layer, &o.meta, "", &mut out)?;
        }
    }
    Ok(())
}

/// 名为 `name` 的存储位置，它要暂停着自动修复。
pub(crate) fn paused_location(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    name: &str,
) -> Result<filestore_core::storage::LocationId, Failure> {
    let id = locations::list(meta)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|l| l.name == name)
        .map(|l| l.id)
        .ok_or_else(|| format!("没有名为 {name} 的存储位置"))?;
    if !layer.repair_paused_at(id).map_err(|e| e.to_string())? {
        return Err(format!("{name} 没有暂停自动修复"));
    }
    Ok(id)
}

/// 检查发现有读不出来的数据时，命令失败。
fn failed_check(r: &filestore_core::data::CheckReport) -> Result<(), Failure> {
    if !r.lost.is_empty() {
        return Err(LOST.into());
    }
    if !r.unopened.is_empty() {
        return Err("有 object 现在读不出来".into());
    }
    if !r.undecodable.is_empty() {
        return Err("有 object 的内容解不开".into());
    }
    Ok(())
}

/// 检查发现有 object 没有好副本时命令的失败说明。
const LOST: &str = "有 object 的所有副本都已丢失";

/// 一个存储位置上等着删除的旧数据，写成一行。
struct PendingLine {
    text: String,
    /// 现在读不到，要等它上线才删。
    offline: bool,
    last_due_ms: u64,
}

/// 各存储位置上有多少文件等着删除、最早什么时候删，一个一行；`only`：只要这个存储位置的。
fn pending_lines(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    only: Option<filestore_core::storage::LocationId>,
) -> Result<Vec<PendingLine>, Failure> {
    use filestore_core::clock::{Clock, SystemClock};
    let name = location_names(meta)?;
    let now = SystemClock.now().0;
    let pending = layer.pending_deletes().map_err(|e| e.to_string())?;
    let absent = layer.absent_locations();
    let shown = pending
        .iter()
        .filter(|(l, _)| only.is_none_or(|o| o == **l));
    Ok(shown
        .map(|(l, p)| {
            let bytes = filestore_core::reserve::size_text(p.bytes);
            let size = match p.unsized_count {
                0 => format!("，共 {bytes}"),
                n if n < p.count => {
                    format!("，其中 {} 份共 {bytes}，别的大小没有记下", p.count - n)
                }
                _ => String::new(),
            };
            let offline = absent.contains(l);
            let when = match p.first_due_ms.saturating_sub(now).div_ceil(60_000) {
                _ if offline => "它现在离线，等它上线后删".to_string(),
                0 => "已经到期".to_string(),
                m => format!("最早约 {m} 分钟后到期"),
            };
            PendingLine {
                text: format!("{} 上 {} 份旧数据等待删除{size}，{when}", name(l), p.count),
                offline,
                last_due_ms: p.last_due_ms,
            }
        })
        .collect())
}

/// 不等宽限期（`maintain reclaim --now`）：说明有多少、有什么风险；`confirmed` 给了时（`--yes`）把它们
/// 改成已到期，里面是只改到期不晚于什么时候的（`--until`），没写就是这次列出的。返回接着要不要回收。
pub(crate) fn end_grace(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    location: Option<&str>,
    confirmed: Option<Option<u64>>,
    out: &mut dyn std::io::Write,
) -> Result<bool, Failure> {
    let gone = |e: std::io::Error| e.to_string();
    let only = match location {
        None => None,
        Some(name) => Some(
            locations::list(meta)
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|l| l.name == name)
                .map(|l| l.id)
                .ok_or(format!("没有名为 {name} 的存储位置"))?,
        ),
    };
    // 恢复保护期间不删：先说，不列出来问要不要删。
    if layer.recovery_hold().map_err(|e| e.to_string())?.is_some() {
        return Err(filestore_core::data::NOTHING_DELETED_WHILE_HELD.into());
    }
    let lines = pending_lines(layer, meta, only)?;
    if lines.is_empty() {
        writeln!(out, "没有等待删除的旧数据").map_err(gone)?;
        return Ok(false);
    }
    for l in &lines {
        writeln!(out, "{}", l.text).map_err(gone)?;
    }
    let Some(last) = lines
        .iter()
        .filter(|l| !l.offline)
        .map(|l| l.last_due_ms)
        .max()
    else {
        writeln!(out, "都在离线的存储位置上，现在删不了").map_err(gone)?;
        return Ok(false);
    };
    let Some(until) = confirmed else {
        writeln!(
            out,
            "旧数据到期前先留 {} 分钟（宽限期），让正在读它们的程序读完。现在就删，这些程序可能读到错误，再读一次就好；正在写入和复制的数据不受影响。\
             这次什么也没有删：确认要删上面这些就加上 --yes --until {last}（只写 --yes 的话，这之后才等着删的也一起删）",
            layer.gc_grace().as_secs().div_ceil(60)
        )
        .map_err(gone)?;
        return Ok(false);
    };
    layer
        .end_grace_now(only, Some(until.unwrap_or(last)))
        .map_err(|e| e.to_string())?;
    Ok(true)
}

fn reclaim_line(r: filestore_core::data::ReclaimReport) -> String {
    if r.held {
        filestore_core::tasks::Report::Reclaim(r).message()
    } else {
        format!("已回收 {} 个 object", r.removed)
    }
}

/// 没有常驻进程时调和一次。删副本前的核对读出了有问题的副本时，接着核对那些 object、隔离有问题的
/// 副本，再调和补齐：有常驻进程时这些由它的维护循环做。
fn reconcile_and_repair(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    prefix: &str,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    let r = layer.reconcile().map_err(|e| e.to_string())?;
    writeln!(out, "{prefix}{}", reconcile_line(&r)).map_err(|e| e.to_string())?;
    if !layer.has_suspects() {
        return Ok(());
    }
    writeln!(out, "删副本前核对时读到了有问题的副本，核对并修复：").map_err(|e| e.to_string())?;
    let r = layer
        .recheck_suspects_with(&mut |_, _| true)
        .map_err(|e| e.to_string())?;
    write_check_report(out, layer, meta, &r)?;
    if r.changed_replicas() {
        let r = layer.reconcile().map_err(|e| e.to_string())?;
        writeln!(out, "调和：{}", reconcile_line(&r)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 一次调和的结果的一句话。
fn reconcile_line(r: &filestore_core::data::ReconcileReport) -> String {
    format!(
        "检查 {} 个 object：复制 {}，移除多余 {}，未满足 {}，出错 {}{}",
        r.checked,
        r.copied,
        r.removed,
        r.unsatisfied,
        r.failed,
        r.protected_note()
    )
}

/// 一次检查的结果：数量、有问题的副本和丢失的 object、隔离和恢复了什么，以及暂停了自动修复的
/// 存储位置。直接执行和交给常驻进程执行的都这样写。
fn write_check_report(
    out: &mut dyn std::io::Write,
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    r: &filestore_core::data::CheckReport,
) -> Result<(), Failure> {
    let names: std::collections::HashMap<_, _> = locations::list(meta)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|l| (l.id, l.name))
        .collect();
    let mut lines = vec![format!(
        "核对 {} 份副本{}：丢失 {}，损坏 {}，无法核对 {}，数据已丢失的 object {}，已隔离 {}",
        r.checked,
        r.earlier_note(),
        r.missing.len(),
        r.corrupt.len(),
        r.unreachable,
        r.lost.len(),
        r.repaired
    )];
    for (o, l) in r.missing.iter().chain(r.corrupt.iter()) {
        lines.push(format!("  有问题的副本：object {o} 存储位置 {l}"));
    }
    for o in &r.lost {
        lines.push(format!("  已丢失：object {o}"));
    }
    if !r.unopened.is_empty() {
        lines.push(format!(
            "{} 个 object 现在读不出来，不判为丢失：没有好副本，坏了的那份旁边还有一个文件说不准好不好：",
            r.unopened.len()
        ));
        for (o, why) in &r.unopened {
            lines.push(format!("  读不出来：object {o}：{why}"));
        }
    }
    if !r.undecodable.is_empty() {
        lines.push(format!(
            "{} 个 object 的副本完好，但解不开，读不出来（每份副本都一样，不是存储位置的问题，没有隔离）：",
            r.undecodable.len()
        ));
        for (o, why) in &r.undecodable {
            lines.push(format!("  解不开：object {o}：{why}"));
        }
    }
    if !r.unsure.is_empty() {
        lines.push(format!(
            "{} 个 object 现在没有找到好副本，可能在没查到的存储位置上，不判为丢失",
            r.unsure.len()
        ));
    }
    match &r.hold {
        Some(filestore_core::data::HoldOutcome::Lifted) => {
            lines.push("恢复之后的检查查过了全部存储位置：恢复保护解除".into());
        }
        Some(filestore_core::data::HoldOutcome::Waiting(_)) => lines.extend(hold_text(meta)?),
        None => {}
    }
    if r.repaired > 0 {
        lines.push(
            "已隔离的副本不再算数，接着调和从好的副本补一份；用 maintain quarantine list 查看，确认后用 maintain quarantine delete 删除".into(),
        );
    }
    if r.restored > 0 {
        lines.push(format!(
            "{} 份被隔离的副本又通过了核对，已恢复成算数的副本；多出来的副本由调和移除",
            r.restored
        ));
    }
    if !r.refound.is_empty() {
        lines.push(format!(
            "在别的存储位置上找回了 {} 份没有记录的副本，核对通过，已记成副本",
            r.refound.len()
        ));
    }
    for p in layer.repair_pauses().map_err(|e| e.to_string())? {
        let name = names.get(&p.location).map_or("已移除的存储位置", |n| n);
        lines.push(format!(
            "{name} 一次丢失了大量副本，已暂停对它的自动修复：它上面 {} 份丢失、{} 份损坏的副本没有隔离，\
             这些 object 也不因为那里丢失而判为丢失。多半是路径或挂载出了问题：修好之后重新检查；\
             确认真的丢了，用 maintain resume-repair {name} 照常修复",
            p.missing, p.corrupt
        ));
    }
    for l in lines {
        writeln!(out, "{l}").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 常驻进程收到转来的 `maintain check|reconcile|reclaim`：作为手动开始的后台任务交给登记处
/// （同组的任务在进行时排在后面），结果同样记进后台事件。`no_wait` 时说明交出去了就返回；
/// 否则等它做完，最多每两秒写一行进度，做完写出结果。命令行那一侧不再等（连接断了）时这边
/// 也不再等，任务照常做完。任务失败、被取消或被中断，或者检查发现有 object 没有好副本时，
/// 命令失败。
pub(crate) fn run_in_daemon(
    tasks: &filestore_core::tasks::Tasks,
    layer: &Arc<filestore_core::data::DataLayer>,
    meta: &Meta,
    events: &Arc<filestore_core::events::Events>,
    kind: filestore_core::tasks::Kind,
    no_wait: bool,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    submit_and_wait(
        tasks,
        layer,
        meta,
        events,
        kind,
        None,
        no_wait,
        out,
        move |layer, progress| filestore_core::tasks::execute(layer, kind, progress),
    )
}

/// 同 [`run_in_daemon`]，做的事由 `work` 给出；`target` 是它针对什么。
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_and_wait(
    tasks: &filestore_core::tasks::Tasks,
    layer: &Arc<filestore_core::data::DataLayer>,
    meta: &Meta,
    events: &Arc<filestore_core::events::Events>,
    kind: filestore_core::tasks::Kind,
    target: Option<String>,
    no_wait: bool,
    out: &mut dyn std::io::Write,
    work: impl FnOnce(
        &filestore_core::data::DataLayer,
        &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<filestore_core::tasks::Report, filestore_core::data::DataError>
    + Send
    + 'static,
) -> Result<(), Failure> {
    use filestore_core::tasks::{Origin, Report};
    let label = kind.label(Origin::Manual);
    let report: Arc<std::sync::Mutex<Option<Report>>> = Default::default();
    let s = {
        let (layer, events, report) = (layer.clone(), events.clone(), report.clone());
        tasks.submit(
            kind,
            Origin::Manual,
            target,
            Box::new(move |task| {
                let result = work(&layer, &mut |done, total| task.progress(done, total));
                events.push(match &result {
                    Ok(r) => r.message(),
                    Err(e) => format!("{label}失败：{e}"),
                });
                if let Ok(r) = &result {
                    *report.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.clone());
                }
                result
            }),
        )
    };
    let Some(finished) = follow(tasks, s, kind, no_wait, out)? else {
        return Ok(());
    };
    let gone = |e: std::io::Error| e.to_string();
    // 并进了别人交的那一次时，拿不到详细的结果，只有一句话；失败与否看那个任务的记录。
    let report = report.lock().unwrap_or_else(|e| e.into_inner()).take();
    match report {
        Some(Report::Check(r)) => {
            write_check_report(out, layer, meta, &r)?;
            failed_check(&r)?;
        }
        Some(Report::Reconcile(r)) => writeln!(out, "{}", reconcile_line(&r)).map_err(gone)?,
        Some(Report::Reclaim(r)) => writeln!(out, "{}", reclaim_line(r)).map_err(gone)?,
        _ => {
            writeln!(out, "{}", finished.message).map_err(gone)?;
            if finished.lost > 0 {
                return Err(LOST.into());
            }
        }
    }
    Ok(())
}

/// 说明交给登记处的任务开始了没有，等它做完、显示进度；`no_wait` 时不等，返回 `None`。没做成的
/// 是错误。
pub(crate) fn follow(
    tasks: &filestore_core::tasks::Tasks,
    s: filestore_core::tasks::Submitted,
    kind: filestore_core::tasks::Kind,
    no_wait: bool,
    out: &mut dyn std::io::Write,
) -> Result<Option<filestore_core::tasks::Finished>, Failure> {
    use filestore_core::tasks::{Origin, Status};
    let label = kind.label(Origin::Manual);
    let state = if s.merged {
        "已经有一次一样的排着，并进那一次"
    } else if s.queued {
        "排在同组的任务后面，等它结束后开始"
    } else {
        "已经开始"
    };
    // 写不出去：命令行那一侧不等了（比如按了 Ctrl-C）。任务照常做完。
    let gone = |e: std::io::Error| e.to_string();
    if no_wait {
        writeln!(
            out,
            "{label}已交给常驻进程（任务 {}），{state}。进度和结果用 maintain tasks 或网页的任务页查看",
            s.id
        )
        .map_err(gone)?;
        return Ok(None);
    }
    writeln!(
        out,
        "{label}（任务 {}）{state}。按 Ctrl-C 只是不再等，任务在常驻进程里照常做完",
        s.id
    )
    .map_err(gone)?;
    out.flush().map_err(gone)?;
    let mut last = String::new();
    let mut queued_said = s.queued;
    let finished = loop {
        let line = match tasks.wait(s.id, std::time::Duration::from_secs(2)) {
            Status::Finished(f) => break f,
            Status::Unknown => return Err("任务的记录已经不在了".into()),
            Status::Queued(_) if queued_said => continue,
            Status::Queued(_) => {
                queued_said = true;
                "排队：等同组的任务结束".to_string()
            }
            Status::Running(t) if t.total() > 0 => format!(
                "已处理 {} / {} {}（{}%）",
                t.done(),
                t.total(),
                unit(kind),
                t.done() * 100 / t.total()
            ),
            Status::Running(_) => "进行中".to_string(),
        };
        if line != last {
            writeln!(out, "  {line}").map_err(gone)?;
            out.flush().map_err(gone)?;
            last = line;
        }
    };
    if finished.interrupted || !finished.ok || finished.cancelled {
        return Err(if finished.ok {
            format!("{label}：{}", finished.message)
        } else {
            format!("{label}失败：{}", finished.message)
        });
    }
    Ok(Some(finished))
}

/// 别的副本读不出来、因而没有删的：多少，读不出来的在哪里，怎么办。
fn unread_text(
    u: &filestore_core::data::Unconfirmed,
    name: &impl Fn(&filestore_core::storage::LocationId) -> String,
) -> String {
    let mut out = format!(
        "{} 个 object 的其他副本读不出来，多余的、到期的副本和等着删的旧文件先留着",
        u.objects
    );
    if !u.at.is_empty() {
        let at: Vec<String> =
            u.at.iter()
                .map(|(l, n)| format!("{} 上 {n} 份", name(l)))
                .collect();
        out += &format!("（读不出来的：{}）", at.join("，"));
    }
    if !u.too_many.is_empty() {
        let at: Vec<String> = u.too_many.iter().map(name).collect();
        out += &format!("；{} 上读不出来的太多，暂时不再读那里来确认", at.join("、"));
    }
    out + "：读出错的过一小时会再试，丢了、坏了的过一天；看看那些盘是不是坏了，修好之后运行 maintain check \
           马上重新检查"
}

/// 等待确认的副本，按在等哪个存储位置；和别的副本读不出来、因而没有删的。
pub(crate) fn print_waiting(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    use filestore_core::reserve::size_text;
    let waits = layer.waits().map_err(|e| e.to_string())?;
    let mut lines = Vec::new();
    if waits.at.is_empty() {
        lines.push("没有等待确认的副本。".to_string());
    }
    let name = location_names(meta)?;
    let blobs: Vec<_> = waits.at.values().flat_map(|w| &w.listed).copied().collect();
    let files =
        filestore_core::naming::path::files_of_blobs(meta, &blobs).map_err(|e| e.to_string())?;
    for (loc, w) in &waits.at {
        let copies =
            |what: &str, a: (usize, u64)| format!("{what} {} 份（{}）", a.0, size_text(a.1));
        lines.push(format!(
            "等 {} 上线，确认它上面的副本完好之后删除：{}，{}",
            name(loc),
            copies("到期的缓存副本", w.cache),
            copies("多余的副本", w.surplus)
        ));
        let on: Vec<String> = w.on.iter().map(|(l, a)| copies(&name(l), *a)).collect();
        lines.push(format!("  现在在：{}", on.join("，")));
        if w.with_others.0 > 0 {
            let others: Vec<String> = w.others.iter().map(&name).collect();
            lines.push(format!(
                "  其中 {}，还要 {} 一起上线",
                copies("", w.with_others).trim_start(),
                others.join("、")
            ));
        }
        lines.push(format!("  涉及 {} 个文件", w.files));
        let mut paths: Vec<_> = w.listed.iter().filter_map(|b| files.get(b)).collect();
        paths.sort_by(|a, b| a.path.cmp(&b.path));
        lines.extend(paths.iter().map(|f| format!("    {}", f.path)));
        if w.files > paths.len() && !paths.is_empty() {
            lines.push(format!("    ……还有 {} 个", w.files - paths.len()));
        }
        if w.batch != Default::default() {
            // 默认只删到期的缓存副本：在等的都是多余的副本时，不加 --surplus 什么也删不了。
            let surplus = if w.batch.cache.0 == 0 {
                " --surplus"
            } else {
                ""
            };
            lines.push(format!(
                "  不想等：maintain drop-waiting {}{surplus}",
                name(loc)
            ));
        }
    }
    let unread = layer.unconfirmed().map_err(|e| e.to_string())?;
    if unread != Default::default() {
        lines.push(unread_text(&unread, &name));
    }
    for l in lines {
        writeln!(out, "{l}").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 存储位置的名字，移除了的也说得出。
fn location_names(
    meta: &Meta,
) -> Result<impl Fn(&filestore_core::storage::LocationId) -> String, Failure> {
    let names: std::collections::HashMap<_, _> = locations::list(meta)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|l| (l.id, l.name))
        .collect();
    Ok(move |id: &filestore_core::storage::LocationId| {
        names
            .get(id)
            .cloned()
            .unwrap_or_else(|| "已移除的存储位置".into())
    })
}

/// 不等 `location` 上线直接删：没有给确认码时说明会删掉什么，返回 `None`；给了的返回要做的事。
pub(crate) fn drop_waiting_of(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    location: &str,
    cache: bool,
    surplus: bool,
    confirm: Option<String>,
    out: &mut dyn std::io::Write,
) -> Result<Option<filestore_core::data::DropWaiting>, Failure> {
    use filestore_core::reserve::size_text;
    let id = locations::list(meta)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|l| l.name == location)
        .map(|l| l.id)
        .ok_or_else(|| format!("没有名为 {location} 的存储位置"))?;
    if let Some(code) = confirm {
        let confirm = filestore_core::digest::Digest::parse(&code)
            .ok_or("确认码要照抄不带 --confirm 时给出的")?;
        return Ok(Some(filestore_core::data::DropWaiting {
            location: id,
            cache,
            surplus,
            confirm,
        }));
    }
    let waits = layer.waits().map_err(|e| e.to_string())?;
    let batch = waits
        .at
        .get(&id)
        .map(|w| w.batch.clone())
        .unwrap_or_default();
    let mark = |on: bool| if on { "会删" } else { "不删" };
    let only = batch.only_there[match (cache, surplus) {
        (true, false) => 0,
        (false, _) => 1,
        (true, true) => 2,
    }];
    let picked = if cache { batch.cache.0 } else { 0 } + if surplus { batch.surplus.0 } else { 0 };
    let mut lines = vec![
        format!(
            "{}：到期的缓存副本 {} 份（{}）",
            mark(cache),
            batch.cache.0,
            size_text(batch.cache.1)
        ),
        format!(
            "{}：多余的副本 {} 份（{}）{}",
            mark(surplus),
            batch.surplus.0,
            size_text(batch.surplus.1),
            if surplus {
                ""
            } else {
                "，也要删就加上 --surplus"
            }
        ),
    ];
    if picked == 0 {
        lines.push(format!("没有只等 {location} 上线、可以这样删的副本"));
    } else {
        lines.push(format!(
            "删完后，{only} 个文件只剩 {location} 上的副本。它上面的副本不会先核对；在线的副本照样先读出来核对"
        ));
        lines.push(format!(
            "文件过了宽限期才真的删：到时候 {location} 还离线，也照删；那时别处已经没有副本的记录了（比如移除了 {location}），就不删，重新算作副本"
        ));
        lines.push(format!(
            "如果 {location} 已经坏了、找不回来，不要这样删，应当强制移除它：location remove {location} --force --dry-run 先看会丢失什么"
        ));
        let mut again = format!("maintain drop-waiting {location}");
        if surplus {
            again += " --surplus";
        }
        if !cache {
            again += " --no-cache";
        }
        lines.push(format!(
            "确认要删：{again} --confirm {}",
            batch.confirm(cache, surplus)
        ));
    }
    for l in lines {
        writeln!(out, "{l}").map_err(|e| e.to_string())?;
    }
    Ok(None)
}

/// 列出最多这么多份被隔离的副本；合计仍然是全部的。
const QUARANTINE_LIST_LIMIT: usize = 1000;

/// 从 `at` 到 `now`（都是毫秒）过了多久，说法和网页界面一样：“不到 1 分钟”“3 小时”“2 天”。
fn elapsed(at: u64, now: u64) -> String {
    let minutes = now.saturating_sub(at) / 60_000;
    match minutes {
        0 => "不到 1 分钟".into(),
        1..60 => format!("{minutes} 分钟"),
        60..1440 => format!("{} 小时", minutes / 60),
        _ => format!("{} 天", minutes / 1440),
    }
}

pub(crate) fn quarantine(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    cmd: QuarantineCommand,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    use filestore_core::data::{QuarantineReason, QuarantineSelection, Refill};
    use filestore_core::storage::ObjectId;
    let gone = |e: std::io::Error| e.to_string();
    let records = locations::list(meta).map_err(|e| e.to_string())?;
    let name_of = |id| {
        records
            .iter()
            .find(|r| r.id == id)
            .map_or_else(|| id.to_string(), |r| r.name.clone())
    };
    let id_of = |name: &str| {
        records
            .iter()
            .find(|r| r.name == name)
            .map(|r| r.id)
            .ok_or_else(|| format!("没有名为 {name} 的存储位置"))
    };
    match cmd {
        QuarantineCommand::List => {
            let list = layer
                .quarantined_replicas(QUARANTINE_LIST_LIMIT)
                .map_err(|e| e.to_string())?;
            let t = &list.totals;
            if t.count == 0 {
                writeln!(out, "没有被隔离的副本。").map_err(gone)?;
                return Ok(());
            }
            writeln!(out, "被隔离的副本 {} 份，文件占用 {} 字节；其中丢失的 {} 份没有文件，{} 份要删除后才能在原处补一份",
                t.count, t.bytes, t.missing_count, t.blocked_count).map_err(gone)?;
            for (id, at) in &t.by_location {
                writeln!(
                    out,
                    "  {}：{} 份，{} 字节",
                    name_of(*id),
                    at.count,
                    at.bytes
                )
                .map_err(gone)?;
            }
            let blobs: Vec<_> = list.copies.iter().filter_map(|q| q.blob).collect();
            let files = filestore_core::naming::path::files_of_blobs(meta, &blobs)
                .map_err(|e| e.to_string())?;
            for q in &list.copies {
                let file = match q.blob.and_then(|b| files.get(&b)) {
                    Some(f) if f.count > 1 => format!("{} 等 {} 个文件", f.path, f.count),
                    Some(f) => f.path.clone(),
                    None => "（没有文件指向它）".into(),
                };
                writeln!(
                    out,
                    "{} {}  {}  {}  {}  {}",
                    q.object,
                    name_of(q.location),
                    match q.reason {
                        QuarantineReason::Corrupt => format!("损坏 {} 字节", q.size),
                        QuarantineReason::Missing => "丢失".into(),
                    },
                    match q.refill {
                        Refill::Done => "已在别处补齐",
                        Refill::Waiting => "等待补齐",
                        Refill::Blocked => "删除后才能补",
                    },
                    file,
                    format_args!("{}前隔离", elapsed(q.at, SystemClock.now().0))
                )
                .map_err(gone)?;
            }
            if t.count > list.copies.len() {
                writeln!(out, "还有 {} 份没有列出。", t.count - list.copies.len()).map_err(gone)?;
            }
        }
        QuarantineCommand::Delete {
            object,
            location,
            all: _,
            on,
            yes,
        } => {
            let (which, what) = match (object, location) {
                (Some(object), Some(location)) => {
                    let id = ObjectId::parse(&object)
                        .ok_or_else(|| format!("认不出的 object id：{object}"))?;
                    let loc = id_of(&location)?;
                    let listed = layer
                        .quarantined_replicas(usize::MAX)
                        .map_err(|e| e.to_string())?;
                    if !listed
                        .copies
                        .iter()
                        .any(|q| q.object == id && q.location == loc)
                    {
                        return Err(format!("{location} 上没有 object {object} 被隔离的副本"));
                    }
                    (
                        QuarantineSelection::These(vec![(id, loc)]),
                        format!("{location} 上 object {object} 被隔离的副本"),
                    )
                }
                _ => {
                    let loc = on.as_deref().map(id_of).transpose()?;
                    let t = layer
                        .quarantined_replicas(0)
                        .map_err(|e| e.to_string())?
                        .totals;
                    let (count, bytes) = match loc {
                        Some(l) => t
                            .by_location
                            .get(&l)
                            .map_or((0, 0), |at| (at.count, at.bytes)),
                        None => (t.count, t.bytes),
                    };
                    if count == 0 {
                        writeln!(out, "没有被隔离的副本。").map_err(gone)?;
                        return Ok(());
                    }
                    (
                        QuarantineSelection::All {
                            location: loc,
                            until: t.latest_at,
                        },
                        format!(
                            "{}{count} 份被隔离的副本（文件占用 {bytes} 字节）",
                            on.map_or(String::new(), |n| format!("{n} 上的 "))
                        ),
                    )
                }
            };
            if !yes {
                return Err(format!(
                    "会删除 {what}。删除后损坏的副本的文件交给待删除，过了宽限期删掉，之后找不回来；丢失的副本只删记录，之后把文件放回原处也不会自动认回，只有调和往那里补这个 object 时会核对它，内容对就沿用。确认要删就加上 --yes"
                ));
            }
            let done = layer
                .delete_quarantined(&which)
                .map_err(|e| e.to_string())?;
            writeln!(
                out,
                "已删除 {} 份被隔离的副本：{} 个文件（{} 字节）交给待删除，{} 份只删了记录",
                done.count,
                done.files,
                done.bytes,
                done.count - done.files
            )
            .map_err(gone)?;
            if done.kept > 0 {
                writeln!(
                    out,
                    "{} 份没有删：它们的 object 已经没有别的好副本，这一份是最后的指望",
                    done.kept
                )
                .map_err(gone)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn file(db: &Option<PathBuf>, cmd: files::FileCommand) -> Result<(), Failure> {
    // 只有读写文件内容的命令才需要存储位置；ls、stat、mkdir、rm 等只动元数据。
    let need = if matches!(
        cmd,
        files::FileCommand::Put { .. }
            | files::FileCommand::Cat { .. }
            | files::FileCommand::Truncate { .. }
            | files::FileCommand::SpeedTest { .. }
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
    if let files::FileCommand::SpeedTest { dir, yes, .. } = &cmd {
        return crate::speed_cmd::dir_here(&fs, &o.live, dir, *yes);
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

#[cfg(test)]
mod tests {
    use super::elapsed;

    #[test]
    fn elapsed_time_reads_like_the_web_interface() {
        let min = 60_000;
        assert_eq!(elapsed(0, 59_999), "不到 1 分钟");
        assert_eq!(elapsed(0, 59 * min), "59 分钟");
        assert_eq!(elapsed(0, 60 * min), "1 小时");
        assert_eq!(elapsed(0, 1439 * min), "23 小时");
        assert_eq!(elapsed(0, 3 * 1440 * min), "3 天");
        // 时钟往回调过：不出负数。
        assert_eq!(elapsed(5 * min, 0), "不到 1 分钟");
    }
}
