//! 存储位置管理（最小版本）：记录存储位置，添加时核对并写入身份标记，启动时接入。
//!
//! 记录里带标签和期望状态（待启用、启用、只读、下线、排空）；观察状态（在线、离线）不持久化，
//! 由启动时的接入结果决定。

use std::fmt;
use std::sync::Arc;

use rusqlite::{OptionalExtension, params};

use crate::clock::Clock;
use crate::data::DataError;
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, LocationNames, ObservedState, Tags};
use crate::reserve::{Reserve, ReserveLayer};
use crate::storage::managed::{Health, ManagedOptions, ManagedStore};
use crate::storage::{Config, Driver, LocationId, ObjectStore};
use crate::util::{hex, random16};

#[derive(Debug, PartialEq, Eq)]
pub struct ControlError(pub String);

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ControlError {}

impl From<DataError> for ControlError {
    fn from(e: DataError) -> Self {
        ControlError(e.to_string())
    }
}

impl From<rusqlite::Error> for ControlError {
    fn from(e: rusqlite::Error) -> Self {
        ControlError(e.to_string())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocationRecord {
    pub id: LocationId,
    pub name: String,
    pub driver: String,
    pub config: Config,
    pub tags: Tags,
    pub desired: DesiredState,
    /// 排空时可以用备用存储位置。只在期望状态是排空时有意义，其余时候是真。
    pub drain_fallback: bool,
    /// 这个存储位置自己的保留空间；`None` 表示沿用文件系统级的设置。
    pub reserve: Option<Reserve>,
    /// 这个存储位置自己的定期检查周期；`None` 表示跟随文件系统级的设置。
    pub check_every: Option<crate::periodic::CheckEvery>,
}

fn encode(config: &Config) -> String {
    config.0.iter().map(|(k, v)| format!("{k}={v}\n")).collect()
}

fn decode(s: &str) -> Config {
    let mut c = Config::new();
    for line in s.lines() {
        if let Some((k, v)) = line.split_once('=') {
            c = c.with(k, v);
        }
    }
    c
}

fn find_driver<'a>(
    drivers: &'a [Arc<dyn Driver>],
    name: &str,
) -> Result<&'a Arc<dyn Driver>, ControlError> {
    drivers
        .iter()
        .find(|d| d.info().name == name)
        .ok_or_else(|| ControlError(format!("没有名为 {name} 的驱动")))
}

/// 添加存储位置：检查配置，接入，要求目录里还没有身份标记，写入标记，再记录。添加之后是待启用，
/// 不接收任何数据，用 [`set_desired`] 启用。
pub fn add(
    meta: &Meta,
    drivers: &[Arc<dyn Driver>],
    clock: &dyn Clock,
    name: &str,
    driver: &str,
    config: Config,
) -> Result<LocationRecord, ControlError> {
    if name.is_empty() {
        return Err(ControlError("名称不能为空".into()));
    }
    if config
        .0
        .iter()
        .any(|(k, v)| k.contains(['=', '\n']) || v.contains('\n'))
    {
        return Err(ControlError("配置项里不能有换行，键里不能有 =".into()));
    }
    let taken: i64 = meta.with(|c| {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM location WHERE name=?1",
            params![name],
            |r| r.get(0),
        )?)
    })?;
    if taken > 0 {
        return Err(ControlError(format!("名称 {name} 已被使用")));
    }
    let d = find_driver(drivers, driver)?;
    d.check(&config).map_err(ControlError)?;
    let store = d
        .open(&config)
        .map_err(|e| ControlError(format!("无法接入：{e}")))?;
    let result = (|| {
        match store.identity() {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(ControlError(
                    "这个存储位置已有身份标记，已被某个文件系统使用，拒绝添加".into(),
                ));
            }
            Err(e) => return Err(ControlError(format!("无法读取身份标记：{e}"))),
        }
        let id = LocationId(random16());
        store
            .init(id)
            .map_err(|e| ControlError(format!("无法写入身份标记：{e}")))?;
        let now = clock.now().0 as i64;
        meta.with(|c| {
            c.execute(
                "INSERT INTO location(location_id, name, driver, config, created_at, desired) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![id.0.as_slice(), name, driver, encode(&config), now, desired_name(DesiredState::Pending)],
            )?;
            Ok(())
        })?;
        Ok(LocationRecord {
            id,
            name: name.into(),
            driver: driver.into(),
            config,
            tags: Tags::new(),
            desired: DesiredState::Pending,
            drain_fallback: true,
            reserve: None,
            check_every: None,
        })
    })();
    // 释放目录上的独占锁，之后由启动时的接入重新持有。
    let _ = store.close();
    result
}

pub fn list(meta: &Meta) -> Result<Vec<LocationRecord>, ControlError> {
    let rows = meta.with(|c| {
        let mut stmt = c.prepare(
            "SELECT location_id, name, driver, config, tags, desired, drain_fallback, reserve,
                    check_every
             FROM location ORDER BY created_at, name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<bool>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row?);
        }
        Ok(v)
    })?;
    rows.into_iter()
        .map(
            |(id, name, driver, config, tags, desired, drain_fallback, reserve, check_every)| {
                let id: [u8; 16] = id
                    .try_into()
                    .map_err(|_| ControlError("存储位置 id 长度不对".into()))?;
                Ok(LocationRecord {
                    id: LocationId(id),
                    name: name.clone(),
                    driver,
                    config: decode(&config),
                    tags: decode_tags(&tags),
                    desired: parse_desired(&desired).ok_or_else(|| {
                        ControlError(format!("存储位置 {name} 的期望状态无法识别：{desired}"))
                    })?,
                    drain_fallback: drain_fallback.unwrap_or(true),
                    reserve: crate::reserve::decode(reserve),
                    check_every: crate::periodic::decode(check_every),
                })
            },
        )
        .collect()
}

