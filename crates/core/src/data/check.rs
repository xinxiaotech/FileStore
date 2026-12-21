//! 检查：逐个副本读出来核对大小和校验和，找出丢失和损坏的副本；做完之后自动修复。
//!
//! 被隔离的副本也读一遍：通过的在修复时恢复成算数的副本。读完之后怎样下结论、怎样修复
//! 见 `repair` 模块。接入不上的存储位置上的副本无法核对，只计数。

use std::collections::BTreeSet;

use super::repair::{Found, Scope};
use super::verify::ReplicaCheck;
use super::{DataError, DataLayer, is_intact, to16};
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
    /// 存储位置接入不上、没能核对的副本数。以上几项只算算数的副本，不算被隔离的。
    pub unreachable: usize,
    /// 没有任何好副本、也没有因接入不上而无法核对的副本的 object：数据已经丢失。
    pub lost: Vec<ObjectId>,
    /// 修复时隔离的副本数。
    pub repaired: usize,
    /// 修复时恢复成算数的副本数：之前被隔离、这次又通过核对的。
    pub restored: usize,
    /// 所在的存储位置暂停了自动修复、因而没有隔离的有问题的副本数。
    pub held: usize,
    /// 这次检查之后暂停了自动修复的存储位置（一次出现大量丢失）。
    pub paused: Vec<LocationId>,
    /// 没能核对的副本所在的存储位置。
    pub unreachable_at: Vec<LocationId>,
    /// 中途被取消：只核对了一部分，不下“丢失”的结论，也不修复，不改变暂停。
    pub cancelled: bool,
}

impl CheckReport {
    /// 修复改动了副本表（隔离或恢复了副本）：要调和补齐或移除多余的副本。
    pub fn changed_replicas(&self) -> bool {
        self.repaired + self.restored > 0
    }
}

/// 上一次做完的整体检查的结果，记在元数据库里：界面据此显示多久没检查了、上次查出了什么。
/// 中途取消的检查不记。前四个数按副本计，`lost` 按 object 计。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastCheck {
    /// 检查结束的时间（毫秒）。
    pub at_ms: u64,
    pub good: usize,
    pub corrupt: usize,
    pub missing: usize,
    pub unreachable: usize,
    pub lost: usize,
    /// 这次检查隔离的副本数。
    pub repaired: usize,
    pub unreachable_at: Vec<LocationId>,
}

impl LastCheck {
    /// 第三项是以前“这次检查要求了修复”的标记，现在检查总是修复，写 1、读时不看。
    fn encode(&self) -> String {
        let at: Vec<String> = self.unreachable_at.iter().map(|l| l.to_string()).collect();
        format!(
            "1 {} 1 {} {} {} {} {} {} {}",
            self.at_ms,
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

    /// 核对所有副本；做完（没有被取消）时修复，并把结果记成“上次检查”。
    pub fn check(&self) -> Result<CheckReport, DataError> {
        self.check_with(&mut |_, _| true)
    }

    /// 同 [`DataLayer::check`]，每核对一份副本之前调用 `progress(已核对的份数, 总份数)`；
    /// 它返回假就取消，取消在两份副本之间生效，已经记下的核对时间保留。
    pub fn check_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let report = self.check_inner(progress)?;
        if report.cancelled {
            return Ok(report);
        }
        self.meta.record_check(
            &LastCheck {
                at_ms: self.clock.now().0,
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
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        // 被隔离的副本也读：文件被放回、网盘恢复一致之后，它可能又通过核对。
        let rows: Vec<(ObjectId, LocationId, u64, u32, bool)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT r.object_id, r.location_id, o.stored_size, o.checksum,
                        r.quarantined_at IS NOT NULL
                 FROM replica r JOIN object o ON o.object_id = r.object_id
                 ORDER BY r.object_id, r.location_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (o, l, size, sum, quarantined) = row?;
                v.push((
                    ObjectId(to16(o)?),
                    LocationId(to16(l)?),
                    size as u64,
                    sum as u32,
                    quarantined,
                ));
            }
            Ok(v)
        })?;
        let mut report = CheckReport::default();
        let total = rows.len();
        let mut found = Vec::with_capacity(total);
        let mut unreachable_at: BTreeSet<LocationId> = BTreeSet::new();
        for (done, (object, loc, size, checksum, quarantined)) in rows.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            let result = if self.store(loc).is_none() {
                ReplicaCheck::Unreachable
            } else {
                self.check_replica(object, loc, size, checksum)
            };
            found.push(Found {
                object,
                loc,
                size,
                checksum,
                result,
                quarantined,
            });
            // 下面的数字只算算数的副本：被隔离的本来就是有问题的。
            if quarantined {
                continue;
            }
            match result {
                ReplicaCheck::Ok => {
                    report.checked += 1;
                    report.good += 1;
                }
                ReplicaCheck::Corrupt => {
                    report.checked += 1;
                    report.corrupt.push((object, loc));
                }
                ReplicaCheck::Missing => {
                    report.checked += 1;
                    report.missing.push((object, loc));
                }
                // 没有接入，或暂时读不出来（离线、超时等）：不下结论。
                _ => {
                    report.unreachable += 1;
                    unreachable_at.insert(loc);
                }
            }
        }
        self.flush_verified();
        report.unreachable_at = unreachable_at.into_iter().collect();
        if report.cancelled {
            return Ok(report);
        }
        let settled = self.settle(&found, Scope::All)?;
        report.lost = settled.lost;
        report.repaired = settled.repaired.len();
        report.restored = settled.restored;
        report.held = settled.held.len();
        report.paused = settled.paused;
        Ok(report)
    }
}
