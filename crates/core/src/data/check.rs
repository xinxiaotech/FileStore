//! 检查：逐个副本读出来核对大小和校验和，找出丢失和损坏的副本；做完之后自动修复。
//!
//! 被隔离的副本也读一遍：通过的在修复时恢复成算数的副本。读完之后怎样下结论、怎样修复
//! 见 `repair` 模块。接入不上的存储位置上的副本读不到，只计数。

use std::collections::BTreeSet;

use super::copies::CopyError;
use super::repair::{Found, Scope};
use super::undecodable::{Decoded, Undecodable};
use super::verify::ReplicaCheck;
use super::{Checksum, DataError, DataLayer, is_intact, to16, ts};
use crate::keys::KeyId;
use crate::placement::ObservedState;
use crate::storage::{LocationId, ObjectId, StorageError};
use crate::util::DAY_MS;
use rusqlite::params;

/// 检查每读这么多份副本写回一次核对时间。
const FLUSH_EVERY: usize = 16;

/// 检查一次把这么多份副本按盘上的位置排好再读。问位置不读内容，但也要访问盘：太多了，两次能取消之间
/// 隔得久；ext4 上 1024 份也只再少挪一点（量过）。
pub(crate) const BY_POSITION: usize = 256;

/// 副本表的一行：object、存储位置、大小、校验和、是不是被隔离的。
type Row = (ObjectId, LocationId, u64, Checksum, bool);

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
    /// 没有任何好副本、也没有读不到的副本的 object：数据已经丢失。
    pub lost: Vec<ObjectId>,
    /// 存下的字节完好、却解不开的 object 和原因：每份副本都一样，不是副本坏了，不隔离。
    pub undecodable: Vec<Undecodable>,
    /// 修复时隔离的副本数。
    pub quarantined_count: usize,
    /// 修复时恢复成算数的副本数：之前被隔离、这次又通过核对的。
    pub restored: usize,
    /// 在别的存储位置上找回、记成副本的（副本表里原来没有）：要判为丢失之前先找一遍。
    pub refound: Vec<(ObjectId, LocationId)>,
    /// 所在的存储位置暂停了自动修复、因而没有隔离的有问题的副本数。
    pub held: usize,
    /// 这次检查之后暂停了自动修复的存储位置（一次出现大量丢失）。
    pub paused: Vec<LocationId>,
    /// 没能核对的副本（包括被隔离的）所在的存储位置。
    pub unreachable_at: Vec<LocationId>,
    /// 找别处的副本时没能在那里找（没有接入、待启用、读出错），或者核对时整个读不到过的存储位置。
    pub unsearched: BTreeSet<LocationId>,
    /// 恢复后保护期间没有找到好副本、又有存储位置没查到的 object：可能在那里，不判为丢失。
    pub unsure: Vec<ObjectId>,
    /// 没有好副本，但有一份坏了的副本旁边还有这个 object 的别的文件说不准好不好（多半是打不开它的密钥）的
    /// object，和原因：不判为丢失。
    pub unopened: Vec<(ObjectId, String)>,
    /// 恢复后保护期间的整体检查做完之后，保护怎样了；没有保护、只查了一部分时没有。
    pub hold: Option<HoldOutcome>,
    /// 恢复后保护期间的整体检查：恢复之后已经核对通过、这次没有重读的份数，也算在 `checked` 和 `good`
    /// 里（见 [`DataLayer::check_after_recovery_with`]）。
    pub earlier: usize,
    /// 中途被取消：只核对了一部分，不下“丢失”的结论，也不修复，不改变暂停。
    pub cancelled: bool,
}

/// 恢复之后的整体检查做完时，恢复后保护（见 [`crate::recovery`]）的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HoldOutcome {
    /// 全部存储位置都查到了，保护解除。
    Released,
    /// 这些存储位置（名字）没查全，保护还在。
    Waiting(Vec<String>),
}

