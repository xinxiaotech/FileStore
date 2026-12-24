//! 读缓存、缓存副本的续期和淘汰、只有缓存副本的 object。
//!
//! 缓存副本是带有效期（`expire_at`）的副本。读到没有缓存副本的 object 时排队建缓存，
//! 由后台线程取走执行，不阻塞读；从缓存副本读取会记下时间，批量续期。
//! 过期的缓存副本被淘汰，**唯一的例外**：去掉它之后剩下的副本会少于保底份数（或者一份
//! 都不剩）时不淘汰，它是保底的一部分，叫受保护的缓存副本。别处的副本补够之后照常淘汰。
//! 不受保护的，删之前还要确认剩下的副本完好（见 `confirm` 模块），确认不了的先留着。

use std::collections::{HashSet, VecDeque};
use std::rc::Rc;

use rusqlite::{OptionalExtension, params};

use super::confirm::{Confirmed, Confirming, still_sure};
use super::merge::Outlook;
use super::writes::Written;
use super::{BlobId, Checksum, DataError, DataLayer, SliceRow, replicas_of, to16, ts};
use crate::placement::{DesiredState, LocationInfo, Policy, plan_avoiding};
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
    pub checksum: Checksum,
}

/// 一次淘汰的统计。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvictReport {
    /// 淘汰了的缓存副本数（含为腾出空间淘汰的）。
    pub evicted: usize,
    /// 其中为触到保留空间的存储位置腾出空间而淘汰的（没到期也淘汰）。
    pub for_space: usize,
    /// 该淘汰、但剩下的副本现在确认不了完好，先留着的份数。
    pub waiting: usize,
    /// 中途被取消：没处理的过期缓存副本留给下一次。
    pub cancelled: bool,
    /// 恢复后保护期间（见 [`crate::recovery`]），一份也没淘汰。
    pub held: bool,
}

impl EvictReport {
    /// 给人看的一句话（不含“已取消”）。
    pub fn message(&self) -> String {
        if self.held {
            return format!("没有淘汰缓存副本：{}", crate::recovery::HELD);
        }
        let expired = self.evicted - self.for_space;
        let mut out = format!("淘汰了 {expired} 份过期的缓存副本");
        if self.for_space > 0 {
            out += &format!(
                "，另为触到保留空间的存储位置腾出空间淘汰了 {} 份",
                self.for_space
            );
        }
        if self.waiting > 0 {
            out += &format!("；{} 份先不淘汰，等能确认别的副本完好", self.waiting);
        }
        out
    }
}

/// 淘汰一份缓存副本的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Evicted {
    Yes,
    /// 受保底份数保护，或者已经不是能淘汰的了。
    No,
    /// 剩下的副本现在确认不了完好：等存储位置上线，或者等修复。
    Wait,
    /// 同上，而且情况不变的话再来一次也一样（见 `backlog` 模块）。
    WaitSettled,
    /// 受保底份数保护，情况不变的话再来一次也一样。
    Protected,
}

/// 为触到保留空间的存储位置腾空间时，淘汰到预计的可用空间比保留空间多出这么多：保留值的
/// 四分之一。免得刚回到保留值之上又触到。
pub fn eviction_margin(reserve: u64) -> u64 {
    reserve / 4
}

