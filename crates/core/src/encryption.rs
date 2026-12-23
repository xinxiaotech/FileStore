//! 加密的控制面：启用、停用、换数据密钥、换主密钥、怀疑主密钥泄露，和这些做到一半时的收尾。
//!
//! 顺序总是“先存好再用”：主密钥在本机配置里、用户确认过备份；数据密钥先写进元数据库和存储位置的密钥
//! 文件，读回来打得开，才写进 `location.key_id`，之后的写入才用它。中间任何一步停下，留下的只是没有用过
//! 的密钥，[`upkeep`] 会收拾。已有的副本由后台任务“重写副本”一份份换过去（见 `data/rewrite`）。

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::data::{DataError, DataLayer};
use crate::keys::{
    self, COPY_OVERHEAD, KeyError, KeyId, LockedKey, MasterInfo, MasterStatus, Secret, file,
    fs_bytes,
};
use crate::meta::Meta;
use crate::placement::DesiredState;
use crate::snapshot::LockedBy;
use crate::storage::{LocationId, ObjectStore};
use crate::util::now_ms;

/// 怀疑主密钥泄露之后还没有做完的事，记在 `param` 里。
const LEAK_KEY: &str = "encryption_leak";

/// 怀疑泄露之后销毁了的主密钥（编号），记在 `param` 里。
const DESTROYED_KEY: &str = "destroyed_masters";

/// 销毁了的主密钥。存储位置上没来得及重写的密钥文件里可能还带着锁好的，不能又收回来。
pub(crate) fn destroyed_masters(meta: &Meta) -> Result<BTreeSet<KeyId>, DataError> {
    let ids = meta.get_param(DESTROYED_KEY)?.unwrap_or_default();
    Ok(ids.split_whitespace().filter_map(KeyId::parse).collect())
}

pub(crate) fn put_destroyed_masters(
    c: &rusqlite::Connection,
    ids: &BTreeSet<KeyId>,
) -> Result<(), DataError> {
    if ids.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = ids.iter().map(KeyId::to_string).collect();
    c.execute(
        "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
        params![DESTROYED_KEY, ids.join(" ")],
    )?;
    Ok(())
}

/// 能不能开始用加密：主密钥在这台机器上，备份确认过。
pub fn ready(meta: &Meta) -> Result<(), KeyError> {
    let s = keys::master_status(meta)?;
    match (s.current, s.pending) {
        (Some(c), _) if !c.present => Err(KeyError::NoMaster(c.id)),
        (Some(_), _) => Ok(()),
        (None, Some(p)) if p.confirmed => Ok(()),
        (None, _) => Err(KeyError::Other(
            "还没有备份主密钥：先显示或者存下主密钥，再输入其中几组确认存好了（key backup，或者网页的“加密”页），才能启用加密".into(),
        )),
    }
}

/// 开始用主密钥：第一次启用加密时，把确认过备份的那一把定为当前的。
/// 调用方占着 `meta.keys.change`，直到用它锁好的存进元数据库：中间不会换主密钥。
fn begin_master(meta: &Meta) -> Result<(KeyId, Secret), KeyError> {
    ready(meta)?;
    let s = keys::master_status(meta)?;
    let id = match (s.current, s.pending) {
        (Some(c), _) => c.id,
        (None, Some(p)) if p.confirmed => {
            // 从磁盘上再读一遍，不用内存里的：确实存着，才开始用它锁东西。
            keys::export_master(meta, p.id)?;
            meta.with(|c| keys::put_current_master(c, p.id, now_ms()))?;
            p.id
        }
        _ => return Err(KeyError::Other("主密钥还没有确认过备份".into())),
    };
    Ok((id, keys::export_master(meta, id)?))
}

/// 给存储位置做一把新的数据密钥，存好、核对，换成以后写入用的。
fn use_new_key(meta: &Meta, loc: LocationId, store: &dyn ObjectStore) -> Result<KeyId, KeyError> {
    let id = KeyId::random();
    {
        let _one = meta.keys.change.lock().unwrap();
        let (master_id, master) = begin_master(meta)?;
        let locked = LockedKey::lock(
            fs_bytes(meta)?,
            keys::Holds::Data(loc),
            (id, &Secret::random(), now_ms()),
            (master_id, &master),
        );
        meta.with(|c| {
            let tx = c.transaction()?;
            let there: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM location WHERE location_id=?1)",
                [loc.0.as_slice()],
                |r| r.get(0),
            )?;
            if !there {
                return Ok(false);
            }
            keys::put_data_key(&tx, loc, &locked)?;
            tx.commit()?;
            Ok(true)
        })?
        .then_some(())
        .ok_or_else(|| KeyError::Other("这个存储位置刚被移除".into()))?;
    }
    let stored = (|| {
        // 从元数据库里读回来、打开，和以后用它时一样。
        meta.data_key(loc, id)?;
        #[cfg(test)]
        step(meta, 1);
        file::bring_up_to_date(meta, loc, store, Some(id))?;
        #[cfg(test)]
        step(meta, 2);
        let n = meta.with(|c| {
            Ok(c.execute(
                "UPDATE location SET key_id=?2, settled_key=NULL WHERE location_id=?1",
                params![loc.0.as_slice(), id.0.as_slice()],
            )?)
        })?;
        if n == 0 {
            return Err(KeyError::Other("这个存储位置刚被移除".into()));
        }
        Ok(id)
    })();
    if stored.is_err() {
        // 没有用过：去掉它。密钥文件里可能还有，下次收尾时一起改对。
        let _ = drop_key(meta, loc, id);
    }
    stored
}

