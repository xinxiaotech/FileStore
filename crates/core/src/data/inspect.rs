//! 只读地查看一个 blob 存成了什么样：它的 tile、slice、object 和副本，以及放置状态。
//!
//! 给界面和命令行看，不改动任何东西。看到的是已经提交的状态，还在内存里没刷出的写入不在其中。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::params;

use super::compact::tile_shape;
use super::quarantine::QuarantineReason;
use super::resolve::resolve;
use super::{BlobId, Checksum, Codec, DataError, DataLayer, SliceRow, to16};
use crate::placement::{
    LocationInfo, MinCopies, ReplicaRequirementClause, by_configuration, plan, plan_avoiding,
    write_targets,
};
use crate::storage::{LocationId, ObjectId};

/// 一段数据现在读不读得到。只看没被遮住的部分：被遮住的 object 读不到也不影响读。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readable {
    /// 全部读得到（没有数据时也是）。
    All,
    /// 一部分读得到，另一部分的 object 没有可用的副本。
    Partial,
    /// 全都读不到。
    None,
}

impl Readable {
    fn of(readable: usize, total: usize) -> Readable {
        if readable == total {
            Readable::All
        } else if readable == 0 {
            Readable::None
        } else {
            Readable::Partial
        }
    }
}

/// 一个写过的 tile 的概况。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileSummary {
    pub index: u64,
    pub slice_count: usize,
    pub readable: Readable,
    /// 达到了整理的触发条件，并且整理之后确实会更好。
    pub needs_compaction: bool,
}

/// 一个 blob 的存储结构概况。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobStructure {
    pub blob: BlobId,
    /// 已提交的长度。
    pub length: u64,
    /// 引用着的 object 一共多大，压缩之后存下的多大（一份副本算一次）。
    pub object_bytes: u64,
    pub stored_bytes: u64,
    pub tile_size: u64,
    pub max_object_size: u64,
    /// 一个 tile 里的 slice 达到这个数才可能触发整理。
    pub compact_slice_threshold: usize,
    /// 写过的 tile，按编号排；没写过的不在其中。
    pub tiles: Vec<TileSummary>,
}

/// tile 里的一个 slice：blob 的一段指向某个 object 的一段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SliceInfo {
    pub seq: u64,
    /// 相对 tile 起点的偏移。
    pub start: u64,
    pub length: u64,
    pub object: ObjectId,
    pub object_offset: u64,
}

/// 一份副本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicaInfo {
    pub location: LocationId,
    /// 带有效期的缓存副本。
    pub cache: bool,
    /// 放在备用存储位置上的备用副本（总是缓存副本）。
    pub fallback: bool,
    /// 所在的存储位置现在读得到。
    pub available: bool,
    /// 最后一次通过核对的时间（毫秒）；没核对过是 `None`。
    pub verified_at: Option<u64>,
}

/// 一份被隔离的副本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantinedReplica {
    pub location: LocationId,
    pub reason: QuarantineReason,
    /// 隔离的时间（毫秒）。
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectDetail {
    pub id: ObjectId,
    /// 解开之后的大小。
    pub size: u64,
    /// 存下的大小：一份副本占的空间。
    pub stored_size: u64,
    pub codec: Codec,
    /// 存下的字节完好、却解不开的原因；读取或检查发现过才有。
    pub undecodable: Option<String>,
    /// 仍被 slice 引用、没被遮住的字节数。
    pub live_bytes: u64,
    /// 算数的副本；被隔离的不在其中。
    pub replicas: Vec<ReplicaInfo>,
    /// 被隔离的副本。
    pub quarantined: Vec<QuarantinedReplica>,
}

/// 一个 tile 的细节。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileDetail {
    pub index: u64,
    /// 这个 tile 在 blob 里的起点和长度（最后一个可能不满）。
    pub offset: u64,
    pub length: u64,
    pub slices: Vec<SliceInfo>,
    pub objects: Vec<ObjectDetail>,
}

