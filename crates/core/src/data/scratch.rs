//! 测速用的临时 object：和进行中的写入一样登记在待删除表里，崩溃后由回收删掉。

use rusqlite::params;

use super::{DataError, DataLayer, ts};
use crate::storage::{LocationId, ObjectId};
use crate::util::random16;

impl DataLayer {
    /// 登记 `n` 个临时 object，返回它们的 id：之后才能往 `loc` 写。到期之前要用
    /// [`renew_scratch`](Self::renew_scratch) 续期，用完 [`drop_scratch`](Self::drop_scratch)。
    pub(crate) fn register_scratch(
        &self,
        loc: LocationId,
        n: usize,
    ) -> Result<Vec<ObjectId>, DataError> {
        let ids: Vec<ObjectId> = (0..n).map(|_| ObjectId(random16())).collect();
        let due = ts(self.clock.now().plus(self.options.lease));
        self.meta.with(|c| {
            let tx = c.transaction()?;
            {
                // 刚移除的存储位置不登记：没有人会再处理那条记录。
                let mut add = tx.prepare_cached(
                    "INSERT INTO reclaim_queue(object_id, location_id, due_at, claimed, lease)
                     SELECT ?1, location_id, ?3, 0, 1 FROM location WHERE location_id=?2",
                )?;
                for id in &ids {
                    if add.execute(params![id.0.as_slice(), loc.0.as_slice(), due])? == 0 {
                        return Err(DataError::NotNow("这个存储位置已经移除了".into()));
                    }
                }
            }
            tx.commit()?;
            Ok(())
        })?;
        Ok(ids)
    }

    /// 续期。登记已经被回收认领或去掉了（例如暂停得太久）的返回假：东西可能已经删了。
    pub(crate) fn renew_scratch(
        &self,
        loc: LocationId,
        ids: &[ObjectId],
    ) -> Result<bool, DataError> {
        let due = ts(self.clock.now().plus(self.options.lease));
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let mut kept = 0;
            for id in ids {
                kept += tx.execute(
                    "UPDATE reclaim_queue SET due_at=?3
                     WHERE object_id=?1 AND location_id=?2 AND claimed=0",
                    params![id.0.as_slice(), loc.0.as_slice(), due],
                )?;
            }
            tx.commit()?;
            Ok(kept == ids.len())
        })
    }

    /// 用完了：`gone` 是已经删掉或没有写过的，去掉登记；`left` 是没删掉的，马上到期，交给回收。
    pub(crate) fn drop_scratch(
        &self,
        loc: LocationId,
        gone: &[ObjectId],
        left: &[ObjectId],
    ) -> Result<(), DataError> {
        let now = ts(self.clock.now());
        self.meta.with(|c| {
            let tx = c.transaction()?;
            for id in gone {
                tx.execute(
                    "DELETE FROM reclaim_queue WHERE object_id=?1 AND location_id=?2",
                    params![id.0.as_slice(), loc.0.as_slice()],
                )?;
            }
            for id in left {
                tx.execute(
                    "UPDATE reclaim_queue SET due_at=?3, lease=0 WHERE object_id=?1 AND location_id=?2",
                    params![id.0.as_slice(), loc.0.as_slice(), now],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// 登记能保持多久。
    pub(crate) fn scratch_lease(&self) -> std::time::Duration {
        self.options.lease
    }

    /// 把一个 blob 的内容从内存缓存里、各份副本从系统的缓存里去掉（见 [`crate::storage::ObjectStore::drop_cache`]）；
    /// 有一份做不到就返回假。
    pub(crate) fn drop_blob_cache(&self, id: super::BlobId) -> Result<bool, DataError> {
        let mut all = true;
        for (object, replicas) in self.blob_replicas(id, true)? {
            self.memory.forget(object);
            for r in replicas {
                all &= self
                    .copy_at(r.loc, r.key)
                    .is_ok_and(|s| s.drop_cache(object));
            }
        }
        Ok(all)
    }

    /// 一个 blob 的副本在哪些存储位置上。
    pub(crate) fn blob_locations(
        &self,
        id: super::BlobId,
    ) -> Result<std::collections::BTreeSet<LocationId>, DataError> {
        let replicas = self.blob_replicas(id, true)?;
        Ok(replicas.into_values().flatten().map(|r| r.loc).collect())
    }
}