/// 销毁一把没有东西再用的数据密钥；还有东西用着、或者是现在写入用的，不动，返回假。副本记录说不准的
/// 时候（见 [`crate::unchecked`]）也不动：它说没有副本用的可能正用着。
fn destroy(meta: &Meta, loc: LocationId, id: KeyId) -> Result<bool, DataError> {
    if meta.with(|c| Ok(crate::recovery::on_hold(c)? || crate::unchecked::of(c, loc)?.is_some()))? {
        return Ok(false);
    }
    drop_key(meta, loc, id)
}

/// 同 [`destroy`]，不看记录说不说得准：只用于刚做出来、还没有用过的。
fn drop_key(meta: &Meta, loc: LocationId, id: KeyId) -> Result<bool, DataError> {
    let gone = meta.with(|c| {
        let tx = c.transaction()?;
        let gone = tx.execute(
            "DELETE FROM data_key WHERE key_id=?1 AND location_id=?2
               AND NOT EXISTS (SELECT 1 FROM location WHERE location_id=?2 AND key_id=?1)
               AND NOT EXISTS (SELECT 1 FROM replica WHERE location_id=?2 AND key_id=?1)
               AND NOT EXISTS (SELECT 1 FROM gc_queue WHERE location_id=?2 AND key_id=?1)",
            params![id.0.as_slice(), loc.0.as_slice()],
        )? > 0;
        if gone {
            file_is_stale(&tx, Some(loc))?;
        }
        tx.commit()?;
        Ok(gone)
    })?;
    if gone {
        meta.forget_data_key(id);
    }
    Ok(gone)
}

/// 记下密钥文件（`None` 是全部存储位置的）和元数据库不一样了，要重新写：用全 0 的编号，和哪把主密钥都
/// 不同，写好之后才改回来，所以没写成的下次还会写。
pub(crate) fn file_is_stale(
    c: &rusqlite::Connection,
    loc: Option<LocationId>,
) -> Result<(), DataError> {
    c.execute(
        "UPDATE location SET key_file_master=?1
         WHERE key_file_master IS NOT NULL AND (?2 IS NULL OR location_id=?2)",
        params![KeyId::PLAIN.0.as_slice(), loc.map(|l| l.0.to_vec())],
    )?;
    Ok(())
}

/// 启用加密（已经启用的什么也不做），返回写入用的密钥。之后新写的都加密；已有的由“重写副本”换。
/// `store` 是接入着的这个存储位置。
pub(crate) fn turn_on(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
) -> Result<KeyId, KeyError> {
    let _turn = meta.keys.turn(loc)?;
    let now = meta.with(|c| keys::write_key(c, loc))?;
    if !now.is_plain() {
        return Ok(now);
    }
    use_new_key(meta, loc, store)
}

/// 按名字找存储位置和它接入着的实例；没有接入时说明。
fn attached(
    layer: &DataLayer,
    name: &str,
) -> Result<
    (
        crate::locations::LocationRecord,
        std::sync::Arc<dyn ObjectStore>,
    ),
    KeyError,
> {
    let r = record(layer.meta(), name)?;
    let online = layer
        .location_view()
        .into_iter()
        .any(|l| l.id == r.id && l.available());
    match layer.store_of(r.id).filter(|_| online) {
        Some(s) => Ok((r, s)),
        None => Err(KeyError::Other(format!(
            "存储位置 {name} 现在不在线：要先上线，把打开它要用的密钥存到它上面"
        ))),
    }
}

fn record(meta: &Meta, name: &str) -> Result<crate::locations::LocationRecord, KeyError> {
    crate::locations::list(meta)
        .map_err(|e| KeyError::Other(e.to_string()))?
        .into_iter()
        .find(|r| r.name == name)
        .ok_or_else(|| KeyError::Other(format!("没有名为 {name} 的存储位置")))
}

