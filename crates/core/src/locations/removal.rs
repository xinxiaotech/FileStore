//! 移除存储位置：上面有多少数据、会丢什么、还被什么点名。

use rusqlite::{OptionalExtension, params};

use crate::clock::{Clock as _, SystemClock};
use crate::data::DataError;
use crate::locations::ControlError;
use crate::locations::records::{by_name, list, parse_desired};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo};
use crate::storage::{LocationId, ObjectId};
use crate::util::hex;

/// 一个存储位置上还有多少东西：排空的进度，也是移除前的预览。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Occupancy {
    /// 这里登记的副本数。被隔离的副本不算副本，另外计数。
    pub replica_count: usize,
    /// 这些副本占的字节数。
    pub replica_bytes: u64,
    /// 这些副本解开之后一共多大：减去 `replica_bytes` 是压缩省下的。
    pub content_bytes: u64,
    /// 其中 object 在别处没有任何副本的数目：移除会丢失这些 object 的数据。
    pub only_copy_count: usize,
    /// 这些唯一副本占的字节数。
    pub only_copy_bytes: u64,
    /// 这里等待物理删除的文件数（已经不被引用，但还没回收）。
    pub pending_delete_count: usize,
    /// 这里被隔离的副本数：留到用户确认删除，排空不搬它们。
    pub quarantined_count: usize,
    /// 这些被隔离的副本所属 object 的字节数（文件丢失的也按 object 的大小算）。
    pub quarantined_bytes: u64,
    /// 其中备用副本的数目：因为持久副本要求和写缓存凑不够保底份数而临时放在这里的缓存副本。
    pub fallback_replica_count: usize,
    /// 这些备用副本占的字节数。
    pub fallback_replica_bytes: u64,
}

pub fn occupancy(meta: &Meta, name: &str) -> Result<Occupancy, ControlError> {
    let id = by_name(meta, name)?.id;
    Ok(crate::data::occupancies(meta)?
        .remove(&id)
        .unwrap_or_default())
}

/// 移除存储位置的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    /// 别处没有好副本、因此从此读不到的 object 数（只有强制移除时可能不是 0）。检查发现有问题、
    /// 暂缓修复的不算好副本。
    pub lost: usize,
    /// 别处的好副本都在读不到的存储位置上、因此等它们上线才读得到的 object 数。
    pub unreadable: usize,
    /// 随之丢掉记录的被隔离的副本数：它们的文件留在存储位置里。
    pub quarantined: usize,
    /// 还点名它的设置（见 [`crate::policy_store::named_by`]；只有强制移除时可能有）：从此显示
    /// “已移除的存储位置”，剩下的凑不满份数的条目未达成。
    pub named_by: Vec<String>,
}

/// 强制移除之后一个 object 怎么了。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LossKind {
    /// 别处没有好副本：丢失。
    Lost,
    /// 别处的好副本都在现在读不到的存储位置上：它们上线之前读不到。
    Unreadable,
    /// 本来就没有好副本，移除之后也不能再从这里被隔离的副本恢复。
    QuarantinedOnly,
}

/// 强制移除的影响里是哪些 object、各怎么了的摘要，和先后无关。预览时给出，确认移除时带回来：不一样
/// 就是有用户没有看过的。
pub type LossDigest = crate::digest::Digest;

impl From<LossKind> for u128 {
    fn from(kind: LossKind) -> u128 {
        kind as u128 + 1
    }
}

/// 强制移除会让几个 object 读不到，和它们的摘要。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Losses {
    pub lost: usize,
    pub unreadable: usize,
    pub quarantined_only: usize,
    pub digest: LossDigest,
}

impl Losses {
    fn add(&mut self, kind: LossKind, object: ObjectId) {
        *match kind {
            LossKind::Lost => &mut self.lost,
            LossKind::Unreadable => &mut self.unreadable,
            LossKind::QuarantinedOnly => &mut self.quarantined_only,
        } += 1;
        self.digest.add(kind, object);
    }

    fn is_none(&self) -> bool {
        self.lost + self.unreadable + self.quarantined_only == 0
    }
}

