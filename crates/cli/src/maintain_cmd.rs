//! 维护的命令：`maintain …`，回收、调和、合并、重写、继续修复。

use std::path::PathBuf;

use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::reserve::size_text;

use crate::check_cmd::write_check_report;
use crate::cli::*;
use crate::open::*;
use crate::quarantine_cmd::quarantine;
use crate::status_cmd::hold_text;
use crate::waiting_cmd::{delete_waiting_of, print_waiting};

pub(crate) fn maintain(db: &Option<PathBuf>, cmd: MaintainCommand) -> Result<(), Failure> {
    match cmd {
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
        MaintainCommand::Waiting(WaitingCommand::List) => {
            let o = open_all(db, Need::Report)?;
            print_waiting(&o.layer, &o.meta, &mut std::io::stdout().lock())?;
        }
        MaintainCommand::Waiting(WaitingCommand::Delete {
            location,
            surplus,
            no_cache,
            confirm,
        }) => {
            let need = if confirm.is_some() {
                Need::Data
            } else {
                Need::Report
            };
            let o = open_all(db, need)?;
            let mut out = std::io::stdout().lock();
            let out: &mut dyn std::io::Write = &mut out;
            let what = delete_waiting_of(
                &o.layer, &o.meta, &location, !no_cache, surplus, confirm, out,
            )?;
            if let Some(what) = what {
                let r = o
                    .layer
                    .delete_waiting_with(&what, &mut |_, _| true)
                    .map_err(|e| e.to_string())?;
                writeln!(out, "{}", r.message()).map_err(|e| e.to_string())?;
            }
        }
        MaintainCommand::Quarantine(c) => {
            // 补齐了没有要按接入的存储位置现算，所以和别的维护命令一样要接入存储位置。
            let o = open_all(db, Need::Data)?;
            quarantine(&o.layer, &o.meta, c, &mut std::io::stdout().lock())?;
        }
        MaintainCommand::ReleaseRecoveryHold { yes } => {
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
            filestore_core::recovery::release(&meta).map_err(|e| e.to_string())?;
            println!("恢复后保护已解除：照常回收和移除多余的副本");
        }
        MaintainCommand::ResumeRepair { location } => {
            let o = open_all(db, Need::Data)?;
            let id = filestore_core::tasks::paused_location(&o.layer, &location)
                .map_err(|e| e.to_string())?;
            let r = o
                .layer
                .resume_repair_with(id, &mut |_, _| true)
                .map_err(|e| e.to_string())?;
            println!(
                "继续修复 {location}：处理 {} 份暂缓修复的副本，隔离 {}，又通过核对 {}，没有另一份好副本 {}，读不到 {}",
                r.checked, r.quarantined_count, r.fine, r.unrepairable, r.unreachable
            );
            if r.unreachable > 0 {
                println!(
                    "读不到的副本仍然暂缓修复，{location} 仍然暂停自动修复：等它能访问后再继续修复"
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
        MaintainCommand::Merge { location, .. } => {
            let o = open_all(db, Need::Data)?;
            let only = match location {
                Some(name) => Some(
                    locations::by_name(&o.meta, &name)
                        .map_err(|e| e.to_string())?
                        .id,
                ),
                None => None,
            };
            let ask = filestore_core::data::MergeAsk::Now(only);
            let r = o
                .layer
                .merge_with(ask, &mut |_, _| true)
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

/// 一个存储位置上等着删除的旧数据，写成一行。
pub(crate) struct PendingLine {
    pub(crate) text: String,
    /// 现在读不到，要等它上线才删。
    pub(crate) offline: bool,
    /// 一直删不掉的原因和可以做什么；已经写在 `text` 里。
    pub(crate) problem: Option<String>,
    last_due_ms: u64,
}

/// 各存储位置上有多少文件等着删除、最早什么时候删，一个一行；`only`：只要这个存储位置的。
pub(crate) fn pending_lines(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    only: Option<filestore_core::storage::LocationId>,
) -> Result<Vec<PendingLine>, Failure> {
    use filestore_core::clock::{Clock, SystemClock};
    let names = locations::names(meta).map_err(|e| e.to_string())?;
    let now = SystemClock.now().0;
    let pending = layer.pending_deletes().map_err(|e| e.to_string())?;
    let absent = layer.absent_locations();
    let shown = pending
        .iter()
        .filter(|(l, _)| only.is_none_or(|o| o == **l));
    Ok(shown
        .map(|(l, p)| {
            let bytes = size_text(p.bytes);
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
            let problem = p.problem.as_ref().map(|x| x.text(now));
            PendingLine {
                text: format!(
                    "{} 上 {} 份旧数据等待删除{size}，{when}{}",
                    names.show(*l),
                    p.count,
                    problem.as_ref().map_or(String::new(), |t| format!("；{t}"))
                ),
                problem,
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
            locations::by_name(meta, name)
                .map_err(|e| e.to_string())?
                .id,
        ),
    };
    // 恢复后保护期间不删：先说，不列出来问要不要删。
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
            layer.reclaim_grace().as_secs().div_ceil(60)
        )
        .map_err(gone)?;
        return Ok(false);
    };
    layer
        .end_grace_now(only, Some(until.unwrap_or(last)))
        .map_err(|e| e.to_string())?;
    Ok(true)
}

pub(crate) fn reclaim_line(r: filestore_core::data::ReclaimReport) -> String {
    if r.held {
        filestore_core::tasks::Report::Reclaim(r).message()
    } else {
        format!("已回收 {} 个 object{}", r.removed, r.failed_note())
    }
}

/// 没有常驻进程时调和一次。删副本前的核对读出了有问题的副本时，接着核对那些 object、隔离有问题的
/// 副本，再调和补齐：有常驻进程时这些由它的维护循环做。
pub(crate) fn reconcile_and_repair(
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
pub(crate) fn reconcile_line(r: &filestore_core::data::ReconcileReport) -> String {
    format!(
        "看了 {} 个 object：复制 {}，移除多余 {}，未达成 {}，出错 {}{}",
        r.checked,
        r.copied,
        r.removed,
        r.unsatisfied,
        r.failed,
        r.protected_note()
    )
}
