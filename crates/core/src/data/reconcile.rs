//! 调和：让每个 object 的副本分布符合它所属 blob 的策略。
//!
//! 对每个 object：取策略和存储位置视图规划，向缺的存储位置复制，满足要求之后再删多余的副本。
//! 删了会让剩下的副本少于保底份数的那份不删，转成缓存副本留着：它不满足任何条目，
//! 但还是保底的一部分，由淘汰的规则保护，别处补够之后到期淘汰。
//! 复制先登记再写入、提交时再撤销登记，崩溃或放弃留下的文件由待删除表回收，
//! 与刷出的写入是同一套保护。
//!
//! 规划里的复制做完了、保有的副本仍少于保底份数时，往备用存储位置复制，能放几份放几份。
//! 排空中的存储位置上要搬走的副本这时不算：它们之后会被移除或淘汰。这次排空不用备用存储
//! 位置时它们照旧算，要别处放得下才移除。备用副本不再需要时由淘汰去掉，不另做搬回。
//!
//! 排空中的存储位置上的副本，要求都满足了才按多余的移除；要求没有满足（预期位置放不下）时
//! 留着，只有一种例外：这次排空可以用备用存储位置，而且去掉它之后保底份数靠备用副本才够，
//! 即它的角色已经由备用副本接下。

use rusqlite::{OptionalExtension, params};

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::writes::Written;
use super::{
    BlobId, DataError, DataLayer, is_intact, min_copies_held_by_fallback, min_copies_kept_without,
    to16, ts,
};
use crate::placement::{
    DesiredState, LocationInfo, MinCopies, Policy, Selector, fallback_targets, plan_avoiding,
};
use crate::storage::{LocationId, ObjectId};

/// 一次调和的统计。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// 检查了几个 object。
    pub checked: usize,
    /// 新建的副本数（包括放到备用存储位置上的）。
    pub copied: usize,
    /// 其中放到备用存储位置上的副本数。
    pub fallback: usize,
    /// 移除（交给待删除表）的多余副本数。
    pub removed: usize,
    /// 多余、但移除了剩下的副本就少于保底份数，因而转成缓存副本留下的副本数。
    pub protected: usize,
    /// 要求没有满足的 object 数（存储位置不够、离线、没有空间等）。
    pub unsatisfied: usize,
    /// 复制或检查时出错、留待下次重试的 object 数。
    pub failed: usize,
    /// 恢复保护期间（见 [`crate::recovery`]）没有移除的多余副本数。
    pub held: usize,
    /// 中途被取消：只调和了前 `checked` 个 object，其余的留给下一次。
    pub cancelled: bool,
}

impl ReconcileReport {
    /// 给用户看的、和保底份数有关的补充说明：有副本放到了备用存储位置、有多余的副本为保底份数
    /// 留下时各说几份，都没有时是空的。
    pub fn protected_note(&self) -> String {
        let mut out = String::new();
        if self.fallback > 0 {
            out += &format!("；其中 {} 份放到了备用存储位置", self.fallback);
        }
        if self.protected > 0 {
            out += &format!(
                "；{} 份多余的副本为保底份数留下，转成了缓存副本",
                self.protected
            );
        }
        if self.held > 0 {
            out += &format!("；{} 份多余的副本没有移除：恢复保护期间不移除", self.held);
        }
        out
    }
}

/// `param` 里全量调和的请求：值是一个计数，每次请求加一。
const REQUEST_KEY: &str = "reconcile_requested";

/// 记下需要一次全量调和：绑定、副本要求、文件系统级设置改了时调用，和改动在同一个事务里。
/// 记在元数据库里，别的进程（命令行改的设置）和重启之后也看得到；常驻进程的维护循环看到
/// 就尽快调和一次，开始之后没有新的请求、调和又做完了才清掉。
pub fn request_full_reconcile(c: &rusqlite::Connection) -> Result<(), DataError> {
    c.execute(
        "INSERT INTO param(key, value) VALUES(?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
        params![REQUEST_KEY],
    )?;
    Ok(())
}

/// 有没有还没做的全量调和的请求；有时返回它的计数。
pub fn full_reconcile_requested(meta: &crate::meta::Meta) -> Result<Option<String>, DataError> {
    meta.with(|c| {
        Ok(c.query_row(
            "SELECT value FROM param WHERE key=?1",
            params![REQUEST_KEY],
            |r| r.get(0),
        )
        .optional()?)
    })
}

