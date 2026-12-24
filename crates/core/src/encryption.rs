//! 加密的控制面：启用、停用、换数据密钥、换主密钥、怀疑主密钥泄露，和这些做到一半时的收尾。
//!
//! 顺序总是“先存好再用”：主密钥在本机配置里、用户确认过备份；数据密钥先写进元数据库和存储位置的密钥
//! 文件，读回来打得开，才写进 `location.key_id`，之后的写入才用它。中间任何一步停下，留下的只是没有用过
//! 的密钥，[`upkeep`] 会收拾。已有的副本由后台任务“重写副本”一份份换过去（见 `data/rewrite`）。

use rusqlite::params;

use crate::data::{DataError, DataLayer, OldContent};
use crate::keys::{
    self, COPY_OVERHEAD, KeyError, KeyId, LockedKey, MasterInfo, MasterStatus, Secret, file,
    fs_bytes, relock,
};
use crate::meta::{Meta, param, set_param};
use crate::placement::DesiredState;
use crate::storage::{LocationId, ObjectStore};
use crate::util::now_ms;

/// 怀疑主密钥泄露之后还没有做完的事，记在 `param` 里。
const LEAK_KEY: &str = "encryption_leak";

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
pub(crate) fn use_new_key(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
) -> Result<KeyId, KeyError> {
    let id = KeyId::random();
    // 读不了它的快照区时先不做密钥：做出来的都留着。
    let before = file::before_new_key(meta, loc, store)?;
    if meta.with(|c| Ok(keys::data_keys(c, loc)?.len()))? >= file::MAX_KEYS {
        return Err(KeyError::Other("它换过太多次密钥了，不能再换".into()));
    }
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
        // 刚添加的什么也没有放过。
        let was_used = store.merges() && {
            let nothing_deleted = store.stat().is_ok_and(|s| s.reclaimable == Some(0));
            !nothing_deleted || meta.with(|c| holds_files(c, loc))?
        };
        let n = meta.with(|c| {
            let tx = c.transaction()?;
            let n = tx.execute(
                "UPDATE location SET key_id=?2, settled_key=NULL WHERE location_id=?1",
                params![loc.0.as_slice(), id.0.as_slice()],
            )?;
            // 换之前删掉了的，内容可能还在。
            if n > 0 && was_used {
                crate::data::merge::suspect_old_content(&tx, loc)?;
            }
            tx.commit()?;
            Ok(n)
        })?;
        if n == 0 {
            return Err(KeyError::Other("这个存储位置刚被移除".into()));
        }
        Ok(id)
    })();
    // 没有写成：上面确实没有多出文件，这把密钥就没有放到别处过，去掉它。说不准的留着。
    let nothing_new = |now: Vec<String>| now.iter().all(|n| before.contains(n));
    if stored.is_err() && store.list_snapshots().is_ok_and(nothing_new) {
        meta.with(|c| {
            let sql = "DELETE FROM data_key WHERE key_id=?1";
            Ok(c.execute(sql, [id.0.as_slice()])?)
        })?;
        meta.forget_data_key(id);
    }
    stored
}

