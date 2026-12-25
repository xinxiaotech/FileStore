//! 保留空间：存储位置的可用空间不高于它时，不再往那里放新数据。
//!
//! 取值是绝对值、占总空间的比例，或两者都写（取较大者）。生效值按三层取最先有值的一层：
//! 存储位置自己的设置、整个文件系统的设置（存在元数据库的 `param` 表里）、内置默认值。
//! 每层是一个整体，上层有值就整体替换下层。存储位置上写 0 表示不保留，不写表示沿用。

use std::fmt;

use crate::data::DataError;
use crate::meta::{Meta, param};
use crate::storage::LocationId;

/// 内置默认值：1 GiB（初值，没有实测）。
pub const BUILTIN_RESERVE: Reserve = Reserve {
    bytes: Some(1 << 30),
    percent: None,
};

/// 整个文件系统的保留空间在 `param` 表里的键。
const PARAM_KEY: &str = "reserve";

/// 一层保留空间的设置。两项都没有等于不保留（和写 0 一样）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reserve {
    /// 绝对值（字节）。
    pub bytes: Option<u64>,
    /// 占总空间的比例（百分数，0 到 100）。
    pub percent: Option<f64>,
}

/// 生效的保留空间来自哪一层。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReserveLayer {
    /// 存储位置自己的设置。
    Location,
    /// 整个文件系统的设置。
    Global,
    /// 内置默认值。
    Builtin,
    /// 比设置的多：合并要先抄一份才能腾出空间，至少留这么多。
    Merge,
}

impl ReserveLayer {
    /// 接口和命令行里用的名字。
    pub fn name(self) -> &'static str {
        match self {
            ReserveLayer::Location => "location",
            ReserveLayer::Global => "global",
            ReserveLayer::Builtin => "builtin",
            ReserveLayer::Merge => "merge",
        }
    }

    /// 给人看的说法。
    pub fn label(self) -> &'static str {
        match self {
            ReserveLayer::Location => "这个存储位置自己的设置",
            ReserveLayer::Global => "整个文件系统的设置",
            ReserveLayer::Builtin => "内置默认",
            ReserveLayer::Merge => "合并要用的，比设置的多",
        }
    }
}

impl Reserve {
    /// 不保留。
    pub const NONE: Reserve = Reserve {
        bytes: Some(0),
        percent: None,
    };

    /// 按总空间算出的字节数：两项都写时取较大者。总空间不知道时比例不算，只看绝对值。
    pub fn effective(&self, total: Option<u64>) -> u64 {
        let by_percent = match (self.percent, total) {
            (Some(p), Some(t)) => ((t as f64) * p / 100.0).ceil() as u64,
            _ => 0,
        };
        self.bytes.unwrap_or(0).max(by_percent)
    }

    /// 检查取值：比例在 0 到 100 之间。
    pub fn validate(&self) -> Result<(), String> {
        if let Some(p) = self.percent
            && !(p.is_finite() && (0.0..=100.0).contains(&p))
        {
            return Err(format!("保留空间的比例要在 0 到 100 之间：{p}"));
        }
        Ok(())
    }

    /// 两项都没有时写成“不保留”（绝对值 0），比例为 0 的去掉：同一个意思只有一种写法。
    fn normalized(self) -> Reserve {
        let percent = self.percent.filter(|p| *p > 0.0);
        match (self.bytes, percent) {
            (None, None) => Reserve::NONE,
            (Some(0), Some(p)) => Reserve {
                bytes: None,
                percent: Some(p),
            },
            (bytes, percent) => Reserve { bytes, percent },
        }
    }

    /// 解析 `50GiB`、`5%`、`50GiB,5%`、`0` 这样的写法。大小可以带单位 B、KiB、MiB、GiB、TiB
    /// （也认 K、M、G、T 和 KB、MB、GB、TB，都按 1024 进位），不带单位是字节。
    pub fn parse(s: &str) -> Result<Reserve, String> {
        let mut r = Reserve {
            bytes: None,
            percent: None,
        };
        let s = s.trim();
        if s.is_empty() {
            return Err("保留空间不能是空的".into());
        }
        for part in s.split(',').map(str::trim) {
            if let Some(p) = part.strip_suffix('%') {
                if r.percent.is_some() {
                    return Err(format!("比例写了两次：{s}"));
                }
                let p: f64 = p
                    .trim()
                    .parse()
                    .map_err(|_| format!("看不懂的比例：{part}"))?;
                r.percent = Some(p);
            } else {
                if r.bytes.is_some() {
                    return Err(format!("大小写了两次：{s}"));
                }
                r.bytes = Some(parse_size(part)?);
            }
        }
        r.validate()?;
        Ok(r.normalized())
    }

