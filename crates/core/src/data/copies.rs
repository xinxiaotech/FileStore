//! 一份副本在存储位置上的样子：加密的存储位置上，写之前加密、读之后解开（见加密设计）。
//!
//! 数据层别的地方只和解开之后的字节打交道（压缩过的仍是压缩过的），校验和、大小都说的是它们。加密的
//! 副本在存储位置上的名字和用的密钥有关（[`KeyId::stored_name`]），所以碰存储位置上的文件都要经过
//! 这里：[`DataLayer::copy_at`] 给出“这个存储位置、这把密钥”的读写。

use std::sync::Arc;

use rusqlite::{OptionalExtension, params};

use super::{Checksum, DataError, DataLayer, is_intact, ts};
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

    /// 从设备上读 `loc` 上用 `key` 的那一份，解开，不核对。密钥打不开、那个名字下又没有文件的，是“不存在”：
    /// 有没有不用密钥也看得到（驱动没有只问有没有的操作，所以要整份读一遍）。
    pub(super) fn read_copy(
        &self,
        object: ObjectId,
        loc: LocationId,
        key: KeyId,
    ) -> Result<Vec<u8>, CopyError> {
        let no_key = match self.copy_at(loc, key) {
            Ok(c) => return c.get_from_device(object),
            Err(e @ StorageError::NoKey(_)) => e,
            Err(e) => return Err(e.into()),
        };
        let store = self.store(loc).ok_or(StorageError::Unavailable)?;
        match store.get(key.stored_name(object)) {
            Err(e @ StorageError::NotFound) => Err(e.into()),
            _ => Err(no_key.into()),
        }
    }

    /// 记录说的那一份在盘上哪里，见 [`ObjectStore::position`]。
    pub(super) fn position_of(&self, object: ObjectId, loc: LocationId) -> Option<u64> {
        let key = self.recorded_key(object, loc).ok()??;
        self.store(loc)?.position(key.stored_name(object))
    }

    /// `loc` 上可能有这个 object 的名字：这里用过的每把密钥的，新的在前，再是没有加密的。
    fn possible_keys(&self, loc: LocationId) -> Result<Vec<KeyId>, DataError> {
        self.meta.with(|c| {
            let mut st = c.prepare_cached(
                "SELECT key_id FROM data_key WHERE location_id=?1 ORDER BY created_at DESC",
            )?;
            let rows = st.query_map([loc.0.as_slice()], |r| key_at(r, 0))?;
            let mut keys: Vec<KeyId> = rows.collect::<Result<_, _>>()?;
            keys.push(KeyId::PLAIN);
            Ok(keys)
        })
    }

    /// 在 `loc` 上按可能的名字（`but` 的除外）找这个 object，返回内容和它用的密钥。记录说的密钥不一定是
    /// 文件用着的：元数据库和盘不是同一个时候的，副本在两者之间重写过。内容对得上就是它，用什么密钥、
    /// 谁放的都一样；该用别的密钥的，之后重写。
    ///
    /// 没有找到、又有一个名字说不准（有文件，密钥打不开，或者读的时候出错）时，返回那个错误：说明不了没有。
    pub(super) fn find_copy(
        &self,
        object: ObjectId,
        loc: LocationId,
        but: Option<KeyId>,
        (size, checksum): (u64, Checksum),
    ) -> Result<Option<(Vec<u8>, KeyId)>, StorageError> {
        let keys = self
            .possible_keys(loc)
            .map_err(|e| StorageError::Transient(e.to_string()))?;
        let mut unsure = None;
        for key in keys.into_iter().filter(|k| Some(*k) != but) {
            match self.read_copy(object, loc, key) {
                Ok(d) if is_intact(&d, size, checksum) => return Ok(Some((d, key))),
                Ok(_) | Err(CopyError::Damaged | CopyError::Storage(StorageError::NotFound)) => {}
                Err(CopyError::Storage(e @ StorageError::NoKey(_))) => unsure = Some(e),
                Err(CopyError::Storage(e)) => return Err(e),
            }
        }
        unsure.map_or(Ok(None), Err)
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
    /// 登记；回收已经在删它、记录已经变了时不改，返回假。原来记着的那个文件还在、但是坏了或者
    /// 打不开的（`left`），登记成待删除：删之前回收再读一遍现在的这份。
    pub(super) fn correct_key(
        &self,
        object: ObjectId,
        loc: LocationId,
        was: KeyId,
        now: KeyId,
        left: bool,
    ) -> Result<bool, DataError> {
        let due = ts(self.clock.now().plus(self.options.reclaim_grace));
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let key = params![object.0.as_slice(), loc.0.as_slice(), now.0.as_slice()];
            let claimed: Option<bool> = tx
                .query_row(
                    "SELECT claimed FROM reclaim_queue WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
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
                    "DELETE FROM reclaim_queue WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                    key,
                )?;
                if left {
                    super::queue_delete(&tx, object, loc, was, due, None)?;
                }
            }
            tx.commit()?;
            Ok(n > 0)
        })
    }
}
