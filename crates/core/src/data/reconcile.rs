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

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::cache::ObjectInfo;
use super::confirm::{Confirmed, Confirming, Sure, still_sure};
use super::forecast::Fate;
use super::writes::Written;
use super::{BlobId, DataError, DataLayer, is_intact, replicas_of, to16, ts};
use crate::placement::{LocationInfo, MinCopies, Plan, plan_avoiding};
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
    /// 多余、但剩下的副本现在确认不了完好，要等存储位置上线的副本数。
    pub waiting: usize,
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
        if self.waiting > 0 {
            out += &format!(
                "；{} 份多余的副本先不移除，等能确认别的副本完好",
                self.waiting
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
    /// 一共请求过几次。
    pub(super) fn last(&self) -> u64 {
        self.last
    }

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
                report.waiting += r.waiting;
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
        self.notice_online();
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
        let began = self.clock.now();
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
        // 持久要求只看持久副本；缓存副本由有效期管理，不算数也不当多余的删。
        // 被隔离的副本不算数，它所在的存储位置上也不再放这个 object 的新副本。
        let existing = self.meta.with(|c| replicas_of(c, object))?;
        let replicas = &existing.counted;
        let policy = Rc::new(self.policy.policy_of(blob)?);
        // 放下这个 object 之后会低于保留空间的存储位置不放新副本。
        let size = stored_size as u64;
        let view = self.room_for(&self.view(), size, super::Purpose::Write);
        let p = plan_avoiding(&policy, &view, &existing.durable(), &existing.quarantined);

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
                replicas,
                Written::durable(*loc),
            ) {
                Ok(true) => report.copied += 1,
                Ok(false) => {}
                Err(_) => all_added = false,
            }
        }
        // 规划里的复制做完了还不够保底份数：往备用存储位置复制。后台还在写的先等它写完。
        if !pending {
            let settled = all_added && p.unavailable() == 0;
            match self.copy_to_fallback(object, size, checksum, &policy.min_copies, &view, settled)
            {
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
        } else if all_added && !pending {
            // 移除哪些由和预览共用的判断决定；要读存储位置才知道的条件在它之后核对。
            let min = &policy.min_copies;
            let removals = self
                .replicas_with_recent(object, began)?
                .removals(&p, min, &view);
            let info = ObjectInfo {
                blob,
                stored_size: size,
                checksum,
            };
            let mut of = Confirming::new(object, &info, policy.clone(), began);
            for (loc, fate) in removals {
                if fate == Fate::Wait {
                    report.waiting += 1;
                    continue;
                }
                match self.remove_surplus(&mut of, loc, &p, min, &view, &view)? {
                    Removal::Done(Fate::Remove) => report.removed += 1,
                    Removal::Done(Fate::Protect) => report.protected += 1,
                    Removal::Done(Fate::Keep) => {}
                    Removal::Done(Fate::Wait) => report.waiting += 1,
                    // 别处的盘被换掉了、副本有问题：视图变了、修复之后再说。
                    Removal::Stop => {
                        report.unsatisfied = true;
                        return Ok(report);
                    }
                }
            }
        }
        report.unsatisfied = !p.full();
        if !all_added {
            return Err(DataError::ObjectUnavailable(object));
        }
        Ok(report)
    }

    /// 移除（或者为保底份数留下）`loc` 上多余的那份：先确认剩下的副本完好，再删记录。`planned` 是
    /// 规划用的视图；`view` 是现在的，读副本看它。两者只在不等某个存储位置上线就删时不同。
    pub(super) fn remove_surplus(
        &self,
        of: &mut Confirming,
        loc: LocationId,
        plan: &Plan,
        min: &MinCopies,
        planned: &[LocationInfo],
        view: &[LocationInfo],
    ) -> Result<Removal, DataError> {
        // 靠别处的副本才移除这一份：先确认它们所在的存储位置现在真的还是那些存储位置。
        // 视图里的在线可能是旧的，盘刚被换掉、还没有别的调用发现时，那里其实没有副本。
        if !self.others_present(of, loc, view)? {
            return Ok(Removal::Stop);
        }
        let kept = self
            .meta
            .with(|c| Ok(replicas_of(c, of.object)?.min_copies_kept_without(min, view, loc)))?;
        // 不够保底份数的转成缓存副本留下，不是删，不用核对。
        let sure = if !kept {
            Vec::new()
        } else {
            match self.confirm_without(of, min, view, loc)? {
                Confirmed::Yes(sure) => sure,
                Confirmed::Wait { .. } => return Ok(Removal::Done(Fate::Wait)),
                Confirmed::Problem => return Ok(Removal::Stop),
            }
        };
        if !self.still_online(&sure) || !self.still_due(of, view)? {
            return Ok(Removal::Stop);
        }
        let fate = self.drop_replica(of.object, loc, plan, min, planned, &sure)?;
        Ok(Removal::Done(fate))
    }

    /// `loc` 之外有这个 object 的副本、规划用的视图（`planned`）里在线的存储位置，现在是不是都
    /// 读得到自己的身份标记。有一个不是就返回假（盘被换掉的随之离线），这一轮不移除副本，
    /// 视图变了之后再调和。
    fn others_present(
        &self,
        of: &mut Confirming,
        loc: LocationId,
        planned: &[LocationInfo],
    ) -> Result<bool, DataError> {
        let replicas = self.meta.with(|c| replicas_of(c, of.object))?.counted;
        Ok(replicas
            .iter()
            .filter(|r| r.loc != loc)
            .filter(|r| planned.iter().any(|l| l.id == r.loc && l.available()))
            .all(|r| self.relies_on(of, planned, r.loc)))
    }

    /// 保有的副本少于保底份数时往备用存储位置复制，能放几份放几份，返回放了几份（见
    /// [`super::ObjectReplicas::fallback_picks`]）。没有接入的存储位置在 `view` 里是离线的，不放。
    /// 有一份复制失败就返回错误，已经放下的照旧算数。
    fn copy_to_fallback(
        &self,
        object: ObjectId,
        stored_size: u64,
        checksum: u32,
        min: &MinCopies,
        view: &[LocationInfo],
        settled: bool,
    ) -> Result<usize, DataError> {
        let Some(selector) = self.fallback_selector() else {
            return Ok(0);
        };
        let replicas = self.meta.with(|c| replicas_of(c, object))?;
        let picks = replicas.fallback_picks(&selector, min, view, settled);
        let counted = replicas.counted;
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
        let promoted = self.meta.with(|c| {
            Ok(c.execute(
                "UPDATE replica SET expire_at=NULL, fallback=0
                 WHERE object_id=?1 AND location_id=?2 AND quarantined_at IS NULL",
                params![object.0.as_slice(), loc.0.as_slice()],
            )? > 0)
        })?;
        self.replicas_changed(object);
        Ok(promoted)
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
        let what_for = if replica.expire_at.is_some() && !replica.fallback {
            super::ReadFor::Content
        } else {
            super::ReadFor::Copy
        };
        let data = self.fetch_replica(object, stored_size, checksum, sources.to_vec(), what_for)?;
        if self.store(target).is_none() {
            return Err(DataError::NoLocation);
        }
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
        //
        // 规划之后刚移除的存储位置不登记、不写（见 [`super::takes_replicas`]）。
        let registered = self.meta.with(|c| {
            let tx = c.transaction()?;
            if !super::takes_replicas(&tx, target)? {
                return Err(DataError::RegistrationLost);
            }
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
            // 用哪把密钥这时定下来：登记着就不会销毁它。
            let key = crate::keys::write_key(&tx, target)?;
            // 原来就有登记时记下它的期限：这次复制放弃时要放回去。
            let previous: Option<i64> = tx
                .query_row(
                    "SELECT due_at FROM gc_queue
                     WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                    params![object.0.as_slice(), target.0.as_slice(), key.0.as_slice()],
                    |r| r.get(0),
                )
                .optional()?;
            let n = tx.execute(
                "INSERT INTO gc_queue(object_id, location_id, due_at, claimed, lease, key_id)
                 VALUES(?1, ?2, ?3, 0, 1, ?4)
                 ON CONFLICT(object_id, location_id, key_id)
                 DO UPDATE SET due_at=?3, lease=1 WHERE claimed=0",
                params![
                    object.0.as_slice(),
                    target.0.as_slice(),
                    due,
                    key.0.as_slice()
                ],
            )?;
            tx.commit()?;
            Ok(Some((n, previous, key)))
        })?;
        let (previous, key) = match registered {
            None => return Ok(true),
            Some((0, ..)) => return Err(DataError::RegistrationLost),
            Some((_, previous, key)) => (previous, key),
        };
        // 放弃这次复制：登记留给回收，原来就有的登记把期限放回原样。不放回的话，调和每来
        // 一次就把期限往后推一个租约，只要调和的间隔比租约短，这条登记永远到不了期：
        // 挡在这里的旧文件删不掉，复制也一直写不进去。
        let give_up = |e: DataError| -> DataError {
            if let Some(previous) = previous {
                let _ = self.meta.with(|c| {
                    c.execute(
                        "UPDATE gc_queue SET due_at=?3, lease=0
                         WHERE object_id=?1 AND location_id=?2 AND claimed=0 AND due_at=?4
                           AND key_id=?5",
                        params![
                            object.0.as_slice(),
                            target.0.as_slice(),
                            previous,
                            due,
                            key.0.as_slice()
                        ],
                    )?;
                    Ok(())
                });
            }
            e
        };
        let copies = match self.copy_at(target, key) {
            Ok(c) => c,
            Err(e) => return Err(give_up(DataError::Storage(e))),
        };
        match copies.put(object, &data) {
            Ok(()) => {}
            // 上一次复制写下了文件但没来得及提交，或者这个存储位置上留着一份损坏的旧文件。
            // 核对内容：相同就接着提交；不同就放弃，登记到期后由回收删掉，之后再复制。
            Err(crate::storage::StorageError::AlreadyExists) => {
                let same = copies
                    .get(object)
                    .map(|d| is_intact(&d, stored_size, checksum))
                    .unwrap_or(false);
                if !same {
                    return Err(give_up(DataError::Corrupt(object)));
                }
            }
            Err(e) => return Err(give_up(DataError::Storage(e))),
        }
        self.forget_verified(object, target);
        let copied = self.meta.with(|c| {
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
                "DELETE FROM gc_queue
                 WHERE object_id=?1 AND location_id=?2 AND key_id=?3 AND claimed=0",
                params![object.0.as_slice(), target.0.as_slice(), key.0.as_slice()],
            )?;
            if n == 0 || !super::takes_replicas(&tx, target)? {
                return Err(DataError::RegistrationLost);
            }
            // 这期间别处记下了一份（多半是同一个文件）：用的密钥不同的话，这次写的是多出来的文件，登记
            // 留给回收。
            let other: Option<bool> = tx
                .query_row(
                    "SELECT key_id<>?3 FROM replica WHERE object_id=?1 AND location_id=?2",
                    params![object.0.as_slice(), target.0.as_slice(), key.0.as_slice()],
                    |r| r.get(0),
                )
                .optional()?;
            if other == Some(true) {
                return Err(DataError::RegistrationLost);
            }
            tx.execute(
                "INSERT OR IGNORE INTO replica(object_id, location_id, expire_at, fallback, key_id)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![
                    object.0.as_slice(),
                    target.0.as_slice(),
                    replica.expire_at,
                    replica.fallback,
                    key.0.as_slice()
                ],
            )?;
            tx.commit()?;
            Ok(true)
        })?;
        self.replicas_changed(object);
        Ok(copied)
    }

    /// 处理 `loc` 上一份多余的持久副本：在改记录的同一个事务里按现在的副本再判断一次
    /// （见 [`super::ObjectReplicas::fate`]），返回实际做了什么。
    ///
    /// 移除：去掉记录，物理文件在宽限期后由回收删除（读者可能还在用）。去掉之后剩下的副本会少于
    /// 保底份数（或者一份都不剩）时，把它转成已到期的缓存副本：之后归淘汰管，受保底份数保护，
    /// 别处的副本补够了才淘汰。这份已经不在了、已经不是持久副本时什么也不做。
    ///
    /// `sure` 是刚才确认完好的几份：在事务里再看它们还算不算数、够不够，不够就先不移除。
    fn drop_replica(
        &self,
        object: ObjectId,
        loc: LocationId,
        plan: &Plan,
        min: &MinCopies,
        view: &[LocationInfo],
        sure: &[Sure],
    ) -> Result<Fate, DataError> {
        let now = ts(self.clock.now());
        let due = ts(self.clock.now().plus(self.options.gc_grace));
        let fate = self.with_notes(|c, notes| {
            let tx = c.transaction()?;
            let replicas = replicas_of(&tx, object)?.with_sure(sure);
            if !replicas.durable().contains(&loc) {
                return Ok(Fate::Keep);
            }
            let fate = replicas.fate(plan, min, view, loc);
            let good = still_sure(&tx, notes, object, sure)?;
            let sure_enough = replicas.kept_by(min, view, loc, |r| good.contains(&r.loc));
            let key = params![object.0.as_slice(), loc.0.as_slice()];
            match fate {
                Fate::Remove if !sure_enough => return Ok(Fate::Wait),
                Fate::Remove => {
                    let data_key = tx.query_row(
                        "DELETE FROM replica WHERE object_id=?1 AND location_id=?2 RETURNING key_id",
                        key,
                        |r| crate::keys::key_at(r, 0),
                    )?;
                    tx.execute(
                        "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed, key_id)
                         VALUES(?1, ?2, ?3, 0, ?4)",
                        params![
                            object.0.as_slice(),
                            loc.0.as_slice(),
                            due,
                            data_key.0.as_slice()
                        ],
                    )?;
                }
                Fate::Protect => {
                    tx.execute(
                        "UPDATE replica SET expire_at=?3 WHERE object_id=?1 AND location_id=?2",
                        params![object.0.as_slice(), loc.0.as_slice(), now],
                    )?;
                }
                Fate::Wait | Fate::Keep => {}
            }
            tx.commit()?;
            Ok(fate)
        })?;
        self.replicas_changed(object);
        Ok(fate)
    }
}

/// 处理一份多余的副本的结果。
pub(super) enum Removal {
    /// 做了什么，或者先不移除。
    Done(Fate),
    /// 别处的盘被换掉了，读出了有问题的副本，或者这期间策略、存储位置变了：这个 object 这一轮不再动。
    Stop,
}

#[derive(Default)]
pub(crate) struct ObjectReport {
    pub copied: usize,
    pub fallback: usize,
    pub removed: usize,
    pub protected: usize,
    pub held: usize,
    pub waiting: usize,
    pub unsatisfied: bool,
}