/// 启用或停用一个存储位置的加密。改了返回真。
pub fn set_encrypted(layer: &DataLayer, name: &str, on: bool) -> Result<bool, KeyError> {
    let meta = layer.meta();
    let r = record(meta, name)?;
    if r.encrypted() == on {
        return Ok(false);
    }
    if on {
        let (r, store) = attached(layer, name)?;
        room_for_overhead(layer, store.as_ref(), name)?;
        turn_on(meta, r.id, store.as_ref())?;
        // 各处没有加密的快照尽快换掉：里面有全部文件名。
        meta.with(|c| crate::snapshot::ask_soon(c))?;
    } else {
        let _turn = meta.keys.turn(r.id)?;
        meta.with(|c| {
            Ok(c.execute(
                "UPDATE location SET key_id=?2, settled_key=NULL WHERE location_id=?1",
                params![r.id.0.as_slice(), KeyId::PLAIN.0.as_slice()],
            )?)
        })?;
        // 密钥文件说的“现在写入用的”之后由收尾改；改不了（离线）也不要紧，它说加密时只会多加密。
        if let Ok((_, store)) = attached(layer, name) {
            let _ = file::bring_up_to_date(meta, r.id, store.as_ref(), None);
        }
    }
    Ok(true)
}

/// 加密的副本多几十个字节：驱动一次存得下的要放得下最大的 object 加上它。
fn room_for_overhead(
    layer: &DataLayer,
    store: &dyn ObjectStore,
    name: &str,
) -> Result<(), KeyError> {
    let needed = layer.largest_object() + COPY_OVERHEAD as u64;
    let max = store.limits().max;
    if max < needed {
        return Err(KeyError::Other(format!(
            "存储位置 {name} 的驱动一次最多存 {max} 字节，加密之后最大的一份要 {needed} 字节，放不下，不能启用加密"
        )));
    }
    Ok(())
}

/// 给一个加密的存储位置换新的数据密钥。
pub fn change_data_key(layer: &DataLayer, name: &str) -> Result<(), KeyError> {
    let (r, store) = attached(layer, name)?;
    if !r.encrypted() {
        return Err(KeyError::Other(format!("存储位置 {name} 没有启用加密")));
    }
    let _turn = layer.meta().keys.turn(r.id)?;
    use_new_key(layer.meta(), r.id, store.as_ref()).map(drop)
}

// ---- 主密钥 ----

/// 怀疑主密钥泄露之后要换掉的东西。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Leak {
    at_ms: u64,
    /// 那时的全部主密钥、全部数据密钥。
    masters: BTreeSet<KeyId>,
    data: BTreeSet<KeyId>,
    /// 旧快照已经换掉的存储位置。
    clean: BTreeSet<LocationId>,
}

impl Leak {
    fn encode(&self) -> String {
        let ids = |v: &BTreeSet<KeyId>| -> Value { v.iter().map(|k| k.to_string()).collect() };
        json!({
            "at_ms": self.at_ms,
            "masters": ids(&self.masters),
            "data": ids(&self.data),
            "clean": self.clean.iter().map(|l| l.to_string()).collect::<Vec<_>>(),
        })
        .to_string()
    }

    fn decode(s: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(s).ok()?;
        let ids = |v: &Value| -> Option<BTreeSet<KeyId>> {
            v.as_array()?
                .iter()
                .map(|k| KeyId::parse(k.as_str()?))
                .collect()
        };
        Some(Leak {
            at_ms: v["at_ms"].as_u64()?,
            masters: ids(&v["masters"])?,
            data: ids(&v["data"])?,
            clean: v["clean"]
                .as_array()?
                .iter()
                .map(|l| LocationId::parse(l.as_str()?))
                .collect::<Option<_>>()?,
        })
    }
}

fn leak(meta: &Meta) -> Result<Option<Leak>, DataError> {
    match meta.get_param(LEAK_KEY)? {
        None => Ok(None),
        Some(s) => Leak::decode(&s)
            .map(Some)
            .ok_or_else(|| DataError::Meta("怀疑主密钥泄露之后的进度读不懂".into())),
    }
}

