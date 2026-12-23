//! 确认有效期：删一份副本之前，别的副本最近多久内核对过的不再重读（见数据层的 `confirm` 模块）。
//!
//! 文件系统级的设置，毫秒数，存在元数据库的 `param` 表里；没有设置时用内置默认。

use rusqlite::{Connection, OptionalExtension, params};

use crate::data::DataError;
use crate::meta::Meta;

const HOUR_MS: u64 = 3600 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;

/// 内置默认：1 天（初值，推测，没有实测）。
pub const BUILTIN_MS: u64 = DAY_MS;

/// 最长 30 天：和定期检查的默认周期一样。再长的话，每份副本靠定期检查就一直算最近核对过，删之前的
/// 核对就不起作用了。
pub const MAX_MS: u64 = 30 * DAY_MS;

const PARAM_KEY: &str = "confirm_window";

/// 现在的设置（毫秒），和是不是用户设的。0 是每次都重读。
pub fn get(meta: &Meta) -> Result<(u64, bool), DataError> {
    meta.with(|c| load(c))
}

pub(crate) fn load(c: &Connection) -> Result<(u64, bool), DataError> {
    let v: Option<String> = c
        .prepare_cached("SELECT value FROM param WHERE key=?1")?
        .query_row([PARAM_KEY], |r| r.get(0))
        .optional()?;
    // 读不懂的（以后的版本写的）按每次都重读算：只会多读，不会凭它少核对。
    Ok(v.map_or((BUILTIN_MS, false), |v| {
        (v.parse().map_or(0, |ms: u64| ms.min(MAX_MS)), true)
    }))
}

/// 设置；`None` 改回内置默认。
pub fn set(meta: &Meta, ms: Option<u64>) -> Result<(), DataError> {
    if ms.is_some_and(|ms| ms > MAX_MS) {
        return Err(DataError::Invalid("最长 30 天".into()));
    }
    meta.with(|c| {
        match ms {
            Some(ms) => c.execute(
                "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
                params![PARAM_KEY, ms.to_string()],
            )?,
            None => c.execute("DELETE FROM param WHERE key=?1", [PARAM_KEY])?,
        };
        Ok(())
    })
}

/// 解析 `1d`、`1`（天）、`12h`、`0` 这样的写法。
pub fn parse(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let bad = || format!("看不懂的时长：{s}（例如 1d、12h，或者 0 表示每次都重读）");
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: u64 = num.parse().map_err(|_| bad())?;
    let unit_ms = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "d" | "天" => DAY_MS,
        "h" | "小时" => HOUR_MS,
        _ => return Err(bad()),
    };
    match n.checked_mul(unit_ms) {
        Some(ms) if ms <= MAX_MS => Ok(ms),
        _ => Err("最长 30 天".into()),
    }
}

/// 给人看的说法：“1 天”“12 小时”“每次都重读”。
pub fn describe(ms: u64) -> String {
    match ms {
        0 => "每次都重读".into(),
        ms if ms % DAY_MS == 0 => format!("{} 天", ms / DAY_MS),
        ms if ms % HOUR_MS == 0 => format!("{} 小时", ms / HOUR_MS),
        ms => format!("{} 分钟", ms.div_ceil(60_000)),
    }
}

/// 哪些核对时间算最近核对过：不早于 `since`，也不晚于 `until`（现在）。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Recent {
    since: i64,
    until: i64,
}

impl Recent {
    /// `began` 是这次处理开始的时间：之后读过的都算，不管确认有效期是多少；`now` 是现在（毫秒）。
    pub(crate) fn new(c: &Connection, began: u64, now: u64) -> Result<Self, DataError> {
        let window = load(c)?.0;
        Ok(Self {
            since: began.min(now.saturating_sub(window)) as i64,
            until: now as i64,
        })
    }

    /// 按现在算，没有正在处理的。
    pub(crate) fn at(c: &Connection, now: u64) -> Result<Self, DataError> {
        // 确认有效期是 0 时没有一份算：现在这一毫秒核对过的也要重读。
        let mut out = Self::new(c, now, now)?;
        out.since += i64::from(out.since == out.until);
        Ok(out)
    }

    /// 核对时间比现在还晚的不算：时钟走错过，不知道是什么时候。
    pub(crate) fn holds(&self, verified_at: Option<i64>) -> bool {
        verified_at.is_some_and(|at| (self.since..=self.until).contains(&at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_parsed_kept_within_bounds_and_described() {
        assert_eq!(parse("1d"), Ok(DAY_MS));
        assert_eq!(parse(" 2 "), Ok(2 * DAY_MS));
        assert_eq!(parse("12h"), Ok(12 * HOUR_MS));
        assert_eq!(parse("0"), Ok(0));
        assert_eq!(parse("30d"), Ok(MAX_MS));
        for bad in ["31d", "721h", "99999999999999999999d", "3w", "", "-1"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(describe(0), "每次都重读");
        assert_eq!(describe(BUILTIN_MS), "1 天");
        assert_eq!(describe(36 * HOUR_MS), "36 小时");
        let meta = Meta::open_memory().unwrap();
        assert_eq!(get(&meta).unwrap(), (BUILTIN_MS, false));
        set(&meta, Some(0)).unwrap();
        assert_eq!(get(&meta).unwrap(), (0, true));
        assert!(set(&meta, Some(MAX_MS + 1)).is_err());
        set(&meta, None).unwrap();
        assert_eq!(get(&meta).unwrap(), (BUILTIN_MS, false));
        // 读不懂的按每次都重读。
        meta.with(|c| {
            c.execute(
                "INSERT INTO param(key, value) VALUES('confirm_window', '坏')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(get(&meta).unwrap(), (0, true));
    }

    #[test]
    fn a_time_in_the_future_or_before_the_window_does_not_count() {
        let meta = Meta::open_memory().unwrap();
        let now = 100 * DAY_MS;
        let holds = |began: u64, at: Option<u64>| {
            meta.with(|c| Ok(Recent::new(c, began, now)?.holds(at.map(|v| v as i64))))
                .unwrap()
        };
        assert!(holds(now, Some(now - DAY_MS)));
        assert!(!holds(now, Some(now - DAY_MS - 1)));
        assert!(!holds(now, Some(now + 1)));
        assert!(!holds(now, None));
        set(&meta, Some(0)).unwrap();
        assert!(!holds(now, Some(now - 1)));
        // 这次处理开始之后读过的算。
        assert!(holds(now - 5, Some(now - 5)));
        let at = |at: u64| {
            meta.with(|c| Ok(Recent::at(c, now)?.holds(Some(at as i64))))
                .unwrap()
        };
        assert!(!at(now));
    }
}
