//! 一份副本在存储位置上的样子：加密的存储位置上，写之前加密、读之后解开（见加密设计）。
//!
//! 数据层别的地方只和解开之后的字节打交道（压缩过的仍是压缩过的），校验和、大小都说的是它们。加密的
//! 副本在存储位置上的名字和用的密钥有关（[`KeyId::stored_name`]），所以碰存储位置上的文件都要经过
//! 这里：[`DataLayer::copy_at`] 给出“这个存储位置、这把密钥”的读写。

use std::sync::Arc;

use rusqlite::{OptionalExtension, params};

use super::{Checksum, DataError, DataLayer, is_intact};
use crate::keys::{DataKey, KeyId, key_at};
use crate::storage::{LocationId, ObjectId, ObjectStore, StorageError};

/// 按一把密钥读写一个存储位置上的副本。
#[derive(Clone)]
pub(crate) struct Copies {
    store: Arc<dyn ObjectStore>,
    /// 没有时是不加密的。
    key: Option<Arc<DataKey>>,
}

/// 读一份副本没有读出内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyError {
    /// 读出来了，但解不开：内容坏了，或者不是这份副本。
    Damaged,
    Storage(StorageError),
}

impl From<StorageError> for CopyError {
    fn from(e: StorageError) -> Self {
        CopyError::Storage(e)
    }
}

impl Copies {
    fn name(&self, object: ObjectId) -> ObjectId {
        match &self.key {
            Some(k) => k.id.stored_name(object),
            None => object,
        }
    }

    pub fn put(&self, object: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        match &self.key {
            Some(k) => self.store.put(self.name(object), &k.seal(object, data)),
            None => self.store.put(object, data),
        }
    }

    fn opened(&self, object: ObjectId, copy: Vec<u8>) -> Result<Vec<u8>, CopyError> {
        match &self.key {
            Some(k) => k.open(object, copy).map_err(|_| CopyError::Damaged),
            None => Ok(copy),
        }
    }

    pub fn get(&self, object: ObjectId) -> Result<Vec<u8>, CopyError> {
        let copy = self.store.get(self.name(object))?;
        self.opened(object, copy)
    }

    /// 同 [`Self::get`]，真的从设备上读。
    pub fn get_from_device(&self, object: ObjectId) -> Result<Vec<u8>, CopyError> {
        let copy = self.store.get_from_device(self.name(object))?;
        self.opened(object, copy)
    }

    pub fn drop_cache(&self, object: ObjectId) -> bool {
        self.store.drop_cache(self.name(object)) || self.store.network()
    }
}

/// 删除文件只要名字，不要密钥：密钥打不开时照样能回收。
pub(super) fn delete_copy(
    store: &dyn ObjectStore,
    object: ObjectId,
    key: KeyId,
) -> Result<(), StorageError> {
    store.delete(key.stored_name(object))
}

impl DataLayer {
    /// 按 `key` 读写 `loc` 上的副本；没有接入是“不可用”，密钥打不开是“没有密钥”。
    pub(super) fn copy_at(&self, loc: LocationId, key: KeyId) -> Result<Copies, StorageError> {
        let store = self.store(loc).ok_or(StorageError::Unavailable)?;
        let key = match key.is_plain() {
            true => None,
            false => Some(
                self.meta
                    .data_key(loc, key)
                    .map_err(|e| StorageError::NoKey(e.to_string()))?,
            ),
        };
        Ok(Copies { store, key })
    }

    /// `loc` 上可能有这个 object 的别的名字：元数据库和盘不是同一个时候的，副本在两者之间重写过，记着的
    /// 密钥就不是文件用着的。`loc` 从来没有加密过时没有别的名字。
    ///
    /// 没有加密的名字只在还没有查过它的时候算：没有加密的文件谁都写得出大小和校验和一样的，平常只有
    /// 记录说它没有加密才接受（见加密设计的“谁能改内容”）。用泄露了的密钥加密的别人也写得出来：换完
    /// 之后就不找了。
    fn other_keys(&self, loc: LocationId, but: KeyId) -> Result<Vec<KeyId>, DataError> {
        let mut keys: Vec<KeyId> = self.meta.with(|c| {
            let differ = crate::unchecked::may_differ(c, loc)?;
            let leaked = differ || crate::encryption::leak(c)?.is_some();
            let mut st = c.prepare_cached(
                "SELECT key_id FROM data_key WHERE location_id=?1 AND (leaked=0 OR ?2)
                 ORDER BY created_at DESC",
            )?;
            let rows = st.query_map(params![loc.0.as_slice(), leaked], |r| key_at(r, 0))?;
            let mut keys: Vec<KeyId> = rows.collect::<Result<_, _>>()?;
            if !keys.is_empty() && differ {
                keys.push(KeyId::PLAIN);
            }
            Ok(keys)
        })?;
        keys.retain(|k| *k != but);
        Ok(keys)
    }