/// 换成准备好、确认过备份的新主密钥：重新锁一遍各数据密钥，不动数据。`leaked` 是怀疑旧的泄露了：另外
/// 给每个加密的存储位置换新的数据密钥，重做元数据库快照，最后销毁旧的（离线的上线之后接着做）。
/// 返回旧主密钥的备份还有什么用得上。
pub fn change_master(layer: &DataLayer, leaked: bool) -> Result<OldMasterUse, KeyError> {
    let meta = layer.meta();
    {
        let _one = meta.keys.change.lock().unwrap();
        let s = keys::master_status(meta)?;
        let Some(current) = s.current else {
            return Err(KeyError::Other("还没有用过加密，没有主密钥可换".into()));
        };
        if !current.present {
            return Err(KeyError::NoMaster(current.id));
        }
        let Some(next) = s.pending.filter(|p| p.confirmed) else {
            return Err(KeyError::Other(
                "新的主密钥还没有备份：先显示或者存下它，再输入其中几组确认存好了，才能换上".into(),
            ));
        };
        keys::export_master(meta, next.id)?;
        let note = if leaked {
            let mut l = leak(meta)?.unwrap_or_default();
            l.at_ms = now_ms();
            l.clean.clear();
            meta.with(|c| {
                l.masters.extend(keys::current_master(c)?);
                l.masters.extend(keys::old_masters(c)?.iter().map(|k| k.id));
                let mut st = c.prepare("SELECT key_id FROM data_key")?;
                for id in st.query_map([], |r| keys::key_at(r, 0))? {
                    l.data.insert(id?);
                }
                Ok(())
            })?;
            Some((LEAK_KEY, l.encode()))
        } else {
            None
        };
        // 要接着做什么和换主密钥记在同一个事务里：不会只有一半。
        file::relock_to(meta, next.id, note)?;
        #[cfg(test)]
        step(meta, 3);
        meta.with(|c| crate::snapshot::ask_soon(c))?;
    }
    upkeep(layer);
    Ok(old_master_use(meta)?)
}

/// 旧主密钥的备份还有什么用得上：这些都没有了才能说可以不要了。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OldMasterUse {
    /// 存储位置（名字）和上面的什么。
    pub locations: Vec<(String, Vec<StillOld>)>,
    /// 换之前做的加密的手动备份；之后重新做过的不算。
    pub backups: Option<OldBackups>,
}

impl OldMasterUse {
    pub fn is_none(&self) -> bool {
        self.locations.is_empty() && self.backups.is_none()
    }
}

/// 一个存储位置上的什么还是旧主密钥锁着的（或者说不准）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StillOld {
    /// 打开数据用的密钥。
    Keys,
    /// 元数据库快照。
    Snapshot,
    /// 恢复元数据库之后还没有查过它，不知道。
    Unchecked,
}

impl StillOld {
    pub fn name(self) -> &'static str {
        match self {
            StillOld::Keys => "keys",
            StillOld::Snapshot => "snapshot",
            StillOld::Unchecked => "unchecked",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            StillOld::Keys => "上面的密钥是旧主密钥锁着的",
            StillOld::Snapshot => "上面的元数据库快照是旧主密钥锁着的",
            StillOld::Unchecked => "恢复元数据库之后还没有查过它",
        }
    }
}

/// 旧主密钥锁着的手动备份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OldBackups {
    pub count: usize,
    /// 其中最近的一份：什么时候做的，文件名。
    pub last_at_ms: u64,
    pub last_name: String,
}

/// 旧主密钥还有什么用得上；没有换过主密钥时没有。
pub fn old_master_use(meta: &Meta) -> Result<OldMasterUse, DataError> {
    let records = crate::locations::list(meta).map_err(|e| DataError::Meta(e.to_string()))?;
    let leaked = leak(meta)?.is_some();
    let destroyed = !destroyed_masters(meta)?.is_empty();
    let snapshots = crate::snapshot::placed_masters(meta)?;
    let backups = crate::snapshot::encrypted_backups(meta)?;
    let taking = crate::snapshot::taking_with(meta)?;
    let (current, behind, unchecked, any_old) = meta.with(|c| {
        let current = keys::current_master(c)?;
        Ok((
            current,
            current.map_or(Ok(Vec::new()), |m| file::locations_behind(c, m))?,
            crate::unchecked::all_in(c)?,
            !keys::old_masters(c)?.is_empty(),
        ))
    })?;
    let Some(current) = current else {
        return Ok(OldMasterUse::default());
    };
    let taking = taking.is_some_and(|m| m != current);
    let mut out = OldMasterUse::default();
    for r in records {
        let mut why = Vec::new();
        if behind.contains(&r.id) && (any_old || leaked) {
            why.push(StillOld::Keys);
        }
        // 正在取的那份可能放到任何一个已经启用的存储位置上，没有放过新的都算上。
        let there = snapshots.iter().find(|(l, _)| *l == r.id).map(|(_, by)| by);
        let coming = r.desired != DesiredState::Pending
            && !matches!(there, Some(LockedBy::Master(m)) if *m == current)
            && !matches!(there, Some(LockedBy::NoArea));
        if matches!(there, Some(LockedBy::Master(m)) if *m != current) || taking && coming {
            why.push(StillOld::Snapshot);
        }
        if (any_old || leaked || destroyed) && unchecked.iter().any(|u| u.location == r.id) {
            why.push(StillOld::Unchecked);
        }
        if !why.is_empty() {
            out.locations.push((r.name, why));
        }
    }
    let old: Vec<_> = backups.iter().filter(|b| b.master != current).collect();
    out.backups = old.iter().max_by_key(|b| b.at_ms).map(|last| OldBackups {
        count: old.len(),
        last_at_ms: last.at_ms,
        last_name: last.name.clone(),
    });
    Ok(out)
}

