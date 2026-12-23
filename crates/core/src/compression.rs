//! 压缩的总开关：以后写入的 object 要不要先试着压缩（怎么压见数据层的 `codec` 模块）。
//!
//! 文件系统级的设置，存在元数据库的 `param` 表里；没有设置时用内置默认。只管以后写入的，已有的
//! object 不动，各自记着自己的编码，照样读得出来。

use rusqlite::{Connection, OptionalExtension};

use crate::data::DataError;
use crate::meta::Meta;

/// 内置默认：开。
pub const BUILTIN: bool = true;

const PARAM_KEY: &str = "compression";

/// 现在的设置，和是不是用户设的。
pub fn get(meta: &Meta) -> Result<(bool, bool), DataError> {
    meta.with(|c| load(c))
}

pub(crate) fn load(c: &Connection) -> Result<(bool, bool), DataError> {
    let v: Option<String> = c
        .prepare_cached("SELECT value FROM param WHERE key=?1")?
        .query_row([PARAM_KEY], |r| r.get(0))
        .optional()?;
    // 看不懂的按内置默认算：开和关都不影响数据读不读得出来。
    Ok(match v.as_deref() {
        Some("on") => (true, true),
        Some("off") => (false, true),
        _ => (BUILTIN, false),
    })
}

/// 设置；`None` 改回内置默认。
pub fn set(meta: &Meta, on: Option<bool>) -> Result<(), DataError> {
    meta.with(|c| {
        match on {
            Some(on) => c.execute(
                "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
                [PARAM_KEY, if on { "on" } else { "off" }],
            )?,
            None => c.execute("DELETE FROM param WHERE key=?1", [PARAM_KEY])?,
        };
        Ok(())
    })
}
