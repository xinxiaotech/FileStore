//! 各条命令的执行：打开需要的部分，调用核心库，打印结果。

use std::path::PathBuf;
use std::sync::Arc;

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::placement::DesiredState;
use filestore_core::policy_store;
use filestore_core::storage::{Config, builtin_drivers};

use crate::cli::*;
use crate::client::{forward, running_daemon};
use crate::daemon::{DaemonLock, modifies_files};
use crate::open::*;
use crate::{blob, files, serve};

pub(crate) fn run(cli: Cli) -> Result<(), Failure> {
    if matches!(
        cli.command,
        Command::File(_)
            | Command::Blob(_)
            | Command::Mount { .. }
            | Command::Umount { .. }
            | Command::Mounts { .. }
            | Command::Maintain(MaintainCommand::Tasks)
    ) && let Some(db) = &cli.db
        && let Some(ep) = running_daemon(db)?
    {
        if let Command::Mount { web: Some(_), .. } = &cli.command {
            return Err("服务已经在运行，网页界面请用它自己的地址".into());
        }
        return forward(&cli.command, &ep);
    }
    if matches!(cli.command, Command::Umount { .. } | Command::Mounts { .. }) {
        return Err("没有运行中的 serve 或 mount".into());
    }
    let _guard = match &cli.db {
        Some(db) if modifies_files(&cli.command) => DaemonLock::hold_while_modifying(db)?,
        _ => None,
    };
    let db = &cli.db;
    match cli.command {
        Command::Fs(c) => fs(db, c),
        Command::Location(c) => location(db, c),
        Command::Metadata(c) => metadata(db, c),
        Command::Maintain(c) => maintain(db, c),
        Command::File(c) => file(db, c),
        Command::Blob(c) => blob_command(db, c),
        Command::Serve { listen, webdav } => serve::serve(db, listen, webdav),
        Command::Mount {
            mountpoint,
            allow_other,
            web,
            webdav,
            subtree,
            read_only,
        } => serve::mount(db, mountpoint, allow_other, web, webdav, subtree, read_only),
        // 上面已经处理：有常驻进程就转给它，没有就报错。
        Command::Umount { .. } | Command::Mounts { .. } => unreachable!(),
    }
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
            for r in &p.expected_placement {
                println!(
                    "策略：{:?} 份，分散于 {}",
                    r.count,
                    r.spread_by.as_deref().unwrap_or("（不限）")
                );
            }
        }
        FsCommand::Policy {
            copies,
            read_cache,
            write_cache,
            cache_ttl,
            spread,
            min_copies,
            count_by,
            concurrent_copies,
        } => {
            let meta = open_meta(db, true)?;
            let change = policy_store::Change {
                copies,
                spread_by: spread,
                min_copies,
                count_by,
                concurrent_copies,
                read_cache,
                write_cache,
                cache_ttl,
            };
            if change.is_empty() {
                println!(
                    "{}",
                    policy_store::describe(&meta).map_err(|e| e.to_string())?
                );
                return Ok(());
            }
            // 整体核对，不合理时什么都不改。
            let saved = policy_store::update(&meta, &change).map_err(|e| e.to_string())?;
            println!("{}", saved.describe());
            // 按现有的存储位置指出看得出的矛盾；只看配置，不用接入存储位置。
            let nothing_attached = locations::Attached {
                stores: Vec::new(),
                managed: Vec::new(),
                problems: Vec::new(),
            };
            let view = locations::view(&meta, &nothing_attached).map_err(|e| e.to_string())?;
            for w in policy_store::warnings(&saved.policy(), &view) {
                println!("提示：{}", w.text);
            }
        }
    }
    Ok(())
}

