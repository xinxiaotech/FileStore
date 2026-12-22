//! 读缓存、缓存副本的续期和淘汰、只有缓存副本的 object。
//!
//! 缓存副本是带有效期（`expire_at`）的副本。读到没有缓存副本的 object 时排队建缓存，
//! 由后台线程取走执行，不阻塞读；从缓存副本读取会记下时间，批量续期。
//! 过期的缓存副本被淘汰，**唯一的例外**：去掉它之后剩下的副本会少于保底份数（或者一份
//! 都不剩）时不淘汰，它是保底的一部分，叫受保护的缓存副本。别处的副本补够之后照常淘汰。

use std::collections::{HashSet, VecDeque};

use rusqlite::{OptionalExtension, params};

use super::inspect::MinCopiesStatus;
use super::writes::Written;
use super::{
    BlobId, DataError, DataLayer, SliceRow, min_copies_kept_without, replicas_of, to16, ts,
};
use crate::placement::{DesiredState, MinCopies, Policy, plan_avoiding};
use crate::storage::{LocationId, ObjectId};

const MAX_JOBS: usize = 1024;

#[derive(Default)]
pub(crate) struct Jobs {
    queue: VecDeque<ObjectId>,
    queued: HashSet<ObjectId>,
}

/// 把读缓存要求当作唯一的要求，用来规划缓存副本该在哪里。
pub(crate) fn cache_only(policy: &Policy) -> Option<(Policy, std::time::Duration)> {
    let spec = policy.read_cache.as_ref()?;
    Some((Policy::new(spec.clauses.clone()), spec.ttl))
}

pub(crate) struct ObjectInfo {
    pub blob: BlobId,
    pub stored_size: u64,
    pub checksum: u32,
}

/// 一次淘汰的统计。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvictReport {
    /// 淘汰了的缓存副本数（含为腾出空间淘汰的）。
    pub evicted: usize,
    /// 其中为触到保留空间的存储位置腾出空间而淘汰的（没到期也淘汰）。
    pub for_space: usize,
    /// 中途被取消：没处理的过期缓存副本留给下一次。
    pub cancelled: bool,
    /// 恢复保护期间（见 [`crate::recovery`]），一份也没淘汰。
    pub held: bool,
}

impl EvictReport {
    /// 给人看的一句话（不含“已取消”）。
    pub fn message(&self) -> String {
        if self.held {
            return format!("没有淘汰缓存副本：{}", crate::recovery::HELD);
        }
        let expired = self.evicted - self.for_space;
        if self.for_space == 0 {
            format!("淘汰了 {expired} 份过期的缓存副本")
        } else {
            format!(
                "淘汰了 {expired} 份过期的缓存副本，另为触到保留空间的存储位置腾出空间淘汰了 {} 份",
                self.for_space
            )
        }
    }
}

/// 为触到保留空间的存储位置腾空间时，淘汰到预计的可用空间比保留空间多出这么多：保留值的
/// 四分之一。免得刚回到保留值之上又触到。
pub fn eviction_margin(reserve: u64) -> u64 {
    reserve / 4
}

