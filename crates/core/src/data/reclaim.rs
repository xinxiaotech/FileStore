//! 回收：删掉到期的、不再用的文件。

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use rusqlite::{OptionalExtension, params};

use super::rows::to16;
use super::{DataError, DataLayer, copies, ts};
use crate::keys::{KeyId, key_at};
use crate::storage::{LocationId, ObjectId, ObjectStore, StorageError};

impl DataLayer {
    /// 待删除表里的记录数：到期和没到期的都算。
    pub fn pending_delete_count(&self) -> Result<u64, DataError> {
        self.meta.with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM reclaim_queue", [], |r| {
                r.get::<_, i64>(0)
            })? as u64)
        })
    }

    /// 物理删除待删除表里已到期的 object，返回删除的个数，先到期的先删。
    /// 先认领再删除；删除失败则保留已认领的记录，下次继续。
    ///
    /// 认领时记录必须还在、还是到期的：列出到期记录之后，写入可能已经提交（登记被撤销，
    /// 文件成了副本），复制可能沿用了这条登记并延长了期限。这时文件有主，不能删。
    ///
    /// 认领之前还要复核副本表：这个存储位置上记着这个 object 的副本（不管什么状态）时，
    /// 文件是那条副本记录的，丢弃待删除记录，不删文件。还要看代替它的那份真的在
    /// （见 [`DataLayer::still_needed`]）。
    pub fn reclaim(&self) -> Result<usize, DataError> {
        Ok(self.reclaim_with(&mut |_, _| true)?.removed)
    }

    /// 同 [`DataLayer::reclaim`]，每处理一条到期记录之前调用 `progress(已处理的条数, 总数)`；
    /// 它返回假就取消。取消在两条记录之间生效，认领、删除文件、删除记录不会做到一半就停；
    /// 没处理的记录留在待删除表里，下次照常处理。
    pub fn reclaim_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<ReclaimReport, DataError> {
        // 恢复后保护期间一个文件也不删：记录留着，解除之后照常回收。
        if self.recovery_hold()?.is_some() {
            return Ok(ReclaimReport {
                held: true,
                ..Default::default()
            });
        }
        let now = ts(self.clock.now());
        let due: Vec<(ObjectId, LocationId, KeyId)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT object_id, location_id, key_id FROM reclaim_queue WHERE due_at <= ?1
                 ORDER BY due_at, object_id, location_id, key_id",
            )?;
            // 还没有查过的存储位置上一个文件也不删：记录说多余的那份可能是最后一份好的。
            let unread: BTreeSet<LocationId> = crate::unchecked::all_in(c)?
                .into_iter()
                .filter(|u| u.read_at_ms.is_none())
                .map(|u| u.location)
                .collect();
            let rows = stmt.query_map(params![now], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    key_at(r, 2)?,
                ))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (o, l, k) = row?;
                let l = LocationId(to16(l)?);
                if !unread.contains(&l) {
                    v.push((ObjectId(to16(o)?), l, k));
                }
            }
            Ok(v)
        })?;
        let mut report = ReclaimReport::default();
        self.notice_online();
        // 删掉了、驱动还没有说都记在盘上了的。
        let mut deleted: Vec<Deleted> = Vec::new();
        let total = due.len();
        for (done, (oid, loc, data_key)) in due.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            let Some(store) = self.store(loc) else {
                continue;
            };
            if self.still_needed(oid, loc, data_key)? {
                continue;
            }
            let claimed = self.meta.with(|c| {
                let tx = c.transaction()?;
                let file = params![oid.0.as_slice(), loc.0.as_slice(), data_key.0.as_slice()];
                let key = params![
                    oid.0.as_slice(),
                    loc.0.as_slice(),
                    now,
                    data_key.0.as_slice()
                ];
                let recorded: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM replica WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                        file,
                        |r| r.get(0),
                    )
                    .optional()?;
                let n = if recorded.is_some() {
                    tx.execute(
                        "DELETE FROM reclaim_queue
                         WHERE object_id=?1 AND location_id=?2 AND due_at <= ?3 AND key_id=?4",
                        key,
                    )?;
                    0
                } else {
                    super::merge::note_old_content(&tx, loc, data_key)?;
                    tx.execute(
                        "UPDATE reclaim_queue SET claimed=1
                         WHERE object_id=?1 AND location_id=?2 AND due_at <= ?3 AND key_id=?4",
                        key,
                    )?
                };
                tx.commit()?;
                Ok(n)
            })?;
            if claimed == 0 {
                continue;
            }
            match copies::delete_copy(store.as_ref(), oid, data_key) {
                Ok(()) | Err(StorageError::NotFound) => {}
                Err(_) => continue,
            }
            let at_once = !store.merges();
            deleted.push(Deleted {
                file: (oid, loc, data_key),
                by: Arc::downgrade(&store),
            });
            drop(store);
            // 删掉就算数的一个一个地去掉记录；要攒着落盘的攒一批。
            if at_once || deleted.len() >= TOGETHER {
                report.removed += self.forget_deleted(&mut deleted)?;
            }
        }
        report.removed += self.forget_deleted(&mut deleted)?;
        Ok(report)
    }

    /// 去掉删好了的待删除记录，返回几条。先要驱动保证它们不会又出现：进程这时被强行结束的话，没有记在盘上
    /// 的删除不算数，那时记录还在，下次再删。做不到的留着记录。
    ///
    /// 问的是删它们的那个实例，不是现在用的：中间重新接入过的话，新的实例不知道旧的有哪些没有落盘。它已经
    /// 放开了（下线、移除）的问不到，也留着记录。
    fn forget_deleted(&self, deleted: &mut Vec<Deleted>) -> Result<usize, DataError> {
        let mut settled: Vec<(Weak<dyn ObjectStore>, bool)> = Vec::new();
        deleted.retain(|d| {
            if let Some((_, ok)) = settled.iter().find(|(s, _)| Weak::ptr_eq(s, &d.by)) {
                return *ok;
            }
            let ok = d.by.upgrade().is_some_and(|s| s.settle_deletes().is_ok());
            settled.push((d.by.clone(), ok));
            ok
        });
        let n = deleted.len();
        if n > 0 {
            self.meta.with(|c| {
                let tx = c.transaction()?;
                for (oid, loc, key) in deleted.iter().map(|d| &d.file) {
                    tx.execute(
                        "DELETE FROM reclaim_queue
                         WHERE object_id=?1 AND location_id=?2 AND key_id=?3 AND claimed=1",
                        params![oid.0.as_slice(), loc.0.as_slice(), key.0.as_slice()],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })?;
        }
        for (object, loc, _) in deleted.drain(..).map(|d| d.file) {
            self.reclaimed_evicted(loc, object);
        }
        Ok(n)
    }
}

/// 删掉了的一个文件，和删它的那个实例。只认得出它，不拿着它：回收可能暂停很久，这期间下线要马上放开那块盘。
struct Deleted {
    file: (ObjectId, LocationId, KeyId),
    by: Weak<dyn ObjectStore>,
}

/// 要攒着落盘的删除，攒这么多个去掉一次记录。
const TOGETHER: usize = 512;

/// 一次回收的统计。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReclaimReport {
    /// 删除了的文件数。
    pub removed: usize,
    /// 中途被取消：没处理的到期记录留在待删除表里。
    pub cancelled: bool,
    /// 恢复后保护期间（见 [`crate::recovery`]），一个也没删。
    pub held: bool,
}
