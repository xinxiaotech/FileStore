//! 元数据库快照：把元数据库的一致拷贝放进存储位置的快照区，元数据库丢失时从那里恢复。
//!
//! - 取：[`take`] 在使用中取一份快照（见 [`Meta::snapshot_to`]），放到所有能接收新数据的存储位置，
//!   读回核对，再清理这个存储位置上更早的快照（只留最新的 [`keep`] 份）。它是一种后台任务
//!   （[`crate::tasks::Kind::Snapshot`]），常驻进程按 [`every`] 定期做，也可以手动做。
//! - 名字：`fs-<文件系统 id>-<序号>-<UTC 时间到毫秒>-<大小>-<CRC32>.<样子>`（[`SnapshotName`]），不要
//!   元数据库也能认出属于哪个文件系统、怎样核对。新旧按序号比（每取一份加一，记在元数据库里），
//!   不按时间：时钟可能不准。样子（[`Form`]）是 `db`（以前的，原样）、`db.zst`（压缩过的）、
//!   `db.zst.enc`（压缩之后加密的，有存储位置启用了加密时放到哪里都是它）。大小和 CRC32 说的是存下的
//!   字节。
//! - 恢复：[`scan`] 和 [`recover`] 只用存储位置的实例，不需要元数据库。

use rusqlite::OptionalExtension;
use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use crate::data::{DataError, DataLayer};
use crate::keys::store::{MasterStore, StoredMaster};
use crate::keys::stream::{Head, OpenError, Sealer};
use crate::keys::{KeyId, LockedKey, Secret};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, ObservedState};
use crate::recovery::{self, TempFile};
use crate::storage::{LocationId, ObjectStore, StorageError};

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
/// 定期做时，经过网络的存储位置至少隔这么久才再放一份：每份都是整个元数据库，占流量。
pub const NETWORK_EVERY_MS: u64 = DAY_MS;
/// 压缩的档次：比 object 用的多省一些，快照不在写入的路上。
const ZSTD_LEVEL: i32 = 3;

const EVERY_KEY: &str = "snapshot_every";
const KEEP_KEY: &str = "snapshot_keep";
const LAST_KEY: &str = "snapshot_last";
const LAST_OK_KEY: &str = "snapshot_last_ok";
const SEQ_KEY: &str = "snapshot_seq";
/// 尽快再做一次（启用了加密、换了主密钥）：值不看。
const SOON_KEY: &str = "snapshot_soon";
/// 正在取的（或者取到一半程序就停了的）快照用哪把主密钥锁：放好、记下之前，旧主密钥不能算没有用了。
const TAKING_KEY: &str = "snapshot_taking";
/// 这一份取的时间，和序号一样取之前写进去：名字没有认证，恢复时拿它们和名字对。
const TAKEN_KEY: &str = "snapshot_taken";
/// 做过的加密的手动备份：每行一份，锁着它的主密钥、时间、文件名。
const BACKUPS_KEY: &str = "encrypted_backups";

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

/// 一份快照存成什么样。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// 原样的数据库文件，以前的版本取的。
    Plain,
    /// 压缩过的。
    Compressed,
    /// 压缩之后加密的。
    Encrypted,
}

impl Form {
    fn suffix(self) -> &'static str {
        match self {
            Form::Plain => ".db",
            Form::Compressed => ".db.zst",
            Form::Encrypted => ".db.zst.enc",
        }
    }
}

/// 快照的名字里写着的东西。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotName {
    /// 文件系统 id，32 个小写十六进制字符。
    pub fs_id: String,
    /// 序号：这个文件系统的第几份快照，越大越新。
    pub seq: u64,
    /// 取快照的时间（毫秒，UTC）。
    pub at_ms: u64,
    /// 存下的大小和校验和。
    pub size: u64,
    pub crc: u32,
    pub form: Form,
}

impl SnapshotName {
    /// 比新旧用的：先比序号，序号相同（同一个文件系统的两份拷贝各自取的）再比时间。
    pub fn order(&self) -> (u64, u64) {
        (self.seq, self.at_ms)
    }

    /// 写成名字：`fs-<id>-<00000042>-<20261222T101500123Z>-<大小>-<crc>.db.zst`。
    pub fn format(&self) -> String {
        format!(
            "fs-{}-{:08}-{}-{}-{:08x}{}",
            self.fs_id,
            self.seq,
            format_time(self.at_ms),
            self.size,
            self.crc,
            self.form.suffix()
        )
    }

