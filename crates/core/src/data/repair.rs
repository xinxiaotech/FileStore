//! 修复：核对之后怎样下结论、隔离有问题的副本、恢复又通过核对的被隔离的副本。
//!
//! 修复把有问题的副本标为隔离：它不再算数，记录和文件留着，等用户确认后删除；之后调和器
//! 从好的副本补一份。隔离之前重新读一次这份副本，并且要这个 object 另有一份当下核对通过的
//! 副本，才动手。没有任何好副本的 object 报告为丢失，不改动任何记录。
//!
//! 被隔离的副本这次又通过核对（文件被放回、网盘恢复一致）时，重新读一次确认，恢复成算数的
//! 副本。object 这时已经补够了的话，它就是一份多余的副本，由调和按移除多余副本的规则处理。

use std::collections::{BTreeMap, HashMap};

use rusqlite::params;

use super::quarantine::QuarantineReason;
use super::verify::ReplicaCheck;
use super::{DataError, DataLayer, replica_locations, ts};
use crate::storage::{LocationId, ObjectId};

/// 一次核对里一份副本的结论。
#[derive(Clone, Debug)]
pub(super) struct Found {
    pub object: ObjectId,
    pub loc: LocationId,
    pub size: u64,
    pub checksum: u32,
    /// 无误、丢失、损坏、接入不上之一。
    pub result: ReplicaCheck,
    /// 核对之前它已经被隔离。
    pub quarantined: bool,
}

/// 下结论和修复的结果。
#[derive(Debug, Default)]
pub(super) struct Settled {
    /// 没有任何好副本、也没有因接入不上而无法核对的副本的 object。
    pub lost: Vec<ObjectId>,
    /// 隔离的份数。
    pub repaired: usize,
    /// 恢复成算数的份数。
    pub restored: usize,
}

impl DataLayer {
    /// 按一次做完的核对的结论下结论；`repair` 时再修复：先恢复又通过核对的被隔离的副本
    /// （恢复的那份可以当修复用的好副本），再隔离另有好副本的有问题的副本。
    pub(super) fn settle(&self, found: &[Found], repair: bool) -> Result<Settled, DataError> {
        let mut out = Settled::default();
        // 每个 object：好副本数（含这次通过的被隔离的副本）、无法下结论的副本数。
        let mut tally: BTreeMap<ObjectId, (usize, usize)> = BTreeMap::new();
        for f in found {
            let entry = tally.entry(f.object).or_default();
            match f.result {
                ReplicaCheck::Ok => entry.0 += 1,
                ReplicaCheck::Missing | ReplicaCheck::Corrupt => {}
                _ => entry.1 += 1,
            }
        }
        out.lost = tally
            .iter()
            .filter(|(_, (good, unknown))| *good == 0 && *unknown == 0)
            .map(|(o, _)| *o)
            .collect();
        if !repair {
            return Ok(out);
        }
        for f in found {
            if f.quarantined && f.result == ReplicaCheck::Ok && self.restore(f)? {
                out.restored += 1;
            }
        }
        // 每个 object 现在核对通过的那份副本在哪；找不到是 `None`。一个 object 只找一次。
        let mut good_at: HashMap<ObjectId, Option<LocationId>> = HashMap::new();
        for f in found {
            if f.quarantined
                || !matches!(f.result, ReplicaCheck::Missing | ReplicaCheck::Corrupt)
                || tally[&f.object].0 == 0
            {
                continue;
            }
            // 重新读一次：扫描可能过去很久了，那时的结论可能只是一时读错。
            let reason = match self.check_replica(f.object, f.loc, f.size, f.checksum) {
                ReplicaCheck::Corrupt => QuarantineReason::Corrupt,
                ReplicaCheck::Missing => QuarantineReason::Missing,
                _ => continue,
            };
            // 记下的好副本正是这一份时不能用：一份副本不能凭它自己被隔离。
            let good = match good_at.get(&f.object) {
                Some(g) if *g != Some(f.loc) => *g,
                _ => {
                    let g = self.passing_replica(f.object, f.loc, f.size, f.checksum)?;
                    good_at.insert(f.object, g);
                    g
                }
            };
            let Some(good) = good else {
                continue;
            };
            out.repaired += self.quarantine(f.object, f.loc, reason, good)?;
        }
        self.flush_verified();
        Ok(out)
    }

    /// 把一份这次通过核对的被隔离的副本恢复成算数的副本：先重新读一次确认。返回恢复了没有。
    /// 记录已经不在、已经不是被隔离的、或者待删除表里有这个存储位置上这个 object 的记录
    /// （文件可能马上被删）时不恢复。最后核对时间由随后写回的核对时间记上。
    fn restore(&self, f: &Found) -> Result<bool, DataError> {
        if self.check_replica(f.object, f.loc, f.size, f.checksum) != ReplicaCheck::Ok {
            return Ok(false);
        }
        let n = self.meta.with(|c| {
            Ok(c.execute(
                "UPDATE replica SET quarantined_at=NULL, quarantine_reason=NULL
                 WHERE object_id=?1 AND location_id=?2 AND quarantined_at IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM gc_queue
                                   WHERE object_id=?1 AND location_id=?2)",
                params![f.object.0.as_slice(), f.loc.0.as_slice()],
            )?)
        })?;
        Ok(n > 0)
    }

    /// `object` 除了 `bad` 上那份之外，现在核对通过的一份副本所在的存储位置，持久副本先试。
    /// 缓存副本也算：没有持久副本的 object（写缓存还没转存）有一份缓存副本通过，也能隔离坏的那份。
    fn passing_replica(
        &self,
        object: ObjectId,
        bad: LocationId,
        size: u64,
        checksum: u32,
    ) -> Result<Option<LocationId>, DataError> {
        let mut replicas = self.meta.with(|c| replica_locations(c, object))?;
        replicas.retain(|r| r.loc != bad);
        replicas.sort_by_key(|r| r.cache);
        Ok(replicas
            .into_iter()
            .map(|r| r.loc)
            .find(|loc| self.check_replica(object, *loc, size, checksum) == ReplicaCheck::Ok))
    }

    /// 把 `loc` 上那份副本标为隔离，前提是 `good` 是另一个存储位置、上面那份还记着、还算数。
    /// 返回隔离了几份（0 或 1）。“另一份还算数”在同一条语句里核对，所以两次修复同时进行时
    /// 也不会把一个 object 最后一份算数的副本隔离掉。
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