impl DataLayer {
    /// 某个 object 所属的 blob 和校验信息；没有被引用则 `None`。
    pub(crate) fn object_info(&self, object: ObjectId) -> Result<Option<ObjectInfo>, DataError> {
        let row: Option<(Vec<u8>, i64, Checksum)> = self.meta.with(|c| {
            Ok(c.prepare_cached(
                "SELECT s.blob_id, o.stored_size, o.checksum FROM object o
                 JOIN slice s ON s.object_id = o.object_id WHERE o.object_id=?1 LIMIT 1",
            )?
            .query_row(params![object.0.as_slice()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?)
        })?;
        row.map(|(b, size, sum)| {
            Ok(ObjectInfo {
                blob: BlobId(to16(b)?),
                stored_size: size as u64,
                checksum: sum,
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
    /// 不受保护的，还要先确认剩下的副本完好才淘汰，确认不了的留着（[`EvictReport::waiting`]）。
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
        self.refresh_backlog()?;
        let now = ts(self.clock.now());
        let locations = self.view();
        let drained: Vec<LocationId> = locations
            .iter()
            .filter(|l| l.desired == DesiredState::Drained)
            .map(|l| l.id)
            .collect();
        // (object, 存储位置, 是不是备用副本, 到期时间)
        // 已经看过、情况没变的不再看；很多时看一遍副本表要一会儿，在只读的连接上，不占着元数据库。
        let mut waiting = 0;
        let mut victims: Vec<(ObjectId, LocationId, bool, i64)> = self.meta.read(|c| {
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
                    let (object, loc) = (ObjectId(to16(o)?), LocationId(to16(l)?));
                    match self.backlog.lock().unwrap().get(object, loc) {
                        Some(w) => waiting += usize::from(w),
                        None => v.push((object, loc, fallback, expire_at)),
                    }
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
        let mut report = EvictReport {
            waiting,
            ..Default::default()
        };
        if victims.is_empty() {
            return Ok(report);
        }
        let is_drained = |loc: &LocationId| drained.contains(loc);
        victims.sort_by_key(|(object, loc, fallback, expire_at)| {
            (*object, !is_drained(loc), !*fallback, *expire_at, *loc)
        });
        let mut current: Option<Confirming> = None;
        let mut view = locations;
        let total = victims.len();
        for (done, (object, loc, _, _)) in victims.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            // 全部做完可能要很久：每个 object 都按现在的存储位置和策略看，排空可能取消了。
            if current.as_ref().is_none_or(|c| c.object != object) {
                current = self.confirming(object)?;
                view = self.view();
            }
            // 排空中的存储位置上的缓存副本过没过期都能去掉。
            let until = if drained_in(&view, loc) {
                i64::MAX
            } else {
                now
            };
            // 没有被引用的 object 等着被回收，不管它。
            let Some(of) = current.as_mut() else {
                continue;
            };
            self.evict_and_note(&mut report, of, loc, &view, until, false)?;
        }
        Ok(report)
    }

    /// 开始处理一个 object 要用的：校验信息和策略。没有被引用的是 `None`。
    pub(super) fn confirming(&self, object: ObjectId) -> Result<Option<Confirming>, DataError> {
        let began = self.clock.now();
        let Some(info) = self.object_info(object)? else {
            return Ok(None);
        };
        let policy = Rc::new(self.policy.policy_of(info.blob)?);
        Ok(Some(Confirming::new(object, &info, policy, began)))
    }

    /// 淘汰 `loc` 上到期时间不晚于 `until` 的缓存副本，`for_space` 时是为它腾空间：受保底份数保护的
    /// 不动，剩下的副本先确认完好。`view` 是现在的存储位置；核对完了再看一次，要删的理由没有了就不删。
    pub(super) fn evict_one(
        &self,
        of: &mut Confirming,
        loc: LocationId,
        view: &[LocationInfo],
        until: i64,
        for_space: bool,
    ) -> Result<Evicted, DataError> {
        let policy = of.policy.clone();
        let min = &policy.min_copies;
        let kept = self
            .meta
            .with(|c| Ok(replicas_of(c, of.object)?.min_copies_kept_without(min, view, loc)))?;
        if !kept {
            return Ok(Evicted::Protected);
        }
        let sure = match self.confirm_without(of, min, view, loc)? {
            Confirmed::Yes(sure) => sure,
            Confirmed::Wait { settled: true } => return Ok(Evicted::WaitSettled),
            Confirmed::Wait { settled: false } | Confirmed::Problem => return Ok(Evicted::Wait),
        };
        if !self.still_online(&sure) {
            return Ok(Evicted::Wait);
        }
        if !self.still_due(of, view)? || (for_space && !short_at(&self.view(), loc)) {
            return Ok(Evicted::No);
        }
        let due = ts(self.clock.now().plus(self.options.reclaim_grace));
        // 删除的事务里再确认一次：仍然是能淘汰的缓存副本，去掉之后仍然够保底份数，确认过的都还算数。
        let done = self.with_notes(|c, notes| {
            let tx = c.transaction()?;
            let replicas = replicas_of(&tx, of.object)?;
            if !replicas.min_copies_kept_without(min, view, loc) {
                return Ok(Evicted::No);
            }
            let good = still_sure(&tx, notes, of.object, &sure)?;
            if !replicas.kept_by(min, view, loc, |r| good.contains(&r.loc)) {
                return Ok(Evicted::Wait);
            }
            let gone = tx
                .query_row(
                    "DELETE FROM replica WHERE object_id=?1 AND location_id=?2
                       AND expire_at IS NOT NULL AND expire_at <= ?3 AND quarantined_at IS NULL
                     RETURNING key_id",
                    params![of.object.0.as_slice(), loc.0.as_slice(), until],
                    |r| crate::keys::key_at(r, 0),
                )
                .optional()?;
            let Some(data_key) = gone else {
                return Ok(Evicted::No);
            };
            super::queue_delete(&tx, of.object, loc, data_key, due, of.trust)?;
            tx.commit()?;
            Ok(Evicted::Yes)
        })?;
        self.replicas_changed(of.object);
        Ok(done)
    }

    /// 淘汰一份，把情况不变就不用再看的记下来；返回淘汰了没有，计进 `report`。
    fn evict_and_note(
        &self,
        report: &mut EvictReport,
        of: &mut Confirming,
        loc: LocationId,
        view: &[LocationInfo],
        until: i64,
        for_space: bool,
    ) -> Result<bool, DataError> {
        let changes = self.backlog.lock().unwrap().changes();
        let done = self.evict_one(of, loc, view, until, for_space)?;
        let note = |waiting| {
            let mut b = self.backlog.lock().unwrap();
            b.note(of.object, loc, waiting, changes);
        };
        match done {
            Evicted::Yes => report.evicted += 1,
            Evicted::Wait => report.waiting += 1,
            Evicted::WaitSettled => {
                report.waiting += 1;
                note(true);
            }
            Evicted::Protected => note(false),
            Evicted::No => {}
        }
        Ok(done == Evicted::Yes)
    }

    /// 淘汰缓存副本：先淘汰过期的（见 [`DataLayer::evict_expired_with`]），再为触到保留空间的
    /// 存储位置腾空间（见 [`DataLayer::evict_for_space_with`]）。后台的淘汰任务做的就是它。
    pub fn evict_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<EvictReport, DataError> {
        self.make_room_for_unreadable()?;
        let mut report = self.evict_expired_with(progress)?;
        if report.cancelled || report.held {
            return Ok(report);
        }
        let more = self.evict_for_space_with(progress)?;
        report.evicted += more.evicted;
        report.for_space += more.for_space;
        report.waiting += more.waiting;
        report.cancelled = more.cancelled;
        Ok(report)
    }

    /// 为触到保留空间的存储位置腾空间：淘汰那里的缓存副本，没到期的也淘汰，直到预计的可用空间
    /// （现在的可用空间，加上那里已经等着回收的文件，加上这次淘汰的）比保留空间多出一段余量
    /// （[`eviction_margin`]）。先淘汰到期早的。受保底份数保护的不淘汰，规则和过期淘汰一样
    /// （排空不用备用存储位置时，备用副本不算进剩下的；暂缓修复的副本不算），也要先确认剩下的副本
    /// 完好：宁可这里一直没有空间，也不拿最后一份好的去换。被隔离的副本不淘汰。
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
        self.refresh_backlog()?;
        let locations = self.view();
        // (存储位置, 还要腾出的字节数, 那里的缓存副本：object、大小)
        type Work = (LocationId, u64, Vec<(ObjectId, u64)>);
        let mut work: Vec<Work> = Vec::new();
        for l in &locations {
            if self.store(l.id).is_none() {
                continue;
            }
            let merging = self.merge_outlook(l);
            let Some(short) = self.meta.with(|c| short_of_space(c, l, &merging))? else {
                continue;
            };
            let candidates = self.meta.read(|c| {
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
                    let object = ObjectId(to16(o)?);
                    match self.backlog.lock().unwrap().get(object, l.id) {
                        Some(w) => report.waiting += usize::from(w),
                        None => v.push((object, size as u64)),
                    }
                }
                Ok(v)
            })?;
            if candidates.is_empty() {
                self.eviction_ended(l.id, true);
            } else {
                work.push((l.id, short, candidates));
            }
        }
        let total: usize = work.iter().map(|(_, _, v)| v.len()).sum();
        let mut done = 0;
        for (loc, mut short, candidates) in work {
            let mut no_more = true;
            for (object, size) in candidates {
                if short == 0 {
                    break;
                }
                if !progress(done, total) {
                    report.cancelled = true;
                    return Ok(report);
                }
                done += 1;
                let view = self.view();
                // 这期间有空间了，或者保留空间改小了。
                if !short_at(&view, loc) {
                    no_more = false;
                    break;
                }
                let Some(mut of) = self.confirming(object)? else {
                    continue;
                };
                if self.evict_and_note(&mut report, &mut of, loc, &view, i64::MAX, true)? {
                    report.for_space += 1;
                    self.evicted_for_space(loc, object, size);
                    short = short.saturating_sub(size);
                }
            }
            self.eviction_ended(loc, no_more && short > 0);
        }
        Ok(report)
    }
}

/// `loc` 是不是正在排空。
pub(super) fn drained_in(view: &[LocationInfo], loc: LocationId) -> bool {
    view.iter()
        .any(|l| l.id == loc && l.desired == DesiredState::Drained)
}

/// `loc` 是不是触到了保留空间。
pub(super) fn short_at(view: &[LocationInfo], loc: LocationId) -> bool {
    view.iter().any(|l| l.id == loc && l.reserve_hit())
}

/// 触到保留空间的存储位置还要淘汰多少字节的缓存副本；没有触到、或者等着回收的文件删掉、合并之后就够了的
/// 是 `None`。已经为腾空间淘汰了、还没有合并出来的也算上，不再淘汰一遍；现在合并不出来的（暂停着、歇着）
/// 不算。合并放不下时只腾出它要的，够了就先合并，不接着淘汰。
pub(super) fn short_of_space(
    c: &rusqlite::Connection,
    l: &LocationInfo,
    merging: &Outlook,
) -> Result<Option<u64>, DataError> {
    let Some(free) = l.free.filter(|_| l.reserve_hit()) else {
        return Ok(None);
    };
    // 已经等着回收的文件：去掉了记录（不是这里的副本了），文件还在。进行中的写入和
    // 复制的登记不算：写成之后是副本，不会腾出空间。
    let pending: i64 = c.query_row(
        "SELECT COALESCE(SUM(g.file_size), 0) FROM reclaim_queue g
         WHERE g.location_id=?1 AND g.lease=0
           AND NOT EXISTS (SELECT 1 FROM replica r
                           WHERE r.object_id = g.object_id
                             AND r.location_id = g.location_id
                             AND r.key_id = g.key_id)",
        params![l.id.0.as_slice()],
        |r| r.get(0),
    )?;
    let target = l.reserve.saturating_add(eviction_margin(l.reserve));
    let pending = pending.max(0) as u64;
    if let Some(need) = merging.need {
        let have = pending.saturating_add(merging.held_since);
        return Ok((have < need).then(|| need - have));
    }
    let merged = merging.gain.saturating_add(merging.held);
    let expected = (free.saturating_add(pending)).saturating_add(merged.min(merging.reclaimable));
    Ok((expected < target).then(|| target - expected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::Meta;
    use crate::storage::{MergeSpace, Stat};

    /// 合并腾得出来的先算上，不为它淘汰；合并没有地方抄时只淘汰它要的那么多。
    #[test]
    fn what_merging_gives_back_is_not_evicted_for() {
        let meta = Meta::open_memory().unwrap();
        let reserve = crate::reserve::Reserve::parse("1000").unwrap();
        let short = |free, merging: Outlook| {
            let gain = merging.gain;
            let st = Stat {
                free: Some(free),
                reclaimable: Some(gain),
                merge: Some(MergeSpace {
                    gain,
                    ..MergeSpace::default()
                }),
                ..Stat::default()
            };
            let l =
                LocationInfo::new(LocationId([1; 16]), "s").with_space(&st, Some(reserve), None);
            meta.with(|c| short_of_space(c, &l, &merging)).unwrap()
        };
        // 目标是保留空间再多四分之一：1250。
        let of = |gain, held, reclaimable| Outlook {
            gain,
            held,
            reclaimable,
            ..Outlook::default()
        };
        assert_eq!(short(1001, of(0, 0, 0)), None);
        assert_eq!(short(900, of(0, 0, 0)), Some(350));
        assert_eq!(short(900, of(300, 0, 300)), Some(50));
        assert_eq!(short(900, of(350, 0, 350)), None);
        assert_eq!(short(900, of(5000, 0, 5000)), None);
        // 零散的、已经为它淘汰了的也算，但不多算：总共就占着那么多。
        assert_eq!(short(900, of(0, 350, 400)), None);
        assert_eq!(short(900, of(100, 200, 400)), Some(50));
        assert_eq!(short(900, of(300, 200, 320)), Some(30));
        let needs = |held_since| Outlook {
            need: Some(70),
            held_since,
            ..of(5000, 0, 5000)
        };
        assert_eq!(short(900, needs(0)), Some(70));
        assert_eq!(short(900, needs(50)), Some(20));
        assert_eq!(short(900, needs(70)), None);
    }
}