impl CheckReport {
    /// 有没重读的副本时，跟在核对的份数后面的说明；没有时是空的。
    pub fn earlier_note(&self) -> String {
        if self.earlier == 0 {
            return String::new();
        }
        format!(
            "（其中 {} 份在恢复元数据库之后已经核对过，没有重读）",
            self.earlier.min(self.checked)
        )
    }

    /// 检查改动了副本表（隔离、恢复或找回了副本）：要调和补齐或移除多余的副本。
    pub fn changed_replicas(&self) -> bool {
        self.quarantined_count + self.restored + self.refound.len() > 0
    }
}

/// 定期检查现在的情况，给界面说明一轮要读多少、下一轮什么时候。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeriodicDue {
    /// 在线的存储位置上已经到期的算数的副本：份数和大小（下一轮要读的数据量）。
    pub count: usize,
    pub bytes: u64,
    /// 离线的存储位置上到期的副本份数：这些等存储位置上线之后再查。
    pub offline_count: usize,
    /// 在线的存储位置上最早什么时候有副本到期（毫秒），已经有到期的就是现在；没有要定期检查
    /// 的副本（都不定期检查，或者没有副本）时是 `None`。
    pub next_at: Option<u64>,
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
    /// 这次检查发现的有问题的副本里隔离了的份数：检查时修复隔离的，加上之后继续修复隔离的
    /// （暂停期间这次检查发现、暂缓修复的那些）。
    pub quarantined_count: usize,
    pub unreachable_at: Vec<LocationId>,
}

impl LastCheck {
    pub(super) fn encode(&self) -> String {
        let at: Vec<String> = self.unreachable_at.iter().map(|l| l.to_string()).collect();
        format!(
            "{} {} {} {} {} {} {} {}",
            self.at_ms,
            self.good,
            self.corrupt,
            self.missing,
            self.unreachable,
            self.lost,
            self.quarantined_count,
            at.join(",")
        )
    }

    /// 认不出的写法当作没有记录。
    fn decode(line: &str) -> Option<LastCheck> {
        let f: Vec<&str> = line.split(' ').collect();
        if f.len() != 8 {
            return None;
        }
        let n = |i: usize| f[i].parse::<usize>().ok();
        Some(LastCheck {
            at_ms: f[0].parse().ok()?,
            good: n(1)?,
            corrupt: n(2)?,
            missing: n(3)?,
            unreachable: n(4)?,
            lost: n(5)?,
            quarantined_count: n(6)?,
            unreachable_at: f[7]
                .split(',')
                .filter(|s| !s.is_empty())
                .map(|s| crate::util::parse_hex16(s).map(LocationId))
                .collect::<Option<_>>()?,
        })
    }
}

impl DataLayer {
    /// 从存储设备上读出一份副本，核对大小和校验和；通过时记下最后核对时间，丢失、损坏、或者只是这
    /// 一份读不出来时清空它。各种检查和删副本前的核对共用。
    /// 结果只会是无误、丢失、损坏、读不到之一。
    pub(super) fn check_replica(
        &self,
        object: ObjectId,
        loc: LocationId,
        size: u64,
        checksum: Checksum,
    ) -> ReplicaCheck {
        self.try_replica(object, loc, size, checksum).0
    }

    /// 同 [`DataLayer::check_replica`]，另外说出是不是这一份的问题（丢失、损坏、只有它读不出来），而
    /// 不是整个存储位置读不到。
    pub(super) fn try_replica(
        &self,
        object: ObjectId,
        loc: LocationId,
        size: u64,
        checksum: Checksum,
    ) -> (ReplicaCheck, bool) {
        self.read_replica(object, loc, size, checksum, &mut |_| {})
    }

    /// 同 [`DataLayer::check_replica`]，通过时把读出的字节交给 `decoded`：同一次检查里第一次读到这个
    /// object 就解一遍。
    pub(super) fn check_replica_decoding(
        &self,
        object: ObjectId,
        loc: LocationId,
        size: u64,
        checksum: Checksum,
        decoded: &mut Decoded,
    ) -> ReplicaCheck {
        let mut decode = |stored| decoded.check(self, object, stored);
        self.read_replica(object, loc, size, checksum, &mut decode)
            .0
    }

