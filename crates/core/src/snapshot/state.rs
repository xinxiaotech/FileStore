//! 快照的设置，和元数据库里记着的：做过的结果、序号、各存储位置上放好的那一份、下一次什么时候做。

use std::path::Path;

use crate::data::{DataError, DataLayer};
use crate::keys::KeyId;
use crate::meta::{Meta, Setting};
use crate::snapshot::cannot_take;
use crate::storage::LocationId;
use crate::util::{DAY_MS, HOUR_MS, parse_span};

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

const EVERY_KEY: &str = "snapshot_every";

const KEEP_KEY: &str = "snapshot_keep";

const LAST_KEY: &str = "snapshot_last";

const LAST_OK_KEY: &str = "snapshot_last_ok";

pub(super) const SEQ_KEY: &str = "snapshot_seq";

/// 尽快再做一次（启用了加密、换了主密钥）：值不看。
pub(super) const SOON_KEY: &str = "snapshot_soon";

/// 正在取的（或者取到一半程序就停了的）快照用哪把主密钥锁：放好、记下之前，旧主密钥不能算没有用了。
pub(super) const TAKING_KEY: &str = "snapshot_taking";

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
        let ms = parse_span(s, HOUR_MS).ok_or_else(bad)?;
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

/// 生效的快照间隔。读不懂的设置按没有设置算。
pub fn every(meta: &Meta) -> Result<Setting<Every>, DataError> {
    let v = meta.get_param(EVERY_KEY)?;
    let own = match v.as_deref() {
        Some("off") => Some(Every::Off),
        Some(v) => v
            .parse::<u64>()
            .ok()
            .and_then(|ms| Every::from_api_ms(ms).ok())
            .filter(|e| *e != Every::Off),
        None => None,
    };
    Ok(Setting::new(own, BUILTIN_EVERY))
}

/// 设置快照间隔；`None` 改回内置默认。
pub fn set_every(meta: &Meta, value: Option<Every>) -> Result<(), DataError> {
    let text = value.map(|e| match e {
        Every::Off => "off".to_string(),
        Every::Every(ms) => ms.to_string(),
    });
    meta.put_param(EVERY_KEY, text.as_deref())
}

/// 生效的保留份数。读不懂的设置按没有设置算。
pub fn keep(meta: &Meta) -> Result<Setting<usize>, DataError> {
    let own = meta.get_param(KEEP_KEY)?.and_then(|v| v.parse().ok());
    Ok(Setting::new(
        own.filter(|n| (1..=MAX_KEEP).contains(n)),
        BUILTIN_KEEP,
    ))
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
    pub(super) fn failure(&self) -> String {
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
                "{cancelled}元数据库快照（{}）放到了 {} 个存储位置：{}",
                crate::reserve::size_text(self.size),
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

pub(super) fn record(meta: &Meta, r: &SnapshotReport) {
    // 记不下只影响显示和排程，不让快照本身失败。
    let _ = meta.put_param(LAST_KEY, Some(&r.encode()));
    let _ = meta.put_param(TAKING_KEY, None);
    if r.ok() {
        let _ = meta.put_param(LAST_OK_KEY, Some(&r.at_ms.to_string()));
    }
}

/// 拿下一个序号，记进元数据库。
pub(super) fn next_seq(meta: &Meta) -> Result<u64, DataError> {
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
        let now = crate::util::now_ms();
        return Ok(Some(
            failed
                .filter(|l| l.at_ms <= now)
                .map_or(0, |l| l.at_ms.saturating_add(RETRY_MS)),
        ));
    }
    let every = every(meta)?.value;
    let Some(every) = every.ms() else {
        return Ok(None);
    };
    let (last, last_ok) = last(meta)?;
    let now = crate::util::now_ms();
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
    let now = crate::util::now_ms();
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
pub(super) fn replacing_leaked(meta: &Meta, loc: LocationId) -> Result<bool, DataError> {
    Ok(crate::encryption::leaked_at(meta)?.is_some() && wants_replacing(meta, loc)?)
}

/// 请求尽快做一次快照：启用了加密、换了主密钥之后，存储位置上的旧快照要换掉。
pub(crate) fn ask_soon(c: &rusqlite::Connection) -> Result<(), DataError> {
    crate::meta::set_param(c, SOON_KEY, Some("1"))
}

/// 一个存储位置上最近一次放好的快照：这之后没有改动就不用再放。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Placed {
    /// 内容的摘要，见 [`content_digest`]。
    pub(super) digest: String,
    pub(super) at_ms: u64,
    /// 锁着它的主密钥；没有加密时没有。
    pub master: Option<KeyId>,
    /// 驱动没有快照区时是 `-`。
    pub(super) name: String,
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

pub(super) fn note_backup(meta: &Meta, master: KeyId, dest: &Path) -> Result<(), DataError> {
    let mut all = encrypted_backups(meta)?;
    let before = all.iter().find(|b| b.master == master);
    let count = before.map_or(0, |b| b.count) + 1;
    all.retain(|b| b.master != master);
    let name = dest.file_name().unwrap_or(dest.as_os_str());
    all.push(EncryptedBackups {
        master,
        count,
        at_ms: crate::util::now_ms(),
        name: name.to_string_lossy().replace(['\n', '\r'], " "),
    });
    let line = |b: &EncryptedBackups| format!("{} {} {} {}", b.master, b.count, b.at_ms, b.name);
    let lines: Vec<String> = all.iter().map(line).collect();
    meta.put_param(BACKUPS_KEY, Some(&lines.join("\n")))
}

fn placed_key(loc: LocationId) -> String {
    format!("snapshot_at.{loc}")
}

pub(super) fn placed(meta: &Meta, loc: LocationId) -> Result<Option<Placed>, DataError> {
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

pub(super) fn note_placed(meta: &Meta, loc: LocationId, p: &Placed) -> Result<(), DataError> {
    let master = p.master.map_or("-".to_string(), |m| m.to_string());
    let leftover = if p.leftover { " leftover" } else { "" };
    let text = format!("{} {} {master} {}{leftover}", p.digest, p.at_ms, p.name);
    meta.put_param(&placed_key(loc), Some(&text))
}
