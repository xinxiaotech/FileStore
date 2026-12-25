//! 存储位置的命令：`location …`，和改动之前的预览。
//!
//! 测速在 `benchmark_cmd`，加密在 `key_cmd`。

use std::path::PathBuf;

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::data::{DataLayer, DrainWaits};
use filestore_core::location_preview::{self, LocationChange, LocationPreview, Progress};
use filestore_core::meta::Meta;
use filestore_core::placement::{DesiredState, LocationNames, Tags};
use filestore_core::reserve::{Reserve, size_text};
use filestore_core::{locations, policy_store};

use crate::cli::*;
use crate::client::running_daemon;
use crate::drivers_cmd::{drivers, parse_config};
use crate::fs_cmd::or_default;
use crate::open::*;

pub(crate) fn location(db: &Option<PathBuf>, cmd: LocationCommand) -> Result<(), Failure> {
    match cmd {
        LocationCommand::Benchmark {
            name, last, yes, ..
        } => {
            if last {
                crate::benchmark_cmd::print_last(db, &name)?;
            } else {
                // 有常驻进程时已经转给它了，到这里说明没有：在这个进程里直接做。
                crate::benchmark_cmd::location_here(db, &name, yes)?;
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
                    "待启用：启用之前不往这里放任何数据。要设标签先设好（location set {name} --tag 键=值），再启用：location enable {name}"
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
                        "（之后回到只读）"
                    }
                    _ => "",
                };
                println!(
                    "{}  {}  {}  {}{resume}  [{}]",
                    r.id,
                    r.name,
                    r.driver,
                    locations::desired_text(&meta, &r).map_err(|e| e.to_string())?,
                    tags.join(",")
                );
            }
        }
        LocationCommand::Status => {
            let o = open_all(db, Need::Report)?;
            write_locations(
                &mut std::io::stdout().lock(),
                &o.meta,
                &o.layer,
                &o.live,
                false,
            )?;
        }
        LocationCommand::Show { name } => {
            let o = open_all(db, Need::Report)?;
            show_location(
                &mut std::io::stdout().lock(),
                &o.meta,
                &o.layer,
                &o.live,
                &name,
                false,
            )?;
        }
        LocationCommand::Enable { name, dry_run } => {
            preview_first(db, &name, &LocationChange::Enable, dry_run)?;
            if dry_run {
                return Ok(());
            }
            set_desired(db, &name, DesiredState::Enabled)?;
        }
        LocationCommand::ReadOnly { name } => set_desired(db, &name, DesiredState::ReadOnly)?,
        LocationCommand::Offline { name } => set_desired(db, &name, DesiredState::Offline)?,
        LocationCommand::Drain {
            name,
            no_fallback,
            dry_run,
        } => {
            let fallback = !no_fallback;
            preview_first(db, &name, &LocationChange::Drain { fallback }, dry_run)?;
            if dry_run {
                return Ok(());
            }
            let meta = open_meta(db, true)?;
            let before = locations::by_name(&meta, &name).map_err(|e| e.to_string())?;
            locations::drain(&meta, &name, fallback).map_err(|e| e.to_string())?;
            println!(
                "{name} 开始排空：serve 或 mount 在运行时在后台搬，没有在运行的运行 maintain reconcile；进度看 location show {name}"
            );
            if let Some(note) = named_while_draining(&meta, &name)? {
                println!("{note}");
            }
            if before.desired == DesiredState::Offline {
                println!(
                    "{}。上线之前，只有这里有的数据搬不走，排空不会完成",
                    still_offline(&name)
                );
            }
        }
        LocationCommand::Remove {
            name,
            force,
            yes,
            dry_run,
        } => {
            if dry_run || (force && !yes) {
                refuse_removal_while_held(&*open_meta(db, true)?)?;
                preview_first(db, &name, &LocationChange::Remove, true)?;
                println!(
                    "没有移除 {name}。看过上面这些，确认要移除就运行 {}",
                    force_remove(&name)
                );
                return Ok(());
            }
            let removed = if force {
                // 会读不到多少总要先说出来，算不出来就不移除。能走到这里说明没有常驻进程。
                let o = open_all(db, Need::Report)?;
                locations::by_name(&o.meta, &name).map_err(|e| e.to_string())?;
                let shown = preview_here(&o, &name, &LocationChange::Remove)
                    .map_err(|e| format!("没有移除 {name}：算不出会读不到多少数据（{e}）"))?;
                let view = o.layer.location_view();
                locations::remove_confirmed(&o.meta, &name, true, &view, Some(shown.loss_digest))
            } else {
                locations::remove(&*open_meta(db, true)?, &name, false)
            };
            let r = removed.map_err(|e| match e {
                locations::ControlError::StillNamed(_) => format!(
                    "{e}。副本要求用 policy requirement set（--clause 和 --at）改、policy requirement remove 去掉；备用存储位置用 policy set --fallback-at 换，--fallback '' 不用"
                ),
                e => e.to_string(),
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
                    "持久副本要求里点名它的条目只看点名的里面剩下的：凑得满份数照常算达成，凑不满的、要求每个各一份的算未达成，不会换到没有点名的存储位置；点名的里面没有别的可放时，凑不够保底份数的新写入会失败"
                } else {
                    "没有点名别的存储位置时等于没有备用存储位置"
                };
                println!(
                    "还点名它的设置：{}。它们从此显示“已移除的存储位置”，{effect}。请改掉它们（policy requirement set、policy set）",
                    r.named_by.join("、")
                );
            }
        }
        LocationCommand::CancelDrain { name } => {
            let meta = open_meta(db, true)?;
            let back = locations::cancel_drain(&meta, &name).map_err(|e| e.to_string())?;
            println!(
                "已取消排空 {name}，回到{}；已经搬走的数据不再搬回",
                back.label()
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
            reserve,
            check_every,
            auto_online,
            dry_run,
        } => {
            // 先核对全部参数再改：有一项不对时什么都不写。
            let reserve = or_default(reserve, Reserve::parse)?;
            let check_every = or_default(check_every, filestore_core::periodic::CheckEvery::parse)?;
            let tags = (clear_tags || !tags.is_empty())
                .then(|| parse_tags(&tags))
                .transpose()?;
            if let Some(tags) = &tags {
                preview_first(db, &name, &LocationChange::Tags(tags.clone()), dry_run)?;
            }
            if dry_run {
                return Ok(());
            }
            let meta = open_meta(db, true)?;
            if let Some(tags) = &tags {
                locations::set_tags(&meta, &name, tags).map_err(|e| e.to_string())?;
            }
            if let Some(v) = reserve {
                locations::set_reserve(&meta, &name, v).map_err(|e| e.to_string())?;
            }
            if let Some(v) = check_every {
                locations::set_check_every(&meta, &name, v).map_err(|e| e.to_string())?;
                check_cost(&meta, Some(&name))?;
            }
            if let Some(to) = auto_online {
                let on = to == OnOff::On;
                locations::set_auto_online(&meta, &name, on).map_err(|e| e.to_string())?;
                println!(
                    "{name}：离线后{}",
                    if on {
                        "自动上线（又能访问、确认还是它自己，过一会儿就上线）"
                    } else {
                        "不自动上线，等用户上线"
                    }
                );
            }
        }
    }
    Ok(())
}

