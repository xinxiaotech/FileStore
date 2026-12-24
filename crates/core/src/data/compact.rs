//! 整理（compaction）：把一个 tile 里碎片化、相互遮蔽的 slice 合并成互不重叠的完整 object。
//!
//! 乐观提交：先读 tile 的 slice 和版本，写好新 object，再在事务里检查版本没变才切换；
//! 版本变了（期间有写入或截断）就放弃，新 object 由待删除表里的登记回收。

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::time::Duration;

use rusqlite::{OptionalExtension, params};

use super::extents::Bytes;
use super::resolve::{Segment, resolve};
use super::writes::Committing;
use super::{
    BlobId, DataError, DataLayer, Options, Purpose, SliceRow, release_unreferenced, require_blob,
    tile_rows, ts,
};
use crate::storage::ObjectId;

/// 手动整理整个文件系统的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactReport {
    /// 看过的 tile 数。
    pub checked: usize,
    /// 整理了的 tile 数。
    pub compacted: usize,
    /// 整理期间被改动、这次放弃了的 tile 数（下次再整理）。
    pub conflicts: usize,
    /// 没整理成的 tile 和没压成的 object 数（例如需要的存储位置离线），和其中一个的原因。
    pub failed: usize,
    pub first_error: Option<String>,
    /// 原样存着、这次压缩了的 object 数，和每份副本一共省下的字节数。
    pub compressed: usize,
    pub saved_bytes: u64,
    /// 原样存着、但所在的 tile 刚改过，先没有试的 object 数。
    pub too_recent: usize,
    /// 压缩写不下新的（没有空间、存储位置写不了），后面的没有再试。
    pub stopped: bool,
    pub cancelled: bool,
}

/// 这么久没有写过的 tile 才把原样存着的 object 压缩重写：一直在用的数据库、虚拟机的盘多半天天都写，
/// 压了马上又会被顺带的整理原样重写，白写一遍。
const QUIET: Duration = Duration::from_secs(24 * 3600);

/// 压缩重写一个 object 的结果。
enum Recoded {
    /// 换成了压缩过的，每份副本省下这么多字节。
    Smaller(u64),
    Incompressible,
    /// 期间有写入，放弃了。
    Changed,
    /// 新的写不下。
    NotWritten(DataError),
}

/// 一次整理的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactOutcome {
    /// 已经整理，旧 object 进入待删除表。
    Compacted,
    /// 不需要整理（没达到触发条件，或整理之后也不会更好）。
    NotNeeded,
    /// 这个 tile 没有 slice。
    Empty,
    /// 整理期间这个 tile 被改动，放弃了这次整理。
    Conflict,
}

/// 一个 tile 整理之后会是什么样，以及值不值得整理。整理和只读的查看共用这一处判断。
pub(super) struct TileShape {
    /// 每个 slice 是否原样保留、不重写。
    pub keep: Vec<bool>,
    /// 要重写的可见段。
    pub segments: Vec<Segment>,
    /// 这些段合并成的连续范围：（起点，长度）。
    pub runs: Vec<(u64, u64)>,
    /// 达到了触发条件：slice 多而且整理后能少掉不少，或者被遮住的部分占比高。
    pub triggered: bool,
    /// 整理之后确实会更好（slice 变少或有垃圾可清）。
    pub worthwhile: bool,
    /// 要重写的 slice 里被遮住的字节数。
    pub garbage: u64,
}

