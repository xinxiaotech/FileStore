//! 整个文件系统的设置：保留空间、压缩。

use filestore_core::reserve::Reserve;

use crate::json;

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
