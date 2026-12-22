//! 找回：副本表说在的地方没有好的副本时，去别的已接入的存储位置上按 id 找一找这个 object。
//!
//! 副本表平常和存储位置上的文件一致，但有两种情况文件在、记录不在：元数据库从快照或备份恢复，
//! 而副本在那之后搬过家；多余的副本刚移除记录、文件还没回收。所以检查在判定一个 object 丢失之前
//! 先找一遍，找到的核对通过就记成副本。它只增加好的副本，所以排在“一次丢失大量副本要不要暂停”的
//! 判定之前做，暂停着也做。

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};

use super::repair::Found;
use super::verify::ReplicaCheck;
use super::{DataError, DataLayer, is_intact, replicas_of};
use crate::storage::{LocationId, ObjectId};

/// 找了一遍的结果。
#[derive(Debug, Default)]
pub(super) struct Refound {
    /// 找到、核对通过、记成了副本的。
    pub copies: Vec<(ObjectId, LocationId)>,
    /// 中途被取消。已经记下的留着。
    pub cancelled: bool,
}

impl Refound {
    /// 找回了副本的 object。
    pub fn objects(&self) -> BTreeSet<ObjectId> {
        self.copies.iter().map(|(o, _)| *o).collect()
    }
}

/// 这些结论里没有好副本、也没有接入不上的副本的 object：再找不到就要判为丢失的。
fn without_a_good_copy(found: &[Found]) -> Vec<(ObjectId, u64, u32)> {
    let mut hopeful: BTreeSet<ObjectId> = BTreeSet::new();
    for f in found {
        if !matches!(f.result, ReplicaCheck::Missing | ReplicaCheck::Corrupt) {
            hopeful.insert(f.object);
        }
    }
    let mut seen = BTreeSet::new();
    found
        .iter()
        .filter(|f| !hopeful.contains(&f.object) && seen.insert(f.object))
        .map(|f| (f.object, f.size, f.checksum))
        .collect()
}

impl DataLayer {
    /// 为 `found` 里要判为丢失的 object 在没有它的副本记录的存储位置上找，找到的记成副本，并作为
    /// 核对通过的结论加进 `found`。每找一个 object 之前调用 `progress(已找的个数, 要找的个数)`，
    /// 它返回假就停下。
    pub(super) fn find_elsewhere(
        &self,
        found: &mut Vec<Found>,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<Refound, DataError> {
        let mut out = Refound::default();
        let wanted = without_a_good_copy(found);
        let total = wanted.len();
        for (done, (object, size, checksum)) in wanted.into_iter().enumerate() {
            if !progress(done, total) {
                out.cancelled = true;
                break;
            }
            let recorded = self.meta.with(|c| replicas_of(c, object))?;
            let attached: Vec<LocationId> = self
                .stores
                .read()
                .unwrap()
                .iter()
                .map(|(l, _)| *l)
                .collect();
            for loc in attached {
                // 有记录的不用找；有被隔离的副本的也不算：它要核对通过、由恢复的规则处理。
                if recorded.quarantined.contains(&loc)
                    || recorded.counted.iter().any(|r| r.loc == loc)
                {
                    continue;
                }
                let intact = self
                    .store(loc)
                    .and_then(|s| s.get(object).ok())
                    .is_some_and(|d| is_intact(&d, size, checksum));
                if intact && self.record_refound(object, loc, size, checksum)? {
                    out.copies.push((object, loc));
                    found.push(Found {
                        object,
                        loc,
                        size,
                        checksum,
                        result: ReplicaCheck::Ok,
                        quarantined: false,
                    });
                }
            }
        }
        Ok(out)
    }

    /// 把 `loc` 上刚核对通过的文件记成 `object` 的副本，返回记下了没有。object 已经不在、这里已经有
    /// 记录、回收正在删它时不记。这个文件原来登记着待删除的，撤销登记：没有别的好副本，它不多余。
    fn record_refound(
        &self,
        object: ObjectId,
        loc: LocationId,
        size: u64,
        checksum: u32,
    ) -> Result<bool, DataError> {
        let key = params![object.0.as_slice(), loc.0.as_slice()];
        let recorded = self.meta.with(|c| {
            let tx = c.transaction()?;
            let usable: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM slice WHERE object_id=?1)
                    AND NOT EXISTS (SELECT 1 FROM replica WHERE object_id=?1 AND location_id=?2)",
                key,
                |r| r.get(0),
            )?;
            let claimed: Option<bool> = tx
                .query_row(
                    "SELECT claimed FROM gc_queue WHERE object_id=?1 AND location_id=?2",
                    key,
                    |r| r.get(0),
                )
                .optional()?;
            if !usable || claimed == Some(true) {
                return Ok(false);
            }
            tx.execute(
                "DELETE FROM gc_queue WHERE object_id=?1 AND location_id=?2",
                key,
            )?;
            tx.execute(
                "INSERT INTO replica(object_id, location_id) VALUES(?1, ?2)",
                key,
            )?;
            tx.commit()?;
            Ok(true)
        })?;
        if !recorded {
            return Ok(false);
        }
        // 读到它之后、记下之前，回收可能刚好删完文件和登记：再读一次，不在了就撤掉这条记录。
        if self.check_replica(object, loc, size, checksum) == ReplicaCheck::Missing {
            self.meta.with(|c| {
                c.execute(
                    "DELETE FROM replica WHERE object_id=?1 AND location_id=?2",
                    key,
                )?;
                Ok(())
            })?;
            return Ok(false);
        }
        Ok(true)
    }
}
