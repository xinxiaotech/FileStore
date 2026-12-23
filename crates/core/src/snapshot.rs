//! 元数据库快照：把元数据库的一致拷贝放进存储位置的快照区，元数据库丢失时从那里恢复。
//!
//! - 取：[`take`] 在使用中取一份快照（见 [`Meta::snapshot_to`]），放到所有能接收新数据的存储位置，
//!   读回核对，再清理这个存储位置上更早的快照（只留最新的 [`keep`] 份）。它是一种后台任务
//!   （[`crate::tasks::Kind::Snapshot`]），常驻进程按 [`every`] 定期做，也可以手动做。
//! - 名字：`fs-<文件系统 id>-<序号>-<UTC 时间到毫秒>-<大小>-<CRC32>.db`（[`SnapshotName`]），不要
//!   元数据库也能认出属于哪个文件系统、怎样核对。新旧按序号比（每取一份加一，记在元数据库里），
//!   不按时间：时钟可能不准。
//! - 恢复：[`scan`] 和 [`recover`] 只用存储位置的实例，不需要元数据库。

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use crate::data::{DataError, DataLayer};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, ObservedState};
use crate::recovery::{self, TempFile};
use crate::storage::{ObjectStore, StorageError};

const HOUR_MS: u64 = 3600 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;

/// 内置默认的间隔：每 6 小时（初值，推测，没有实测）。
pub const BUILTIN_EVERY: Every = Every::Every(6 * HOUR_MS);
/// 间隔至少 1 小时。
pub const MIN_EVERY_MS: u64 = HOUR_MS;
/// 内置默认的保留份数：每个存储位置留最新的 8 份。
pub const BUILTIN_KEEP: usize = 8;
/// 保留份数的上限：防止写错时攒下太多。
pub const MAX_KEEP: usize = 1000;
/// 一份也没放成之后，最多过多久再试（间隔更短时按间隔）。
pub const RETRY_MS: u64 = HOUR_MS;

const EVERY_KEY: &str = "snapshot_every";
const KEEP_KEY: &str = "snapshot_keep";
const LAST_KEY: &str = "snapshot_last";
const LAST_OK_KEY: &str = "snapshot_last_ok";
const SEQ_KEY: &str = "snapshot_seq";

/// 快照间隔：多久做一次，或者不定期做。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Every {
    Off,
    Every(u64),
}

impl Every {
    pub fn ms(self) -> Option<u64> {
        match self {
            Every::Off => None,
            Every::Every(ms) => Some(ms),
        }
    }

    /// 接口里的写法：毫秒数，不定期做是 0。
    pub fn api_ms(self) -> u64 {
        self.ms().unwrap_or(0)
    }

    /// 接口里的写法读回来：0 是不定期做；不到 1 小时的、不是整小时的拒绝（各处都按小时显示）。
    pub fn from_api_ms(ms: u64) -> Result<Every, String> {
        match ms {
            0 => Ok(Every::Off),
            ms if ms < MIN_EVERY_MS => Err("快照间隔至少 1 小时".into()),
            ms if ms % HOUR_MS != 0 => Err("快照间隔要是整小时".into()),
            ms => Ok(Every::Every(ms)),
        }
    }

    /// 解析 `6h`、`1d`、`off` 这样的写法（只写数字按小时算）。间隔至少 1 小时。
    pub fn parse(s: &str) -> Result<Every, String> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("off") {
            return Ok(Every::Off);
        }
        let bad = || format!("看不懂的间隔：{s}（例如 6h、1d，或者 off 表示不定期做）");
        let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        let (num, unit) = s.split_at(split);
        let n: u64 = num.parse().map_err(|_| bad())?;
        let unit_ms = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "h" | "小时" => HOUR_MS,
            "d" | "天" => DAY_MS,
            _ => return Err(bad()),
        };
        let ms = n.checked_mul(unit_ms).ok_or_else(bad)?;
        Every::from_api_ms(ms).and_then(|e| {
            if e == Every::Off {
                Err("间隔至少 1 小时；不定期做请写 off".into())
            } else {
                Ok(e)
            }
        })
    }

    /// 给人看的说法：“每 6 小时”“每 2 天”“不定期做”。
    pub fn describe(self) -> String {
        match self {
            Every::Off => "不定期做".into(),
            Every::Every(ms) if ms % DAY_MS == 0 => format!("每 {} 天", ms / DAY_MS),
            Every::Every(ms) => format!("每 {} 小时", ms / HOUR_MS),
        }
    }
}

/// 生效的快照间隔，以及是不是内置默认。读不懂的设置按没有设置算。
pub fn every(meta: &Meta) -> Result<(Every, bool), DataError> {
    let v = meta.get_param(EVERY_KEY)?;
    let parsed = match v.as_deref() {
        Some("off") => Some(Every::Off),
        Some(v) => v
            .parse::<u64>()
            .ok()
            .and_then(|ms| Every::from_api_ms(ms).ok())
            .filter(|e| *e != Every::Off),
        None => None,
    };
    Ok(match parsed {
        Some(e) => (e, false),
        None => (BUILTIN_EVERY, true),
    })
}

