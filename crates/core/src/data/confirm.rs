//! 删副本前的核对：还在用的 object 的一份副本被删之前，确认剩下的副本里有够保底份数的几份是完好的。
//!
//! 副本记录说有的文件可能已经没了、坏了，只数记录就删可能删掉最后一份好的。最近（确认有效期之内，
//! 见 [`crate::confirm_window`]）核对过的直接算，其余的读出来核对，够了就不再读。在线的加上最近核对过
//! 的离线的全都完好也不够时一份也不读，等离线的上线。读出有问题的，这一轮不删，记下来交给读到损坏
//! 之后的核对去隔离、修复。读的时候不占着元数据库；删记录的事务里再看一次确认过的还算不算数。
//!
//! 移除多余的副本（`reconcile`）、淘汰缓存副本（`cache`）、不等了直接删（`waits`）都用它。文件过了宽限期
//! 真的要删时，回收再看一次代替它的那份还在（[`DataLayer::still_needed`]）。
//!
//! 核对时间（`replica.verified_at`）也在这里记：只有从设备上整份读出、大小和校验和都对才记（用户的读取
//! 可能来自系统的缓存，不算），之后读出来有问题、或者这一份读不出来了就马上清空，不能还当最近核对过。
//! 通过的先记在内存里，由维护循环批量写回；判断时两边都看。

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::cache::ObjectInfo;
use super::copies::CopyError;
use super::verify::ReplicaCheck;
use super::{
    BlobId, Checksum, DataError, DataLayer, ObjectReplicas, is_intact, replicas_judged, ts,
};
use crate::clock::Timestamp;
use crate::confirm_window::Recent;
use crate::keys::KeyId;
use crate::placement::{CopyGroup, DesiredState, LocationInfo, MinCopies, Policy};
use crate::storage::{LocationId, ObjectId, StorageError};

type Key = (ObjectId, LocationId);

/// 记在内存里、还没写回的核对结果：通过的是时间；读出来有问题、当时没能马上清空的是 `None`。
#[derive(Default)]
pub(super) struct Notes {
    new: HashMap<Key, Option<Timestamp>>,
    /// 正在写进元数据库的。
    writing: HashMap<Key, Option<Timestamp>>,
}

impl Notes {
    /// 这一份记着什么：读出来通过的时间，或者读出过问题（`None`）。没有记着时，元数据库里的算数。
    fn get(&self, key: &Key) -> Option<Option<Timestamp>> {
        self.new.get(key).or_else(|| self.writing.get(key)).copied()
    }

    /// 一份副本现在有没有核对时间，还没写回的也算；读出过问题的没有。
    fn verified(
        &self,
        c: &Connection,
        object: ObjectId,
        loc: LocationId,
    ) -> Result<bool, DataError> {
        if let Some(at) = self.get(&(object, loc)) {
            return Ok(at.is_some());
        }
        Ok(c.prepare_cached(
            "SELECT 1 FROM replica
             WHERE object_id=?1 AND location_id=?2 AND verified_at IS NOT NULL",
        )?
        .exists(params![object.0.as_slice(), loc.0.as_slice()])?)
    }
}

/// 加锁顺序：`flushing`，然后 `notes`，然后元数据库。拿着元数据库时不能再拿这里的锁。
#[derive(Default)]
pub(crate) struct Verified {
    notes: Mutex<Notes>,
    /// 写回一次只做一个，先后记下的才不会倒过来写。里面是上一次写回的时间，看得出时钟往回走过。
    flushing: Mutex<Option<Timestamp>>,
}

impl Verified {
    pub(crate) fn note(&self, key: Key, at: Option<Timestamp>) {
        self.notes.lock().unwrap().new.insert(key, at);
    }
}