/// 密钥文件还是旧主密钥锁着的存储位置（名字）。
fn behind(meta: &Meta) -> Result<Vec<String>, DataError> {
    let ids = meta.with(|c| match keys::current_master(c)? {
        Some(m) => file::locations_behind(c, m),
        None => Ok(Vec::new()),
    })?;
    let records = crate::locations::list(meta).map_err(|e| DataError::Meta(e.to_string()))?;
    Ok(ids
        .iter()
        .filter_map(|id| {
            let r = records.iter().find(|r| r.id == *id)?;
            Some(r.name.clone())
        })
        .collect())
}

// ---- 收尾 ----

/// 把做到一半的接着做：不再用的数据密钥销毁，在线的存储位置上的密钥文件改成现在的，怀疑泄露之后还没有
/// 换的换掉。常驻进程定期做，存储位置上线、改了设置之后马上做。返回出的错（存储位置的名字和原因）。
pub fn upkeep(layer: &DataLayer) -> Vec<(String, String)> {
    let meta = layer.meta();
    let mut problems = Vec::new();
    let Ok(true) = meta.with(|c| Ok(keys::current_master(c)?.is_some())) else {
        return problems;
    };
    // 存储位置移除之后才存下的密钥：没有东西用它，留着会让快照一直加密、泄露之后换不完。
    let orphans = meta.with(|c| {
        Ok(c.execute(
            "DELETE FROM data_key WHERE location_id NOT IN (SELECT location_id FROM location)",
            [],
        )?)
    });
    if let Err(e) = orphans {
        problems.push(("加密".into(), e.to_string()));
    }
    let leaked = match leak(meta) {
        Ok(l) => l,
        Err(e) => {
            problems.push(("加密".into(), e.to_string()));
            None
        }
    };
    problems.extend(upkeep_locations(layer, leaked.as_ref()));
    match leaked.as_ref().map(|l| finish_leak(meta, l)) {
        // 旧主密钥刚销毁：密钥文件里还带着它，马上再写一遍。
        Some(Ok(true)) => problems.extend(upkeep_locations(layer, None)),
        Some(Err(e)) => problems.push(("加密".into(), e.to_string())),
        Some(Ok(false)) | None => {}
    }
    if let Err(e) = drop_old_masters_here(meta) {
        problems.push(("加密".into(), e.to_string()));
    }
    problems
}

fn upkeep_locations(layer: &DataLayer, leaked: Option<&Leak>) -> Vec<(String, String)> {
    let meta = layer.meta();
    let mut problems = Vec::new();
    for l in layer.location_view() {
        if !l.available() {
            continue;
        }
        let Some(store) = layer.store_of(l.id) else {
            continue;
        };
        let Ok(_turn) = meta.keys.turn(l.id) else {
            continue;
        };
        if let Err(e) = upkeep_one(meta, l.id, store.as_ref(), leaked) {
            problems.push((l.name, e.to_string()));
        }
    }
    problems
}

fn upkeep_one(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
    leaked: Option<&Leak>,
) -> Result<(), KeyError> {
    let (write, all, file_seq) = meta.with(|c| {
        let seq: i64 = c.query_row(
            "SELECT key_file_seq FROM location WHERE location_id=?1",
            [loc.0.as_slice()],
            |r| r.get(0),
        )?;
        Ok((keys::write_key(c, loc)?, keys::data_keys(c, loc)?, seq))
    })?;
    if all.is_empty() && file_seq == 0 {
        return Ok(());
    }
    if leaked.is_some_and(|l| l.data.contains(&write)) {
        use_new_key(meta, loc, store)?;
    }
    for k in &all {
        destroy(meta, loc, k.id)?;
    }
    let needed = meta.with(|c| {
        let current = keys::current_master(c)?;
        let master: Option<Vec<u8>> = c.query_row(
            "SELECT key_file_master FROM location WHERE location_id=?1",
            [loc.0.as_slice()],
            |r| r.get(0),
        )?;
        let left = keys::data_keys(c, loc)?;
        // 密钥没有变、文件是现在的主密钥写的：不用再读一遍存储位置。
        Ok(match left.is_empty() {
            true => master.is_some(),
            false => master != current.map(|m| m.0.to_vec()),
        })
    })?;
    if needed {
        file::bring_up_to_date(meta, loc, store, None)?;
    }
    Ok(())
}