/// 元数据库记着这里有文件，或者有文件等着删。
fn holds_files(c: &rusqlite::Connection, loc: LocationId) -> Result<bool, DataError> {
    Ok(c.query_row(
        "SELECT EXISTS (SELECT 1 FROM replica WHERE location_id=?1)
             OR EXISTS (SELECT 1 FROM reclaim_queue WHERE location_id=?1)",
        [loc.0.as_slice()],
        |r| r.get(0),
    )?)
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
    let r = crate::locations::by_name(layer.meta(), name)?;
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

/// 启用或停用一个存储位置的加密。改了返回真。
pub fn set_encrypted(layer: &DataLayer, name: &str, on: bool) -> Result<bool, KeyError> {
    let meta = layer.meta();
    let r = crate::locations::by_name(meta, name)?;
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
            "存储位置 {name} 的驱动一次最多存 {}，加密之后最大的一份要 {}，放不下，不能启用加密",
            crate::reserve::size_text(max),
            crate::reserve::size_text(needed)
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

/// 怀疑主密钥泄露是什么时候说的；都换完了就没有了。
pub(crate) fn leak(c: &rusqlite::Connection) -> Result<Option<u64>, DataError> {
    Ok(param(c, LEAK_KEY)?.map(|t| t.parse().unwrap_or(0)))
}

/// 记下从现在起要换掉泄露了的密钥。
pub(crate) fn begin_leak(c: &rusqlite::Connection) -> Result<(), DataError> {
    crate::data::merge::suspect_leaked_content(c)?;
    set_param(c, LEAK_KEY, Some(&now_ms().to_string()))
}

/// 怀疑泄露之后还没有换完时，那是什么时候说的。
pub(crate) fn leaked_at(meta: &Meta) -> Result<Option<u64>, DataError> {
    meta.with(|c| leak(c))
}

/// 这个存储位置还用着泄露了的数据密钥：写入用着，有副本（包括被隔离的）、待删除的文件用着，删掉了的内容可能
/// 还留在盘上，或者上面的密钥文件还没有收拾好。
fn uses_leaked_key(c: &rusqlite::Connection, loc: LocationId) -> Result<bool, DataError> {
    Ok(c.query_row(
        "SELECT EXISTS (
           SELECT 1 FROM data_key d WHERE d.location_id=?1 AND d.leaked=1 AND (
             EXISTS (SELECT 1 FROM location l WHERE l.location_id=?1
                       AND (l.key_id=d.key_id OR l.key_file_stale=1 OR l.old_content<>0))
             OR EXISTS (SELECT 1 FROM replica r WHERE r.location_id=?1 AND r.key_id=d.key_id)
             OR EXISTS (SELECT 1 FROM reclaim_queue g WHERE g.location_id=?1 AND g.key_id=d.key_id)))",
        [loc.0.as_slice()],
        |r| r.get(0),
    )?)
}

/// 换成准备好、确认过备份的新主密钥：重新锁一遍各数据密钥，不动数据。`leaked` 是怀疑旧的泄露了：另外
/// 给每个加密的存储位置换新的数据密钥，重做元数据库快照（离线的上线之后接着做）。旧的都留着，由新的锁着。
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
        let next = confirmed(s.pending)?;
        if meta.with(|c| Ok(keys::old_masters(c)?.len()))? >= file::MAX_KEYS {
            return Err(KeyError::Other("换过太多次主密钥了，不能再换".into()));
        }
        if leaked {
            no_room_for_new_keys(meta)?;
        }
        keys::export_master(meta, next)?;
        // 要接着做什么和换主密钥记在同一个事务里：不会只有一半。
        relock::relock_to(meta, next, leaked)?;
        #[cfg(test)]
        step(meta, 3);
        meta.with(|c| crate::snapshot::ask_soon(c))?;
    }
    upkeep(layer);
    Ok(old_master_use(meta)?)
}

// ---- 主密钥找不回来了 ----

/// 一个存储位置上用打不开的主密钥加密的副本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LostAt {
    pub name: String,
    pub count: u64,
    pub bytes: u64,
}

/// 这台机器上没有的主密钥，和只有它们打得开、现在读不出来的东西。都没有动，找到备份、导入之后就能读。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lost {
    pub masters: Vec<KeyId>,
    pub locations: Vec<LostAt>,
    /// 其中别处也没有打得开的副本的 object：个数，和存下的字节数。
    pub only_count: u64,
    pub only_bytes: u64,
    /// 放弃了的主密钥锁着的手动备份。
    pub backups: Option<OldBackups>,
}

