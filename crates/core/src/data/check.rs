//! 检查：逐个副本读出来核对大小和校验和，找出丢失和损坏的副本；可选修复。
//!
//! 修复把有问题的副本标为隔离：它不再算数，记录和文件留着，等用户确认后删除；之后调和器
//! 从好的副本补一份。隔离之前重新读一次这份副本，并且要这个 object 另有一份当下核对通过的
//! 副本，才动手。没有任何好副本的 object 报告为丢失，不改动任何记录；没有持久副本的 object
//! 上的坏缓存副本也只报告。接入不上的存储位置上的副本无法核对，只计数。
//! 已经被隔离的副本不再核对。

use std::collections::{BTreeMap, HashMap};

use rusqlite::params;

use super::quarantine::QuarantineReason;
use super::verify::ReplicaCheck;
use super::{DataError, DataLayer, is_intact, replica_locations, to16, ts};
use crate::storage::{LocationId, ObjectId, StorageError};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// 核对了几份副本。
    pub checked: usize,
    /// 其中通过的份数。
    pub good: usize,
    /// 文件不存在的副本。
    pub missing: Vec<(ObjectId, LocationId)>,
    /// 大小或校验和不符的副本。
    pub corrupt: Vec<(ObjectId, LocationId)>,
    /// 存储位置接入不上、没能核对的副本数。
    pub unreachable: usize,
    /// 没有任何好副本、也没有因接入不上而无法核对的副本的 object：数据已经丢失。
    pub lost: Vec<ObjectId>,
    /// 修复时隔离的副本数。
    pub repaired: usize,
    /// 没能核对的副本所在的存储位置。
    pub unreachable_at: Vec<LocationId>,
    /// 中途被取消：只核对了一部分，不下“丢失”的结论，也不修复。
    pub cancelled: bool,
}

/// 上一次做完的整体检查的结果，记在元数据库里：界面据此显示多久没检查了、上次查出了什么。
/// 中途取消的检查不记。前四个数按副本计，`lost` 按 object 计。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastCheck {
    /// 检查结束的时间（毫秒）。
    pub at_ms: u64,
    pub repair: bool,
    pub good: usize,
    pub corrupt: usize,
    pub missing: usize,
    pub unreachable: usize,
    pub lost: usize,
    /// 这次检查隔离的副本数；不修复的检查是 0。
    pub repaired: usize,
    pub unreachable_at: Vec<LocationId>,
}

impl LastCheck {
    fn encode(&self) -> String {
        let at: Vec<String> = self.unreachable_at.iter().map(|l| l.to_string()).collect();
        format!(
            "1 {} {} {} {} {} {} {} {} {}",
            self.at_ms,
            self.repair as u8,
            self.good,
            self.corrupt,
            self.missing,
            self.unreachable,
            self.lost,
            self.repaired,
            at.join(",")
        )
    }

    /// 认不出的写法（以后的版本写的）当作没有记录。
    fn decode(line: &str) -> Option<LastCheck> {
        let f: Vec<&str> = line.split(' ').collect();
        if f.len() != 10 || f[0] != "1" {
            return None;
        }
        let n = |i: usize| f[i].parse::<usize>().ok();
        Some(LastCheck {
            at_ms: f[1].parse().ok()?,
            repair: f[2] == "1",
            good: n(3)?,
            corrupt: n(4)?,
            missing: n(5)?,
            unreachable: n(6)?,
            lost: n(7)?,
            repaired: n(8)?,
            unreachable_at: f[9]
                .split(',')
                .filter(|s| !s.is_empty())
                .map(|s| crate::util::parse_hex16(s).map(LocationId))
                .collect::<Option<_>>()?,
        })
    }
}

impl DataLayer {
    /// 读出一份副本，核对大小和校验和；通过时记下最后核对时间。整体检查和核对单个 blob 共用。
    /// 结果只会是无误、丢失、损坏、接入不上之一。
    pub(super) fn check_replica(
        &self,
        object: ObjectId,
        loc: LocationId,
        size: u64,
        checksum: u32,
    ) -> ReplicaCheck {
        let Some(store) = self.store(loc) else {
            return ReplicaCheck::Unreachable;
        };
        match store.get(object) {
            Ok(data) if is_intact(&data, size, checksum) => {
                self.note_verified(object, loc);
                ReplicaCheck::Ok
            }
            Ok(_) => ReplicaCheck::Corrupt,
            Err(StorageError::NotFound) => ReplicaCheck::Missing,
            Err(_) => ReplicaCheck::Unreachable,
        }
    }

    pub fn check(&self, repair: bool) -> Result<CheckReport, DataError> {
        self.check_with(repair, &mut |_, _| true)
    }

    /// 同 [`DataLayer::check`]，每核对一份副本之前调用 `progress(已核对的份数, 总份数)`；
    /// 它返回假就取消，取消在两份副本之间生效，已经记下的核对时间保留。
    pub fn check_with(
        &self,
        repair: bool,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let report = self.check_inner(repair, progress)?;
        if report.cancelled {
            return Ok(report);
        }
        self.meta.record_check(
            &LastCheck {
                at_ms: self.clock.now().0,
                repair,
                good: report.good,
                corrupt: report.corrupt.len(),
                missing: report.missing.len(),
                unreachable: report.unreachable,
                lost: report.lost.len(),
                repaired: report.repaired,
                unreachable_at: report.unreachable_at.clone(),
            }
            .encode(),
        )?;
        Ok(report)
    }

    /// 上一次做完的整体检查的结果；没有做完过是 `None`。
    pub fn last_check(&self) -> Result<Option<LastCheck>, DataError> {
        Ok(self
            .meta
            .last_check()?
            .and_then(|line| LastCheck::decode(&line)))
    }

