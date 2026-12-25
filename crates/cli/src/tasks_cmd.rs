//! 后台任务：`task list`，把一件事交给常驻进程的登记处、跟着看它做完。

use std::sync::Arc;

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::locations;
use filestore_core::meta::Meta;

use crate::check_cmd::{LOST, failed_check, write_check_report};
use crate::cli::*;
use crate::maintain_cmd::{reclaim_line, reconcile_line};
use crate::status_cmd::hold_text;
use crate::time_text::{ago, length};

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
        Kind::DeleteWaiting => "个 object",
        Kind::Snapshot => "个存储位置",
        Kind::Benchmark => "步",
        Kind::Rewrite => "份副本",
        Kind::Merge => "",
    }
}

/// 进度：做了多少、一共多少。合并的单位是 KiB，写成大小。
fn amount(t: &filestore_core::tasks::Task) -> String {
    if t.kind == filestore_core::tasks::Kind::Merge {
        let size = |kib: u64| filestore_core::reserve::size_text(kib << 10);
        return format!("已腾出 {} / {}", size(t.done()), size(t.total()));
    }
    format!("已处理 {} / {} {}", t.done(), t.total(), unit(t.kind))
}

/// `task list` 列出几条最近结束的任务。
const FINISHED_SHOWN: usize = 20;

/// `task list` 的输出。`tasks` 是常驻进程里的登记处；没有常驻进程时是 `None`，只说明这一点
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
    let name = |k: Kind, target: &Option<String>| match target {
        Some(t) => format!("{} {t}", k.label()),
        None => k.label().to_string(),
    };
    let who = |o: Origin| match o {
        Origin::Manual => "手动开始",
        Origin::Auto => "服务自己开始",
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
                    name(f.kind, &f.target),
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
                        amount(t)
                    } else {
                        "刚开始".into()
                    };
                    w(
                        out,
                        format!(
                            "  [{}] {}（{}，{}开始）：{progress}{}",
                            t.id,
                            name(t.kind, &t.target),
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
                            name(q.kind, &q.target),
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
                        "已经到期：服务每分钟看一次，看到就开始（同组的检查类任务在进行时等它结束）"
                            .into()
                    } else {
                        "等同种任务结束后就做".into()
                    };
                    let every = if s.kind == Kind::PeriodicCheck {
                        // 各存储位置可以另设周期；两轮之间至少隔一天。
                        format!(
                            "按各存储位置的周期（整个文件系统的是{}），到期的副本一轮查完",
                            filestore_core::periodic::CheckEvery::from_api_ms(s.every_ms)
                                .describe()
                        )
                    } else {
                        format!("每 {}一次", length(s.every_ms))
                    };
                    w(out, format!("  {}：{every}，{next}", name(s.kind, &None)))?;
                }
            }
            print_finished(out, &tasks.finished())?;
        }
    }
    let names = locations::names(meta).map_err(|e| e.to_string())?;
    if let Some(h) = hold_text(meta)? {
        w(out, format!("恢复后保护：{h}"))?;
    }
    match layer.last_check().map_err(|e| e.to_string())? {
        None => w(out, "上次检查：还没有做完过一次检查。".into())?,
        Some(c) => {
            let mut line = format!(
                "上次检查（{}）：无误 {}，损坏 {}，丢失 {}，读不到 {}（按副本计）；数据已丢失的 object {}",
                ago(now, c.at_ms),
                c.good,
                c.corrupt,
                c.missing,
                c.unreachable,
                c.lost
            );
            if c.quarantined_count > 0 {
                line.push_str(&format!("；隔离了 {} 份", c.quarantined_count));
            }
            if !c.unreachable_at.is_empty() {
                let at: Vec<String> = c.unreachable_at.iter().map(|l| names.show(*l)).collect();
                line.push_str(&format!("；接入不上的存储位置：{}", at.join("、")));
            }
            w(out, line)?;
        }
    }
    for p in layer.repair_pauses().map_err(|e| e.to_string())? {
        let name = names.show(p.location);
        w(
            out,
            format!(
                "暂停了自动修复：{name}（{}发现 {} 份副本丢失、{} 份损坏，没有隔离）。\
                 修好路径或挂载后重新检查；确认真的丢了，用 maintain resume-repair {name} 继续修复",
                ago(now, p.found_at),
                p.missing,
                p.corrupt
            ),
        )?;
    }
    Ok(())
}

/// 常驻进程收到转来的 `check`、`maintain reconcile|reclaim`：作为手动开始的后台任务交给登记处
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
    use filestore_core::tasks::Report;
    let report: Arc<std::sync::Mutex<Option<Report>>> = Default::default();
    let s = {
        let (layer, report) = (layer.clone(), report.clone());
        tasks.start(events, kind, None, move |progress| {
            let r = filestore_core::tasks::execute_asked(&layer, kind, progress)?;
            *report.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.clone());
            Ok(r)
        })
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

/// 等一个交给登记处的任务做完，写出结果的那一句话。
pub(crate) fn follow_to_end(
    tasks: &filestore_core::tasks::Tasks,
    s: filestore_core::tasks::Submitted,
    kind: filestore_core::tasks::Kind,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    if let Some(finished) = follow(tasks, s, kind, false, out)? {
        writeln!(out, "{}", finished.message).map_err(|e| e.to_string())?;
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
    use filestore_core::tasks::Status;
    let label = kind.label();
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
            "{label}已交给运行中的服务（任务 {}），{state}。进度和结果用 task list 或网页的任务页查看",
            s.id
        )
        .map_err(gone)?;
        return Ok(None);
    }
    writeln!(
        out,
        "{label}（任务 {}）{state}。按 Ctrl-C 只是不再等，任务在服务里照常做完",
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
            Status::Running(t) if t.total() > 0 => {
                format!("{}（{}%）", amount(&t), t.done() * 100 / t.total())
            }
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