    /// 整理可以占用的那部分保留空间：生效值的四分之一，但不少于一个 tile，也不超过生效值。
    pub fn compaction_allowance(effective: u64, tile_size: u64) -> u64 {
        (effective / 4).max(tile_size).min(effective)
    }
}

/// 存进元数据库和接口里的写法：`字节数`、`比例%`，或两者用逗号连起来；不保留是 `0`。
impl fmt::Display for Reserve {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = self.normalized();
        match (r.bytes, r.percent) {
            (Some(b), Some(p)) => write!(f, "{b},{p}%"),
            (Some(b), None) => write!(f, "{b}"),
            (None, Some(p)) => write!(f, "{p}%"),
            (None, None) => write!(f, "0"),
        }
    }
}

impl Reserve {
    /// 给人看的说法：“1 GiB”“总空间的 5%”“20 GiB 或总空间的 5%，取较大者”“不保留”。
    pub fn describe(&self) -> String {
        let r = self.normalized();
        match (r.bytes.filter(|b| *b > 0), r.percent) {
            (Some(b), Some(p)) => format!("{} 或总空间的 {p}%，取较大者", size_text(b)),
            (Some(b), None) => size_text(b),
            (None, Some(p)) => format!("总空间的 {p}%"),
            (None, None) => "不保留".into(),
        }
    }
}

fn parse_size(s: &str) -> Result<u64, String> {
    let bad = || format!("看不懂的大小：{s}（例如 50GiB、512MiB）");
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.trim().parse().map_err(|_| bad())?;
    let shift = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 10,
        "m" | "mb" | "mib" => 20,
        "g" | "gb" | "gib" => 30,
        "t" | "tb" | "tib" => 40,
        _ => return Err(bad()),
    };
    let v = (num * (1u64 << shift) as f64).round();
    if !v.is_finite() || v < 0.0 || v >= u64::MAX as f64 {
        return Err(bad());
    }
    Ok(v as u64)
}

/// 字节数写成带单位的大小，最多一位小数。
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        let t = format!("{v:.1}");
        format!("{} {}", t.trim_end_matches(".0"), UNITS[i])
    }
}

/// 生效的一层：存储位置自己的、整个文件系统的、内置默认，取最先有值的。
pub fn resolve(own: Option<Reserve>, global: Option<Reserve>) -> (Reserve, ReserveLayer) {
    match (own, global) {
        (Some(r), _) => (r, ReserveLayer::Location),
        (None, Some(r)) => (r, ReserveLayer::Global),
        (None, None) => (BUILTIN_RESERVE, ReserveLayer::Builtin),
    }
}

/// 一个存储位置生效的保留空间：设置的值、来自哪一层、按总空间算出的字节数。`keep_free` 是合并至少要留的
/// （见 [`crate::storage::MergeSpace::keep_free`]），不用合并的是 0。
pub fn effective(
    own: Option<Reserve>,
    global: Option<Reserve>,
    total: Option<u64>,
    keep_free: u64,
) -> (Reserve, ReserveLayer, u64) {
    let (r, layer) = resolve(own, global);
    let bytes = r.effective(total);
    if keep_free > bytes {
        return (r, ReserveLayer::Merge, keep_free);
    }
    (r, layer, bytes)
}

/// 存在元数据库里的写法解析回来；坏了的当作没有设置（[`unreadable`] 列出它们，给人看）。
pub(crate) fn decode(s: Option<String>) -> Option<Reserve> {
    s.and_then(|s| Reserve::parse(&s).ok())
}

