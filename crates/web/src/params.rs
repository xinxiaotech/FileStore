//! 读查询串里的参数，写得不对的拒绝。

use filestore_core::reserve::Reserve;

use crate::http::Request;
use crate::reply::bad;

pub(crate) fn param<'a>(req: &'a Request, name: &str) -> Result<&'a str, (u16, String)> {
    req.query
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| bad(format!("缺少参数 {name}")))
}

/// 开关参数：不给是假，`1` 或 `true` 是真，别的值拒绝（免得 `0`、`false` 被当成给了）。
pub(crate) fn flag(req: &Request, name: &str) -> Result<bool, (u16, String)> {
    match req.query.get(name).map(String::as_str) {
        None => Ok(false),
        Some("1" | "true") => Ok(true),
        Some(v) => Err(bad(format!(
            "参数 {name} 只能是 1 或 true，不要关时不给：{v}"
        ))),
    }
}

/// 保留空间的一层设置：`bytes`（字节数）和 `percent`（占总空间的百分比）至少给一个，
/// 都给时取较大者；不保留要明说（`bytes=0`）。两个都不给的拒绝：漏了参数不能当成不保留。
pub(crate) fn reserve_param(req: &Request) -> Result<Reserve, (u16, String)> {
    let get = |name: &str| req.query.get(name).filter(|v| !v.is_empty());
    let bytes = get("bytes")
        .map(|v| {
            v.parse::<u64>()
                .map_err(|_| bad(format!("bytes 要是非负整数：{v}")))
        })
        .transpose()?;
    let percent = get("percent")
        .map(|v| {
            v.parse::<f64>()
                .map_err(|_| bad(format!("percent 要是数：{v}")))
        })
        .transpose()?;
    let text = match (bytes, percent) {
        (Some(b), Some(p)) => format!("{b},{p}%"),
        (Some(b), None) => b.to_string(),
        (None, Some(p)) => format!("{p}%"),
        (None, None) => {
            return Err(bad(
                "要给 bytes 或 percent（不保留写 bytes=0）；改成和整个文件系统一样、用内置默认分别用 inherit=1、builtin=1",
            ));
        }
    };
    Reserve::parse(&text).map_err(bad)
}
pub(crate) fn need_post(req: &Request) -> Result<(), (u16, String)> {
    if req.method == "POST" {
        Ok(())
    } else {
        Err((405, "需要 POST".into()))
    }
}