/// 等着重新规划的 blob。每次请求给一个递增的序号：全量调和结束时只去掉它开始之前请求的，
/// 调和期间又请求的（哪怕这个 blob 开始前就在等）留着，按新的策略再调和一次。
#[derive(Default)]
pub(crate) struct Invalidated {
    last: u64,
    blobs: BTreeMap<BlobId, u64>,
}

impl Invalidated {
    fn add(&mut self, blobs: impl IntoIterator<Item = BlobId>) {
        for b in blobs {
            self.last += 1;
            self.blobs.insert(b, self.last);
        }
    }
}

impl DataLayer {
    /// 有没有还没做的全量调和的请求（见 [`request_full_reconcile`]）。读不出来时按没有算，
    /// 定期的调和照样会做。
    pub fn full_reconcile_requested(&self) -> bool {
        full_reconcile_requested(&self.meta).is_ok_and(|v| v.is_some())
    }

    /// 调和所有 object。
    pub fn reconcile(&self) -> Result<ReconcileReport, DataError> {
        self.reconcile_with(&mut |_, _| true)
    }

    /// 这些 blob 的策略变了（例如文件标签改了），需要重新规划。只记下，由常驻进程的维护循环
    /// 尽快调和它们的 object（[`DataLayer::reconcile_invalidated_with`]）。
    pub fn invalidate(&self, blobs: &[BlobId]) {
        self.invalidated.lock().unwrap().add(blobs.iter().copied());
    }

    /// 有没有等着重新规划的 blob。
    pub fn has_invalidated(&self) -> bool {
        !self.invalidated.lock().unwrap().blobs.is_empty()
    }

    /// 进程要退出、没有维护循环来调和等着重新规划的 blob 时（命令行的一次性命令），把它们
    /// 改记成全量调和的请求，下次有常驻进程时做。
    pub fn persist_invalidated(&self) -> Result<(), DataError> {
        if self.invalidated.lock().unwrap().blobs.is_empty() {
            return Ok(());
        }
        self.meta.with(|c| request_full_reconcile(c))?;
        self.invalidated.lock().unwrap().blobs.clear();
        Ok(())
    }

    /// 调和等着重新规划的 blob 的 object。进度和取消同 [`DataLayer::reconcile_with`]；
    /// 取消时没调和的 blob 放回去。
    pub fn reconcile_invalidated_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<ReconcileReport, DataError> {
        let blobs: Vec<BlobId> = std::mem::take(&mut self.invalidated.lock().unwrap().blobs)
            .into_keys()
            .collect();
        let mut objects: Vec<(BlobId, ObjectId)> = Vec::new();
        let listed = self.meta.with(|c| {
            let mut stmt = c.prepare("SELECT DISTINCT object_id FROM slice WHERE blob_id=?1")?;
            for blob in &blobs {
                let rows =
                    stmt.query_map(params![blob.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
                for row in rows {
                    objects.push((*blob, ObjectId(to16(row?)?)));
                }
            }
            Ok(())
        });
        if let Err(e) = listed {
            self.invalidate(&blobs);
            return Err(e);
        }
        let mut report = ReconcileReport::default();
        let total = objects.len();
        for (done, (_, id)) in objects.iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                let left: BTreeSet<BlobId> = objects[done..].iter().map(|(b, _)| *b).collect();
                self.invalidate(&left.into_iter().collect::<Vec<_>>());
                break;
            }
            report.checked += 1;
            self.add_object_report(&mut report, *id);
        }
        Ok(report)
    }

    fn add_object_report(&self, report: &mut ReconcileReport, id: ObjectId) {
        match self.reconcile_object(id) {
            Ok(r) => {
                report.copied += r.copied;
                report.fallback += r.fallback;
                report.removed += r.removed;
                report.protected += r.protected;
                report.held += r.held;
                report.unsatisfied += usize::from(r.unsatisfied);
            }
            Err(_) => report.failed += 1,
        }
    }