/// 设置快照间隔；`None` 改回内置默认。
pub fn set_every(meta: &Meta, value: Option<Every>) -> Result<(), DataError> {
    let text = value.map(|e| match e {
        Every::Off => "off".to_string(),
        Every::Every(ms) => ms.to_string(),
    });
    meta.put_param(EVERY_KEY, text.as_deref())
}

/// 生效的保留份数，以及是不是内置默认。读不懂的设置按没有设置算。
pub fn keep(meta: &Meta) -> Result<(usize, bool), DataError> {
    Ok(
        match meta
            .get_param(KEEP_KEY)?
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| (1..=MAX_KEEP).contains(n))
        {
            Some(n) => (n, false),
            None => (BUILTIN_KEEP, true),
        },
    )
}

/// 设置保留份数（1 到 [`MAX_KEEP`]）；`None` 改回内置默认。
pub fn set_keep(meta: &Meta, value: Option<usize>) -> Result<(), DataError> {
    if let Some(n) = value
        && !(1..=MAX_KEEP).contains(&n)
    {
        return Err(DataError::Invalid(format!(
            "保留份数要在 1 到 {MAX_KEEP} 之间"
        )));
    }
    meta.put_param(KEEP_KEY, value.map(|n| n.to_string()).as_deref())
}

// ---- 名字 ----

/// 快照的名字里写着的东西。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotName {
    /// 文件系统 id，32 个小写十六进制字符。
    pub fs_id: String,
    /// 序号：这个文件系统的第几份快照，越大越新。
    pub seq: u64,
    /// 取快照的时间（毫秒，UTC）。
    pub at_ms: u64,
    pub size: u64,
    pub crc: u32,
}

impl SnapshotName {
    /// 比新旧用的：先比序号，序号相同（同一个文件系统的两份拷贝各自取的）再比时间。
    pub fn order(&self) -> (u64, u64) {
        (self.seq, self.at_ms)
    }

    /// 写成名字：`fs-<id>-<00000042>-<20261222T101500123Z>-<大小>-<crc>.db`。
    pub fn format(&self) -> String {
        format!(
            "fs-{}-{:08}-{}-{}-{:08x}.db",
            self.fs_id,
            self.seq,
            format_time(self.at_ms),
            self.size,
            self.crc
        )
    }

