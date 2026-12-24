//! `check`：核对副本，写出检查报告。

use std::path::PathBuf;

use filestore_core::locations;
use filestore_core::meta::Meta;

use crate::cli::*;
use crate::maintain_cmd::reconcile_and_repair;
use crate::open::*;
use crate::status_cmd::hold_text;

pub(crate) fn check(db: &Option<PathBuf>) -> Result<(), Failure> {
    let o = open_all(db, Need::Data)?;
    let r = o.layer.check().map_err(|e| e.to_string())?;
    let mut out = std::io::stdout().lock();
    write_check_report(&mut out, &o.layer, &o.meta, &r)?;
    // 修复改动了副本表：马上调和，补齐被隔离的、移除恢复之后多出来的。
    if r.changed_replicas() {
        reconcile_and_repair(&o.layer, &o.meta, "调和：", &mut out)?;
    }
    failed_check(&r)
}

/// 检查发现有读不出来的数据时，命令失败。
pub(crate) fn failed_check(r: &filestore_core::data::CheckReport) -> Result<(), Failure> {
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
pub(crate) const LOST: &str = "有 object 的所有副本都已丢失";

/// 一次检查的结果：数量、有问题的副本和丢失的 object、隔离和恢复了什么，以及暂停了自动修复的
/// 存储位置。直接执行和交给常驻进程执行的都这样写。
pub(crate) fn write_check_report(
    out: &mut dyn std::io::Write,
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    r: &filestore_core::data::CheckReport,
) -> Result<(), Failure> {
    let names = locations::names(meta).map_err(|e| e.to_string())?;
    let mut lines = vec![format!(
        "核对 {} 份副本{}：丢失 {}，损坏 {}，读不到 {}，数据已丢失的 object {}，已隔离 {}",
        r.checked,
        r.earlier_note(),
        r.missing.len(),
        r.corrupt.len(),
        r.unreachable,
        r.lost.len(),
        r.quarantined_count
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
        Some(filestore_core::data::HoldOutcome::Released) => {
            lines.push("恢复之后的检查查过了全部存储位置：恢复后保护解除".into());
        }
        Some(filestore_core::data::HoldOutcome::Waiting(_)) => lines.extend(hold_text(meta)?),
        None => {}
    }
    if r.quarantined_count > 0 {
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
        let name = names.show(p.location);
        lines.push(format!(
            "{name} 一次丢失了大量副本，已暂停对它的自动修复：它上面 {} 份丢失、{} 份损坏的副本没有隔离，\
             这些 object 也不因为那里丢失而判为丢失。多半是路径或挂载出了问题：修好之后重新检查；\
             确认真的丢了，用 maintain resume-repair {name} 继续修复",
            p.missing, p.corrupt
        ));
    }
    for l in lines {
        writeln!(out, "{l}").map_err(|e| e.to_string())?;
    }
    Ok(())
}