    fn read_replica(
        &self,
        object: ObjectId,
        loc: LocationId,
        size: u64,
        checksum: Checksum,
        intact: &mut dyn FnMut(Vec<u8>),
    ) -> (ReplicaCheck, bool) {
        if self.store(loc).is_none() {
            return (ReplicaCheck::Unreachable, false);
        }
        let mut its_own = true;
        let result = match self.read_from_device(object, loc, size, checksum) {
            Ok(data) => {
                intact(data);
                ReplicaCheck::Ok
            }
            Err(CopyError::Damaged) => ReplicaCheck::Corrupt,
            Err(CopyError::Storage(StorageError::NotFound)) => ReplicaCheck::Missing,
            Err(CopyError::Storage(e)) => {
                its_own = self.note_read_error(object, loc, &e);
                ReplicaCheck::Unreachable
            }
        };
        match result {
            ReplicaCheck::Ok => {
                self.note_verified(object, loc);
                if self.unreadable.lock().unwrap().forget(object, loc) {
                    self.replicas_changed(object);
                }
                its_own = false;
            }
            ReplicaCheck::Corrupt | ReplicaCheck::Missing => self.note_failed(object, loc),
            _ => {}
        }
        (result, its_own)
    }

    /// 从设备上读出记录说的那一份，大小和校验和对的才返回。没有，或者坏了时，用这里别的密钥的名字找，找到
    /// 了就把记录改对。
    fn read_from_device(
        &self,
        object: ObjectId,
        loc: LocationId,
        size: u64,
        checksum: Checksum,
    ) -> Result<Vec<u8>, CopyError> {
        let db = |e: DataError| CopyError::Storage(StorageError::ProcessLimit(e.to_string()));
        let mut last = None;
        // 哪里都找不到时的结论：没有，或者记着的那份的问题。
        let mut otherwise = Err(StorageError::NotFound.into());
        // 读的时候可能正好重写完、换了密钥，旧的过了宽限期已经回收：记录变了就按新的再读。
        for _ in 0..3 {
            // 记录已经没有了的（刚移除）按不加密的找：调用方会看到记录不在，不下结论。
            let key = self.recorded_key(object, loc).map_err(db)?;
            if last.is_some() && last == Some(key) {
                break;
            }
            last = Some(key);
            otherwise = match self.read_copy(object, loc, key.unwrap_or(KeyId::PLAIN)) {
                Ok(d) if is_intact(&d, size, checksum) => return Ok(d),
                Ok(_) => Err(CopyError::Damaged),
                Err(e) => Err(e),
            };
            match &otherwise {
                // 记着的那把打不开：也许别的名字下有好的。都没有时，说不准它好不好。
                Err(
                    CopyError::Damaged
                    | CopyError::Storage(StorageError::NotFound | StorageError::NoKey(_)),
                ) => {}
                _ => return otherwise,
            }
        }
        let was = last.flatten().unwrap_or(KeyId::PLAIN);
        let damaged = matches!(otherwise, Err(CopyError::Damaged));
        let left = damaged || matches!(otherwise, Err(CopyError::Storage(StorageError::NoKey(_))));
        match self.find_copy(object, loc, Some(was), (size, checksum)) {
            Ok(Some((data, now)))
                if self.correct_key(object, loc, was, now, left).map_err(db)? =>
            {
                Ok(data)
            }
            // 记着的那份坏了就是坏了，不管别的名字下说不说得准：不能再靠它，别处有好的就修复。
            Err(e) if !damaged => Err(e.into()),
            _ => otherwise,
        }
    }