/// 各存储位置现在的名字。
pub fn names(meta: &Meta) -> Result<LocationNames, ControlError> {
    Ok(list(meta)?.into_iter().map(|r| (r.id, r.name)).collect())
}

fn decode_tags(s: &str) -> Tags {
    s.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn desired_name(i: DesiredState) -> &'static str {
    match i {
        DesiredState::Pending => "pending",
        DesiredState::Enabled => "enabled",
        DesiredState::ReadOnly => "read-only",
        DesiredState::Offline => "offline",
        DesiredState::Drained => "drained",
    }
}

pub fn parse_desired(s: &str) -> Option<DesiredState> {
    Some(match s {
        "pending" => DesiredState::Pending,
        "enabled" => DesiredState::Enabled,
        "read-only" => DesiredState::ReadOnly,
        "offline" => DesiredState::Offline,
        "drained" => DesiredState::Drained,
        _ => return None,
    })
}

/// 用户能设成的期望状态：待启用不在里面，它只在添加之后、启用之前。
pub fn parse_settable_desired(s: &str) -> Result<DesiredState, ControlError> {
    match parse_desired(s) {
        Some(DesiredState::Pending) => Err(ControlError(
            "不能改回待启用：它只在添加之后、启用之前。不想再往这里放数据时设为只读（read-only）或排空（drained）".into(),
        )),
        Some(d) => Ok(d),
        None => Err(ControlError(
            "期望状态只能是 enabled、read-only、offline、drained".into(),
        )),
    }
}

/// 待启用的只能启用：别的期望状态都是对用着的存储位置说的，经过它们再回到启用就绕过了启用前的预览。
pub(crate) fn check_leaves_pending(
    name: &str,
    from: DesiredState,
    to: DesiredState,
) -> Result<(), ControlError> {
    if from == DesiredState::Pending && to != DesiredState::Enabled {
        return Err(ControlError(format!(
            "存储位置 {name} 还没有启用，里面没有数据：先启用它（enabled），不要了就直接移除"
        )));
    }
    Ok(())
}

fn find_by_name(meta: &Meta, name: &str) -> Result<LocationId, ControlError> {
    list(meta)?
        .into_iter()
        .find(|r| r.name == name)
        .map(|r| r.id)
        .ok_or_else(|| ControlError(format!("没有名为 {name} 的存储位置")))
}

/// 整个文件系统里数据的概况。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overview {
    pub object_count: u64,
    pub object_bytes: u64,
    /// 持久副本数少于要求的 object 数（不算缓存副本）。
    pub under_replicated_count: u64,
    /// 没有任何持久副本、只在缓存里的 object 数。
    pub cache_only_count: u64,
    /// 等待物理删除的文件数。
    pub pending_delete_count: u64,
    /// 被隔离的副本数。它们不算副本：上面几项都不把它们算进去。
    pub quarantined_count: u64,
}

/// 数据概况；`copies` 是策略要求的副本数。
pub fn overview(meta: &Meta, copies: usize) -> Result<Overview, ControlError> {
    Ok(meta.with(|c| {
        let one = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> Result<i64, crate::data::DataError> {
            Ok(c.query_row(sql, p, |r| r.get(0))?)
        };
        let durable = "(SELECT COUNT(*) FROM replica r WHERE r.object_id = o.object_id AND r.expire_at IS NULL AND r.quarantined_at IS NULL)";
        Ok(Overview {
            object_count: one("SELECT COUNT(*) FROM object", &[])? as u64,
            object_bytes: one("SELECT COALESCE(SUM(size), 0) FROM object", &[])? as u64,
            under_replicated_count: one(
                &format!("SELECT COUNT(*) FROM object o WHERE {durable} < ?1"),
                &[&(copies as i64)],
            )? as u64,
            cache_only_count: one(
                &format!("SELECT COUNT(*) FROM object o WHERE {durable} = 0 AND EXISTS (SELECT 1 FROM replica r WHERE r.object_id = o.object_id AND r.quarantined_at IS NULL)"),
                &[],
            )? as u64,
            pending_delete_count: one("SELECT COUNT(*) FROM gc_queue", &[])? as u64,
            quarantined_count: one(
                "SELECT COUNT(*) FROM replica WHERE quarantined_at IS NOT NULL",
                &[],
            )? as u64,
        })
    })?)
}

/// 存储位置标签写得对不对：预览和保存用同一套核对。
pub(crate) fn check_tags(tags: &Tags) -> Result<(), ControlError> {
    if tags
        .iter()
        .any(|(k, v)| k.is_empty() || k.contains(['=', '\n']) || v.contains('\n'))
    {
        return Err(ControlError(
            "标签的键不能为空，不能含 = 或换行，值不能含换行".into(),
        ));
    }
    Ok(())
}