/// 怀疑泄露之后：全部换完了就销毁旧的主密钥，返回真。
fn finish_leak(meta: &Meta, l: &Leak) -> Result<bool, KeyError> {
    let left = meta.with(|c| {
        let mut st = c.prepare("SELECT key_id FROM data_key")?;
        let mut old = false;
        for id in st.query_map([], |r| keys::key_at(r, 0))? {
            old |= l.data.contains(&id?);
        }
        Ok(old)
    })?;
    // 恢复元数据库之后还没有查过的，上面用着哪把不知道。
    let unsure = !crate::unchecked::all(meta)?.is_empty() || crate::recovery::hold(meta)?.is_some();
    if left || unsure || !behind(meta)?.is_empty() || !snapshots_left(meta, l)?.is_empty() {
        return Ok(false);
    }
    let _one = meta.keys.change.lock().unwrap();
    // 还有东西是用要去掉的那几把锁着的就不去掉：去掉了就再也打不开。
    let needed = meta.with(|c| {
        let mut st = c.prepare(
            "SELECT locked_by FROM data_key
             UNION SELECT locked_by FROM master_key WHERE locked_by IS NOT NULL",
        )?;
        let mut needed = false;
        for id in st.query_map([], |r| keys::key_at(r, 0))? {
            needed |= l.masters.contains(&id?);
        }
        Ok(needed)
    })?;
    if needed {
        return Err(KeyError::Other(
            "还有密钥是用旧主密钥锁着的，没有销毁旧的；重新启动服务时会重新锁一遍".into(),
        ));
    }
    // 当前的那把无论如何不去掉。先去掉这台机器上的：反过来的话，停在中间时它像一把准备好的新主密钥。
    let current = meta.with(|c| keys::current_master(c))?;
    meta.change_stored_masters(|k| {
        k.retain(|k| Some(k.id) == current || !l.masters.contains(&k.id))
    })?;
    #[cfg(test)]
    step(meta, 4);
    let mut destroyed = destroyed_masters(meta)?;
    destroyed.extend(l.masters.iter().filter(|id| Some(**id) != current));
    meta.with(|c| {
        let tx = c.transaction()?;
        put_destroyed_masters(&tx, &destroyed)?;
        for id in &l.masters {
            tx.execute(
                "DELETE FROM master_key WHERE key_id=?1 AND locked_by IS NOT NULL",
                [id.0.as_slice()],
            )?;
        }
        tx.execute("DELETE FROM param WHERE key=?1", [LEAK_KEY])?;
        // 密钥文件里还带着锁好的旧主密钥：都重新写一遍。
        file_is_stale(&tx, None)?;
        tx.commit()?;
        Ok(())
    })?;
    #[cfg(test)]
    step(meta, 5);
    Ok(true)
}

/// 旧快照（用旧主密钥锁着的、没有加密的）还没有换掉的存储位置：待启用的没有放过，不算。
fn snapshots_left(meta: &Meta, l: &Leak) -> Result<Vec<String>, DataError> {
    Ok(crate::locations::list(meta)
        .map_err(|e| DataError::Meta(e.to_string()))?
        .into_iter()
        .filter(|r| r.desired != DesiredState::Pending && !l.clean.contains(&r.id))
        .map(|r| r.name)
        .collect())
}