    fn check_inner(
        &self,
        repair: bool,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let rows: Vec<(ObjectId, LocationId, u64, u32)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT r.object_id, r.location_id, o.stored_size, o.checksum
                 FROM replica r JOIN object o ON o.object_id = r.object_id
                 WHERE r.quarantined_at IS NULL
                 ORDER BY r.object_id, r.location_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (o, l, size, sum) = row?;
                v.push((
                    ObjectId(to16(o)?),
                    LocationId(to16(l)?),
                    size as u64,
                    sum as u32,
                ));
            }
            Ok(v)
        })?;
        let mut report = CheckReport::default();
        // 有问题的副本所属 object 的大小和校验和：修复前重新核对要用。
        let mut expected: HashMap<ObjectId, (u64, u32)> = HashMap::new();
        // 每个 object：好副本数、接入不上的副本数。
        let mut tally: BTreeMap<ObjectId, (usize, usize)> = BTreeMap::new();
        let total = rows.len();
        let mut unreachable_at: std::collections::BTreeSet<LocationId> = Default::default();
        for (done, (object, loc, size, sum)) in rows.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            let entry = tally.entry(object).or_default();
            if self.store(loc).is_none() {
                report.unreachable += 1;
                unreachable_at.insert(loc);
                entry.1 += 1;
                continue;
            }
            report.checked += 1;
            match self.check_replica(object, loc, size, sum) {
                ReplicaCheck::Ok => {
                    entry.0 += 1;
                    report.good += 1;
                }
                ReplicaCheck::Corrupt => {
                    report.corrupt.push((object, loc));
                    expected.insert(object, (size, sum));
                }
                ReplicaCheck::Missing => {
                    report.missing.push((object, loc));
                    expected.insert(object, (size, sum));
                }
                // 暂时读不出来（离线、超时等）：不下结论。
                _ => {
                    report.unreachable += 1;
                    unreachable_at.insert(loc);
                    entry.1 += 1;
                }
            }
        }
        self.flush_verified();
        report.unreachable_at = unreachable_at.into_iter().collect();
        if report.cancelled {
            return Ok(report);
        }
        for (object, (good, unknown)) in &tally {
            if *good == 0 && *unknown == 0 {
                report.lost.push(*object);
            }
        }
        if repair {
            let bad: Vec<(ObjectId, LocationId)> = report
                .missing
                .iter()
                .chain(report.corrupt.iter())
                .filter(|(o, _)| tally[o].0 > 0)
                .copied()
                .collect();
            // 每个 object 现在核对通过的那份副本在哪；找不到是 `None`。一个 object 只找一次。
            let mut good_at: HashMap<ObjectId, Option<LocationId>> = HashMap::new();
            for (object, loc) in bad {
                let (size, sum) = expected[&object];
                // 重新读一次：扫描可能过去很久了，那时的结论可能只是一时读错。
                let reason = match self.check_replica(object, loc, size, sum) {
                    ReplicaCheck::Corrupt => QuarantineReason::Corrupt,
                    ReplicaCheck::Missing => QuarantineReason::Missing,
                    _ => continue,
                };
                // 记下的好副本正是这一份时不能用：一份副本不能凭它自己被隔离。
                let good = match good_at.get(&object) {
                    Some(g) if *g != Some(loc) => *g,
                    _ => {
                        let g = self.passing_replica(object, loc, size, sum)?;
                        good_at.insert(object, g);
                        g
                    }
                };
                let Some(good) = good else {
                    continue;
                };
                report.repaired += self.quarantine(object, loc, reason, good)?;
            }
            self.flush_verified();
        }
        Ok(report)
    }

    /// `object` 除了 `bad` 上那份之外，现在核对通过的一份副本所在的存储位置，持久副本先试。
    /// 没有持久副本的 object 不找：它上面的坏副本只报告，不隔离。
    fn passing_replica(
        &self,
        object: ObjectId,
        bad: LocationId,
        size: u64,
        checksum: u32,
    ) -> Result<Option<LocationId>, DataError> {
        let mut replicas = self.meta.with(|c| replica_locations(c, object))?;
        if replicas.iter().all(|r| r.cache) {
            return Ok(None);
        }
        replicas.retain(|r| r.loc != bad);
        replicas.sort_by_key(|r| r.cache);
        Ok(replicas
            .into_iter()
            .map(|r| r.loc)
            .find(|loc| self.check_replica(object, *loc, size, checksum) == ReplicaCheck::Ok))
    }

    /// 把 `loc` 上那份副本标为隔离，前提是 `good` 是另一个存储位置、上面那份还记着、还算数。返回隔离了几份（0 或 1）。
    /// 不动存储位置里的文件，也不登记待删除：文件留到用户确认删除。
    fn quarantine(
        &self,
        object: ObjectId,
        loc: LocationId,
        reason: QuarantineReason,
        good: LocationId,
    ) -> Result<usize, DataError> {
        let now = ts(self.clock.now());
        self.meta.with(|c| {
            Ok(c.execute(
                "UPDATE replica SET quarantined_at=?3, quarantine_reason=?4
                 WHERE object_id=?1 AND location_id=?2 AND quarantined_at IS NULL
                   AND ?5 <> ?2
                   AND EXISTS (SELECT 1 FROM replica g
                               WHERE g.object_id=?1 AND g.location_id=?5
                                 AND g.quarantined_at IS NULL)",
                params![
                    object.0.as_slice(),
                    loc.0.as_slice(),
                    now,
                    reason.name(),
                    good.0.as_slice()
                ],
            )?)
        })
    }
}