/// 下线着的改成别的期望状态时的说明：只改这个不会接入它。
fn still_offline(name: &str) -> String {
    format!(
        "{name} 是下线的，只改期望状态不会接入它：serve 或 mount 在运行时，用 location online {name} 上线；\
         没有在运行的，下次启动时会接入它"
    )
}

/// 启用、设为只读、下线。
fn set_desired(db: &Option<PathBuf>, name: &str, to: DesiredState) -> Result<(), Failure> {
    let meta = open_meta(db, true)?;
    let before = locations::by_name(&meta, name).map_err(|e| e.to_string())?;
    locations::set_desired(&meta, name, to).map_err(|e| e.to_string())?;
    match to {
        DesiredState::ReadOnly => {
            println!("{name} 现在是只读：不再往这里放新数据，已有的照样读")
        }
        DesiredState::Offline => {
            println!("{name} 已设为下线：不再读写它，直到 location online {name}")
        }
        _ => println!("已启用 {name}"),
    }
    if before.desired == DesiredState::Offline && to != DesiredState::Offline {
        println!("{}", still_offline(name));
    }
    Ok(())
}

/// `location show`：一个存储位置的设置、状态和上面有多少数据。`daemon` 见 [`write_locations`]。
pub(crate) fn show_location(
    out: &mut dyn std::io::Write,
    meta: &Meta,
    layer: &DataLayer,
    live: &locations::LiveLocations,
    name: &str,
    daemon: bool,
) -> Result<(), Failure> {
    let rec = locations::by_name(meta, name).map_err(|e| e.to_string())?;
    let o = locations::occupancy(meta, name).map_err(|e| e.to_string())?;
    let tags: Vec<String> = rec.tags.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut lines = vec![
        format!("{}（{}）", rec.name, rec.id),
        format!(
            "驱动：{}  {}",
            rec.driver,
            crate::drivers_cmd::shown_config(&rec.driver, &rec.config)
        ),
        format!(
            "标签：{}",
            if tags.is_empty() {
                "没有".to_string()
            } else {
                tags.join("、")
            }
        ),
    ];
    lines.extend(location_facts(meta, layer, live, rec.id, daemon)?);
    lines.push(format!(
        "数据：{} 份副本，占 {}，压缩前是 {}",
        o.replica_count,
        size_text(o.replica_bytes),
        size_text(o.content_bytes)
    ));
    lines.push(format!(
        "只有这一份的 object {} 个（{}）；备用副本 {} 份（{}）；等待删除的文件 {} 个；被隔离的副本 {} 份",
        o.only_copy_count,
        size_text(o.only_copy_bytes),
        o.fallback_replica_count,
        size_text(o.fallback_replica_bytes),
        o.pending_delete_count,
        o.quarantined_count,
    ));
    let pending = crate::maintain_cmd::pending_lines(layer, meta, Some(rec.id))?;
    if let Some(p) = pending.into_iter().find_map(|p| p.problem) {
        lines.push(format!("等待删除的文件：{p}"));
    }
    let named = meta
        .with(|c| policy_store::named_by(c, rec.id))
        .map_err(|e| e.to_string())?;
    if !named.is_empty() {
        lines.push(format!(
            "点名它的设置：{}（移除之前要先改掉）",
            named.join("、")
        ));
    }
    if rec.desired == DesiredState::Drained {
        let blockers = layer.drain_blockers(rec.id).map_err(|e| e.to_string())?;
        let (protected, waits) = (blockers.protected, blockers.waits);
        let names = locations::names(meta).map_err(|e| e.to_string())?;
        let config = policy_store::config(meta).map_err(|e| e.to_string())?;
        let named_by = policy_store::placements_text(&config, &waits.named_placements);
        lines.push(drain_note(
            rec.drain_fallback,
            protected,
            &waits,
            &named_by,
            &names,
        ));
    }
    for l in lines {
        writeln!(out, "{l}").map_err(|e| e.to_string())?;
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

/// 带着 `--dry-run` 的 `location set|enable|drain|remove` 预览哪个存储位置的什么改动。
fn previewed(c: &LocationCommand) -> Result<(&str, LocationChange), Failure> {
    match c {
        LocationCommand::Remove { name, .. } => Ok((name, LocationChange::Remove)),
        LocationCommand::Enable { name, .. } => Ok((name, LocationChange::Enable)),
        LocationCommand::Drain {
            name, no_fallback, ..
        } => Ok((
            name,
            LocationChange::Drain {
                fallback: !no_fallback,
            },
        )),
        LocationCommand::Set { name, tags, .. } => {
            Ok((name, LocationChange::Tags(parse_tags(tags)?)))
        }
        _ => Err("这条命令没有预览".into()),
    }
}

/// 只预览这个改动的命令行参数（不含程序名）。
fn preview_args(name: &str, change: &LocationChange) -> Vec<String> {
    let mut flags = Vec::new();
    let command = match change {
        LocationChange::Remove => "remove",
        LocationChange::Enable => "enable",
        LocationChange::Drain { fallback } => {
            flags.extend((!fallback).then(|| "--no-fallback".to_string()));
            "drain"
        }
        // 预览的是整体替换成这些。
        LocationChange::Tags(tags) => {
            flags.push("--clear-tags".to_string());
            flags.extend(tags.iter().map(|(k, v)| format!("--tag={k}={v}")));
            "set"
        }
    };
    let mut args = ["location", command, "--dry-run"]
        .map(String::from)
        .to_vec();
    args.extend(flags);
    args.extend(["--".into(), name.into()]);
    args
}

/// 恢复后保护期间反正移除不了：不列出来问要不要移除。
pub(crate) fn refuse_removal_while_held(meta: &Meta) -> Result<(), Failure> {
    filestore_core::recovery::refuse_while_held(meta).map_err(|e| e.to_string())
}

/// 确认强制移除的命令。
pub(crate) fn force_remove(name: &str) -> String {
    format!("location remove {name} --force --yes")
}

/// 改之前先给出预览。有常驻进程时请它算（存储位置被它占着，只有它看得到空间和在不在线），没有时在
/// 这里接入存储位置来算。`only` 是用户只要预览：这时算不出来就报错，否则说一声、照样改。
fn preview_first(
    db: &Option<PathBuf>,
    name: &str,
    change: &LocationChange,
    only: bool,
) -> Result<(), Failure> {
    let result = (|| {
        if let Some(path) = db
            && let Some(ep) = running_daemon(path)?
        {
            let args: Vec<_> = preview_args(name, change)
                .into_iter()
                .map(Into::into)
                .collect();
            return crate::remote::call(&ep, &args, None, &mut std::io::stdout().lock());
        }
        let o = open_all(db, Need::Report)?;
        preview_here(&o, name, change).map(drop)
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
    change: &LocationChange,
) -> Result<LocationPreview, Failure> {
    for l in o.live.waiting() {
        let why = l.reason.map_or(String::new(), |r| format!("（{r}）"));
        println!("注意：存储位置 {} 没有接入{why}，预览按它离线估算", l.name);
    }
    let mut told = told_now_and_then(|text| eprintln!("{text}"));
    print_preview(&o.layer, name, change, &mut std::io::stdout(), &mut |at| {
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

/// 执行带着 `--dry-run` 的 `location set|enable|drain|remove`：打印预览，什么也不改。
pub(crate) fn preview_location(
    layer: &DataLayer,
    c: &LocationCommand,
    out: &mut dyn std::io::Write,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<(), Failure> {
    let (name, change) = previewed(c)?;
    print_preview(layer, name, &change, out, progress).map(drop)
}

fn print_preview(
    layer: &DataLayer,
    name: &str,
    change: &LocationChange,
    out: &mut dyn std::io::Write,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<LocationPreview, Failure> {
    let changes = std::slice::from_ref(change);
    let p = location_preview::preview(layer, name, changes, progress).map_err(|e| e.to_string())?;
    let p = p.ok_or("预览被取消了")?;
    let mut text = String::from("会引起的改动（估算，按现在的副本和存储位置的状态）：\n");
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
            "{name} 已上线：身份标记核对一致。它还没有启用，启用之前不往那里放任何数据：location enable {name}"
        )),
        Ok(locations::BroughtOnline::Online(d)) => Ok(format!(
            "{name} 已上线：身份标记核对一致，恢复使用。现在的期望状态是{}；要停用它，用 location offline {name}",
            d.label()
        )),
        Err(e) => Err(format!("{name} 没有上线：{e}")),
    }
}

/// 设置定期检查周期之后的说明：各存储位置（`only` 给了时只说这一个）现在生效的周期和按它
/// 现在到期的副本份数、大小（下一轮要读这么多），定期检查的开销；不定期检查的说明后果。
pub(crate) fn check_cost(meta: &Meta, only: Option<&str>) -> Result<(), Failure> {
    use filestore_core::periodic::{self, CheckEvery};
    let global = periodic::global(meta).map_err(|e| e.to_string())?;
    let now = SystemClock.now().0;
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
                    size_text(bytes)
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
        out += "。持久副本要求里没有别的存储位置可选时，这里的副本搬不走，排空不会完成：用 policy requirement set 换成或加上别的存储位置；搬不走的有多少看 location show";
    }
    Ok(Some(out))
}

/// 排空中的存储位置在 `location show` 里多出的一行：这次排空用不用备用存储位置，挡着排空
/// 完成的副本：别处放不下的、等别的存储位置上线的副本，和受保护的缓存副本（保底份数还要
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
            "点名它的设置（{}）没有别的存储位置可选，用 policy requirement set 换成或加上别的存储位置，排空才能完成",
            named_by.join("、")
        );
        out += &format!(
            "；别处放不下的副本 {} 份（{}）：",
            unplaced.0,
            size_text(unplaced.1)
        );
        if waits.named.0 == unplaced.0 {
            out += &format!("{naming}。{why}");
        } else {
            out += &format!(
                "按策略别处放不下（符合条件的存储位置不够、离线、写满或触到保留空间，或者条目点名的存储位置已移除），{why}。它们留在这里，能放下之前排空不会完成"
            );
            if waits.named.0 > 0 {
                out += &format!(
                    "。其中 {} 份（{}）是因为{naming}",
                    waits.named.0,
                    size_text(waits.named.1)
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
            "；等存储位置 {} 上线的副本 {} 份（{}）：策略要的副本里有的在那里，现在读不到；读得到之前这里的先留着，上线之后排空接着进行",
            at.join("、"),
            waits.unreachable.0,
            size_text(waits.unreachable.1)
        );
    }
    if protected.0 > 0 {
        let why = if fallback {
            "别处放不下，也没有能放的备用存储位置（没有设置、没有符合的、离线、写满或触到保留空间）"
        } else {
            "别处放不下，这次排空不放到备用存储位置；要让排空完成，可以重新排空并允许用备用存储位置"
        };
        out += &format!(
            "；受保护的缓存副本 {} 份（{}）：保底份数还要它们，{why}。它们留在这里，排空不会完成",
            protected.0,
            size_text(protected.1)
        );
    }
    out
}