/// 去掉这个存储位置上的副本之后读不到的 object；`view` 是现在的存储位置视图，看别处读不读得到。
/// 没有被引用的是等着回收的垃圾，不算；检查发现有问题、暂缓修复的副本多半是坏的，不算好副本。和预览
/// 说的是同一回事。
pub(crate) fn losses(
    c: &rusqlite::Connection,
    id: LocationId,
    view: &[LocationInfo],
) -> Result<Losses, DataError> {
    // id 是固定长度的字节，直接写进语句。
    let readable: Vec<String> = view
        .iter()
        .filter(|l| l.available())
        .map(|l| format!("x'{}'", hex(&l.id.0)))
        .collect();
    // 有没有被引用只问别处读不到的：多数 object 别处还有，不用问。
    let sql = format!(
        "WITH here AS MATERIALIZED (
           SELECT r.object_id AS object_id, r.quarantined_at IS NOT NULL AS quarantined,
                  (SELECT MAX(x.location_id IN ({})) FROM replica x
                   WHERE x.object_id = r.object_id AND x.location_id <> ?1
                     AND x.quarantined_at IS NULL
                     AND NOT EXISTS (SELECT 1 FROM repair_held h
                                     WHERE h.object_id = x.object_id
                                       AND h.location_id = x.location_id)) AS elsewhere
           FROM replica r WHERE r.location_id=?1)
         SELECT object_id, quarantined, elsewhere FROM here
         WHERE (CASE WHEN quarantined THEN elsewhere IS NULL ELSE elsewhere IS NOT 1 END)
           AND EXISTS (SELECT 1 FROM slice s WHERE s.object_id = here.object_id)",
        readable.join(", ")
    );
    let mut out = Losses::default();
    let mut st = c.prepare(&sql)?;
    let mut rows = st.query(params![id.0.as_slice()])?;
    while let Some(r) = rows.next()? {
        // `elsewhere` 空的是没有好副本，0 是有、但都读不到。
        let kind = match (r.get::<_, bool>(1)?, r.get::<_, Option<i64>>(2)?) {
            (true, _) => LossKind::QuarantinedOnly,
            (false, None) => LossKind::Lost,
            (false, Some(_)) => LossKind::Unreadable,
        };
        out.add(kind, ObjectId(r.get(0)?));
    }
    Ok(out)
}

/// 丢掉这个存储位置上的副本记录、待删除的记录和暂缓修复的记录。最后一种留着的话，那些 object
/// 总像有一份有问题的副本，多余的副本再也不会移除。
pub(crate) fn forget_replicas(c: &rusqlite::Connection, id: LocationId) -> Result<(), DataError> {
    crate::benchmark::forget(c, id)?;
    for table in ["replica", "reclaim_queue", "repair_held"] {
        c.execute(
            &format!("DELETE FROM {table} WHERE location_id=?1"),
            params![id.0.as_slice()],
        )?;
    }
    Ok(())
}

/// 全部存储位置的 id。
pub(crate) fn ids(c: &rusqlite::Connection) -> Result<Vec<LocationId>, DataError> {
    let mut st = c.prepare("SELECT location_id FROM location ORDER BY location_id")?;
    let rows = st.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
    rows.map(|id| Ok(LocationId(crate::data::to16(id?)?)))
        .collect()
}

/// 移除一个存储位置的记录（不动里面的文件）。它的密钥留在元数据库里。
///
/// 默认只在它已经空了（没有副本、没有待删除的文件）、并且期望状态不是启用或只读（还可能有
/// 新的写入）时才允许；待启用的什么都没放过，直接就能移除。被隔离的副本不挡移除：它们的记录一并丢掉，文件留在原处。`force` 时
/// 还丢掉这里的副本记录和待删除记录：只在这里有副本的 object 从此读不到。
///
/// 还有副本要求或备用存储位置点名它时也拒绝，说明是哪些：先改掉它们。`force` 时照样移除，它们
/// 继续记着这个 id，从此不匹配任何存储位置；在别处的副本留着，并请求一次全量调和去补缺的。
pub fn remove(meta: &Meta, name: &str, force: bool) -> Result<Removed, ControlError> {
    // 不看别处读不读得到：没有接入存储位置时不知道。
    let view: Vec<LocationInfo> = list(meta)?
        .iter()
        .map(|r| LocationInfo::new(r.id, &r.name))
        .collect();
    remove_confirmed(meta, name, force, &view, None)
}