impl DataLayer {
    /// 某个 object 所属的 blob 和校验信息；没有被引用则 `None`。
    pub(crate) fn object_info(&self, object: ObjectId) -> Result<Option<ObjectInfo>, DataError> {
        let row: Option<(Vec<u8>, i64, i64)> = self.meta.with(|c| {
            Ok(c.query_row(
                "SELECT s.blob_id, o.stored_size, o.checksum FROM object o
                 JOIN slice s ON s.object_id = o.object_id WHERE o.object_id=?1 LIMIT 1",
                params![object.0.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
        })?;
        row.map(|(b, size, sum)| {
            Ok(ObjectInfo {
                blob: BlobId(to16(b)?),
                stored_size: size as u64,
                checksum: sum as u32,
            })
        })
        .transpose()
    }

    /// 读之后调用：缓存要求的存储位置上还缺副本的 object 排进队列。
    pub(crate) fn queue_read_cache(&self, blob: BlobId, slices: &[SliceRow]) {
        // 读不出策略时这次不建缓存：缓存不影响数据的安全，下次读到再排。
        let Ok(policy) = self.policy.policy_of(blob) else {
            return;
        };
        let Some((only, _)) = cache_only(&policy) else {
            return;
        };
        let view = self.view();
        let mut jobs = self.cache_jobs.lock().unwrap();
        for s in slices {
            if jobs.queued.contains(&s.object_id) || jobs.queue.len() >= MAX_JOBS {
                continue;
            }
            let existing: Vec<LocationId> = s.locations.iter().map(|r| r.loc).collect();
            // 有这个 object 被隔离的副本的存储位置上建不了缓存副本，不为它排队。
            if !plan_avoiding(&only, &view, &existing, &s.quarantined)
                .add
                .is_empty()
            {
                jobs.queued.insert(s.object_id);
                jobs.queue.push_back(s.object_id);
            }
        }
    }

    /// 排着队等建读缓存副本的 object 数。
    #[cfg(test)]
    pub(crate) fn queued_cache_jobs(&self) -> usize {
        self.cache_jobs.lock().unwrap().queue.len()
    }

    /// 取走最多 `max` 个排队的任务，建读缓存副本，返回新建的副本数。
    pub fn run_cache_jobs(&self, max: usize) -> usize {
        let mut made = 0;
        for _ in 0..max {
            let Some(object) = ({
                let mut jobs = self.cache_jobs.lock().unwrap();
                let o = jobs.queue.pop_front();
                if let Some(o) = o {
                    jobs.queued.remove(&o);
                }
                o
            }) else {
                break;
            };
            made += self.build_read_cache(object).unwrap_or(0);
        }
        made
    }

    fn build_read_cache(&self, object: ObjectId) -> Result<usize, DataError> {
        let Some(info) = self.object_info(object)? else {
            return Ok(0);
        };
        let policy = self.policy.policy_of(info.blob)?;
        let Some((only, ttl)) = cache_only(&policy) else {
            return Ok(0);
        };
        let super::ObjectReplicas {
            counted: replicas,
            quarantined,
            ..
        } = self.meta.with(|c| replicas_of(c, object))?;
        let existing: Vec<LocationId> = replicas.iter().map(|r| r.loc).collect();
        let view = self.room_for(&self.view(), info.stored_size, super::Purpose::Write);
        let p = plan_avoiding(&only, &view, &existing, &quarantined);
        let expire = Some(ts(self.clock.now().plus(ttl)));
        let mut made = 0;
        for loc in p.add {
            if self
                .copy_replica(
                    object,
                    info.stored_size,
                    info.checksum,
                    &replicas,
                    Written::cache(loc, expire),
                )
                .unwrap_or(false)
            {
                made += 1;
            }
        }
        Ok(made)
    }

    /// 把记下的读取时间写进元数据库续期：剩余有效期不足一半才续，续成“读取时间加有效期”。
    /// 备用副本不续期：它不再被保底份数需要时就该淘汰，之后的读取再按读缓存建一份。
    pub fn flush_touches(&self) -> usize {
        let touched: Vec<_> = std::mem::take(&mut *self.touches.lock().unwrap())
            .into_iter()
            .collect();
        let mut renewed = 0;
        for ((object, loc), at) in touched {
            let Ok(Some(info)) = self.object_info(object) else {
                continue;
            };
            // 读不出策略时这次不续期：续期丢了只会让缓存早些到期。
            let Ok(policy) = self.policy.policy_of(info.blob) else {
                continue;
            };
            let Some((_, ttl)) = cache_only(&policy) else {
                continue;
            };
            let half = ttl.as_millis() as i64 / 2;
            let new_expire = ts(at.plus(ttl));
            let n = self.meta.with(|c| {
                Ok(c.execute(
                    "UPDATE replica SET expire_at=?1
                     WHERE object_id=?2 AND location_id=?3 AND quarantined_at IS NULL
                       AND fallback=0 AND expire_at IS NOT NULL AND expire_at < ?4",
                    params![
                        new_expire,
                        object.0.as_slice(),
                        loc.0.as_slice(),
                        ts(at) + half
                    ],
                )?)
            });
            renewed += n.unwrap_or(0);
        }
        renewed
    }

    /// 淘汰已过期的缓存副本，受保底份数保护的除外：去掉之后剩下的副本（持久副本和缓存副本
    /// 都算，离线存储位置上的也算，按计数键数）会少于保底份数时不动，过期多久都一样。
    /// 排空中的存储位置上的缓存副本不等有效期：它们本来就要搬走，同样受保底份数保护。
    /// 一个 object 有几份能淘汰的缓存副本、只能去掉一部分时，先去掉排空中的存储位置上的，
    /// 其次是备用副本（备用存储位置只是临时放），其次过期早的。
    /// 物理文件经宽限期后由回收删除。返回淘汰的个数。
    ///
    /// 被隔离的副本不淘汰（它留到用户确认删除），也不算进剩下的副本。
    pub fn evict_expired(&self) -> Result<usize, DataError> {
        Ok(self.evict_expired_with(&mut |_, _| true)?.evicted)
    }

    /// 同 [`DataLayer::evict_expired`]，每处理一份过期的缓存副本之前调用
    /// `progress(已处理的份数, 总数)`；它返回假就取消。取消在两份副本之间生效，每一份的淘汰
    /// 都在自己的事务里，没处理的下次照常处理。
    pub fn evict_expired_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<EvictReport, DataError> {
        if self.recovery_hold()?.is_some() {
            return Ok(EvictReport {
                held: true,
                ..Default::default()
            });
        }
        let now = ts(self.clock.now());
        let due = ts(self.clock.now().plus(self.options.gc_grace));
        let locations = self.view.locations();
        let drained: Vec<LocationId> = locations
            .iter()
            .filter(|l| l.desired == DesiredState::Drained)
            .map(|l| l.id)
            .collect();
        // (object, 存储位置, 是不是备用副本, 到期时间)
        let mut victims: Vec<(ObjectId, LocationId, bool, i64)> = self.meta.with(|c| {
            let mut v = Vec::new();
            let mut collect = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> Result<(), DataError> {
                let mut stmt = c.prepare(sql)?;
                let rows = stmt.query_map(p, |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, bool>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?;
                for row in rows {
                    let (o, l, fallback, expire_at) = row?;
                    v.push((
                        ObjectId(to16(o)?),
                        LocationId(to16(l)?),
                        fallback,
                        expire_at,
                    ));
                }
                Ok(())
            };
            collect(
                "SELECT object_id, location_id, fallback, expire_at FROM replica
                 WHERE expire_at IS NOT NULL AND expire_at <= ?1 AND quarantined_at IS NULL",
                &[&now],
            )?;
            for loc in &drained {
                collect(
                    "SELECT object_id, location_id, fallback, expire_at FROM replica
                     WHERE location_id=?1 AND expire_at > ?2 AND quarantined_at IS NULL",
                    &[&loc.0.as_slice(), &now],
                )?;
            }
            Ok(v)
        })?;
        let mut report = EvictReport::default();
        if victims.is_empty() {
            return Ok(report);
        }
        let is_drained = |loc: &LocationId| drained.contains(loc);
        victims.sort_by_key(|(object, loc, fallback, expire_at)| {
            (*object, !is_drained(loc), !*fallback, *expire_at, *loc)
        });
        let mut current: Option<(ObjectId, MinCopies)> = None;
        let total = victims.len();
        for (done, (object, loc, _, _)) in victims.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            // 排空中的存储位置上的缓存副本过没过期都能去掉。
            let until = if is_drained(&loc) { i64::MAX } else { now };
            if current.as_ref().is_none_or(|(o, _)| *o != object) {
                // 没有被引用的 object 等着被回收，没有策略可问：至少留一份。
                let min = self
                    .object_info(object)?
                    .map(|info| self.policy.policy_of(info.blob).map(|p| p.min_copies))
                    .transpose()?
                    .unwrap_or_default();
                current = Some((object, min));
            }
            let min = &current.as_ref().unwrap().1;
            // 删除的事务里再确认一次：仍然是能淘汰的缓存副本，去掉之后仍然够保底份数。
            let n = self.meta.with(|c| {
                let tx = c.transaction()?;
                if !min_copies_kept_without(&tx, min, &locations, object, loc)? {
                    return Ok(0);
                }
                let n = tx.execute(
                    "DELETE FROM replica WHERE object_id=?1 AND location_id=?2
                       AND expire_at IS NOT NULL AND expire_at <= ?3 AND quarantined_at IS NULL",
                    params![object.0.as_slice(), loc.0.as_slice(), until],
                )?;
                if n > 0 {
                    tx.execute(
                        "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, ?3, 0)",
                        params![object.0.as_slice(), loc.0.as_slice(), due],
                    )?;
                }
                tx.commit()?;
                Ok(n)
            })?;
            report.evicted += n;
        }
        Ok(report)
    }

    /// 淘汰缓存副本：先淘汰过期的（见 [`DataLayer::evict_expired_with`]），再为触到保留空间的
    /// 存储位置腾空间（见 [`DataLayer::evict_for_space_with`]）。后台的淘汰任务做的就是它。
    pub fn evict_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<EvictReport, DataError> {
        let mut report = self.evict_expired_with(progress)?;
        if report.cancelled || report.held {
            return Ok(report);
        }
        let more = self.evict_for_space_with(progress)?;
        report.evicted += more.evicted;
        report.for_space += more.for_space;
        report.cancelled = more.cancelled;
        Ok(report)
    }

    /// 为触到保留空间的存储位置腾空间：淘汰那里的缓存副本，没到期的也淘汰，直到预计的可用空间
    /// （现在的可用空间，加上那里已经等着回收的文件，加上这次淘汰的）比保留空间多出一段余量
    /// （[`eviction_margin`]）。先淘汰到期早的。受保底份数保护的不淘汰，规则和过期淘汰一样
    /// （排空不用备用存储位置时，备用副本不算进剩下的；暂缓修复的副本不算）。被隔离的副本
    /// 不淘汰。
    ///
    /// 淘汰只是去掉记录，文件经宽限期才由回收删掉，这段时间可用空间不会回升，这个存储位置
    /// 照样不接收新数据。可用空间不知道的存储位置不处理。每处理一份之前调用 `progress`，
    /// 它返回假就取消。
    pub fn evict_for_space_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<EvictReport, DataError> {
        let mut report = EvictReport {
            held: self.recovery_hold()?.is_some(),
            ..Default::default()
        };
        if report.held {
            return Ok(report);
        }
        let locations = self.view.locations();
        let due = ts(self.clock.now().plus(self.options.gc_grace));
        // (存储位置, 还要腾出的字节数, 那里的缓存副本：object、大小)
        type Work = (LocationId, u64, Vec<(ObjectId, u64)>);
        let mut work: Vec<Work> = Vec::new();
        for l in &locations {
            let Some(free) = l.free else { continue };
            if !l.reserve_hit() || self.store(l.id).is_none() {
                continue;
            }
            let (pending, candidates) = self.meta.with(|c| {
                // 已经等着回收的文件：去掉了记录（不是这里的副本了），文件还在。进行中的写入和
                // 复制的登记不算：写成之后是副本，不会腾出空间。
                let pending: i64 = c.query_row(
                    "SELECT COALESCE(SUM(o.stored_size), 0) FROM gc_queue g
                     JOIN object o ON o.object_id = g.object_id
                     WHERE g.location_id=?1 AND g.lease=0
                       AND NOT EXISTS (SELECT 1 FROM replica r
                                       WHERE r.object_id = g.object_id
                                         AND r.location_id = g.location_id)",
                    params![l.id.0.as_slice()],
                    |r| r.get(0),
                )?;
                let mut stmt = c.prepare(
                    "SELECT r.object_id, o.stored_size FROM replica r
                     JOIN object o ON o.object_id = r.object_id
                     WHERE r.location_id=?1 AND r.expire_at IS NOT NULL
                       AND r.quarantined_at IS NULL
                     ORDER BY r.expire_at, r.object_id",
                )?;
                let rows = stmt.query_map(params![l.id.0.as_slice()], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
                })?;
                let mut v = Vec::new();
                for row in rows {
                    let (o, size) = row?;
                    v.push((ObjectId(to16(o)?), size as u64));
                }
                Ok((pending as u64, v))
            })?;
            let target = l.reserve.saturating_add(eviction_margin(l.reserve));
            let expected = free.saturating_add(pending);
            if expected < target && !candidates.is_empty() {
                work.push((l.id, target - expected, candidates));
            }
        }
        let total: usize = work.iter().map(|(_, _, v)| v.len()).sum();
        let mut done = 0;
        for (loc, mut short, candidates) in work {
            for (object, size) in candidates {
                if short == 0 {
                    break;
                }
                if !progress(done, total) {
                    report.cancelled = true;
                    return Ok(report);
                }
                done += 1;
                // 没有被引用的 object 等着被回收，没有策略可问：至少留一份。
                let min = self
                    .object_info(object)?
                    .map(|info| self.policy.policy_of(info.blob).map(|p| p.min_copies))
                    .transpose()?
                    .unwrap_or_default();
                let n = self.meta.with(|c| {
                    let tx = c.transaction()?;
                    if !min_copies_kept_without(&tx, &min, &locations, object, loc)? {
                        return Ok(0);
                    }
                    let n = tx.execute(
                        "DELETE FROM replica WHERE object_id=?1 AND location_id=?2
                           AND expire_at IS NOT NULL AND quarantined_at IS NULL",
                        params![object.0.as_slice(), loc.0.as_slice()],
                    )?;
                    if n > 0 {
                        tx.execute(
                            "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, ?3, 0)",
                            params![object.0.as_slice(), loc.0.as_slice(), due],
                        )?;
                    }
                    tx.commit()?;
                    Ok(n)
                })?;
                if n > 0 {
                    report.evicted += n;
                    report.for_space += n;
                    short = short.saturating_sub(size);
                }
            }
        }
        Ok(report)
    }

    /// 靠缓存副本才达到保底份数的 object 及其大小：持久副本按计数键算不够保底份数，有缓存
    /// 副本补着（补上之后够不够都算）。这些缓存副本受保护，过了有效期也不淘汰。只有缓存副本的
    /// object 也在其中。
    ///
    /// 只看有缓存副本的 object，不扫全部；没有被引用的 object 等着被回收，不算。
    pub fn protected_cache_objects(&self) -> Result<Vec<(ObjectId, u64)>, DataError> {
        // (object, 大小, 所属 blob, 各副本所在的存储位置和是不是缓存副本)
        type Row = (ObjectId, u64, BlobId, Vec<(LocationId, bool)>);
        let candidates: Vec<Row> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT r.object_id, r.location_id, r.expire_at IS NOT NULL, o.stored_size,
                        (SELECT s.blob_id FROM slice s WHERE s.object_id = r.object_id LIMIT 1)
                 FROM replica r JOIN object o ON o.object_id = r.object_id
                 WHERE r.quarantined_at IS NULL
                   AND r.object_id IN (SELECT object_id FROM replica
                                       WHERE expire_at IS NOT NULL AND quarantined_at IS NULL)
                 ORDER BY r.object_id, r.location_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<Vec<u8>>>(4)?,
                ))
            })?;
            let mut out: Vec<Row> = Vec::new();
            for row in rows {
                let (object, loc, cache, size, blob) = row?;
                let Some(blob) = blob else {
                    continue;
                };
                let object = ObjectId(to16(object)?);
                let replica = (LocationId(to16(loc)?), cache);
                match out.last_mut() {
                    Some(last) if last.0 == object => last.3.push(replica),
                    _ => out.push((object, size as u64, BlobId(to16(blob)?), vec![replica])),
                }
            }
            Ok(out)
        })?;
        let locations = self.view.locations();
        let mut policies: std::collections::HashMap<BlobId, MinCopies> = Default::default();
        let mut found = Vec::new();
        for (object, size, blob, replicas) in candidates {
            let min = match policies.entry(blob) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(self.policy.policy_of(blob)?.min_copies)
                }
            };
            let (have, cache) = MinCopiesStatus::count(min, &locations, replicas);
            if cache > 0 && have - cache < min.required() {
                found.push((object, size));
            }
        }
        Ok(found)
    }

    /// `loc` 上受保护的缓存副本的份数和大小：去掉它剩下的副本就少于保底份数，淘汰不会去掉它。
    /// 和淘汰用同一个判断，所以在不用备用存储位置的排空中的存储位置上，备用副本不算进剩下的。
    /// 排空中的存储位置上的这些副本就是排空等着的：别处放不下、保底份数还要它们。
    ///
    /// 只看这里的缓存副本，每份问一次保底份数；没有被引用的 object 等着被回收，不算。
    pub fn protected_on(&self, loc: LocationId) -> Result<(usize, u64), DataError> {
        let candidates: Vec<(ObjectId, u64, BlobId)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT r.object_id, o.stored_size,
                        (SELECT s.blob_id FROM slice s WHERE s.object_id = r.object_id LIMIT 1)
                 FROM replica r JOIN object o ON o.object_id = r.object_id
                 WHERE r.location_id=?1 AND r.expire_at IS NOT NULL AND r.quarantined_at IS NULL",
            )?;
            let rows = stmt.query_map(params![loc.0.as_slice()], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<Vec<u8>>>(2)?,
                ))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (object, size, blob) = row?;
                if let Some(blob) = blob {
                    v.push((ObjectId(to16(object)?), size as u64, BlobId(to16(blob)?)));
                }
            }
            Ok(v)
        })?;
        let locations = self.view.locations();
        let mut policies: std::collections::HashMap<BlobId, MinCopies> = Default::default();
        let (mut count, mut bytes) = (0, 0);
        for (object, size, blob) in candidates {
            let min = match policies.entry(blob) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(self.policy.policy_of(blob)?.min_copies)
                }
            };
            if !self
                .meta
                .with(|c| min_copies_kept_without(c, min, &locations, object, loc))?
            {
                count += 1;
                bytes += size;
            }
        }
        Ok((count, bytes))
    }

    /// 有备用副本的 object 数和它们的大小。被隔离的副本不算。
    pub fn fallback_objects(&self) -> Result<(usize, u64), DataError> {
        self.meta.with(|c| {
            let (n, bytes): (i64, i64) = c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(o.stored_size), 0) FROM object o
                 WHERE EXISTS (SELECT 1 FROM replica r
                               WHERE r.object_id = o.object_id AND r.fallback=1
                                 AND r.quarantined_at IS NULL)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((n as usize, bytes as u64))
        })
    }

    /// 只有缓存副本（没有任何持久副本）的 object 及其大小。被隔离的副本不算。
    pub fn cache_only_objects(&self) -> Result<Vec<(ObjectId, u64)>, DataError> {
        self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT o.object_id, o.stored_size FROM object o
                 WHERE EXISTS (SELECT 1 FROM replica r
                               WHERE r.object_id = o.object_id AND r.quarantined_at IS NULL)
                   AND NOT EXISTS (SELECT 1 FROM replica d
                                   WHERE d.object_id = o.object_id AND d.expire_at IS NULL
                                     AND d.quarantined_at IS NULL)
                 ORDER BY o.object_id",
            )?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
            let mut v = Vec::new();
            for row in rows {
                let (o, size) = row?;
                v.push((ObjectId(to16(o)?), size as u64));
            }
            Ok(v)
        })
    }
}
