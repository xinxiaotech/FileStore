//! 元数据库的命令：`metadata …`，备份、快照、恢复。

use std::path::PathBuf;

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::reserve::size_text;
use filestore_core::snapshot::readable_time;

use crate::cli::*;
use crate::daemon_lock::DaemonLock;
use crate::open::*;
use crate::time_text::{ago, length};

pub(crate) fn metadata(db: &Option<PathBuf>, cmd: MetadataCommand) -> Result<(), Failure> {
    match cmd {
        MetadataCommand::Path => {
            let path = db.as_ref().ok_or("没有可用的默认位置，请用 --db 指定")?;
            println!("{}", path.display());
        }
        MetadataCommand::Check {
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
                filestore_core::snapshot::check_backup(&path, &beside, unlock)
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
        MetadataCommand::Snapshot(SnapshotCommand::Create { .. }) => {
            // 有常驻进程时已经转给它了，到这里说明没有：在这个进程里直接做。
            let o = open_all(db, Need::Data)?;
            let r = filestore_core::snapshot::take(&o.layer, &mut |_, _| true)
                .map_err(|e| format!("元数据库快照失败：{e}"))?;
            println!("{}", r.message());
        }
        MetadataCommand::Snapshot(SnapshotCommand::List { from }) if from.is_empty() => {
            let o = open_all(db, Need::Report)?;
            print_snapshots(None, &o.layer, &o.meta, &mut std::io::stdout().lock())?;
        }
        MetadataCommand::Snapshot(SnapshotCommand::List { from }) => list_snapshots_in(&from)?,
        MetadataCommand::Snapshot(SnapshotCommand::Restore {
            from,
            fs,
            snapshot,
            master_key_file,
        }) => restore_snapshot(
            db,
            &from,
            fs.as_deref(),
            snapshot.as_deref(),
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

/// `metadata snapshot list` 的输出：设置、最近一次、下一次、各存储位置上的快照。`tasks` 是常驻进程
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
    let every = snapshot::every(meta).map_err(err)?;
    let keep = snapshot::keep(meta).map_err(err)?;
    w(
        out,
        format!(
            "元数据库快照：{}{}，每个存储位置留最新的 {} 份{}",
            every.value.describe(),
            every.note(),
            keep.value,
            keep.note()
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
        (None, _) => "不定期做，只在手动时做（metadata snapshot create）".to_string(),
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
                    "  {}：{} 份，最新的是第 {} 份，取于 {}，{}",
                    l.location,
                    v.len(),
                    v[0].seq,
                    taken(now, v[0].at_ms),
                    size_text(v[0].size)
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
    if crate::daemon_lock::held(target) {
        return Err(crate::daemon_lock::still_held(target));
    }
    filestore_core::recovery::refuse_leftovers(target)?;
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}：{e}", parent.display()))?;
    }
    let lock = DaemonLock::acquire(target)?;
    filestore_core::recovery::clean_leftovers(target, source);
    Ok(lock)
}

/// 给出的存储位置目录，只读地打开。
fn snapshot_sources(from: &[PathBuf]) -> Result<Vec<filestore_core::snapshot::Source>, Failure> {
    use filestore_core::snapshot::Source;
    let mut sources = Vec::new();
    let mut given = std::collections::BTreeSet::new();
    for dir in from {
        // 同一个目录给了几次（或者换了写法）只算一次。
        let real = std::fs::canonicalize(dir).map_err(|e| format!("{}：{e}", dir.display()))?;
        if !given.insert(real) {
            continue;
        }
        // 只读地打开：恢复不能改动里面的任何东西，只读挂载的盘也要能读。
        // 用哪个内置的驱动看目录里是什么样，这时还没有元数据库说是哪个。
        let (store, in_use) = filestore_core::storage::read_only(dir)
            .map_err(|e| format!("{}：{e}", dir.display()))?;
        if in_use {
            println!(
                "注意：{} 正被运行中的 filestore 使用。如果就是这个文件系统的 serve 或 mount，它可能还拿着完整的元数据库",
                dir.display()
            );
        }
        sources.push(Source {
            label: dir.display().to_string(),
            store,
        });
    }
    Ok(sources)
}

/// `metadata snapshot list --from`：这些目录里有哪些快照。
fn list_snapshots_in(from: &[PathBuf]) -> Result<(), Failure> {
    use filestore_core::snapshot;
    let sources = snapshot_sources(from)?;
    let now = SystemClock.now().0;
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
                "  第 {} 份，取于 {}，{}，在 {}\n    {}",
                f.name.seq,
                taken(now, f.name.at_ms),
                size_text(f.name.size),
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
    Ok(())
}

/// `metadata snapshot restore`：元数据库丢失时，从存储位置目录里的快照恢复成 `--db` 指定的新元数据库。
fn restore_snapshot(
    db: &Option<PathBuf>,
    from: &[PathBuf],
    fs: Option<&str>,
    pick: Option<&str>,
    master_key_file: Option<&std::path::Path>,
) -> Result<(), Failure> {
    use filestore_core::snapshot;
    let sources = snapshot_sources(from)?;
    let now = SystemClock.now().0;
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
        let local = filestore_core::storage::is_local_directory(&r.driver);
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
        "接下来：接上所有的存储位置，启动 serve 或 mount，它会自己做一次完整性检查（也可以运行 filestore --db {} check），认回后来搬过家的副本，找出读不出来的数据。检查查过全部存储位置之前不删除任何 object 文件、不移除任何副本（恢复后保护）",
        target.display()
    )
}
