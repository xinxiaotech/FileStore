//! 每个文件的策略：数据层对每个 blob 问一次，这里找到用它的文件（inode）、读出文件标签，
//! 按绑定的顺序求出策略。没有标签的文件、没有文件的 blob 用文件系统级设置。

use std::sync::{Arc, Mutex};

use rusqlite::{OptionalExtension, params};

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

    /// 这个 blob 所属文件的标签（没有文件时是空的）和当前的整套设置，在同一次读里取出。
    fn read(&self, blob: BlobId) -> Result<(Tags, Arc<PolicyConfig>), DataError> {
        self.meta.with(|c| {
            let version = policy_store::version(c)?;
            let hit = self
                .cached
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(v, _)| *v == version)
                .map(|(_, config)| config.clone());
            let config = match hit {
                Some(config) => config,
                None => {
                    let config = Arc::new(policy_store::load_config(c)?);
                    *self.cached.lock().unwrap() = Some((version, config.clone()));
                    config
                }
            };
            // 一个 blob 只属于一个 inode；硬链接是同一个 inode，标签也是同一组。
            let ino: Option<i64> = c
                .query_row(
                    "SELECT ino FROM inode WHERE blob_id=?1 ORDER BY ino LIMIT 1",
                    params![blob.0.to_vec()],
                    |r| r.get(0),
                )
                .optional()?;
            let mut tags = Tags::new();
            if let Some(ino) = ino {
                let mut st = c.prepare_cached("SELECT key, value FROM file_tag WHERE ino=?1")?;
                let rows = st.query_map(params![ino], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                for row in rows {
                    let (k, v) = row?;
                    tags.insert(k, v);
                }
            }
            Ok((tags, config))
        })
    }
}

impl PolicyProvider for TagPolicy {
    fn policy_of(&self, blob: BlobId) -> Result<Policy, DataError> {
        let (tags, config) = self.read(blob)?;
        Ok(config.resolve(&tags)?.policy)
    }
}
