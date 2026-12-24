//! 存储位置测速：开始，和存储位置列表里带着的上次测速、正在测的进度。

use filestore_core::benchmark::{self, BenchmarkResult, Range};
use filestore_core::storage::LocationId;
use filestore_core::tasks::Kind;

use crate::http::Request;
use crate::json::strings;
use crate::params::{flag, need_post, param};
use crate::reply::{R, fs_err};
use crate::{Services, json, tasks_api};

/// `POST /api/location/benchmark?name=…`：作为后台任务开始，立刻返回它的编号；取消、暂停用任务的
/// 接口。在网络上的（列表里 `network` 是真）要带 `accept_traffic=1`，说明用户知道会占用多少流量。
pub(crate) fn start(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let name = param(req, "name")?;
    let accept = flag(req, "accept_traffic")?;
    benchmark::submit(&svc.tasks, &svc.layer, &svc.live, &svc.events, name, accept)
        .map(tasks_api::submitted_json)
        .map_err(fs_err)
}

fn range_json(r: &Range) -> String {
    json::object(&[("low", r.lo.to_string()), ("high", r.hi.to_string())])
}

fn result_json(r: &BenchmarkResult) -> String {
    let s = &r.speeds;
    json::object(&[
        ("at", r.at_ms.to_string()),
        ("round_count", r.rounds.to_string()),
        // 每秒字节数。
        ("write", range_json(&s.write)),
        ("read", range_json(&s.read)),
        // 每秒个数。
        ("small_write", range_json(&s.small_write)),
        // 每个多少毫秒。
        ("small_read_ms", range_json(&s.small_read_ms)),
        ("verdict", json::string(s.verdict())),
        ("notes", strings(&r.notes())),
    ])
}

/// 列表里一个存储位置的 `benchmark`：`last` 上次的结果；`running` 正在测或排着的任务；`blocked`
/// 现在不能测的原因；`max_bytes` 最多写入多少（读出的也这么多）；`network` 是真时要先问用户。
pub(crate) fn of_location(svc: &Services, id: LocationId, name: &str) -> String {
    let mine = |kind: Kind, target: &Option<String>| {
        kind == Kind::Benchmark && target.as_deref() == Some(name)
    };
    let running = svc
        .tasks
        .running()
        .iter()
        .find(|t| mine(t.kind, &t.target))
        .map(|t| {
            json::object(&[
                ("id", t.id.to_string()),
                ("queued", "false".into()),
                ("done", t.done().to_string()),
                ("total", t.total().to_string()),
                ("paused", t.paused().to_string()),
                ("cancelling", t.cancelling().to_string()),
            ])
        });
    let running = running.or_else(|| {
        let queued = svc.tasks.queued();
        let q = queued.iter().find(|q| mine(q.kind, &q.target))?;
        Some(json::object(&[
            ("id", q.id.to_string()),
            ("queued", "true".into()),
            ("done", "0".into()),
            ("total", "0".into()),
            ("paused", "false".into()),
            ("cancelling", "false".into()),
        ]))
    });
    let plan = benchmark::plan(&svc.live, id);
    let last = benchmark::last(&svc.meta, id).ok().flatten();
    json::object(&[
        ("last", last.map_or("null".into(), |r| result_json(&r))),
        ("running", running.unwrap_or_else(|| "null".into())),
        ("blocked", json::opt_string(plan.blocked.as_deref())),
        ("max_bytes", plan.max_bytes.to_string()),
        ("network", plan.network.to_string()),
    ])
}