/// 正在处理的一个 object，几份要删的副本一起用。
pub(super) struct Confirming {
    pub object: ObjectId,
    /// 它属于哪个 blob：策略按它问。
    pub blob: BlobId,
    pub size: u64,
    pub checksum: Checksum,
    /// 开始处理它时的策略。
    pub policy: Rc<Policy>,
    /// 从什么时候开始处理：之后读过的都算确认过，确认有效期是 0 也一样，不重复读。
    pub began: Timestamp,
    /// 这个存储位置离线时，上面的副本不经核对就算数（不等了，直接删）。
    pub trust: Option<LocationId>,
    /// 处理它的时候确认过现在还在的存储位置：读得到自己的身份标记，或者刚从那里读出了好的副本。
    pub relied: BTreeSet<LocationId>,
    /// 处理它的时候读出来核对通过的。不只看核对时间：时钟往回走的时候，刚读的也不像最近核对过，
    /// 会一遍遍重读。
    read: BTreeSet<LocationId>,
}

impl Confirming {
    pub(super) fn new(
        object: ObjectId,
        info: &ObjectInfo,
        policy: Rc<Policy>,
        began: Timestamp,
    ) -> Self {
        Self {
            object,
            blob: info.blob,
            size: info.stored_size,
            checksum: info.checksum,
            policy,
            began,
            trust: None,
            relied: BTreeSet::new(),
            read: BTreeSet::new(),
        }
    }
}

/// 确认过的一份副本。
#[derive(Clone, Copy, Debug)]
pub(super) struct Sure {
    loc: LocationId,
    /// 所在的存储位置现在读不到，靠最近核对过（或者用户说了不等）算数。
    offline: bool,
    /// 用户说了不等它：不经核对就算数。
    trusted: bool,
}

pub(super) enum Confirmed {
    /// 剩下的里这几份确认完好，够保底份数。
    Yes(Vec<Sure>),
    /// 现在确认不够：要等存储位置上线，或者别的副本读不出来。`settled`：情况不变的话，再来一次也
    /// 一样；为假时是一时靠不住（读不到身份标记之类），下一轮再看。
    Wait { settled: bool },
    /// 读出了丢失或损坏的副本，这一轮不删。
    Problem,
}

fn available(view: &[LocationInfo], loc: LocationId) -> bool {
    view.iter().any(|l| l.id == loc && l.available())
}

impl DataLayer {
    /// 一个 object 的副本记录，说得出哪几份最近（`began` 之后，或者确认有效期之内）核对过，还没写回的
    /// 也算。
    pub(super) fn replicas_with_recent(
        &self,
        object: ObjectId,
        began: Timestamp,
    ) -> Result<ObjectReplicas, DataError> {
        // 拿着记下的读元数据库：写回做完才去掉记下的，两边不会都看漏。
        let notes = self.verified.notes.lock().unwrap();
        let now = self.clock.now();
        self.meta.with(|c| {
            let recent = Recent::new(c, began.0, now.0)?;
            let mut out = replicas_judged(c, object, Some(&recent))?;
            for r in &mut out.counted {
                if let Some(at) = notes.get(&(object, r.loc)) {
                    r.recent = recent.holds(at.map(ts));
                }
            }
            Ok(out)
        })
    }

    /// 拿着记下的核对结果用元数据库：删记录的事务用它，期间别处读出来的结果要等它做完才记得下，不会
    /// 正好漏在判断和删之间。
    pub(super) fn with_notes<T>(
        &self,
        f: impl FnOnce(&mut Connection, &Notes) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let notes = self.verified.notes.lock().unwrap();
        self.meta.with(|c| f(c, &notes))
    }

    /// 一份副本现在有没有核对时间，还没写回的也算；读出过问题的没有。
    fn has_verified_time(&self, object: ObjectId, loc: LocationId) -> Result<bool, DataError> {
        self.with_notes(|c, notes| notes.verified(c, object, loc))
    }

