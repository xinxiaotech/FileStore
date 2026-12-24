//! 修复：核对之后怎样下结论、隔离有问题的副本、恢复又通过核对的被隔离的副本。
//!
//! 修复把有问题的副本标为隔离：它不再算数，记录和文件留着，等用户确认后删除；之后调和器
//! 从好的副本补一份。隔离之前重新读一次这份副本，并且要这个 object 另有一份当下核对通过的
//! 副本，才动手。没有任何好副本的 object 报告为丢失，不改动任何记录。
//!
//! 被隔离的副本这次又通过核对（文件被放回、网盘恢复一致）时，重新读一次确认，恢复成算数的
//! 副本。object 这时已经补够了的话，它就是一份多余的副本，由调和按移除多余副本的规则处理。
//!
//! 一个存储位置一次出现大量丢失（份数和比例都达到，只数丢失、不数损坏），多半是路径或挂载
//! 出了问题：暂停对它的自动修复。暂停期间它上面有问题的副本（丢失的和损坏的）都不隔离，记成
//! 暂缓修复的副本（`repair_held` 表），等用户照常修复或者重新检查；它上面丢失的副本也不让
//! object 被判为丢失。暂停的状态就是这张表：存储位置上有还算数的暂缓修复的副本，就是暂停着。
//!
//! 照常修复之后没能修复的副本（这个 object 没有另一份当下通过的副本）在表里记成“已确认”
//! （`CONFIRMED`）：用户已经确认它们真的丢了，它们不再计入大量丢失的判定，也不再暂缓修复，
//! 按平常的规则下结论；它们又通过核对时这一条去掉。否则只有一份副本的 object 丢了一大片时，
//! 照常修复之后的下一次检查又会暂停。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::params;

use super::quarantine::QuarantineReason;
use super::verify::ReplicaCheck;
use super::{Checksum, DataError, DataLayer, replica_locations, to16, ts};
use crate::storage::{LocationId, ObjectId};

/// `repair_held` 里照常修复之后没能修复、用户已确认丢失的副本的标记（放在 reason 列）。
const CONFIRMED: &str = "confirmed";

/// 一次检查里一个存储位置上至少丢失这么多份副本，才可能算大量丢失。初值，是推测。
pub const PAUSE_MIN_MISSING: usize = 10;
/// 并且丢失的份数不低于这个存储位置这次核对了的副本数的百分之几。初值，是推测。
pub const PAUSE_MIN_PERCENT: usize = 5;

/// 一个存储位置这次核对了 `checked` 份副本（无误、丢失、损坏的都算，接入不上的不算），
/// 其中丢失 `missing` 份：算不算大量丢失。
pub fn mass_loss(missing: usize, checked: usize) -> bool {
    missing >= PAUSE_MIN_MISSING && missing * 100 >= checked * PAUSE_MIN_PERCENT
}

/// 这次核对覆盖了多少：整体检查能重新判定各存储位置暂停与否；检查单个文件、读到损坏之后
/// 核对几个 object 只看了一小部分，只会让存储位置暂停，不解除。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scope {
    /// 整体检查，和它开始的时间（毫秒）。
    All {
        started_ms: u64,
    },
    Part,
}

/// 暂停了自动修复的一个存储位置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepairPause {
    pub location: LocationId,
    /// 暂缓修复的副本里丢失的和损坏的份数（只算还记着、还算数的副本）。
    pub missing: usize,
    pub corrupt: usize,
    /// 最近一次发现其中的副本有问题的时间（毫秒）。
    pub found_at: u64,
}

/// 一次核对里一份副本的结论。
#[derive(Clone, Debug)]
pub(super) struct Found {
    pub object: ObjectId,
    pub loc: LocationId,
    pub size: u64,
    pub checksum: Checksum,
    /// 无误、丢失、损坏、接入不上之一。
    pub result: ReplicaCheck,
    /// 接入不上的：只是这一份读不出来，不是整个存储位置读不到。
    pub its_own: bool,
    /// 核对之前它已经被隔离。
    pub quarantined: bool,
}

