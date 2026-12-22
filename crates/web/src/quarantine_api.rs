//! 被隔离的副本的接口：列出，按用户的确认删除。

use std::collections::HashMap;

use filestore_core::data::{QuarantineReason, QuarantineSelection};
use filestore_core::locations;
use filestore_core::naming::path::files_of_blobs;
use filestore_core::storage::{LocationId, ObjectId};

use crate::http::{Request, Response};
use crate::{R, Services, bad, fs_err, json, need_post, param};

/// 列表最多给这么多份；合计仍然是全部的。
const LIST_LIMIT: usize = 200;

/// 被隔离的副本：全部的合计、各存储位置上的份数，以及最晚隔离的若干份。
///
/// 每一份的 `id` 是“object id:存储位置 id”，删除时原样传回。`bytes` 是文件占的空间，
/// 因为丢失而隔离的没有文件，是 null。`file` 是所属的文件（有硬链接时是其中一条路径，
/// `file_count` 是一共几条）；没有文件指向它时是 null。
pub(crate) fn list(svc: &Services) -> R {
    let list = svc.layer.quarantined_replicas(LIST_LIMIT).map_err(fs_err)?;
    let names: HashMap<LocationId, String> = locations::list(&svc.meta)
        .map_err(fs_err)?
        .into_iter()
        .map(|r| (r.id, r.name))
        .collect();
    let name = |id: LocationId| names.get(&id).cloned().unwrap_or_else(|| id.to_string());
    let blobs: Vec<_> = list.copies.iter().filter_map(|q| q.blob).collect();
    let files = files_of_blobs(&svc.meta, &blobs).map_err(fs_err)?;
    let copies = list
        .copies
        .iter()
        .map(|q| {
            let file = q.blob.and_then(|b| files.get(&b));
            json::object(&[
                ("id", json::string(&format!("{}:{}", q.object, q.location))),
                ("object_id", json::string(&q.object.to_string())),
                ("location", json::string(&name(q.location))),
                ("location_id", json::string(&q.location.to_string())),
                (
                    "file",
                    file.map_or("null".into(), |f| json::string(&f.path)),
                ),
                ("file_count", file.map_or(0, |f| f.count).to_string()),
                ("reason", json::string(q.reason.name())),
                (
                    "bytes",
                    json::opt_u64((q.reason == QuarantineReason::Corrupt).then_some(q.size)),
                ),
                ("at", q.at.to_string()),
                ("refill", json::string(q.refill.name())),
            ])
        })
        .collect();
    let t = &list.totals;
    let by_location = t
        .by_location
        .iter()
        .map(|(id, at)| {
            json::object(&[
                ("location", json::string(&name(*id))),
                ("location_id", json::string(&id.to_string())),
                ("count", at.count.to_string()),
                ("bytes", at.bytes.to_string()),
            ])
        })
        .collect();
    Ok(Response::json(
        200,
        json::object(&[
            ("count", t.count.to_string()),
            ("bytes", t.bytes.to_string()),
            ("missing_count", t.missing_count.to_string()),
            ("blocked_count", t.blocked_count.to_string()),
            ("latest_at", json::opt_u64(t.latest_at)),
            ("locations", json::array(by_location)),
            ("copies", json::array(copies)),
        ]),
    ))
}

/// 删除被隔离的副本。`ids` 是逗号分隔的若干个列表里的 `id`；或者 `all`（全部），这时
/// `until` 必须给：只删这个时间（毫秒）及之前隔离的，也就是调用方看到过的那些。
/// `location` 可以把“全部”限定在一个存储位置上。
pub(crate) fn delete(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let which = if req.query.contains_key("all") {
        let until: u64 = param(req, "until")?
            .parse()
            .map_err(|_| bad("until 要是毫秒时间戳"))?;
        let location = match req.query.get("location") {
            Some(name) => Some(
                locations::list(&svc.meta)
                    .map_err(fs_err)?
                    .into_iter()
                    .find(|r| r.name == *name)
                    .map(|r| r.id)
                    .ok_or_else(|| (404, format!("没有名为 {name} 的存储位置")))?,
            ),
            None => None,
        };
        QuarantineSelection::All {
            location,
            until: Some(until),
        }
    } else {
        let mut ids = Vec::new();
        for id in param(req, "ids")?.split(',').filter(|s| !s.is_empty()) {
            let parsed = id
                .split_once(':')
                .and_then(|(o, l)| Some((ObjectId::parse(o)?, LocationId::parse(l)?)));
            ids.push(parsed.ok_or_else(|| bad(format!("认不出的 id：{id}")))?);
        }
        if ids.is_empty() {
            return Err(bad("没有指定要删除哪些"));
        }
        QuarantineSelection::These(ids)
    };
    let done = svc.layer.delete_quarantined(&which).map_err(fs_err)?;
    if done.count > 0 {
        svc.events.push(format!(
            "删除了 {} 份被隔离的副本：{} 份的文件交给回收，{} 份只删了记录",
            done.count,
            done.files,
            done.count - done.files
        ));
    }
    Ok(Response::json(
        200,
        json::object(&[
            ("deleted", done.count.to_string()),
            ("files", done.files.to_string()),
            ("bytes", done.bytes.to_string()),
            ("kept", done.kept.to_string()),
        ]),
    ))
}