/// 这个存储位置上的旧快照都换掉了，剩下的是 `master` 锁着的（驱动没有快照区、不加密时没有）。它就是要
/// 去掉的那几把之一时不算：取的时候还没有换。读出来、改、写回去在一个事务里：期间又说了一次泄露的不丢。
pub(crate) fn note_snapshots_clean(
    meta: &Meta,
    loc: LocationId,
    master: Option<KeyId>,
) -> Result<(), DataError> {
    meta.with(|c| {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now: Option<String> = tx
            .query_row("SELECT value FROM param WHERE key=?1", [LEAK_KEY], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(mut l) = now.as_deref().and_then(Leak::decode) else {
            return Ok(());
        };
        if master.is_some_and(|m| l.masters.contains(&m)) || !l.clean.insert(loc) {
            return Ok(());
        }
        tx.execute(
            "UPDATE param SET value=?2 WHERE key=?1",
            params![LEAK_KEY, l.encode()],
        )?;
        tx.commit()?;
        Ok(())
    })
}

/// 怀疑主密钥泄露之后，这个存储位置上的旧快照还没有全部换掉。
pub(crate) fn replacing_snapshots(meta: &Meta, loc: LocationId) -> Result<bool, DataError> {
    Ok(leak(meta)?.is_some_and(|l| !l.clean.contains(&loc)))
}

/// 各存储位置都更新过之后，这台机器上不再留旧主密钥（锁着的还在元数据库里，打得开旧快照）。
fn drop_old_masters_here(meta: &Meta) -> Result<(), KeyError> {
    // 记录说不准、还有东西是旧的锁着的：都留着。
    if leak(meta)?.is_some()
        || crate::recovery::hold(meta)?.is_some()
        || !crate::unchecked::all(meta)?.is_empty()
        || !old_master_use(meta)?.locations.is_empty()
    {
        return Ok(());
    }
    drop_destroyed_masters_here(meta)?;
    let old: BTreeSet<KeyId> =
        meta.with(|c| Ok(keys::old_masters(c)?.iter().map(|k| k.id).collect()))?;
    let stored = meta.stored_masters()?;
    if stored.iter().any(|m| old.contains(&m.id)) {
        let _one = meta.keys.change.lock().unwrap();
        // 确认锁着的那份打得开，才去掉这台机器上的。
        for id in &old {
            open_locked_master(meta, *id)?;
        }
        meta.change_stored_masters(|k| k.retain(|k| !old.contains(&k.id)))?;
    }
    Ok(())
}

/// 已经销毁了、又从备份导入的（或者恢复了旧的元数据库，这台机器上还有的）：没有东西是它锁着的了就去掉。
fn drop_destroyed_masters_here(meta: &Meta) -> Result<(), KeyError> {
    let mut destroyed = destroyed_masters(meta)?;
    if destroyed.is_empty() {
        return Ok(());
    }
    let _one = meta.keys.change.lock().unwrap();
    meta.with(|c| {
        if let Some(m) = keys::current_master(c)? {
            destroyed.remove(&m);
        }
        let mut st = c.prepare(
            "SELECT locked_by FROM data_key
             UNION SELECT locked_by FROM master_key WHERE locked_by IS NOT NULL",
        )?;
        for id in st.query_map([], |r| keys::key_at(r, 0))? {
            destroyed.remove(&id?);
        }
        Ok(())
    })?;
    if meta
        .stored_masters()?
        .iter()
        .any(|m| destroyed.contains(&m.id))
    {
        meta.change_stored_masters(|k| k.retain(|k| !destroyed.contains(&k.id)))?;
    }
    Ok(())
}

/// 只靠元数据库里锁着的那份打开一把旧主密钥。
fn open_locked_master(meta: &Meta, id: KeyId) -> Result<(), KeyError> {
    let fs = fs_bytes(meta)?;
    let (current, old) = meta.with(|c| Ok((keys::current_master(c)?, keys::old_masters(c)?)))?;
    let current = current.ok_or_else(|| KeyError::Other("没有当前的主密钥".into()))?;
    let mut found =
        std::collections::HashMap::from([(current, keys::export_master(meta, current)?)]);
    keys::open_chain(fs, &mut found, &old);
    match found.contains_key(&id) {
        true => Ok(()),
        false => Err(KeyError::Damaged(format!(
            "锁着的旧主密钥（编号 {}）打不开",
            id.short()
        ))),
    }
}

// ---- 看现在怎样 ----

/// 一个存储位置的加密现在怎样。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationEncryption {
    pub id: LocationId,
    pub name: String,
    pub encrypted: bool,
    /// 还没有换成现在的方式的副本：份数、字节数。
    pub left_count: u64,
    pub left_bytes: u64,
    /// 上面还有什么是旧主密钥锁着的，旧主密钥的备份因此还不能扔。
    pub behind: Vec<StillOld>,
    /// 上面可能还有没有加密的旧快照，里面有全部文件名。
    pub plain_snapshots: bool,
    /// 恢复元数据库之后（或者它被换成以前的拷贝之后）还没有查过它：查过之前不销毁它的密钥、不删它的文件。
    pub unchecked: bool,
    /// 启用加密之前就被隔离的、没有加密的副本：不重写，删掉之前一直在。
    pub plain_quarantined: u64,
    /// 怀疑主密钥泄露之后，上面还没有换完。
    pub leaked: bool,
}

/// 怀疑主密钥泄露之后的进度。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeakProgress {
    pub at_ms: u64,
    /// 旧快照还没有换掉的存储位置（名字）。
    pub snapshots_left: Vec<String>,
    /// 其中上面有序号更大的快照的（元数据库恢复之前留下的）：不替用户删，要用户删了才换得完。
    pub snapshots_newer: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub master: MasterStatus,
    /// 主密钥读不出来的原因（本机的文件坏了、读不了）。
    pub problem: Option<String>,
    pub locations: Vec<LocationEncryption>,
    /// 放出去的元数据库快照会加密。
    pub snapshots_encrypted: bool,
    pub leak: Option<LeakProgress>,
    /// 换之前做的加密的手动备份，只有旧主密钥打得开。
    pub old_backups: Option<OldBackups>,
}

