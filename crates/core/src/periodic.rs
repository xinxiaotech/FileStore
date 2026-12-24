//! 定期检查的周期：每个存储位置上的副本多久核对一次。
//!
//! 和保留空间一样按三层取最先有值的一层：存储位置自己的设置（存在存储位置的记录里）、
//! 整个文件系统的设置（存在元数据库的 `param` 表里）、内置默认（30 天）。每层可以是一个周期，
//! 也可以是“不定期检查”。常驻进程按轮做定期检查，每轮只读最后核对时间早于周期的副本，
//! 见数据层的 [`crate::data::DataLayer::periodic_check_with`]。

use std::fmt;

use rusqlite::params;

use crate::data::DataError;
use crate::meta::Meta;
pub use crate::reserve::ReserveLayer as Layer;
use crate::storage::LocationId;
use crate::util::{DAY_MS, HOUR_MS, parse_span};

/// 内置默认：30 天（初值，推测，没有实测）。
pub const BUILTIN: CheckEvery = CheckEvery::Every(30 * DAY_MS);

/// 周期至少 1 天：两轮定期检查之间本来就至少隔一天，更短的周期不起作用。
pub const MIN_MS: u64 = DAY_MS;

/// 整个文件系统的周期在 `param` 表里的键。
const PARAM_KEY: &str = "check_every";

/// 一层设置：一个周期，或者不定期检查。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckEvery {
    /// 不定期检查：这里的副本只在手动检查、读取时核对。
    Off,
    /// 最后核对时间早于这么久（毫秒）的副本到期。
    Every(u64),
}

impl CheckEvery {
    /// 周期（毫秒）；不定期检查是 `None`。
    pub fn ms(self) -> Option<u64> {
        match self {
            CheckEvery::Off => None,
            CheckEvery::Every(ms) => Some(ms),
        }
    }

    /// 接口里的写法：毫秒数，不定期检查是 0。
    pub fn api_ms(self) -> u64 {
        self.ms().unwrap_or(0)
    }

    /// 接口里的写法读回来：0 是不定期检查。
    pub fn from_api_ms(ms: u64) -> CheckEvery {
        if ms == 0 {
            CheckEvery::Off
        } else {
            CheckEvery::Every(ms)
        }
    }

    /// 解析 `30d`、`30`（天）、`36h`、`off` 这样的写法。周期至少 1 天（[`MIN_MS`]）。
    pub fn parse(s: &str) -> Result<CheckEvery, String> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("off") {
            return Ok(CheckEvery::Off);
        }
        let bad = || format!("看不懂的周期：{s}（例如 30d、36h，或者 off 表示不定期检查）");
        let ms = parse_span(s, DAY_MS).ok_or_else(bad)?;
        if ms < MIN_MS {
            return Err("周期至少 1 天（两轮定期检查之间本来就至少隔一天）".into());
        }
        Ok(CheckEvery::Every(ms))
    }

    /// 给人看的说法：“每 30 天”“每 12 小时”“不定期检查”。
    pub fn describe(self) -> String {
        match self {
            CheckEvery::Off => "不定期检查".into(),
            CheckEvery::Every(ms) if ms % DAY_MS == 0 => format!("每 {} 天", ms / DAY_MS),
            CheckEvery::Every(ms) => format!("每 {} 小时", ms.div_ceil(HOUR_MS)),
        }
    }
}

/// 存进元数据库的写法：毫秒数，或者 `off`。
impl fmt::Display for CheckEvery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckEvery::Off => write!(f, "off"),
            CheckEvery::Every(ms) => write!(f, "{ms}"),
        }
    }
}

/// 存在元数据库里的写法读回来；读不懂的按没有设置算（用下一层）。
pub(crate) fn decode(s: Option<String>) -> Option<CheckEvery> {
    match s?.as_str() {
        "off" => Some(CheckEvery::Off),
        v => v
            .parse::<u64>()
            .ok()
            .filter(|ms| *ms > 0)
            .map(CheckEvery::Every),
    }
}

/// 生效的一层：存储位置自己的、整个文件系统的、内置默认，取最先有值的。
pub fn resolve(own: Option<CheckEvery>, global: Option<CheckEvery>) -> (CheckEvery, Layer) {
    match (own, global) {
        (Some(c), _) => (c, Layer::Location),
        (None, Some(c)) => (c, Layer::Global),
        (None, None) => (BUILTIN, Layer::Builtin),
    }
}

/// 整个文件系统的周期；没有设置时 `None`（用内置默认）。
pub fn global(meta: &Meta) -> Result<Option<CheckEvery>, DataError> {
    Ok(decode(meta.get_param(PARAM_KEY)?))
}

/// 设置整个文件系统的周期；`None` 改回内置默认。
pub fn set_global(meta: &Meta, value: Option<CheckEvery>) -> Result<(), DataError> {
    meta.put_param(PARAM_KEY, value.map(|v| v.to_string()).as_deref())
}

