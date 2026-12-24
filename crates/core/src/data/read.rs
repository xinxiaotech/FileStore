//! 读取：找到 slice，从一份好的副本取回 object，读到坏的记下。

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};

use rusqlite::params;

use super::copies::CopyError;
use super::resolve::{SliceSpan, resolve};
use super::rows::{Replica, SliceRow, replica_locations};
use super::{BlobId, Checksum, DataError, DataLayer, codec, memory, repair};
use crate::storage::{LocationId, ObjectId, StorageError};

impl DataLayer {
    /// 读 `[offset, offset+len)`，超出 blob 长度的部分不返回；起点不小于长度时返回空。
    ///
    /// 先在锁内取得一个一致的视图（slice 列表和缓冲里相关部分的拷贝），再释放锁去读
    /// object，所以读不会挡住写，也不会挡住刷出。
    ///
    /// 读的途中有的 object 被整理或改写换掉、又已经删除了（正常要过了宽限期，现在就删时马上）：按现在的
    /// 切片重读一次。
    pub fn read_at(&self, id: BlobId, offset: u64, len: u64) -> Result<Vec<u8>, DataError> {
        match self.read_once(id, offset, len) {
            Err(DataError::ObjectUnavailable(o)) if !self.object_in_use(o)? => {
                self.read_once(id, offset, len)
            }
            r => r,
        }
    }

    /// 还有没有切片引用这个 object。
    fn object_in_use(&self, o: ObjectId) -> Result<bool, DataError> {
        self.meta.read(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM slice WHERE object_id=?1)",
                params![o.0.as_slice()],
                |r| r.get(0),
            )?)
        })
    }

    fn read_once(&self, id: BlobId, offset: u64, len: u64) -> Result<Vec<u8>, DataError> {
        let blob = self.blob(id)?;
        let (end, slices, flushing, dirty) = {
            let st = blob.state.lock().unwrap();
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            if offset >= st.length || len == 0 {
                return Ok(Vec::new());
            }
            let end = st.length.min(offset.saturating_add(len));
            let slices = self.load_slices(id, offset, end)?;
            let flushing = st.flushing.as_ref().map(|f| f.clip(offset, end));
            (end, slices, flushing, st.dirty.clip(offset, end))
        };
        let mut out = vec![0u8; (end - offset) as usize];
        let spans: Vec<SliceSpan> = slices.iter().map(SliceRow::span).collect();
        let mut fetched: HashMap<ObjectId, memory::Content> = HashMap::new();
        let mut all_remembered = true;
        for seg in resolve(&spans, offset, end) {
            let s = &slices[seg.slice];
            let from = seg.object_offset as usize;
            let to = from + seg.len as usize;
            let data = match fetched.entry(s.object_id) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    let (data, remembered) = self.object_content(s, to as u64)?;
                    all_remembered &= remembered;
                    e.insert(data)
                }
            };
            let dst = (seg.start - offset) as usize;
            out[dst..dst + seg.len as usize].copy_from_slice(&data[from..to]);
        }
        // 读到的 object 如果在读缓存要求的存储位置上还没有副本，排队建缓存（不阻塞这次读）。
        // 都在内存里的，取的时候已经排过了。
        if !all_remembered {
            self.queue_read_cache(id, &slices);
        }
        // 刷出中缓冲在下，脏缓冲在上。
        if let Some(f) = flushing {
            f.overlay(offset, &mut out);
        }
        dirty.overlay(offset, &mut out);
        Ok(out)
    }

    fn load_slices(&self, id: BlobId, start: u64, end: u64) -> Result<Vec<SliceRow>, DataError> {
        let first_tile = start / self.tile_size;
        let last_tile = (end - 1) / self.tile_size;
        self.meta.with(|c| {
            SliceRow::select_with_replicas(
                c,
                "s.blob_id=?1 AND s.tile_idx BETWEEN ?2 AND ?3
                 AND s.blob_offset < ?5 AND s.blob_offset + s.length > ?4",
                params![
                    id.0.as_slice(),
                    first_tile as i64,
                    last_tile as i64,
                    start as i64,
                    end as i64
                ],
            )
        })
    }

    /// 从某个副本取整个 object，校验并解开，不经过内存缓存（读 blob 用 [`Self::object_content`]）。
    ///
    /// 先试读者取视图时记下的副本；都读不到时重新查一次副本表再试：期间调和器可能把
    /// object 搬到了别处并删掉了旧副本。在线的存储位置排在前面。
    pub(super) fn fetch_object(&self, s: &SliceRow) -> Result<Vec<u8>, DataError> {
        let stored = self.fetch_replica(
            s.object_id,
            s.stored_size,
            s.checksum,
            s.locations.clone(),
            ReadFor::Content,
        )?;
        // 存下的字节核对过了，解不开的话换一份副本也一样，不算哪份副本坏了。
        codec::decode(stored, &s.codec, s.size).map_err(|why| {
            self.note_decoding(s.object_id, Some(&why));
            DataError::Undecodable(s.object_id, why)
        })
    }

    /// 取一份通过核对的副本存下的字节，不解开。
    pub(super) fn fetch_replica(
        &self,
        object_id: ObjectId,
        stored_size: u64,
        checksum: Checksum,
        mut candidates: Vec<Replica>,
        what_for: ReadFor,
    ) -> Result<Vec<u8>, DataError> {
        let mut tried: BTreeSet<LocationId> = BTreeSet::new();
        // 读到损坏的副本所在的存储位置。
        let mut corrupt: Vec<LocationId> = Vec::new();
        for round in 0..2 {
            let online: BTreeSet<LocationId> = self
                .view
                .locations()
                .into_iter()
                .filter(|l| l.available())
                .map(|l| l.id)
                .collect();
            // 在线的优先；其次不经过网络的，网盘上是流量；再其次缓存副本（读它比读持久副本便宜）。
            candidates
                .sort_by_key(|r| (!online.contains(&r.loc), self.over_network(r.loc), !r.cache));
            for r in &candidates {
                if !tried.insert(r.loc) {
                    continue;
                }
                if self.store(r.loc).is_none() {
                    continue;
                }
                let copies = self.copy_at(r.loc, r.key).map_err(CopyError::from);
                let mut got = copies.and_then(|c| match what_for {
                    ReadFor::Copy => c.get_from_device(object_id),
                    ReadFor::Content => c.get(object_id),
                });
                let intact = matches!(&got, Ok(d) if is_intact(d, stored_size, checksum));
                let elsewhere = match &got {
                    Ok(_) => !intact,
                    Err(CopyError::Damaged) => true,
                    Err(CopyError::Storage(e)) => {
                        matches!(e, StorageError::NotFound | StorageError::NoKey(_))
                    }
                };
                if elsewhere {
                    let known = (stored_size, checksum);
                    match self.find_copy(object_id, r.loc, Some(r.key), known) {
                        // 记录不对，也许还该重写：记下来核对。
                        Ok(Some((data, _))) => {
                            self.note_suspect(object_id, &[r.loc]);
                            return Ok(data);
                        }
                        Ok(None) => {}
                        // 记着的那份坏了的，还是说它坏了。
                        Err(e) if matches!(got, Err(CopyError::Storage(_))) => got = Err(e.into()),
                        Err(_) => {}
                    }
                }
                let data = match got {
                    Ok(data) => data,
                    // 解不开的和校验和不对的一样，是坏了的副本。
                    Err(CopyError::Damaged) => {
                        corrupt.push(r.loc);
                        self.note_failed(object_id, r.loc);
                        continue;
                    }
                    Err(CopyError::Storage(e)) => {
                        self.note_read_error(object_id, r.loc, &e);
                        continue;
                    }
                };
                if intact {
                    if what_for == ReadFor::Copy {
                        self.note_verified(object_id, r.loc);
                    }
                    if r.cache {
                        self.touches
                            .lock()
                            .unwrap()
                            .insert((object_id, r.loc), self.clock.now());
                    }
                    if !corrupt.is_empty() {
                        self.note_suspect(object_id, &corrupt);
                    }
                    return Ok(data);
                }
                corrupt.push(r.loc);
                self.note_failed(object_id, r.loc);
            }
            if round == 0 {
                candidates = self.meta.with(|c| replica_locations(c, object_id))?;
            }
        }
        if !corrupt.is_empty() {
            Err(DataError::Corrupt(object_id))
        } else {
            Err(DataError::ObjectUnavailable(object_id))
        }
    }
}