    /// 去掉 `loc` 上那份之前，确认剩下的副本里有够保底份数的几份完好。`view` 是规划用的视图。
    /// 读副本时不占着元数据库，这期间什么都可能变，删记录的事务里要用 [`still_sure`] 再看一次。
    ///
    /// 不久前为确认读过、没有读出好的内容的副本不再读，当作现在读不到（见 `unreadable` 模块）。
    pub(super) fn confirm_without(
        &self,
        of: &mut Confirming,
        min: &MinCopies,
        view: &[LocationInfo],
        loc: LocationId,
    ) -> Result<Confirmed, DataError> {
        let fallback = super::forecast::fallback_counts(view, loc);
        // 读不出来的、靠不住的。
        let mut refused: BTreeSet<LocationId> = BTreeSet::new();
        // 其中因为副本自己有问题的，和里面有没有说不定是一时读出错的。
        let mut bad: BTreeSet<LocationId> = BTreeSet::new();
        let mut passing = false;
        loop {
            let mut replicas = self.replicas_with_recent(of.object, of.began)?;
            for r in &mut replicas.counted {
                if !r.recent && of.read.contains(&r.loc) {
                    // 刚读过是好的，之后别处又读出了问题：不重读，也不算数。
                    if self.has_verified_time(of.object, r.loc)? {
                        r.recent = true;
                    } else {
                        refused.insert(r.loc);
                    }
                }
            }
            let known = self.known_unreadable(of, &replicas);
            bad.extend(known.at);
            passing |= known.passing;
            refused.extend(&bad);
            let online = |id| available(view, id) && !refused.contains(&id);
            let ready = |r: &super::Replica| r.recent && !refused.contains(&r.loc);
            let trusted = |r: &super::Replica| of.trust == Some(r.loc) && !available(view, r.loc);
            let possible = |r: &super::Replica| ready(r) || online(r.loc) || trusted(r);
            if !replicas.kept_by(min, view, loc, possible) {
                if !bad.is_empty() {
                    self.unreadable.lock().unwrap().block(of.object, of.size);
                }
                // 靠不住的都是因为副本自己丢了、坏了，已经记下来了。一时读出错的到时候就要再试，不能
                // 当作情况没变跳过。
                let settled = !passing && refused.is_subset(&bad);
                return Ok(Confirmed::Wait { settled });
            }
            // 在线的都要现在还读得到自己的身份标记，最近核对过的也一样：盘可能刚被换掉。
            let unchecked = replicas.counted.iter().find(|r| {
                r.loc != loc && ready(r) && available(view, r.loc) && !of.relied.contains(&r.loc)
            });
            if let Some(r) = unchecked {
                if !self.relies_on(of, view, r.loc) {
                    refused.insert(r.loc);
                }
                continue;
            }
            let enough = replicas.kept_by(min, view, loc, ready);
            // 还差：读一份能让计数多出一份的，先读代价小的。
            let next = if enough {
                None
            } else {
                let had: BTreeSet<CopyGroup> = replicas
                    .counted
                    .iter()
                    .filter(|r| r.loc != loc && !r.held && (fallback || !r.fallback) && ready(r))
                    .map(|r| min.group(view, r.loc))
                    .collect();
                replicas
                    .counted
                    .iter()
                    .filter(|r| r.loc != loc && !r.held && (fallback || !r.fallback) && !r.recent)
                    .filter(|r| online(r.loc) && !had.contains(&min.group(view, r.loc)))
                    .min_by_key(|r| (self.over_network(r.loc), r.loc))
                    .copied()
            };
            let Some(next) = next else {
                let sure = replicas.counted.iter().filter(|r| r.loc != loc);
                return Ok(Confirmed::Yes(
                    sure.filter(|r| ready(r) || (!enough && trusted(r)))
                        .map(|r| Sure {
                            loc: r.loc,
                            offline: !available(view, r.loc),
                            trusted: trusted(r),
                        })
                        .collect(),
                ));
            };
            let (found, its_own) = self.try_replica(of.object, next.loc, of.size, of.checksum);
            if its_own {
                bad.insert(next.loc);
                passing |= found == ReplicaCheck::Unreachable;
                self.remember_unreadable(of, next.loc, found)?;
            }
            match found {
                // 内容对得上，那里就是原来的存储位置。
                ReplicaCheck::Ok => {
                    of.relied.insert(next.loc);
                    of.read.insert(next.loc);
                }
                ReplicaCheck::Missing | ReplicaCheck::Corrupt => {
                    self.suspect_if_repairable(of, view, next.loc, &refused)?;
                    self.unreadable.lock().unwrap().block(of.object, of.size);
                    return Ok(Confirmed::Problem);
                }
                _ => {
                    refused.insert(next.loc);
                }
            }
        }
    }