/// 整体替换一个存储位置的标签。
pub fn set_tags(meta: &Meta, name: &str, tags: &Tags) -> Result<(), ControlError> {
    check_tags(tags)?;
    let id = find_by_name(meta, name)?;
    let text: String = tags.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    meta.with(|c| {
        c.execute(
            "UPDATE location SET tags=?1 WHERE location_id=?2",
            params![text, id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 改名。名字不能和别的存储位置重复。
pub fn rename(meta: &Meta, name: &str, new_name: &str) -> Result<(), ControlError> {
    if new_name.is_empty() {
        return Err(ControlError("名字不能为空".into()));
    }
    let id = find_by_name(meta, name)?;
    if name != new_name && list(meta)?.iter().any(|r| r.name == new_name) {
        return Err(ControlError(format!("已有名为 {new_name} 的存储位置")));
    }
    meta.with(|c| {
        c.execute(
            "UPDATE location SET name=?1 WHERE location_id=?2",
            params![new_name, id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 设置存储位置自己的保留空间；`None` 表示沿用文件系统级的设置。
pub fn set_reserve(meta: &Meta, name: &str, reserve: Option<Reserve>) -> Result<(), ControlError> {
    if let Some(r) = &reserve {
        r.validate().map_err(ControlError)?;
    }
    let id = find_by_name(meta, name)?;
    meta.with(|c| {
        c.execute(
            "UPDATE location SET reserve=?1 WHERE location_id=?2",
            params![reserve.map(|r| r.to_string()), id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 设置存储位置自己的定期检查周期；`None` 表示跟随文件系统级的设置。
pub fn set_check_every(
    meta: &Meta,
    name: &str,
    every: Option<crate::periodic::CheckEvery>,
) -> Result<(), ControlError> {
    let id = find_by_name(meta, name)?;
    meta.with(|c| {
        c.execute(
            "UPDATE location SET check_every=?1 WHERE location_id=?2",
            params![every.map(|e| e.to_string()), id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 一个存储位置生效的保留空间：设置的值、来自哪一层、按总空间算出的字节数。
pub fn effective_reserve(
    own: Option<Reserve>,
    global: Option<Reserve>,
    total: Option<u64>,
) -> (Reserve, ReserveLayer, u64) {
    let (r, layer) = crate::reserve::resolve(own, global);
    (r, layer, r.effective(total))
}

/// 设置期望状态。设为排空时可以用备用存储位置，要不用时用 [`drain`]。
pub fn set_desired(meta: &Meta, name: &str, desired: DesiredState) -> Result<(), ControlError> {
    write_desired(meta, name, desired, true)
}

/// 排空一个存储位置。`fallback` 是这次排空可不可以用备用存储位置：可以时，保底份数需要、
/// 别处放不下的副本放到那里，排空能完成；不可以时它们留在这里，排空不会完成。正在排空的
/// 再排空一次就是改这一项。
pub fn drain(meta: &Meta, name: &str, fallback: bool) -> Result<(), ControlError> {
    write_desired(meta, name, DesiredState::Drained, fallback)
}

/// 期望状态和排空时用不用备用存储位置一起写：后者只在排空时记下，改成别的期望状态就清掉。
fn write_desired(
    meta: &Meta,
    name: &str,
    desired: DesiredState,
    drain_fallback: bool,
) -> Result<(), ControlError> {
    let id = find_by_name(meta, name)?;
    if let Some(r) = list(meta)?.iter().find(|r| r.id == id) {
        check_leaves_pending(name, r.desired, desired)?;
    }
    let drain_fallback = (desired == DesiredState::Drained).then_some(drain_fallback);
    meta.with(|c| {
        c.execute(
            "UPDATE location SET desired=?1, drain_fallback=?2 WHERE location_id=?3",
            params![desired_name(desired), drain_fallback, id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 一个存储位置上还有多少东西：排空的进度，也是移除前的预览。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Occupancy {
    /// 这里登记的副本数。被隔离的副本不算副本，另外计数。
    pub replica_count: usize,
    /// 这些副本占的字节数。
    pub replica_bytes: u64,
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
    /// 其中备用副本的数目：因为预期位置和写缓存凑不够保底份数而临时放在这里的缓存副本。
    pub fallback_replica_count: usize,
    /// 这些备用副本占的字节数。
    pub fallback_replica_bytes: u64,
}

pub fn occupancy(meta: &Meta, name: &str) -> Result<Occupancy, ControlError> {
    let id = find_by_name(meta, name)?;
    Ok(meta.with(|c| {
        let loc = id.0.as_slice();
        let (replica_count, replica_bytes): (i64, i64) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(o.stored_size), 0) FROM replica r
             JOIN object o ON o.object_id = r.object_id
             WHERE r.location_id=?1 AND r.quarantined_at IS NULL",
            params![loc],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (only, bytes): (i64, i64) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(o.stored_size), 0) FROM replica r
             JOIN object o ON o.object_id = r.object_id
             WHERE r.location_id=?1 AND r.quarantined_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM replica x
                               WHERE x.object_id = r.object_id AND x.location_id <> ?1
                                 AND x.quarantined_at IS NULL)",
            params![loc],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (quarantined, quarantined_bytes): (i64, i64) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(o.stored_size), 0) FROM replica r
             JOIN object o ON o.object_id = r.object_id
             WHERE r.location_id=?1 AND r.quarantined_at IS NOT NULL",
            params![loc],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (fallback, fallback_bytes): (i64, i64) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(o.stored_size), 0) FROM replica r
             JOIN object o ON o.object_id = r.object_id
             WHERE r.location_id=?1 AND r.quarantined_at IS NULL AND r.fallback=1",
            params![loc],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let pending: i64 = c.query_row(
            "SELECT COUNT(*) FROM gc_queue WHERE location_id=?1",
            params![loc],
            |r| r.get(0),
        )?;
        Ok(Occupancy {
            replica_count: replica_count as usize,
            replica_bytes: replica_bytes as u64,
            only_copy_count: only as usize,
            only_copy_bytes: bytes as u64,
            pending_delete_count: pending as usize,
            quarantined_count: quarantined as usize,
            quarantined_bytes: quarantined_bytes as u64,
            fallback_replica_count: fallback as usize,
            fallback_replica_bytes: fallback_bytes as u64,
        })
    })?)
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
    /// “已移除的存储位置”，条目算未达成。
    pub named_by: Vec<String>,
}

/// 还有设置点名它、因此拒绝移除时，错误的开头。
pub const STILL_NAMED: &str = "这个存储位置还被点名";

/// 强制移除会让几个 object 读不到。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Losses {
    /// 别处没有好副本的：丢失。
    pub lost: usize,
    /// 别处的好副本都在现在读不到的存储位置上的：它们上线之前读不到。
    pub unreadable: usize,
}

impl Losses {
    /// 比用户确认过的（`shown`）糟：丢失的多了，或者读不到的一共多了。原来说丢失的现在只是暂时读不到，
    /// 不算糟。
    fn worse_than(self, shown: Losses) -> bool {
        self.lost > shown.lost || self.lost + self.unreadable > shown.lost + shown.unreadable
    }
}

/// 去掉这个存储位置上的副本之后读不到的 object 有几个；`view` 是现在的存储位置视图，看别处读不读得到。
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
           SELECT r.object_id AS object_id,
                  (SELECT MAX(x.location_id IN ({})) FROM replica x
                   WHERE x.object_id = r.object_id AND x.location_id <> ?1
                     AND x.quarantined_at IS NULL
                     AND NOT EXISTS (SELECT 1 FROM repair_held h
                                     WHERE h.object_id = x.object_id
                                       AND h.location_id = x.location_id)) AS elsewhere
           FROM replica r WHERE r.location_id=?1 AND r.quarantined_at IS NULL)
         SELECT elsewhere, COUNT(*) FROM here
         WHERE elsewhere IS NOT 1
           AND EXISTS (SELECT 1 FROM slice s WHERE s.object_id = here.object_id)
         GROUP BY elsewhere",
        readable.join(", ")
    );
    let mut out = Losses::default();
    let mut st = c.prepare(&sql)?;
    let mut rows = st.query(params![id.0.as_slice()])?;
    while let Some(r) = rows.next()? {
        let count = r.get::<_, i64>(1)? as usize;
        // 空的是没有好副本，0 是有、但都读不到。
        match r.get::<_, Option<i64>>(0)? {
            None => out.lost = count,
            Some(_) => out.unreadable = count,
        }
    }
    Ok(out)
}

/// 丢掉这个存储位置上的副本记录、待删除的记录和暂缓修复的记录。最后一种留着的话，那些 object
/// 总像有一份有问题的副本，多余的副本再也不会移除。
pub(crate) fn forget_replicas(c: &rusqlite::Connection, id: LocationId) -> Result<(), DataError> {
    for table in ["replica", "gc_queue", "repair_held"] {
        c.execute(
            &format!("DELETE FROM {table} WHERE location_id=?1"),
            params![id.0.as_slice()],
        )?;
    }
    Ok(())
}

/// 移除一个存储位置的记录（不动里面的文件）。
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
    remove_up_to(meta, name, force, &view, None)
}

/// 同 [`remove`]；`view` 是现在的存储位置视图，`confirmed` 是用户确认过会读不到的（预览说的），现在比它
/// 多就拒绝：预览之后又往这里写了数据，或者别的存储位置离线了。
pub fn remove_up_to(
    meta: &Meta,
    name: &str,
    force: bool,
    view: &[LocationInfo],
    confirmed: Option<Losses>,
) -> Result<Removed, ControlError> {
    let id = find_by_name(meta, name)?;
    // 恢复出的副本表是旧的：它说这里是空的，后来搬过来的副本也可能在这里。
    crate::recovery::refuse_while_held(meta)?;
    let still_named = |named: &[String]| {
        ControlError(format!(
            "{STILL_NAMED}：{}。先改掉这些设置（没有被引用的副本要求可以删掉），再移除",
            named.join("、")
        ))
    };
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
                return Ok(Err(still_named(&named)));
            }
            if let Some(why) = still_used(&tx, id)? {
                return Ok(Err(ControlError(why)));
            }
        }
        let now = losses(&tx, id, view)?;
        if let Some(shown) = confirmed.filter(|shown| now.worse_than(*shown)) {
            return Ok(Err(ControlError(format!(
                "移除会让 {} 个 object 丢失、{} 个要等别的存储位置上线才读得到，比确认的多（{} 个、{} 个）：预览之后这里有了新的数据，或者别的存储位置离线了。重新预览再决定",
                now.lost, now.unreadable, shown.lost, shown.unreadable
            ))));
        }
        let quarantined: i64 = tx.query_row(
            "SELECT COUNT(*) FROM replica WHERE location_id=?1 AND quarantined_at IS NOT NULL",
            params![loc],
            |r| r.get(0),
        )?;
        forget_replicas(&tx, id)?;
        tx.execute("DELETE FROM location WHERE location_id=?1", params![loc])?;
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
            return Ok(Some(
                "这个存储位置还在使用中：先设为排空（drained）或离线（offline）".into(),
            ));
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
    let waiting = count("SELECT COUNT(*) FROM gc_queue WHERE location_id=?1")?;
    Ok((waiting > 0).then(|| format!("这里还有 {waiting} 个文件等待删除，等回收完成再移除")))
}

/// 存储位置视图：记录里的标签和期望状态，加上这次启动的接入结果（接入成功算在线）。
pub fn view(meta: &Meta, attached: &Attached) -> Result<Vec<LocationInfo>, ControlError> {
    let global = crate::reserve::global(meta)?;
    Ok(list(meta)?
        .into_iter()
        .map(|r| {
            let online = attached.stores.iter().any(|(id, _)| *id == r.id);
            let space = attached
                .managed
                .iter()
                .find(|(id, _)| *id == r.id)
                .map_or((None, None), |(_, m)| m.health().space());
            LocationInfo {
                id: r.id,
                name: r.name,
                tags: r.tags,
                desired: r.desired,
                drain_fallback: r.drain_fallback,
                observed: if online {
                    ObservedState::Online
                } else {
                    ObservedState::Offline
                },
                free: space.1,
                reserve: effective_reserve(r.reserve, global, space.0).2,
            }
        })
        .collect())
}

/// 运行时的存储位置视图：记录里的标签和期望状态（短暂缓存），加上各存储位置当前的健康状态和空间。
/// 接入失败的存储位置、离线的存储位置都是离线。
pub struct LiveLocations {
    meta: Arc<Meta>,
    managed: std::sync::RwLock<Vec<(LocationId, Arc<ManagedStore>)>>,
    /// 记录和文件系统级的保留空间（短暂缓存）。
    cache: std::sync::Mutex<Option<(std::time::Instant, Records)>>,
    ttl: std::time::Duration,
}

impl LiveLocations {
    pub fn new(meta: Arc<Meta>, attached: &Attached) -> Self {
        Self {
            meta,
            managed: std::sync::RwLock::new(attached.managed.clone()),
            cache: std::sync::Mutex::new(None),
            ttl: std::time::Duration::from_secs(1),
        }
    }

    pub fn health_of(&self, id: LocationId) -> Option<Arc<Health>> {
        self.managed
            .read()
            .unwrap()
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, m)| m.health())
    }

    /// 当前接入的所有存储位置的管理句柄。
    pub fn managed(&self) -> Vec<Arc<ManagedStore>> {
        self.managed
            .read()
            .unwrap()
            .iter()
            .map(|(_, m)| m.clone())
            .collect()
    }

    /// 运行中接入一个已经添加（有记录）但还没接入的存储位置。
    pub fn attach_new(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &[Arc<dyn Driver>],
        name: &str,
    ) -> Result<(), String> {
        let rec = list(&self.meta)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|r| r.name == name)
            .ok_or_else(|| format!("没有叫 {name} 的存储位置"))?;
        if self.health_of(rec.id).is_some() {
            return Ok(());
        }
        let store = attach_one(&rec, drivers)?;
        let m = Arc::new(ManagedStore::new(store, ManagedOptions::default()));
        // 先查一次空间：保留空间的判断从第一次写入起就要用。
        let _ = m.stat();
        layer.attach(rec.id, m.clone());
        self.managed.write().unwrap().push((rec.id, m));
        self.invalidate();
        Ok(())
    }

    /// 让下次取视图时重新读记录（改了标签或期望状态之后）。
    /// 不再使用一个存储位置（它的记录已经移除）。
    pub fn detach(&self, layer: &crate::data::DataLayer, id: LocationId) {
        layer.detach(id);
        self.managed.write().unwrap().retain(|(i, _)| *i != id);
        self.invalidate();
    }

    pub fn invalidate(&self) {
        *self.cache.lock().unwrap() = None;
    }

    fn records(&self) -> Records {
        let mut c = self.cache.lock().unwrap();
        if let Some((at, recs)) = c.as_ref()
            && at.elapsed() < self.ttl
        {
            return recs.clone();
        }
        let recs = (
            list(&self.meta).unwrap_or_default(),
            crate::reserve::global(&self.meta).unwrap_or_default(),
        );
        *c = Some((std::time::Instant::now(), recs.clone()));
        recs
    }
}

/// 存储位置的记录，和文件系统级的保留空间。
type Records = (Vec<LocationRecord>, Option<Reserve>);

impl crate::placement::Locations for LiveLocations {
    fn locations(&self) -> Vec<LocationInfo> {
        let (records, global) = self.records();
        records
            .into_iter()
            .map(|r| {
                let h = self.health_of(r.id);
                let online = h.as_ref().is_some_and(|h| h.online());
                let (total, free) = h.as_ref().map_or((None, None), |h| h.space());
                LocationInfo {
                    id: r.id,
                    name: r.name,
                    tags: r.tags,
                    desired: r.desired,
                    drain_fallback: r.drain_fallback,
                    observed: if online {
                        ObservedState::Online
                    } else {
                        ObservedState::Offline
                    },
                    free,
                    reserve: effective_reserve(r.reserve, global, total).2,
                }
            })
            .collect()
    }
}

/// 启动时接入的结果。
pub struct Attached {
    /// 数据层用的存储位置（已经包上并发限制和健康状态）。
    pub stores: Vec<(LocationId, Arc<dyn ObjectStore>)>,
    /// 同一批存储位置的管理句柄，后台探测和存储位置视图用。
    pub managed: Vec<(LocationId, Arc<ManagedStore>)>,
    /// 没能接入的存储位置及原因。数据层只会用接入成功的存储位置。
    pub problems: Vec<(String, String)>,
}

/// 对每个记录的存储位置尝试接入一次，并核对身份标记。
/// 接入一个存储位置：打开实例并核对身份标记。
fn attach_one(
    rec: &LocationRecord,
    drivers: &[Arc<dyn Driver>],
) -> Result<Arc<dyn ObjectStore>, String> {
    let d = find_driver(drivers, &rec.driver).map_err(|e| e.0)?;
    let store = d.open(&rec.config).map_err(|e| e.to_string())?;
    match store.identity() {
        // 身份对上了才独占、清理（接着别的盘时那里的东西一点不动）。
        Ok(Some(id)) if id == rec.id => match store.claim(rec.id) {
            Ok(()) => Ok(Arc::from(store)),
            Err(e) => {
                let _ = store.close();
                Err(e.to_string())
            }
        },
        Ok(Some(other)) => {
            let _ = store.close();
            Err(format!(
                "身份不符：标记是 {}，记录是 {}",
                hex(&other.0),
                hex(&rec.id.0)
            ))
        }
        Ok(None) => {
            let _ = store.close();
            Err("没有身份标记，可能没有挂载".into())
        }
        Err(e) => {
            let _ = store.close();
            Err(e.to_string())
        }
    }
}

pub fn attach_all(meta: &Meta, drivers: &[Arc<dyn Driver>]) -> Result<Attached, ControlError> {
    let mut out = Attached {
        stores: Vec::new(),
        managed: Vec::new(),
        problems: Vec::new(),
    };
    for rec in list(meta)? {
        let attempt = attach_one(&rec, drivers);
        match attempt {
            Ok(store) => {
                let m = Arc::new(ManagedStore::new(store, ManagedOptions::default()));
                // 先查一次空间：保留空间的判断从第一次写入起就要用，一次性的命令没有后台的查询。
                let _ = m.stat();
                out.stores.push((rec.id, m.clone()));
                out.managed.push((rec.id, m));
            }
            Err(reason) => out.problems.push((rec.name, reason)),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{ManualClock, Timestamp};
    use crate::storage::builtin_drivers;

    fn setup() -> (Meta, Vec<Arc<dyn Driver>>, ManualClock) {
        (
            Meta::open_memory().unwrap(),
            builtin_drivers(),
            ManualClock::new(Timestamp(5)),
        )
    }

    /// 添加并启用。
    fn add(
        meta: &Meta,
        drivers: &[Arc<dyn Driver>],
        clock: &dyn Clock,
        name: &str,
        driver: &str,
        config: Config,
    ) -> Result<LocationRecord, ControlError> {
        let rec = super::add(meta, drivers, clock, name, driver, config)?;
        set_desired(meta, name, DesiredState::Enabled)?;
        Ok(rec)
    }

    #[test]
    fn a_new_location_waits_to_be_enabled_and_can_only_be_enabled_or_removed() {
        let (meta, drivers, clock) = setup();
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for (name, dir) in [("a", &a), ("b", &b)] {
            let config = dir_config(dir.path());
            let rec = super::add(&meta, &drivers, &clock, name, "local-dir", config).unwrap();
            assert_eq!(rec.desired, DesiredState::Pending);
        }
        let desired = || list(&meta).unwrap()[0].desired;
        // 标签、保留空间照常能设；别的期望状态不行，也不能设回待启用。
        set_tags(&meta, "a", &Tags::from([("disk".into(), "x".into())])).unwrap();
        for d in ["read-only", "offline", "drained"] {
            let err = set_desired(&meta, "a", parse_settable_desired(d).unwrap()).unwrap_err();
            assert!(err.0.contains("还没有启用"), "{err}");
        }
        assert_eq!(desired(), DesiredState::Pending);
        assert!(parse_settable_desired("pending").is_err());
        assert!(parse_settable_desired("nope").is_err());
        set_desired(&meta, "a", DesiredState::Enabled).unwrap();
        assert_eq!(desired(), DesiredState::Enabled);
        // 没启用过的不用排空，直接移除。
        assert!(remove(&meta, "a", false).is_err());
        assert_eq!(remove(&meta, "b", false).unwrap().lost, 0);
    }

    fn dir_config(p: &std::path::Path) -> Config {
        Config::new().with("path", p.to_str().unwrap())
    }

    #[test]
    fn add_list_and_attach() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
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
        assert_ne!(ra.id, rb.id);
        let listed = list(&meta).unwrap();
        assert_eq!(
            listed.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(listed[0].config, dir_config(a.path()));
        let attached = attach_all(&meta, &drivers).unwrap();
        assert_eq!(attached.stores.len(), 2);
        assert!(attached.problems.is_empty());
    }

    /// 目录里的全部东西（相对路径），用来核对什么都没多、没少。
    fn listing(dir: &std::path::Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                out.push(p.strip_prefix(dir).unwrap().display().to_string());
                if p.is_dir() {
                    dirs.push(p);
                }
            }
        }
        out.sort();
        out
    }

    /// 接入时路径上是别的盘：另一个存储位置（它的 incoming/ 里可能有正在进行的写入），或者用户自己的
    /// 目录。什么也不删、不留锁文件。
    #[test]
    fn attaching_with_the_wrong_disk_connected_changes_nothing_on_it() {
        let (meta, drivers, clock) = setup();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("disk");
        std::fs::create_dir(&path).unwrap();
        add(&meta, &drivers, &clock, "a", "local-dir", dir_config(&path)).unwrap();
        std::fs::rename(&path, root.path().join("mine")).unwrap();
        for marker in [Some("ff".repeat(16)), None] {
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(path.join("incoming")).unwrap();
            if let Some(m) = &marker {
                std::fs::write(path.join(".location"), m).unwrap();
            }
            std::fs::write(path.join("incoming/photo.jpg"), b"mine").unwrap();
            let writing = format!("incoming/filestore-object.{}", "0a".repeat(16));
            std::fs::write(path.join(writing), b"half").unwrap();
            let before = listing(&path);
            let attached = attach_all(&meta, &drivers).unwrap();
            assert!(attached.stores.is_empty());
            assert_eq!(attached.problems.len(), 1);
            assert_eq!(listing(&path), before, "{marker:?}");
        }
        // 接回自己的盘：照常接入，崩溃留下的临时文件清掉。
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::rename(root.path().join("mine"), &path).unwrap();
        let left = path.join(format!("incoming/filestore-object.{}", "0a".repeat(16)));
        std::fs::write(&left, b"half").unwrap();
        assert_eq!(attach_all(&meta, &drivers).unwrap().stores.len(), 1);
        assert!(!left.exists());
    }

    #[test]
    fn adding_a_directory_removes_nothing_from_its_incoming() {
        let (meta, drivers, clock) = setup();
        let writing = format!("incoming/filestore-object.{}", "0a".repeat(16));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("incoming")).unwrap();
        std::fs::write(dir.path().join("incoming/photo.jpg"), b"mine").unwrap();
        std::fs::write(dir.path().join(&writing), b"half").unwrap();
        // 已经属于别的文件系统：拒绝，一点不动。
        std::fs::write(dir.path().join(".location"), "ff".repeat(16)).unwrap();
        let before = listing(dir.path());
        let add_it = |name: &str| {
            add(
                &meta,
                &drivers,
                &clock,
                name,
                "local-dir",
                dir_config(dir.path()),
            )
        };
        assert!(add_it("a").unwrap_err().0.contains("已有身份标记"));
        assert_eq!(listing(dir.path()), before);
        // 用户自己的目录：能添加，原来的文件都在。
        std::fs::remove_file(dir.path().join(".location")).unwrap();
        add_it("a").unwrap();
        assert!(dir.path().join("incoming/photo.jpg").exists());
        assert!(dir.path().join(&writing).exists());
        assert_eq!(attach_all(&meta, &drivers).unwrap().stores.len(), 1);
        assert!(dir.path().join("incoming/photo.jpg").exists());
    }

    #[test]
    fn the_view_carries_free_space_from_attach_and_the_reserve_of_the_first_layer_set() {
        use crate::placement::Locations;
        use crate::reserve::{BUILTIN_RESERVE, set_global};
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        let meta = Arc::new(meta);
        let attached = attach_all(&meta, &drivers).unwrap();
        let live = LiveLocations::new(meta.clone(), &attached);
        let total = attached.managed[0].1.health().space().0.unwrap();
        let reserve = || {
            live.invalidate();
            let v = live.locations();
            assert!(v[0].free.is_some(), "接入时已经查过空间");
            v[0].reserve
        };
        // 都没设置：内置默认。
        assert_eq!(reserve(), BUILTIN_RESERVE.effective(None));
        // 文件系统级的设置整体替换内置默认。
        set_global(&meta, Some(Reserve::parse("5%").unwrap())).unwrap();
        assert_eq!(reserve(), (total as f64 * 0.05).ceil() as u64);
        // 存储位置自己的设置整体替换文件系统级的；写 0 是不保留。
        set_reserve(&meta, "a", Some(Reserve::parse("3MiB").unwrap())).unwrap();
        assert_eq!(reserve(), 3 << 20);
        assert_eq!(
            list(&meta).unwrap()[0].reserve,
            Some(Reserve::parse("3MiB").unwrap())
        );
        set_reserve(&meta, "a", Some(Reserve::NONE)).unwrap();
        assert_eq!(reserve(), 0);
        // 去掉自己的设置：沿用文件系统级的。
        set_reserve(&meta, "a", None).unwrap();
        assert_eq!(reserve(), (total as f64 * 0.05).ceil() as u64);
        assert!(set_reserve(&meta, "nope", None).is_err());
        let bad = Reserve {
            bytes: None,
            percent: Some(101.0),
        };
        assert!(set_reserve(&meta, "a", Some(bad)).is_err());
    }

    #[test]
    fn tags_and_desired_state_persist_and_feed_the_view() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let ra = add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "b",
            "local-dir",
            dir_config(b.path()),
        )
        .unwrap();
        let tags: Tags = [("media".to_string(), "ssd".to_string())].into();
        set_tags(&meta, "a", &tags).unwrap();
        set_desired(&meta, "b", DesiredState::Drained).unwrap();
        assert!(set_tags(&meta, "nope", &tags).is_err());
        let bad: Tags = [("a=b".to_string(), "x".to_string())].into();
        assert!(set_tags(&meta, "a", &bad).is_err());

        let listed = list(&meta).unwrap();
        assert_eq!(listed[0].tags, tags);
        assert_eq!(listed[1].desired, DesiredState::Drained);

        // 拔掉 a 所在的目录的标记：接入失败，视图里是离线。
        std::fs::remove_file(a.path().join(".location")).unwrap();
        let attached = attach_all(&meta, &drivers).unwrap();
        let view = view(&meta, &attached).unwrap();
        let va = view.iter().find(|l| l.id == ra.id).unwrap();
        assert_eq!(va.observed, ObservedState::Offline);
        assert_eq!(va.tags, tags);
        let vb = view.iter().find(|l| l.name == "b").unwrap();
        assert_eq!(
            (vb.observed, vb.desired),
            (ObservedState::Online, DesiredState::Drained)
        );
    }

    #[test]
    fn whether_a_drain_may_use_fallback_locations_is_kept_only_while_draining() {
        let (_, drivers, clock) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let a = tempfile::tempdir().unwrap();
        let meta = Meta::open(&path).unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        let stored = |meta: &Meta| -> (DesiredState, bool, Option<bool>) {
            let r = &list(meta).unwrap()[0];
            let raw = meta
                .with(|c| Ok(c.query_row("SELECT drain_fallback FROM location", [], |r| r.get(0))?))
                .unwrap();
            (r.desired, r.drain_fallback, raw)
        };
        // 没有在排空时没有这一项，按可以用算。
        assert_eq!(stored(&meta), (DesiredState::Enabled, true, None));
        // 不用备用存储位置的排空：记下来，重新打开元数据库之后还在，视图里也是。
        drain(&meta, "a", false).unwrap();
        drop(meta);
        let meta = Meta::open(&path).unwrap();
        assert_eq!(stored(&meta), (DesiredState::Drained, false, Some(false)));
        let attached = attach_all(&meta, &drivers).unwrap();
        let v = &view(&meta, &attached).unwrap()[0];
        assert!(v.drains_without_fallback());
        drop(attached);
        // 再排空一次就是改这一项；不说的排空可以用。
        drain(&meta, "a", true).unwrap();
        assert_eq!(stored(&meta), (DesiredState::Drained, true, Some(true)));
        drain(&meta, "a", false).unwrap();
        set_desired(&meta, "a", DesiredState::Drained).unwrap();
        assert_eq!(stored(&meta), (DesiredState::Drained, true, Some(true)));
        // 改成别的期望状态就清掉；之后再排空，按新的选择。
        for desired in [
            DesiredState::Enabled,
            DesiredState::ReadOnly,
            DesiredState::Offline,
        ] {
            drain(&meta, "a", false).unwrap();
            set_desired(&meta, "a", desired).unwrap();
            assert_eq!(stored(&meta), (desired, true, None));
        }
        assert!(drain(&meta, "nope", false).is_err());
    }

    #[test]
    fn a_directory_that_already_carries_a_marker_is_refused() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        let other = Meta::open_memory().unwrap();
        let err = add(
            &other,
            &drivers,
            &clock,
            "again",
            "local-dir",
            dir_config(a.path()),
        );
        assert!(err.unwrap_err().0.contains("身份标记"));
        assert!(list(&other).unwrap().is_empty());
    }

    #[test]
    fn names_are_unique_and_inputs_are_checked() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "x",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        assert!(
            add(
                &meta,
                &drivers,
                &clock,
                "x",
                "local-dir",
                dir_config(b.path())
            )
            .is_err()
        );
        assert!(add(&meta, &drivers, &clock, "y", "nope", dir_config(b.path())).is_err());
        assert!(add(&meta, &drivers, &clock, "y", "local-dir", Config::new()).is_err());
        assert!(
            add(
                &meta,
                &drivers,
                &clock,
                "",
                "local-dir",
                dir_config(b.path())
            )
            .is_err()
        );
        assert_eq!(list(&meta).unwrap().len(), 1);
    }

    #[test]
    fn a_missing_or_swapped_directory_is_reported_not_attached() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "b",
            "local-dir",
            dir_config(b.path()),
        )
        .unwrap();
        // a 的目录被换成了没有标记的空目录，b 的目录被整个挪走。
        std::fs::remove_file(a.path().join(".location")).unwrap();
        let moved = b.path().with_extension("moved");
        std::fs::rename(b.path(), &moved).unwrap();
        let attached = attach_all(&meta, &drivers).unwrap();
        assert!(attached.stores.is_empty());
        assert_eq!(attached.problems.len(), 2);
        std::fs::rename(&moved, b.path()).unwrap();
    }

    /// 记一个 4 字节的 object，以及它在各存储位置上的副本（`true` 表示被隔离）。
    fn record_object(meta: &Meta, object: u8, replicas: &[(LocationId, bool)]) {
        meta.with(|c| {
            c.execute(
                "INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes)
                 VALUES(?1, 4, 4, 0, 'none', 4)",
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
        change(&ConfigChange::SetFsLevel(PolicyParts {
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
        let refused = remove(&meta, "新名字", false).unwrap_err().0;
        assert!(
            refused.contains("副本要求 快（文件系统级设置 · 写缓存）、备用存储位置"),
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
                .0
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

        // 概况：1 号只有一份持久副本；被隔离的另外计数。
        let v = overview(&meta, 2).unwrap();
        assert_eq!((v.object_count, v.under_replicated_count), (2, 1));
        assert_eq!((v.cache_only_count, v.quarantined_count), (0, 1));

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
        assert_eq!(overview(&meta, 2).unwrap().quarantined_count, 0);
        let left = "SELECT COUNT(*) FROM repair_held WHERE object_id=?1 AND location_id=?2";
        assert_eq!(held(left).unwrap(), 0);
    }
}
