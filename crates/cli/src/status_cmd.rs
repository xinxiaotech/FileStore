//! `status`：整体情况，和启动时、别的命令也要说的几句提醒。

use std::path::PathBuf;

use filestore_core::meta::Meta;
use filestore_core::placement::Locations as _;
use filestore_core::reserve::size_text;
use filestore_core::{locations, policy_store};

use crate::cli::*;
use crate::maintain_cmd::pending_lines;
use crate::open::*;
use crate::waiting_cmd::unread_text;

/// 恢复后保护的说明；没有保护时是 `None`。
pub(crate) fn hold_text(meta: &Meta) -> Result<Option<String>, Failure> {
    let Some(h) = filestore_core::recovery::hold(meta).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let records = locations::list(meta).map_err(|e| e.to_string())?;
    Ok(Some(h.describe(&records)))
}

/// 元数据库别的用户读得到时的提醒。
pub(crate) fn exposed_text(meta: &Meta) -> Option<String> {
    let path = meta.path().filter(|_| meta.readable_by_others())?;
    let p = path.display();
    Some(format!(
        "这台机器上别的用户能读元数据库 {p}，里面有全部文件名和目录。只让自己读：chmod 600 {p}*，或者对它所在的目录 chmod 700"
    ))
}

/// 概况：存储位置、策略、数据量，以及还有什么要处理。`daemon` 见 [`write_locations`]。
pub(crate) fn print_status(
    out: &mut dyn std::io::Write,
    meta: &Meta,
    layer: &filestore_core::data::DataLayer,
    live: &locations::LiveLocations,
    daemon: bool,
) -> Result<(), Failure> {
    writeln!(out, "存储位置：").map_err(|e| e.to_string())?;
    write_locations(out, meta, layer, live, daemon)?;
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
        "数据：{} 个 object，{}，存下 {}（压缩之后，一份副本）；可用 {} / 总共 {}\
         （只算能接收新数据的存储位置，扣掉保留空间，同一个文件系统只算一次）",
        survey.objects.0,
        size_text(survey.objects.1),
        size_text(survey.stored_bytes),
        size_text(free),
        size_text(total)
    )
    .map_err(|e| e.to_string())?;
    if let Some(w) = exposed_text(meta) {
        writeln!(out, "注意：{w}").map_err(|e| e.to_string())?;
    }
    // 备用存储位置上的副本只说明，不算待处理：持久副本补齐之后自己会淘汰。
    let (fallback, fallback_bytes) = survey.fallback;
    if fallback > 0 {
        writeln!(
            out,
            "{fallback} 个 object（{}）有副本临时放在备用存储位置上：\
             持久副本补齐之后淘汰",
            size_text(fallback_bytes)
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
            "{text}：用 policy requirement set 或 policy set 去掉或换掉。持久副本要求里点名它的条目，剩下的凑得满份数的照常算达成，凑不满的、要求每个各一份的算未达成"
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
            "{undecodable} 个 object 的副本完好，但解不开，读不出来：运行 filestore check 看是哪些和原因。\
             先用 metadata check 看元数据库是否完好；是更新的版本写的就换用那个版本，不然只能从备份找回"
        ));
    }
    for s in &survey.short {
        // 按配置（都在线、可写）也凑不满时，调和补不齐：要先改设置或者添加存储位置。
        let how = if s.unfillable {
            let selectors = s.policy.durable_requirement.iter().map(|c| &c.selector);
            let hint = policy_store::pending_hint(selectors, &live.locations());
            let how = if hint.is_empty() {
                "先改持久副本要求（policy set、policy binding、policy requirement set），或者添加符合条件的存储位置、取消排空"
            } else {
                &hint
            };
            format!("按现在的存储位置，持久副本要求凑不满，maintain reconcile 补不齐：{how}")
        } else {
            "运行 maintain reconcile（存储位置都在线时才补得了）".to_string()
        };
        todo.push(format!(
            "{} 个 object（{}）的副本不足：{how}",
            s.object_count,
            size_text(s.bytes)
        ));
    }
    if survey.cache_only.0 > 0 {
        todo.push(format!(
            "{} 个 object（{}）只有缓存副本，还没有持久副本：运行 maintain reconcile",
            survey.cache_only.0,
            size_text(survey.cache_only.1)
        ));
    }
    let (protected, protected_bytes) = survey.protected_cache;
    if protected > 0 {
        todo.push(format!(
                    "{protected} 个 object（{}）靠缓存副本才达到保底份数（只有缓存副本的也算在内）：持久副本补够之前，这些缓存副本过期也不会淘汰",
                    size_text(protected_bytes)
                ));
    }
    let held = layer.recovery_hold().map_err(|e| e.to_string())?.is_some();
    for p in pending_lines(layer, meta, None)? {
        // 离线的那一行里已经说了等它上线；恢复后保护期间什么都不删。
        let what = match (held, p.offline) {
            (true, _) => "：恢复后保护解除之后才删",
            (_, true) => "",
            _ if p.problem.is_some() => "",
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
        let names = locations::names(meta).map_err(|e| e.to_string())?;
        for (loc, w) in &waits.at {
            todo.push(format!(
                "{} 份副本（到期的缓存副本、多余的副本）等 {} 上线、确认别的副本完好之后才删：接上它就会自动处理，用 maintain waiting list 查看",
                w.cache.0 + w.surplus.0,
                names.show(*loc)
            ));
        }
        for (loc, (a, needs)) in &waits.short {
            let needs: Vec<String> = needs.iter().map(|l| names.show(*l)).collect();
            todo.push(format!(
                "{} 触到了保留空间，那里有 {} 份副本（{}）可以删，要先等 {} 上线，现在腾不出来",
                names.show(*loc),
                a.0,
                size_text(a.1),
                needs.join("、")
            ));
        }
    }
    let unread = layer.unconfirmed().map_err(|e| e.to_string())?;
    if unread != Default::default() {
        todo.push(unread_text(
            &unread,
            &locations::names(meta).map_err(|e| e.to_string())?,
        ));
    }
    let pauses = layer.repair_pauses().map_err(|e| e.to_string())?;
    if !pauses.is_empty() {
        let names = locations::names(meta).map_err(|e| e.to_string())?;
        for p in pauses {
            let name = names.show(p.location);
            todo.push(format!(
                        "{name} 暂停了自动修复，它上面 {} 份丢失、{} 份损坏的副本没有隔离：修好路径或挂载之后运行 filestore check 重新检查；确认真的丢了，用 maintain resume-repair {name} 继续修复",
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

pub(crate) fn status(db: &Option<PathBuf>) -> Result<(), Failure> {
    let o = open_all(db, Need::Report)?;
    let mut out = std::io::stdout().lock();
    print_status(&mut out, &o.meta, &o.layer, &o.live, false)
}
