//! 删副本前的核对：确认有效期的设置，等待确认的副本，不等了直接删。

use std::collections::HashMap;

use filestore_core::confirm_window;
use filestore_core::data::{CHANGED, DropWaiting, WaitingAt};
use filestore_core::digest::Digest;
use filestore_core::locations;
use filestore_core::naming::path::files_of_blobs;
use filestore_core::storage::LocationId;
use filestore_core::tasks::{Kind, Origin, Report};

use crate::http::{Request, Response};
use crate::{R, Services, bad, counts, flag, fs_err, json, need_post, param};

/// `/api/fs/confirm-window`：查看（GET）或设置（POST，`ms`，0 是每次都重读；或 `builtin=1` 改回内置
/// 默认）确认有效期。回答里带上是不是用户设的、内置默认和上限。
pub(crate) fn window(svc: &Services, req: &Request) -> R {
    if req.method == "POST" {
        let ms = if flag(req, "builtin")? {
            None
        } else {
            let ms: u64 = param(req, "ms")?
                .parse()
                .map_err(|_| bad("ms 要是毫秒数（0 表示每次都重读）"))?;
            if ms > confirm_window::MAX_MS {
                return Err(bad("最长 30 天"));
            }
            Some(ms)
        };
        confirm_window::set(&svc.meta, ms).map_err(fs_err)?;
    }
    let (ms, own) = confirm_window::get(&svc.meta).map_err(fs_err)?;
    Ok(Response::json(
        200,
        json::object(&[
            ("ms", ms.to_string()),
            ("set", own.to_string()),
            ("builtin", confirm_window::BUILTIN_MS.to_string()),
            ("max", confirm_window::MAX_MS.to_string()),
        ]),
    ))
}

/// `/api/waiting`：等待确认的副本，按在等哪个存储位置。每个里 `cache`、`surplus` 是两类各多少，
/// `batch` 是只等它的那一批（可以选不等），`confirm` 是那一批的摘要，开始删时原样带回。`short` 是触到
/// 保留空间的存储位置上有多少在等。`unread` 是别的副本读不出来、因而没有删的：几个 object、多大，
/// `at` 是读不出来的副本在哪里，`too_many` 是读不出来的太多、暂时不再读的存储位置。和别的份数一样留着再用一会儿；`fresh=1` 时现数。
pub(crate) fn waiting(svc: &Services, req: &Request) -> R {
    let waits = counts::waits(svc, flag(req, "fresh")?).ok_or_else(crate::uncounted)?;
    let names: HashMap<LocationId, String> = locations::list(&svc.meta)
        .map_err(fs_err)?
        .into_iter()
        .map(|r| (r.id, r.name))
        .collect();
    let name = |id: &LocationId| json::string(names.get(id).map_or("已移除的存储位置", |n| n));
    let amount = |(count, bytes): (usize, u64)| {
        json::object(&[("count", count.to_string()), ("bytes", bytes.to_string())])
    };
    let (waits, unread, at_ms) = (&waits.value.0, &waits.value.1, waits.at_ms);
    let listed = waits.at.values().flat_map(|w| &w.listed).copied();
    let listed: Vec<_> = listed.collect();
    let files = files_of_blobs(&svc.meta, &listed).map_err(fs_err)?;
    let on = |id: &LocationId, a: (usize, u64)| {
        json::object(&[
            ("location", name(id)),
            ("count", a.0.to_string()),
            ("bytes", a.1.to_string()),
        ])
    };
    let one = |(id, w): (&LocationId, &WaitingAt)| {
        let mut paths: Vec<&str> = w
            .listed
            .iter()
            .filter_map(|b| files.get(b).map(|f| f.path.as_str()))
            .collect();
        paths.sort_unstable();
        let [cache, surplus, both] = w.batch.only_there;
        json::object(&[
            ("location", name(id)),
            ("location_id", json::string(&id.to_string())),
            ("cache", amount(w.cache)),
            ("surplus", amount(w.surplus)),
            ("with_others", amount(w.with_others)),
            ("others", json::array(w.others.iter().map(name).collect())),
            (
                "on",
                json::array(w.on.iter().map(|(l, a)| on(l, *a)).collect()),
            ),
            ("file_count", w.files.to_string()),
            (
                "files",
                json::array(paths.into_iter().map(json::string).collect()),
            ),
            (
                "batch",
                json::object(&[
                    ("cache", amount(w.batch.cache)),
                    ("surplus", amount(w.batch.surplus)),
                    ("only_there_cache", cache.to_string()),
                    ("only_there_surplus", surplus.to_string()),
                    ("only_there_both", both.to_string()),
                    ("confirm", json::string(&w.batch.digest.to_string())),
                ]),
            ),
        ])
    };
    let short = waits.short.iter().map(|(id, (a, needs))| {
        json::object(&[
            ("location", name(id)),
            ("count", a.0.to_string()),
            ("bytes", a.1.to_string()),
            ("waiting_for", json::array(needs.iter().map(name).collect())),
        ])
    });
    let unread_at = unread
        .at
        .iter()
        .map(|(id, n)| json::object(&[("location", name(id)), ("count", n.to_string())]));
    Ok(Response::json(
        200,
        json::object(&[
            ("counted_at", at_ms.to_string()),
            ("locations", json::array(waits.at.iter().map(one).collect())),
            ("short", json::array(short.collect())),
            (
                "unread",
                json::object(&[
                    ("count", unread.objects.to_string()),
                    ("bytes", unread.bytes.to_string()),
                    ("at", json::array(unread_at.collect())),
                    (
                        "too_many",
                        json::array(unread.too_many.iter().map(name).collect()),
                    ),
                ]),
            ),
        ]),
    ))
}

