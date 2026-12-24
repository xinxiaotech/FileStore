//! 改动存储位置之前的预览（见 [`filestore_core::location_preview`]）。只读，都是 GET，取消除外。
//!
//! 副本很多时要算几秒：请求带着自己起的 `id` 时，算的期间可以用它问进度、取消。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use filestore_core::location_preview::{
    Amount, LocationChange, LocationPreview, Loss, Progress, preview,
};

use crate::http::{Request, Response};
use crate::json::strings;
use crate::location_api::tags_param;
use crate::params::{flag, need_post, param};
use crate::reply::{R, bad, fs_err};
use crate::{Services, json};

/// 正在算的一次预览。
#[derive(Default)]
struct Running {
    /// 在排队：别的预览还没有算完。
    queued: AtomicBool,
    done: AtomicUsize,
    total: AtomicUsize,
    cancelled: AtomicBool,
}

/// 正在算的预览，按请求自己起的 `id`。
#[derive(Default)]
pub struct Previews(Mutex<BTreeMap<String, Arc<Running>>>);

impl Previews {
    fn list(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Arc<Running>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 算完（或失败）时从登记里去掉。
struct Registered<'a>(&'a Previews, String);

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.0.list().remove(&self.1);
    }
}

/// `GET /api/location/preview?name=…&change=drain|tags|enable|remove`：`drain` 可以带
/// `no_fallback=1`，`tags` 要带 `tags`（写法和设置标签一样）。
pub(crate) fn get(svc: &Services, req: &Request) -> R {
    let no_fallback = flag(req, "no_fallback")?;
    let change = match param(req, "change")? {
        "drain" => LocationChange::Drain {
            fallback: !no_fallback,
        },
        "tags" => LocationChange::Tags(tags_param(req)?),
        "enable" => LocationChange::Enable,
        "remove" => LocationChange::Remove,
        other => {
            return Err(bad(format!(
                "change 只能是 drain、tags、enable、remove：{other}"
            )));
        }
    };
    if no_fallback && !matches!(change, LocationChange::Drain { .. }) {
        return Err(bad("no_fallback 只能和 change=drain 一起用"));
    }
    let running = Arc::new(Running::default());
    let _registered = match req.query.get("id") {
        Some(id) => {
            let mut list = svc.location_previews.list();
            if list.contains_key(id) {
                return Err(bad("这个 id 的预览还在算，换一个 id"));
            }
            list.insert(id.clone(), running.clone());
            Some(Registered(&svc.location_previews, id.clone()))
        }
        None => None,
    };
    // 命令行可能刚改过记录，或者刚添加了它。
    let drivers: std::sync::Arc<dyn filestore_core::storage::DriverSource> = svc.drivers.clone();
    svc.live.attach_added(&svc.layer, &drivers);
    svc.live.invalidate();
    let changes = [change];
    let p = preview(&svc.layer, param(req, "name")?, &changes, &mut |at| {
        if let Progress::Looked { done, total } = at {
            running.done.store(done, Ordering::Relaxed);
            running.total.store(total, Ordering::Relaxed);
        }
        running
            .queued
            .store(at == Progress::Queued, Ordering::Relaxed);
        // 页面关掉了：没有人等结果，不接着算。
        !running.cancelled.load(Ordering::Relaxed) && !req.abandoned()
    })
    .map_err(fs_err)?
    .ok_or((409, "预览被取消了".to_string()))?;
    Ok(Response::json(200, preview_json(&p)))
}

/// `GET /api/location/preview/progress?id=…`：是不是还在排队（一次只算一个预览），看过几个 object、
/// 一共几个。没有这个预览（还没收到、已经算完）时是 null。
pub(crate) fn progress(svc: &Services, req: &Request) -> R {
    let running = svc.location_previews.list().get(param(req, "id")?).cloned();
    let body = running.map_or("null".into(), |r| {
        json::object(&[
            ("queued", r.queued.load(Ordering::Relaxed).to_string()),
            ("done", r.done.load(Ordering::Relaxed).to_string()),
            ("total", r.total.load(Ordering::Relaxed).to_string()),
        ])
    });
    Ok(Response::json(200, body))
}