/// 同 [`remove`]；`view` 是现在的存储位置视图，`confirmed` 是用户看过的预览里会读不到的那些数据的摘要。
/// 现在会读不到的不是它们就拒绝（预览之后又往这里写了数据，或者别的存储位置离线了）；现在没有会读不到
/// 的了，不用再问。
pub fn remove_confirmed(
    meta: &Meta,
    name: &str,
    force: bool,
    view: &[LocationInfo],
    confirmed: Option<LossDigest>,
) -> Result<Removed, ControlError> {
    let id = by_name(meta, name)?.id;
    // 恢复出的副本表是旧的：它说这里是空的，后来搬过来的副本也可能在这里。
    crate::recovery::refuse_while_held(meta)?;
    // 核对和删除记录都在一个事务里，一开始就拿写锁：核对之后别处还能往这里记副本、改设置的话，
    // 就会丢掉没有核对过的东西。
    let in_transaction = |c: &mut rusqlite::Connection| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let loc = id.0.as_slice();
        let named = match crate::policy_store::named_by(&tx, id) {
            Ok(named) => named,
            // 设置读不懂时强制移除照样能做。
            Err(_) if force => Vec::new(),
            Err(e) => return Err(e),
        };
        if !force {
            // 排空等不完：点名它的条目没有它可能凑不满。所以先说这个。
            if !named.is_empty() {
                return Ok(Err(ControlError::StillNamed(named)));
            }
            if let Some(why) = still_used(&tx, id)? {
                return Ok(Err(ControlError::NotNow(why)));
            }
        }
        let now = losses(&tx, id, view)?;
        if confirmed.is_some_and(|shown| shown != now.digest) && !now.is_none() {
            return Ok(Err(ControlError::NotNow(format!(
                "预览之后情况变了（例如这里有了新的数据，或者别的存储位置离线了），会读不到的和确认过的不是同一些：现在是 {} 个 object 丢失、{} 个要等别的存储位置上线才读得到、{} 个不能再从这里被隔离的副本恢复。重新预览再决定",
                now.lost, now.unreadable, now.quarantined_only
            ))));
        }
        let quarantined: i64 = tx.query_row(
            "SELECT COUNT(*) FROM replica WHERE location_id=?1 AND quarantined_at IS NOT NULL",
            params![loc],
            |r| r.get(0),
        )?;
        forget_replicas(&tx, id)?;
        tx.execute("DELETE FROM location WHERE location_id=?1", params![loc])?;
        crate::unchecked::forget(&tx, id)?;
        crate::keys::file::note_unopened(&tx, id, &[])?;
        if force {
            crate::data::request_full_reconcile(&tx)?;
        }
        tx.commit()?;
        Ok(Ok(Removed {
            lost: now.lost,
            unreadable: now.unreadable,
            quarantined: quarantined as usize,
            named_by: named,
        }))
    };
    meta.with(|c| {
        // 副本很多时要逐个去掉，默认的缓存装不下它们的索引，来回读写慢几倍。
        let _ = c.execute_batch("PRAGMA cache_size=-65536");
        let result = in_transaction(c);
        let _ = c.execute_batch("PRAGMA cache_size=-2000");
        result
    })?
}