/// 一个存储位置（`?1`）上到期的算数的副本（最后核对时间不晚于 `?2`，或者从来没核对过）：
/// object、最后核对时间和记下的先后。拆成两段是为了都能走 `replica_verified` 索引。
pub(crate) const DUE: &str = "SELECT object_id, verified_at, rowid AS recorded FROM replica
                   WHERE location_id = ?1 AND quarantined_at IS NULL AND verified_at IS NULL
                   UNION ALL
                   SELECT object_id, verified_at, rowid AS recorded FROM replica
                   WHERE location_id = ?1 AND quarantined_at IS NULL AND verified_at <= ?2";

/// 一个存储位置上按周期 `every_ms` 在 `now_ms` 时到期的算数的副本：份数、总大小，以及没到期的
/// 副本里最早的最后核对时间（没有是 `None`）。不管存储位置在不在线。
pub fn due_at(
    meta: &Meta,
    loc: LocationId,
    now_ms: u64,
    every_ms: u64,
) -> Result<(usize, u64, Option<u64>), DataError> {
    let cutoff = now_ms as i64 - every_ms as i64;
    // 只看到期的那些和最早到期的一份，走 `replica_verified` 索引：不必扫一遍存储位置上的
    // 全部副本（常驻进程每分钟算一次）。
    meta.read(|c| {
        let (due, bytes): (i64, i64) = c.query_row(
            &format!(
                "SELECT COUNT(*), COALESCE(SUM(o.stored_size), 0)
                 FROM ({DUE}) r JOIN object o ON o.object_id = r.object_id"
            ),
            params![loc.0.as_slice(), cutoff],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let oldest: Option<i64> = c.query_row(
            "SELECT MIN(verified_at) FROM replica
             WHERE location_id = ?1 AND quarantined_at IS NULL AND verified_at > ?2",
            params![loc.0.as_slice(), cutoff],
            |r| r.get(0),
        )?;
        Ok((due as usize, bytes as u64, oldest.map(|v| v as u64)))
    })
}

/// 每个存储位置生效的周期。
pub fn effective(meta: &Meta) -> Result<Vec<(LocationId, CheckEvery)>, DataError> {
    let global = global(meta)?;
    Ok(crate::locations::list(meta)?
        .into_iter()
        .map(|r| (r.id, resolve(r.check_every, global).0))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_parse_and_print() {
        assert_eq!(CheckEvery::parse("30d"), Ok(CheckEvery::Every(30 * DAY_MS)));
        assert_eq!(CheckEvery::parse(" 7 "), Ok(CheckEvery::Every(7 * DAY_MS)));
        assert_eq!(
            CheckEvery::parse("36h"),
            Ok(CheckEvery::Every(36 * 3600 * 1000))
        );
        assert!(CheckEvery::parse("12h").unwrap_err().contains("至少 1 天"));
        assert_eq!(CheckEvery::parse("24h"), Ok(CheckEvery::Every(DAY_MS)));
        assert_eq!(CheckEvery::parse("OFF"), Ok(CheckEvery::Off));
        assert!(CheckEvery::parse("0").is_err());
        assert!(CheckEvery::parse("3w").is_err());
        assert!(CheckEvery::parse("").is_err());
        assert_eq!(BUILTIN.describe(), "每 30 天");
        assert_eq!(CheckEvery::Every(36 * 3600 * 1000).describe(), "每 36 小时");
        assert_eq!(CheckEvery::Off.describe(), "不定期检查");
        for c in [BUILTIN, CheckEvery::Off] {
            assert_eq!(decode(Some(c.to_string())), Some(c));
        }
        assert_eq!(decode(Some("坏了".into())), None);
        assert_eq!(decode(Some("0".into())), None);
    }

    #[test]
    fn the_first_layer_with_a_value_wins() {
        let day = CheckEvery::Every(DAY_MS);
        assert_eq!(resolve(None, None), (BUILTIN, Layer::Builtin));
        assert_eq!(resolve(None, Some(day)), (day, Layer::Global));
        assert_eq!(
            resolve(None, Some(CheckEvery::Off)),
            (CheckEvery::Off, Layer::Global)
        );
        // 存储位置自己的整体替换下层，包括“不定期检查”和反过来。
        assert_eq!(
            resolve(Some(CheckEvery::Off), Some(day)),
            (CheckEvery::Off, Layer::Location)
        );
        assert_eq!(
            resolve(Some(day), Some(CheckEvery::Off)),
            (day, Layer::Location)
        );
        let meta = Meta::open_memory().unwrap();
        assert_eq!(global(&meta).unwrap(), None);
        set_global(&meta, Some(CheckEvery::Off)).unwrap();
        assert_eq!(global(&meta).unwrap(), Some(CheckEvery::Off));
        set_global(&meta, None).unwrap();
        assert_eq!(global(&meta).unwrap(), None);
    }
}
