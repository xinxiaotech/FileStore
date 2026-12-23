//! 元数据库快照的接口（设置页）：设置、最近一次的结果、下一次的时间、各存储位置上的快照。
//! 现在做一份走任务接口（`/api/tasks/start?task=snapshot`）。

use filestore_core::snapshot::{self, Every, SnapshotReport};
use filestore_core::tasks::Kind;

use crate::http::{Request, Response};
use crate::{R, Services, bad, flag, fs_err, json, need_post};

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn reasons(v: &[(String, String)]) -> String {
    json::array(
        v.iter()
            .map(|(l, r)| {
                json::object(&[("location", json::string(l)), ("reason", json::string(r))])
            })
            .collect(),
    )
}

fn report_json(r: &SnapshotReport) -> String {
    json::object(&[
        ("at", r.at_ms.to_string()),
        ("name", json::string(&r.name)),
        ("size", r.size.to_string()),
        (
            "written",
            json::array(r.written.iter().map(|n| json::string(n)).collect()),
        ),
        (
            "unchanged",
            json::array(r.unchanged.iter().map(|n| json::string(n)).collect()),
        ),
        (
            "recent",
            json::array(r.recent.iter().map(|n| json::string(n)).collect()),
        ),
        ("skipped", reasons(&r.skipped)),
        ("failed", reasons(&r.failed)),
        ("pruned", r.pruned.to_string()),
        (
            "newer",
            json::array(
                r.newer
                    .iter()
                    .map(|(l, n)| {
                        json::object(&[("location", json::string(l)), ("count", n.to_string())])
                    })
                    .collect(),
            ),
        ),
        ("cancelled", r.cancelled.to_string()),
        ("error", json::opt_string(r.error.as_deref())),
    ])
}

/// 整体状态里的快照情况（JSON）：间隔（毫秒，0 是不定期做）和最近一次成功的时间。概览据此判断元数据库
/// 有没有近期的拷贝；读不出时是 null。
pub(crate) fn brief_json(svc: &Services) -> String {
    match (snapshot::every(&svc.meta), snapshot::last(&svc.meta)) {
        (Ok((every, _)), Ok((_, last_ok))) => json::object(&[
            ("every", every.api_ms().to_string()),
            ("last_ok", json::opt_u64(last_ok)),
        ]),
        _ => "null".into(),
    }
}

/// `/api/metadata/snapshots`（GET）：间隔（毫秒，0 是不定期做）和保留份数、是不是内置默认、
/// 内置默认的值、文件系统 id、最近一次的结果和最近一次成功的时间、下一次的时间（不定期做、
/// 还没有存储位置时是 null，已经到期的写成现在）、是不是正在做或排着，以及各存储位置上这个文件系统的快照
/// （份数、最新一份的时间；读不出时是原因）。
pub(crate) fn snapshots(svc: &Services, _req: &Request) -> R {
    let meta = &svc.meta;
    let (every, every_builtin) = snapshot::every(meta).map_err(fs_err)?;
    let (keep, keep_builtin) = snapshot::keep(meta).map_err(fs_err)?;
    let (last, last_ok) = snapshot::last(meta).map_err(fs_err)?;
    let now = now_ms();
    let next = snapshot::due_at(&svc.layer)
        .map_err(fs_err)?
        .filter(|_| filestore_core::snapshot::wanted(&*svc.live))
        .map(|t| t.max(now));
    let running = svc.tasks.running().iter().any(|t| t.kind == Kind::Snapshot)
        || svc.tasks.queued().iter().any(|q| q.kind == Kind::Snapshot);
    let locations = snapshot::list(&svc.layer)
        .map_err(fs_err)?
        .into_iter()
        .map(|l| {
            let (count, newest, error) = match &l.snapshots {
                Ok(v) => (v.len(), v.first().map(|s| s.at_ms), None),
                Err(e) => (0, None, Some(e.as_str())),
            };
            json::object(&[
                ("location", json::string(&l.location)),
                ("count", count.to_string()),
                ("newest", json::opt_u64(newest)),
                ("error", json::opt_string(error)),
            ])
        })
        .collect();
    Ok(Response::json(
        200,
        json::object(&[
            ("every", every.api_ms().to_string()),
            ("every_builtin", every_builtin.to_string()),
            ("keep", keep.to_string()),
            ("keep_builtin", keep_builtin.to_string()),
            (
                "builtin_every",
                snapshot::BUILTIN_EVERY.api_ms().to_string(),
            ),
            ("builtin_keep", snapshot::BUILTIN_KEEP.to_string()),
            ("fs_id", json::string(&meta.fs_id().map_err(fs_err)?)),
            ("last", last.as_ref().map_or("null".into(), report_json)),
            ("last_ok", json::opt_u64(last_ok)),
            ("next", json::opt_u64(next)),
            ("running", running.to_string()),
            ("locations", json::array(locations)),
        ]),
    ))
}

/// `/api/metadata/snapshot/settings`（POST）：`every`（毫秒，0 是不定期做，至少 1 小时、整小时）或
/// `every_builtin=1`；`keep`（1 到 1000）或 `keep_builtin=1`。至少给一项，两项各自可以不给
/// （不给的不改）；同一项两种写法都给的拒绝。先检查完再保存，不会只改了一半。
pub(crate) fn settings(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let every = match (req.query.get("every"), flag(req, "every_builtin")?) {
        (Some(_), true) => return Err(bad("every 和 every_builtin 只能给一个")),
        (Some(v), false) => {
            let ms: u64 = v
                .parse()
                .map_err(|_| bad("every 要是毫秒数（0 表示不定期做）"))?;
            Some(Some(Every::from_api_ms(ms).map_err(bad)?))
        }
        (None, true) => Some(None),
        (None, false) => None,
    };
    let keep = match (req.query.get("keep"), flag(req, "keep_builtin")?) {
        (Some(_), true) => return Err(bad("keep 和 keep_builtin 只能给一个")),
        (Some(v), false) => {
            let n: usize = v.parse().map_err(|_| bad("keep 要是整数"))?;
            if !(1..=snapshot::MAX_KEEP).contains(&n) {
                return Err(bad(format!("keep 要在 1 到 {} 之间", snapshot::MAX_KEEP)));
            }
            Some(Some(n))
        }
        (None, true) => Some(None),
        (None, false) => None,
    };
    if every.is_none() && keep.is_none() {
        return Err(bad("要给 every、every_builtin、keep 或 keep_builtin"));
    }
    if let Some(e) = every {
        snapshot::set_every(&svc.meta, e).map_err(fs_err)?;
    }
    if let Some(k) = keep {
        snapshot::set_keep(&svc.meta, k).map_err(fs_err)?;
    }
    snapshots(svc, req)
}