/// 元数据库里读不懂的保留空间设置（例如手工改坏了），每条一句话。它们按没有设置算，用下一层；
/// 这里把它们说出来，免得用户以为自己的设置在起作用。
pub fn unreadable(meta: &Meta) -> Result<Vec<String>, DataError> {
    meta.with(|c| {
        let mut out = Vec::new();
        let global = param(c, PARAM_KEY)?;
        if let Some(v) = global.filter(|v| Reserve::parse(v).is_err()) {
            out.push(format!(
                "整个文件系统的保留空间“{v}”读不懂，按没有设置算（用内置默认）；重新设置一次就好"
            ));
        }
        let mut stmt = c.prepare(
            "SELECT name, reserve FROM location WHERE reserve IS NOT NULL ORDER BY name",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (name, v) = row?;
            if Reserve::parse(&v).is_err() {
                out.push(format!(
                    "存储位置 {name} 的保留空间“{v}”读不懂，按没有设置算（用整个文件系统的设置）；重新设置一次就好"
                ));
            }
        }
        Ok(out)
    })
}

/// 整个文件系统的保留空间；没有设置时 `None`（用内置默认）。
pub fn global(meta: &Meta) -> Result<Option<Reserve>, DataError> {
    Ok(decode(meta.get_param(PARAM_KEY)?))
}

/// 设置整个文件系统的保留空间；`None` 表示不设置（用内置默认）。
pub fn set_global(meta: &Meta, value: Option<Reserve>) -> Result<(), DataError> {
    if let Some(r) = &value {
        r.validate().map_err(DataError::Invalid)?;
    }
    meta.put_param(PARAM_KEY, value.map(|r| r.to_string()).as_deref())
}