/// 还不能（不强制地）移除的原因：还在用，或者还有副本、等待删除的文件；没有是 `None`。
fn still_used(c: &rusqlite::Connection, id: LocationId) -> Result<Option<String>, DataError> {
    let loc = id.0.as_slice();
    let desired: Option<String> = c
        .query_row(
            "SELECT desired FROM location WHERE location_id=?1",
            params![loc],
            |r| r.get(0),
        )
        .optional()?;
    match desired.as_deref().map(parse_desired) {
        None => return Ok(Some("它刚被移除了".into())),
        Some(Some(DesiredState::Enabled | DesiredState::ReadOnly)) => {
            return Ok(Some("这个存储位置还在使用中：先排空，或者下线".into()));
        }
        Some(_) => {}
    }
    let count = |sql: &str| c.query_row(sql, params![loc], |r| r.get::<_, i64>(0));
    let replicas =
        count("SELECT COUNT(*) FROM replica WHERE location_id=?1 AND quarantined_at IS NULL")?;
    if replicas > 0 {
        let only = count(
            "SELECT COUNT(*) FROM replica r WHERE r.location_id=?1 AND r.quarantined_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM replica x
                               WHERE x.object_id = r.object_id AND x.location_id <> ?1
                                 AND x.quarantined_at IS NULL)",
        )?;
        return Ok(Some(format!(
            "这里还有 {replicas} 份副本（其中 {only} 个 object 只有这一份），先排空"
        )));
    }
    let waiting = count("SELECT COUNT(*) FROM reclaim_queue WHERE location_id=?1")?;
    if waiting > 0 {
        let problem = crate::data::delete_problem(c, id)?;
        return Ok(Some(match problem {
            None => format!("这里还有 {waiting} 个文件等待删除，等回收完成再移除"),
            Some(p) => {
                let now = SystemClock.now().0;
                format!("这里还有 {waiting} 个文件等待删除，{}", p.text(now))
            }
        }));
    }
    let unchecked = crate::unchecked::of(c, id)?.is_some();
    Ok(unchecked.then(|| {
        "元数据库和它可能不是同一个时候的，还没有整个查过它：记录说它是空的，上面也可能有只有这一份的数据。先让它上线检查一遍；接不上了、或者确定不要里面的东西了，再强制移除".into()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locations::testing::{add, dir_config, setup};
    use crate::locations::{Attached, rename, set_desired, view};

    /// 记一个 4 字节的 object，以及它在各存储位置上的副本（`true` 表示被隔离）。
    fn record_object(meta: &Meta, object: u8, replicas: &[(LocationId, bool)]) {
        meta.with(|c| {
            c.execute(
                "INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes)
                 VALUES(?1, 4, 4, zeroblob(32), 'none', 4)",
                params![[object; 16].as_slice()],
            )?;
            for (loc, quarantined) in replicas {
                c.execute(
                    "INSERT INTO replica(object_id, location_id, quarantined_at, quarantine_reason)
                     VALUES(?1, ?2, ?3, ?4)",
                    params![
                        [object; 16].as_slice(),
                        loc.0.as_slice(),
                        quarantined.then_some(9),
                        quarantined.then_some("corrupt")
                    ],
                )?;
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_named_location_is_only_removed_once_nothing_names_it_or_by_force() {
        use crate::placement::{Count, ReplicaRequirementClause, Selector};
        use crate::policy_store::{self, ConfigChange, PolicyParts, WritePart};
        let (meta, drivers, clock) = setup();
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let add_dir = |name: &str, i: usize| {
            let config = dir_config(dirs[i].path());
            add(&meta, &drivers, &clock, name, "local-dir", config).unwrap()
        };
        let (a, b) = (add_dir("a", 0), add_dir("b", 1));
        let clauses = |ids: &[LocationId]| {
            vec![ReplicaRequirementClause::n_of(
                1,
                Selector::named(ids.iter().copied()),
            )]
        };
        let change = |c: &ConfigChange| policy_store::change(&meta, c).unwrap();
        let (_, id) = change(&ConfigChange::CreateRequirement {
            name: "快".into(),
            clauses: clauses(&[a.id]),
        });
        let id = id.unwrap();
        change(&ConfigChange::SetDefaultPolicy(PolicyParts {
            write: Some(WritePart {
                concurrent_copies: Count::All,
                cache: Some(id),
                ttl: 60,
            }),
            ..PolicyParts::default()
        }));
        let fallback = |s: Option<&Selector>| {
            let (version, config) = policy_store::snapshot(&meta).unwrap();
            policy_store::commit(&meta, &version, &config, Some(s)).unwrap();
        };
        fallback(Some(&Selector::named([a.id, b.id])));
        // 改了名照样指着它；排空了、空了也不能移除，说出是哪些设置。
        rename(&meta, "a", "新名字").unwrap();
        rename(&meta, "b", "a").unwrap();
        set_desired(&meta, "新名字", DesiredState::Drained).unwrap();
        let refused = remove(&meta, "新名字", false).unwrap_err().to_string();
        assert!(
            refused.contains("副本要求 快（默认策略 · 写缓存）、备用存储位置"),
            "{refused}"
        );
        assert_eq!(list(&meta).unwrap().len(), 2);
        // 都改掉了才能移除。
        change(&ConfigChange::UpdateRequirement {
            id,
            name: "快".into(),
            clauses: clauses(&[b.id]),
        });
        assert!(
            remove(&meta, "新名字", false)
                .unwrap_err()
                .to_string()
                .contains("备用")
        );
        fallback(Some(&Selector::named([b.id])));
        let done = remove(&meta, "新名字", false).unwrap();
        assert!(done.named_by.is_empty());
        // 强制：照样移除，说出还点名它的。
        let done = remove(&meta, "a", true).unwrap();
        assert_eq!(done.named_by.len(), 2, "{done:?}");
        assert!(policy_store::fallback(&meta).unwrap().is_some());
        // 同一个目录、同一个名字再加回来是另一个存储位置：仍然不匹配。
        std::fs::remove_file(dirs[1].path().join(".location")).unwrap();
        let again = add_dir("a", 1);
        let nothing = Attached {
            stores: Vec::new(),
            managed: Vec::new(),
            problems: Vec::new(),
        };
        let selector = policy_store::fallback(&meta).unwrap().unwrap();
        let view = view(&meta, &nothing).unwrap();
        assert_eq!((view.len(), view[0].id), (1, again.id));
        assert!(!selector.matches(&view[0]));
        assert_eq!(selector.removed(&view), 1);
    }

    #[test]
    fn quarantined_replicas_are_counted_apart_and_do_not_hold_up_removal() {
        let (meta, drivers, clock) = setup();
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ra = add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        let rb = add(
            &meta,
            &drivers,
            &clock,
            "b",
            "local-dir",
            dir_config(b.path()),
        )
        .unwrap();
        // 1 号 object：a 上那份被隔离，b 上那份算数。2 号：两边都算数。
        record_object(&meta, 1, &[(ra.id, true), (rb.id, false)]);
        record_object(&meta, 2, &[(ra.id, false), (rb.id, false)]);

        let oa = occupancy(&meta, "a").unwrap();
        assert_eq!((oa.replica_count, oa.replica_bytes), (1, 4));
        assert_eq!((oa.quarantined_count, oa.quarantined_bytes), (1, 4));
        assert_eq!(oa.only_copy_count, 0);
        // b 上 1 号的那份是唯一算数的副本：a 上被隔离的那份不算“别处还有”。
        let ob = occupancy(&meta, "b").unwrap();
        assert_eq!((ob.replica_count, ob.only_copy_count), (2, 1));
        assert_eq!(ob.quarantined_count, 0);
        assert_eq!(ob.fallback_replica_count, 0);
        // b 上 2 号的那份是备用副本：另外数出来，仍算在副本里。
        meta.with(|c| {
            Ok(c.execute(
                "UPDATE replica SET expire_at=5, fallback=1 WHERE location_id=?1 AND object_id=?2",
                params![rb.id.0.as_slice(), [2u8; 16].as_slice()],
            )?)
        })
        .unwrap();
        let ob = occupancy(&meta, "b").unwrap();
        assert_eq!(ob.replica_count, 2);
        assert_eq!(
            (ob.fallback_replica_count, ob.fallback_replica_bytes),
            (1, 4)
        );
        assert_eq!(occupancy(&meta, "a").unwrap().fallback_replica_count, 0);
        meta.with(|c| Ok(c.execute("UPDATE replica SET expire_at=NULL, fallback=0", [])?))
            .unwrap();

        // 移除：副本搬空了，被隔离的那份不挡移除，它的记录一并丢掉；暂缓修复的记录也不留。
        set_desired(&meta, "a", DesiredState::Drained).unwrap();
        let held = |sql: &str| {
            let p = params![[2u8; 16].as_slice(), ra.id.0.as_slice()];
            meta.with(|c| Ok(c.query_row(sql, p, |r| r.get::<_, i64>(0))?))
        };
        held("INSERT INTO repair_held VALUES(?1, ?2, 'corrupt', 0) RETURNING 1").unwrap();
        meta.with(|c| {
            Ok(c.execute(
                "DELETE FROM replica WHERE location_id=?1 AND quarantined_at IS NULL",
                params![ra.id.0.as_slice()],
            )?)
        })
        .unwrap();
        assert_eq!(
            remove(&meta, "a", false).unwrap(),
            Removed {
                lost: 0,
                unreadable: 0,
                quarantined: 1,
                named_by: Vec::new(),
            }
        );
        assert_eq!(list(&meta).unwrap().len(), 1);
        assert!(
            !crate::data::occupancies(&meta)
                .unwrap()
                .contains_key(&ra.id)
        );
        let left = "SELECT COUNT(*) FROM repair_held WHERE object_id=?1 AND location_id=?2";
        assert_eq!(held(left).unwrap(), 0);
    }
}