/// `/api/waiting/drop`：不等 `location` 上线，把看过的那一批删掉。`cache=1`、`surplus=1` 说删哪几类，
/// `confirm` 是 `/api/waiting` 给的那一批的摘要；和现在的不一样时回答 409，请用户重新看。立刻返回任务
/// 编号。
pub(crate) fn drop_waiting(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let name = param(req, "location")?.to_string();
    let location = locations::list(&svc.meta)
        .map_err(fs_err)?
        .into_iter()
        .find(|l| l.name == name)
        .map(|l| l.id)
        .ok_or_else(|| (404, format!("没有名为 {name} 的存储位置")))?;
    // 界面上看得到各种勾法删完会怎样，带回的是整批的摘要。
    let shown = Digest::parse(param(req, "confirm")?)
        .ok_or_else(|| bad("confirm 要照抄 /api/waiting 给的"))?;
    let (cache, surplus) = (flag(req, "cache")?, flag(req, "surplus")?);
    let what = DropWaiting {
        location,
        cache,
        surplus,
        confirm: shown.for_kinds(cache, surplus),
    };
    if !what.cache && !what.surplus {
        return Err(bad("没有说要删哪一类"));
    }
    let now = counts::waits(svc, true).ok_or_else(crate::uncounted)?;
    let batch = now.value.0.at.get(&location).map(|w| w.batch.digest);
    if batch != Some(shown) {
        return Err((409, CHANGED.into()));
    }
    let (layer, events) = (svc.layer.clone(), svc.events.clone());
    let submitted = svc.tasks.submit(
        Kind::DropWaiting,
        Origin::Manual,
        Some(name.clone()),
        Box::new(move |task| {
            let result = layer
                .drop_waiting_with(&what, &mut |done, total| task.progress(done, total))
                .map(Report::DropWaiting);
            events.push(match &result {
                Ok(r) => format!("{name}：{}", r.message()),
                Err(e) => format!("不等 {name} 直接删失败：{e}"),
            });
            result
        }),
    );
    Ok(crate::tasks_api::submitted_json(submitted))
}