pub(super) fn tile_shape(rows: &[SliceRow], start: u64, end: u64, options: &Options) -> TileShape {
    let spans: Vec<_> = rows.iter().map(SliceRow::span).collect();
    let all_segments = resolve(&spans, start, end);
    // 已经完整可见、又足够大的 slice 原样保留，不重写：只整理它们之间零碎和被遮住的部分，
    // 否则在一个大 tile 里反复写小块，每次都要把整个 tile 重写一遍。
    let mut visible_parts = vec![0usize; rows.len()];
    for seg in &all_segments {
        visible_parts[seg.slice] += 1;
    }
    let keep: Vec<bool> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            visible_parts[i] == 1
                && r.object_offset == 0
                && r.length >= options.max_object_size / 2
                && all_segments
                    .iter()
                    .any(|g| g.slice == i && g.len == r.length)
        })
        .collect();
    let segments: Vec<_> = all_segments
        .iter()
        .copied()
        .filter(|g| !keep[g.slice])
        .collect();
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for seg in &segments {
        match runs.last_mut() {
            Some((s, len)) if *s + *len == seg.start => *len += seg.len,
            _ => runs.push((seg.start, seg.len)),
        }
    }
    let visible: u64 = runs.iter().map(|(_, l)| *l).sum();
    let total: u64 = rows
        .iter()
        .zip(&keep)
        .filter(|(_, k)| !**k)
        .map(|(r, _)| r.length)
        .sum();
    let garbage = total - visible;
    let work_rows = keep.iter().filter(|k| !**k).count();
    let new_count: u64 = runs
        .iter()
        .map(|(_, l)| l.div_ceil(options.max_object_size))
        .sum();

    // slice 多要整理后能少掉不少才算触发条件（至少阈值的一半）：许多互不相连的
    // 小段，整理之后还是同样多的段，反复整理只是白白重写。
    let gain = (work_rows as u64).saturating_sub(new_count);
    let triggered = (rows.len() >= options.compact_slice_threshold
        && gain >= (options.compact_slice_threshold as u64 / 2).max(1))
        || (total > 0 && garbage as f64 / total as f64 >= options.compact_garbage_ratio);
    let worthwhile = !(work_rows == 0 || (garbage == 0 && work_rows as u64 <= new_count));
    TileShape {
        keep,
        segments,
        runs,
        triggered,
        worthwhile,
        garbage,
    }
}

impl DataLayer {
    /// 换掉触发整理的 slice 数。
    #[cfg(test)]
    pub(crate) fn set_compact_slice_threshold(&mut self, n: usize) {
        self.options.compact_slice_threshold = n;
    }

    /// 整理一个 tile。`force` 为真时不看触发条件，只要整理之后会更好就整理。
    pub fn compact_tile(
        &self,
        id: BlobId,
        tile: u64,
        force: bool,
    ) -> Result<CompactOutcome, DataError> {
        self.compact_tile_in(id, tile, force, false)
    }

    /// 刷出之后顺带整理。
    pub(super) fn compact_after_flush(
        &self,
        id: BlobId,
        tile: u64,
    ) -> Result<CompactOutcome, DataError> {
        self.compact_tile_in(id, tile, false, true)
    }

