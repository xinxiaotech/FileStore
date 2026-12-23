//! 被隔离的副本。
//!
//! 隔离是副本记录上的一个状态：修复时给损坏或丢失的副本标上。被隔离的副本不满足预期位置的
//! 条目、不算进保底份数、读取不用，记录和文件都留着，用户确认之后才删除。它的文件还占着
//! 那个存储位置上这个 object 的名字，所以用户删掉它之前，那里不再放这个 object 的新副本。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::params;

use super::{BlobId, DataError, DataLayer, replicas_of, to16, ts};
use crate::placement::{Plan, Policy, plan_avoiding};
use crate::storage::{LocationId, ObjectId};

/// 副本被隔离的原因，存成副本记录里的一个名字。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuarantineReason {
    /// 文件在，内容和记录的大小或校验和对不上。
    Corrupt,
    /// 文件不在。
    Missing,
}

impl QuarantineReason {
    /// 存进元数据库、给接口用的名字。
    pub fn name(self) -> &'static str {
        match self {
            Self::Corrupt => "corrupt",
            Self::Missing => "missing",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "corrupt" => Self::Corrupt,
            "missing" => Self::Missing,
            _ => return None,
        })
    }
}

/// 读副本记录里的隔离原因。认不出的名字是元数据不符合预期。
pub(super) fn reason_of(name: Option<&str>) -> Result<QuarantineReason, DataError> {
    name.and_then(QuarantineReason::parse)
        .ok_or_else(|| DataError::Meta(format!("副本的隔离原因无法识别：{name:?}")))
}

/// 被隔离的副本所属的 object 补齐了没有。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refill {
    /// 要求都已经用别处的副本满足，没有要补的。
    Done,
    /// 还没补齐：调和器会补，或者在等别的存储位置能写。
    Waiting,
    /// 缺的那份只能放在这份被隔离的副本所在的存储位置上：删掉它才能在那里补一份。
    Blocked,
}

impl Refill {
    /// 给接口用的名字。
    pub fn name(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Waiting => "waiting",
            Self::Blocked => "blocked",
        }
    }
}

/// 列表里的一份被隔离的副本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantinedCopy {
    pub object: ObjectId,
    pub location: LocationId,
    /// 所属的 blob；object 没有被引用时没有。
    pub blob: Option<BlobId>,
    /// object 存储的字节数。因为丢失而隔离的没有文件，不占这么多。
    pub size: u64,
    pub reason: QuarantineReason,
    /// 隔离的时间（毫秒）。
    pub at: u64,
    pub refill: Refill,
}

/// 一个存储位置上被隔离的副本。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuarantinedAt {
    pub count: usize,
    /// 其中文件还在的（因为损坏而隔离的）占的字节数。
    pub bytes: u64,
}

/// 全部被隔离的副本的合计：列表只给一部分时，数字仍然是全部的。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuarantineTotals {
    pub count: usize,
    /// 文件还在的（因为损坏而隔离的）占的字节数。
    pub bytes: u64,
    /// 因为丢失而隔离的份数：没有文件，删除时只删记录。
    pub missing_count: usize,
    /// 删掉才能在原处补一份的份数。
    pub blocked_count: usize,
    /// 最晚的一次隔离的时间（毫秒）；没有被隔离的副本时没有。
    pub latest_at: Option<u64>,
    pub by_location: BTreeMap<LocationId, QuarantinedAt>,
}

/// 被隔离的副本的列表：`copies` 最多 `limit` 份，晚隔离的在前；`totals` 是全部的合计。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuarantineList {
    pub totals: QuarantineTotals,
    pub copies: Vec<QuarantinedCopy>,
}

/// 要删除哪些被隔离的副本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuarantineSelection {
    /// 指定的几份。
    These(Vec<(ObjectId, LocationId)>),
    /// 全部，可以限定在一个存储位置上。`until` 给了的话只删这个时间（毫秒）及之前隔离的：
    /// 调用方看到列表之后才隔离的不会被一起删掉。
    All {
        location: Option<LocationId>,
        until: Option<u64>,
    },
}

/// 删除被隔离的副本的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuarantineDeleted {
    /// 删掉的记录数。
    pub count: usize,
    /// 其中文件交给了待删除表的份数（因为损坏而隔离的）；其余只删了记录。
    pub files: usize,
    /// 交给待删除表的文件的字节数。
    pub bytes: u64,
    /// 没有删的份数：它们的 object 已经没有别的好副本的记录，这一份是最后的指望。
    pub kept: usize,
}