pub fn status(meta: &Meta) -> Result<Status, DataError> {
    let (master, problem) = match keys::master_status(meta) {
        Ok(m) => (m, None),
        Err(e) => (MasterStatus::default(), Some(e.to_string())),
    };
    let leaked = leak(meta)?;
    let old = old_master_use(meta)?;
    let (encrypted_snapshots, unchecked) =
        meta.with(|c| Ok((keys::in_use(c)?, crate::unchecked::all_in(c)?)))?;
    let placed = crate::snapshot::placed_masters(meta)?;
    let mut locations = Vec::new();
    for r in crate::locations::list(meta).map_err(|e| DataError::Meta(e.to_string()))? {
        // 数的时候别的操作照常。
        let (left, leaked, plain_quarantined) = meta.read(|c| {
            let k = keys::data_keys(c, r.id)?;
            let left = match k.is_empty() {
                // 从来没有加密过的不用数。
                true => (0, 0),
                false => crate::data::rewrite::stale_copies(c, r.id)?,
            };
            let old = leaked
                .as_ref()
                .is_some_and(|l| k.iter().any(|k| l.data.contains(&k.id)));
            let quarantined: i64 = match r.encrypted() {
                false => 0,
                true => c.query_row(
                    "SELECT COUNT(*) FROM replica
                     WHERE location_id=?1 AND key_id=?2 AND quarantined_at IS NOT NULL",
                    params![r.id.0.as_slice(), KeyId::PLAIN.0.as_slice()],
                    |r| r.get(0),
                )?,
            };
            Ok((left, old, quarantined as u64))
        })?;
        let why = old.locations.iter().find(|(n, _)| *n == r.name);
        // 没有放过的，上面没有；元数据库可能比它旧时，说不准。
        let unchecked = unchecked.iter().any(|u| u.location == r.id);
        let plain_there = match placed.iter().find(|(l, _)| *l == r.id) {
            Some((_, by)) => *by == LockedBy::Nothing,
            None => unchecked,
        };
        locations.push(LocationEncryption {
            id: r.id,
            encrypted: r.encrypted(),
            behind: why.map(|(_, w)| w.clone()).unwrap_or_default(),
            plain_snapshots: encrypted_snapshots
                && r.desired != DesiredState::Pending
                && plain_there,
            unchecked,
            plain_quarantined,
            name: r.name,
            left_count: left.0,
            left_bytes: left.1,
            leaked,
        });
    }
    let leak = match &leaked {
        Some(l) => {
            let snapshots_left = snapshots_left(meta, l)?;
            let mut snapshots_newer: Vec<String> = match crate::snapshot::last(meta)?.0 {
                Some(r) => r.newer.into_iter().map(|(name, _)| name).collect(),
                None => Vec::new(),
            };
            snapshots_newer.retain(|n| snapshots_left.contains(n));
            Some(LeakProgress {
                at_ms: l.at_ms,
                snapshots_left,
                snapshots_newer,
            })
        }
        None => None,
    };
    Ok(Status {
        master,
        problem,
        locations,
        snapshots_encrypted: meta.with(|c| keys::in_use(c))?,
        leak,
        old_backups: old.backups,
    })
}

/// 停用它的加密之后，就没有加密的存储位置了：元数据库快照随后也不加密。
pub fn is_last_encrypted(layer: &DataLayer, name: &str) -> Result<bool, DataError> {
    let all = crate::locations::list(layer.meta()).map_err(|e| DataError::Meta(e.to_string()))?;
    let mut on = all.into_iter().filter(|l| l.encrypted());
    Ok(on.next().is_some_and(|l| l.name == name) && on.next().is_none())
}

/// 一个存储位置（按名字）的加密现在怎样。
pub fn status_of(layer: &DataLayer, name: &str) -> Result<Option<LocationEncryption>, DataError> {
    let s = status(layer.meta())?;
    Ok(s.locations.into_iter().find(|l| l.name == name))
}

/// 当前主密钥给人看的样子（还没有用过加密时没有）。
pub fn current_master(meta: &Meta) -> Result<Option<MasterInfo>, KeyError> {
    Ok(keys::master_status(meta)?.current)
}

/// 测试挂钩：存密钥、换主密钥的各步之后调用，用来模拟在那里崩溃。一项是文件系统和第几步，几个测试同时用。
#[cfg(test)]
pub(crate) static STOP_AT: std::sync::Mutex<Vec<(String, u8)>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn step(meta: &Meta, n: u8) {
    let stop = STOP_AT.lock().unwrap().clone();
    if !stop.is_empty() && meta.fs_id().is_ok_and(|id| stop.contains(&(id, n))) {
        panic!("在第 {n} 步停下");
    }
}