/// 见 [`Lost`]；数据密钥都打得开时没有。
fn lost(meta: &Meta) -> Result<Option<Lost>, DataError> {
    let (used, current) = meta.with(|c| {
        let mut st = c.prepare("SELECT DISTINCT locked_by FROM data_key")?;
        let ids = st.query_map([], |r| keys::key_at(r, 0))?;
        Ok((
            ids.collect::<Result<Vec<_>, _>>()?,
            keys::current_master(c)?,
        ))
    })?;
    let absent = |id: &KeyId| matches!(meta.master(*id), Err(KeyError::NoMaster(_)));
    let mut out = Lost {
        masters: used.into_iter().filter(absent).collect(),
        ..Lost::default()
    };
    let gone = meta.with(|c| keys::gone(c))?;
    let backups = crate::snapshot::encrypted_backups(meta)?;
    let backups = backups.iter().filter(|b| {
        gone.contains(&b.master) || Some(b.master) == current && out.masters.contains(&b.master)
    });
    out.backups = summed(backups);
    if !out.masters.is_empty() {
        let list = |n: usize| vec!["?"; n].join(",");
        let keys = format!(
            "SELECT key_id FROM data_key WHERE locked_by IN ({})",
            list(out.masters.len())
        );
        let ids: Vec<&[u8]> = out.masters.iter().map(|m| m.0.as_slice()).collect();
        // 数的时候别的操作照常。
        (out.locations, out.only_count, out.only_bytes) = meta.read(|c| {
            let mut st = c.prepare(&format!(
                "SELECT l.name, COUNT(*), COALESCE(SUM(o.stored_size), 0)
                 FROM replica r JOIN location l USING(location_id) JOIN object o USING(object_id)
                 WHERE r.quarantined_at IS NULL AND r.key_id IN ({keys})
                 GROUP BY r.location_id ORDER BY l.created_at, l.name"
            ))?;
            let at = st.query_map(rusqlite::params_from_iter(&ids), |r| {
                Ok(LostAt {
                    name: r.get(0)?,
                    count: r.get::<_, i64>(1)? as u64,
                    bytes: r.get::<_, i64>(2)? as u64,
                })
            })?;
            let at = at.collect::<Result<Vec<_>, _>>()?;
            let twice = ids.iter().chain(&ids);
            let only: (i64, i64) = c.query_row(
                &format!(
                    "SELECT COUNT(*), COALESCE(SUM(o.stored_size), 0)
                     FROM (SELECT DISTINCT object_id FROM replica
                           WHERE quarantined_at IS NULL AND key_id IN ({keys})) x
                     JOIN object o USING(object_id)
                     WHERE NOT EXISTS (SELECT 1 FROM replica r WHERE r.object_id=x.object_id
                                         AND r.quarantined_at IS NULL AND r.key_id NOT IN ({keys}))"
                ),
                rusqlite::params_from_iter(twice),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((at, only.0 as u64, only.1 as u64))
        })?;
    }
    // 没有什么用着它们的，不用说。
    let any = !out.locations.is_empty() || out.backups.is_some();
    Ok(any.then_some(out))
}

/// 当前的主密钥和它的备份都找不回来了：换成准备好、确认过备份的新主密钥，重新开始用加密。现在想用而没有的
/// 主密钥都放弃，不再为它们等着；它们锁着的一个也不删，以后找到了，导入就能读。没有换数据密钥的
/// 加密的存储位置，接入时换。
pub fn start_over(layer: &DataLayer) -> Result<(), KeyError> {
    let meta = layer.meta();
    {
        let _one = meta.keys.change.lock().unwrap();
        let s = keys::master_status(meta)?;
        let Some(current) = s.current else {
            return Err(KeyError::Other("还没有用过加密，没有丢掉的主密钥".into()));
        };
        if current.present {
            return Err(KeyError::Other(format!(
                "主密钥（编号 {}）在这台机器上，没有丢：想换一把就平常地换",
                current.id.short()
            )));
        }
        let next = confirmed(s.pending)?;
        keys::export_master(meta, next)?;
        meta.with(|c| {
            let tx = c.transaction()?;
            for id in s.wanted.iter().chain([&current.id]) {
                // 元数据库里锁着它的，打开锁着它的那把就有了：留着。
                let known: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM master_key WHERE key_id=?1)",
                    [id.0.as_slice()],
                    |r| r.get(0),
                )?;
                if *id == current.id || !known {
                    let it = LockedKey::given_up(*id, current.created_at_ms);
                    keys::put_old_master(&tx, &it)?;
                }
            }
            keys::put_current_master(&tx, next, now_ms())?;
            crate::snapshot::ask_soon(&tx)?;
            tx.commit()?;
            Ok(())
        })?;
    }
    upkeep(layer);
    Ok(())
}

/// 等着换上的主密钥，备份确认过的。
fn confirmed(pending: Option<MasterInfo>) -> Result<KeyId, KeyError> {
    let ready = pending.filter(|p| p.confirmed).map(|p| p.id);
    ready.ok_or_else(|| {
        KeyError::Other(
            "新的主密钥还没有备份：先显示或者存下它，再输入其中几组确认存好了，才能换上".into(),
        )
    })
}

/// 怀疑泄露要给每个加密的存储位置换新的数据密钥：换不了的先说，不能标了泄露又接着用泄露了的写。
fn no_room_for_new_keys(meta: &Meta) -> Result<(), KeyError> {
    let records = crate::locations::list(meta)?;
    let mut full = Vec::new();
    for r in records.into_iter().filter(|r| r.encrypted()) {
        if meta.with(|c| Ok(keys::data_keys(c, r.id)?.len()))? >= file::MAX_KEYS {
            full.push(r.name);
        }
    }
    match full.is_empty() {
        true => Ok(()),
        false => Err(KeyError::Other(format!(
            "{} 换过太多次密钥了（最多 {} 把），不能再换，所以没有做。添加一个新的加密的存储位置，把它上面的排空过去、移除它，再来一次",
            full.join("、"),
            file::MAX_KEYS
        ))),
    }
}