/// 下结论和修复的结果。
#[derive(Debug, Default)]
pub(super) struct Settled {
    /// 没有任何好副本、也没有因接入不上而无法核对的副本的 object。
    pub lost: Vec<ObjectId>,
    /// 同上，但有一份坏了的副本旁边还有说不准的文件，见 [`super::CheckReport::unopened`]。
    pub unopened: Vec<(ObjectId, String)>,
    /// 隔离的副本。
    pub quarantined: Vec<(ObjectId, LocationId)>,
    /// 恢复成算数的份数。
    pub restored: usize,
    /// 所在的存储位置暂停了自动修复、因而没有隔离的有问题的副本。
    pub held: Vec<(ObjectId, LocationId)>,
    /// 这次之后暂停了自动修复的存储位置。
    pub paused: Vec<LocationId>,
    /// 下结论时副本记录还在的那些核对结论：核对期间被删掉的副本不算。
    pub found: Vec<Found>,
}

impl DataLayer {
    /// 按一次做完的核对的结论下结论并修复：先恢复又通过核对的被隔离的副本
    /// （恢复的那份可以当修复用的好副本），再隔离另有好副本的有问题的副本。暂停了自动修复的
    /// 存储位置上的有问题的副本不隔离，记成暂缓修复的副本。
    ///
    /// 只看副本记录现在还在的结论：核对是从开始时的副本表出发的，期间文件被删除并回收、
    /// 缓存副本被淘汰、副本被排空或整理换掉的，读的时候已经没有文件，不能算丢失，否则会
    /// 让存储位置误判为大量丢失，object 误判为丢失。
    ///
    /// `moved` 是刚在别处找回了副本的 object（见 `refind` 模块）：它们原来的副本丢失是因为搬了家，
    /// 不是那个存储位置出了问题，不计入大量丢失的判定。
    ///
    /// 和别的修复错开：等它们做完才开始。等的时候和等完之后 `cancelled` 返回真（被取消了）时
    /// 不再等、不修复，返回 `None`。
    pub(super) fn settle(
        &self,
        found: Vec<Found>,
        scope: Scope,
        moved: &BTreeSet<ObjectId>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Settled>, DataError> {
        // 别的修复（照常修复可能暂停着、等着限速）不知道要多久：等的时候每隔一会儿看一次
        // 有没有被取消，被取消就不等了。
        let _one_at_a_time = loop {
            match self.repair_lock.try_lock() {
                Ok(g) => break g,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if cancelled() {
                        return Ok(None);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        };
        if cancelled() {
            return Ok(None);
        }
        let found = self.still_recorded(found)?;
        let found = found.as_slice();
        let mut out = Settled::default();
        // 每个存储位置这次核对了几份算数的副本、其中丢失几份。
        let confirmed = self.confirmed_replicas()?;
        let is_confirmed = |f: &Found| confirmed.contains(&(f.object, f.loc));
        let mut per_loc: BTreeMap<LocationId, (usize, usize)> = BTreeMap::new();
        for f in found.iter().filter(|f| !f.quarantined && !is_confirmed(f)) {
            let entry = per_loc.entry(f.loc).or_default();
            match f.result {
                ReplicaCheck::Missing if moved.contains(&f.object) => {}
                ReplicaCheck::Ok | ReplicaCheck::Corrupt => entry.0 += 1,
                ReplicaCheck::Missing => {
                    entry.0 += 1;
                    entry.1 += 1;
                }
                _ => {}
            }
        }
        let before = self.paused_locations()?;
        let decided = |l: &LocationId| per_loc.get(l).is_some_and(|(checked, _)| *checked > 0);
        let mut paused: BTreeSet<LocationId> = per_loc
            .iter()
            .filter(|(_, (checked, missing))| mass_loss(*missing, *checked))
            .map(|(l, _)| *l)
            .collect();
        // 整体检查重新判定它核对到了的存储位置；一份都没核对到的（离线）沿用原来的状态。
        // 只看了一小部分的核对不解除暂停。
        paused.extend(
            before
                .iter()
                .filter(|l| scope == Scope::Part || !decided(l))
                .copied(),
        );
        let bad = |f: &Found| {
            !f.quarantined && matches!(f.result, ReplicaCheck::Missing | ReplicaCheck::Corrupt)
        };
        let held: Vec<&Found> = found
            .iter()
            .filter(|f| bad(f) && paused.contains(&f.loc) && !is_confirmed(f))
            .collect();
        let now = ts(self.clock.now());
        self.meta.with(|c| {
            let tx = c.transaction()?;
            if matches!(scope, Scope::All { .. }) {
                for l in per_loc.keys().filter(|l| decided(l)) {
                    tx.execute(
                        "DELETE FROM repair_held WHERE location_id=?1 AND reason <> ?2",
                        params![l.0.as_slice(), CONFIRMED],
                    )?;
                }
                // 副本记录已经不在、或者已经被隔离的，不再算暂缓修复。
                tx.execute(
                    "DELETE FROM repair_held WHERE NOT EXISTS
                       (SELECT 1 FROM replica r WHERE r.object_id = repair_held.object_id
                          AND r.location_id = repair_held.location_id
                          AND r.quarantined_at IS NULL)",
                    [],
                )?;
            }
            // 已确认丢失的副本又通过了核对：不再是确认丢失的。
            for f in found
                .iter()
                .filter(|f| f.result == ReplicaCheck::Ok && is_confirmed(f))
            {
                tx.execute(
                    "DELETE FROM repair_held WHERE object_id=?1 AND location_id=?2",
                    params![f.object.0.as_slice(), f.loc.0.as_slice()],
                )?;
            }
            for f in &held {
                let reason = if f.result == ReplicaCheck::Missing {
                    QuarantineReason::Missing
                } else {
                    QuarantineReason::Corrupt
                };
                tx.execute(
                    "INSERT OR REPLACE INTO repair_held(object_id, location_id, reason, found_at)
                     VALUES(?1, ?2, ?3, ?4)",
                    params![
                        f.object.0.as_slice(),
                        f.loc.0.as_slice(),
                        reason.name(),
                        now
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })?;
        // 哪些副本暂缓修复变了，都重看。
        self.backlog.lock().unwrap().reset();
        out.held = held.iter().map(|f| (f.object, f.loc)).collect();
        out.paused = self.paused_locations()?.into_iter().collect();
        let paused: BTreeSet<LocationId> = out.paused.iter().copied().collect();
        // 每个 object：好副本数（含这次通过的被隔离的副本）、无法下结论的副本数。暂停了自动
        // 修复的存储位置上丢失的副本也无法下结论：多半是那里的路径或挂载不对。
        let mut tally: BTreeMap<ObjectId, (usize, usize)> = BTreeMap::new();
        for f in found {
            let entry = tally.entry(f.object).or_default();
            match f.result {
                ReplicaCheck::Ok => entry.0 += 1,
                ReplicaCheck::Missing if paused.contains(&f.loc) && !is_confirmed(f) => {
                    entry.1 += 1
                }
                ReplicaCheck::Missing | ReplicaCheck::Corrupt => {}
                _ => entry.1 += 1,
            }
        }
        out.lost = tally
            .iter()
            .filter(|(_, (good, unknown))| *good == 0 && *unknown == 0)
            .map(|(o, _)| *o)
            .collect();
        // 要判为丢失的才再问一遍：坏了的那份旁边，这个 object 别的文件是不是说不准。
        for f in found {
            if f.result == ReplicaCheck::Corrupt
                && let Ok(at) = out.lost.binary_search(&f.object)
                && let Some(key) = self.recorded_key(f.object, f.loc)?
                && let Err(e) = self.find_copy(f.object, f.loc, Some(key), (f.size, f.checksum))
            {
                out.lost.remove(at);
                out.unopened.push((f.object, e.to_string()));
            }
        }
        for f in found {
            if f.quarantined && f.result == ReplicaCheck::Ok && self.restore(f)? {
                out.restored += 1;
            }
        }
        // 每个 object 现在核对通过的那份副本在哪；找不到是 `None`。一个 object 只找一次。
        let mut good_at: HashMap<ObjectId, Option<LocationId>> = HashMap::new();
        for f in found {
            if !bad(f) || (paused.contains(&f.loc) && !is_confirmed(f)) || tally[&f.object].0 == 0 {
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
            if self.quarantine(f.object, f.loc, reason, good)? > 0 {
                out.quarantined.push((f.object, f.loc));
            }
        }
        self.flush_verified();
        out.found = found.to_vec();
        Ok(Some(out))
    }

    /// 去掉副本记录已经不在的结论。
    fn still_recorded(&self, found: Vec<Found>) -> Result<Vec<Found>, DataError> {
        self.meta.with(|c| {
            let mut stmt =
                c.prepare_cached("SELECT 1 FROM replica WHERE object_id=?1 AND location_id=?2")?;
            let mut out = Vec::with_capacity(found.len());
            for f in found {
                if stmt.exists(params![f.object.0.as_slice(), f.loc.0.as_slice()])? {
                    out.push(f);
                }
            }
            Ok(out)
        })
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
                   AND NOT EXISTS (SELECT 1 FROM reclaim_queue g
                                   WHERE g.object_id=?1 AND g.location_id=?2
                                     AND g.key_id = replica.key_id)",
                params![f.object.0.as_slice(), f.loc.0.as_slice()],
            )?)
        })?;
        if n > 0 {
            // 隔离着的时候没有重写。
            self.meta.with(|c| super::rewrite::unsettle(c, f.loc))?;
        }
        self.replicas_changed(f.object);
        Ok(n > 0)
    }

    /// `object` 除了 `bad` 上那份之外，现在核对通过的一份副本所在的存储位置，持久副本先试。
    /// 缓存副本也算：没有持久副本的 object（写缓存还没转存）有一份缓存副本通过，也能隔离坏的那份。
    fn passing_replica(
        &self,
        object: ObjectId,
        bad: LocationId,
        size: u64,
        checksum: Checksum,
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
        let n = self.meta.with(|c| {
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
        })?;
        self.replicas_changed(object);
        Ok(n)
    }
}

/// `object` 记在暂缓修复表里的副本所在的存储位置（暂缓修复的和已确认丢失的都算）：这些副本
/// 还算数，但检查发现它们有问题，不能当保底，也不能让好副本因为它们被当成多余的。
pub(super) fn held_locations(
    c: &rusqlite::Connection,
    object: ObjectId,
) -> Result<BTreeSet<LocationId>, DataError> {
    let mut stmt = c.prepare_cached("SELECT location_id FROM repair_held WHERE object_id=?1")?;
    let rows = stmt.query_map(params![object.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
    let mut out = BTreeSet::new();
    for row in rows {
        out.insert(LocationId(to16(row?)?));
    }
    Ok(out)
}

impl DataLayer {
    /// 暂停了自动修复的存储位置：上面有还记着、还算数的暂缓修复的副本。
    fn paused_locations(&self) -> Result<BTreeSet<LocationId>, DataError> {
        Ok(self
            .repair_pauses()?
            .into_iter()
            .map(|p| p.location)
            .collect())
    }

    /// 暂停了自动修复的存储位置，以及各自暂缓修复的副本数。
    pub fn repair_pauses(&self) -> Result<Vec<RepairPause>, DataError> {
        self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT h.location_id, SUM(h.reason = 'missing'), SUM(h.reason <> 'missing'),
                        MAX(h.found_at)
                 FROM repair_held h JOIN replica r
                   ON r.object_id = h.object_id AND r.location_id = h.location_id
                 WHERE r.quarantined_at IS NULL AND h.reason <> 'confirmed'
                 GROUP BY h.location_id ORDER BY h.location_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (loc, missing, corrupt, at) = row?;
                out.push(RepairPause {
                    location: LocationId(to16(loc)?),
                    missing: missing as usize,
                    corrupt: corrupt as usize,
                    found_at: at as u64,
                });
            }
            Ok(out)
        })
    }
}

/// 照常修复一个存储位置的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResumeReport {
    /// 处理了几份暂缓修复的副本。
    pub checked: usize,
    /// 其中隔离的份数。
    pub quarantined_count: usize,
    /// 重新读时又通过了核对的份数：不用修复。
    pub fine: usize,
    /// 找不到另一份当下通过的副本、没法隔离的份数：和平常的修复一样留着不动。
    pub unrepairable: usize,
    /// 重新读时接入不上的份数：仍然暂缓修复，暂停不解除。
    pub unreachable: usize,
    /// 中途被取消：没处理的仍然暂缓修复，暂停不解除。
    pub cancelled: bool,
}

impl DataLayer {
    /// 照常修复一个暂停了自动修复的存储位置：它上面暂缓修复的副本按修复的规则处理（重新读一遍，
    /// 仍有问题、并且这个 object 另有一份当下通过的副本，才隔离），处理过的不再暂缓。全部处理完
    /// （没有接入不上的）暂停就解除了。每处理一份之前调用 `progress(已处理的份数, 总数)`，
    /// 它返回假就取消，取消在两份之间生效，已经处理的不撤回。
    pub fn resume_repair_with(
        &self,
        loc: LocationId,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<ResumeReport, DataError> {
        let _one_at_a_time = self.repair_lock.lock().unwrap_or_else(|e| e.into_inner());
        let held: Vec<(ObjectId, u64, Checksum, u64)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT h.object_id, o.stored_size, o.checksum, h.found_at
                 FROM repair_held h
                 JOIN replica r ON r.object_id = h.object_id AND r.location_id = h.location_id
                 JOIN object o ON o.object_id = h.object_id
                 WHERE h.location_id = ?1 AND r.quarantined_at IS NULL AND h.reason <> ?2
                 ORDER BY h.object_id",
            )?;
            let rows = stmt.query_map(params![loc.0.as_slice(), CONFIRMED], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Checksum>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (o, size, sum, at) = row?;
                v.push((ObjectId(to16(o)?), size as u64, sum, at as u64));
            }
            Ok(v)
        })?;
        let mut out = ResumeReport::default();
        let last = self.last_check()?;
        // 上次检查发现、这次隔离了的份数：记进上次检查的结果。
        let mut repaired_from_last = 0;
        let total = held.len();
        for (done, (object, size, checksum, found_at)) in held.into_iter().enumerate() {
            if !progress(done, total) {
                out.cancelled = true;
                break;
            }
            out.checked += 1;
            let reason = match self.check_replica(object, loc, size, checksum) {
                ReplicaCheck::Ok => {
                    out.fine += 1;
                    None
                }
                ReplicaCheck::Corrupt => Some(QuarantineReason::Corrupt),
                ReplicaCheck::Missing => Some(QuarantineReason::Missing),
                _ => {
                    out.unreachable += 1;
                    continue;
                }
            };
            let mut keep = false;
            if let Some(reason) = reason {
                match self.passing_replica(object, loc, size, checksum)? {
                    Some(good) if self.quarantine(object, loc, reason, good)? > 0 => {
                        out.quarantined_count += 1;
                        if last.as_ref().is_some_and(|l| found_at <= l.at_ms) {
                            repaired_from_last += 1;
                        }
                    }
                    _ => {
                        out.unrepairable += 1;
                        keep = true;
                    }
                }
            }
            // 没能修复的记成已确认丢失：不再暂缓，之后的检查按平常的规则对它下结论。
            self.meta.with(|c| {
                if keep {
                    c.execute(
                        "UPDATE repair_held SET reason=?3 WHERE location_id=?1 AND object_id=?2",
                        params![loc.0.as_slice(), object.0.as_slice(), CONFIRMED],
                    )?;
                } else {
                    c.execute(
                        "DELETE FROM repair_held WHERE location_id=?1 AND object_id=?2",
                        params![loc.0.as_slice(), object.0.as_slice()],
                    )?;
                }
                Ok(())
            })?;
        }
        self.backlog.lock().unwrap().reset();
        self.flush_verified();
        // 上次检查的结果里“隔离了几份”跟着加上，界面按它算上次发现的还有几份没有隔离；
        // 不加的话，暂停解除之后这些副本会被说成“修复时没有隔离”。
        if let Some(mut l) = last.filter(|_| repaired_from_last > 0) {
            l.quarantined_count =
                (l.quarantined_count + repaired_from_last).min(l.corrupt + l.missing);
            self.meta.record_check(&l.encode())?;
        }
        Ok(out)
    }

    /// 用户已确认丢失的副本。
    fn confirmed_replicas(&self) -> Result<BTreeSet<(ObjectId, LocationId)>, DataError> {
        self.meta.with(|c| {
            let mut stmt =
                c.prepare("SELECT object_id, location_id FROM repair_held WHERE reason = ?1")?;
            let rows = stmt.query_map(params![CONFIRMED], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            let mut out = BTreeSet::new();
            for row in rows {
                let (o, l) = row?;
                out.insert((ObjectId(to16(o)?), LocationId(to16(l)?)));
            }
            Ok(out)
        })
    }

    /// 这个存储位置是不是暂停了自动修复。
    pub fn repair_paused_at(&self, loc: LocationId) -> Result<bool, DataError> {
        Ok(self.paused_locations()?.contains(&loc))
    }
}

impl ResumeReport {
    /// 修复改动了副本表：要调和补齐。
    pub fn changed_replicas(&self) -> bool {
        self.quarantined_count > 0
    }
}