    /// 回收删一个文件之前的最后一次核对：它的 object 还在用时，代替它的那份得真的在。不管它是重写、搬走
    /// 之后剩下的，还是淘汰的缓存副本，都是这一条规则。
    ///
    /// 登记它待删除的时候，代替它的那份是好的；之后那块盘可能换回了以前的拷贝，那时还没有新的那份，
    /// 而元数据库、密钥文件都看不出来；也可能坏了、被移除了。所以：
    ///
    /// - 同一个存储位置上换了密钥重写的，总是从设备上读一遍新的；
    /// - 在别的存储位置上的，在线的从那次上线之后核对过就算数，不然读一遍；离线的和撤销副本时一样，
    ///   确认有效期之内核对过才算数，用户说了不等它的也算；
    /// - 离线的都不算数、在线的又没有好的：留着，等它们上线；
    /// - 都不在、这个文件又是好的：不删它，把该有新的那份的存储位置记成“还没有查过”，整体检查会重新用上
    ///   它；
    /// - 别处一份记录也没有、这个文件又是好的：它就是最后一份，又记成副本。
    ///
    /// 这个文件自己也坏了的，没有什么可留的。说不准的（读不到、没有密钥）过一阵再看，
    /// 期间不一遍遍重读。
    pub(super) fn still_needed(
        &self,
        object: ObjectId,
        loc: LocationId,
        key: KeyId,
    ) -> Result<bool, DataError> {
        let file = params![object.0.as_slice(), loc.0.as_slice(), key.0.as_slice()];
        let (known, trusted, unread, taken) = self.meta.with(|c| {
            // 没有 slice 用它的，就是不用了。
            let known: Option<(i64, Checksum)> = c
                .prepare_cached(
                    "SELECT stored_size, checksum FROM object o WHERE object_id=?1
                       AND EXISTS (SELECT 1 FROM slice s WHERE s.object_id=o.object_id)",
                )?
                .query_row([object.0.as_slice()], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let trusted: Option<Vec<u8>> = c
                .prepare_cached(
                    "SELECT trusted FROM gc_queue
                     WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                )?
                .query_row(file, |r| r.get(0))
                .optional()?
                .flatten();
            let marked = crate::unchecked::all_in(c)?;
            let unread: BTreeSet<LocationId> = marked.iter().map(|u| u.location).collect();
            let taken = super::replicas_of(c, object)?.quarantined.contains(&loc);
            Ok((known, trusted, unread, taken))
        })?;
        let Some((size, checksum)) = known else {
            return Ok(false);
        };
        let Some(of) = self.confirming(object)? else {
            return Ok(false);
        };
        let recorded = self.replicas_with_recent(object, of.began)?;
        let mut others = recorded.counted.clone();
        // 这个文件就是记着的那份副本，回收自己会看到。
        if others.iter().any(|r| (r.loc, r.key) == (loc, key)) {
            return Ok(false);
        }
        // 好不好；说不准时没有。
        let good = |loc, key| match self.copy_at(loc, key).map_err(CopyError::from) {
            Ok(c) => match c.get_from_device(object) {
                Ok(d) => Some(is_intact(&d, size as u64, checksum)),
                Err(CopyError::Damaged | CopyError::Storage(StorageError::NotFound)) => Some(false),
                Err(CopyError::Storage(_)) => None,
            },
            Err(_) => None,
        };
        if others.is_empty() {
            // 这里还有同一个 object 被隔离的一份：一个存储位置只记得下一份，等那份处理掉。
            if taken || self.known_unreadable(&of, &recorded).at.contains(&loc) {
                return Ok(true);
            }
            return Ok(match good(loc, key) {
                Some(false) => false,
                None => {
                    self.kept_unread(&of, &[(loc, ReplicaCheck::Unreachable)])?;
                    true
                }
                Some(true) => {
                    self.unclaim(object, loc, key)?;
                    self.record_refound(object, loc, key, size as u64, checksum)?;
                    true
                }
            });
        }
        let view = self.view();
        if others.iter().any(|r| r.loc == loc) {
            others.retain(|r| r.loc == loc);
        } else {
            for r in others.iter().filter(|r| !r.held) {
                let relied = match available(&view, r.loc) {
                    true => self.verified_since_online(object, r.loc)?,
                    false => {
                        trusted.as_deref() == Some(r.loc.0.as_slice())
                            || (r.recent && !unread.contains(&r.loc))
                    }
                };
                if relied {
                    return Ok(false);
                }
            }
            // 离线的都不算数，不用去读；只有离线的，就等它们上线。
            others.retain(|r| available(&view, r.loc));
            if others.is_empty() {
                return Ok(true);
            }
        }
        // 不久前读过、没有结果的，现在再读也一样。
        let bad = self.known_unreadable(&of, &recorded).at;
        if bad.contains(&loc) || others.iter().any(|r| bad.contains(&r.loc)) {
            return Ok(true);
        }
        others.sort_by_key(|r| self.over_network(r.loc));
        let mut unread = Vec::new();
        let mut gone = Vec::new();
        for r in &others {
            match good(r.loc, r.key) {
                Some(true) => {
                    self.note_verified(object, r.loc);
                    return Ok(false);
                }
                Some(false) => gone.push(r.loc),
                None => unread.push((r.loc, ReplicaCheck::Unreachable)),
            }
        }
        match good(loc, key) {
            Some(false) => return Ok(false),
            None => {
                unread.push((loc, ReplicaCheck::Unreachable));
                self.kept_unread(&of, &unread)?;
                return Ok(true);
            }
            Some(true) => {}
        }
        unread.extend(gone.iter().map(|l| (*l, ReplicaCheck::Missing)));
        self.kept_unread(&of, &unread)?;
        self.meta.with(|c| {
            let tx = c.transaction()?;
            for l in gone {
                crate::unchecked::mark(&tx, l)?;
            }
            tx.commit()?;
            Ok(())
        })?;
        self.unclaim(object, loc, key)?;
        Ok(true)
    }

    /// 因为 `bad` 里的几份没有读出好的内容，一个等着删的文件先留着：记下来，一段时间里不再读它们，也让
    /// 用户看得到（见 `unreadable` 模块）。
    fn kept_unread(
        &self,
        of: &Confirming,
        bad: &[(LocationId, ReplicaCheck)],
    ) -> Result<(), DataError> {
        for (loc, found) in bad {
            self.remember_unreadable(of, *loc, *found)?;
        }
        self.unreadable.lock().unwrap().block(of.object, of.size);
        Ok(())
    }

    /// 要删的文件还有用：以前认领过、没有删成的，也重新算能用。用户说过不等哪个存储位置的，也不再算：
    /// 那时以为那里有一份好的。
    fn unclaim(&self, object: ObjectId, loc: LocationId, key: KeyId) -> Result<(), DataError> {
        self.meta.with(|c| {
            c.execute(
                "UPDATE gc_queue SET claimed=0, trusted=NULL
                 WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                params![object.0.as_slice(), loc.0.as_slice(), key.0.as_slice()],
            )?;
            Ok(())
        })
    }

    /// `loc` 上那份在它最近一次上线之后从设备上读出来核对过。
    fn verified_since_online(&self, object: ObjectId, loc: LocationId) -> Result<bool, DataError> {
        let since = self.unreadable.lock().unwrap().online_since(loc);
        let since = since.map_or(self.started, |t| t.max(self.started));
        let now = ts(self.clock.now());
        self.with_notes(|c, notes| {
            let at = match notes.get(&(object, loc)) {
                Some(at) => at.map(ts),
                None => c
                    .prepare_cached(
                        "SELECT verified_at FROM replica WHERE object_id=?1 AND location_id=?2",
                    )?
                    .query_row(params![object.0.as_slice(), loc.0.as_slice()], |r| r.get(0))
                    .optional()?
                    .flatten(),
            };
            Ok(at.is_some_and(|t| t > ts(since) && t <= now))
        })
    }

    /// 核对出 `bad` 上的副本有问题：另有一份读得出来的好副本时记下这个 object，由读到损坏之后的核对
    /// 隔离、修复。一份好的也没有时修复不了，不记，留给之后的检查报告。
    fn suspect_if_repairable(
        &self,
        of: &mut Confirming,
        view: &[LocationInfo],
        bad: LocationId,
        refused: &BTreeSet<LocationId>,
    ) -> Result<(), DataError> {
        let replicas = self.replicas_with_recent(of.object, of.began)?;
        let mut others: Vec<_> = replicas
            .counted
            .iter()
            .filter(|r| r.loc != bad && !r.held && available(view, r.loc))
            .filter(|r| !refused.contains(&r.loc))
            .collect();
        others.sort_by_key(|r| (!r.recent, self.over_network(r.loc)));
        for r in others {
            if !r.recent {
                let (found, its_own) = self.try_replica(of.object, r.loc, of.size, of.checksum);
                if its_own {
                    self.remember_unreadable(of, r.loc, found)?;
                }
                if found != ReplicaCheck::Ok {
                    continue;
                }
                of.read.insert(r.loc);
            }
            self.note_suspect(of.object, &[bad]);
            return Ok(());
        }
        Ok(())
    }

    /// `loc` 现在还是不是原来的存储位置；处理同一个 object 时只看一次。
    pub(super) fn relies_on(
        &self,
        of: &mut Confirming,
        view: &[LocationInfo],
        loc: LocationId,
    ) -> bool {
        let reliable =
            of.relied.contains(&loc) || view.iter().any(|l| l.id == loc && self.can_rely_on(l));
        if reliable {
            of.relied.insert(loc);
        }
        reliable
    }

    pub(super) fn over_network(&self, loc: LocationId) -> bool {
        self.store(loc).is_some_and(|s| s.network())
    }

    /// 确认之后、删记录之前：核对可能花了很久（大的 object、慢的盘），这期间策略、存储位置的期望状态、
    /// 标签、在不在线变了没有。`view` 是判断要删时的。变了的不删，下一轮按新的再判断。
    pub(super) fn still_due(
        &self,
        of: &Confirming,
        view: &[LocationInfo],
    ) -> Result<bool, DataError> {
        let now = self.view();
        let same = |a: &LocationInfo, b: &LocationInfo| {
            a.id == b.id
                && a.desired == b.desired
                && a.drain_fallback == b.drain_fallback
                && a.available() == b.available()
                && a.tags == b.tags
        };
        Ok(now.len() == view.len()
            && view.iter().all(|a| now.iter().any(|b| same(a, b)))
            && self.policy.policy_of(of.blob)? == *of.policy)
    }

    /// 确认之后、删记录之前：靠在线算数的那几份，所在的存储位置现在还在线。
    pub(super) fn still_online(&self, sure: &[Sure]) -> bool {
        #[cfg(test)]
        if let Some(hook) = self.after_confirm.lock().unwrap().as_ref() {
            hook(self);
        }
        let now = self.view();
        sure.iter().all(|s| s.offline || available(&now, s.loc))
    }

    /// 记下一份副本刚刚从设备上整份读出、通过核对；由 `flush_verified` 批量写回。可能从系统的缓存里
    /// 读到的（[`crate::storage::ObjectStore::get`]）不能记：盘上的可能已经坏了。
    pub(crate) fn note_verified(&self, object: ObjectId, loc: LocationId) {
        self.verified.note((object, loc), Some(self.clock.now()));
    }

    /// 一份副本读出来丢失、损坏，或者读不出来：之前的核对时间不再算数，马上在元数据库里清空，免得进程
    /// 这时没了，重新启动之后还当最近核对过。原来就没有核对时间的不写。写不进去时记着，判断时按没有
    /// 核对过，由 `flush_verified` 再清。
    pub(crate) fn note_failed(&self, object: ObjectId, loc: LocationId) {
        // 等正在做的写回做完：它手里可能有这一份更早的“通过”，后写会把清空的盖掉。
        let flushing = self.verified.flushing.lock();
        let _flushing = flushing.unwrap_or_else(|e| e.into_inner());
        let mut notes = self.verified.notes.lock().unwrap();
        notes.new.remove(&(object, loc));
        let cleared = self.meta.with(|c| {
            if notes.verified(c, object, loc)? {
                c.prepare_cached(
                    "UPDATE replica SET verified_at=NULL WHERE object_id=?1 AND location_id=?2",
                )?
                .execute(params![object.0.as_slice(), loc.0.as_slice()])?;
            }
            Ok(())
        });
        if cleared.is_err() {
            notes.new.insert((object, loc), None);
        }
    }

    /// 读一份副本时出了错，核对时间还算不算数。整个存储位置读不到、那里是别的盘、本进程的资源不够，
    /// 都说明不了这一份的好坏，照旧；别的（盘上那一块坏了、没有权限、超时）不下结论，但不能再算
    /// 确认过。分不清是哪一种时按后者算：最多多读一次。返回是不是后者。
    pub(super) fn note_read_error(
        &self,
        object: ObjectId,
        loc: LocationId,
        e: &StorageError,
    ) -> bool {
        let not_about_it = matches!(
            e,
            StorageError::Unavailable
                | StorageError::IdentityMismatch
                | StorageError::ProcessLimit(_)
                | StorageError::NoKey(_)
        );
        if !not_about_it {
            self.note_failed(object, loc);
        }
        !not_about_it
    }

    /// 马上要在 `loc` 上记一份新的副本：以前那份留下的核对结果先写掉，不能算在新的这份上。
    pub(super) fn forget_verified(&self, object: ObjectId, loc: LocationId) {
        let key = (object, loc);
        let known = {
            let notes = self.verified.notes.lock().unwrap();
            notes.new.contains_key(&key) || notes.writing.contains_key(&key)
        };
        if known {
            self.flush_verified();
            self.verified.notes.lock().unwrap().new.remove(&key);
        }
    }

    /// 清掉比现在还晚的核对时间：记下它时时钟快了，不知道其实是什么时候。留着的话，等时钟走到那里它就
    /// 像刚核对过。
    fn forget_future(&self, now: Timestamp) -> Result<(), DataError> {
        const FUTURE: &str = "quarantined_at IS NULL AND verified_at > ?1
                              AND location_id IN (SELECT DISTINCT location_id FROM location)";
        self.meta.with(|c| {
            // 几乎总是没有：先看一眼（走索引），没有就不写。
            if c.prepare(&format!("SELECT 1 FROM replica WHERE {FUTURE}"))?
                .exists([ts(now)])?
            {
                c.execute(
                    &format!("UPDATE replica SET verified_at=NULL WHERE {FUTURE}"),
                    [ts(now)],
                )?;
            }
            Ok(())
        })
    }

    /// 把记下的核对结果写进元数据库：通过的时间只增不减（元数据库里比现在还晚的不算，照样换掉），读
    /// 出来有问题的清空。进程里第一次写回时、发现时钟往回走过时，先清掉比现在还晚的。返回更新的行数。
    /// 没写进去的（副本已被移除等）直接丢弃：最坏只是之后多核对一次；要清空的没写成时留着下次再写。
    /// 记下之后被隔离的副本不写通过的时间：它已经不是通过核对的副本。
    pub fn flush_verified(&self) -> usize {
        let mut last = self
            .verified
            .flushing
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = self.clock.now();
        if last.is_none_or(|t| t > now) && self.forget_future(now).is_err() {
            // 下次再清。
            *last = None;
        } else {
            *last = Some(now);
        }
        let pending: Vec<(Key, Option<Timestamp>)> = {
            let mut notes = self.verified.notes.lock().unwrap();
            notes.writing = std::mem::take(&mut notes.new);
            notes.writing.iter().map(|(k, at)| (*k, *at)).collect()
        };
        if pending.is_empty() {
            return 0;
        }
        // 取走之后再看一次时间：取走之前刚记下的不会比它晚。
        let now = self.clock.now();
        let written = self.meta.with(|c| {
            let tx = c.transaction()?;
            let mut n = 0;
            {
                let mut passed = tx.prepare(
                    "UPDATE replica SET verified_at=?3
                     WHERE object_id=?1 AND location_id=?2 AND quarantined_at IS NULL
                       AND (verified_at IS NULL OR verified_at < ?3 OR verified_at > ?4)",
                )?;
                let mut failed = tx.prepare(
                    "UPDATE replica SET verified_at=NULL
                     WHERE object_id=?1 AND location_id=?2 AND verified_at IS NOT NULL",
                )?;
                for ((object, loc), at) in &pending {
                    let (object, loc) = (object.0.as_slice(), loc.0.as_slice());
                    n += match at {
                        // 记下之后时钟往回走过：不知道是什么时候，当没有核对过。
                        Some(at) if *at > now => 0,
                        Some(at) => passed.execute(params![object, loc, ts(*at), ts(now)])?,
                        None => failed.execute(params![object, loc])?,
                    };
                }
            }
            tx.commit()?;
            Ok(n)
        });
        let mut notes = self.verified.notes.lock().unwrap();
        let done = std::mem::take(&mut notes.writing);
        if written.is_err() {
            for (key, _) in done.into_iter().filter(|(_, at)| at.is_none()) {
                notes.new.entry(key).or_insert(None);
            }
        }
        written.unwrap_or(0)
    }
}

/// 在删记录的事务里：确认过的（`sure`）里现在还靠得住的在哪里，调用方按它们再数一次够不够。所在的存储
/// 位置还在用；`notes` 是记下的核对结果（见 [`DataLayer::with_notes`]），确认之后又读出了问题的，核对
/// 时间已经没有了，不算。用户说了不等的那份本来就没有核对，不看。
pub(super) fn still_sure(
    tx: &Transaction<'_>,
    notes: &Notes,
    object: ObjectId,
    sure: &[Sure],
) -> Result<BTreeSet<LocationId>, DataError> {
    let mut good = BTreeSet::new();
    for s in sure {
        if in_use(tx, s.loc, s.offline)? && (s.trusted || notes.verified(tx, object, s.loc)?) {
            good.insert(s.loc);
        }
    }
    Ok(good)
}

/// 存储位置还在用：记录还在，启用过；靠在线算数的，没有被下线。
fn in_use(tx: &Transaction<'_>, loc: LocationId, offline: bool) -> Result<bool, DataError> {
    let desired: Option<String> = tx
        .prepare_cached("SELECT desired FROM location WHERE location_id=?1")?
        .query_row([loc.0.as_slice()], |r| r.get(0))
        .optional()?;
    Ok(
        match desired.as_deref().and_then(crate::locations::parse_desired) {
            Some(DesiredState::Enabled | DesiredState::ReadOnly | DesiredState::Drained) => true,
            Some(DesiredState::Offline) => offline,
            Some(DesiredState::Pending) | None => false,
        },
    )
}

impl ObjectReplicas {
    /// 确认过的几份当最近核对过算：事务里读出来的不知道刚才核对过哪些。
    pub(super) fn with_sure(mut self, sure: &[Sure]) -> Self {
        for r in &mut self.counted {
            r.recent = sure.iter().any(|s| s.loc == r.loc);
        }
        self
    }
}
