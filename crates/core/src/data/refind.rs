//! 找回：副本表说在的地方没有好的副本时，去别的已接入的存储位置上按 id 找一找这个 object。
//!
//! 副本表平常和存储位置上的文件一致，但有两种情况文件在、记录不在：元数据库从快照或备份恢复，
//! 而副本在那之后搬过家；多余的副本刚移除记录、文件还没回收。所以检查在判定一个 object 丢失之前
//! 先找一遍，找到的核对通过就记成副本。它只增加好的副本，所以排在“一次丢失大量副本要不要暂停”的
//! 判定之前做，暂停着也做。

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};

use super::copies::CopyError;
use super::repair::Found;
use super::verify::ReplicaCheck;
use super::{Checksum, DataError, DataLayer, is_intact, replicas_of};
use crate::keys::KeyId;
use crate::placement::DesiredState;
use crate::storage::{LocationId, ObjectId, StorageError};

/// 找了一遍的结果。
#[derive(Debug, Default)]
pub(super) struct Refound {
    /// 找到、核对通过、记成了副本的。
    pub copies: Vec<(ObjectId, LocationId)>,
    /// 没有接入、靠不住（见 [`DataLayer::can_rely_on`]），或者读它出了“不存在”以外的错误的存储
    /// 位置：哪怕只有一个 object 没在那里找过，那里有没有也不知道。
    pub unsearched: BTreeSet<LocationId>,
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
///
/// 恢复保护期间（`stale`）副本表是旧的，找得更宽：有一份副本丢失的（多半是搬走了），和没有一份当下
/// 通过的（哪怕有接入不上的）都找。
fn wanted(found: &[Found], stale: bool) -> Vec<(ObjectId, u64, Checksum)> {
    let mut settled: BTreeSet<ObjectId> = BTreeSet::new();
    let mut missing: BTreeSet<ObjectId> = BTreeSet::new();
    for f in found {
        match f.result {
            ReplicaCheck::Ok => {
                settled.insert(f.object);
            }
            ReplicaCheck::Missing => {
                missing.insert(f.object);
            }
            ReplicaCheck::Corrupt => {}
            // 接入不上：平常不下结论，也就不用找。
            _ if !stale => {
                settled.insert(f.object);
            }
            _ => {}
        }
    }
    let mut seen = BTreeSet::new();
    found
        .iter()
        .filter(|f| {
            (!settled.contains(&f.object) || (stale && missing.contains(&f.object)))
                && seen.insert(f.object)
        })
        .map(|f| (f.object, f.size, f.checksum))
        .collect()
}

impl DataLayer {
    /// 为 `found` 里要判为丢失的 object 在没有它的副本记录的存储位置上找，找到的记成副本，并作为
    /// 核对通过的结论加进 `found`。每找一个 object 之前调用 `progress(已找的个数, 要找的个数)`，
    /// 它返回假就停下。
    ///
    /// 待启用的存储位置不找：启用之前什么都不用它。那里有没有不知道，按没找过算，恢复保护因此等到
    /// 它启用（或用户解除）。
    pub(super) fn find_elsewhere(
        &self,
        found: &mut Vec<Found>,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<Refound, DataError> {
        let mut out = Refound::default();
        let stale =
            self.recovery_hold()?.is_some() || !crate::unchecked::all(&self.meta)?.is_empty();
        let wanted = wanted(found, stale);
        let total = wanted.len();
        let mut relied: BTreeSet<LocationId> = BTreeSet::new();
        for (done, (object, size, checksum)) in wanted.into_iter().enumerate() {
            if !progress(done, total) {
                out.cancelled = true;
                break;
            }
            let recorded = self.meta.with(|c| replicas_of(c, object))?;
            // 每次都重新看：找的期间它可能离线、下线，也可能刚被上线。
            for l in self.view.locations() {
                let loc = l.id;
                // 有记录的不用找；有被隔离的副本的也不算：它要核对通过、由恢复的规则处理。
                if recorded.quarantined.contains(&loc)
                    || recorded.counted.iter().any(|r| r.loc == loc)
                {
                    continue;
                }
                if l.desired == DesiredState::Pending {
                    out.unsearched.insert(loc);
                    continue;
                }
                if !(l.available() && (relied.contains(&loc) || self.can_rely_on(&l))) {
                    out.unsearched.insert(loc);
                    continue;
                }
                // 身份标记每次只核对一遍：之后不对了，读的时候也会失败。
                relied.insert(loc);
                let found_with = self.look_for(object, loc, size, checksum);
                if found_with.is_err() {
                    out.unsearched.insert(loc);
                }
                if let Ok(Some(key)) = found_with
                    && self.record_refound(object, loc, key, size, checksum)?
                {
                    out.copies.push((object, loc));
                    found.push(Found {
                        object,
                        loc,
                        size,
                        checksum,
                        result: ReplicaCheck::Ok,
                        its_own: false,
                        quarantined: false,
                    });
                }
            }
        }
        Ok(out)
    }

    /// 在 `loc` 上找 `object`：没有加密的名字（见 [`DataLayer::plain_is_possible`]）和这里每把密钥的名字
    /// 都试。找到核对通过的返回它用的密钥；有一个名字读的时候出了“不存在”以外的错，就不知道有没有。
    fn look_for(
        &self,
        object: ObjectId,
        loc: LocationId,
        size: u64,
        checksum: Checksum,
    ) -> Result<Option<KeyId>, StorageError> {
        let plain = self
            .plain_is_possible(object, loc)
            .map_err(|e| StorageError::Transient(e.to_string()))?;
        if plain {
            match self.copy_at(loc, KeyId::PLAIN)?.get(object) {
                Ok(d) if is_intact(&d, size, checksum) => return Ok(Some(KeyId::PLAIN)),
                Ok(_) | Err(CopyError::Damaged | CopyError::Storage(StorageError::NotFound)) => {}
                Err(CopyError::Storage(e)) => return Err(e),
            }
        }
        let known = (size, checksum);
        let found = self.find_under_other_keys(object, loc, KeyId::PLAIN, known)?;
        Ok(found.map(|(_, key)| key))
    }

    /// `loc` 上没有加密的 `object` 能不能信：这里现在写入就不加密，还没有查过它，或者元数据库记着
    /// 这里有它没有加密的一份（等着删）。别的时候，加密的存储位置上没有加密的文件不是我们写的。
    fn plain_is_possible(&self, object: ObjectId, loc: LocationId) -> Result<bool, DataError> {
        self.meta.with(|c| {
            if crate::keys::write_key(c, loc)?.is_plain() || crate::unchecked::may_differ(c, loc)? {
                return Ok(true);
            }
            Ok(c.query_row(
                "SELECT EXISTS (SELECT 1 FROM gc_queue
                                WHERE object_id=?1 AND location_id=?2 AND key_id=?3)",
                params![
                    object.0.as_slice(),
                    loc.0.as_slice(),
                    KeyId::PLAIN.0.as_slice()
                ],
                |r| r.get(0),
            )?)
        })
    }

