//! 每个文件的策略：数据层对每个 blob 问一次，这里找到用它的文件（inode）、读出文件标签，
//! 按绑定的顺序求出策略。没有标签的文件、没有文件的 blob 用文件系统级设置。

use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};

use crate::data::{BlobId, DataError};
use crate::meta::Meta;
use crate::placement::{Policy, PolicyProvider, Tags};
use crate::policy_store::{self, PolicyConfig};

/// 按文件标签求策略。整套设置放在内存里，设置的版本号变了才重读。
pub struct TagPolicy {
    meta: Arc<Meta>,
    cached: Mutex<Option<(String, Arc<PolicyConfig>)>>,
}

impl TagPolicy {
    pub fn new(meta: Arc<Meta>) -> Self {
        TagPolicy {
            meta,
            cached: Mutex::new(None),
        }
    }

    /// 当前的整套设置。
    fn config(&self, c: &Connection) -> Result<Arc<PolicyConfig>, DataError> {
        let version = policy_store::version(c)?;
        // 读的时候不拿着这把锁。
        let cached = self.cached.lock().unwrap().clone();
        match cached {
            Some((v, config)) if v == version => Ok(config),
            _ => {
                let config = Arc::new(policy_store::load_config(c)?);
                *self.cached.lock().unwrap() = Some((version, config.clone()));
                Ok(config)
            }
        }
    }
}

/// 按 `config`，这个 blob 的策略。和取出 `config` 在同一次读里调用。
fn policy(c: &Connection, config: &PolicyConfig, blob: BlobId) -> Result<Policy, DataError> {
    let mut tags = Tags::new();
    // 没有绑定时标签不起作用，不用去查：数副本时要问很多次。
    if !config.bindings.is_empty() {
        // 一个 blob 只属于一个 inode；硬链接是同一个 inode，标签也是同一组。
        let ino: Option<i64> = c
            .prepare_cached("SELECT ino FROM inode WHERE blob_id=?1 ORDER BY ino LIMIT 1")?
            .query_row(params![blob.0.as_slice()], |r| r.get(0))
            .optional()?;
        if let Some(ino) = ino {
            let mut st = c.prepare_cached("SELECT key, value FROM file_tag WHERE ino=?1")?;
            let rows = st.query_map(params![ino], |r| Ok((r.get(0)?, r.get(1)?)))?;
            for row in rows {
                let (k, v) = row?;
                tags.insert(k, v);
            }
        }
    }
    Ok(config.resolve(&tags)?.policy)
}

impl PolicyProvider for TagPolicy {
    fn policy_of(&self, blob: BlobId) -> Result<Policy, DataError> {
        self.meta.with(|c| policy(c, &*self.config(c)?, blob))
    }

    /// 在只读的连接上读，不和别的操作抢元数据库的锁。
    fn policies_of(
        &self,
        blobs: &[BlobId],
        each: &mut dyn FnMut(BlobId, Policy),
    ) -> Result<(), DataError> {
        self.meta.read(|c| {
            let config = self.config(c)?;
            for &blob in blobs {
                each(blob, policy(c, &config, blob)?);
            }
            Ok(())
        })
    }
}
