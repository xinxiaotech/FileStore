//! 检查：逐个副本读出来核对大小和校验和，找出丢失和损坏的副本；可选修复。
//!
//! 修复只移除有问题的副本记录（物理文件交给待删除表），并且只在该 object 另有一份
//! 本次核对通过的副本时才这么做；之后调和器会从好的副本补回来。
//! 没有任何好副本的 object 报告为丢失，不改动任何记录。
//! 接入不上的存储位置上的副本无法核对，只计数。

use std::collections::BTreeMap;

use rusqlite::params;

use super::verify::ReplicaCheck;
use super::{DataError, DataLayer, is_intact, to16, ts};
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
    /// 修复时移除的副本记录数。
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
                ReplicaCheck::Corrupt => report.corrupt.push((object, loc)),
                ReplicaCheck::Missing => report.missing.push((object, loc)),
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
            let due = ts(self.clock.now().plus(self.options.gc_grace));
            let bad: Vec<(ObjectId, LocationId)> = report
                .missing
                .iter()
                .chain(report.corrupt.iter())
                .filter(|(o, _)| tally[o].0 > 0)
                .copied()
                .collect();
            for (object, loc) in bad {
                let removed = self.meta.with(|c| {
                    let tx = c.transaction()?;
                    let n = tx.execute(
                        "DELETE FROM replica WHERE object_id=?1 AND location_id=?2",
                        params![object.0.as_slice(), loc.0.as_slice()],
                    )?;
                    if n > 0 {
                        tx.execute(
                            "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed)
                             VALUES(?1, ?2, ?3, 0)",
                            params![object.0.as_slice(), loc.0.as_slice(), due],
                        )?;
                    }
                    tx.commit()?;
                    Ok(n)
                })?;
                report.repaired += removed;
            }
        }
        Ok(report)
    }
}