/// 规划结果里分配到的份数，每个条目最多算到它需要的份数。
fn assigned(p: &Plan) -> usize {
    p.clauses.iter().map(|c| c.assigned.min(c.needed)).sum()
}

impl DataLayer {
    /// 现在有多少份被隔离的副本。
    pub fn quarantined_count(&self) -> Result<usize, DataError> {
        self.meta.with(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM replica WHERE quarantined_at IS NOT NULL",
                [],
                |r| r.get(0),
            )?;
            Ok(n as usize)
        })
    }

    /// 现在被隔离的副本：合计，以及最晚隔离的 `limit` 份。只读。
    ///
    /// 补齐的情况按当前的策略和存储位置现算：不看被隔离的那份，要求都满足、没有要新增的
    /// 是已补齐；满足不了、而去掉“这个存储位置上不能放”的限制就能多满足一份的，是删掉才能补；
    /// 其余是等待补齐。
    pub fn quarantined_replicas(&self, limit: usize) -> Result<QuarantineList, DataError> {
        // (object, 存储位置, 隔离时间, 原因, 大小, 所属 blob)
        type Row = (
            ObjectId,
            LocationId,
            u64,
            QuarantineReason,
            u64,
            Option<BlobId>,
        );
        // 每个有被隔离副本的 object：算数的持久副本所在的存储位置，有被隔离副本的存储位置。
        type Sets = HashMap<ObjectId, (Vec<LocationId>, BTreeSet<LocationId>)>;
        let (rows, sets): (Vec<Row>, Sets) = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT r.object_id, r.location_id, r.quarantined_at, r.quarantine_reason,
                        o.stored_size,
                        (SELECT s.blob_id FROM slice s WHERE s.object_id = r.object_id LIMIT 1)
                 FROM replica r JOIN object o ON o.object_id = r.object_id
                 WHERE r.quarantined_at IS NOT NULL
                 ORDER BY r.quarantined_at DESC, r.object_id, r.location_id",
            )?;
            let found = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<Vec<u8>>>(5)?,
                ))
            })?;
            let mut rows = Vec::new();
            for row in found {
                let (object, loc, at, reason, size, blob) = row?;
                rows.push((
                    ObjectId(to16(object)?),
                    LocationId(to16(loc)?),
                    at as u64,
                    reason_of(reason.as_deref())?,
                    size as u64,
                    blob.map(to16).transpose()?.map(BlobId),
                ));
            }
            let mut sets: Sets = HashMap::new();
            if !rows.is_empty() {
                let mut stmt = c.prepare(
                    "SELECT object_id, location_id, expire_at IS NOT NULL,
                            quarantined_at IS NOT NULL
                     FROM replica
                     WHERE object_id IN
                           (SELECT object_id FROM replica WHERE quarantined_at IS NOT NULL)
                     ORDER BY object_id, location_id",
                )?;
                let found = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, Vec<u8>>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, bool>(2)?,
                        r.get::<_, bool>(3)?,
                    ))
                })?;
                for row in found {
                    let (object, loc, cache, quarantined) = row?;
                    let entry = sets.entry(ObjectId(to16(object)?)).or_default();
                    let loc = LocationId(to16(loc)?);
                    if quarantined {
                        entry.1.insert(loc);
                    } else if !cache {
                        entry.0.push(loc);
                    }
                }
            }
            Ok((rows, sets))
        })?;

        let view = self.view();
        // 同一个策略下，副本分布相同的 object 结论相同，只规划一次。策略通常只有一个。
        type Key = (Vec<LocationId>, BTreeSet<LocationId>, LocationId);
        let mut memo: Vec<(Policy, HashMap<Key, Refill>)> = Vec::new();
        let mut policies: HashMap<BlobId, usize> = HashMap::new();
        let mut refill_of = |object: ObjectId, loc: LocationId, blob: Option<BlobId>| -> Refill {
            // 没有被引用的 object 等着回收，没有要补的。
            let Some(blob) = blob else {
                return Refill::Done;
            };
            let Some((existing, no_new)) = sets.get(&object) else {
                return Refill::Waiting;
            };
            let slot = match policies.get(&blob) {
                Some(slot) => *slot,
                None => {
                    // 读不出策略时不知道补齐了没有，按等待补齐说。
                    let Ok(policy) = self.policy.policy_of(blob) else {
                        return Refill::Waiting;
                    };
                    let slot = memo
                        .iter()
                        .position(|(p, _)| *p == policy)
                        .unwrap_or_else(|| {
                            memo.push((policy, HashMap::new()));
                            memo.len() - 1
                        });
                    policies.insert(blob, slot);
                    slot
                }
            };
            let (policy, known) = &mut memo[slot];
            *known
                .entry((existing.clone(), no_new.clone(), loc))
                .or_insert_with(|| {
                    let p = plan_avoiding(policy, &view, existing, no_new);
                    if p.full() {
                        return if p.add.is_empty() {
                            Refill::Done
                        } else {
                            Refill::Waiting
                        };
                    }
                    let mut without = no_new.clone();
                    without.remove(&loc);
                    let q = plan_avoiding(policy, &view, existing, &without);
                    if assigned(&q) > assigned(&p) {
                        Refill::Blocked
                    } else {
                        Refill::Waiting
                    }
                })
        };

        let mut out = QuarantineList::default();
        for (object, location, at, reason, size, blob) in rows {
            let refill = refill_of(object, location, blob);
            let t = &mut out.totals;
            t.count += 1;
            t.latest_at = t.latest_at.max(Some(at));
            let here = t.by_location.entry(location).or_default();
            here.count += 1;
            match reason {
                QuarantineReason::Corrupt => {
                    t.bytes += size;
                    here.bytes += size;
                }
                QuarantineReason::Missing => t.missing_count += 1,
            }
            t.blocked_count += usize::from(refill == Refill::Blocked);
            if out.copies.len() < limit {
                out.copies.push(QuarantinedCopy {
                    object,
                    location,
                    blob,
                    size,
                    reason,
                    at,
                    refill,
                });
            }
        }
        Ok(out)
    }

    /// 删除被隔离的副本：删掉记录；因为损坏而隔离的，文件交给待删除表，过了宽限期由回收
    /// 删掉。因为丢失而隔离的没有文件，只删记录。已经不在、或者已经不是被隔离状态的略过。
    ///
    /// object 另外没有算数的、没有查出问题的副本记录时不删（[`QuarantineDeleted::kept`]）：没通过核对
    /// 的那份也可能只是一时读错，或者救得回一部分。
    pub fn delete_quarantined(
        &self,
        which: &QuarantineSelection,
    ) -> Result<QuarantineDeleted, DataError> {
        crate::recovery::refuse_while_held(&self.meta)?;
        let due = ts(self.clock.now().plus(self.options.gc_grace));
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let targets: Vec<(ObjectId, LocationId)> = match which {
                QuarantineSelection::These(list) => list.clone(),
                QuarantineSelection::All { location, until } => {
                    let mut stmt = tx.prepare(
                        "SELECT object_id, location_id FROM replica
                         WHERE quarantined_at IS NOT NULL
                           AND (?1 IS NULL OR location_id = ?1)
                           AND (?2 IS NULL OR quarantined_at <= ?2)",
                    )?;
                    let found = stmt.query_map(
                        params![
                            location.as_ref().map(|l| l.0.as_slice()),
                            until.map(|t| t as i64)
                        ],
                        |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?)),
                    )?;
                    let mut v = Vec::new();
                    for row in found {
                        let (object, loc) = row?;
                        v.push((ObjectId(to16(object)?), LocationId(to16(loc)?)));
                    }
                    v
                }
            };
            let mut done = QuarantineDeleted::default();
            for (object, loc) in targets {
                let key = params![object.0.as_slice(), loc.0.as_slice()];
                let found: Option<(Option<String>, i64)> = {
                    use rusqlite::OptionalExtension;
                    tx.query_row(
                        "SELECT r.quarantine_reason, o.stored_size
                         FROM replica r JOIN object o ON o.object_id = r.object_id
                         WHERE r.object_id=?1 AND r.location_id=?2
                           AND r.quarantined_at IS NOT NULL",
                        key,
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?
                };
                let Some((reason, size)) = found else {
                    continue;
                };
                if !replicas_of(&tx, object)?.counted.iter().any(|r| !r.held) {
                    done.kept += 1;
                    continue;
                }
                let data_key = tx.query_row(
                    "DELETE FROM replica
                     WHERE object_id=?1 AND location_id=?2 AND quarantined_at IS NOT NULL
                     RETURNING key_id",
                    key,
                    |r| crate::keys::key_at(r, 0),
                )?;
                done.count += 1;
                if reason_of(reason.as_deref())? == QuarantineReason::Corrupt {
                    tx.execute(
                        "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed, key_id)
                         VALUES(?1, ?2, ?3, 0, ?4)",
                        params![
                            object.0.as_slice(),
                            loc.0.as_slice(),
                            due,
                            data_key.0.as_slice()
                        ],
                    )?;
                    done.files += 1;
                    done.bytes += size as u64;
                }
            }
            tx.commit()?;
            Ok(done)
        })
    }
}
