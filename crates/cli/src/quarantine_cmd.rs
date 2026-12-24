//! 被隔离的副本：`maintain quarantine …`，列出来，删掉。

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::reserve::size_text;

use crate::cli::*;
use crate::time_text::elapsed;

/// 列出最多这么多份被隔离的副本；合计仍然是全部的。
const QUARANTINE_LIST_LIMIT: usize = 1000;

pub(crate) fn quarantine(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    cmd: QuarantineCommand,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    use filestore_core::data::{QuarantineReason, QuarantineSelection, Refill};
    use filestore_core::storage::ObjectId;
    let gone = |e: std::io::Error| e.to_string();
    let names = locations::names(meta).map_err(|e| e.to_string())?;
    let id_of = |name: &str| {
        let found = locations::by_name(meta, name).map_err(|e| e.to_string())?;
        Ok::<_, Failure>(found.id)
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
            writeln!(out, "被隔离的副本 {} 份，文件占用 {}；其中丢失的 {} 份没有文件，{} 份要删除后才能在原处补一份",
                t.count, size_text(t.bytes), t.missing_count, t.blocked_count).map_err(gone)?;
            for (id, at) in &t.by_location {
                writeln!(
                    out,
                    "  {}：{} 份，{}",
                    names.show(*id),
                    at.count,
                    size_text(at.bytes)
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
                    names.show(q.location),
                    match q.reason {
                        QuarantineReason::Corrupt => format!("损坏 {}", size_text(q.size)),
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
                            "{}{count} 份被隔离的副本（文件占用 {}）",
                            on.map_or(String::new(), |n| format!("{n} 上的 ")),
                            size_text(bytes)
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
                "已删除 {} 份被隔离的副本：{} 个文件（{}）交给待删除，{} 份只删了记录",
                done.count,
                done.files,
                size_text(done.bytes),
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