/// 旧主密钥的备份还有什么用得上：这些都没有了才能说可以不要了。放弃了的不算在里面，见 [`Lost`]。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OldMasterUse {
    /// 存储位置（名字）和上面的什么。
    pub locations: Vec<(String, Vec<StillOld>)>,
    /// 换之前做的加密的手动备份，只有旧的打得开。只知道现在的元数据库记着的。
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
    /// 还没有查过它，不知道。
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
            StillOld::Unchecked => "还没有整个查过它，不知道",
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

fn summed<'a>(
    backups: impl Iterator<Item = &'a crate::snapshot::EncryptedBackups>,
) -> Option<OldBackups> {
    let all: Vec<_> = backups.collect();
    all.iter().max_by_key(|b| b.at_ms).map(|last| OldBackups {
        count: all.iter().map(|b| b.count).sum(),
        last_at_ms: last.at_ms,
        last_name: last.name.clone(),
    })
}

/// 旧主密钥还有什么用得上；没有换过主密钥时没有。
pub fn old_master_use(meta: &Meta) -> Result<OldMasterUse, DataError> {
    let records = crate::locations::list(meta)?;
    let snapshots = crate::snapshot::all_placed(meta)?;
    let backups = crate::snapshot::encrypted_backups(meta)?;
    let taking = crate::snapshot::taking_with(meta)?;
    let (current, behind, unchecked, any_old, gone) = meta.with(|c| {
        let current = keys::current_master(c)?;
        Ok((
            current,
            current.map_or(Ok(Vec::new()), |m| file::locations_behind(c, m))?,
            crate::unchecked::all_in(c)?,
            !keys::old_masters(c)?.is_empty(),
            keys::gone(c)?,
        ))
    })?;
    let Some(current) = current.filter(|_| any_old) else {
        return Ok(OldMasterUse::default());
    };
    let needed = |m: KeyId| m != current && !gone.contains(&m);
    let taking = taking.is_some_and(needed);
    let mut out = OldMasterUse::default();
    for r in records {
        let mut why = Vec::new();
        if behind.contains(&r.id) {
            why.push(StillOld::Keys);
        }
        // 正在取的那份可能放到任何一个已经启用的存储位置上，没有放过新的都算上。
        let there = snapshots.iter().find(|(l, _)| *l == r.id).map(|(_, p)| p);
        let coming = r.desired != DesiredState::Pending
            && !there.is_some_and(|p| p.no_area() || p.master == Some(current));
        // 该删的没有删掉的，不知道是什么锁着的。
        let old =
            there.is_some_and(|p| !p.no_area() && (p.leftover || p.master.is_some_and(needed)));
        if old || taking && coming {
            why.push(StillOld::Snapshot);
        }
        if unchecked.iter().any(|u| u.location == r.id) {
            why.push(StillOld::Unchecked);
        }
        if !why.is_empty() {
            out.locations.push((r.name, why));
        }
    }
    out.backups = summed(backups.iter().filter(|b| needed(b.master)));
    Ok(out)
}

// ---- 收尾 ----

/// 把做到一半的接着做：在线的存储位置上的密钥文件改成现在的，写入用着泄露了的数据密钥的换新的。常驻进程
/// 定期做，存储位置上线、改了设置之后马上做。返回出的错（存储位置的名字和原因）。
pub fn upkeep(layer: &DataLayer) -> Vec<(String, String)> {
    let meta = layer.meta();
    let mut problems = Vec::new();
    let Ok(true) = meta.with(|c| Ok(keys::current_master(c)?.is_some())) else {
        return problems;
    };
    // 放弃了的主密钥又找到了：用它锁着的改用现在的锁。
    let found = {
        let _one = meta.keys.change.lock().unwrap();
        relock::relock(meta)
    };
    if let Err(e) = found {
        problems.push(("加密".into(), e.to_string()));
    }
    for l in layer.location_view().into_iter().filter(|l| l.available()) {
        let (Some(store), Ok(_turn)) = (layer.store_of(l.id), meta.keys.turn(l.id)) else {
            continue;
        };
        if let Err(e) = upkeep_one(meta, l.id, store.as_ref()) {
            problems.push((l.name, e.to_string()));
        }
    }
    if let Err(e) = finish_leak(meta) {
        problems.push(("加密".into(), e.to_string()));
    }
    problems
}