    /// 同 [`DataLayer::reconcile`]，每调和一个 object 之前调用 `progress(已调和的个数, 总数)`；
    /// 它返回假就取消。取消在两个 object 之间生效：一个 object 的复制登记、写入、提交和移除
    /// 都在它自己的那一步里做完，停下时没有做了一半的复制，剩下的 object 留给下一次调和。
    pub fn reconcile_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<ReconcileReport, DataError> {
        let requested = full_reconcile_requested(&self.meta)?;
        let started_after = self.invalidated.lock().unwrap().last;
        let ids: Vec<ObjectId> = self.meta.with(|c| {
            let mut stmt = c.prepare("SELECT object_id FROM object ORDER BY object_id")?;
            let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(ObjectId(to16(row?)?));
            }
            Ok(v)
        })?;
        let mut report = ReconcileReport::default();
        let total = ids.len();
        for (done, id) in ids.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            report.checked += 1;
            self.add_object_report(&mut report, id);
        }
        if !report.cancelled {
            // 开始时记着的请求和等着重新规划的 blob 都已经按开始之后读到的策略调和过；
            // 这期间新来的请求留着，下一次再做，包括开始前就在等、这期间又请求了一次的 blob。
            self.meta.with(|c| {
                if let Some(v) = &requested {
                    c.execute(
                        "DELETE FROM param WHERE key=?1 AND value=?2",
                        params![REQUEST_KEY, v],
                    )?;
                }
                Ok(())
            })?;
            self.invalidated
                .lock()
                .unwrap()
                .blobs
                .retain(|_, seq| *seq > started_after);
        }
        Ok(report)
    }

    pub(crate) fn reconcile_object(&self, object: ObjectId) -> Result<ObjectReport, DataError> {
        let mut report = ObjectReport::default();
        let info: Option<(Vec<u8>, i64, i64)> = self.meta.with(|c| {
            Ok(c.query_row(
                "SELECT s.blob_id, o.stored_size, o.checksum FROM object o
                 JOIN slice s ON s.object_id = o.object_id WHERE o.object_id=?1 LIMIT 1",
                params![object.0.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
        })?;
        // 没有被任何 slice 引用的 object 是垃圾，不参与放置。
        let Some((blob, stored_size, checksum)) = info else {
            return Ok(report);
        };
        let blob = BlobId(to16(blob)?);
        let checksum = checksum as u32;
        let super::ObjectReplicas {
            counted: replicas,
            quarantined,
        } = self.meta.with(|c| super::replicas_of(c, object))?;
        // 持久要求只看持久副本；缓存副本由有效期管理，不算数也不当多余的删。
        // 被隔离的副本不算数，它所在的存储位置上也不再放这个 object 的新副本。
        let existing: Vec<LocationId> = replicas
            .iter()
            .filter(|r| !r.cache)
            .map(|r| r.loc)
            .collect();
        let policy = self.policy.policy_of(blob)?;
        // 放下这个 object 之后会低于保留空间的存储位置不放新副本。
        let size = stored_size as u64;
        let view = self.room_for(&self.view(), size, super::Purpose::Write);
        let p = plan_avoiding(&policy, &view, &existing, &quarantined);

        let mut all_added = true;
        // 刷出回报之后还在后台写的那几份：不重复复制，等它写完；这期间也不删多余的副本。
        let mut pending = false;
        for loc in &p.add {
            if self.background.is_writing(object, *loc) {
                pending = true;
                continue;
            }
            // 目标存储位置上已有缓存副本：直接转成持久副本，不用再复制。
            if replicas.iter().any(|r| r.cache && r.loc == *loc) {
                if self.promote_replica(object, *loc)? {
                    report.copied += 1;
                }
                continue;
            }
            match self.copy_replica(
                object,
                stored_size as u64,
                checksum,
                &replicas,
                Written::durable(*loc),
            ) {
                Ok(true) => report.copied += 1,
                Ok(false) => {}
                Err(_) => all_added = false,
            }
        }
        // 有暂缓修复的副本（检查发现有问题、还没隔离）时不移除任何副本：规划和保底份数的
        // 核对把它当成好副本，可能留下它、删掉好的。
        let held = !self
            .meta
            .with(|c| super::repair::held_locations(c, object))?
            .is_empty();
        // 规划里的复制都做成了、没有后台还在写的、没有哪份暂时读不到：这一轮能移除副本。
        let settled = all_added && !pending && p.unavailable() == 0;
        // 多余的副本只在要求都已满足时才移除，移除前受保底份数保护。
        let removing = settled && p.satisfied();
        let all = self.room_for(&self.view.locations(), size, super::Purpose::Write);
        // 规划里的复制做完了还不够保底份数：往备用存储位置复制。后台还在写的先等它写完。
        // 不用备用存储位置的排空：那里的副本照旧算，不为搬走它们往备用存储位置复制。
        let leaving: BTreeSet<LocationId> = all
            .iter()
            .filter(|l| l.desired == DesiredState::Drained && l.drain_fallback)
            .map(|l| l.id)
            .collect();
        if !pending && let Some(selector) = self.fallback_selector() {
            match self.copy_to_fallback(
                object,
                stored_size as u64,
                checksum,
                &policy,
                &selector,
                &all,
                &leaving,
                settled,
            ) {
                Ok(n) => {
                    report.copied += n;
                    report.fallback += n;
                }
                Err(_) => all_added = false,
            }
        }
        // 恢复保护：副本表是旧的，它说多余的那份可能已经是最后一份好的。只补，不移除。
        if !p.surplus.is_empty() && self.recovery_hold()?.is_some() {
            report.held = p.surplus.len();
        } else if settled && all_added && !held {
            for loc in &p.surplus {
                // 靠别处的副本才移除这一份：先确认它们所在的存储位置现在真的还是那些存储位置。
                // 视图里的在线可能是旧的，盘刚被换掉、还没有别的调用发现时，那里其实没有副本。
                if !self.others_confirmed(object, *loc, &view)? {
                    report.unsatisfied = true;
                    return Ok(report);
                }
                let outcome = if removing {
                    self.drop_replica(object, *loc, &policy.min_copies, &all)?
                } else if leaving.contains(loc) {
                    // 要求没有满足：预期位置放不下排空中的这份。只有备用副本接下了它的角色
                    // 时才移除，否则留着，排空不完成。
                    self.drop_replaced_by_fallback(object, *loc, &policy.min_copies, &all)?
                } else {
                    continue;
                };
                match outcome {
                    Dropped::Removed => report.removed += 1,
                    Dropped::Protected => report.protected += 1,
                    Dropped::Gone | Dropped::Kept => {}
                }
            }
        }
        report.unsatisfied = !p.satisfied();
        if !all_added {
            return Err(DataError::ObjectUnavailable(object));
        }
        Ok(report)
    }

    /// `loc` 之外有这个 object 的副本、规划用的视图（`planned`）里在线的存储位置，现在是不是都
    /// 读得到自己的身份标记。有一个不是就返回假（盘被换掉的随之离线），这一轮不移除副本，
    /// 视图变了之后再调和。
    fn others_confirmed(
        &self,
        object: ObjectId,
        loc: LocationId,
        planned: &[LocationInfo],
    ) -> Result<bool, DataError> {
        let replicas = self.meta.with(|c| super::replicas_of(c, object))?.counted;
        Ok(replicas
            .iter()
            .filter(|r| r.loc != loc && planned.iter().any(|l| l.id == r.loc && l.available()))
            .all(|r| self.store(r.loc).is_some_and(|s| s.identity().is_ok())))
    }

    /// 保有的副本少于保底份数时往备用存储位置复制，能放几份放几份，返回放了几份。
    ///
    /// `leaving` 是可以用备用存储位置的、排空中的存储位置，那里的副本要搬走的不算：缓存副本
    /// 会被淘汰，持久副本在 `settled`（这一轮能移除副本）时会被移除（预期位置放不下它时，
    /// 正是因为备用副本接下了它才移除）；不能移除时它照旧算，
    /// 等能移除的那一轮再复制，免得复制出的备用副本因为它还在又被淘汰。不用备用存储位置的
    /// 排空中的存储位置上的副本照旧算：它们要别处放得下才搬走。所在存储位置离线的照旧算。
    /// 有一份复制失败就返回错误，已经放下的照旧算数。
    #[allow(clippy::too_many_arguments)]
    fn copy_to_fallback(
        &self,
        object: ObjectId,
        stored_size: u64,
        checksum: u32,
        policy: &Policy,
        selector: &Selector,
        all: &[LocationInfo],
        leaving: &BTreeSet<LocationId>,
        settled: bool,
    ) -> Result<usize, DataError> {
        let min = &policy.min_copies;
        let super::ObjectReplicas {
            counted,
            quarantined,
        } = self.meta.with(|c| super::replicas_of(c, object))?;
        let staying: Vec<_> = counted
            .iter()
            .filter(|r| !(leaving.contains(&r.loc) && (r.cache || settled)))
            .map(|r| r.loc)
            .collect();
        if min.count(all, staying.iter().copied()) >= min.required() {
            return Ok(0);
        }
        // 已经有副本的（包括要搬走的）、有被隔离的副本的、没有接入的存储位置不放。
        let mut exclude = quarantined;
        exclude.extend(counted.iter().map(|r| r.loc));
        exclude.extend(
            all.iter()
                .filter(|l| self.store(l.id).is_none())
                .map(|l| l.id),
        );
        let picks = fallback_targets(selector, min, all, &staying, &exclude, min.required());
        let now = ts(self.clock.now());
        let mut placed = 0;
        let mut failed = None;
        for loc in picks {
            match self.copy_replica(
                object,
                stored_size,
                checksum,
                &counted,
                Written::fallback(loc, now),
            ) {
                Ok(true) => placed += 1,
                Ok(false) => {}
                Err(e) => failed = Some(e),
            }
        }
        match failed {
            Some(e) if placed == 0 => Err(e),
            Some(_) | None => Ok(placed),
        }
    }

    /// 把缓存副本转成持久副本（去掉有效期；是备用副本的，标记一起去掉）。
    fn promote_replica(&self, object: ObjectId, loc: LocationId) -> Result<bool, DataError> {
        self.meta.with(|c| {
            Ok(c.execute(
                "UPDATE replica SET expire_at=NULL, fallback=0
                 WHERE object_id=?1 AND location_id=?2 AND quarantined_at IS NULL",
                params![object.0.as_slice(), loc.0.as_slice()],
            )? > 0)
        })
    }

    /// 把 object 复制成 `target` 描述的那份副本（所在存储位置、缓存副本的到期时间、
    /// 是不是备用副本）。返回 false 表示 object 已不存在，没有复制。
    pub(crate) fn copy_replica(
        &self,
        object: ObjectId,
        stored_size: u64,
        checksum: u32,
        sources: &[super::Replica],
        replica: Written,
    ) -> Result<bool, DataError> {
        let target = replica.loc;
        let data = self.fetch_replica(object, stored_size, checksum, sources.to_vec())?;
        let store = self.store(target).ok_or(DataError::NoLocation)?;
        let due = ts(self.clock.now().plus(self.options.lease));
        // 登记这次写入。这个存储位置上已有该 object 的未认领记录（上次失败的写入、或刚被移除
        // 还没回收的副本）时延长它的期限，沿用；已被回收认领的则放弃，等回收完成后再来。
        // 即使认领发生在这之后，提交时撤销登记会失败，复制随之放弃，不会留下记录对不上的副本。
        //
        // 这个存储位置上已经记着这个 object 的副本时不登记，也不用复制：调用方看副本表之后，
        // 后台的写入可能刚把它记上。给一份已经记成副本的文件留下登记，这次复制一旦失败，
        // 登记到期后回收会把副本的文件删掉。
        //
        // 记着的是被隔离的副本时同样不登记（登记到期会删掉要留给用户确认的文件），但也不能
        // 当成已经有了：这次复制放弃。调用方看副本表之后，检查可能刚把它隔离。
        let registered = self.meta.with(|c| {
            let tx = c.transaction()?;
            let recorded: Option<bool> = tx
                .query_row(
                    "SELECT quarantined_at IS NOT NULL FROM replica
                     WHERE object_id=?1 AND location_id=?2",
                    params![object.0.as_slice(), target.0.as_slice()],
                    |r| r.get(0),
                )
                .optional()?;
            match recorded {
                Some(true) => return Err(DataError::Quarantined(object)),
                Some(false) => return Ok(None),
                None => {}
            }
            // 原来就有登记时记下它的期限：这次复制放弃时要放回去。
            let previous: Option<i64> = tx
                .query_row(
                    "SELECT due_at FROM gc_queue WHERE object_id=?1 AND location_id=?2",
                    params![object.0.as_slice(), target.0.as_slice()],
                    |r| r.get(0),
                )
                .optional()?;
            let n = tx.execute(
                "INSERT INTO gc_queue(object_id, location_id, due_at, claimed, lease) VALUES(?1, ?2, ?3, 0, 1)
                 ON CONFLICT(object_id, location_id) DO UPDATE SET due_at=?3, lease=1 WHERE claimed=0",
                params![object.0.as_slice(), target.0.as_slice(), due],
            )?;
            tx.commit()?;
            Ok(Some((n, previous)))
        })?;
        let previous = match registered {
            None => return Ok(true),
            Some((0, _)) => return Err(DataError::RegistrationLost),
            Some((_, previous)) => previous,
        };
        // 放弃这次复制：登记留给回收，原来就有的登记把期限放回原样。不放回的话，调和每来
        // 一次就把期限往后推一个租约，只要调和的间隔比租约短，这条登记永远到不了期：
        // 挡在这里的旧文件删不掉，复制也一直写不进去。
        let give_up = |e: DataError| -> DataError {
            if let Some(previous) = previous {
                let _ = self.meta.with(|c| {
                    c.execute(
                        "UPDATE gc_queue SET due_at=?3, lease=0
                         WHERE object_id=?1 AND location_id=?2 AND claimed=0 AND due_at=?4",
                        params![object.0.as_slice(), target.0.as_slice(), previous, due],
                    )?;
                    Ok(())
                });
            }
            e
        };
        match store.put(object, &data) {
            Ok(()) => {}
            // 上一次复制写下了文件但没来得及提交，或者这个存储位置上留着一份损坏的旧文件。
            // 核对内容：相同就接着提交；不同就放弃，登记到期后由回收删掉，之后再复制。
            Err(crate::storage::StorageError::AlreadyExists) => {
                let same = store
                    .get(object)
                    .map(|d| is_intact(&d, stored_size, checksum))
                    .unwrap_or(false);
                if !same {
                    return Err(give_up(DataError::Corrupt(object)));
                }
            }
            Err(e) => return Err(give_up(DataError::Storage(e))),
        }
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let alive: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM object WHERE object_id=?1",
                    params![object.0.as_slice()],
                    |r| r.get(0),
                )
                .optional()?;
            if alive.is_none() {
                // object 已被整理或删除，登记留给回收。
                return Ok(false);
            }
            let n = tx.execute(
                "DELETE FROM gc_queue WHERE object_id=?1 AND location_id=?2 AND claimed=0",
                params![object.0.as_slice(), target.0.as_slice()],
            )?;
            if n == 0 {
                return Err(DataError::RegistrationLost);
            }
            tx.execute(
                "INSERT OR IGNORE INTO replica(object_id, location_id, expire_at, fallback)
                 VALUES(?1, ?2, ?3, ?4)",
                params![
                    object.0.as_slice(),
                    target.0.as_slice(),
                    replica.expire_at,
                    replica.fallback
                ],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// 去掉一份多余的持久副本的记录，物理文件在宽限期后由回收删除（读者可能还在用）。
    ///
    /// 去掉之后剩下的副本会少于保底份数（或者一份都不剩）时不去掉，把它转成已到期的缓存副本：
    /// 之后归淘汰管，受保底份数保护，别处的副本补够了才淘汰。
    fn drop_replica(
        &self,
        object: ObjectId,
        loc: LocationId,
        min: &MinCopies,
        locations: &[LocationInfo],
    ) -> Result<Dropped, DataError> {
        let now = ts(self.clock.now());
        let due = ts(self.clock.now().plus(self.options.gc_grace));
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let key = params![object.0.as_slice(), loc.0.as_slice()];
            let outcome = if !min_copies_kept_without(&tx, min, locations, object, loc)? {
                let n = tx.execute(
                    "UPDATE replica SET expire_at=?3
                     WHERE object_id=?1 AND location_id=?2 AND expire_at IS NULL
                       AND quarantined_at IS NULL",
                    params![object.0.as_slice(), loc.0.as_slice(), now],
                )?;
                if n > 0 {
                    Dropped::Protected
                } else {
                    Dropped::Gone
                }
            } else if tx.execute(
                "DELETE FROM replica
                 WHERE object_id=?1 AND location_id=?2 AND quarantined_at IS NULL",
                key,
            )? > 0
            {
                tx.execute(
                    "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, ?3, 0)",
                    params![object.0.as_slice(), loc.0.as_slice(), due],
                )?;
                Dropped::Removed
            } else {
                Dropped::Gone
            };
            tx.commit()?;
            Ok(outcome)
        })
    }
}

impl DataLayer {
    /// 排空中的存储位置 `loc` 上预期位置放不下的副本的份数和大小：这里的持久副本，它的 object
    /// 按现在的存储位置视图规划，预期位置的条目凑不满（符合条件的存储位置不够、分散不开、离线
    /// 或写满）。调和不移除它们（备用副本接下了的除外，那时它已经不在了），排空等着它们。
    ///
    /// 和调和用同一个规划、同一个视图（接入了的存储位置），按显示时算，不记下来。
    /// 被隔离的副本、没有被引用的 object 不算。
    pub fn unplaced_on(&self, loc: LocationId) -> Result<(usize, u64), DataError> {
        let candidates: Vec<(ObjectId, u64, BlobId)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT r.object_id, o.stored_size,
                        (SELECT s.blob_id FROM slice s WHERE s.object_id = r.object_id LIMIT 1)
                 FROM replica r JOIN object o ON o.object_id = r.object_id
                 WHERE r.location_id=?1 AND r.expire_at IS NULL AND r.quarantined_at IS NULL",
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
        let view = self.view();
        // 很多 object 的策略和副本分布相同：同样的规划只算一次。
        let mut policies: Vec<Policy> = Vec::new();
        let mut policy_of: HashMap<BlobId, usize> = HashMap::new();
        type Key = (usize, Vec<LocationId>, Vec<LocationId>);
        let mut plans: HashMap<Key, bool> = HashMap::new();
        let (mut count, mut bytes) = (0, 0);
        for (object, size, blob) in candidates {
            let k = match policy_of.get(&blob) {
                Some(k) => *k,
                None => {
                    let p = self.policy.policy_of(blob)?;
                    let k = match policies.iter().position(|q| *q == p) {
                        Some(i) => i,
                        None => {
                            policies.push(p);
                            policies.len() - 1
                        }
                    };
                    policy_of.insert(blob, k);
                    k
                }
            };
            let super::ObjectReplicas {
                counted,
                quarantined,
            } = self.meta.with(|c| super::replicas_of(c, object))?;
            let existing: Vec<LocationId> =
                counted.iter().filter(|r| !r.cache).map(|r| r.loc).collect();
            let key = (k, existing, quarantined.iter().copied().collect());
            let satisfied = *plans.entry(key).or_insert_with_key(|(_, existing, _)| {
                plan_avoiding(&policies[k], &view, existing, &quarantined).satisfied()
            });
            if !satisfied {
                count += 1;
                bytes += size;
            }
        }
        Ok((count, bytes))
    }

    /// 移除排空中的存储位置上的一份持久副本，前提是去掉它之后保底份数靠备用副本才够（见
    /// [`super::min_copies_held_by_fallback`]），在删记录的同一个事务里判断。不是这样时它原样
    /// 留着：预期位置放不下它、保底份数又不靠备用副本，或者备用存储位置也没接下它。
    fn drop_replaced_by_fallback(
        &self,
        object: ObjectId,
        loc: LocationId,
        min: &MinCopies,
        locations: &[LocationInfo],
    ) -> Result<Dropped, DataError> {
        let due = ts(self.clock.now().plus(self.options.gc_grace));
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let outcome = if !min_copies_held_by_fallback(&tx, min, locations, object, loc)? {
                Dropped::Kept
            } else if tx.execute(
                "DELETE FROM replica
                 WHERE object_id=?1 AND location_id=?2 AND expire_at IS NULL
                   AND quarantined_at IS NULL",
                params![object.0.as_slice(), loc.0.as_slice()],
            )? > 0
            {
                tx.execute(
                    "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, ?3, 0)",
                    params![object.0.as_slice(), loc.0.as_slice(), due],
                )?;
                Dropped::Removed
            } else {
                Dropped::Gone
            };
            tx.commit()?;
            Ok(outcome)
        })
    }
}

/// 移除一份多余副本的结果。
enum Dropped {
    Removed,
    /// 没有移除：它还是保底的一部分，转成了缓存副本。
    Protected,
    /// 这份副本的记录已经不在（或者已经不是持久副本）。
    Gone,
    /// 没有动：排空中的存储位置上预期位置放不下的那份，备用副本没有接下它的角色。
    Kept,
}

#[derive(Default)]
pub(crate) struct ObjectReport {
    pub copied: usize,
    pub fallback: usize,
    pub removed: usize,
    pub protected: usize,
    pub held: usize,
    pub unsatisfied: bool,
}