/// 取一份副本的内容是为了什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadFor {
    /// 用户读、整理、建读缓存：照常读，可能来自系统的缓存。读到好的说明不了盘上的好坏，不算核对过；
    /// 读到坏的、读不出来的照样记下。
    Content,
    /// 调和的复制：来源多半留着，删别的副本时要靠它，所以从设备上读，算核对过，之后不用再读一遍。
    Copy,
}

impl DataLayer {
    /// 记下读取时读到了这个 object 在 `corrupt` 上的损坏的副本、又从别的副本读到了好的，
    /// 等常驻进程的维护循环核对它、按检查的规则修复。只在内存里；最多记这么多个，再多的不记
    /// （之后的检查照样会发现）。
    ///
    /// 损坏的副本都已经是暂缓修复的（存储位置暂停了自动修复）或确认丢失的，就不记：核对
    /// 也只会照旧暂缓，而读到它的每一次都会再记一次。调用方也只在读到了好副本时才记：
    /// 没有好副本就修复不了，同样只会一遍遍核对。
    pub(crate) fn note_suspect(&self, object: ObjectId, corrupt: &[LocationId]) {
        const MAX_SUSPECTS: usize = 10_000;
        let held = self
            .meta
            .with(|c| repair::held_locations(c, object))
            .unwrap_or_default();
        if corrupt.iter().all(|l| held.contains(l)) {
            return;
        }
        let mut s = self.suspects.lock().unwrap();
        if s.len() < MAX_SUSPECTS {
            s.insert(object);
        }
    }
}

/// 取回的 object 内容是否完好：大小和校验和都对得上。读取、检查、复制共用这一处。
pub(crate) fn is_intact(data: &[u8], stored_size: u64, checksum: Checksum) -> bool {
    data.len() as u64 == stored_size && Checksum::of(data) == checksum
}