/// `POST /api/location/preview/cancel?id=…`：不用再算了；已经算完的什么也不做。
pub(crate) fn cancel(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    if let Some(r) = svc.location_previews.list().get(param(req, "id")?) {
        r.cancelled.store(true, Ordering::Relaxed);
    }
    Ok(crate::reply::ok())
}

fn amount(a: &Amount) -> [(&'static str, String); 2] {
    [
        ("count", a.count.to_string()),
        ("bytes", a.bytes.to_string()),
    ]
}

fn with_amount(a: &Amount, more: Vec<(&'static str, String)>) -> String {
    json::object(&[more, amount(a).to_vec()].concat())
}

fn loss_json(l: &Loss) -> String {
    with_amount(
        &l.objects,
        vec![
            ("file_count", l.files.to_string()),
            ("orphan_blob_count", l.orphan_blobs.to_string()),
            // 其中一些文件，最多 20 个。
            ("paths", strings(&l.paths)),
            // 剩下的副本在哪些现在读不到的存储位置上；真的丢失的是空的。
            ("at", strings(&l.at)),
        ],
    )
}

fn preview_json(p: &LocationPreview) -> String {
    let routes = p.routes.iter().map(|r| {
        let ends = vec![("from", json::string(&r.from)), ("to", json::string(&r.to))];
        with_amount(&r.amount, ends)
    });
    let targets = p.targets.iter().map(|t| {
        let more = vec![
            ("location", json::string(&t.location)),
            // 现在扣掉保留空间还能放多少；不知道时是 null。
            ("room", json::opt_u64(t.room)),
        ];
        with_amount(&t.placed, more)
    });
    let from = p
        .reclaim_from
        .iter()
        .map(|(l, a)| with_amount(a, vec![("location", json::string(l))]));
    let stuck = p.stuck.iter().map(|s| {
        let more = vec![
            ("why", json::string(s.why.code())),
            ("text", json::string(&s.reason(&p.targets))),
            ("at", strings(&s.at)),
            ("named_by", strings(&s.named_by)),
        ];
        with_amount(&s.amount, more)
    });
    json::object(&[
        ("checked_count", p.checked.to_string()),
        ("copy", with_amount(&p.copy, vec![])),
        ("routes", json::array(routes.collect())),
        ("to_fallback", with_amount(&p.to_fallback, vec![])),
        ("targets", json::array(targets.collect())),
        ("reclaim", with_amount(&p.reclaim, vec![])),
        ("reclaim_from", json::array(from.collect())),
        // 排空时是搬不走的副本，别的改动是会缺副本的 object；`text` 是原因。
        ("stuck", json::array(stuck.collect())),
        ("fewer", crate::policy_api::fewer_json(p.fewer.as_ref())),
        ("later", crate::policy_api::later_json(p.later.as_ref())),
        ("below_policy_file_count", p.files_below_policy.to_string()),
        ("below_min_file_count", p.files_below_min.to_string()),
        ("lost", loss_json(&p.lost)),
        ("unreadable", loss_json(&p.unreadable)),
        // 现在就没有好的副本、这里有被隔离的副本的：移除之后这里的也不再记着。
        ("quarantined_only", loss_json(&p.quarantined)),
        // 强制移除时确认看过上面三种，原样带回去。
        ("confirm", json::string(&p.loss_digest.to_string())),
        ("named_by", strings(&p.named_by)),
        // 启用、改标签之后它现在还是放不了新副本的原因；放得了是 null。
        ("cannot_write", json::opt_string(p.cannot_write)),
        // 强制移除、放置设置读不懂时是原因：这时只有上面三种读不到的是算出来的；别的时候是 null。
        (
            "settings_unreadable",
            json::opt_string(p.settings_unreadable.as_deref()),
        ),
    ])
}
