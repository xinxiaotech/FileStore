//! 数据层在元数据库里的行：slice、object 的副本、待删除的登记，读出来和写进去的共同部分。

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::resolve::{SliceSpan, resolve};
use super::{BlobId, Checksum, Codec, DataError, repair};
use crate::check_valid_for::Recent;
use crate::keys::{KeyId, key_at};
use crate::storage::{LocationId, ObjectId};

pub(crate) struct SliceRow {
    pub(super) blob_offset: u64,
    pub(super) length: u64,
    pub(super) object_offset: u64,
    pub(super) seq: u64,
    pub(super) object_id: ObjectId,
    pub(super) checksum: Checksum,
    pub(super) stored_size: u64,
    /// 解开之后的大小。
    pub(super) size: u64,
    pub(super) codec: Codec,
    /// 取 slice 列表的同一时刻记下的副本所在的存储位置。读者之后用它读 object，不再查询副本表：
    /// object 被整理替换之后副本记录会立刻删除，但物理文件在宽限期内仍然在。
    /// 被隔离的副本不在其中：读取不用它们。
    pub(super) locations: Vec<Replica>,
    /// 同一时刻有这个 object 被隔离的副本的存储位置：那里不能再放一份。
    pub(super) quarantined: BTreeSet<LocationId>,
}

impl SliceRow {
    /// 符合 `filter`（`s` 是 slice，`o` 是 object）的 slice，连同 object 的校验信息；不查副本。
    pub(super) fn select(
        c: &rusqlite::Connection,
        filter: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<Self>, DataError> {
        let mut stmt = c.prepare_cached(&format!(
            "SELECT s.blob_offset, s.length, s.object_offset, s.seq, s.object_id,
                    o.checksum, o.stored_size, o.size, o.codec
             FROM slice s JOIN object o ON o.object_id = s.object_id
             WHERE {filter}"
        ))?;
        let mut rows = stmt.query(params)?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(Self {
                blob_offset: r.get::<_, i64>(0)? as u64,
                length: r.get::<_, i64>(1)? as u64,
                object_offset: r.get::<_, i64>(2)? as u64,
                seq: r.get::<_, i64>(3)? as u64,
                object_id: ObjectId(to16(r.get(4)?)?),
                checksum: r.get(5)?,
                stored_size: r.get::<_, i64>(6)? as u64,
                size: r.get::<_, i64>(7)? as u64,
                codec: r.get(8)?,
                locations: Vec::new(),
                quarantined: BTreeSet::new(),
            });
        }
        Ok(out)
    }

    /// 同 [`Self::select`]，连同各 object 的副本。
    pub(super) fn select_with_replicas(
        c: &rusqlite::Connection,
        filter: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<Self>, DataError> {
        let mut rows = Self::select(c, filter, params)?;
        for row in &mut rows {
            row.set_replicas(replicas_of(c, row.object_id)?);
        }
        Ok(rows)
    }

    fn set_replicas(&mut self, r: ObjectReplicas) {
        self.locations = r.counted;
        self.quarantined = r.quarantined;
    }

    pub(super) fn span(&self) -> SliceSpan {
        SliceSpan {
            blob_offset: self.blob_offset,
            length: self.length,
            object_offset: self.object_offset,
            seq: self.seq,
        }
    }
}

/// `loc` 上能不能记新的副本：它的记录还在，并且启用过。
///
/// 移除一个存储位置先删掉记录，数据层之后才放开它，视图又缓存着旧的记录：这期间照旧的规划可能还往
/// 那里写。所以登记写入、记下副本的事务里都要再问一次，不行的不记，不够的换别处写。移除在自己的事务里
/// 连待删除记录一起删，之后又不再登记，那里就不会留下没有人处理的登记。
pub(crate) fn takes_replicas(c: &rusqlite::Connection, loc: LocationId) -> Result<bool, DataError> {
    let mut stmt = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM location WHERE location_id=?1 AND desired <> 'pending')",
    )?;
    Ok(stmt.query_row(params![loc.0.as_slice()], |r| r.get(0))?)
}

pub(crate) fn to16(v: Vec<u8>) -> Result<[u8; 16], DataError> {
    v.try_into()
        .map_err(|_| DataError::Meta("id 长度不是 16 字节".into()))
}