    /// 把 `loc` 上刚核对通过的文件记成 `object` 的副本，返回记下了没有。object 已经不在、这里已经有
    /// 记录、回收正在删它、存储位置刚移除时不记。这个文件原来登记着待删除的，撤销登记：没有别的好副本，它不多余。
    pub(super) fn record_refound(
        &self,
        object: ObjectId,
        loc: LocationId,
        data_key: KeyId,
        size: u64,
        checksum: Checksum,
    ) -> Result<bool, DataError> {
        let key = params![object.0.as_slice(), loc.0.as_slice()];
        let file = params![object.0.as_slice(), loc.0.as_slice(), data_key.0.as_slice()];
        self.forget_verified(object, loc);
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
                    "SELECT claimed FROM gc_queue WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                    file,
                    |r| r.get(0),
                )
                .optional()?;
            if !usable || claimed == Some(true) || !super::takes_replicas(&tx, loc)? {
                return Ok(false);
            }
            tx.execute(
                "DELETE FROM gc_queue WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                file,
            )?;
            tx.execute(
                "INSERT INTO replica(object_id, location_id, key_id) VALUES(?1, ?2, ?3)",
                file,
            )?;
            super::rewrite::unsettle(&tx, loc)?;
            tx.commit()?;
            Ok(true)
        })?;
        if !recorded {
            return Ok(false);
        }
        self.replicas_changed(object);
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