    fn compact_tile_in(
        &self,
        id: BlobId,
        tile: u64,
        force: bool,
        after_flush: bool,
    ) -> Result<CompactOutcome, DataError> {
        let tile_size = self.tile_size;
        let (start, end) = (tile * tile_size, (tile + 1) * tile_size);

        // 1. 读 tile 当前的 slice 和版本。
        let snapshot = self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let version: Option<i64> = tx
                .query_row(
                    "SELECT version FROM tile_state WHERE blob_id=?1 AND tile_idx=?2",
                    params![id.0.as_slice(), tile as i64],
                    |r| r.get(0),
                )
                .optional()?;
            Ok((version, tile_rows(&tx, id, tile)?))
        })?;
        let (version, rows) = snapshot;
        let Some(version) = version else {
            return Ok(CompactOutcome::Empty);
        };
        if rows.is_empty() {
            return Ok(CompactOutcome::Empty);
        }

        // 2. 算出整理之后的样子：可见部分合并成连续的段，空洞保持为空洞。
        let TileShape {
            keep,
            segments,
            runs,
            triggered,
            worthwhile,
            garbage,
        } = tile_shape(&rows, start, end, &self.options);
        if !force && !triggered {
            return Ok(CompactOutcome::NotNeeded);
        }
        if !worthwhile {
            return Ok(CompactOutcome::NotNeeded);
        }

        // 3. 读出可见数据，写成新 object。
        let mut fetched: HashMap<ObjectId, Vec<u8>> = HashMap::new();
        let mut new_data: Vec<(u64, Bytes)> = Vec::new();
        for (run_start, run_len) in &runs {
            let mut buf = vec![0u8; *run_len as usize];
            for seg in segments
                .iter()
                .filter(|s| s.start >= *run_start && s.start < run_start + run_len)
            {
                let row = &rows[seg.slice];
                let data = match fetched.entry(row.object_id) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(self.fetch_object(row)?),
                };
                let from = seg.object_offset as usize;
                let dst = (seg.start - run_start) as usize;
                buf[dst..dst + seg.len as usize]
                    .copy_from_slice(&data[from..from + seg.len as usize]);
            }
            new_data.push((*run_start, buf.into()));
        }
        let split = |(start, buf): &(u64, Bytes)| self.split(*start, buf);
        let chunks: Vec<_> = new_data.iter().flat_map(split).collect();
        // 数据库、虚拟机的盘这样的大文件，一直在各处改几块：每改十几次就要把旁边的几十 MiB 重写一遍，
        // 再压一遍很慢，而且很快又要重写，所以原样存。
        let rewritten: u64 = runs.iter().map(|(_, len)| len).sum();
        let busy = after_flush && garbage > 0 && rewritten >= self.options.max_object_size;
        let compress = !busy && self.compressing()?;
        let uploaded = self.upload_all(id, &chunks, compress, Purpose::Compact)?;

        #[cfg(test)]
        {
            // 先取出再调用，不能在持有锁的时候执行挂钩（挂钩里的刷出会再次进入这里）。
            let hook = self.after_compact_upload.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(self);
            }
        }

        // 4. 提交：版本没变才切换。
        let old_objects: Vec<ObjectId> = {
            let mut v: Vec<_> = rows
                .iter()
                .zip(&keep)
                .filter(|(_, k)| !**k)
                .map(|(r, _)| r.object_id)
                .collect();
            v.sort();
            v.dedup();
            v
        };
        let grace_due = ts(self.clock.now().plus(self.options.reclaim_grace));
        // 提交期间结束的后台写要等提交有了结果才知道怎么记。
        let committing = Committing::begin(uploaded.iter().map(|u| &*u.writes));
        let outcome = self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let current: Option<i64> = tx
                .query_row(
                    "SELECT version FROM tile_state WHERE blob_id=?1 AND tile_idx=?2",
                    params![id.0.as_slice(), tile as i64],
                    |r| r.get(0),
                )
                .optional()?;
            if current != Some(version) {
                return Ok(CompactOutcome::Conflict);
            }
            for (i, u) in uploaded.iter().enumerate() {
                let written = super::still_recordable(&tx, committing.written(i))?;
                // 写的期间移除了存储位置，剩下的不够：这次不整理，之后再来。
                if !u.enough(&written) {
                    return Err(DataError::RegistrationLost);
                }
                super::commit_object(&tx, u, &written)?;
            }
            for (r, k) in rows.iter().zip(&keep) {
                if !*k {
                    tx.execute(
                        "DELETE FROM slice WHERE blob_id=?1 AND tile_idx=?2 AND seq=?3",
                        params![id.0.as_slice(), tile as i64, r.seq as i64],
                    )?;
                }
            }
            // 新 slice 的序号接在保留的 slice 之后；它们互不重叠，也不与保留的重叠。
            let base = rows
                .iter()
                .zip(&keep)
                .filter(|(_, k)| **k)
                .map(|(r, _)| r.seq as i64)
                .max()
                .unwrap_or(0);
            for (i, u) in uploaded.iter().enumerate() {
                tx.execute(
                    "INSERT INTO slice(blob_id, tile_idx, blob_offset, length, object_id, object_offset, seq)
                     VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6)",
                    params![
                        id.0.as_slice(),
                        tile as i64,
                        u.blob_offset as i64,
                        u.len as i64,
                        u.object_id.0.as_slice(),
                        base + i as i64 + 1
                    ],
                )?;
            }
            // 整理不是用户的写入，不更新最后写入时间。
            tx.execute(
                "UPDATE tile_state SET version = version + 1 WHERE blob_id=?1 AND tile_idx=?2",
                params![id.0.as_slice(), tile as i64],
            )?;
            release_unreferenced(&tx, &old_objects, grace_due)?;
            tx.commit()?;
            Ok(CompactOutcome::Compacted)
        });
        // 版本冲突时没有提交：新 object 作废，它们还在后台写的副本也不记。
        committing.finish(matches!(outcome, Ok(CompactOutcome::Compacted)));
        outcome
    }

    /// 手动整理：看一遍整个文件系统里有 slice 的 tile，达到触发条件、整理之后会更好的就整理
    /// （和刷出之后顺带做的一样）。每看一个 tile 之前调用 `progress(已看的个数, 总数)`，它返回
    /// 假就在两个 tile 之间停下。一个 tile 没整理成不影响别的。
    ///
    /// 之后压缩原样存着的 object（见 [`DataLayer::compress_raw`]），总数跟着加上它们的个数。
    pub fn compact_all_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<CompactReport, DataError> {
        let tiles: Vec<(BlobId, u64)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT DISTINCT blob_id, tile_idx FROM slice ORDER BY blob_id, tile_idx",
            )?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
            let mut v = Vec::new();
            for row in rows {
                let (b, t) = row?;
                v.push((BlobId(super::to16(b)?), t as u64));
            }
            Ok(v)
        })?;
        let mut report = CompactReport::default();
        let total = tiles.len();
        for (done, (id, tile)) in tiles.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            report.checked += 1;
            match self.compact_tile(id, tile, false) {
                Ok(CompactOutcome::Compacted) => report.compacted += 1,
                Ok(CompactOutcome::Conflict) => report.conflicts += 1,
                Ok(_) => {}
                // 看的时候还在、现在已经删掉的 blob：不算没整理成。
                Err(DataError::BlobNotFound) => {}
                Err(e) => {
                    report.failed += 1;
                    report.first_error.get_or_insert_with(|| e.to_string());
                }
            }
        }
        if !report.cancelled {
            self.compress_raw(&mut report, &mut |done, more| {
                progress(total + done, total + more)
            })?;
        }
        Ok(report)
    }

    /// 总开关开着时，把原样存着、压得动的 object 压缩了重写：总开关打开之前写的，和一直在改时顺带整理
    /// 原样重写的（见 [`DataLayer::compact_tile_in`]）。换的只是存下的 object，slice 不变。
    ///
    /// 最近 [`QUIET`] 之内写过的 tile 先不动。试过压不动的记下来，以后不再读。每个只试一次；新的
    /// 写不下（空间不能低于保留空间）就停下，不为后面的白读。恢复后保护期间不做：旧的文件删不掉，
    /// 只会多占空间。
    fn compress_raw(
        &self,
        report: &mut CompactReport,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<(), DataError> {
        if !self.compressing()? || self.recovery_hold()?.is_some() {
            return Ok(());
        }
        let quiet_since = ts(self.clock.now()) - QUIET.as_millis() as i64;
        let mut objects: Vec<(BlobId, u64, ObjectId)> = Vec::new();
        self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT s.blob_id, s.tile_idx, o.object_id, t.last_write
                 FROM object o JOIN slice s ON s.object_id = o.object_id
                 JOIN tile_state t ON t.blob_id = s.blob_id AND t.tile_idx = s.tile_idx
                 WHERE o.codec = 'none' AND o.incompressible = 0 AND o.live_bytes > 0
                   AND o.size > ?1
                 GROUP BY o.object_id
                 HAVING MIN(s.blob_id) = MAX(s.blob_id) AND MIN(s.tile_idx) = MAX(s.tile_idx)
                 ORDER BY s.blob_id, s.tile_idx",
            )?;
            let mut rows = stmt.query([super::codec::BLOCK as i64])?;
            while let Some(r) = rows.next()? {
                if r.get::<_, i64>(3)? > quiet_since {
                    report.too_recent += 1;
                    continue;
                }
                objects.push((
                    BlobId(super::to16(r.get(0)?)?),
                    r.get::<_, i64>(1)? as u64,
                    ObjectId(super::to16(r.get(2)?)?),
                ));
            }
            Ok(())
        })?;
        let total = objects.len();
        for (done, (id, tile, object)) in objects.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            let failed = match self.compress_object(id, tile, object) {
                Ok(Recoded::Smaller(saved)) => {
                    report.compressed += 1;
                    report.saved_bytes += saved;
                    continue;
                }
                Ok(Recoded::Incompressible) | Err(DataError::BlobNotFound) => continue,
                Ok(Recoded::Changed) => {
                    report.conflicts += 1;
                    continue;
                }
                Ok(Recoded::NotWritten(e)) => {
                    report.stopped = true;
                    e
                }
                Err(e) => e,
            };
            report.failed += 1;
            report.first_error.get_or_insert_with(|| failed.to_string());
            if report.stopped {
                break;
            }
        }
        Ok(())
    }

    /// 把一个原样存着的 object 换成压缩过的：内容、它在 slice 里的位置都不变。
    fn compress_object(
        &self,
        id: BlobId,
        tile: u64,
        object: ObjectId,
    ) -> Result<Recoded, DataError> {
        const VERSION: &str = "SELECT version FROM tile_state WHERE blob_id=?1 AND tile_idx=?2";
        let key = params![id.0.as_slice(), tile as i64];
        let (version, rows) = self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let version: Option<i64> = tx.query_row(VERSION, key, |r| r.get(0)).optional()?;
            Ok((version, tile_rows(&tx, id, tile)?))
        })?;
        let Some(row) = rows.iter().find(|r| r.object_id == object) else {
            return Ok(Recoded::Changed);
        };
        let content = Bytes::from(self.fetch_object(row)?);
        let packed = self.pack(&[&content], true).remove(0);
        drop(content);
        if packed.incompressible {
            self.meta.with(|c| {
                c.execute(
                    "UPDATE object SET incompressible=1 WHERE object_id=?1",
                    params![object.0.as_slice()],
                )?;
                Ok(())
            })?;
            return Ok(Recoded::Incompressible);
        }
        let saved = row.stored_size.saturating_sub(packed.data.len() as u64);
        // 不是非做不可，和用户写数据一样不占保留空间。
        let u = match self.upload(id, row.blob_offset, packed, Purpose::Write) {
            Ok(u) => u,
            Err(e @ (DataError::BlobNotFound | DataError::Meta(_))) => return Err(e),
            Err(e) => return Ok(Recoded::NotWritten(e)),
        };
        let due = ts(self.clock.now().plus(self.options.reclaim_grace));
        let committing = Committing::begin(std::iter::once(&*u.writes));
        let outcome = self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let current: Option<i64> = tx.query_row(VERSION, key, |r| r.get(0)).optional()?;
            if current != version {
                return Ok(Recoded::Changed);
            }
            let written = super::still_recordable(&tx, committing.written(0))?;
            if !u.enough(&written) {
                return Err(DataError::RegistrationLost);
            }
            super::commit_object(&tx, &u, &written)?;
            tx.execute(
                "UPDATE slice SET object_id=?1 WHERE object_id=?2",
                params![u.object_id.0.as_slice(), object.0.as_slice()],
            )?;
            super::recompute_live_bytes(&tx, id, tile, self.tile_size)?;
            // 不是用户的写入，不更新最后写入时间。
            tx.execute(
                "UPDATE tile_state SET version = version + 1 WHERE blob_id=?1 AND tile_idx=?2",
                key,
            )?;
            release_unreferenced(&tx, &[object], due)?;
            tx.commit()?;
            Ok(Recoded::Smaller(saved))
        });
        committing.finish(matches!(outcome, Ok(Recoded::Smaller(_))));
        outcome
    }

    /// 整理一个 blob 里所有 slice 的 tile，返回实际整理了几个。
    pub fn compact_blob(&self, id: BlobId, force: bool) -> Result<usize, DataError> {
        let tiles: Vec<u64> = self.meta.with(|c| {
            require_blob(&c.transaction()?, id)?;
            let mut stmt = c.prepare(
                "SELECT DISTINCT tile_idx FROM slice WHERE blob_id=?1 ORDER BY tile_idx",
            )?;
            let rows = stmt.query_map(params![id.0.as_slice()], |r| r.get::<_, i64>(0))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(row? as u64);
            }
            Ok(v)
        })?;
        let mut done = 0;
        for tile in tiles {
            if self.compact_tile(id, tile, force)? == CompactOutcome::Compacted {
                done += 1;
            }
        }
        Ok(done)
    }
}