/// 和 `of` 在同一个底层文件系统上的别的存储位置；`disks` 是各存储位置在哪个上（见
/// [`crate::data::DataLayer::filesystems`]）。
pub fn same_filesystem(
    disks: &[(LocationId, u64)],
    of: LocationId,
) -> impl Iterator<Item = LocationId> {
    let on = disks.iter().find(|(l, _)| *l == of).map(|(_, f)| *f);
    disks
        .iter()
        .filter(move |(l, f)| *l != of && Some(*f) == on)
        .map(|(l, _)| *l)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn locations_on_one_disk_name_each_other_and_unknown_ones_nobody() {
        let id = |n| LocationId([n; 16]);
        let disks = [(id(1), 7), (id(2), 8), (id(3), 7)];
        let with = |n| same_filesystem(&disks, id(n)).collect::<Vec<_>>();
        assert_eq!((with(1), with(3)), (vec![id(3)], vec![id(1)]));
        assert_eq!((with(2), with(9)), (vec![], vec![]));
    }

    #[test]
    fn written_forms_parse_and_print_back() {
        let r = Reserve::parse("50GiB").unwrap();
        assert_eq!((r.bytes, r.percent), (Some(50 * GIB), None));
        assert_eq!(r.to_string(), (50 * GIB).to_string());
        assert_eq!(Reserve::parse(&r.to_string()).unwrap(), r);
        let r = Reserve::parse(" 512 MiB , 5% ").unwrap();
        assert_eq!((r.bytes, r.percent), (Some(512 << 20), Some(5.0)));
        assert_eq!(Reserve::parse(&r.to_string()).unwrap(), r);
        assert_eq!(Reserve::parse("2.5%").unwrap().percent, Some(2.5));
        assert_eq!(Reserve::parse("1.5G").unwrap().bytes, Some(3 << 29));
        assert_eq!(Reserve::parse("4096").unwrap().bytes, Some(4096));
        // 不保留只有一种写法。
        for zero in ["0", "0GiB", "0%", "0,0%"] {
            assert_eq!(Reserve::parse(zero).unwrap(), Reserve::NONE, "{zero}");
        }
        assert_eq!(Reserve::NONE.to_string(), "0");
        for bad in [
            "",
            "abc",
            "5 parsecs",
            "101%",
            "-1%",
            "1GiB,2GiB",
            "1%,2%",
            "-5",
        ] {
            assert!(Reserve::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_effective_value_is_the_larger_part_and_ignores_a_ratio_of_unknown_total() {
        let both = Reserve::parse("10GiB,5%").unwrap();
        assert_eq!(both.effective(Some(100 * GIB)), 10 * GIB);
        assert_eq!(both.effective(Some(1000 * GIB)), 50 * GIB);
        assert_eq!(both.effective(None), 10 * GIB);
        assert_eq!(Reserve::parse("5%").unwrap().effective(None), 0);
        assert_eq!(Reserve::NONE.effective(Some(GIB)), 0);
        assert_eq!(Reserve::parse("100%").unwrap().effective(Some(GIB)), GIB);
    }

    #[test]
    fn what_a_merge_needs_is_kept_even_when_the_setting_is_less() {
        let none = Some(Reserve::NONE);
        assert_eq!(
            effective(none, None, Some(GIB), 0),
            (Reserve::NONE, ReserveLayer::Location, 0)
        );
        assert_eq!(
            effective(none, None, Some(GIB), 7),
            (Reserve::NONE, ReserveLayer::Merge, 7)
        );
        assert_eq!(
            effective(None, None, Some(GIB), 7),
            (BUILTIN_RESERVE, ReserveLayer::Builtin, GIB)
        );
    }

    #[test]
    fn the_first_layer_with_a_value_wins_as_a_whole() {
        let own = Reserve::parse("5%").unwrap();
        let global = Reserve::parse("20GiB").unwrap();
        assert_eq!(
            resolve(Some(own), Some(global)),
            (own, ReserveLayer::Location)
        );
        // 自己写 0 是“不保留”，不是沿用。
        assert_eq!(
            resolve(Some(Reserve::NONE), Some(global)),
            (Reserve::NONE, ReserveLayer::Location)
        );
        assert_eq!(resolve(None, Some(global)), (global, ReserveLayer::Global));
        assert_eq!(
            resolve(None, None),
            (BUILTIN_RESERVE, ReserveLayer::Builtin)
        );
        assert_eq!(BUILTIN_RESERVE.effective(None), GIB);
    }

    #[test]
    fn compaction_may_use_a_quarter_of_the_reserve_but_at_least_a_tile() {
        assert_eq!(Reserve::compaction_allowance(4 * GIB, 64 << 20), GIB);
        assert_eq!(Reserve::compaction_allowance(GIB, 512 << 20), 512 << 20);
        // 保留值比一个 tile 还小时，最多用到整个保留值。
        assert_eq!(Reserve::compaction_allowance(1 << 20, 64 << 20), 1 << 20);
        assert_eq!(Reserve::compaction_allowance(0, 64 << 20), 0);
    }

    #[test]
    fn the_global_setting_is_stored_in_the_metadata_database() {
        let meta = Meta::open_memory().unwrap();
        assert_eq!(global(&meta).unwrap(), None);
        let r = Reserve::parse("20GiB,5%").unwrap();
        set_global(&meta, Some(r)).unwrap();
        assert_eq!(global(&meta).unwrap(), Some(r));
        set_global(&meta, Some(Reserve::NONE)).unwrap();
        assert_eq!(global(&meta).unwrap(), Some(Reserve::NONE));
        set_global(&meta, None).unwrap();
        assert_eq!(global(&meta).unwrap(), None);
        let bad = Reserve {
            bytes: None,
            percent: Some(120.0),
        };
        assert!(set_global(&meta, Some(bad)).is_err());
    }

    #[test]
    fn unreadable_settings_count_as_unset_and_are_listed() {
        let meta = Meta::open_memory().unwrap();
        assert!(unreadable(&meta).unwrap().is_empty());
        meta.with(|c| {
            c.execute(
                "INSERT INTO param(key, value) VALUES('reserve', 'lots')",
                [],
            )?;
            c.execute(
                "INSERT INTO location(location_id, name, driver, config, created_at, reserve)
                 VALUES(x'01', 'd1', 'local-dir', '', 0, '200%')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(global(&meta).unwrap(), None);
        let found = unreadable(&meta).unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("整个文件系统的保留空间“lots”读不懂"));
        assert!(found[1].contains("存储位置 d1 的保留空间“200%”读不懂"));
        // 重新设置之后不再列出。
        set_global(&meta, Some(Reserve::NONE)).unwrap();
        assert_eq!(unreadable(&meta).unwrap().len(), 1);
    }

    #[test]
    fn sizes_read_as_text() {
        assert_eq!(size_text(0), "0 B");
        assert_eq!(size_text(GIB), "1 GiB");
        assert_eq!(size_text(1536 << 20), "1.5 GiB");
        assert_eq!(size_text(50 * GIB), "50 GiB");
        assert_eq!(
            Reserve::parse("20GiB,5%").unwrap().describe(),
            "20 GiB 或总空间的 5%，取较大者"
        );
        assert_eq!(Reserve::NONE.describe(), "不保留");
    }
}
