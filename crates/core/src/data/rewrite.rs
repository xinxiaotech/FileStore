//! 重写副本：启用、停用加密或换了数据密钥之后，把一个存储位置上已有的副本一份份换成现在的方式。
//!
//! 只看副本记录用的密钥和存储位置现在写入用的一不一样，不另外记进度：中断了接着做，中途又换一次也
//! 一样。一份的步骤（每一步之后停下都不丢数据）：
//!
//! 1. 从设备上读出旧的，核对；不好的不动，交给检查。没有打开它的主密钥的，读别处的好副本。
//! 2. 登记新的那个文件待删除，写下它，从设备上读回来核对。旧的还在、还算数。
//! 3. 在一个事务里撤销登记、把记录改到新的上、登记旧的待删除（过宽限期才删，正在读的人不受影响）。

use rusqlite::{OptionalExtension, params};

use super::copies::CopyError;
use super::{Checksum, DataError, DataLayer, Purpose, ReadFor, is_intact, to16, ts};
use crate::keys::{KeyId, key_at};
use crate::placement::DesiredState;
use crate::storage::{LocationId, ObjectId, StorageError};

/// 重写副本做了什么。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewriteReport {
    /// 重写好的份数和字节数（内容的大小）。
    pub rewritten: usize,
    pub bytes: u64,
    /// 旧的读出来有问题、没有重写的：留给检查和修复。
    pub damaged: usize,
    /// 没有打开它的主密钥、别处也没有好的，没有动。
    pub no_key: usize,
    /// 没有做成的（写不进去、读回来不对、期间变了），之后再试；第一个的原因。
    pub failed: usize,
    pub first_error: Option<String>,
    /// 这次没有做、还有要重写的存储位置（名字）和原因。
    pub waiting: Vec<(String, String)>,
    pub cancelled: bool,
}

impl RewriteReport {
    pub fn message(&self) -> String {
        let mut out = format!(
            "重写副本：重写了 {} 份（{}）",
            self.rewritten,
            crate::reserve::size_text(self.bytes)
        );
        if self.damaged > 0 {
            out += &format!(
                "，{} 份原来的坏了，没有动：别处有好副本的，检查之后会修好；没有的，内容已经丢了，删掉它所在的文件才不再等",
                self.damaged
            );
        }
        if self.no_key > 0 {
            out += &format!(
                "，{} 份没有打开它的主密钥，别处也没有好的，没有动：找到那把主密钥的备份、导入之后再重写",
                self.no_key
            );
        }
        if let Some(e) = &self.first_error {
            out += &format!("，{} 份没做成，之后再试（{e}）", self.failed);
        }
        for (name, why) in &self.waiting {
            out += &format!("；{name} 上的还没有做完：{why}");
        }
        out
    }
}

/// 一份没有重写。
enum Skip {
    /// 旧的有问题。
    Damaged,
    NoKey,
    /// 期间移除了、整理掉了、又换了：不用做了。
    Gone,
    /// 整个存储位置现在做不了，原因。
    Location(String),
    Failed(String),
}

impl From<DataError> for Skip {
    fn from(e: DataError) -> Self {
        Skip::Failed(e.to_string())
    }
}

impl DataLayer {
    /// 有没有要重写、现在也能重写的副本：常驻进程的维护循环问。
    pub fn wants_rewrite(&self) -> bool {
        if !matches!(self.recovery_hold(), Ok(None)) {
            return false;
        }
        self.view()
            .iter()
            .filter(|l| l.writable())
            .filter(|l| {
                matches!(
                    self.meta.with(|c| crate::unchecked::unread(c, l.id)),
                    Ok(false)
                )
            })
            .any(|l| self.has_stale_copies(l.id).unwrap_or(false))
    }