pub(crate) fn location(db: &Option<PathBuf>, cmd: LocationCommand) -> Result<(), Failure> {
    match cmd {
        LocationCommand::Add {
            name,
            driver,
            config,
        } => {
            let meta = open_meta(db, true)?;
            let mut cfg = Config::new();
            for item in config {
                let (k, v) = item
                    .split_once('=')
                    .ok_or(format!("配置项要写成 键=值：{item}"))?;
                cfg = cfg.with(k, v);
            }
            let rec = locations::add(&meta, &builtin_drivers(), &SystemClock, &name, &driver, cfg)
                .map_err(|e| e.to_string())?;
            println!("{} {}", rec.id, rec.name);
        }
        LocationCommand::List => {
            let meta = open_meta(db, true)?;
            for r in locations::list(&meta).map_err(|e| e.to_string())? {
                let tags: Vec<String> = r.tags.iter().map(|(k, v)| format!("{k}={v}")).collect();
                println!(
                    "{}  {}  {}  {}  [{}]",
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
            print_locations(&o);
        }
        LocationCommand::Usage { name } => {
            let meta = open_meta(db, true)?;
            let o = locations::occupancy(&meta, &name).map_err(|e| e.to_string())?;
            println!(
                "副本 {}，其中只有这一份的 object {}（{} 字节），等待删除的文件 {}",
                o.replica_count, o.only_copy_count, o.only_copy_bytes, o.pending_delete_count
            );
        }
        LocationCommand::Remove { name, force } => {
            let meta = open_meta(db, true)?;
            let lost = locations::remove(&meta, &name, force).map_err(|e| e.to_string())?;
            if lost > 0 {
                println!("已移除 {name}；有 {lost} 个 object 只在这里有副本，它们的数据现在读不到");
            } else {
                println!("已移除 {name}");
            }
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
        } => {
            let meta = open_meta(db, true)?;
            if clear_tags || !tags.is_empty() {
                let mut map = filestore_core::placement::Tags::new();
                for t in tags {
                    let (k, v) = t.split_once('=').ok_or(format!("标签要写成 键=值：{t}"))?;
                    map.insert(k.to_string(), v.to_string());
                }
                locations::set_tags(&meta, &name, &map).map_err(|e| e.to_string())?;
            }
            if let Some(i) = desired {
                let i: DesiredState = locations::parse_desired(&i)
                    .ok_or("期望状态只能是 enabled、read-only、offline、drained")?;
                locations::set_desired(&meta, &name, i).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

pub(crate) fn metadata(db: &Option<PathBuf>, cmd: MetadataCommand) -> Result<(), Failure> {
    match cmd {
        MetadataCommand::Path => {
            let path = db.as_ref().ok_or("没有可用的默认位置，请用 --db 指定")?;
            println!("{}", path.display());
        }
        MetadataCommand::Verify { file } => {
            let path = file
                .or_else(|| db.clone())
                .ok_or("请指定要检查的文件，或用 --db 指定元数据库")?;
            if !path.exists() {
                return Err(format!("{} 不存在", path.display()));
            }
            Meta::verify(&path).map_err(|e| format!("{}：{e}", path.display()))?;
            println!("{} 完整", path.display());
        }
        MetadataCommand::Backup { dest } => {
            let meta = open_meta(db, true)?;
            meta.backup_to(&dest).map_err(|e| e.to_string())?;
            // 记下这次备份，界面据此提醒多久没备份了。这一行只是给人看的记录，常驻进程不缓存它，
            // 所以它运行着时也直接写；写不进去不算备份失败。
            let _ = meta.record_backup(SystemClock.now().0, &dest.display().to_string());
            println!(
                "已把元数据库备份到 {}（只有文件名、目录和存储位置记录，不含文件内容）",
                dest.display()
            );
        }
        MetadataCommand::Restore { source } => {
            let target = db.as_ref().ok_or("请用 --db 指定要恢复成的元数据库路径")?;
            if target.exists() {
                return Err(format!("{} 已存在，不覆盖", target.display()));
            }
            Meta::verify(&source).map_err(|e| format!("{}：{e}", source.display()))?;
            let src = Meta::open(&source).map_err(|e| e.to_string())?;
            src.backup_to(target).map_err(|e| e.to_string())?;
            println!("已从 {} 恢复到 {}", source.display(), target.display());
        }
    }
    Ok(())
}

/// 多久以前，给人看的说法。
fn ago(now_ms: u64, at_ms: u64) -> String {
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
    let name = |k: Kind, o: Origin| match (k, o) {
        (Kind::Reconcile, Origin::Manual) => "重新规划",
        (Kind::Reconcile, Origin::Auto) => "调和",
        (Kind::Reclaim, _) => "回收",
        (Kind::Evict, _) => "淘汰缓存",
        (Kind::Check, _) => "完整性检查",
        (Kind::Repair, _) => "检查并修复",
    };
    let unit = |k: Kind| match k {
        Kind::Reconcile => "个 object",
        Kind::Reclaim => "项到期的待删除",
        Kind::Evict => "份过期的缓存副本",
        Kind::Check | Kind::Repair => "份副本",
    };
    let who = |o: Origin| match o {
        Origin::Manual => "手动开始",
        Origin::Auto => "常驻进程发起",
    };
    match tasks {
        None => w(
            out,
            "没有运行中的 serve 或 mount：后台任务只在它们运行时进行，记录也只在它们的内存里。"
                .into(),
        )?,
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
                            name(t.kind, t.origin),
                            who(t.origin),
                            ago(now, t.started_at_ms),
                            if t.cancelling() {
                                "，正在取消"
                            } else {
                                ""
                            }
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
                    } else {
                        "等同种任务结束后就做".into()
                    };
                    w(
                        out,
                        format!(
                            "  {}：每 {}一次，{next}",
                            name(s.kind, Origin::Auto),
                            length(s.every_ms)
                        ),
                    )?;
                }
            }
            let finished = tasks.finished();
            if !finished.is_empty() {
                w(out, "最近结束的（新的在前）：".into())?;
                for f in finished.iter().rev() {
                    w(
                        out,
                        format!(
                            "  [{}] {}（{}，{}结束）：{}{}",
                            f.id,
                            name(f.kind, f.origin),
                            who(f.origin),
                            ago(now, f.finished_at_ms),
                            if f.ok { "" } else { "失败：" },
                            f.message
                        ),
                    )?;
                }
            }
        }
    }
    let names: std::collections::HashMap<_, _> = locations::list(meta)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|l| (l.id, l.name))
        .collect();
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
            if c.repair {
                line.push_str(&format!("；修复了 {} 份", c.repaired));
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
            println!("存储位置：");
            print_locations(&o);
            let copies = policy_store::get(&o.meta)
                .ok()
                .and_then(|p| p.expected_placement.first().map(|r| r.count))
                .map_or(1, |c| match c {
                    filestore_core::placement::Count::N(n) => n,
                    _ => 1,
                });
            let v = locations::overview(&o.meta, copies).map_err(|e| e.to_string())?;
            let (total, free) = o.layer.capacity();
            println!(
                "\n策略：{}",
                policy_store::describe(&o.meta).map_err(|e| e.to_string())?
            );
            println!(
                "数据：{} 个 object，{} 字节；可用空间 {free} / {total} 字节",
                v.object_count, v.object_bytes
            );
            let mut todo = Vec::new();
            if v.under_replicated_count > 0 {
                todo.push(format!(
                    "{} 个 object 的副本不足：运行 maintain reconcile（存储位置都在线时才补得了）",
                    v.under_replicated_count
                ));
            }
            if v.cache_only_count > 0 {
                todo.push(format!(
                    "{} 个 object 只有缓存副本，还没有持久副本：运行 maintain reconcile",
                    v.cache_only_count
                ));
            }
            let protected = o.layer.protected_cache_objects().map_or(0, |v| v.len());
            if protected > 0 {
                todo.push(format!(
                    "{protected} 个 object 靠缓存副本才达到保底份数（只有缓存副本的也算在内）：持久副本补够之前，这些缓存副本过期也不会淘汰"
                ));
            }
            if v.pending_delete_count > 0 {
                todo.push(format!(
                    "{} 个文件等待物理删除：到期后运行 maintain reclaim，或让 serve 自动回收",
                    v.pending_delete_count
                ));
            }
            if todo.is_empty() {
                println!("没有待处理的事。");
            } else {
                println!("待处理：");
                for t in todo {
                    println!("  - {t}");
                }
            }
        }
        MaintainCommand::Reclaim => {
            let layer = open_layer(db, Need::Data)?;
            let n = layer.reclaim().map_err(|e| e.to_string())?;
            println!("已回收 {n} 个 object");
        }
        MaintainCommand::Check { repair } => {
            let layer = open_layer(db, Need::Data)?;
            let r = layer.check(repair).map_err(|e| e.to_string())?;
            println!(
                "核对 {} 份副本：丢失 {}，损坏 {}，无法核对 {}，数据已丢失的 object {}，已移除记录 {}",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable,
                r.lost.len(),
                r.repaired
            );
            for (o, l) in r.missing.iter().chain(r.corrupt.iter()) {
                println!("  有问题的副本：object {o} 存储位置 {l}");
            }
            for o in &r.lost {
                println!("  已丢失：object {o}");
            }
            if !r.lost.is_empty() {
                return Err("有 object 的所有副本都已丢失".into());
            }
        }
        MaintainCommand::Reconcile => {
            let layer = open_layer(db, Need::Data)?;
            let r = layer.reconcile().map_err(|e| e.to_string())?;
            println!(
                "检查 {} 个 object：复制 {}，移除多余 {}，未满足 {}，出错 {}{}",
                r.checked,
                r.copied,
                r.removed,
                r.unsatisfied,
                r.failed,
                r.protected_note()
            );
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
    ) {
        Need::Data
    } else {
        Need::Nothing
    };
    let o = open_all(db, need)?;
    let fs = filestore_core::naming::Fs::new(o.meta, o.layer, Arc::new(SystemClock))
        .map_err(|e| e.to_string())?;
    files::run(
        &fs,
        cmd,
        &mut files::Io {
            stdin: &mut std::io::stdin(),
            out: &mut std::io::stdout().lock(),
        },
    )?;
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
