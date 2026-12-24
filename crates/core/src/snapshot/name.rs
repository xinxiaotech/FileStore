//! 快照的名字和里面的时间：不要元数据库也能认出属于哪个文件系统、怎样核对。

/// 一份快照存成什么样。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// 压缩过的。
    Compressed,
    /// 压缩之后加密的。
    Encrypted,
}

impl Form {
    fn suffix(self) -> &'static str {
        match self {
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
        let (rest, form) = [Form::Compressed, Form::Encrypted]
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
