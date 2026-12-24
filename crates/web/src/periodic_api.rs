//! 定期检查的设置：整个文件系统的周期（任务页）和存储位置自己的周期（存储位置详情）。
//!
//! 周期在接口里写成毫秒数，0 表示不定期检查。

use filestore_core::locations;
use filestore_core::maintenance::MaintenanceOptions;
use filestore_core::periodic::{self, CheckEvery};
use filestore_core::tasks::Kind;

use crate::http::{Request, Response};
use crate::params::{flag, need_post, param};
use crate::reply::{R, bad, fs_err};
use crate::{Services, json};

/// `every`（毫秒，0 是不定期检查）。
fn every_param(req: &Request) -> Result<CheckEvery, (u16, String)> {
    let ms: u64 = param(req, "every")?
        .parse()
        .map_err(|_| bad("every 要是毫秒数（0 表示不定期检查）"))?;
    if ms != 0 && ms < periodic::MIN_MS {
        return Err(bad("周期至少 1 天（两轮定期检查之间本来就至少隔一天）"));
    }
    Ok(CheckEvery::from_api_ms(ms))
}

/// `/api/periodic-check`：查看（GET）或设置（POST，`every`，或 `builtin=1` 改回内置默认）
/// 整个文件系统的周期。回答里带上现在的设置（没有设置是 null）、内置默认、在线的存储位置上
/// 到期的副本有几份多大（下一轮要读的数据量）、离线的存储位置上到期的份数、下一轮的时间、
/// 两轮之间至少隔多久，以及上一轮做完的结果。
pub(crate) fn periodic(svc: &Services, req: &Request) -> R {
    if req.method == "POST" {
        let setting = if flag(req, "builtin")? {
            None
        } else {
            Some(every_param(req)?)
        };
        periodic::set_global(&svc.meta, setting).map_err(fs_err)?;
    }
    let global = periodic::global(&svc.meta).map_err(fs_err)?;
    let due = svc.layer.periodic_due().map_err(fs_err)?;
    // 维护循环记下的下一轮（算上两轮之间的间隔）；它还没算过时按到期的时间。
    let next_at = svc
        .tasks
        .schedules()
        .into_iter()
        .find(|s| s.kind == Kind::PeriodicCheck)
        .map(|s| s.next_at_ms)
        .or(due.next_at)
        .filter(|_| due.next_at.is_some());
    let last = svc.layer.last_periodic_check().map_err(fs_err)?;
    Ok(Response::json(
        200,
        json::object(&[
            ("setting", json::opt_u64(global.map(|g| g.api_ms()))),
            ("builtin", periodic::BUILTIN.api_ms().to_string()),
            ("due_count", due.count.to_string()),
            ("due_bytes", due.bytes.to_string()),
            ("offline_due_count", due.offline_count.to_string()),
            ("next_at", json::opt_u64(next_at)),
            (
                "gap",
                (MaintenanceOptions::default().periodic_gap.as_millis() as u64).to_string(),
            ),
            ("last", crate::tasks_api::check_json(svc, last)?),
        ]),
    ))
}

/// `/api/location/check-every`：设置存储位置自己的周期：`name` 加 `every`，或 `inherit=1`
/// 改回用整个文件系统的设置。
pub(crate) fn location(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let setting = if flag(req, "inherit")? {
        None
    } else {
        Some(every_param(req)?)
    };
    locations::set_check_every(&svc.meta, param(req, "name")?, setting).map_err(fs_err)?;
    Ok(crate::reply::ok())
}