    /// 从名字读回来；不是这个写法的返回 `None`。
    pub fn parse(name: &str) -> Option<SnapshotName> {
        let rest = name.strip_prefix("fs-")?;
        let (rest, form) = [Form::Plain, Form::Compressed, Form::Encrypted]
            .into_iter()
            .find_map(|f| Some((rest.strip_suffix(f.suffix())?, f)))?;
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
            form,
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
    /// 上一份还在、之后元数据库没有改动，不用再放的存储位置。
    pub unchanged: Vec<String>,
    /// 经过网络、上一份放了还不到一天，这次不放的存储位置。
    pub recent: Vec<String>,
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
    /// 至少有一个存储位置上有够新的一份：这次放成的，或者上一份还能用、不用再放。
    pub fn ok(&self) -> bool {
        !(self.written.is_empty() && self.unchanged.is_empty() && self.recent.is_empty())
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
        } else if self.written.is_empty() && self.ok() {
            format!("{cancelled}元数据库快照这次不用放")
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
        if !self.unchanged.is_empty() {
            s += &format!(
                "；上一份之后没有改动，不用再放：{}",
                self.unchanged.join("、")
            );
        }
        if !self.recent.is_empty() {
            s += &format!(
                "；经过网络，一天最多放一次，这次不放：{}",
                self.recent.join("、")
            );
        }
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
        for n in &self.unchanged {
            out += &format!("\nsame\t{}", clean(n));
        }
        for n in &self.recent {
            out += &format!("\nrecent\t{}", clean(n));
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
                (Some("same"), Some(n), None) => r.unchanged.push(n.into()),
                (Some("recent"), Some(n), None) => r.recent.push(n.into()),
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
    let _ = meta.put_param(TAKING_KEY, None);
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
///
/// 要尽快做一次（[`ask_soon`]）时，不管间隔、开没开定期做，马上做；上次没有放成的一样过一会儿再试。
pub fn next_at(meta: &Meta) -> Result<Option<u64>, DataError> {
    if meta.get_param(SOON_KEY)?.is_some() {
        let failed = last(meta)?.0.filter(|l| !l.ok());
        let now = crate::tasks::now_ms();
        return Ok(Some(
            failed
                .filter(|l| l.at_ms <= now)
                .map_or(0, |l| l.at_ms.saturating_add(RETRY_MS)),
        ));
    }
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

/// 下一次快照的时间：[`next_at`]，或者有能放的存储位置上还是不该再留着的旧快照（没有加密的、旧主密钥
/// 锁着的）时马上做；试过没成的隔 [`RETRY_MS`] 再试。它离线、只读期间换的主密钥，上线之后靠这个补上。
pub fn due_at(layer: &DataLayer) -> Result<Option<u64>, DataError> {
    let meta = layer.meta();
    let regular = next_at(meta)?;
    let now = crate::tasks::now_ms();
    let last = last(meta)?.0.filter(|l| l.at_ms <= now);
    let mut next = regular;
    let size = last.as_ref().map_or(0, |r| r.size);
    for l in layer.location_view() {
        if cannot_take(layer, &l, size).is_some() || !wants_replacing(meta, l.id)? {
            continue;
        }
        // 上面有序号更大的、不替用户删的：再放也换不掉，等用户删。
        if last
            .as_ref()
            .is_some_and(|r| r.newer.iter().any(|(n, _)| *n == l.name))
        {
            continue;
        }
        let tried = last.as_ref().filter(|r| {
            r.error.is_some()
                || r.failed.iter().any(|(n, _)| *n == l.name)
                || r.written.contains(&l.name)
                || r.unchanged.contains(&l.name)
        });
        let at = tried.map_or(0, |r| r.at_ms.saturating_add(RETRY_MS));
        next = Some(next.map_or(at, |n| n.min(at)));
    }
    Ok(next)
}

/// 这个存储位置上的快照要换：该加密的没有加密，是旧主密钥锁着的，该删的更早的没有删掉；怀疑泄露之前取的也
/// 都要换（不加密的里面有那时锁好的密钥；旁边更早的可能是泄露了的主密钥锁着的）。
pub(crate) fn wants_replacing(meta: &Meta, loc: LocationId) -> Result<bool, DataError> {
    let (used, current) =
        meta.with(|c| Ok((crate::keys::in_use(c)?, crate::keys::current_master(c)?)))?;
    let leaked = crate::encryption::leaked_at(meta)?;
    if current.is_none() || !used && leaked.is_none() {
        return Ok(false);
    }
    let Some(p) = placed(meta, loc)? else {
        return Ok(true);
    };
    let early = leaked.is_some_and(|at| p.at_ms < at);
    Ok(!p.no_area() && (p.leftover || p.master != current.filter(|_| used) || early))
}

/// 怀疑主密钥泄露之后，这个存储位置上的旧快照还没有全部换掉。
fn replacing_leaked(meta: &Meta, loc: LocationId) -> Result<bool, DataError> {
    Ok(crate::encryption::leaked_at(meta)?.is_some() && wants_replacing(meta, loc)?)
}

/// 请求尽快做一次快照：启用了加密、换了主密钥之后，存储位置上的旧快照要换掉。
pub(crate) fn ask_soon(c: &rusqlite::Connection) -> Result<(), DataError> {
    c.execute(
        "INSERT OR REPLACE INTO param(key, value) VALUES(?1, '1')",
        [SOON_KEY],
    )?;
    Ok(())
}

/// 一个存储位置上最近一次放好的快照：这之后没有改动就不用再放。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Placed {
    /// 内容的摘要，见 [`content_digest`]。
    digest: String,
    at_ms: u64,
    /// 锁着它的主密钥；没有加密时没有。
    pub master: Option<KeyId>,
    /// 驱动没有快照区时是 `-`。
    name: String,
    /// 该删的更早的没有删掉：可能有没有加密的，也可能有旧主密钥锁着的。
    pub leftover: bool,
}

impl Placed {
    /// 驱动没有快照区，上面没有快照。
    pub fn no_area(&self) -> bool {
        self.name == "-"
    }
}

/// 各存储位置上最近一次放好的快照；没有放过、不知道的不在里面。
pub(crate) fn all_placed(meta: &Meta) -> Result<Vec<(LocationId, Placed)>, DataError> {
    let ids = meta.with(|c| crate::locations::ids(c))?;
    let placed = |id| Ok(placed(meta, id)?.map(|p| (id, p)));
    ids.into_iter()
        .filter_map(|id| placed(id).transpose())
        .collect()
}

/// 正在取的快照用的主密钥。
pub(crate) fn taking_with(meta: &Meta) -> Result<Option<KeyId>, DataError> {
    Ok(meta
        .get_param(TAKING_KEY)?
        .as_deref()
        .and_then(KeyId::parse))
}

/// 用一把主密钥做过的加密的手动备份。
pub(crate) struct EncryptedBackups {
    pub master: KeyId,
    pub count: usize,
    /// 最近的一份：什么时候做的，文件名。
    pub at_ms: u64,
    pub name: String,
}

/// 做过的加密的手动备份，一把主密钥一条。程序不知道用户后来删了没有。
pub(crate) fn encrypted_backups(meta: &Meta) -> Result<Vec<EncryptedBackups>, DataError> {
    let text = meta.get_param(BACKUPS_KEY)?.unwrap_or_default();
    let line = |l: &str| {
        let mut f = l.splitn(4, ' ');
        Some(EncryptedBackups {
            master: KeyId::parse(f.next()?)?,
            count: f.next()?.parse().ok()?,
            at_ms: f.next()?.parse().ok()?,
            name: f.next()?.to_string(),
        })
    };
    Ok(text.lines().filter_map(line).collect())
}

fn note_backup(meta: &Meta, master: KeyId, dest: &Path) -> Result<(), DataError> {
    let mut all = encrypted_backups(meta)?;
    let before = all.iter().find(|b| b.master == master);
    let count = before.map_or(0, |b| b.count) + 1;
    all.retain(|b| b.master != master);
    let name = dest.file_name().unwrap_or(dest.as_os_str());
    all.push(EncryptedBackups {
        master,
        count,
        at_ms: crate::tasks::now_ms(),
        name: name.to_string_lossy().replace(['\n', '\r'], " "),
    });
    let line = |b: &EncryptedBackups| format!("{} {} {} {}", b.master, b.count, b.at_ms, b.name);
    let lines: Vec<String> = all.iter().map(line).collect();
    meta.put_param(BACKUPS_KEY, Some(&lines.join("\n")))
}

fn placed_key(loc: LocationId) -> String {
    format!("snapshot_at.{loc}")
}

fn placed(meta: &Meta, loc: LocationId) -> Result<Option<Placed>, DataError> {
    Ok(meta.get_param(&placed_key(loc))?.and_then(|s| {
        let mut f = s.split(' ');
        Some(Placed {
            digest: f.next()?.to_string(),
            at_ms: f.next()?.parse().ok()?,
            master: match f.next()? {
                "-" => None,
                m => Some(KeyId::parse(m)?),
            },
            name: f.next()?.to_string(),
            leftover: f.next() == Some("leftover"),
        })
    }))
}

fn note_placed(meta: &Meta, loc: LocationId, p: &Placed) -> Result<(), DataError> {
    let master = p.master.map_or("-".to_string(), |m| m.to_string());
    let leftover = if p.leftover { " leftover" } else { "" };
    let text = format!("{} {} {master} {}{leftover}", p.digest, p.at_ms, p.name);
    meta.put_param(&placed_key(loc), Some(&text))
}

/// 一份取好的快照里有意义的内容的摘要：和上一份比，看有没有改动。不算恢复之后没有用处的，和只是做了
/// 一遍维护就会变的：任务记录、后台事件、待删除表、副本的核对时间和到期时间、快照自己的记录。
fn content_digest(path: &Path) -> Result<String, DataError> {
    use sha2::{Digest, Sha256};
    let c =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut h = Sha256::new();
    // 升级过结构的算有改动。
    let version = recovery::version_of(&c)?;
    h.update(version.to_le_bytes());
    let tables: Vec<String> = c
        .prepare(
            "SELECT name FROM sqlite_master WHERE type='table'
               AND name NOT IN ('task_record', 'event', 'gc_queue') AND name NOT LIKE 'sqlite_%'
             ORDER BY name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for table in tables {
        let columns: Vec<String> = c
            .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")?
            .query_map([&table], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|n| table != "replica" || !matches!(n.as_str(), "verified_at" | "expire_at"))
            .collect();
        let only = match table.as_str() {
            "param" => {
                r"WHERE key NOT LIKE 'snapshot\_%' ESCAPE '\' AND key NOT LIKE '%last%check%'
                 AND key NOT IN ('reconcile_requested')"
            }
            _ => "",
        };
        h.update(format!("\0{table}\0{}\0", columns.join(",")));
        let mut st = c.prepare(&format!(
            "SELECT {} FROM {table} {only}",
            columns.join(", ")
        ))?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            for i in 0..columns.len() {
                use rusqlite::types::ValueRef;
                match r.get_ref(i)? {
                    ValueRef::Null => h.update([0]),
                    ValueRef::Integer(v) => {
                        h.update([1]);
                        h.update(v.to_le_bytes());
                    }
                    ValueRef::Real(v) => {
                        h.update([2]);
                        h.update(v.to_le_bytes());
                    }
                    ValueRef::Text(v) | ValueRef::Blob(v) => {
                        h.update([3]);
                        h.update((v.len() as u64).to_le_bytes());
                        h.update(v);
                    }
                }
            }
        }
    }
    Ok(crate::util::hex(&h.finalize()[..16]))
}

/// 用来加密快照和备份的：文件系统 id、当前的主密钥、锁着的旧主密钥。
struct Lock {
    fs: [u8; 16],
    master: (KeyId, Secret),
    old: Vec<LockedKey>,
}

/// 有存储位置启用了加密时，放出去的都要加密：取出要用的主密钥。没有主密钥时报错，不能退回不加密的。
fn lock_for(meta: &Meta) -> Result<Option<Lock>, DataError> {
    let (used, current, old) = meta.with(|c| {
        Ok((
            crate::keys::in_use(c)?,
            crate::keys::current_master(c)?,
            crate::keys::old_masters(c)?,
        ))
    })?;
    let Some(id) = current.filter(|_| used) else {
        return Ok(None);
    };
    let secret = meta.master(id).map_err(|e| {
        DataError::Invalid(match e {
            crate::keys::KeyError::NoMaster(id) => format!(
                "元数据库快照和备份要用主密钥加密，这台机器上没有它（编号 {}）：先导入它的备份（key import，或者网页的“加密”页）",
                id.short()
            ),
            e => format!("元数据库快照和备份要用主密钥加密，但是{e}"),
        })
    })?;
    Ok(Some(Lock {
        fs: crate::keys::fs_bytes(meta)?,
        master: (id, secret),
        old,
    }))
}

/// 把 `src`（一份完整的数据库文件）压缩、按 `lock` 加密，写成新文件 `dest`（只有本人能读写），落盘。
fn pack(src: &Path, dest: &Path, lock: Option<&Lock>) -> std::io::Result<()> {
    let mut from = std::fs::File::open(src)?;
    let out = std::io::BufWriter::with_capacity(1 << 18, crate::meta::new_private_file(dest)?);
    let compress = |from: &mut std::fs::File, out: &mut dyn Write| -> std::io::Result<()> {
        let mut z = zstd::stream::write::Encoder::new(out, ZSTD_LEVEL)?;
        z.include_checksum(true)?;
        std::io::copy(from, &mut z)?;
        z.finish()?;
        Ok(())
    };
    let out = match lock {
        Some(l) => {
            let mut sealer = Sealer::new(out, l.fs, (l.master.0, &l.master.1), &l.old)?;
            compress(&mut from, &mut sealer)?;
            sealer.finish()?
        }
        None => {
            let mut out = out;
            compress(&mut from, &mut out)?;
            out
        }
    };
    out.into_inner().map_err(|e| e.into_error())?.sync_all()
}

/// 把元数据库的一份备份写成 `dest`（不能已存在）。有存储位置启用了加密、又没有要求 `plain` 时是加密的
/// （和加密的快照一样的格式），否则是原样的数据库文件。返回是不是加密的。
pub fn backup(meta: &Meta, dest: &Path, plain: bool) -> Result<bool, DataError> {
    let lock = if plain { None } else { lock_for(meta)? };
    let Some(lock) = lock else {
        meta.backup_to(dest)?;
        return Ok(false);
    };
    if dest.symlink_metadata().is_ok() {
        return Err(DataError::Meta(format!(
            "{} 已存在，不覆盖",
            dest.display()
        )));
    }
    // 没有加密的拷贝只留在元数据库旁边，用完就删，不到用户指定的地方去。
    let tmp = temp_file(meta);
    meta.backup_to(&tmp.0)?;
    let at = |e: std::io::Error| DataError::Meta(format!("{}：{e}", dest.display()));
    let written = pack(&tmp.0, dest, Some(&lock))
        .and_then(|()| crate::storage::local::sync_dir(dir_of(dest)));
    if let Err(e) = written {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = std::fs::remove_file(dest);
        }
        return Err(at(e));
    }
    // 换主密钥之后靠它说清旧主密钥还有什么用得上；备份已经做成，记不下不算失败。
    let _ = note_backup(meta, lock.master.0, dest);
    Ok(true)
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
///
/// 上一份之后元数据库没有改动、它又还在的存储位置不再放。
pub fn take(
    layer: &DataLayer,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<SnapshotReport, DataError> {
    take_with(layer, false, progress)
}

/// 同 [`take`]；`scheduled` 是定期做的：经过网络的存储位置一天最多放一次（[`NETWORK_EVERY_MS`]）。
pub fn take_with(
    layer: &DataLayer,
    scheduled: bool,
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
    // 尽快做一次的请求：做着的时候又来的留着。
    let asked = meta.get_param(SOON_KEY)?.is_some();
    if asked {
        meta.put_param(SOON_KEY, None)?;
    }
    let ask_again = |r: &SnapshotReport| {
        if asked && (!r.ok() || r.cancelled) {
            let _ = meta.with(|c| ask_soon(c));
        }
    };
    let fail = |report: SnapshotReport, e: String| {
        ask_again(&SnapshotReport::default());
        fail(report, e)
    };
    // 要加密而没有主密钥时一份也不放：不能退回不加密的。
    // 先记下用哪一把再取它：这之后换主密钥的看得到记的，这之前换的这里拿到的就是新的。
    let lock = loop {
        let now = meta.with(|c| crate::keys::current_master(c))?;
        meta.put_param(TAKING_KEY, now.map(|m| m.to_string()).as_deref())?;
        match lock_for(meta) {
            Ok(l) if l.as_ref().is_none_or(|l| Some(l.master.0) == now) => break l,
            Ok(_) => {}
            Err(e) => return fail(report, e.to_string()),
        }
    };
    let master = lock.as_ref().map(|l| l.master.0);
    // 先记下序号再取：快照里的序号就是它自己的，从它恢复之后接着往下排。
    let seq = match next_seq(meta) {
        Ok(n) => n,
        Err(e) => return fail(report, e.to_string()),
    };
    if let Err(e) = meta.put_param(TAKEN_KEY, Some(&report.at_ms.to_string())) {
        return fail(report, e.to_string());
    }
    let tmp = temp_file(meta);
    if let Err(e) = meta.snapshot_to(&tmp.0) {
        return fail(report, e.to_string());
    }
    let digest = match content_digest(&tmp.0) {
        Ok(d) => d,
        Err(e) => return fail(report, e.to_string()),
    };
    let packed = temp_file(meta);
    if let Err(e) = pack(&tmp.0, &packed.0, lock.as_ref()) {
        return fail(report, format!("压缩取好的快照时出错：{e}"));
    }
    drop(tmp);
    let (size, crc) = match sum_file(&packed.0) {
        Ok(v) => v,
        Err(e) => return fail(report, format!("读不出取好的快照：{e}")),
    };
    let name = SnapshotName {
        fs_id: fs_id.clone(),
        seq,
        at_ms: report.at_ms,
        size,
        crc,
        form: match &lock {
            Some(_) => Form::Encrypted,
            None => Form::Compressed,
        },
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
        // 上一份还在、是现在这样存的：没有改动就不用再放；定期做的，网络上的隔够一天再放。
        // 怀疑主密钥泄露之后还没有换完的，总要再放。
        let last = match replacing_leaked(meta, l.id)? {
            true => None,
            false => placed(meta, l.id)?,
        };
        if let Some(p) = last.filter(|p| p.master == master) {
            let same = p.digest == digest;
            let recent = scheduled
                && store.network()
                && p.at_ms <= report.at_ms
                && report.at_ms - p.at_ms < NETWORK_EVERY_MS;
            let there = (same || recent)
                && store
                    .list_snapshots()
                    .is_ok_and(|names| names.contains(&p.name));
            if there {
                // 上次没有删掉的，再删一次。
                if p.leftover
                    && let Some(kept) = SnapshotName::parse(&p.name)
                {
                    let done = prune(store.as_ref(), &kept, keep, false);
                    report.pruned += done.removed;
                    let leftover = done.failed;
                    note_placed(meta, l.id, &Placed { leftover, ..p })?;
                }
                match same {
                    true => report.unchanged.push(l.name.clone()),
                    false => report.recent.push(l.name.clone()),
                }
                continue;
            }
        }
        match place(store.as_ref(), &packed.0, &report.name, size, crc) {
            Ok(()) => {
                report.written.push(l.name.clone());
                let mut now = Placed {
                    digest: digest.clone(),
                    at_ms: report.at_ms,
                    master,
                    name: report.name.clone(),
                    leftover: true,
                };
                note_placed(meta, l.id, &now)?;
                let leaked = replacing_leaked(meta, l.id)?;
                let done = prune(store.as_ref(), &name, keep, leaked);
                now.leftover = done.failed || leaked && !only_this_left(store.as_ref(), &name);
                note_placed(meta, l.id, &now)?;
                report.pruned += done.removed;
                if done.newer > 0 {
                    report.newer.push((l.name.clone(), done.newer));
                }
            }
            Err(StorageError::Unsupported) => {
                let none = Placed {
                    digest: "-".into(),
                    at_ms: report.at_ms,
                    master,
                    name: "-".into(),
                    leftover: false,
                };
                note_placed(meta, l.id, &none)?;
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
    ask_again(&report);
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
/// 别的文件系统的、名字读不懂的文件不动。
///
/// `just` 是加密的时，更早的没有加密的全部删掉，不管留几份：里面有全部文件名。`only` 时更早的一份也不
/// 留（怀疑主密钥泄露了）。
fn prune(store: &dyn ObjectStore, just: &SnapshotName, keep: usize, only: bool) -> Pruned {
    let Ok(names) = store.list_snapshots() else {
        return Pruned {
            failed: true,
            ..Default::default()
        };
    };
    let ours = names
        .into_iter()
        .filter_map(|n| SnapshotName::parse(&n).map(|s| (s.order(), n, s)))
        .filter(|(_, _, s)| s.fs_id == just.fs_id && s != just);
    let (newer, mut others): (Vec<_>, Vec<_>) = ours.partition(|(_, _, s)| s.seq > just.seq);
    // 新的在前；一样新的按名字，结果是确定的。
    others.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
    let open = |s: &SnapshotName| just.form == Form::Encrypted && s.form != Form::Encrypted;
    let (gone, others): (Vec<_>, Vec<_>) =
        others.into_iter().partition(|(_, _, s)| only || open(s));
    let mut done = Pruned {
        newer: newer.len(),
        ..Default::default()
    };
    for (_, n, _) in gone
        .into_iter()
        .chain(others.into_iter().skip(keep.saturating_sub(1)))
    {
        match store.delete_snapshot(&n) {
            Ok(()) => done.removed += 1,
            Err(StorageError::NotFound) => {}
            Err(_) => done.failed = true,
        }
    }
    done
}

/// [`prune`] 的结果。
#[derive(Default)]
struct Pruned {
    removed: usize,
    /// 序号更大、没有动的份数。
    newer: usize,
    /// 有该删的没有删掉。
    failed: bool,
}

/// 这个存储位置上这个文件系统的快照只剩 `just`。
fn only_this_left(store: &dyn ObjectStore, just: &SnapshotName) -> bool {
    store.list_snapshots().is_ok_and(|names| {
        let mut ours = names
            .iter()
            .filter_map(|n| SnapshotName::parse(n))
            .filter(|s| s.fs_id == just.fs_id);
        ours.all(|s| s == *just)
    })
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

/// 恢复时打开加密的快照和备份用的主密钥。
#[derive(Default)]
pub struct Unlock {
    /// 这台机器上放主密钥的目录：里面有这个文件系统的就直接用；恢复成功时把用得上的存进去。
    pub dir: Option<std::path::PathBuf>,
    /// 用户给出的。
    pub given: Vec<Secret>,
}

/// 没有恢复成。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoverError {
    /// 它是加密的，要用这个编号的主密钥，手上没有。
    NeedsMaster(KeyId, String),
    Other(String),
}

impl std::fmt::Display for RecoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecoverError::NeedsMaster(_, m) | RecoverError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl From<String> for RecoverError {
    fn from(m: String) -> Self {
        RecoverError::Other(m)
    }
}

impl From<RecoverError> for String {
    fn from(e: RecoverError) -> Self {
        e.to_string()
    }
}

/// 打开一个文件系统的快照用得上的主密钥，恢复时一路攒。
struct Opened {
    fs: [u8; 16],
    masters: HashMap<KeyId, Secret>,
    /// 见过的、和这个文件系统有关的主密钥：用户给的在里面才存到这台机器上。
    related: BTreeSet<KeyId>,
}

impl Opened {
    fn new(fs_id: &str, unlock: &Unlock) -> Result<Self, String> {
        let fs = crate::util::parse_hex16(fs_id).ok_or("文件系统 id 读不懂")?;
        let mut masters: HashMap<KeyId, Secret> = unlock
            .given
            .iter()
            .map(|s| (s.master_id(), s.clone()))
            .collect();
        if let Some(dir) = &unlock.dir {
            for m in MasterStore::new(dir, fs_id).load()? {
                masters.insert(m.id, m.secret);
            }
        }
        Ok(Self {
            fs,
            masters,
            related: BTreeSet::new(),
        })
    }

    /// 又见到一些锁着的旧主密钥（和锁着它们的）：打得开的打开。
    fn learn(&mut self, master: KeyId, old: &[LockedKey]) {
        self.related.insert(master);
        self.related
            .extend(old.iter().flat_map(|k| [k.id, k.locked_by]));
        crate::keys::open_chain(self.fs, &mut self.masters, old);
    }

    /// 存到这台机器上：用户给出的里和这个文件系统有关的，和恢复出来的元数据库当前的那一把（`current`，可能是
    /// 一路打开的，用户手里没有它的备份）。返回之后已经落盘。
    fn keep(&self, fs_id: &str, unlock: &Unlock, current: Option<KeyId>) -> Result<(), String> {
        let Some(dir) = &unlock.dir else {
            return Ok(());
        };
        let given = unlock.given.iter().map(|s| (s.master_id(), s));
        let mut useful: Vec<(KeyId, &Secret)> =
            given.filter(|(id, _)| self.related.contains(id)).collect();
        let backed_up = useful.len();
        if let Some(id) = current.filter(|id| !useful.iter().any(|(u, _)| u == id)) {
            useful.extend(self.masters.get(&id).map(|s| (id, s)));
        }
        if useful.is_empty() {
            return Ok(());
        }
        MasterStore::new(dir, fs_id)
            .update(|keys| {
                for (i, (id, s)) in useful.into_iter().enumerate() {
                    if keys.iter().any(|k| k.id == id) {
                        continue;
                    }
                    let it = StoredMaster {
                        id,
                        secret: s.clone(),
                        created_at_ms: crate::util::now_ms(),
                        confirmed: i < backed_up,
                    };
                    match i < backed_up {
                        // 放在最前：给出来的不是等着换上的。
                        true => keys.insert(0, it),
                        // 当前的放在最后：排在它后面的才是等着换上的，那些是以前的。
                        false => keys.push(it),
                    }
                }
            })
            .map(drop)
    }

    /// 要 `id` 那把而没有时的说法。
    fn missing(&self, id: KeyId, unlock: &Unlock) -> RecoverError {
        let need = format!("它是加密的，要用编号 {} 的主密钥打开", id.short());
        let m = match unlock.given.first() {
            None => format!("{need}：给出主密钥的备份再试"),
            Some(s) => format!(
                "{need}；给出的主密钥（编号 {}）输入得没有错，但不是这一把，找一下是不是还有别的备份",
                s.master_id().short()
            ),
        };
        RecoverError::NeedsMaster(id, m)
    }
}

/// 解开一份存下的快照或备份，写成 `dest`（不能已存在，只有本人能读写）。
fn unpack(src: &Path, form: Form, dest: &Path, opened: &mut Opened) -> Result<(), OpenError> {
    let mut from = std::io::BufReader::with_capacity(
        1 << 18,
        std::fs::File::open(src).map_err(OpenError::Io)?,
    );
    let to = crate::meta::new_private_file(dest).map_err(OpenError::Write)?;
    // 没有加密的快照谁都能造：解开之后大得离谱的不要，免得把盘写满。元数据库压得到原来的几分之一。
    let limit = match form {
        Form::Encrypted => u64::MAX,
        _ => from
            .get_ref()
            .metadata()
            .map_err(OpenError::Io)?
            .len()
            .saturating_mul(256)
            .saturating_add(1 << 30),
    };
    let mut out = Output {
        file: to,
        error: None,
        left: limit,
    };
    let result = (|| {
        let mut z = zstd::stream::write::Decoder::new(&mut out).map_err(OpenError::Io)?;
        let damaged = |_| OpenError::Damaged("解压不了，内容坏了".into());
        match form {
            Form::Encrypted => {
                let head = Head::read(&mut from).map_err(|e| OpenError::Damaged(e.to_string()))?;
                if head.fs != opened.fs {
                    return Err(OpenError::Damaged("它是别的文件系统的".into()));
                }
                opened.learn(head.master, &head.old_masters);
                head.open(&mut opened.masters, &mut from, &mut z)
                    .map_err(|e| match e {
                        OpenError::Write(e) => damaged(e),
                        e => e,
                    })?;
            }
            Form::Plain | Form::Compressed => {
                std::io::copy(&mut from, &mut z).map_err(damaged)?;
            }
        }
        z.flush().map_err(damaged)
    })();
    // 写不进去的是这一侧的问题，不是快照坏了。
    if let Some(e) = out.error {
        return Err(OpenError::Write(std::io::Error::other(e)));
    }
    result?;
    out.file.sync_all().map_err(OpenError::Write)
}

/// 读一份加密的快照的开头：里面锁着的旧主密钥可能打得开别的快照。
fn read_head(store: &dyn ObjectStore, name: &str) -> Option<Head> {
    /// 收到能读懂的开头就停下，不把整份取回来。
    struct Start(Vec<u8>, Option<Head>);
    impl Write for Start {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buf);
            self.1 = Head::read(&mut self.0.as_slice()).ok();
            match self.1.is_some() || self.0.len() > 4 << 20 {
                true => Err(std::io::Error::other("够了")),
                false => Ok(buf.len()),
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut start = Start(Vec::new(), None);
    let _ = store.get_snapshot(name, &mut start);
    start.1
}

/// 这个文件是不是加密的备份。
pub fn is_encrypted_backup(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut start = Vec::new();
    std::fs::File::open(path)?
        .take(16)
        .read_to_end(&mut start)?;
    Ok(Head::looks_encrypted(&start))
}

/// `db` 是这个文件系统现在的元数据库时，里面锁着的旧主密钥。
fn old_masters_in(db: &Path, fs_id: &str) -> Option<Vec<LockedKey>> {
    if !db.is_file() {
        return None;
    }
    // 只读地打开，关上时会留下 -wal 和 -shm；这里不写，但按能写打开。
    let c = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .ok()?;
    let id: String = c
        .query_row("SELECT value FROM param WHERE key='fs_id'", [], |r| {
            r.get(0)
        })
        .ok()?;
    match id == fs_id {
        true => crate::keys::old_masters(&c).ok(),
        false => None,
    }
}

/// 把加密的备份 `source` 解开成 `beside` 旁边的临时文件，核对它是一个完整的元数据库。
fn open_backup(
    source: &Path,
    beside: &Path,
    unlock: &Unlock,
) -> Result<(TempFile, Opened, String), RecoverError> {
    let at = |e: &dyn std::fmt::Display| format!("{}：{e}", source.display());
    let head = std::fs::File::open(source)
        .and_then(|f| Head::read(&mut std::io::BufReader::new(f)))
        .map_err(|e| at(&e))?;
    let fs_id = crate::util::hex(&head.fs);
    let mut opened = Opened::new(&fs_id, unlock)?;
    // 换过主密钥的：现在的元数据库里有锁着的旧的。
    if let Some(old) = old_masters_in(beside, &fs_id) {
        crate::keys::open_chain(opened.fs, &mut opened.masters, &old);
    }
    let tmp = TempFile::beside(beside, recovery::RECOVER);
    unpack(source, Form::Encrypted, &tmp.0, &mut opened).map_err(|e| match e {
        OpenError::NoMaster(id) => opened.missing(id, unlock),
        OpenError::Write(e) => RecoverError::Other(format!("{}：{e}", tmp.0.display())),
        e => RecoverError::Other(at(&e)),
    })?;
    Meta::verify(&tmp.0).map_err(|e| at(&e))?;
    Ok((tmp, opened, fs_id))
}

/// 从备份恢复成 `target`：加密的先用主密钥解开，再和没有加密的一样恢复（[`recovery::restore`]）。
pub fn restore_backup(source: &Path, target: &Path, unlock: &Unlock) -> Result<(), RecoverError> {
    if !is_encrypted_backup(source).map_err(|e| format!("{}：{e}", source.display()))? {
        return Ok(recovery::restore(source, target)?);
    }
    if target.exists() {
        return Err(format!("{} 已存在，不覆盖", target.display()).into());
    }
    recovery::refuse_leftovers(target)?;
    let (tmp, opened, fs_id) = open_backup(source, target, unlock)?;
    // 备份是它自己当前的主密钥锁着的，不会是一路打开的。
    opened.keep(&fs_id, unlock, None)?;
    Ok(recovery::restore(&tmp.0, target)?)
}

/// 核对一份备份能不能用；加密的要主密钥，解开的临时文件放在 `beside` 旁边，用完就删。
pub fn verify_backup(source: &Path, beside: &Path, unlock: &Unlock) -> Result<(), RecoverError> {
    if !is_encrypted_backup(source).map_err(|e| format!("{}：{e}", source.display()))? {
        return Meta::verify(source).map_err(|e| format!("{}：{e}", source.display()).into());
    }
    open_backup(source, beside, unlock).map(drop)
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
///
/// 加密的快照用 `unlock` 里的主密钥打开。只有后来的主密钥、快照是用旧的锁着的时，从存储位置上的密钥
/// 文件和别的快照的开头找锁着的旧主密钥。
pub fn recover(
    sources: &[Source],
    fs_id: Option<&str>,
    pick: Option<&str>,
    target: &Path,
    unlock: &Unlock,
) -> Result<Recovered, RecoverError> {
    if target.exists() {
        return Err(format!("{} 已存在，不覆盖", target.display()).into());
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
                return Err(format!("给出的存储位置里没有找到元数据库快照{why}").into());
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
                )
                .into());
            }
        },
    };
    let fs_id = found
        .first()
        .map(|f| f.name.fs_id.clone())
        .unwrap_or_default();
    let mut opened = Opened::new(&fs_id, unlock)?;
    // 泄露了的主密钥。没有认证过也算：最多是多问用户一次。
    let mut leaked: BTreeSet<KeyId> = BTreeSet::new();
    let mut was_encrypted = found.iter().any(|f| f.name.form == Form::Encrypted);
    for s in sources {
        for file in crate::keys::file::all_in(s.store.as_ref()) {
            if file.fs == opened.fs {
                was_encrypted = true;
                let old = file.old_masters.iter().filter(|k| k.leaked);
                leaked.extend(old.map(|k| k.id));
                opened.learn(file.master, &file.old_masters);
            }
        }
    }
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
                return Err(why.into());
            }
        }
        let name = f.name.format();
        // 名字和内容谁都能造一份没有加密的；用过加密的文件系统，要用户看过再用。
        if picked.is_none() && f.name.form != Form::Encrypted && was_encrypted {
            return Err(format!(
                "最新的一份快照没有加密（{name}，取于 {}，在 {}），这些存储位置上却有加密用的密钥文件或者加密的快照。停用加密之后、刚启用加密时会这样；也可能是别人放进去的一份假的。什么也没有写：确定是自己的，用 --snapshot {name} 指定它；用 --list 看别的",
                readable_time(f.name.at_ms),
                f.sources.join("、"),
            )
            .into());
        }
        if picked.is_none() && f.name.form == Form::Encrypted && !leaked.is_empty() {
            let head = sources
                .iter()
                .filter(|s| f.sources.contains(&s.label))
                .find_map(|s| read_head(s.store.as_ref(), &name));
            if head.is_some_and(|h| leaked.contains(&h.master)) {
                return Err(format!(
                    "最新的一份快照（{name}，取于 {}，在 {}）是怀疑泄露了的旧主密钥锁着的。换主密钥之后还没有来得及放新的快照时会这样；也可能是拿着旧主密钥的人放进去的一份假的。什么也没有写：确定是自己的，用 --snapshot {name} 指定它；用 --list 看别的",
                    readable_time(f.name.at_ms),
                    f.sources.join("、"),
                )
                .into());
            }
        }
        for label in &f.sources {
            let Some(src) = sources.iter().find(|s| &s.label == label) else {
                continue;
            };
            let mut got = fetch(
                src.store.as_ref(),
                &f.name,
                highest,
                target,
                &mut opened,
                unlock,
            );
            if let Err(Refused::NoMaster(id)) = got {
                // 别的（更新的）快照的开头可能带着它。
                for o in found.iter().filter(|o| o.name.form == Form::Encrypted) {
                    let head = sources
                        .iter()
                        .filter(|s| o.sources.contains(&s.label))
                        .find_map(|s| read_head(s.store.as_ref(), &o.name.format()));
                    if let Some(head) = head.filter(|h| h.fs == opened.fs) {
                        opened.learn(head.master, &head.old_masters);
                    }
                    if opened.masters.contains_key(&id) {
                        break;
                    }
                }
                if opened.masters.contains_key(&id) {
                    got = fetch(
                        src.store.as_ref(),
                        &f.name,
                        highest,
                        target,
                        &mut opened,
                        unlock,
                    );
                }
            }
            match got {
                // 换一份多半也一样，而且会悄悄退回更早的：要用户给出主密钥。
                Err(Refused::NoMaster(id)) => return Err(opened.missing(id, unlock)),
                Ok(()) => {
                    return Ok(Recovered {
                        name: f.name.clone(),
                        source: label.clone(),
                        skipped,
                    });
                }
                // 换一份快照也一样：只说一次，不当成快照不好。
                Err(Refused::Target(why)) => return Err(why.into()),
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
                    )
                    .into());
                }
                Err(Refused::Bad(why)) => skipped.push((name.clone(), label.clone(), why)),
            }
        }
    }
    Err(format!("没有一份快照通过核对：{}", bad_ones(&skipped)).into())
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
    /// 它是加密的，没有这把主密钥。
    NoMaster(KeyId),
}

/// 写到目标那一侧的输出：记下写的时候出的错，和读快照出的错分开。
struct Output {
    file: std::fs::File,
    error: Option<String>,
    /// 还能写多少字节。
    left: u64,
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.left = self
            .left
            .checked_sub(buf.len() as u64)
            .ok_or_else(|| std::io::Error::other("解开之后太大了，不像元数据库"))?;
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
    opened: &mut Opened,
    unlock: &Unlock,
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
        let mut out = Output {
            file,
            error: None,
            left: u64::MAX,
        };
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
    // 取回来的是压缩、加密过的：解开成另一个临时文件。
    let tmp = if name.form == Form::Plain {
        tmp
    } else {
        let open = TempFile::beside(target, recovery::RECOVER);
        unpack(&tmp.0, name.form, &open.0, opened).map_err(|e| match e {
            OpenError::NoMaster(id) => Refused::NoMaster(id),
            OpenError::Write(e) => at(e),
            e => Bad(e.to_string()),
        })?;
        open
    };
    let current = {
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
        // 名字没有认证：改过名字的旧快照不能当成新的。
        let recorded = |key: &str| -> Result<Option<u64>, Refused> {
            let v: Option<String> = c
                .query_row("SELECT value FROM param WHERE key=?1", [key], |r| r.get(0))
                .optional()
                .map_err(bad)?;
            Ok(v.and_then(|v| v.parse().ok()))
        };
        if recorded(SEQ_KEY)? != Some(name.seq)
            || recorded(TAKEN_KEY)?.is_some_and(|t| t != name.at_ms)
        {
            return Err(Bad("里面记的序号或时间和名字里的不一样，名字改过".into()));
        }
        // 早先的版本没有这张表。
        crate::keys::current_master(&c).ok().flatten()
    };
    // 主密钥先存好：恢复成功之后就能接着用。
    opened.keep(&name.fs_id, unlock, current).map_err(Target)?;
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