/// 预期位置里一个条目的达成情况。blob 有多个 object 时按最差的一个算。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClauseStatus {
    pub clause: ReplicaRequirementClause,
    /// 需要几份。
    pub needed: usize,
    /// 已有几份持久副本满足它。
    pub have: usize,
    /// 其中所在存储位置现在读得到的份数。
    pub available: usize,
    /// 没有任何存储位置符合选择器。
    pub no_match: bool,
    /// 点名的存储位置里已经移除的个数：不是零时要提示用户改掉；达没达成照样只看份数。
    pub removed: usize,
    /// 有符合条件的存储位置缺少分散用的标签键。
    pub spread_key_missing: bool,
}

/// 保底份数的达成情况。blob 有多个 object 时按最差的一个算：份数最少的，
/// 一样少时取靠缓存副本更多的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinCopiesStatus {
    /// 要求几份。
    pub required: usize,
    /// 计数键；按存储位置数时是 `None`。
    pub count_by: Option<String>,
    /// 现在按计数键算有几份。持久副本和缓存副本都算，所在存储位置读不到的也算。
    pub have: usize,
    /// 其中几份是缓存副本：去掉缓存副本，份数会少这么多。
    pub cache: usize,
}

impl MinCopiesStatus {
    /// 一个 object 的副本按计数键算有几份、其中几份只靠缓存副本。
    pub(super) fn count(
        min: &MinCopies,
        locations: &[LocationInfo],
        replicas: impl IntoIterator<Item = (LocationId, bool)> + Clone,
    ) -> (usize, usize) {
        let have = min.count(locations, replicas.clone().into_iter().map(|(loc, _)| loc));
        let durable = min.count(
            locations,
            replicas
                .into_iter()
                .filter(|(_, cache)| !cache)
                .map(|(loc, _)| loc),
        );
        (have, have - durable)
    }
}

/// 某个存储位置上有这个 blob 的多少个 object 的副本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicaLocation {
    pub location: LocationId,
    pub cache: bool,
    /// 这些是备用副本。
    pub fallback: bool,
    /// 备用副本里最早放下的时间（毫秒）；不是备用副本时为 `None`。
    pub placed_at: Option<u64>,
    pub available: bool,
    pub object_count: usize,
}

/// 一个 blob 的放置状态。只算没被完全遮住的 object。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementStatus {
    pub object_count: usize,
    pub clauses: Vec<ClauseStatus>,
    pub min_copies: MinCopiesStatus,
    /// 副本所在的存储位置；同一个存储位置上既有持久副本又有缓存副本（或备用副本）时各列一项。
    pub replicas: Vec<ReplicaLocation>,
    pub readable: Readable,
    /// 没有可用副本的 object 数。
    pub unreadable_object_count: usize,
    /// 这些读不到的 object 的副本所在的存储位置。
    pub unreadable_at: Vec<LocationId>,
    /// 副本完好、却解不开的 object 数（读取或检查发现过的）：不管有没有副本在线，都读不出来。
    pub undecodable_object_count: usize,
    /// 只有缓存副本、还没有持久副本的 object 数。
    pub cache_only_object_count: usize,
    /// 靠缓存副本才达到保底份数的 object 数：持久副本按计数键算不够保底份数，有缓存副本补着。
    /// 这些缓存副本受保护，过了有效期也不淘汰。只有缓存副本的 object 也在其中。
    pub protected_cache_object_count: usize,
    /// 有备用副本的 object 数。
    pub fallback_object_count: usize,
    /// 为什么有副本在备用存储位置上；没有备用副本时 `None`。
    pub fallback_reason: Option<FallbackReason>,
}

/// 副本为什么放在备用存储位置上。显示时按现在的策略和存储位置算，不是放下时记的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    /// 按配置，预期位置和写缓存就凑不够保底份数：这些副本会一直留在那里。
    ByConfiguration,
    /// 预期位置和写缓存里，还缺副本的 object 本来可以放、现在放不下新副本的存储位置（离线、
    /// 只读、下线、写满或触到保留空间、没有接入，或者那里有它被隔离的副本）。
    Unavailable(Vec<LocationId>),
    /// 预期位置已经补上：备用副本不再需要，等下一次淘汰。
    Settled,
}