    /// 核对所有副本；做完（没有被取消）时修复，并把结果记成“上次检查”。元数据库恢复之后还没有做完过
    /// 一次整体检查时，接着做没做完的（同 [`DataLayer::check_after_recovery_with`]）；别的时候全部重读。
    pub fn check(&self) -> Result<CheckReport, DataError> {
        self.check_with(&mut |_, _| true)
    }

    /// 同 [`DataLayer::check`]，每核对一份副本之前调用 `progress(已核对的份数, 总份数)`；
    /// 它返回假就取消，取消在两份副本之间生效，已经记下的核对时间保留。
    pub fn check_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let since = self
            .recovery_hold()?
            .filter(|h| h.checked.is_none())
            .and_then(|h| h.started());
        self.check_whole(since, progress)
    }

    /// 为解除恢复后保护做的整体检查：恢复之后已经核对通过的副本不重读，只读剩下的，没有剩下的就算查完
    /// 了。数据很多、机器常关的话一次查不完，被打断的检查这样才能接着做，保护才有结束的时候。
    /// 没有恢复后保护时同平常的整体检查。
    pub fn check_after_recovery_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let hold = self.recovery_hold()?;
        // 解除保护之后，没有查过的存储位置上线了：同样只读还没有核对过的。
        let unchecked = crate::unchecked::all(&self.meta)?;
        let marks = unchecked.iter().map(|u| u.since_ms).max();
        let since = match (hold, marks) {
            (Some(h), marks) => h.started().map(|t| t.max(marks.unwrap_or(0))),
            (None, marks) => marks.filter(|t| *t > 0),
        };
        self.check_whole(since, progress)
    }

    /// 整体检查；给了 `since`（毫秒）时，那之后核对通过的副本不重读。
    fn check_whole(
        &self,
        since: Option<u64>,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let report = self.check_inner(since, progress)?;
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
                quarantined_count: report.quarantined_count,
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
        since: Option<u64>,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let started_ms = self.clock.now().0;
        // 还没有查过的存储位置：这次从头到尾读到的，之后就说得准了。
        let unchecked = crate::unchecked::all(&self.meta)?;
        let absent_before = self.absent_locations();
        // 被隔离的副本也读：文件被放回、网盘恢复一致之后，它可能又通过核对。
        let rows = self.replica_rows(None)?;
        let total = rows.len();
        let (passed, rows): (Vec<Row>, Vec<Row>) = match since {
            None => (Vec::new(), rows),
            Some(t) => {
                let passed = self.passed_since(t)?;
                // 现在读不到的不跳过：照常算读不到。
                let absent = self.absent_locations();
                rows.into_iter()
                    .partition(|r| !absent.contains(&r.1) && passed.contains(&(r.0, r.1)))
            }
        };
        let earlier = passed.len();
        let mut found: Vec<Found> = passed
            .into_iter()
            .map(|(object, loc, size, checksum, quarantined)| Found {
                object,
                loc,
                size,
                checksum,
                result: ReplicaCheck::Ok,
                its_own: false,
                quarantined,
            })
            .collect();
        // 进度从已经核对过的份数往下数。
        let mut decoded = Decoded::default();
        let cancelled = !self.read_rows(rows, &mut found, &mut decoded, earlier, total, progress);
        let mut report = self.conclude(
            found,
            decoded,
            Scope::All { started_ms },
            cancelled,
            progress,
        )?;
        report.earlier = earlier;
        if !report.cancelled {
            let absent = self.absent_locations();
            for u in &unchecked {
                let loc = &u.location;
                if absent_before.contains(loc)
                    || absent.contains(loc)
                    || report.unsearched.contains(loc)
                {
                    continue;
                }
                let whole = !report.unreachable_at.contains(loc);
                crate::unchecked::note_read(&self.meta, u, whole, started_ms)?;
            }
        }
        Ok(report)
    }

    /// `since`（毫秒）之后核对通过的副本。核对时间比现在还晚的（时钟不准）、被隔离的、之后又查出有问题而暂缓修复的不算：它们要重新读。
    fn passed_since(&self, since: u64) -> Result<BTreeSet<(ObjectId, LocationId)>, DataError> {
        self.flush_verified();
        self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT object_id, location_id FROM replica r
                 WHERE verified_at > ?1 AND verified_at <= ?2 AND quarantined_at IS NULL
                   AND NOT EXISTS (SELECT 1 FROM repair_held h
                                   WHERE h.object_id = r.object_id
                                     AND h.location_id = r.location_id)",
            )?;
            let rows = stmt.query_map([since as i64, ts(self.clock.now())], |r| {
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

    /// 一轮定期检查：只核对在线的存储位置上到期的算数的副本（最后核对时间早于那里生效的
    /// 周期，从来没核对过的也算），最久没核对的先查（按天算）；离线的存储位置这一轮跳过，不定期检查的
    /// 存储位置不查，被隔离的副本不读（它们的恢复留给整体检查）。到期的副本里有丢失或损坏的，
    /// 再读一遍那些 object 的其他算数的副本（没到期、在离线的存储位置上的也算，离线的算读不到），
    /// 丢没丢、能不能修复按它们全部下结论：否则另有好副本的 object 会被误判为丢失。核对的规则、
    /// 修复和暂停同整体检查，但只看了一部分副本：只会让存储位置暂停、不解除。被取消时不修复。不算“上次检查”，
    /// 做完（没有被取消）时记成“上一轮定期检查”。
    pub fn periodic_check_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        // 记下、还没写回的核对时间先写回：刚核对过的不必再查。
        self.flush_verified();
        let now = self.clock.now().0;
        // 最后核对在哪一天、记下的先后。
        type Turn = (Option<i64>, i64);
        let mut rows: Vec<(Turn, Row)> = Vec::new();
        for (loc, every, online) in self.periodic_plan()? {
            if !online {
                continue;
            }
            let cutoff = now as i64 - every as i64;
            self.meta.with(|c| {
                let mut stmt = c.prepare(&format!(
                    "SELECT r.object_id, o.stored_size, o.checksum, r.verified_at, r.recorded
                     FROM ({}) r JOIN object o ON o.object_id = r.object_id",
                    crate::periodic::DUE
                ))?;
                let found = stmt.query_map(params![loc.0.as_slice(), cutoff], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Checksum>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })?;
                for row in found {
                    let (o, size, sum, at, recorded) = row?;
                    let turn = (at.map(|t| t.div_euclid(DAY_MS as i64)), recorded);
                    rows.push((turn, (ObjectId(to16(o)?), loc, size as u64, sum, false)));
                }
                Ok(())
            })?;
        }
        // 最久没核对的先查，从来没核对过的最先；同一天核对的不分先后，按记下的先后读，少来回跑。
        rows.sort_unstable_by_key(|(turn, _)| *turn);
        let rows = rows.into_iter().map(|(_, r)| r).collect();
        let report = self.check_rows_widened(rows, progress)?;
        if !report.cancelled {
            self.meta.record_periodic_check(
                &LastCheck {
                    at_ms: self.clock.now().0,
                    good: report.good,
                    corrupt: report.corrupt.len(),
                    missing: report.missing.len(),
                    unreachable: report.unreachable,
                    lost: report.lost.len(),
                    quarantined_count: report.quarantined_count,
                    unreachable_at: report.unreachable_at.clone(),
                }
                .encode(),
            )?;
        }
        Ok(report)
    }

    /// 上一轮做完的定期检查的结果；没有做完过是 `None`。
    pub fn last_periodic_check(&self) -> Result<Option<LastCheck>, DataError> {
        Ok(self
            .meta
            .last_periodic_check()?
            .and_then(|line| LastCheck::decode(&line)))
    }

    /// 定期检查现在的情况：到期的副本有几份、多大，下一份什么时候到期。
    pub fn periodic_due(&self) -> Result<PeriodicDue, DataError> {
        let now = self.clock.now().0;
        let mut out = PeriodicDue::default();
        for (loc, every, online) in self.periodic_plan()? {
            let (due, bytes, oldest) = crate::periodic::due_at(&self.meta, loc, now, every)?;
            if !online {
                out.offline_count += due;
                continue;
            }
            out.count += due;
            out.bytes += bytes;
            let next = if due > 0 {
                Some(now)
            } else {
                oldest.map(|at| at.saturating_add(every))
            };
            out.next_at = match (out.next_at, next) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        Ok(out)
    }

    /// 要定期检查的存储位置：生效的周期（毫秒），现在在不在线（接入了、视图里在线）。
    fn periodic_plan(&self) -> Result<Vec<(LocationId, u64, bool)>, DataError> {
        let online: BTreeSet<LocationId> = self
            .view
            .locations()
            .into_iter()
            .filter(|l| l.observed == ObservedState::Online)
            .map(|l| l.id)
            .filter(|id| self.store(*id).is_some())
            .collect();
        Ok(crate::periodic::effective(&self.meta)?
            .into_iter()
            .filter_map(|(loc, every)| every.ms().map(|ms| (loc, ms, online.contains(&loc))))
            .collect())
    }

    /// 读取时读到损坏的副本的 object 有没有在等核对。
    pub fn has_suspects(&self) -> bool {
        !self.suspects.lock().unwrap().is_empty()
    }

    /// 读到损坏之后的核对：核对读取时读到损坏的那些 object 的每份算数的副本，按检查的规则
    /// 修复，同样受大量丢失时暂停的约束（只看了一小部分，只会让存储位置暂停、不解除）。
    /// 不算“上次检查”。被取消时不修复，这些 object 放回去等下一次。
    pub fn recheck_suspects_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let objects = std::mem::take(&mut *self.suspects.lock().unwrap());
        if objects.is_empty() {
            return Ok(CheckReport::default());
        }
        let rows: Vec<_> = match self.replica_rows(Some(&objects)) {
            Ok(rows) => rows,
            Err(e) => {
                self.suspects.lock().unwrap().extend(&objects);
                return Err(e);
            }
        }
        .into_iter()
        .filter(|r| !r.4)
        .collect();
        let report = self.check_rows(rows, Scope::Part, progress);
        if report.as_ref().map_or(true, |r| r.cancelled) {
            self.suspects.lock().unwrap().extend(&objects);
        }
        report
    }

    /// 副本表的行（`only` 给了时只要这些 object 的）：object、存储位置、大小、校验和、
    /// 是不是被隔离的。
    fn replica_rows(&self, only: Option<&BTreeSet<ObjectId>>) -> Result<Vec<Row>, DataError> {
        const SELECT: &str = "SELECT r.object_id, r.location_id, o.stored_size, o.checksum,
                                     r.quarantined_at IS NOT NULL
                              FROM replica r JOIN object o ON o.object_id = r.object_id";
        type Raw = (Vec<u8>, Vec<u8>, i64, Checksum, bool);
        let raw = |r: &rusqlite::Row| -> rusqlite::Result<Raw> {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        };
        self.meta.with(|c| {
            let mut rows: Vec<Raw> = Vec::new();
            match only {
                None => {
                    // 按记下的先后，差不多就是写到盘上的先后：id 是随机的，按它读机械硬盘的磁头来回跑。
                    let mut stmt = c.prepare(&format!("{SELECT} ORDER BY r.rowid"))?;
                    for row in stmt.query_map([], raw)? {
                        rows.push(row?);
                    }
                }
                Some(objects) => {
                    let mut stmt = c.prepare(&format!(
                        "{SELECT} WHERE r.object_id = ?1 ORDER BY r.location_id"
                    ))?;
                    for o in objects {
                        for row in stmt.query_map([o.0.as_slice()], raw)? {
                            rows.push(row?);
                        }
                    }
                }
            }
            let mut v = Vec::with_capacity(rows.len());
            for (o, l, size, sum, quarantined) in rows {
                v.push((
                    ObjectId(to16(o)?),
                    LocationId(to16(l)?),
                    size as u64,
                    sum,
                    quarantined,
                ));
            }
            Ok(v)
        })
    }

    /// 核对这些副本，没有被取消时按 `scope` 下结论并修复。
    fn check_rows(
        &self,
        rows: Vec<Row>,
        scope: Scope,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let mut found = Vec::with_capacity(rows.len());
        let total = rows.len();
        let mut decoded = Decoded::default();
        let cancelled = !self.read_rows(rows, &mut found, &mut decoded, 0, total, progress);
        self.conclude(found, decoded, scope, cancelled, progress)
    }

    /// 同 [`DataLayer::check_rows`]（只看了一部分），读完之后再读一遍有丢失或损坏的副本的
    /// object 的其他算数的副本，按这些 object 的全部副本下结论。进度的总数跟着加上补读的份数。
    fn check_rows_widened(
        &self,
        rows: Vec<Row>,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let mut found = Vec::with_capacity(rows.len());
        let mut decoded = Decoded::default();
        let first = rows.len();
        if !self.read_rows(rows, &mut found, &mut decoded, 0, first, progress) {
            return self.conclude(found, decoded, Scope::Part, true, progress);
        }
        let bad: BTreeSet<ObjectId> = found
            .iter()
            .filter(|f| matches!(f.result, ReplicaCheck::Missing | ReplicaCheck::Corrupt))
            .map(|f| f.object)
            .collect();
        if !bad.is_empty() {
            let read: BTreeSet<(ObjectId, LocationId)> =
                found.iter().map(|f| (f.object, f.loc)).collect();
            let more: Vec<Row> = self
                .replica_rows(Some(&bad))?
                .into_iter()
                .filter(|r| !r.4 && !read.contains(&(r.0, r.1)))
                .collect();
            let total = first + more.len();
            if !self.read_rows(more, &mut found, &mut decoded, first, total, progress) {
                return self.conclude(found, decoded, Scope::Part, true, progress);
            }
        }
        self.conclude(found, decoded, Scope::Part, false, progress)
    }

    /// 读出这些副本，结论记进 `found`；每读一份之前调用 `progress(done + 已读, total)`。
    /// 返回假表示被取消了。大致按 `rows` 的先后，每 [`BY_POSITION`] 份之内按盘上的先后。每读 [`FLUSH_EVERY`] 份写回一次核对时间：读到一半进程没了，下次不用全部重来。
    fn read_rows(
        &self,
        mut rows: Vec<Row>,
        found: &mut Vec<Found>,
        decoded: &mut Decoded,
        done: usize,
        total: usize,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> bool {
        for i in 0..rows.len() {
            if i % BY_POSITION == 0 {
                let end = rows.len().min(i + BY_POSITION);
                // 说不出位置的排在最后，仍按原来的先后。
                rows[i..end].sort_by_cached_key(|&(object, loc, ..)| {
                    (loc, self.position_of(object, loc).unwrap_or(u64::MAX))
                });
            }
            let (object, loc, size, checksum, quarantined) = rows[i];
            if i > 0 && i % FLUSH_EVERY == 0 {
                self.flush_verified();
            }
            if !progress(done + i, total) {
                return false;
            }
            let mut decode = |stored| decoded.check(self, object, stored);
            let (result, its_own) = self.read_replica(object, loc, size, checksum, &mut decode);
            found.push(Found {
                object,
                loc,
                size,
                checksum,
                result,
                its_own,
                quarantined,
            });
        }
        true
    }

    /// 核对完（或被取消）之后：没有被取消时，要判为丢失的先在别的存储位置上找一遍（进度的总数
    /// 跟着加上要找的个数，也能取消），再按 `scope` 下结论并修复，给出报告。
    fn conclude(
        &self,
        mut found: Vec<Found>,
        decoded: Decoded,
        scope: Scope,
        cancelled: bool,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CheckReport, DataError> {
        let mut report = CheckReport {
            cancelled,
            undecodable: decoded.bad,
            ..Default::default()
        };
        let mut moved = BTreeSet::new();
        let mut unsearched = BTreeSet::new();
        if !cancelled {
            let read = found.len();
            let refound =
                self.find_elsewhere(&mut found, &mut |i, n| progress(read + i, read + n))?;
            moved = refound.objects();
            report.cancelled = refound.cancelled;
            unsearched = refound.unsearched;
            report.unsearched = unsearched.clone();
            report.refound = refound.copies;
        }
        self.flush_verified();
        if report.cancelled {
            count(&mut report, &found);
            return Ok(report);
        }
        // 检查期间被删掉的副本（文件被删除并回收、淘汰、排空、整理）不算：下结论的只是现在
        // 还记着的。
        let Some(settled) = self.settle(found, scope, &moved, &|| false)? else {
            unreachable!("没有取消的办法");
        };
        count(&mut report, &settled.found);
        report.lost = settled.lost;
        report.unopened = settled.unopened;
        report.quarantined_count = settled.quarantined.len();
        report.restored = settled.restored;
        report.held = settled.held.len();
        report.paused = settled.paused;
        if self.recovery_hold()?.is_some() {
            // 副本表是旧的：没接入的、读不出来的存储位置上有什么不知道。
            let mut missing = self.absent_locations();
            missing.extend(unsearched);
            missing.extend(&report.unreachable_at);
            if !missing.is_empty() {
                report.unsure = std::mem::take(&mut report.lost);
            }
            if let Scope::All { started_ms } = scope {
                report.hold = Some(self.end_hold(started_ms, missing)?);
            }
        }
        Ok(report)
    }

    /// 恢复之后的整体检查（`started_ms` 开始的）做完了，`missing` 是没查全的存储位置。
    fn end_hold(
        &self,
        started_ms: u64,
        missing: BTreeSet<LocationId>,
    ) -> Result<HoldOutcome, DataError> {
        let names: Vec<String> = self
            .view
            .locations()
            .into_iter()
            .filter(|l| missing.contains(&l.id))
            .map(|l| l.name)
            .collect();
        let done = missing.is_empty();
        crate::recovery::note_checked(
            &self.meta,
            started_ms,
            self.clock.now().0,
            missing.into_iter().collect(),
        )?;
        Ok(if done {
            HoldOutcome::Released
        } else {
            HoldOutcome::Waiting(names)
        })
    }
}

/// 按核对的结论给各类副本计数。只算算数的副本：被隔离的本来就是有问题的。没能核对的在哪些存储位置上，被
/// 隔离的也算：不知道它们是什么。
fn count(report: &mut CheckReport, found: &[Found]) {
    let mut unreachable_at: BTreeSet<LocationId> = BTreeSet::new();
    for f in found {
        let judged = matches!(
            f.result,
            ReplicaCheck::Ok | ReplicaCheck::Corrupt | ReplicaCheck::Missing
        );
        if !judged {
            unreachable_at.insert(f.loc);
            // 那时整个存储位置读不到（哪怕之后又回来了）：没有真的查过它。
            if !f.its_own {
                report.unsearched.insert(f.loc);
            }
        }
    }
    for f in found.iter().filter(|f| !f.quarantined) {
        match f.result {
            ReplicaCheck::Ok => {
                report.checked += 1;
                report.good += 1;
            }
            ReplicaCheck::Corrupt => {
                report.checked += 1;
                report.corrupt.push((f.object, f.loc));
            }
            ReplicaCheck::Missing => {
                report.checked += 1;
                report.missing.push((f.object, f.loc));
            }
            // 没有接入，或暂时读不出来（离线、超时等）：不下结论。
            _ => report.unreachable += 1,
        }
    }
    report.unreachable_at = unreachable_at.into_iter().collect();
}