    /// 这个存储位置上有没有和现在写入的方式不一样的算数的副本。
    fn has_stale_copies(&self, loc: LocationId) -> Result<bool, DataError> {
        self.meta.with(|c| {
            // 从来没有加密过的（绝大多数）不用看副本表。
            if !ever_encrypted(c, loc)? {
                return Ok(false);
            }
            if settled(c, loc)? {
                return Ok(false);
            }
            let key = crate::keys::write_key(c, loc)?;
            let stale: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM replica WHERE location_id=?1 AND key_id<>?2
                                  AND quarantined_at IS NULL)",
                params![loc.0.as_slice(), key.0.as_slice()],
                |r| r.get(0),
            )?;
            if !stale {
                // 换之前登记、还没有提交的写入，写成之后还是旧的方式：它们结束之前不能记成换完了。
                c.execute(
                    "UPDATE location SET settled_key=key_id, key_file_stale=1
                     WHERE location_id=?1 AND key_id=?2
                       AND NOT EXISTS (SELECT 1 FROM reclaim_queue
                                       WHERE location_id=?1 AND key_id<>?2 AND lease=1)",
                    params![loc.0.as_slice(), key.0.as_slice()],
                )?;
            }
            Ok(stale)
        })
    }

    /// 各存储位置现在写入用的密钥：换了没有，靠它看。
    pub(crate) fn write_keys(&self) -> Vec<(LocationId, KeyId)> {
        let keys = self.meta.with(|c| {
            let mut st = c.prepare_cached("SELECT location_id, key_id FROM location ORDER BY 1")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, key_at(r, 1)?)))?;
            let mut out = Vec::new();
            for r in rows {
                let (loc, key) = r?;
                out.push((LocationId(to16(loc)?), key));
            }
            Ok(out)
        });
        keys.unwrap_or_default()
    }

    /// 把各存储位置上还是旧方式的副本重写一遍；放不下、不能写的存储位置先跳过，说明原因。每重写一份
    /// 之前调用 `progress(做过的份数, 总份数)`，返回假时停下。
    pub fn rewrite_copies_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<RewriteReport, DataError> {
        if self.recovery_hold()?.is_some() {
            return Err(DataError::NotNow(format!(
                "没有重写副本：{}",
                crate::recovery::HELD
            )));
        }
        let mut report = RewriteReport::default();
        let mut work: Vec<(LocationId, String, Vec<ObjectId>)> = Vec::new();
        for l in self.view() {
            if !self.has_stale_copies(l.id)? {
                continue;
            }
            let why = match l.desired {
                DesiredState::Enabled if !l.available() => Some("离线"),
                DesiredState::Enabled => None,
                desired => Some(desired.label()),
            };
            let unread = self.meta.with(|c| crate::unchecked::unread(c, l.id))?;
            let why = why.or(unread.then_some("还没有查过它上面实际有什么，查过之后再重写"));
            if let Some(why) = why {
                report.waiting.push((l.name, why.into()));
                continue;
            }
            let objects = self.meta.with(|c| {
                let key = crate::keys::write_key(c, l.id)?;
                let mut st = c.prepare(
                    "SELECT object_id FROM replica WHERE location_id=?1 AND key_id<>?2
                       AND quarantined_at IS NULL ORDER BY rowid",
                )?;
                let rows = st.query_map(params![l.id.0.as_slice(), key.0.as_slice()], |r| {
                    r.get::<_, Vec<u8>>(0)
                })?;
                let mut v = Vec::new();
                for r in rows {
                    v.push(ObjectId(to16(r?)?));
                }
                Ok(v)
            })?;
            work.push((l.id, l.name, objects));
        }
        let total: usize = work.iter().map(|w| w.2.len()).sum();
        let touched: Vec<LocationId> = work.iter().map(|w| w.0).collect();
        let mut done = 0;
        'all: for (loc, name, objects) in work {
            let count = objects.len();
            for (i, object) in objects.into_iter().enumerate() {
                if !progress(done + i, total) {
                    report.cancelled = true;
                    break 'all;
                }
                match self.rewrite_copy(object, loc) {
                    Ok(bytes) => {
                        report.rewritten += 1;
                        report.bytes += bytes;
                    }
                    Err(Skip::Gone) => {}
                    Err(Skip::Damaged) => report.damaged += 1,
                    Err(Skip::NoKey) => report.no_key += 1,
                    Err(Skip::Failed(e)) => {
                        report.failed += 1;
                        report.first_error.get_or_insert(e);
                    }
                    Err(Skip::Location(why)) => {
                        report.waiting.push((name, why));
                        break;
                    }
                }
            }
            done += count;
        }
        if !report.cancelled {
            progress(total, total);
        }
        // 换完了的记下来。
        for loc in touched {
            self.has_stale_copies(loc)?;
        }
        Ok(report)
    }

    /// 重写一份，返回内容的大小。
    fn rewrite_copy(&self, object: ObjectId, loc: LocationId) -> Result<u64, Skip> {
        // 旧的用哪把密钥、内容该是什么样。
        let found: Option<(KeyId, i64, Checksum)> = self.meta.with(|c| {
            Ok(c.query_row(
                "SELECT r.key_id, o.stored_size, o.checksum
                 FROM replica r JOIN object o ON o.object_id = r.object_id
                 WHERE r.object_id=?1 AND r.location_id=?2 AND r.quarantined_at IS NULL",
                params![object.0.as_slice(), loc.0.as_slice()],
                |r| Ok((key_at(r, 0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
        })?;
        let (old, size, checksum) = found.ok_or(Skip::Gone)?;
        let size = size as u64;
        // 新旧两份同时在，放不下就等。
        let view = self.room_for(&self.view(), size, Purpose::Write);
        match view.iter().find(|l| l.id == loc) {
            Some(l) if l.writable() => {}
            Some(l) if l.available() && l.desired == DesiredState::Enabled => {
                return Err(self.no_room_to_rewrite(
                    loc,
                    size,
                    "放下新的一份之后会低于保留空间，等旧的回收、腾出空间再接着做",
                ));
            }
            _ => return Err(Skip::Location("现在不能写".into())),
        }
        let unusable = |e: StorageError| match e {
            StorageError::Transient(_)
            | StorageError::NeedsAttention(_)
            | StorageError::Busy(_) => Skip::Failed(e.to_string()),
            e => Skip::Location(e.to_string()),
        };
        let read = match self.copy_at(loc, old) {
            Ok(c) => c.get_from_device(object),
            // 这一份打不开，用别处的好的。
            Err(StorageError::NoKey(_)) => {
                let mut others = self.meta.with(|c| super::replica_locations(c, object))?;
                others.retain(|r| r.loc != loc);
                self.fetch_replica(object, size, checksum, others, ReadFor::Copy)
                    .map(Ok)
                    .map_err(|_| Skip::NoKey)?
            }
            Err(e) => return Err(unusable(e)),
        };
        let data = match read {
            Ok(d) if is_intact(&d, size, checksum) => d,
            Ok(_) | Err(CopyError::Damaged | CopyError::Storage(StorageError::NotFound)) => {
                self.note_failed(object, loc);
                self.note_suspect(object, &[loc]);
                return Err(Skip::Damaged);
            }
            Err(CopyError::Storage(e)) => {
                self.note_read_error(object, loc, &e);
                return Err(unusable(e));
            }
        };
        // 登记，同时定下新的用哪把密钥。这个名字登记着待删除的（刚停用又启用时
        // 可能有）沿用；回收正在删的，下次再来。
        let due = ts(self.clock.now().plus(self.options.lease));
        let new = self.meta.with(|c| {
            let tx = c.transaction()?;
            if !super::takes_replicas(&tx, loc)? {
                return Ok(None);
            }
            let new = crate::keys::write_key(&tx, loc)?;
            if new == old {
                return Ok(None);
            }
            let n = tx.execute(
                "INSERT INTO reclaim_queue(object_id, location_id, due_at, claimed, lease, key_id, file_size)
                 VALUES(?1, ?2, ?3, 0, 1, ?4, ?5)
                 ON CONFLICT(object_id, location_id, key_id)
                 DO UPDATE SET due_at=?3, lease=1 WHERE claimed=0",
                params![object.0.as_slice(), loc.0.as_slice(), due, new.0.as_slice(), super::file_size(&tx, object, new)?],
            )?;
            tx.commit()?;
            Ok(Some((new, n > 0)))
        })?;
        let new = match new {
            None => return Err(Skip::Gone),
            Some((_, false)) => return Err(Skip::Failed("同名的旧文件正在回收".into())),
            Some((new, true)) => new,
        };
        // 没有做成：新的那个文件（如果写下了）马上到期，交给回收。
        let give_up = |why: Skip| {
            let now = ts(self.clock.now());
            let _ = self.meta.with(|c| {
                Ok(c.execute(
                    "UPDATE reclaim_queue SET due_at=?4, lease=0
                     WHERE object_id=?1 AND location_id=?2 AND key_id=?3 AND claimed=0",
                    params![object.0.as_slice(), loc.0.as_slice(), new.0.as_slice(), now],
                )?)
            });
            why
        };
        #[cfg(test)]
        self.rewrite_step(1);
        let copies = self.copy_at(loc, new).map_err(|e| give_up(unusable(e)))?;
        match copies.put(object, &data) {
            // 上次写下了、没来得及改记录：下面读回来核对，对了就用它。
            Ok(()) | Err(StorageError::AlreadyExists) => {}
            Err(StorageError::NoSpace) => {
                return Err(give_up(self.no_room_to_rewrite(loc, size, "没有空间")));
            }
            Err(e) => return Err(give_up(unusable(e))),
        }
        drop(data);
        #[cfg(test)]
        self.rewrite_step(2);
        match copies.get_from_device(object) {
            Ok(d) if is_intact(&d, size, checksum) => {}
            Ok(_) | Err(CopyError::Damaged) => {
                return Err(give_up(Skip::Failed("新写的读回来不对".into())));
            }
            Err(CopyError::Storage(e)) => {
                return Err(give_up(Skip::Failed(format!("新写的读不回来：{e}"))));
            }
        }
        #[cfg(test)]
        self.rewrite_step(3);
        self.forget_verified(object, loc);
        let grace = ts(self.clock.now().plus(self.options.reclaim_grace));
        let switched = self.meta.with(|c| {
            let tx = c.transaction()?;
            let file = params![object.0.as_slice(), loc.0.as_slice(), new.0.as_slice()];
            let registered = tx.execute(
                "DELETE FROM reclaim_queue
                 WHERE object_id=?1 AND location_id=?2 AND key_id=?3 AND claimed=0",
                file,
            )?;
            let n = tx.execute(
                "UPDATE replica SET key_id=?3
                 WHERE object_id=?1 AND location_id=?2 AND key_id=?4 AND quarantined_at IS NULL",
                params![
                    object.0.as_slice(),
                    loc.0.as_slice(),
                    new.0.as_slice(),
                    old.0.as_slice()
                ],
            )?;
            if registered == 0 || n == 0 {
                return Ok(false);
            }
            super::queue_delete(&tx, object, loc, old, grace, None)?;
            tx.commit()?;
            Ok(true)
        });
        match switched {
            Ok(true) => {
                self.note_verified(object, loc);
                #[cfg(test)]
                self.rewrite_step(4);
                Ok(size)
            }
            // 期间移除了、隔离了，或者登记过了租约被回收：记录没有动，新的文件交给回收。
            Ok(false) => Err(give_up(Skip::Gone)),
            Err(e) => Err(give_up(e.into())),
        }
    }

    /// 没有空间重写了：要合并才腾得出来的，尽快合并，并说明。
    fn no_room_to_rewrite(&self, loc: LocationId, size: u64, why: &str) -> Skip {
        let more = self.short_so_merge(loc, size);
        Skip::Location(more.map_or_else(|| why.into(), |m| format!("{why}；{m}")))
    }

    /// 测试挂钩：重写一份的各步之后调用。
    #[cfg(test)]
    fn rewrite_step(&self, step: u8) {
        if let Some(f) = &*self.after_rewrite_step.lock().unwrap() {
            f(self, step);
        }
    }

    /// 一个 object 压缩之后最多多大：加密的副本要在这上面加上 [`crate::keys::COPY_OVERHEAD`]。
    pub(crate) fn largest_object(&self) -> u64 {
        self.options.max_object_size
    }
}

fn ever_encrypted(c: &rusqlite::Connection, loc: LocationId) -> Result<bool, DataError> {
    Ok(c.query_row(
        "SELECT EXISTS (SELECT 1 FROM data_key WHERE location_id=?1)",
        [loc.0.as_slice()],
        |r| r.get(0),
    )?)
}

/// 这里的副本都已经是现在的方式（看过一遍，记在 `settled_key` 里）：副本很多时不用每次都数。
pub(crate) fn settled(c: &rusqlite::Connection, loc: LocationId) -> Result<bool, DataError> {
    Ok(c.query_row(
        "SELECT COALESCE((SELECT settled_key = key_id FROM location WHERE location_id=?1), 0)",
        [loc.0.as_slice()],
        |r| r.get(0),
    )?)
}

/// 记下了一份可能不是现在的方式的副本：要重新看过。
pub(super) fn unsettle(c: &rusqlite::Connection, loc: LocationId) -> Result<(), DataError> {
    c.execute(
        "UPDATE location SET settled_key=NULL WHERE location_id=?1 AND settled_key IS NOT NULL",
        [loc.0.as_slice()],
    )?;
    Ok(())
}

/// 一个存储位置上还没有换成现在的方式的算数的副本：份数、字节数。主密钥是 `but` 里的、打不开的不算。
pub(crate) fn stale_copies(
    c: &rusqlite::Connection,
    loc: LocationId,
    but: &[KeyId],
) -> Result<(u64, u64), DataError> {
    if !ever_encrypted(c, loc)? || settled(c, loc)? {
        return Ok((0, 0));
    }
    let key = crate::keys::write_key(c, loc)?;
    let mut values = vec![loc.0.as_slice(), key.0.as_slice()];
    values.extend(but.iter().map(|m| m.0.as_slice()));
    Ok(c.query_row(
        &format!(
            "SELECT COUNT(*), COALESCE(SUM(o.stored_size), 0)
             FROM replica r JOIN object o ON o.object_id = r.object_id
             WHERE r.location_id=?1 AND r.key_id<>?2 AND r.quarantined_at IS NULL
               AND r.key_id NOT IN (SELECT key_id FROM data_key WHERE locked_by IN ({}))",
            vec!["?"; but.len()].join(",")
        ),
        rusqlite::params_from_iter(values),
        |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
    )?)
}