fn upkeep_one(meta: &Meta, loc: LocationId, store: &dyn ObjectStore) -> Result<(), KeyError> {
    let (renew, stale) = meta.with(|c| {
        // 跟着主密钥一起放弃了的。
        let gone = file::write_key_gone(c, loc)?;
        let ask = |sql: &str, p: &[&dyn rusqlite::ToSql]| c.query_row(sql, p, |r| r.get(0));
        let loc = loc.0.as_slice();
        let leaked: bool = ask(
            "SELECT EXISTS (SELECT 1 FROM location l JOIN data_key d ON d.key_id=l.key_id
                            WHERE l.location_id=?1 AND d.leaked=1)",
            &[&loc],
        )?;
        // 密钥没有变、文件是现在的主密钥写的：不用再读一遍存储位置。
        let stale: bool = ask(
            "SELECT EXISTS (SELECT 1 FROM location l WHERE l.location_id=?1
               AND (l.key_file_stale=1 OR l.key_file_master IS NOT
                      (SELECT key_id FROM master_key WHERE locked_by IS NULL))
               AND EXISTS (SELECT 1 FROM data_key d WHERE d.location_id=?1))",
            &[&loc],
        )?;
        Ok((leaked || gone, stale))
    })?;
    match (renew, stale) {
        (true, _) => use_new_key(meta, loc, store).map(drop),
        (_, true) => file::bring_up_to_date(meta, loc, store, None),
        _ => Ok(()),
    }
}

/// 怀疑泄露之后全部换完了（副本、密钥文件、快照都是新的，也都查过了）：不再记着。
fn finish_leak(meta: &Meta) -> Result<(), DataError> {
    let Some(at) = leaked_at(meta)? else {
        return Ok(());
    };
    if !snapshots_left(meta)?.is_empty() {
        return Ok(());
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        let ids = crate::locations::ids(&tx)?;
        let mut left = crate::recovery::on_hold(&tx)? || !crate::unchecked::all_in(&tx)?.is_empty();
        if let Some(current) = keys::current_master(&tx)? {
            left |= !file::locations_behind(&tx, current)?.is_empty();
        }
        for id in ids {
            left |= uses_leaked_key(&tx, id)?;
        }
        // 期间又说了一次的留着。
        if !left && leak(&tx)? == Some(at) {
            set_param(&tx, LEAK_KEY, None)?;
            tx.commit()?;
        }
        Ok(())
    })
}

/// 旧快照（用旧主密钥锁着的、没有加密的）还没有换掉的存储位置：待启用的没有放过，不算。
fn snapshots_left(meta: &Meta) -> Result<Vec<String>, DataError> {
    let mut out = Vec::new();
    for r in crate::locations::list(meta)? {
        if r.desired != DesiredState::Pending && crate::snapshot::wants_replacing(meta, r.id)? {
            out.push(r.name);
        }
    }
    Ok(out)
}

// ---- 看现在怎样 ----

/// 一个存储位置的加密现在怎样。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationEncryption {
    pub id: LocationId,
    pub name: String,
    pub encrypted: bool,
    /// 还没有换成现在的方式的副本：份数、字节数。打不开的不算，见 [`Lost`]。
    pub left_count: u64,
    pub left_bytes: u64,
    /// 上面还有什么是旧主密钥锁着的，旧主密钥的备份因此还不能扔。
    pub behind: Vec<StillOld>,
    /// 上面可能还有没有加密的旧快照，里面有全部文件名。
    pub plain_snapshots: bool,
    /// 恢复元数据库之后（或者它被换成以前的拷贝之后）还没有查过它：查过之前不删它的文件，不重写它的副本。
    pub unchecked: bool,
    /// 启用加密之前就被隔离的、没有加密的副本：不重写，删掉之前一直在。
    pub plain_quarantined: u64,
    /// 怀疑主密钥泄露之后，上面还没有换完。
    pub leaked: bool,
    /// 其中被隔离的副本：不重写，删掉之前一直换不完。
    pub leaked_quarantined: u64,
    /// 上面打不开的密钥文件和原因：不动它们，要用户看一下。
    pub unopened: Vec<String>,
    /// 删掉了、可能还留在盘上的旧内容（没有加密的，或者用可能泄露了的密钥加密的），等合并之后才没有。
    pub old_content: Option<OldContent>,
}

