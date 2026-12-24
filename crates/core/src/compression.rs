//! 压缩的总开关：以后写入的 object 要不要先试着压缩（怎么压见数据层的 `codec` 模块）。
//!
//! 整个文件系统的设置，存在元数据库的 `param` 表里；没有设置时用内置默认。只管以后写入的，已有的
//! object 不动，各自记着自己的编码，照样读得出来。

use crate::data::DataError;
use crate::meta::{Meta, Setting};

/// 内置默认：开。
pub const BUILTIN: bool = true;

const PARAM_KEY: &str = "compression";

/// 现在的设置。
pub fn get(meta: &Meta) -> Result<Setting<bool>, DataError> {
    // 看不懂的按内置默认算：开和关都不影响数据读不读得出来。
    let own = match meta.get_param(PARAM_KEY)?.as_deref() {
        Some("on") => Some(true),
        Some("off") => Some(false),
        _ => None,
    };
    Ok(Setting::new(own, BUILTIN))
}

/// 设置；`None` 改回内置默认。
pub fn set(meta: &Meta, on: Option<bool>) -> Result<(), DataError> {
    meta.put_param(PARAM_KEY, on.map(|on| if on { "on" } else { "off" }))
}
