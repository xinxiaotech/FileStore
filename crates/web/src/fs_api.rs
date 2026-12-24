//! 整个文件系统的设置：保留空间、压缩。

use filestore_core::reserve::Reserve;

use crate::http::{Request, Response};
use crate::params::{flag, param, reserve_param};
use crate::reply::{R, bad, fs_err};
use crate::{Services, json};

/// 一层保留空间的设置：`{"bytes": 字节数或 null, "percent": 百分比或 null}`。
pub(crate) fn reserve_json(r: &Reserve) -> String {
    json::object(&[
        ("bytes", json::opt_u64(r.bytes)),
        (
            "percent",
            r.percent.map_or("null".into(), |p| p.to_string()),
        ),
    ])
}

/// `/api/fs/reserve`：整个文件系统的保留空间，查看（GET）或设置（POST）。
pub(crate) fn reserve(svc: &Services, req: &Request) -> R {
    if req.method == "POST" {
        // builtin=1：去掉整个文件系统的设置，用内置默认。
        let setting = if flag(req, "builtin")? {
            None
        } else {
            Some(reserve_param(req)?)
        };
        filestore_core::reserve::set_global(&svc.meta, setting).map_err(fs_err)?;
        svc.live.invalidate();
    }
    let global = filestore_core::reserve::global(&svc.meta).map_err(fs_err)?;
    Ok(Response::json(
        200,
        json::object(&[
            (
                "setting",
                global.map_or("null".into(), |r| reserve_json(&r)),
            ),
            (
                "builtin",
                reserve_json(&filestore_core::reserve::BUILTIN_RESERVE),
            ),
        ]),
    ))
}

/// 压缩的总开关：查看（GET）或设置（POST，`state` 是 on 或 off；或 `builtin=1` 改回内置默认）。
pub(crate) fn compression(svc: &Services, req: &Request) -> R {
    use filestore_core::compression;
    if req.method == "POST" {
        let on = match flag(req, "builtin")? {
            true => None,
            false => match param(req, "state")? {
                "on" => Some(true),
                "off" => Some(false),
                _ => return Err(bad("state 只能是 on 或 off")),
            },
        };
        compression::set(&svc.meta, on).map_err(fs_err)?;
    }
    let now = compression::get(&svc.meta).map_err(fs_err)?;
    Ok(Response::json(
        200,
        json::object(&[
            ("on", now.value.to_string()),
            ("set", (!now.builtin).to_string()),
            ("builtin", compression::BUILTIN.to_string()),
        ]),
    ))
}
