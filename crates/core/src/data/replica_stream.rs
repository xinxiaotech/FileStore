//! 按 object id 的先后读出全部 object 的副本：副本很多时，每个 object 查一次太慢。

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};

use super::{DataError, ObjectReplicas, Replica, to16};
use crate::storage::{LocationId, ObjectId};

pub(crate) fn id_at(r: &rusqlite::Row<'_>, at: usize) -> Result<[u8; 16], DataError> {
    let bytes = r.get_ref(at)?.as_blob().map_err(rusqlite::Error::from)?;
    to16(bytes.to_vec())
}

/// 按 object id 的先后读出全部副本记录，和 object 一起往前走：每个 object 查一次太慢。
pub(crate) struct ReplicaStream<'c> {
    replicas: rusqlite::Statement<'c>,
    held: BTreeMap<ObjectId, BTreeSet<LocationId>>,
}

pub(crate) struct ReplicaRows<'s> {
    rows: rusqlite::Rows<'s>,
    held: &'s BTreeMap<ObjectId, BTreeSet<LocationId>>,
    /// 已经读出、还没轮到的一行。
    next: Option<(ObjectId, Replica, bool, Option<i64>)>,
    /// 最近一次 [`Self::of`] 给出的各份算数的副本的最后核对时间，先后一样。
    verified: Vec<Option<i64>>,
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
                "SELECT object_id, location_id, expire_at IS NOT NULL, fallback,
                        quarantined_at IS NOT NULL, verified_at
                 FROM replica ORDER BY +object_id, +location_id",
            )?,
            held,
        })
    }

    pub(crate) fn start(&mut self) -> Result<ReplicaRows<'_>, DataError> {
        let mut out = ReplicaRows {
            rows: self.replicas.query([])?,
            held: &self.held,
            next: None,
            verified: Vec::new(),
        };
        out.advance()?;
        Ok(out)
    }
}

impl ReplicaRows<'_> {
    fn advance(&mut self) -> Result<(), DataError> {
        self.next = match self.rows.next()? {
            Some(r) => Some((
                ObjectId(id_at(r, 0)?),
                Replica {
                    loc: LocationId(id_at(r, 1)?),
                    cache: r.get(2)?,
                    fallback: r.get(3)?,
                    held: false,
                },
                r.get(4)?,
                r.get(5)?,
            )),
            None => None,
        };
        Ok(())
    }

    /// `object` 的副本，写法和 [`crate::data::replicas_of`] 一样。要按 id 从小到大问。
    pub(crate) fn of(&mut self, object: ObjectId) -> Result<ObjectReplicas, DataError> {
        self.verified.clear();
        let held = self.held.get(&object);
        let mut out = ObjectReplicas {
            any_held: held.is_some(),
            ..Default::default()
        };
        while let Some((id, mut replica, quarantined, verified)) = self.next {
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
}
