//! 存下的字节完好、却解不开的 object（见 `codec` 模块）：不是哪份副本坏了，不隔离，单独记下、报告。
//!
//! 读取和各种检查发现时记在 object 上（`object.undecodable`，内容是原因），文件的状态由此看得出来；之后
//! 又解得开（换了认得它的版本、元数据库改对了）时去掉。检查读到一个 object 的第一份无误的副本时
//! 顺便解一遍，别的副本一模一样，不用再解。

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};

use super::{BlobId, Codec, DataError, DataLayer, codec, to16};
use crate::storage::ObjectId;

/// 解不开的 object，和原因。
pub type Undecodable = (ObjectId, String);

/// 一次运行里发现过的，和还没有说出去的。
#[derive(Default)]
pub(crate) struct Noted {
    seen: BTreeSet<ObjectId>,
    news: Vec<Undecodable>,
}

/// 一次检查里解过的 object。
#[derive(Default)]
pub(super) struct Decoded {
    done: BTreeSet<ObjectId>,
    pub bad: Vec<Undecodable>,
}

impl Decoded {
    /// `stored` 是 object 的一份通过核对的副本；这次检查里还没有解过就解一遍。
    pub fn check(&mut self, layer: &DataLayer, object: ObjectId, stored: Vec<u8>) {
        if self.done.insert(object)
            && let Some(why) = layer.check_decoding(object, stored)
        {
            self.bad.push((object, why));
        }
    }
}

impl DataLayer {
    /// 看一份通过核对的副本解不解得开，记下结果；解不开时返回原因。元数据库读不出来时不下结论。
    fn check_decoding(&self, object: ObjectId, stored: Vec<u8>) -> Option<String> {
        let row: Option<(i64, Codec)> = self
            .meta
            .with(|c| {
                Ok(
                    c.prepare_cached("SELECT size, codec FROM object WHERE object_id=?1")?
                        .query_row([object.0.as_slice()], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?,
                )
            })
            .ok()?;
        let (size, codec) = row?;
        let why = codec::decode(stored, &codec, size as u64).err();
        self.note_decoding(object, why.as_deref());
        why
    }

    /// 记下 `object` 解不开的原因，或者（`None`）解得开了。记不进元数据库的下次再说。
    pub(super) fn note_decoding(&self, object: ObjectId, why: Option<&str>) {
        let _ = self.meta.with(|c| {
            let now: Option<Option<String>> = c
                .prepare_cached("SELECT undecodable FROM object WHERE object_id=?1")?
                .query_row([object.0.as_slice()], |r| r.get(0))
                .optional()?;
            if now.is_some_and(|n| n.as_deref() != why) {
                c.execute(
                    "UPDATE object SET undecodable=?1 WHERE object_id=?2",
                    params![why, object.0.as_slice()],
                )?;
            }
            Ok(())
        });
        let mut noted = self.undecodable.lock().unwrap();
        match why {
            Some(why) if noted.seen.insert(object) => noted.news.push((object, why.into())),
            Some(_) => {}
            None => _ = noted.seen.remove(&object),
        }
    }

    /// 取走新发现的解不开的 object，连同所属的 blob：每个在一次运行里只给一次（解得开过又解不开的除外），
    /// 由常驻进程写进日志。
    pub fn take_undecodable_news(&self) -> Vec<(Option<BlobId>, Undecodable)> {
        let news = std::mem::take(&mut self.undecodable.lock().unwrap().news);
        let blob = |o: ObjectId| self.object_info(o).ok().flatten().map(|i| i.blob);
        news.into_iter().map(|n| (blob(n.0), n)).collect()
    }

    /// 一个 blob 里读得到的部分有几个 object 解不开。
    pub(super) fn undecodable_in(&self, id: BlobId) -> Result<usize, DataError> {
        self.meta.with(|c| {
            let n: i64 = c
                .prepare_cached(
                    "SELECT COUNT(DISTINCT o.object_id)
                     FROM object o INDEXED BY object_undecodable
                     CROSS JOIN slice s ON s.object_id = o.object_id
                     WHERE o.undecodable IS NOT NULL AND o.live_bytes > 0 AND s.blob_id = ?1",
                )?
                .query_row([id.0.as_slice()], |r| r.get(0))?;
            Ok(n as usize)
        })
    }

    /// 一个 blob 里记着解不开的 object 和原因。
    pub(super) fn undecodable_of(&self, id: BlobId) -> Result<Vec<Undecodable>, DataError> {
        self.meta.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT DISTINCT o.object_id, o.undecodable
                 FROM object o INDEXED BY object_undecodable
                 CROSS JOIN slice s ON s.object_id = o.object_id
                 WHERE o.undecodable IS NOT NULL AND s.blob_id = ?1",
            )?;
            let mut rows = stmt.query([id.0.as_slice()])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push((ObjectId(to16(r.get(0)?)?), r.get(1)?));
            }
            Ok(out)
        })
    }
}

/// 现在记着解不开的 object 有几个。
pub fn undecodable_count(meta: &crate::meta::Meta) -> Result<u64, DataError> {
    meta.with(|c| {
        let n: i64 = c
            .prepare_cached("SELECT COUNT(*) FROM object WHERE undecodable IS NOT NULL")?
            .query_row([], |r| r.get(0))?;
        Ok(n as u64)
    })
}