pub(super) fn require_blob(tx: &Transaction<'_>, id: BlobId) -> Result<(), DataError> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM blob WHERE blob_id=?1 AND delete_started_at IS NULL",
            params![id.0.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    found.map(|_| ()).ok_or(DataError::BlobNotFound)
}

pub(super) fn object_ids(tx: &Transaction<'_>, id: BlobId) -> Result<Vec<ObjectId>, DataError> {
    let mut stmt = tx.prepare("SELECT DISTINCT object_id FROM slice WHERE blob_id=?1")?;
    let rows = stmt.query_map(params![id.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
    let mut v = Vec::new();
    for row in rows {
        v.push(ObjectId(to16(row?)?));
    }
    Ok(v)
}

/// 按遮蔽关系重新计算该 tile 里每个 object 仍然可见的字节数。
pub(super) fn recompute_live_bytes(
    tx: &Transaction<'_>,
    id: BlobId,
    tile: u64,
    tile_size: u64,
) -> Result<(), DataError> {
    let rows = tile_rows(tx, id, tile)?;
    let spans: Vec<SliceSpan> = rows.iter().map(SliceRow::span).collect();
    let mut live: HashMap<ObjectId, u64> = rows.iter().map(|r| (r.object_id, 0)).collect();
    for seg in resolve(&spans, tile * tile_size, (tile + 1) * tile_size) {
        *live.get_mut(&rows[seg.slice].object_id).unwrap() += seg.len;
    }
    for (oid, bytes) in live {
        tx.execute(
            "UPDATE object SET live_bytes=?1 WHERE object_id=?2",
            params![bytes as i64, oid.0.as_slice()],
        )?;
    }
    Ok(())
}

/// 一个 tile 里的全部 slice，连同所属 object 的校验信息。
pub(super) fn tile_rows(
    c: &rusqlite::Connection,
    id: BlobId,
    tile: u64,
) -> Result<Vec<SliceRow>, DataError> {
    SliceRow::select_with_replicas(
        c,
        "s.blob_id=?1 AND s.tile_idx=?2",
        params![id.0.as_slice(), tile as i64],
    )
}

/// 一份副本：所在存储位置，以及它现在是不是带有效期的缓存副本。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Replica {
    pub loc: LocationId,
    pub cache: bool,
    /// 备用副本（总是缓存副本）。
    pub fallback: bool,
    /// 暂缓修复的（检查发现有问题、因为存储位置暂停了自动修复而没有隔离），或者继续修复之后
    /// 确认丢失的：多半是坏的。
    pub held: bool,
    /// 最近（核对有效期之内）核对过是好的，删别的副本之前不用再读。只在读的时候问了
    /// （见 [`replicas_judged`]）才有，平常是假。
    pub recent: bool,
    /// 用哪把数据密钥加密的。
    pub key: KeyId,
}

/// 一个 object 的副本记录，分成算数的和被隔离的。
///
/// 被隔离的副本不满足持久副本要求的条目、不算进保底份数、读取不用；但它的文件还占着那个存储
/// 位置上这个 object 的名字，所以那里不能再放一份，直到用户删掉它。
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct ObjectReplicas {
    /// 算数的副本（没有被隔离的）。
    pub counted: Vec<Replica>,
    /// 有这个 object 被隔离的副本的存储位置。
    pub quarantined: BTreeSet<LocationId>,
    /// 有没有哪个存储位置记着这个 object 有暂缓修复的或者确认丢失的副本。
    pub any_held: bool,
}

pub(crate) fn replicas_of(
    c: &rusqlite::Connection,
    object: ObjectId,
) -> Result<ObjectReplicas, DataError> {
    replicas_judged(c, object, None)
}

/// 同 [`replicas_of`]，给了 `recent` 时另外说出哪几份最近核对过。只看元数据库里的核对时间，还没有写回
/// 的不知道（见 [`DataLayer::replicas_with_recent`]）。
pub(crate) fn replicas_judged(
    c: &rusqlite::Connection,
    object: ObjectId,
    recent: Option<&Recent>,
) -> Result<ObjectReplicas, DataError> {
    let mut stmt = c.prepare_cached(
        "SELECT location_id, expire_at IS NOT NULL, quarantined_at IS NOT NULL, fallback, verified_at,
                key_id
         FROM replica WHERE object_id=?1 ORDER BY location_id",
    )?;
    let rows = stmt.query_map(params![object.0.as_slice()], |r| {
        Ok((
            r.get::<_, Vec<u8>>(0)?,
            r.get::<_, bool>(1)?,
            r.get::<_, bool>(2)?,
            r.get::<_, bool>(3)?,
            r.get::<_, Option<i64>>(4)?,
            key_at(r, 5)?,
        ))
    })?;
    let held = repair::held_locations(c, object)?;
    let mut out = ObjectReplicas {
        any_held: !held.is_empty(),
        ..ObjectReplicas::default()
    };
    for row in rows {
        let (loc, cache, quarantined, fallback, verified_at, key) = row?;
        let loc = LocationId(to16(loc)?);
        if quarantined {
            out.quarantined.insert(loc);
        } else {
            out.counted.push(Replica {
                loc,
                cache,
                fallback,
                held: held.contains(&loc),
                recent: recent.is_some_and(|r| r.holds(verified_at)),
                key,
            });
        }
    }
    Ok(out)
}

/// 一个 object 算数的副本（不含被隔离的）。
pub(super) fn replica_locations(
    c: &rusqlite::Connection,
    object: ObjectId,
) -> Result<Vec<Replica>, DataError> {
    Ok(replicas_of(c, object)?.counted)
}

/// 记录该 tile 被改动：版本加一，更新最后写入时间。
pub(super) fn bump_tile(
    tx: &Transaction<'_>,
    id: BlobId,
    tile: u64,
    now: i64,
) -> Result<(), DataError> {
    tx.execute(
        "INSERT INTO tile_state(blob_id, tile_idx, version, last_write) VALUES(?1, ?2, 1, ?3)
         ON CONFLICT(blob_id, tile_idx) DO UPDATE SET version = version + 1, last_write = ?3",
        params![id.0.as_slice(), tile as i64, now],
    )?;
    Ok(())
}

/// 用密钥 `key` 存着的这个 object 的文件多大；object 的记录没有了时说不出。
pub(super) fn file_size(
    tx: &Connection,
    object: ObjectId,
    key: KeyId,
) -> Result<Option<i64>, DataError> {
    let stored: Option<i64> = tx
        .query_row(
            "SELECT stored_size FROM object WHERE object_id=?1",
            params![object.0.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(stored.map(|n| n + key.copy_overhead() as i64))
}

/// 一个不再是副本的文件：登记成到 `due` 就删。object 的记录可能随后就没有了，所以这时记下大小。`trusted` 是
/// 用户说了不等的存储位置：到时候它还离线，上面的那份照样算数。
pub(super) fn queue_delete(
    tx: &Connection,
    object: ObjectId,
    loc: LocationId,
    key: KeyId,
    due: i64,
    trusted: Option<LocationId>,
) -> Result<(), DataError> {
    tx.execute(
        "INSERT OR REPLACE INTO reclaim_queue(object_id, location_id, due_at, claimed, key_id, file_size,
                                         trusted)
         VALUES(?1, ?2, ?3, 0, ?4, ?5, ?6)",
        params![
            object.0.as_slice(),
            loc.0.as_slice(),
            due,
            key.0.as_slice(),
            file_size(tx, object, key)?,
            trusted.as_ref().map(|l| l.0.as_slice())
        ],
    )?;
    Ok(())
}

/// 对不再被任何 slice 引用的 object：把它的副本登记到待删除表，并删除 object 和副本记录。
/// 被隔离的副本一样处理：object 没有了，它的文件也就不用再留着。
pub(super) fn release_unreferenced(
    tx: &Transaction<'_>,
    candidates: &[ObjectId],
    due_at: i64,
) -> Result<(), DataError> {
    for oid in candidates {
        let referenced: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM slice WHERE object_id=?1 LIMIT 1",
                params![oid.0.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        if referenced.is_some() {
            continue;
        }
        tx.execute(
            "INSERT OR REPLACE INTO reclaim_queue(object_id, location_id, due_at, claimed, key_id, file_size)
             SELECT r.object_id, r.location_id, ?2, 0, r.key_id,
                    o.stored_size + CASE WHEN r.key_id=?3 THEN 0 ELSE ?4 END
             FROM replica r LEFT JOIN object o ON o.object_id = r.object_id
             WHERE r.object_id=?1",
            params![
                oid.0.as_slice(),
                due_at,
                KeyId::PLAIN.0.as_slice(),
                crate::keys::COPY_OVERHEAD as i64
            ],
        )?;
        tx.execute(
            "DELETE FROM replica WHERE object_id=?1",
            params![oid.0.as_slice()],
        )?;
        tx.execute(
            "DELETE FROM object WHERE object_id=?1",
            params![oid.0.as_slice()],
        )?;
    }
    Ok(())
}
