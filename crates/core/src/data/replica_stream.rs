//! 按 object id 的先后读出全部 object 的副本：副本很多时，每个 object 查一次太慢。

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};

use crate::check_valid_for::Recent;

use super::{DataError, ObjectReplicas, Replica, to16};
use crate::keys::key_at;
use crate::storage::{LocationId, ObjectId};

pub(crate) fn id_at(r: &rusqlite::Row<'_>, at: usize) -> Result<[u8; 16], DataError> {
    let bytes = r.get_ref(at)?.as_blob().map_err(rusqlite::Error::from)?;
    to16(bytes.to_vec())
}

/// 按 object id 的先后读出全部副本记录，和 object 一起往前走：每个 object 查一次太慢。
pub(crate) struct ReplicaStream<'c> {
    replicas: rusqlite::Statement<'c>,
    held: BTreeMap<ObjectId, BTreeSet<LocationId>>,
    /// 见 [`Self::judging`]。
    recent: Option<(Recent, BTreeSet<LocationId>)>,
}

/// 一行：object、副本、是不是被隔离的、最后核对时间、到期时间。
type Row = (ObjectId, Replica, bool, Option<i64>, Option<i64>);

pub(crate) struct ReplicaRows<'s> {
    rows: rusqlite::Rows<'s>,
    held: &'s BTreeMap<ObjectId, BTreeSet<LocationId>>,
    /// 已经读出、还没轮到的一行。
    next: Option<Row>,
    /// 最近一次 [`Self::of`] 给出的各份算数的副本的最后核对时间、到期时间，先后一样。
    verified: Vec<Option<i64>>,
    expires: Vec<Option<i64>>,
    recent: &'s Option<(Recent, BTreeSet<LocationId>)>,
}

impl<'c> ReplicaStream<'c> {
    pub(crate) fn open(c: &'c Connection) -> Result<Self, DataError> {
        let mut held: BTreeMap<ObjectId, BTreeSet<LocationId>> = BTreeMap::new();
        let mut st = c.prepare("SELECT object_id, location_id FROM repair_held")?;
        let mut rows = st.query(params![])?;
        while let Some(r) = rows.next()? {
            held.entry(ObjectId(id_at(r, 0)?))
                .or_default()
                .insert(LocationId(id_at(r, 1)?));
        }
        Ok(Self {
            replicas: c.prepare(
                "SELECT object_id, location_id, expire_at, fallback,
                        quarantined_at IS NOT NULL, verified_at, key_id
                 FROM replica ORDER BY +object_id, +location_id",
            )?,
            held,
            recent: None,
        })
    }

    /// 另外说出 `at` 这几个存储位置上的副本最近核对过没有（[`Replica::recent`]）；别处的一律说没有。
    /// 只在读不到的存储位置上才有差别，说得越少，副本分布相同的 object 越多。
    pub(crate) fn judging(mut self, recent: Recent, at: BTreeSet<LocationId>) -> Self {
        self.recent = Some((recent, at));
        self
    }

    pub(crate) fn start(&mut self) -> Result<ReplicaRows<'_>, DataError> {
        let mut out = ReplicaRows {
            rows: self.replicas.query([])?,
            held: &self.held,
            next: None,
            verified: Vec::new(),
            expires: Vec::new(),
            recent: &self.recent,
        };
        out.advance()?;
        Ok(out)
    }
}

impl ReplicaRows<'_> {
    fn advance(&mut self) -> Result<(), DataError> {
        self.next = match self.rows.next()? {
            Some(r) => {
                let loc = LocationId(id_at(r, 1)?);
                let (expire, verified): (Option<i64>, _) = (r.get(2)?, r.get(5)?);
                let judged = self.recent.as_ref().filter(|(_, at)| at.contains(&loc));
                let replica = Replica {
                    loc,
                    cache: expire.is_some(),
                    fallback: r.get(3)?,
                    held: false,
                    key: key_at(r, 6)?,
                    recent: judged.is_some_and(|(recent, _)| recent.holds(verified)),
                };
                Some((ObjectId(id_at(r, 0)?), replica, r.get(4)?, verified, expire))
            }
            None => None,
        };
        Ok(())
    }

    /// `object` 的副本，写法和 [`crate::data::replicas_of`] 一样。要按 id 从小到大问。
    pub(crate) fn of(&mut self, object: ObjectId) -> Result<ObjectReplicas, DataError> {
        self.verified.clear();
        self.expires.clear();
        let held = self.held.get(&object);
        let mut out = ObjectReplicas {
            any_held: held.is_some(),
            ..Default::default()
        };
        while let Some((id, mut replica, quarantined, verified, expire)) = self.next {
            if id > object {
                break;
            }
            if id == object {
                if quarantined {
                    out.quarantined.insert(replica.loc);
                } else {
                    replica.held = held.is_some_and(|h| h.contains(&replica.loc));
                    out.counted.push(replica);
                    self.verified.push(verified);
                    self.expires.push(expire);
                }
            }
            self.advance()?;
        }
        Ok(out)
    }

    /// 最近一次 [`Self::of`] 给出的各份算数的副本（`counted`，先后一样）的最后核对时间。
    pub(crate) fn verified(&self) -> &[Option<i64>] {
        &self.verified
    }

    /// 同 [`Self::verified`]，到期时间；持久副本是 `None`。
    pub(crate) fn expires(&self) -> &[Option<i64>] {
        &self.expires
    }
}
