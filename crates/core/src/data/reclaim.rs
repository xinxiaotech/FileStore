//! 回收：删掉到期的、不再用的文件。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Weak};
use std::time::Duration;

use rusqlite::{OptionalExtension, params};

use super::rows::to16;
use super::{DataError, DataLayer, copies, ts};
use crate::clock::Timestamp;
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
    ///
    /// 有的删不掉时别的照常删；那几条歇一会儿再试，接连不成就歇得更久（见 [`DeleteRests`]）。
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
        let due: Vec<(ObjectId, LocationId, KeyId, bool)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT object_id, location_id, key_id, claimed FROM reclaim_queue WHERE due_at <= ?1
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
                    r.get::<_, bool>(3)?,
                ))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (o, l, k, claimed) = row?;
                let l = LocationId(to16(l)?);
                if !unread.contains(&l) {
                    v.push((ObjectId(to16(o)?), l, k, claimed));
                }
            }
            Ok(v)
        })?;
        let mut report = ReclaimReport::default();
        self.notice_online();
        // 删掉了、驱动还没有说都记在盘上了的。
        let mut deleted: Vec<Deleted> = Vec::new();
        let mut tries: BTreeMap<LocationId, Tries> = BTreeMap::new();
        for (_, loc, _, claimed) in &due {
            tries.entry(*loc).or_default().earlier |= claimed;
        }
        let total = due.len();
        for (done, (oid, loc, data_key, tried)) in due.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            let Some(store) = self.store(loc) else {
                continue;
            };
            let at = tries.entry(loc).or_default();
            // 上次没有删成的，还没有到再试的时候。
            if tried && self.deletes_rest(loc, &store) {
                at.rested = true;
                continue;
            }
            at.by = Some(Arc::downgrade(&store));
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
                Ok(()) | Err(StorageError::NotFound) => at.tried = true,
                Err(e) => {
                    at.failed(1, e);
                    continue;
                }
            }
            let at_once = !store.merges();
            deleted.push(Deleted {
                file: (oid, loc, data_key),
                by: Arc::downgrade(&store),
            });
            drop(store);
            // 删掉就算数的一个一个地去掉记录；要攒着落盘的攒一批。
            if at_once || deleted.len() >= TOGETHER {
                report.removed += self.forget_deleted(&mut deleted, &mut tries)?;
            }
        }
        report.removed += self.forget_deleted(&mut deleted, &mut tries)?;
        for (loc, t) in tries {
            self.note_deletes(loc, &t, report.cancelled)?;
            if let Some(why) = t.why {
                let name = self.location_name(loc);
                report.failed.push(NotDeleted {
                    location: name,
                    count: t.failed,
                    why,
                });
            }
        }
        Ok(report)
    }

    /// 去掉删好了的待删除记录，返回几条。先要驱动保证它们不会又出现：进程这时被强行结束的话，没有记在盘上
    /// 的删除不算数，那时记录还在，下次再删。做不到的留着记录。
    ///
    /// 问的是删它们的那个实例，不是现在用的：中间重新接入过的话，新的实例不知道旧的有哪些没有落盘。它已经
    /// 放开了（下线、移除）的问不到，也留着记录。
    fn forget_deleted(
        &self,
        deleted: &mut Vec<Deleted>,
        tries: &mut BTreeMap<LocationId, Tries>,
    ) -> Result<usize, DataError> {
        let mut settled: Vec<(Weak<dyn ObjectStore>, Option<StorageError>, bool)> = Vec::new();
        deleted.retain(|d| {
            let known = settled.iter().position(|(s, ..)| Weak::ptr_eq(s, &d.by));
            let i = known.unwrap_or_else(|| {
                let answer = d.by.upgrade().map(|s| s.settle_deletes());
                let ok = matches!(answer, Some(Ok(())));
                settled.push((d.by.clone(), answer.and_then(Result::err), ok));
                settled.len() - 1
            });
            let (_, error, ok) = &settled[i];
            if let Some(e) = error {
                tries.entry(d.file.1).or_default().failed(1, e);
            }
            *ok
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

    /// 没有删成的马上再试，不等歇够：用户要求回收时。
    pub fn retry_deletes(&self) {
        self.delete_rests.lock().unwrap().0.clear();
    }

    /// `loc` 上没有删成过的还在歇着。重新接入过的不歇：可能弄好了。
    fn deletes_rest(&self, loc: LocationId, store: &Arc<dyn ObjectStore>) -> bool {
        let rests = self.delete_rests.lock().unwrap();
        let rest = rests.0.get(&loc);
        rest.is_some_and(|r| {
            r.until > self.clock.now() && Weak::ptr_eq(&r.by, &Arc::downgrade(store))
        })
    }

    /// 记下一次回收里 `loc` 上删得怎样：有没有删成的，为什么；全都删成了就去掉。
    fn note_deletes(&self, loc: LocationId, t: &Tries, cancelled: bool) -> Result<(), DataError> {
        let id = loc.0.as_slice();
        let Some(why) = &t.why else {
            // 有没有试的，还不能说都好了。
            if t.tried && !t.rested && !cancelled {
                self.delete_rests.lock().unwrap().0.remove(&loc);
                self.meta.with(|c| {
                    Ok(c.execute(
                        "UPDATE location SET delete_problem=NULL
                         WHERE location_id=?1 AND delete_problem IS NOT NULL",
                        params![id],
                    )?)
                })?;
            }
            return Ok(());
        };
        let now = self.clock.now();
        if let (Some(by), false) = (&t.by, t.rested) {
            let mut rests = self.delete_rests.lock().unwrap();
            let last = rests.0.get(&loc).filter(|r| Weak::ptr_eq(&r.by, by));
            let times = last.map_or(0, |r| r.times + 1);
            let wait = FIRST_REST.saturating_mul(1 << times.min(16)).min(LAST_REST);
            let rest = DeleteRest {
                by: by.clone(),
                times,
                until: Timestamp(now.0.saturating_add(wait.as_millis() as u64)),
            };
            rests.0.insert(loc, rest);
        }
        self.meta.with(|c| {
            // 以前没有删成的都不在了的，从这次起重新算。
            if !t.earlier {
                c.execute(
                    "UPDATE location SET delete_problem=NULL WHERE location_id=?1",
                    params![id],
                )?;
            }
            Ok(c.execute(
                "UPDATE location SET delete_problem=?2,
                   delete_problem_again = delete_problem IS NOT NULL
                     AND (delete_problem_again OR ?3 - delete_problem_since >= ?4),
                   delete_problem_since =
                     CASE WHEN delete_problem IS NULL THEN ?3 ELSE delete_problem_since END
                 WHERE location_id=?1",
                params![id, why, ts(now), STILL.as_millis() as i64],
            )?)
        })?;
        Ok(())
    }

    fn location_name(&self, loc: LocationId) -> String {
        crate::locations::names(&self.meta).map_or_else(|_| loc.to_string(), |n| n.show(loc))
    }
}

/// 删不掉的歇多久再试：第一次这么久，接连不成时加倍，最多到这里。没有试过的照常删。
const FIRST_REST: Duration = Duration::from_secs(30);
const LAST_REST: Duration = Duration::from_secs(3600);
/// 过了这么久还是删不掉才告诉用户：偶尔一次出错不说。
const STILL: Duration = Duration::from_secs(60);

/// 各存储位置上删不掉的什么时候再试。只记在内存里：重新启动之后马上试一次。
#[derive(Default)]
pub(super) struct DeleteRests(HashMap<LocationId, DeleteRest>);

struct DeleteRest {
    /// 哪个实例删不掉。
    by: Weak<dyn ObjectStore>,
    times: u32,
    until: Timestamp,
}

/// 一次回收里，一个存储位置上的删除。
#[derive(Default)]
struct Tries {
    by: Option<Weak<dyn ObjectStore>>,
    /// 有以前认领过、没有删掉的。
    earlier: bool,
    /// 有的歇着，这次没有试。
    rested: bool,
    /// 有驱动说删掉了的。
    tried: bool,
    failed: usize,
    /// 第一个没有删成的原因。
    why: Option<String>,
}

impl Tries {
    fn failed(&mut self, n: usize, e: impl ToString) {
        self.failed += n;
        self.why.get_or_insert_with(|| e.to_string());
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
    /// 有没有删成的存储位置，各有几个、为什么。它们的记录留着，之后再试。
    pub failed: Vec<NotDeleted>,
}

impl ReclaimReport {
    /// 没有删成的，写在“回收了几个”后面；都删成了是空的。
    pub fn failed_note(&self) -> String {
        let one = |f: &NotDeleted| {
            format!(
                "；{} 上有 {} 个没有删成，之后再试：{}",
                f.location, f.count, f.why
            )
        };
        self.failed.iter().map(one).collect()
    }
}

/// 一次回收里，一个存储位置上没有删成的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotDeleted {
    pub location: String,
    pub count: usize,
    pub why: String,
}