    /// 从名字读回来；不是这个写法的返回 `None`。
    pub fn parse(name: &str) -> Option<SnapshotName> {
        let rest = name.strip_prefix("fs-")?.strip_suffix(".db")?;
        let mut parts = rest.split('-');
        let fs_id = parts.next()?;
        let seq = parts.next()?;
        let time = parts.next()?;
        let size = parts.next()?;
        let crc = parts.next()?;
        if parts.next().is_some()
            || crate::util::parse_hex16(fs_id).is_none()
            || fs_id.bytes().any(|b| b.is_ascii_uppercase())
            || crc.len() != 8
            || [seq, size]
                .iter()
                .any(|n| n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        Some(SnapshotName {
            fs_id: fs_id.to_string(),
            seq: seq.parse().ok()?,
            at_ms: parse_time(time)?,
            size: size.parse().ok()?,
            crc: u32::from_str_radix(crc, 16).ok()?,
        })
    }
}

/// 自 1970-01-01 起的天数 → (年, 月, 日)。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (年, 月, 日) → 自 1970-01-01 起的天数。
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 毫秒 → `20261222T101500123Z`（UTC）。
pub fn format_time(ms: u64) -> String {
    let secs = ms / 1000;
    let (y, mo, d) = civil_from_days((secs / 86400) as i64);
    let s = secs % 86400;
    format!(
        "{y:04}{mo:02}{d:02}T{:02}{:02}{:02}{:03}Z",
        s / 3600,
        s / 60 % 60,
        s % 60,
        ms % 1000
    )
}

/// 毫秒 → `2026-12-22 10:15:00 UTC`，给人看。
pub fn readable_time(ms: u64) -> String {
    let t = format_time(ms);
    format!(
        "{}-{}-{} {}:{}:{} UTC",
        &t[0..4],
        &t[4..6],
        &t[6..8],
        &t[9..11],
        &t[11..13],
        &t[13..15]
    )
}

fn parse_time(t: &str) -> Option<u64> {
    let b = t.as_bytes();
    if b.len() != 19 || b[8] != b'T' || b[18] != b'Z' {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| -> Option<u64> {
        let s = &t[r];
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let (y, mo, d) = (digits(0..4)?, digits(4..6)?, digits(6..8)?);
    let (h, mi, s, ms) = (
        digits(9..11)?,
        digits(11..13)?,
        digits(13..15)?,
        digits(15..18)?,
    );
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 59 {
        return None;
    }
    let days = days_from_civil(y as i64, mo as u32, d as u32);
    if days < 0 {
        return None;
    }
    Some(((days as u64 * 86400 + h * 3600 + mi * 60 + s) * 1000) + ms)
}

// ---- 核对 ----

/// 一边写一边算 CRC32 和字节数的输出。
struct Summer {
    hasher: crc32fast::Hasher,
    len: u64,
}

impl Write for Summer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.hasher.update(buf);
        self.len += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 文件的（大小，CRC32）。
fn sum_file(path: &Path) -> std::io::Result<(u64, u32)> {
    let mut f = std::fs::File::open(path)?;
    let mut s = Summer {
        hasher: crc32fast::Hasher::new(),
        len: 0,
    };
    std::io::copy(&mut f, &mut s)?;
    Ok((s.len, s.hasher.finalize()))
}

// ---- 取快照 ----

/// 一次快照的结果。
#[derive(Clone, Debug, Default)]
pub struct SnapshotReport {
    /// 取快照的时间（毫秒）。
    pub at_ms: u64,
    /// 快照的名字；没取成时为空。
    pub name: String,
    pub size: u64,
    /// 放成了的存储位置（名字）。
    pub written: Vec<String>,
    /// 按规则跳过的存储位置和原因（只读、排空中、下线、离线、放不下、驱动没有快照区）。
    pub skipped: Vec<(String, String)>,
    /// 试了没放成的存储位置和原因。
    pub failed: Vec<(String, String)>,
    /// 清理掉的更早的快照份数（各存储位置合计）。
    pub pruned: usize,
    /// 有这个文件系统序号更大的快照的存储位置（名字）和份数：这个元数据库是从更早的快照或备份
    /// 恢复的，它们取自恢复之前（或者另一份拷贝）。不清理，留给用户。
    pub newer: Vec<(String, usize)>,
    /// 中途被取消：之后的存储位置没有放。
    pub cancelled: bool,
    /// 快照本身没取成的原因（这时一份也没放）。
    pub error: Option<String>,
}

impl SnapshotReport {
    /// 放成了至少一份。
    pub fn ok(&self) -> bool {
        !self.written.is_empty()
    }

    /// 失败时的原因：前面已经说了是元数据库快照。
    fn failure(&self) -> String {
        let m = self.message();
        m.strip_prefix("元数据库快照").unwrap_or(&m).to_string()
    }

    /// 给人看的一句话。
    pub fn message(&self) -> String {
        let cancelled = if self.cancelled { "已取消，" } else { "" };
        if let Some(e) = &self.error {
            return format!("{cancelled}元数据库快照没有取成：{e}");
        }
        let list = |v: &[(String, String)]| {
            v.iter()
                .map(|(n, r)| format!("{n}（{r}）"))
                .collect::<Vec<_>>()
                .join("、")
        };
        let mut s = if self.cancelled && self.written.is_empty() {
            "元数据库快照已取消，还没有放到任何存储位置".into()
        } else if self.written.is_empty() {
            format!("{cancelled}元数据库快照一份也没有放成")
        } else {
            format!(
                "{cancelled}元数据库快照（{} 字节）放到了 {} 个存储位置：{}",
                self.size,
                self.written.len(),
                self.written.join("、")
            )
        };
        if !self.failed.is_empty() {
            s += &format!("；没放成：{}", list(&self.failed));
        }
        if !self.skipped.is_empty() {
            s += &format!("；跳过：{}", list(&self.skipped));
        }
        if self.pruned > 0 {
            s += &format!("；清理了 {} 份更早的快照", self.pruned);
        }
        if !self.newer.is_empty() {
            let at: Vec<String> = self
                .newer
                .iter()
                .map(|(n, c)| format!("{n} 上 {c} 份"))
                .collect();
            s += &format!(
                "；另有序号更大的快照没有清理：{}（可能取自恢复元数据库之前，里面有现在没有的改动；确认不要了请自己删，留着的话以后从快照恢复时可能要用 --snapshot 指定用哪一份）",
                at.join("、")
            );
        }
        s
    }

    /// 记进元数据库的写法：第一行是时间、名字、大小、清理份数、是否取消，之后每行一个存储位置
    /// （`ok`、`skip`、`fail`）或者没取成的原因（`error`），字段用制表符分开。
    fn encode(&self) -> String {
        let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
        let mut out = format!(
            "{}\t{}\t{}\t{}\t{}",
            self.at_ms,
            clean(&self.name),
            self.size,
            self.pruned,
            u8::from(self.cancelled)
        );
        for n in &self.written {
            out += &format!("\nok\t{}", clean(n));
        }
        for (n, r) in &self.skipped {
            out += &format!("\nskip\t{}\t{}", clean(n), clean(r));
        }
        for (n, r) in &self.failed {
            out += &format!("\nfail\t{}\t{}", clean(n), clean(r));
        }
        for (n, c) in &self.newer {
            out += &format!("\nnewer\t{}\t{c}", clean(n));
        }
        if let Some(e) = &self.error {
            out += &format!("\nerror\t{}", clean(e));
        }
        out
    }

    fn decode(s: &str) -> Option<SnapshotReport> {
        let mut lines = s.lines();
        let mut head = lines.next()?.split('\t');
        let mut r = SnapshotReport {
            at_ms: head.next()?.parse().ok()?,
            name: head.next()?.to_string(),
            size: head.next()?.parse().ok()?,
            pruned: head.next()?.parse().ok()?,
            cancelled: head.next()? == "1",
            ..Default::default()
        };
        for line in lines {
            let mut f = line.splitn(3, '\t');
            match (f.next(), f.next(), f.next()) {
                (Some("ok"), Some(n), None) => r.written.push(n.into()),
                (Some("skip"), Some(n), Some(why)) => r.skipped.push((n.into(), why.into())),
                (Some("fail"), Some(n), Some(why)) => r.failed.push((n.into(), why.into())),
                (Some("newer"), Some(n), Some(c)) => r.newer.push((n.into(), c.parse().ok()?)),
                (Some("error"), Some(e), None) => r.error = Some(e.into()),
                _ => return None,
            }
        }
        Some(r)
    }
}

/// 最近一次快照的结果（没做过时 `None`）和最近一次成功的时间。
pub fn last(meta: &Meta) -> Result<(Option<SnapshotReport>, Option<u64>), DataError> {
    let last = meta
        .get_param(LAST_KEY)?
        .and_then(|s| SnapshotReport::decode(&s));
    let ok = meta.get_param(LAST_OK_KEY)?.and_then(|v| v.parse().ok());
    Ok((last, ok))
}

fn record(meta: &Meta, r: &SnapshotReport) {
    // 记不下只影响显示和排程，不让快照本身失败。
    let _ = meta.put_param(LAST_KEY, Some(&r.encode()));
    if r.ok() {
        let _ = meta.put_param(LAST_OK_KEY, Some(&r.at_ms.to_string()));
    }
}

/// 拿下一个序号，记进元数据库。
fn next_seq(meta: &Meta) -> Result<u64, DataError> {
    meta.with(|c| {
        let n: i64 = c.query_row(
            "INSERT INTO param(key, value) VALUES(?1, '1')
             ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1
             RETURNING CAST(value AS INTEGER)",
            [SEQ_KEY],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    })
}

/// 让序号至少是 `seq`：恢复之后取的快照要比找到的都新。
pub(crate) fn raise_seq(meta: &Meta, seq: u64) -> Result<(), DataError> {
    meta.with(|c| {
        c.execute(
            "INSERT INTO param(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value
             WHERE CAST(value AS INTEGER) < CAST(excluded.value AS INTEGER)",
            [SEQ_KEY, &seq.to_string()],
        )?;
        Ok(())
    })
}

/// 下一次定期快照的时间（毫秒）：从最近一次成功的算起过了间隔；最近一次一份也没放成时，过
/// [`RETRY_MS`]（间隔更短时按间隔）再试。不定期做时 `None`；从来没做过时是 0（马上做）。记下的
/// 时间比现在晚（取的时候时钟拨快过）时不能照它等，当作没有。
pub fn next_at(meta: &Meta) -> Result<Option<u64>, DataError> {
    let (every, _) = every(meta)?;
    let Some(every) = every.ms() else {
        return Ok(None);
    };
    let (last, last_ok) = last(meta)?;
    let now = crate::tasks::now_ms();
    let mut next = last_ok
        .filter(|t| *t <= now)
        .map_or(0, |t| t.saturating_add(every));
    if let Some(l) = last
        && !l.ok()
        && l.at_ms <= now
    {
        next = next.max(l.at_ms.saturating_add(every.min(RETRY_MS)));
    }
    Ok(Some(next))
}

/// 文件所在的目录。
fn dir_of(path: &Path) -> &Path {
    path.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// 取快照的临时文件：放在元数据库旁边（同一个盘，取快照不跨盘）；内存里的元数据库、所在的目录
/// 也不在了的，放在系统的
/// 临时目录。
fn temp_file(meta: &Meta) -> TempFile {
    match meta.path() {
        Some(p) if dir_of(p).is_dir() => TempFile::beside(p, recovery::SNAPSHOT),
        _ => TempFile::beside(&std::env::temp_dir().join("filestore"), recovery::SNAPSHOT),
    }
}

/// 取一份快照，放到所有能接收新数据的存储位置，读回核对，再清理各存储位置上更早的快照。
/// 每处理一个存储位置之前调用 `progress(已处理的个数, 总数)`，返回假时停下（已经放好的留着）。
/// 结果记进元数据库。一份也没放成时返回错误（结果照样记下；还没有存储位置时不记：不是做了没成，
/// 记下会推迟添加之后的第一次）。
///
/// 先看有没有存储位置能放、元数据库所在的盘放不放得下临时文件，再取：没有地方放时不白取一份。
pub fn take(
    layer: &DataLayer,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<SnapshotReport, DataError> {
    let meta = layer.meta();
    let mut report = SnapshotReport {
        at_ms: crate::tasks::now_ms(),
        ..Default::default()
    };
    let fail = |mut report: SnapshotReport, e: String| {
        report.error = Some(e.clone());
        record(meta, &report);
        Err(DataError::Invalid(format!("没有取成：{e}")))
    };
    let mut locations = layer.location_view();
    if locations.is_empty() {
        return Err(DataError::Invalid(
            "还没有存储位置，没有地方放：先添加存储位置".into(),
        ));
    }
    locations.sort_by(|a, b| a.name.cmp(&b.name));
    let fs_id = match meta.fs_id() {
        Ok(id) => id,
        Err(e) => return fail(report, e.to_string()),
    };
    let (keep, _) = keep(meta)?;
    let total = locations.len();
    let refused: Vec<Option<String>> = locations.iter().map(|l| cannot_take(layer, l, 0)).collect();
    if refused.iter().all(Option::is_some) {
        for (l, why) in locations.iter().zip(refused) {
            report
                .skipped
                .push((l.name.clone(), why.unwrap_or_default()));
        }
        record(meta, &report);
        return Err(DataError::Invalid(report.failure()));
    }
    if !progress(0, total) {
        report.cancelled = true;
        record(meta, &report);
        return Ok(report);
    }
    if let Err(e) = room_for_copy(meta) {
        return fail(report, e);
    }
    // 先记下序号再取：快照里的序号就是它自己的，从它恢复之后接着往下排。
    let seq = match next_seq(meta) {
        Ok(n) => n,
        Err(e) => return fail(report, e.to_string()),
    };
    let tmp = temp_file(meta);
    if let Err(e) = meta.snapshot_to(&tmp.0) {
        return fail(report, e.to_string());
    }
    let (size, crc) = match sum_file(&tmp.0) {
        Ok(v) => v,
        Err(e) => return fail(report, format!("读不出取好的快照：{e}")),
    };
    let name = SnapshotName {
        fs_id: fs_id.clone(),
        seq,
        at_ms: report.at_ms,
        size,
        crc,
    };
    report.name = name.format();
    report.size = size;
    for (i, l) in locations.iter().enumerate() {
        if !progress(i, total) {
            report.cancelled = true;
            break;
        }
        let skip = cannot_take(layer, l, size);
        if let Some(why) = skip {
            report.skipped.push((l.name.clone(), why));
            continue;
        }
        let Some(store) = layer.store_of(l.id) else {
            report.skipped.push((l.name.clone(), "没有接入".into()));
            continue;
        };
        match place(store.as_ref(), &tmp.0, &report.name, size, crc) {
            Ok(()) => {
                report.written.push(l.name.clone());
                let (pruned, newer) = prune(store.as_ref(), &name, keep);
                report.pruned += pruned;
                if newer > 0 {
                    report.newer.push((l.name.clone(), newer));
                }
            }
            Err(StorageError::Unsupported) => {
                report
                    .skipped
                    .push((l.name.clone(), "驱动没有快照区".into()));
            }
            Err(e) => report.failed.push((l.name.clone(), e.to_string())),
        }
    }
    if !report.cancelled {
        progress(total, total);
    }
    record(meta, &report);
    if report.ok() || report.cancelled {
        Ok(report)
    } else {
        Err(DataError::Invalid(report.failure()))
    }
}

/// 有没有地方可放快照：待启用的不算，只有它们时不到时候就去做（总会失败）。
pub fn wanted(view: &dyn crate::placement::Locations) -> bool {
    let locations = view.locations();
    locations.iter().any(|l| l.desired != DesiredState::Pending)
}

/// 这个存储位置不能放 `size` 字节的快照的原因；能放是 `None`。
fn cannot_take(layer: &DataLayer, l: &LocationInfo, size: u64) -> Option<String> {
    let why = match (l.desired, l.observed) {
        (DesiredState::Pending, _) => "待启用",
        (DesiredState::ReadOnly, _) => "只读",
        (DesiredState::Offline, _) => "下线",
        (DesiredState::Drained, _) => "排空中",
        (DesiredState::Enabled, ObservedState::Online) if layer.store_of(l.id).is_none() => {
            "没有接入"
        }
        (DesiredState::Enabled, ObservedState::Online) => match l.free {
            Some(free) if free <= l.reserve.saturating_add(size) => {
                if l.reserve > 0 {
                    "放下快照之后可用空间会不高于保留空间"
                } else {
                    "空间不够"
                }
            }
            _ => return None,
        },
        (DesiredState::Enabled, _) => "离线，或正在确认是不是离线",
    };
    Some(why.into())
}

/// 取快照的临时拷贝之外至少再留出的空间：拷贝大小的百分之几，和这么多字节，取大的。初值，是推测。
const MARGIN_PERCENT: u64 = 5;
const MARGIN_MIN: u64 = 64 * 1024 * 1024;

/// 放一份 `size` 字节的临时拷贝，盘上至少要有多少可用空间。
fn needed_for_copy(size: u64) -> u64 {
    size.saturating_add((size / 100 * MARGIN_PERCENT).max(MARGIN_MIN))
}

/// 元数据库所在的盘放不放得下取快照的临时文件。只看实际的可用空间：这份拷贝很快就删，可以用这个盘上
/// 存储位置的保留空间，否则盘满到保留空间之后哪里都得不到新的快照。查不出来时当作放得下。
fn room_for_copy(meta: &Meta) -> Result<(), String> {
    let Some(path) = meta.path() else {
        return Ok(());
    };
    let disk = crate::storage::local::disk_free(dir_of(path));
    let (Ok(free), Ok(size)) = (disk, meta.size()) else {
        return Ok(());
    };
    let needed = needed_for_copy(size);
    if free >= needed {
        return Ok(());
    }
    let text = crate::reserve::size_text;
    Err(format!(
        "元数据库所在的盘空间不够：取快照要先在它旁边放一份临时的拷贝（约 {}），加上余量要有 {} 可用，现在只有 {}",
        text(size),
        text(needed),
        text(free),
    ))
}

/// 把快照放进一个存储位置的快照区并读回核对；核对不对就删掉它。
fn place(
    store: &dyn ObjectStore,
    file: &Path,
    name: &str,
    size: u64,
    crc: u32,
) -> Result<(), StorageError> {
    let mut f = std::fs::File::open(file).map_err(|e| StorageError::Transient(e.to_string()))?;
    store.put_snapshot(name, &mut f, size)?;
    let mut s = Summer {
        hasher: crc32fast::Hasher::new(),
        len: 0,
    };
    let read = store.get_snapshot(name, &mut s);
    let good = read.is_ok() && s.len == size && s.hasher.finalize() == crc;
    if !good {
        let _ = store.delete_snapshot(name);
        return Err(match read {
            Err(e) => StorageError::Transient(format!("读回核对时出错：{e}")),
            Ok(_) => StorageError::Transient("读回核对，大小或校验和不对".into()),
        });
    }
    Ok(())
}

/// 清理一个存储位置上这个文件系统更早的快照：连刚放好的 `just` 在内留最新的 `keep` 份，
/// `just` 本身不删。序号比它大的不删、也不占份数：它们取自恢复之前，里面可能有现在没有的改动。
/// 别的文件系统的、名字读不懂的文件不动。返回删掉的份数和序号更大的份数。
fn prune(store: &dyn ObjectStore, just: &SnapshotName, keep: usize) -> (usize, usize) {
    let Ok(names) = store.list_snapshots() else {
        return (0, 0);
    };
    let ours = names
        .into_iter()
        .filter_map(|n| SnapshotName::parse(&n).map(|s| (s.order(), n, s)))
        .filter(|(_, _, s)| s.fs_id == just.fs_id && s != just);
    let (newer, mut others): (Vec<_>, Vec<_>) = ours.partition(|(_, _, s)| s.seq > just.seq);
    // 新的在前；一样新的按名字，结果是确定的。
    others.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
    let mut removed = 0;
    for (_, n, _) in others.into_iter().skip(keep.saturating_sub(1)) {
        if store.delete_snapshot(&n).is_ok() {
            removed += 1;
        }
    }
    (removed, newer.len())
}

/// 一个存储位置上这个文件系统的快照。
#[derive(Clone, Debug)]
pub struct LocationSnapshots {
    pub location: String,
    /// 新的在前；读不出时是原因。
    pub snapshots: Result<Vec<SnapshotName>, String>,
}

/// 列出各个已接入的存储位置上这个文件系统的快照。
pub fn list(layer: &DataLayer) -> Result<Vec<LocationSnapshots>, DataError> {
    let fs_id = layer.meta().fs_id()?;
    let mut locations = layer.location_view();
    locations.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(locations
        .into_iter()
        .map(|l| LocationSnapshots {
            snapshots: match layer.store_of(l.id) {
                None => Err("没有接入".into()),
                Some(s) => match s.list_snapshots() {
                    Ok(names) => {
                        let mut v: Vec<SnapshotName> = names
                            .iter()
                            .filter_map(|n| SnapshotName::parse(n))
                            .filter(|s| s.fs_id == fs_id)
                            .collect();
                        v.sort_by_key(|a| std::cmp::Reverse(a.order()));
                        Ok(v)
                    }
                    Err(StorageError::Unsupported) => Err("驱动没有快照区".into()),
                    Err(e) => Err(e.to_string()),
                },
            },
            location: l.name,
        })
        .collect())
}

// ---- 恢复：不需要元数据库 ----

/// 用户给出的一个存储位置：给人看的说法（本地目录就是路径）和打开的实例。
pub struct Source {
    pub label: String,
    pub store: Arc<dyn ObjectStore>,
}

/// 在给出的存储位置里找到的快照。
#[derive(Clone, Debug)]
pub struct Found {
    pub name: SnapshotName,
    /// 在哪些存储位置上（[`Source::label`]）。
    pub sources: Vec<String>,
}

/// 扫一遍给出的存储位置的快照区：按文件系统分组，各组新的在前。读不出的存储位置和原因另外列出。
#[allow(clippy::type_complexity)]
pub fn scan(
    sources: &[Source],
) -> (
    std::collections::BTreeMap<String, Vec<Found>>,
    Vec<(String, String)>,
) {
    let mut by_fs: std::collections::BTreeMap<String, Vec<Found>> = Default::default();
    let mut problems = Vec::new();
    for s in sources {
        let names = match s.store.list_snapshots() {
            Ok(n) => n,
            Err(StorageError::Unsupported) => {
                problems.push((s.label.clone(), "驱动没有快照区".into()));
                continue;
            }
            Err(e) => {
                problems.push((s.label.clone(), e.to_string()));
                continue;
            }
        };
        for n in names {
            let Some(parsed) = SnapshotName::parse(&n) else {
                continue;
            };
            let group = by_fs.entry(parsed.fs_id.clone()).or_default();
            match group.iter_mut().find(|f| f.name == parsed) {
                Some(f) => f.sources.push(s.label.clone()),
                None => group.push(Found {
                    name: parsed,
                    sources: vec![s.label.clone()],
                }),
            }
        }
    }
    for group in by_fs.values_mut() {
        group.sort_by_key(|a| std::cmp::Reverse(a.name.order()));
    }
    (by_fs, problems)
}

/// 恢复的结果。
#[derive(Clone, Debug)]
pub struct Recovered {
    pub name: SnapshotName,
    /// 从哪个存储位置取回的。
    pub source: String,
    /// 更新的、没通过核对而跳过的：（名字，存储位置，原因）。
    pub skipped: Vec<(String, String, String)>,
}

/// `found`（一个文件系统的，新的在前）里序号没有 `chosen` 大、时间却比它晚的快照。有的话，这些快照不是
/// 前后一致的一段：多半是从更早的快照或备份恢复过，`chosen` 取自恢复之前，它们取自恢复之后，用户要的
/// 多半是它们；也可能是时钟走错过。不看现在几点：恢复用的这台机器的时钟也可能不准。
pub fn later_than<'a>(found: &'a [Found], chosen: &SnapshotName) -> Vec<&'a Found> {
    found
        .iter()
        .filter(|f| f.name.order() < chosen.order() && f.name.at_ms > chosen.at_ms)
        .collect()
}

/// 每段历史最多列出几份。
const LISTED: usize = 8;

/// 有两段历史、要用户指定用哪一份时的说法：两段各有哪些快照。
fn two_histories(found: &[Found], later: &[&Found]) -> String {
    let list = |v: Vec<&Found>| {
        let now = crate::tasks::now_ms();
        let mut out = String::new();
        for f in v.iter().take(LISTED) {
            out += &format!(
                "\n  第 {} 份，取于 {}{}，在 {}\n    {}",
                f.name.seq,
                readable_time(f.name.at_ms),
                if f.name.at_ms > now {
                    "（比现在晚：取它时或者现在的时钟不准）"
                } else {
                    ""
                },
                f.sources.join("、"),
                f.name.format()
            );
        }
        if v.len() > LISTED {
            out += &format!("\n  还有 {} 份，用 --list 看", v.len() - LISTED);
        }
        out
    };
    let is_later = |f: &&Found| later.iter().any(|l| l.name == f.name);
    format!(
        "找到的快照里，有的序号更小、时间却更晚，像是两段历史：以前从旧的快照或备份恢复过，之后又取了新的快照（也可能只是时钟走错过）。\
         分不出要用哪一段，所以什么也没有写。请用 --snapshot 名字 指定一份；如果确实恢复过、时钟也没有错，要的多半是时间更晚的那一段里最新的一份。\n\
         序号更大的（恢复之前取的，或者两段共有的）：{}\n\
         时间更晚的（恢复之后取的）：{}",
        list(found.iter().filter(|f| !is_later(f)).collect()),
        list(later.to_vec())
    )
}

/// 从给出的存储位置里找这个文件系统（`fs_id`；不给时要求只有一个文件系统）最新的好快照，
/// 写成 `target`（不能已存在）。从新到旧逐份试：取回到 `target` 旁边的临时文件，核对大小、
/// 校验和、完整性和库里记的文件系统 id；同一份在几个存储位置上时一个不行试另一个。
/// `pick` 给了时只用这个名字的那一份；没有给、又有序号更小时间却更晚的（见 [`later_than`]）时，
/// 不替用户选，什么也不写。
pub fn recover(
    sources: &[Source],
    fs_id: Option<&str>,
    pick: Option<&str>,
    target: &Path,
) -> Result<Recovered, String> {
    if target.exists() {
        return Err(format!("{} 已存在，不覆盖", target.display()));
    }
    recovery::refuse_leftovers(target)?;
    let (by_fs, problems) = scan(sources);
    let picked = match pick.map(str::trim) {
        Some(p) => Some(
            by_fs
                .values()
                .flatten()
                .find(|f| f.name.format() == p)
                .ok_or_else(|| {
                    format!("给出的存储位置里没有名叫 {p} 的快照，用 --list 看有哪些")
                })?,
        ),
        None => None,
    };
    let fs_id = fs_id.or(picked.map(|f| f.name.fs_id.as_str()));
    let found = match fs_id {
        Some(id) => by_fs
            .get(&id.trim().to_ascii_lowercase())
            .ok_or_else(|| format!("给出的存储位置里没有文件系统 {id} 的快照"))?,
        None => match by_fs.len() {
            0 => {
                let why = if problems.is_empty() {
                    String::new()
                } else {
                    format!(
                        "（{}）",
                        problems
                            .iter()
                            .map(|(l, r)| format!("{l}：{r}"))
                            .collect::<Vec<_>>()
                            .join("；")
                    )
                };
                return Err(format!("给出的存储位置里没有找到元数据库快照{why}"));
            }
            1 => by_fs.values().next().expect("刚看过有一个"),
            _ => {
                return Err(format!(
                    "给出的存储位置里有 {} 个文件系统的快照：{}。请用 --fs 指定一个",
                    by_fs.len(),
                    by_fs
                        .iter()
                        .map(|(id, v)| format!(
                            "{id}（最新的取于 {}）",
                            format_time(v[0].name.at_ms)
                        ))
                        .collect::<Vec<_>>()
                        .join("、")
                ));
            }
        },
    };
    let highest = found.iter().map(|f| f.name.seq).max().unwrap_or(0);
    let mut skipped = Vec::new();
    for f in found {
        if picked.is_some_and(|p| p.name != f.name) {
            continue;
        }
        if picked.is_none() {
            let later = later_than(found, &f.name);
            if !later.is_empty() {
                let mut why = two_histories(found, &later);
                if !skipped.is_empty() {
                    why += &format!("\n没有通过核对、不能用的：{}", bad_ones(&skipped));
                }
                return Err(why);
            }
        }
        let name = f.name.format();
        for label in &f.sources {
            let Some(src) = sources.iter().find(|s| &s.label == label) else {
                continue;
            };
            match fetch(src.store.as_ref(), &f.name, highest, target) {
                Ok(()) => {
                    return Ok(Recovered {
                        name: f.name.clone(),
                        source: label.clone(),
                        skipped,
                    });
                }
                // 换一份快照也一样：只说一次，不当成快照不好。
                Err(Refused::Target(why)) => return Err(why),
                Err(Refused::Newer(why)) => {
                    let older = found.iter().find(|o| o.name.order() < f.name.order());
                    return Err(format!(
                        "{label} 上的 {name}：{why}{}",
                        match older {
                            Some(o) if picked.is_none() => format!(
                                "。更早的快照不自动用，免得悄悄丢掉这之间的改动；确定要用更早的，用 --snapshot 指定，例如 --snapshot {}",
                                o.name.format()
                            ),
                            _ => String::new(),
                        }
                    ));
                }
                Err(Refused::Bad(why)) => skipped.push((name.clone(), label.clone(), why)),
            }
        }
    }
    Err(format!("没有一份快照通过核对：{}", bad_ones(&skipped)))
}

/// 没通过核对的快照和原因。
fn bad_ones(skipped: &[(String, String, String)]) -> String {
    skipped
        .iter()
        .map(|(n, l, r)| format!("{l} 上的 {n}：{r}"))
        .collect::<Vec<_>>()
        .join("；")
}

/// 一份快照没有恢复成的原因。
enum Refused {
    /// 这份快照取不回来或者没通过核对：换一份再试。
    Bad(String),
    /// 更新的版本的程序取的，这个程序打不开。
    Newer(String),
    /// 目标那一侧做不成（写不进去、盘满了等）。
    Target(String),
}

/// 写到目标那一侧的输出：记下写的时候出的错，和读快照出的错分开。
struct Output {
    file: std::fs::File,
    error: Option<String>,
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.file
            .write(buf)
            .inspect_err(|e| self.error = Some(e.to_string()))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// 取回一份快照，核对之后放到 `target`（不覆盖），序号从 `highest`（找到的里最大的）往下排。
fn fetch(
    store: &dyn ObjectStore,
    name: &SnapshotName,
    highest: u64,
    target: &Path,
) -> Result<(), Refused> {
    use Refused::{Bad, Newer, Target};
    let tmp = TempFile::beside(target, recovery::RECOVER);
    let at = |e: std::io::Error| Target(format!("{}：{e}", tmp.0.display()));
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        // 它会成为元数据库：只有属主能读写。
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let file = o.open(&tmp.0).map_err(at)?;
        let mut out = Output { file, error: None };
        let got = store.get_snapshot(&name.format(), &mut out);
        if let Some(e) = out.error {
            return Err(Target(format!("{}：{e}", tmp.0.display())));
        }
        got.map_err(|e| Bad(format!("取不回来：{e}")))?;
        out.file.sync_all().map_err(at)?;
    }
    let (size, crc) = sum_file(&tmp.0).map_err(at)?;
    if size != name.size || crc != name.crc {
        return Err(Bad("大小或校验和和名字里写的不一样".into()));
    }
    {
        let bad = |e: rusqlite::Error| Bad(e.to_string());
        let c = recovery::open_untouched(&tmp.0).map_err(bad)?;
        let version = recovery::version_of(&c).map_err(bad)?;
        if version > crate::meta::SCHEMA_VERSION {
            return Err(Newer(recovery::newer_schema(version)));
        }
        Meta::check_connection(&c).map_err(|e| Bad(e.to_string()))?;
        let inside: String = c
            .query_row("SELECT value FROM param WHERE key='fs_id'", [], |r| {
                r.get(0)
            })
            .map_err(|e| Bad(format!("库里没有文件系统 id：{e}")))?;
        if inside != name.fs_id {
            return Err(Bad(format!(
                "库里记的文件系统 id 是 {inside}，和名字里的不一样"
            )));
        }
    }
    recovery::prepare(
        &tmp.0,
        recovery::Origin::Snapshot,
        Some(name.at_ms),
        highest,
    )
    .map_err(|e| Target(format!("{}：{e}", tmp.0.display())))?;
    recovery::install(&tmp.0, target).map_err(Target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_temporary_copy_needs_its_size_and_a_small_margin() {
        const MIB: u64 = 1024 * 1024;
        assert_eq!(needed_for_copy(0), 64 * MIB);
        assert_eq!(needed_for_copy(100 * MIB), 164 * MIB);
        assert_eq!(needed_for_copy(100 * 1024 * MIB), 105 * 1024 * MIB);
        assert_eq!(needed_for_copy(u64::MAX), u64::MAX);
    }
}