pub(super) struct ReplicaRow {
    pub loc: LocationId,
    pub cache: bool,
    pub fallback: bool,
    /// 备用副本放下的时间（它的有效期就记成这个时间）；别的副本是 `None`。
    pub placed_at: Option<u64>,
    pub verified_at: Option<u64>,
    /// 用哪把数据密钥加密的。
    pub key: crate::keys::KeyId,
}

/// 一个 tile 里读得到的 object。
pub(super) struct VisibleObject {
    pub id: ObjectId,
    pub size: u64,
    pub checksum: Checksum,
}

impl DataLayer {
    /// 判断一个存储位置上的副本现在读不读得到：接入了，并且没有离线或被下线。
    pub(super) fn availability(&self) -> impl Fn(LocationId) -> bool + '_ {
        let view = self.view.locations();
        move |loc| {
            self.store(loc).is_some()
                && view
                    .iter()
                    .find(|l| l.id == loc)
                    .is_none_or(|l| l.available())
        }
    }

    /// 这个 blob 的各个 object 算数的副本（被隔离的不在其中）。`visible_only` 时只要没被完全
    /// 遮住的 object。
    pub(super) fn blob_replicas(
        &self,
        id: BlobId,
        visible_only: bool,
    ) -> Result<BTreeMap<ObjectId, Vec<ReplicaRow>>, DataError> {
        self.meta.with(|c| {
            let filter = if visible_only {
                "AND o.live_bytes > 0"
            } else {
                ""
            };
            // 先列出 object，没有任何副本记录的也要在结果里。
            let mut out: BTreeMap<ObjectId, Vec<ReplicaRow>> = BTreeMap::new();
            let mut stmt = c.prepare_cached(&format!(
                "SELECT DISTINCT s.object_id FROM slice s
                 JOIN object o ON o.object_id = s.object_id
                 WHERE s.blob_id=?1 {filter}"
            ))?;
            let rows = stmt.query_map(params![id.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
            for row in rows {
                out.insert(ObjectId(to16(row?)?), Vec::new());
            }
            let mut stmt = c.prepare_cached(
                "SELECT r.object_id, r.location_id, r.expire_at, r.verified_at, r.fallback,
                        r.key_id
                 FROM replica r
                 WHERE r.object_id IN (SELECT object_id FROM slice WHERE blob_id=?1)
                   AND r.quarantined_at IS NULL
                 ORDER BY r.object_id, r.location_id",
            )?;
            let rows = stmt.query_map(params![id.0.as_slice()], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, bool>(4)?,
                    crate::keys::key_at(r, 5)?,
                ))
            })?;
            for row in rows {
                let (object, loc, expire, verified, fallback, key) = row?;
                if let Some(list) = out.get_mut(&ObjectId(to16(object)?)) {
                    list.push(ReplicaRow {
                        loc: LocationId(to16(loc)?),
                        cache: expire.is_some(),
                        fallback,
                        placed_at: expire.filter(|_| fallback).map(|e| e as u64),
                        verified_at: verified.map(|v| v as u64),
                        key,
                    });
                }
            }
            Ok(out)
        })
    }

    /// 这个 blob 的各个 object 被隔离的副本；没有的 object 不在结果里。
    pub(super) fn blob_quarantined(
        &self,
        id: BlobId,
    ) -> Result<BTreeMap<ObjectId, Vec<QuarantinedReplica>>, DataError> {
        self.meta.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT r.object_id, r.location_id, r.quarantined_at, r.quarantine_reason
                 FROM replica r
                 WHERE r.object_id IN (SELECT object_id FROM slice WHERE blob_id=?1)
                   AND r.quarantined_at IS NOT NULL
                 ORDER BY r.object_id, r.location_id",
            )?;
            let rows = stmt.query_map(params![id.0.as_slice()], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?;
            let mut out: BTreeMap<ObjectId, Vec<QuarantinedReplica>> = BTreeMap::new();
            for row in rows {
                let (object, loc, at, reason) = row?;
                out.entry(ObjectId(to16(object)?))
                    .or_default()
                    .push(QuarantinedReplica {
                        location: LocationId(to16(loc)?),
                        reason: super::quarantine::reason_of(reason.as_deref())?,
                        at: at as u64,
                    });
            }
            Ok(out)
        })
    }

    /// 一个 blob 的长度和它的全部 slice，按 tile 分组。blob 不存在或正在删除时报错。
    pub(super) fn blob_rows(
        &self,
        id: BlobId,
    ) -> Result<(u64, BTreeMap<u64, Vec<SliceRow>>), DataError> {
        self.meta.with(|c| {
            let length: i64 = c
                .query_row(
                    "SELECT length FROM blob WHERE blob_id=?1 AND delete_started_at IS NULL",
                    params![id.0.as_slice()],
                    |r| r.get(0),
                )
                .map_err(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => DataError::BlobNotFound,
                    e => e.into(),
                })?;
            let mut stmt = c.prepare(
                "SELECT s.tile_idx, s.blob_offset, s.length, s.object_offset, s.seq, s.object_id,
                        o.checksum, o.stored_size, o.size, o.codec
                 FROM slice s JOIN object o ON o.object_id = s.object_id
                 WHERE s.blob_id=?1 ORDER BY s.tile_idx",
            )?;
            let rows = stmt.query_map(params![id.0.as_slice()], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Vec<u8>>(5)?,
                    r.get::<_, Checksum>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, Codec>(9)?,
                ))
            })?;
            let mut by_tile: BTreeMap<u64, Vec<SliceRow>> = BTreeMap::new();
            for row in rows {
                let (tile, bo, len, oo, seq, oid, checksum, stored, size, codec) = row?;
                by_tile.entry(tile as u64).or_default().push(SliceRow {
                    blob_offset: bo as u64,
                    length: len as u64,
                    object_offset: oo as u64,
                    seq: seq as u64,
                    object_id: ObjectId(to16(oid)?),
                    checksum,
                    stored_size: stored as u64,
                    size: size as u64,
                    codec,
                    locations: Vec::new(),
                    quarantined: BTreeSet::new(),
                });
            }
            Ok((length as u64, by_tile))
        })
    }

    /// 每个写过的 tile 里读得到的（没被完全遮住的）object，连同核对用的大小和校验和。
    pub(super) fn visible_objects(
        &self,
        id: BlobId,
    ) -> Result<(u64, BTreeMap<u64, Vec<VisibleObject>>), DataError> {
        let tile_size = self.tile_size;
        let (length, by_tile) = self.blob_rows(id)?;
        let mut out = BTreeMap::new();
        for (index, rows) in by_tile {
            let (start, end) = (index * tile_size, (index + 1) * tile_size);
            let spans: Vec<_> = rows.iter().map(SliceRow::span).collect();
            let mut list: Vec<VisibleObject> = Vec::new();
            for seg in resolve(&spans, start, end) {
                let row = &rows[seg.slice];
                if !list.iter().any(|o| o.id == row.object_id) {
                    list.push(VisibleObject {
                        id: row.object_id,
                        size: row.stored_size,
                        checksum: row.checksum,
                    });
                }
            }
            out.insert(index, list);
        }
        Ok((length, out))
    }

    /// blob 的存储结构概况：每个写过的 tile 有几个 slice、读不读得到、要不要整理。
    pub fn blob_structure(&self, id: BlobId) -> Result<BlobStructure, DataError> {
        let tile_size = self.tile_size;
        let (length, by_tile) = self.blob_rows(id)?;
        let replicas = self.blob_replicas(id, false)?;
        let available = self.availability();
        let readable_object = |object: &ObjectId| {
            replicas
                .get(object)
                .is_some_and(|list| list.iter().any(|r| available(r.loc)))
        };
        let mut tiles = Vec::with_capacity(by_tile.len());
        let sizes: HashMap<ObjectId, (u64, u64)> = by_tile
            .values()
            .flatten()
            .map(|r| (r.object_id, (r.size, r.stored_size)))
            .collect();
        let (object_bytes, stored_bytes) = sizes
            .values()
            .fold((0, 0), |a, (size, stored)| (a.0 + size, a.1 + stored));
        for (index, rows) in by_tile {
            let (start, end) = (index * tile_size, (index + 1) * tile_size);
            let spans: Vec<_> = rows.iter().map(SliceRow::span).collect();
            let visible: BTreeSet<ObjectId> = resolve(&spans, start, end)
                .iter()
                .map(|seg| rows[seg.slice].object_id)
                .collect();
            let readable = visible.iter().filter(|o| readable_object(o)).count();
            let shape = tile_shape(&rows, start, end, &self.options);
            tiles.push(TileSummary {
                index,
                slice_count: rows.len(),
                readable: Readable::of(readable, visible.len()),
                needs_compaction: shape.triggered && shape.worthwhile,
            });
        }
        Ok(BlobStructure {
            blob: id,
            length,
            object_bytes,
            stored_bytes,
            tile_size,
            max_object_size: self.options.max_object_size,
            compact_slice_threshold: self.options.compact_slice_threshold,
            tiles,
        })
    }

    /// 一个 tile 的细节：slice 的叠层，以及它们指向的 object 和各自的副本。
    pub fn tile_detail(&self, id: BlobId, index: u64) -> Result<TileDetail, DataError> {
        let tile_size = self.tile_size;
        let offset = index * tile_size;
        let (length, rows, live) = self.meta.with(|c| {
            let length: i64 = c
                .query_row(
                    "SELECT length FROM blob WHERE blob_id=?1 AND delete_started_at IS NULL",
                    params![id.0.as_slice()],
                    |r| r.get(0),
                )
                .map_err(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => DataError::BlobNotFound,
                    e => e.into(),
                })?;
            let rows = super::tile_rows(c, id, index)?;
            let mut live: HashMap<ObjectId, u64> = HashMap::new();
            for row in &rows {
                if let std::collections::hash_map::Entry::Vacant(e) = live.entry(row.object_id) {
                    let bytes: i64 = c.query_row(
                        "SELECT live_bytes FROM object WHERE object_id=?1",
                        params![row.object_id.0.as_slice()],
                        |r| r.get(0),
                    )?;
                    e.insert(bytes as u64);
                }
            }
            Ok((length as u64, rows, live))
        })?;
        let replicas = self.blob_replicas(id, false)?;
        let mut quarantined = self.blob_quarantined(id)?;
        let available = self.availability();
        let mut slices: Vec<SliceInfo> = rows
            .iter()
            .map(|r| SliceInfo {
                seq: r.seq,
                start: r.blob_offset - offset,
                length: r.length,
                object: r.object_id,
                object_offset: r.object_offset,
            })
            .collect();
        slices.sort_by_key(|s| s.seq);
        let undecodable = self.undecodable_of(id)?;
        let mut objects: Vec<ObjectDetail> = Vec::new();
        for row in &rows {
            if objects.iter().any(|o| o.id == row.object_id) {
                continue;
            }
            objects.push(ObjectDetail {
                id: row.object_id,
                size: row.size,
                stored_size: row.stored_size,
                codec: row.codec.clone(),
                undecodable: undecodable
                    .iter()
                    .find(|(o, _)| *o == row.object_id)
                    .map(|(_, why)| why.clone()),
                live_bytes: live.get(&row.object_id).copied().unwrap_or(0),
                replicas: replicas
                    .get(&row.object_id)
                    .map(|list| {
                        list.iter()
                            .map(|r| ReplicaInfo {
                                location: r.loc,
                                cache: r.cache,
                                fallback: r.fallback,
                                available: available(r.loc),
                                verified_at: r.verified_at,
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                quarantined: quarantined.remove(&row.object_id).unwrap_or_default(),
            });
        }
        Ok(TileDetail {
            index,
            offset,
            length: length.saturating_sub(offset).min(tile_size),
            slices,
            objects,
        })
    }

    /// blob 的放置状态：预期位置的每个条目达成了没有、副本在哪些存储位置上、读不读得到。
    pub fn placement_status(&self, id: BlobId) -> Result<PlacementStatus, DataError> {
        let replicas = self.blob_replicas(id, true)?;
        // 有被隔离的副本的存储位置上不能再放那个 object 的副本，规划时要知道。
        let no_new: BTreeMap<ObjectId, BTreeSet<LocationId>> = self
            .blob_quarantined(id)?
            .into_iter()
            .map(|(object, list)| (object, list.into_iter().map(|q| q.location).collect()))
            .collect();
        let nowhere = BTreeSet::new();
        let available = self.availability();
        let policy = self.policy.policy_of(id)?;
        let view = self.view();

        // 很多 object 的副本在同一组存储位置上，同样的一组只规划一次。
        type Key = (Vec<LocationId>, BTreeSet<LocationId>);
        let mut plans: HashMap<Key, crate::placement::Plan> = HashMap::new();
        let mut clauses: Vec<ClauseStatus> = Vec::new();
        let mut merge = |p: &crate::placement::Plan, first: bool| {
            for (i, c) in p.clauses.iter().enumerate() {
                let have_available = c.have - c.have_unavailable.min(c.have);
                if first {
                    clauses.push(ClauseStatus {
                        clause: policy.expected_placement[i].clone(),
                        needed: c.needed,
                        have: c.have,
                        available: have_available,
                        no_match: c.no_match,
                        removed: c.removed,
                        spread_key_missing: c.spread_key_missing,
                    });
                } else {
                    let s = &mut clauses[i];
                    s.needed = s.needed.max(c.needed);
                    s.have = s.have.min(c.have);
                    s.available = s.available.min(have_available);
                    s.no_match |= c.no_match;
                    s.removed = s.removed.max(c.removed);
                    s.spread_key_missing |= c.spread_key_missing;
                }
            }
        };

        // (存储位置, 缓存副本, 备用副本) → (object 数, 最早放下的时间)
        let mut at: BTreeMap<(LocationId, bool, bool), (usize, Option<u64>)> = BTreeMap::new();
        let mut unreadable_at: BTreeSet<LocationId> = BTreeSet::new();
        let (mut unreadable, mut cache_only, mut protected) = (0usize, 0usize, 0usize);
        let mut on_fallback = 0usize;
        // 有备用副本、去掉备用副本就不够保底份数的 object：它们缺的那几份能放到哪些存储位置
        // 之外（已有副本的、有被隔离的副本的）。
        let mut short: Vec<(BTreeSet<LocationId>, BTreeSet<LocationId>)> = Vec::new();
        // 保底份数按所有存储位置的标签分组，不只是已接入的。
        let all = self.view.locations();
        let min = &policy.min_copies;
        let need = min.required();
        // 最差的 object 有几份、其中几份靠缓存副本。
        let mut worst: Option<(usize, usize)> = None;
        let mut first = true;
        for (object, list) in &replicas {
            let (have, cache) =
                MinCopiesStatus::count(min, &all, list.iter().map(|r| (r.loc, r.cache)));
            if worst
                .is_none_or(|(h, c)| (have, std::cmp::Reverse(cache)) < (h, std::cmp::Reverse(c)))
            {
                worst = Some((have, cache));
            }
            if cache > 0 && have - cache < need {
                protected += 1;
            }
            let mut durable: Vec<LocationId> =
                list.iter().filter(|r| !r.cache).map(|r| r.loc).collect();
            durable.sort();
            let avoid = no_new.get(object).unwrap_or(&nowhere);
            let p =
                plans
                    .entry((durable, avoid.clone()))
                    .or_insert_with_key(|(existing, avoid)| {
                        plan_avoiding(&policy, &view, existing, avoid)
                    });
            merge(p, first);
            first = false;
            for r in list {
                let e = at.entry((r.loc, r.cache, r.fallback)).or_default();
                e.0 += 1;
                e.1 = match (e.1, r.placed_at) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            }
            if list.iter().any(|r| r.fallback) {
                on_fallback += 1;
                let kept = list.iter().filter(|r| !r.fallback).map(|r| r.loc);
                if min.count(&all, kept) < need {
                    short.push((list.iter().map(|r| r.loc).collect(), avoid.clone()));
                }
            }
            if !list.iter().any(|r| available(r.loc)) {
                unreadable += 1;
                unreadable_at.extend(list.iter().map(|r| r.loc));
            }
            if !list.is_empty() && list.iter().all(|r| r.cache) {
                cache_only += 1;
            }
        }
        if replicas.is_empty() {
            // 没有数据：没有东西要放，各条目算已达成。
            let p = plan(&policy, &view, &[]);
            merge(&p, true);
            for c in &mut clauses {
                c.have = c.needed;
                c.available = c.needed;
            }
        }
        Ok(PlacementStatus {
            object_count: replicas.len(),
            undecodable_object_count: self.undecodable_in(id)?,
            clauses,
            // 没有数据：没有东西要保，算已达成。
            min_copies: {
                let (have, cache) = worst.unwrap_or((need, 0));
                MinCopiesStatus {
                    required: need,
                    count_by: min.count_by.clone(),
                    have,
                    cache,
                }
            },
            replicas: at
                .into_iter()
                .map(
                    |((location, cache, fallback), (object_count, placed_at))| ReplicaLocation {
                        location,
                        cache,
                        fallback,
                        placed_at,
                        available: available(location),
                        object_count,
                    },
                )
                .collect(),
            readable: Readable::of(replicas.len() - unreadable, replicas.len()),
            unreadable_object_count: unreadable,
            unreadable_at: unreadable_at.into_iter().collect(),
            cache_only_object_count: cache_only,
            protected_cache_object_count: protected,
            fallback_object_count: on_fallback,
            fallback_reason: (on_fallback > 0).then(|| self.fallback_reason(&policy, &all, &short)),
        })
    }

    /// 为什么有副本放在备用存储位置上：按配置凑不够；或者列出预期位置和写缓存里现在
    /// 放不下新副本、而还缺副本的 object 本来可以放过去的存储位置；都不是时备用副本等着淘汰。
    ///
    /// `short` 是去掉备用副本就不够保底份数的 object，各带已有副本的存储位置和有被隔离的
    /// 副本的存储位置。排空中的存储位置不列：它们本来就不在规划里，因为排空才凑不够时
    /// 按配置就凑不够。
    fn fallback_reason(
        &self,
        policy: &crate::placement::Policy,
        all: &[LocationInfo],
        short: &[(BTreeSet<LocationId>, BTreeSet<LocationId>)],
    ) -> FallbackReason {
        let need = policy.min_copies.required();
        if write_targets(policy, &by_configuration(all)).reachable < need {
            return FallbackReason::ByConfiguration;
        }
        let cache: &[_] = policy
            .write
            .cache
            .as_ref()
            .map_or(&[], |spec| &spec.clauses);
        let blocked: Vec<LocationId> = all
            .iter()
            .filter(|l| {
                l.participates()
                    && policy
                        .expected_placement
                        .iter()
                        .chain(cache)
                        .any(|c| c.selector.matches(l))
                    && short.iter().any(|(holding, avoid)| {
                        avoid.contains(&l.id)
                            || (!holding.contains(&l.id)
                                && (!l.writable() || self.store(l.id).is_none()))
                    })
            })
            .map(|l| l.id)
            .collect();
        if blocked.is_empty() {
            FallbackReason::Settled
        } else {
            FallbackReason::Unavailable(blocked)
        }
    }
}