/// 怀疑主密钥泄露之后的进度。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeakProgress {
    pub at_ms: u64,
    /// 旧快照还没有换掉的存储位置（名字）。
    pub snapshots_left: Vec<String>,
    /// 其中上面有序号更大的快照的（元数据库恢复之前留下的）：不替用户删，要用户删了才换得完。
    pub snapshots_newer: Vec<String>,
    /// 用着泄露了的密钥、登记着待删除的文件：过了宽限期、那里在线就删。
    pub waiting_deletion: u64,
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
    pub lost: Option<Lost>,
}

pub fn status(meta: &Meta) -> Result<Status, DataError> {
    let (mut master, problem) = match keys::master_status(meta) {
        Ok(m) => (m, None),
        Err(e) => (MasterStatus::default(), Some(e.to_string())),
    };
    let leaked = leaked_at(meta)?;
    let old = old_master_use(meta)?;
    let lost = lost(meta)?;
    let unopened: Vec<KeyId> = lost.iter().flat_map(|l| l.masters.clone()).collect();
    // 放弃了的，没有什么再要它了，就不再请用户导入。
    let gone = meta.with(|c| keys::gone(c))?;
    master
        .wanted
        .retain(|id| !gone.contains(id) || unopened.contains(id));
    let (encrypted_snapshots, unchecked) =
        meta.with(|c| Ok((keys::in_use(c)?, crate::unchecked::all_in(c)?)))?;
    let placed = crate::snapshot::all_placed(meta)?;
    let mut locations = Vec::new();
    for r in crate::locations::list(meta)? {
        // 数的时候别的操作照常。
        let (left, leaked, plain_quarantined, leaked_quarantined) = meta.read(|c| {
            let left = crate::data::rewrite::stale_copies(c, r.id, &unopened)?;
            let old = leaked.is_some() && uses_leaked_key(c, r.id)?;
            let quarantined: i64 = match r.encrypted() {
                false => 0,
                true => c.query_row(
                    "SELECT COUNT(*) FROM replica
                     WHERE location_id=?1 AND key_id=?2 AND quarantined_at IS NOT NULL",
                    params![r.id.0.as_slice(), KeyId::PLAIN.0.as_slice()],
                    |r| r.get(0),
                )?,
            };
            let leaked: i64 = match old {
                false => 0,
                true => c.query_row(
                    "SELECT COUNT(*) FROM replica r JOIN data_key d ON d.key_id=r.key_id
                     WHERE r.location_id=?1 AND d.leaked=1 AND r.quarantined_at IS NOT NULL",
                    [r.id.0.as_slice()],
                    |r| r.get(0),
                )?,
            };
            Ok((left, old, quarantined as u64, leaked as u64))
        })?;
        let why = old.locations.iter().find(|(n, _)| *n == r.name);
        // 没有放过的，上面没有；元数据库可能比它旧时，说不准。
        let unchecked = unchecked.iter().any(|u| u.location == r.id);
        let plain_there = match placed.iter().find(|(l, _)| *l == r.id) {
            Some((_, p)) => !p.no_area() && (p.leftover || p.master.is_none()),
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
            unopened: file::unopened(meta, r.id)?,
            old_content: meta.with(|c| crate::data::merge::old_content(c, r.id))?,
            plain_quarantined,
            leaked_quarantined,
            name: r.name,
            left_count: left.0,
            left_bytes: left.1,
            leaked,
        });
    }
    let leak = match leaked {
        Some(at_ms) => {
            let snapshots_left = snapshots_left(meta)?;
            let mut snapshots_newer: Vec<String> = match crate::snapshot::last(meta)?.0 {
                Some(r) => r.newer.into_iter().map(|(name, _)| name).collect(),
                None => Vec::new(),
            };
            snapshots_newer.retain(|n| snapshots_left.contains(n));
            Some(LeakProgress {
                at_ms,
                snapshots_left,
                snapshots_newer,
                waiting_deletion: meta.with(|c| {
                    let n: i64 = c.query_row(
                        "SELECT COUNT(*) FROM reclaim_queue g JOIN data_key d ON d.key_id=g.key_id
                         WHERE d.leaked=1",
                        [],
                        |r| r.get(0),
                    )?;
                    Ok(n as u64)
                })?,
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
        lost,
    })
}

/// 停用它的加密之后，就没有加密的存储位置了：元数据库快照随后也不加密。
pub fn is_last_encrypted(layer: &DataLayer, name: &str) -> Result<bool, DataError> {
    let all = crate::locations::list(layer.meta())?;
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
