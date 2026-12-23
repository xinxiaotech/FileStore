//! 整理（compaction）：把一个 tile 里碎片化、相互遮蔽的 slice 合并成互不重叠的完整 object。
//!
//! 乐观提交：先读 tile 的 slice 和版本，写好新 object，再在事务里检查版本没变才切换；
//! 版本变了（期间有写入或截断）就放弃，新 object 由待删除表里的登记回收。

use std::collections::HashMap;
use std::collections::hash_map::Entry;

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
    /// 没整理成的 tile 数（例如需要的存储位置离线），和其中一个的原因。
    pub failed: usize,
    pub first_error: Option<String>,
    pub cancelled: bool,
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
        let grace_due = ts(self.clock.now().plus(self.options.gc_grace));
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
        Ok(report)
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