    /// 记着的名字下没有时，用这个存储位置别的密钥的名字找：找到内容对得上的，返回内容和它用的密钥。
    /// 哪个名字读的时候出了“不存在”以外的错，返回那个错误：说明不了有没有。有的密钥打不开的，别的都看过、都
    /// 没有才这么说。
    pub(super) fn find_under_other_keys(
        &self,
        object: ObjectId,
        loc: LocationId,
        but: KeyId,
        (size, checksum): (u64, Checksum),
    ) -> Result<Option<(Vec<u8>, KeyId)>, StorageError> {
        let keys = self
            .other_keys(loc, but)
            .map_err(|e| StorageError::Transient(e.to_string()))?;
        let mut no_key = None;
        for key in keys {
            let copies = match self.copy_at(loc, key) {
                Err(e @ StorageError::NoKey(_)) => {
                    no_key = Some(e);
                    continue;
                }
                c => c?,
            };
            match copies.get_from_device(object) {
                Ok(d) if is_intact(&d, size, checksum) => return Ok(Some((d, key))),
                Ok(_) | Err(CopyError::Damaged | CopyError::Storage(StorageError::NotFound)) => {}
                Err(CopyError::Storage(e)) => return Err(e),
            }
        }
        no_key.map_or(Ok(None), Err)
    }

    /// 记着的那份坏了时，别的密钥的名字下有没有好的也看看：只在还没有查过 `loc` 的时候。
    pub(super) fn look_beside_damaged(&self, loc: LocationId) -> bool {
        let differ = self.meta.with(|c| crate::unchecked::may_differ(c, loc));
        differ.unwrap_or(false)
    }

    /// 副本记录里这份副本用的密钥；没有记录时是 `None`。
    pub(super) fn recorded_key(
        &self,
        object: ObjectId,
        loc: LocationId,
    ) -> Result<Option<KeyId>, DataError> {
        self.meta.with(|c| {
            Ok(c.prepare_cached(
                "SELECT key_id FROM replica WHERE object_id=?1 AND location_id=?2",
            )?
            .query_row(params![object.0.as_slice(), loc.0.as_slice()], |r| {
                key_at(r, 0)
            })
            .optional()?)
        })
    }

    /// 这份副本其实是用 `now` 加密的（内容核对过）：把记录从 `was` 改过来。那个文件登记着待删除的，撤销
    /// 登记；回收已经在删它、记录已经变了时不改，返回假。
    pub(super) fn correct_key(
        &self,
        object: ObjectId,
        loc: LocationId,
        was: KeyId,
        now: KeyId,
    ) -> Result<bool, DataError> {
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let key = params![object.0.as_slice(), loc.0.as_slice(), now.0.as_slice()];
            let claimed: Option<bool> = tx
                .query_row(
                    "SELECT claimed FROM gc_queue WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                    key,
                    |r| r.get(0),
                )
                .optional()?;
            if claimed == Some(true) {
                return Ok(false);
            }
            let n = tx.execute(
                "UPDATE replica SET key_id=?3 WHERE object_id=?1 AND location_id=?2 AND key_id=?4",
                params![
                    object.0.as_slice(),
                    loc.0.as_slice(),
                    now.0.as_slice(),
                    was.0.as_slice()
                ],
            )?;
            if n > 0 {
                super::rewrite::unsettle(&tx, loc)?;
                tx.execute(
                    "DELETE FROM gc_queue WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                    key,
                )?;
            }
            tx.commit()?;
            Ok(n > 0)
        })
    }
}
