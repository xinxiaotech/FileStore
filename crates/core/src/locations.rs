//! 存储位置管理：记录存储位置，添加时核对并写入身份标记，启动时接入，上线和下线。
//!
//! 记录里带标签和期望状态（待启用、启用、只读、下线、排空）；观察状态（在线、离线）不持久化，
//! 由接入结果和运行中的健康状况决定。接入总要核对身份标记：启动时各接入一次（下线的不接入），
//! 之后由用户上线；不是用户下线的，又能访问之后由常驻进程自动上线（见 [`auto_online`]，每个
//! 存储位置有一个开关）。

mod auto_online;

pub use auto_online::{AutoBack, AutoEvent};

use std::fmt;
use std::sync::Arc;

use rusqlite::{OptionalExtension, params};

use crate::clock::Clock;
use crate::data::DataError;
use crate::keys::{KeyError, KeyId};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, LocationNames, ObservedState, Tags};
use crate::reserve::{Reserve, ReserveLayer};
use crate::storage::managed::{Health, ManagedOptions, ManagedStore, WeakManaged};
use crate::storage::{Config, DriverSource, LocationId, ObjectId, ObjectStore, StorageError};
use crate::util::{hex, random16};

/// 管理存储位置的操作没有做成。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlError {
    /// 没有叫这个名字的存储位置。
    NoSuch(String),
    /// 还有设置点名它（是哪些），不能移除。
    StillNamed(Vec<String>),
    /// 给的名字、标签、配置等不合要求。内容是给用户看的说明。
    Invalid(String),
    /// 现在的状态不允许（例如名字已有、还在使用、读不到）。内容是给用户看的说明。
    NotNow(String),
    Data(DataError),
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSuch(name) => write!(f, "没有名为 {name} 的存储位置"),
            Self::StillNamed(by) => write!(
                f,
                "这个存储位置还被点名：{}。先改掉这些设置（没有被引用的副本要求可以删掉），再移除",
                by.join("、")
            ),
            Self::Invalid(m) | Self::NotNow(m) => write!(f, "{m}"),
            Self::Data(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ControlError {}

impl ControlError {
    /// 同 [`DataError::told`]。
    fn told(self, before: &str, after: &str) -> Self {
        match self {
            Self::Data(e) => Self::Data(e.told(before, after)),
            e => Self::NotNow(format!("{before}{e}{after}")),
        }
    }
}

impl From<KeyError> for ControlError {
    fn from(e: KeyError) -> Self {
        match e {
            KeyError::Control(e) => e,
            KeyError::Damaged(m) => Self::Data(DataError::Meta(m)),
            KeyError::NoMaster(_) | KeyError::Other(_) => Self::NotNow(e.to_string()),
        }
    }
}

impl From<DataError> for ControlError {
    fn from(e: DataError) -> Self {
        ControlError::Data(e)
    }
}

impl From<rusqlite::Error> for ControlError {
    fn from(e: rusqlite::Error) -> Self {
        ControlError::Data(e.into())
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
    /// 这个存储位置自己的保留空间；`None` 表示用整个文件系统的设置。
    pub reserve: Option<Reserve>,
    /// 这个存储位置自己的定期检查周期；`None` 表示用整个文件系统的设置。
    pub check_every: Option<crate::periodic::CheckEvery>,
    /// 离线后自动上线：不是用户下线的，又能访问、确认还是它自己之后自动上线。
    pub auto_online: bool,
    /// 回到的期望状态：下线或排空之前的期望状态（启用或只读），上线和取消排空时回到它。
    /// 不在下线或排空时、或者不知道之前是什么时，是启用。
    pub resume_desired: DesiredState,
    /// 现在写入用的数据密钥；全 0 是不加密。
    pub key_id: KeyId,
}

impl LocationRecord {
    /// 新写的副本要不要加密。
    pub fn encrypted(&self) -> bool {
        !self.key_id.is_plain()
    }

    fn copy_overhead(&self) -> u64 {
        match self.encrypted() {
            true => crate::keys::COPY_OVERHEAD as u64,
            false => 0,
        }
    }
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

/// 添加存储位置：检查配置，接入，要求目录里还没有身份标记，写入标记，再记录。添加之后是待启用，
/// 不接收任何数据，用 [`set_desired`] 启用。
pub fn add(
    meta: &Meta,
    drivers: &dyn DriverSource,
    clock: &dyn Clock,
    name: &str,
    driver: &str,
    config: Config,
) -> Result<LocationRecord, ControlError> {
    add_with(meta, drivers, clock, name, driver, config, false)
}

/// 同 [`add`]；`encrypt` 时从一开始就加密：打开它要用的密钥先存好、读回来核对过，才算添加成功，没有
/// 不加密的内容写进去过。
pub fn add_with(
    meta: &Meta,
    drivers: &dyn DriverSource,
    clock: &dyn Clock,
    name: &str,
    driver: &str,
    config: Config,
    encrypt: bool,
) -> Result<LocationRecord, ControlError> {
    if name.is_empty() {
        return Err(ControlError::Invalid("名称不能为空".into()));
    }
    if config
        .0
        .iter()
        .any(|(k, v)| k.contains(['=', '\n']) || v.contains('\n'))
    {
        return Err(ControlError::Invalid(
            "配置项里不能有换行，键里不能有 =".into(),
        ));
    }
    let taken: i64 = meta.with(|c| {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM location WHERE name=?1",
            params![name],
            |r| r.get(0),
        )?)
    })?;
    if taken > 0 {
        return Err(ControlError::NotNow(format!("名称 {name} 已被使用")));
    }
    if encrypt {
        crate::encryption::ready(meta)?;
    }
    let d = drivers.find(driver).map_err(ControlError::Invalid)?;
    let config = d.complete(config);
    d.check(&config).map_err(ControlError::Invalid)?;
    let store = d
        .open(&config)
        .map_err(|e| ControlError::NotNow(format!("无法接入：{e}")))?;
    let result = (|| {
        match store.identity() {
            Ok(None) => {}
            Ok(Some(found)) => {
                return Err(ControlError::NotNow(format!(
                    "这个存储位置已有身份标记（{found}），已被某个文件系统使用，拒绝添加"
                )));
            }
            Err(e) => return Err(ControlError::NotNow(format!("无法读取身份标记：{e}"))),
        }
        let id = LocationId(random16());
        store.init(id).map_err(|e| {
            take_back(
                store.as_ref(),
                id,
                ControlError::NotNow(format!("无法写入身份标记：{e}")),
            )
        })?;
        let now = clock.now().0 as i64;
        meta.with(|c| {
            c.execute(
                "INSERT INTO location(location_id, name, driver, config, created_at, desired) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![id.0.as_slice(), name, driver, encode(&config), now, desired_name(DesiredState::Pending)],
            )?;
            Ok(())
        })
        .map_err(|e| take_back(store.as_ref(), id, ControlError::from(e).told("没能记下这个存储位置：", "")))?;
        let key_id = if encrypt {
            crate::encryption::turn_on(meta, id, store.as_ref()).map_err(|e| {
                let _ = meta.with(|c| {
                    let tx = c.transaction()?;
                    for table in ["data_key", "location"] {
                        tx.execute(
                            &format!("DELETE FROM {table} WHERE location_id=?1"),
                            params![id.0.as_slice()],
                        )?;
                    }
                    tx.commit()?;
                    Ok(())
                });
                crate::keys::file::remove_all(meta, id, store.as_ref());
                take_back(
                    store.as_ref(),
                    id,
                    ControlError::from(e).told("没能启用加密：", ""),
                )
            })?
        } else {
            KeyId::PLAIN
        };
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
            auto_online: true,
            resume_desired: DesiredState::Enabled,
            key_id,
        })
    })();
    // 释放目录上的独占锁，之后由启动时的接入重新持有。
    let _ = store.close();
    result
}

/// 添加失败（`why`）时标记可能已经写下了，例如驱动写完、没来得及回答就退出了。留着它，再添加时会
/// 说已被别的文件系统使用：是刚生成的 `id` 就撤掉，撤不掉的说清楚要删什么。
fn take_back(store: &dyn ObjectStore, id: LocationId, why: ControlError) -> ControlError {
    // 退出了的驱动隔一会儿才重新启动，等它。
    let begun = std::time::Instant::now();
    let found = loop {
        match store.identity_from_device() {
            Err(_) if begun.elapsed() < std::time::Duration::from_secs(10) => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            r => break r,
        }
    };
    let undone = match found {
        Ok(Some(found)) if found == id => store.claim(id).and_then(|()| store.uninit(id)),
        Ok(_) => return why,
        Err(e) => {
            return why.told("", &format!(
                "。之后读不到那里（{e}），不知道标记写下了没有：再添加时如果说已有身份标记（{id}），\
                 就是这次留下的，删掉它（一般是根目录里的 .location 文件）就能重新添加"
            ));
        }
    };
    why.told("", &match undone {
        Ok(()) => "。写下了的身份标记已经撤掉，可以重新添加".into(),
        Err(_) => format!(
            "。身份标记其实写下了，没能撤掉：再添加之前先删掉它，一般是根目录里的 .location 文件，\
             内容是 {id}"
        ),
    })
}

pub fn list(meta: &Meta) -> Result<Vec<LocationRecord>, DataError> {
    let rows = meta.with(|c| {
        let mut stmt = c.prepare(
            "SELECT location_id, name, driver, config, tags, desired, drain_fallback, reserve,
                    check_every, resume_desired, auto_online, key_id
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
                r.get::<_, Option<String>>(9)?,
                r.get::<_, bool>(10)?,
                crate::keys::key_at(r, 11)?,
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
            |(
                id,
                name,
                driver,
                config,
                tags,
                desired,
                drain_fallback,
                reserve,
                check_every,
                resume,
                auto_online,
                key_id,
            )| {
                let id: [u8; 16] = id
                    .try_into()
                    .map_err(|_| DataError::Meta("存储位置 id 长度不对".into()))?;
                Ok(LocationRecord {
                    id: LocationId(id),
                    name: name.clone(),
                    driver,
                    config: decode(&config),
                    tags: decode_tags(&tags),
                    desired: parse_desired(&desired).ok_or_else(|| {
                        DataError::Meta(format!("存储位置 {name} 的期望状态无法识别：{desired}"))
                    })?,
                    drain_fallback: drain_fallback.unwrap_or(true),
                    reserve: crate::reserve::decode(reserve),
                    check_every: crate::periodic::decode(check_every),
                    auto_online,
                    // 只认启用和只读；读不懂的按启用算。
                    resume_desired: match resume.as_deref().and_then(parse_desired) {
                        Some(DesiredState::ReadOnly) => DesiredState::ReadOnly,
                        _ => DesiredState::Enabled,
                    },
                    key_id,
                })
            },
        )
        .collect()
}

/// 各存储位置现在的名字。
pub fn names(meta: &Meta) -> Result<LocationNames, DataError> {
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

/// 期望状态给人看的说法：设成排空的，这里已经没有副本时是“已排空”，还有时是“排空中”。
pub fn desired_text(meta: &Meta, rec: &LocationRecord) -> Result<&'static str, DataError> {
    if rec.desired == DesiredState::Drained && !has_replicas(meta, rec.id)? {
        return Ok("已排空");
    }
    Ok(rec.desired.label())
}

/// 这里有没有算数的副本。
fn has_replicas(meta: &Meta, id: LocationId) -> Result<bool, DataError> {
    meta.with(|c| {
        Ok(c.query_row(
            "SELECT EXISTS (SELECT 1 FROM replica WHERE location_id=?1 AND quarantined_at IS NULL)",
            params![id.0.as_slice()],
            |r| r.get(0),
        )?)
    })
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
        Some(DesiredState::Pending) => Err(ControlError::Invalid(
            "不能改回待启用：它只在添加之后、启用之前。不想再往这里放数据时设为只读，或者排空"
                .into(),
        )),
        Some(d) => Ok(d),
        None => Err(ControlError::Invalid(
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
        return Err(ControlError::NotNow(format!(
            "存储位置 {name} 还没有启用，里面没有数据：先启用它，不要了就直接移除"
        )));
    }
    Ok(())
}

/// 名为 `name` 的存储位置的记录。
pub fn by_name(meta: &Meta, name: &str) -> Result<LocationRecord, ControlError> {
    let found = list(meta)?.into_iter().find(|r| r.name == name);
    found.ok_or_else(|| ControlError::NoSuch(name.into()))
}

/// 存储位置标签写得对不对：预览和保存用同一套核对。
pub(crate) fn check_tags(tags: &Tags) -> Result<(), ControlError> {
    if tags
        .iter()
        .any(|(k, v)| k.is_empty() || k.contains(['=', '\n']) || v.contains('\n'))
    {
        return Err(ControlError::Invalid(
            "标签的键不能为空，不能含 = 或换行，值不能含换行".into(),
        ));
    }
    Ok(())
}

/// 整体替换一个存储位置的标签。
pub fn set_tags(meta: &Meta, name: &str, tags: &Tags) -> Result<(), ControlError> {
    check_tags(tags)?;
    let id = by_name(meta, name)?.id;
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
        return Err(ControlError::Invalid("名字不能为空".into()));
    }
    let id = by_name(meta, name)?.id;
    if name != new_name && list(meta)?.iter().any(|r| r.name == new_name) {
        return Err(ControlError::NotNow(format!(
            "已有名为 {new_name} 的存储位置"
        )));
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

/// 设置存储位置自己的保留空间；`None` 表示用整个文件系统的设置。
pub fn set_reserve(meta: &Meta, name: &str, reserve: Option<Reserve>) -> Result<(), ControlError> {
    if let Some(r) = &reserve {
        r.validate().map_err(ControlError::Invalid)?;
    }
    let id = by_name(meta, name)?.id;
    meta.with(|c| {
        c.execute(
            "UPDATE location SET reserve=?1 WHERE location_id=?2",
            params![reserve.map(|r| r.to_string()), id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 设置存储位置自己的定期检查周期；`None` 表示用整个文件系统的设置。
pub fn set_check_every(
    meta: &Meta,
    name: &str,
    every: Option<crate::periodic::CheckEvery>,
) -> Result<(), ControlError> {
    let id = by_name(meta, name)?.id;
    meta.with(|c| {
        c.execute(
            "UPDATE location SET check_every=?1 WHERE location_id=?2",
            params![every.map(|e| e.to_string()), id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 打开或关掉离线后自动上线。
pub fn set_auto_online(meta: &Meta, name: &str, on: bool) -> Result<(), ControlError> {
    let id = by_name(meta, name)?.id;
    meta.with(|c| {
        c.execute(
            "UPDATE location SET auto_online=?1 WHERE location_id=?2",
            params![on, id.0.as_slice()],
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

/// 取消排空：回到排空之前的期望状态（启用或只读），返回它。已经搬走的数据不再搬回。
/// 不在排空的存储位置报错。
pub fn cancel_drain(meta: &Meta, name: &str) -> Result<DesiredState, ControlError> {
    let rec = by_name(meta, name)?;
    if let Some(back) = resume(meta, rec.id, DesiredState::Drained)? {
        return Ok(back);
    }
    Err(ControlError::NotNow(format!(
        "{name} 没有在排空（期望状态是{}）",
        rec.desired.label()
    )))
}

/// 期望状态现在还是 `from`（下线或排空）时，改回到它之前的（启用或只读），返回改成了哪个；
/// 已经不是 `from` 时不动，返回 `None`。看和改是同一条语句，不会盖掉这之间用户改的。
fn resume(
    meta: &Meta,
    id: LocationId,
    from: DesiredState,
) -> Result<Option<DesiredState>, ControlError> {
    let back: Option<String> = meta.with(|c| {
        Ok(c.query_row(
            "UPDATE location SET drain_fallback=NULL, resume_desired=NULL,
               desired = CASE resume_desired WHEN 'read-only' THEN 'read-only' ELSE 'enabled' END
             WHERE location_id=?1 AND desired=?2 RETURNING desired",
            params![id.0.as_slice(), desired_name(from)],
            |r| r.get(0),
        )
        .optional()?)
    })?;
    Ok(back.as_deref().and_then(parse_desired))
}

/// 期望状态和排空时用不用备用存储位置一起写：后者只在排空时记下，改成别的期望状态就清掉。
/// 从启用或只读改成下线或排空时记下原来的那个，上线和取消排空时回到它；改回启用或只读时清掉，
/// 下线和排空之间互相改时留着。
fn write_desired(
    meta: &Meta,
    name: &str,
    desired: DesiredState,
    drain_fallback: bool,
) -> Result<(), ControlError> {
    let rec = by_name(meta, name)?;
    check_leaves_pending(name, rec.desired, desired)?;
    let drain_fallback = (desired == DesiredState::Drained).then_some(drain_fallback);
    meta.with(|c| {
        c.execute(
            "UPDATE location SET desired=?1, drain_fallback=?2,
               resume_desired = CASE
                 WHEN ?1 IN ('enabled', 'read-only') THEN NULL
                 WHEN desired IN ('enabled', 'read-only') THEN desired
                 ELSE resume_desired END
             WHERE location_id=?3",
            params![desired_name(desired), drain_fallback, rec.id.0.as_slice()],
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
        return Ok(Some(format!(
            "这里还有 {waiting} 个文件等待删除，等回收完成再移除"
        )));
    }
    let unchecked = crate::unchecked::of(c, id)?.is_some();
    Ok(unchecked.then(|| {
        "元数据库和它可能不是同一个时候的，还没有整个查过它：记录说它是空的，上面也可能有只有这一份的数据。先让它上线检查一遍；接不上了、或者确定不要里面的东西了，再强制移除".into()
    }))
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
            let overhead = r.copy_overhead();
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
                overhead,
            }
        })
        .collect())
}

/// 运行时的存储位置视图：记录里的标签和期望状态（短暂缓存），加上各存储位置当前的健康状态和空间。
/// 接入失败的存储位置、离线的存储位置都是离线。
pub struct LiveLocations {
    meta: Arc<Meta>,
    managed: std::sync::RwLock<Vec<(LocationId, Arc<ManagedStore>)>>,
    /// 没能接入的存储位置和原因。
    problems: std::sync::Mutex<Vec<(LocationId, Problem)>>,
    /// 正在接入、上线或放开的存储位置：同一个存储位置不会同时被接入两次，刚上线的也不会被
    /// 放开。各记各的，接入时访问驱动不拿着任何锁：一个卡住了不耽误别的。
    busy: std::sync::Mutex<std::collections::BTreeSet<LocationId>>,
    /// 不再使用、但还有进行中的调用没结束的驱动实例：它们还拿着目录里的独占锁，重新接入之前
    /// 要先关掉。调用结束之前照样看着它们：盘可能只是慢，也可能没有回应。
    released: std::sync::Mutex<Vec<(LocationId, WeakManaged)>>,
    /// 见过的存储位置的记录：启动时就有的，和之后添加、已经试过接入一次的（见
    /// [`LiveLocations::attach_added`]）。
    known: std::sync::Mutex<std::collections::BTreeSet<LocationId>>,
    /// 记录和整个文件系统的保留空间（短暂缓存）。
    cache: std::sync::Mutex<Option<(std::time::Instant, Records)>>,
    ttl: std::time::Duration,
    /// 离线后自动上线用的状态。
    auto: auto_online::AutoOnline,
}

/// 一个等着上线的存储位置：由用户，或者又能访问之后自动上线（见 `auto`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiting {
    pub id: LocationId,
    pub name: String,
    /// 接入过、使用中丢失的；假是没有接入（启动时或上线时没接入成功，或者没有试过）。
    pub attached: bool,
    /// 又能访问了，只等上线。
    pub reachable: bool,
    /// 会自动上线；`None` 是要用户上线。
    pub auto: Option<AutoBack>,
    /// 为什么离线、为什么没接入；没有出过错时是 `None`。
    pub reason: Option<String>,
}

impl Waiting {
    /// 命令行和日志里的说明：现在怎样，要用户做什么。
    pub fn describe(&self) -> String {
        let name = &self.name;
        let reason = self
            .reason
            .as_ref()
            .map_or(String::new(), |r| format!("（{r}）"));
        if let Some(auto) = &self.auto {
            let now = format!("用 location online {name} 上线，或者在网页上点“上线”");
            let wait = auto_online::duration_text(auto.wait);
            if auto.stuck {
                return format!(
                    "存储位置 {name} 正在自动接入，还没有回应：可能是盘或网络卡住了，检查一下它的连接；这次接入有结果之前不能上线"
                );
            }
            // 试过、失败的：说为什么、什么时候再试，不能说成等着就行。
            if let Some(why) = &auto.failed {
                let failed = format!("上次自动上线失败（{why}）");
                return match auto.back_in {
                    Some(d) => format!(
                        "存储位置 {name} 又能访问了，但{failed}：{}再试；修好之后不想等就{now}",
                        if d.is_zero() {
                            "马上".to_string()
                        } else {
                            format!("约 {}后", auto_online::duration_text(d))
                        }
                    ),
                    None => format!(
                        "存储位置 {name} {}{}，{failed}：能访问之后，连着约 {wait}都能访问就再试；修好之后不想等就{now}",
                        if self.attached {
                            "离线了"
                        } else {
                            "没有接入"
                        },
                        if self.reason.as_ref() == Some(why) {
                            ""
                        } else {
                            &reason
                        },
                    ),
                };
            }
            return match auto.back_in {
                Some(d) if d.is_zero() => format!("存储位置 {name} 又能访问了，马上自动上线"),
                Some(d) => format!(
                    "存储位置 {name} 又能访问了，约 {}后自动上线；不想等就{now}",
                    auto_online::duration_text(d)
                ),
                None => format!(
                    "存储位置 {name} {}{reason}：接回原来的之后，连着约 {wait}都能访问就自动上线；不想等就{now}",
                    if self.attached {
                        "离线了"
                    } else {
                        "没有接入"
                    },
                ),
            };
        }
        if self.reachable {
            format!(
                "存储位置 {name} 又能访问了，但不会自动上线：用 location online {name} 上线，或者在网页上点“上线”"
            )
        } else if self.attached {
            format!(
                "存储位置 {name} 离线了{reason}，不会自动上线：接回后用 location online {name} 上线，或者在网页上点“上线”"
            )
        } else if self.reason.is_some() {
            format!(
                "存储位置 {name} 没有接入{reason}，不会自动再试：接回或修好之后用 location online {name} 上线，或者在网页上点“上线”"
            )
        } else {
            format!(
                "存储位置 {name} 还没有接入，改期望状态不会接入它：用 location online {name} 上线，或者在网页上点“上线”"
            )
        }
    }
}

/// 占着一个存储位置：放开之前别人不能接入、上线或放开它。
struct Claim<'a> {
    live: &'a LiveLocations,
    id: LocationId,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.live.busy.lock().unwrap().remove(&self.id);
    }
}

impl LiveLocations {
    pub fn new(meta: Arc<Meta>, attached: &Attached) -> Self {
        let records = list(&meta).unwrap_or_default();
        let problems = attached
            .problems
            .iter()
            .filter_map(|(name, p)| {
                let r = records.iter().find(|r| &r.name == name)?;
                Some((r.id, p.clone()))
            })
            .collect();
        Self {
            meta,
            managed: std::sync::RwLock::new(attached.managed.clone()),
            problems: std::sync::Mutex::new(problems),
            busy: std::sync::Mutex::default(),
            released: std::sync::Mutex::default(),
            known: std::sync::Mutex::new(records.iter().map(|r| r.id).collect()),
            cache: std::sync::Mutex::new(None),
            ttl: std::time::Duration::from_secs(1),
            auto: Default::default(),
        }
    }

    fn store_of(&self, id: LocationId) -> Option<Arc<ManagedStore>> {
        let managed = self.managed.read().unwrap();
        managed
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, m)| m.clone())
    }

    /// 离线的（没有接入的也算）又能访问了：最近一次探测读到了它自己的身份标记。
    pub fn reachable(&self, id: LocationId) -> bool {
        self.auto.attempting(id)
            || self
                .health_of(id)
                .or_else(|| self.auto.watched_health(id))
                .is_some_and(|h| h.reachable())
    }

    /// 占住一个存储位置；正有人在接入、上线或放开它时返回 `None`，不等。
    fn claim(&self, id: LocationId) -> Option<Claim<'_>> {
        // 占不到时不能造出 `Claim`：丢弃它会放开别人占着的。
        let free = self.busy.lock().unwrap().insert(id);
        free.then(|| Claim { live: self, id })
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

    /// 一个接入着的存储位置的管理句柄。
    pub(crate) fn managed_of(&self, id: LocationId) -> Option<Arc<ManagedStore>> {
        self.store_of(id)
    }

    /// 占住一个存储位置，正有人占着时等一会儿：只用在刚添加的，别处最多正好也在接入它。
    fn claim_soon(&self, id: LocationId) -> Option<Claim<'_>> {
        for _ in 0..100 {
            if let Some(c) = self.claim(id) {
                return Some(c);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        None
    }

    /// 接入别的进程（命令行）刚添加的存储位置，各只试一次，返回接入了哪几个的名字；没接入上的和启动时
    /// 没接入的一样记下原因，之后由用户上线，或者自动上线。
    ///
    /// 只看这个进程没有见过的记录：启动时就有的、判定离线的、下线的这里不碰。刚添加的
    /// 那个盘没有回应时在自己的线程里等，这里最多等几秒。
    pub fn attach_added(
        self: &Arc<Self>,
        layer: &Arc<crate::data::DataLayer>,
        drivers: &Arc<dyn DriverSource>,
    ) -> Vec<String> {
        let added: Vec<LocationRecord> = {
            let records = list(&self.meta).unwrap_or_default();
            let mut known = self.known.lock().unwrap();
            let new = records.into_iter().filter(|r| known.insert(r.id));
            new.filter(|r| r.desired != DesiredState::Offline).collect()
        };
        let mut attached = Vec::new();
        for rec in added {
            let (live, layer, drivers) = (self.clone(), layer.clone(), drivers.clone());
            let (done, wait) = std::sync::mpsc::channel();
            let name = rec.name.clone();
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = done.send(live.attach_once(&layer, drivers.as_ref(), &rec));
            });
            if wait.recv_timeout(std::time::Duration::from_secs(5)) == Ok(true) {
                attached.push(name);
            }
        }
        attached
    }

    /// 接入一个刚添加的存储位置，返回是不是在这里接入的。
    fn attach_once(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &dyn DriverSource,
        rec: &LocationRecord,
    ) -> bool {
        // 占不到：正由添加它的网页请求接入。
        let Some(_claim) = self.claim(rec.id) else {
            return false;
        };
        if self.health_of(rec.id).is_some() {
            return false;
        }
        let mut result = attach_one(&self.meta, rec, drivers);
        // 添加它的命令记下它之后才放开目录里的锁：等它一下。
        for _ in 0..20 {
            match &result {
                Err(AttachError::Busy(_)) => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    result = attach_one(&self.meta, rec, drivers);
                }
                _ => break,
            }
        }
        match result {
            Ok(store) => {
                self.put_attached(layer, rec.id, store, false);
                // 接入期间移除了或者改成了下线的，以用户的为准。
                let wanted = self.still_wanted(rec.id, false).is_ok();
                if !wanted {
                    self.close(layer, rec.id);
                }
                wanted
            }
            Err(e) => {
                self.set_problem(rec.id, e);
                self.invalidate();
                false
            }
        }
    }

    /// 运行中接入一个已经添加（有记录）但还没接入的存储位置。
    pub fn attach_new(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &dyn DriverSource,
        name: &str,
    ) -> Result<(), String> {
        let rec = by_name(&self.meta, name).map_err(|e| e.to_string())?;
        self.known.lock().unwrap().insert(rec.id);
        let _claim = self
            .claim_soon(rec.id)
            .ok_or_else(|| format!("存储位置 {name} 正在接入，还没有结束"))?;
        if self.health_of(rec.id).is_some() {
            return Ok(());
        }
        let store = attach_one(&self.meta, &rec, drivers).map_err(|e| e.to_string())?;
        self.put_attached(layer, rec.id, store, false);
        self.still_wanted(rec.id, false).map(drop).map_err(|e| {
            self.close(layer, rec.id);
            OnlineError::from(e).to_string()
        })
    }

    /// 接入成功的存储位置交给数据层和视图。`auto`：是自动上线，不是用户要的。
    fn put_attached(
        &self,
        layer: &crate::data::DataLayer,
        id: LocationId,
        store: Arc<dyn ObjectStore>,
        auto: bool,
    ) {
        let m = managed(id, store);
        layer.attach(id, m.clone());
        self.managed.write().unwrap().push((id, m));
        self.problems.lock().unwrap().retain(|(i, _)| *i != id);
        self.auto.attached(id, auto);
        self.invalidate();
    }

    /// 不再使用一个存储位置（它的记录已经移除，或者它下线了）。进行中的调用已经拿到的句柄
    /// 不受影响，它们结束后驱动实例随之释放。
    pub fn detach(&self, layer: &crate::data::DataLayer, id: LocationId) {
        layer.detach(id);
        let mut gone = Vec::new();
        self.managed.write().unwrap().retain(|(i, m)| {
            let keep = *i != id;
            if !keep {
                gone.push(m.clone());
            }
            keep
        });
        self.invalidate();
        {
            let mut released = self.released.lock().unwrap();
            released.retain(|(_, s)| s.upgrade().is_some());
            released.extend(gone.iter().map(|m| (id, m.downgrade())));
        }
        // 最后一个句柄放开时驱动会关掉锁文件，卡住的文件系统上这一步也可能不返回：不在这里等。
        let _ = std::thread::Builder::new().spawn(move || drop(gone));
    }

    /// 等着上线的存储位置：期望状态不是下线，却不能用（判定离线的，或者没有接入的）。
    /// 正在确认是不是离线了的不算。
    pub fn waiting(&self) -> Vec<Waiting> {
        list(&self.meta)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.desired != DesiredState::Offline)
            .filter_map(|r| {
                let health = self.health_of(r.id);
                if health
                    .as_ref()
                    .is_some_and(|h| h.online() || h.confirming())
                {
                    return None;
                }
                let reason = match &health {
                    Some(h) => h.last_error().map(|e| e.message),
                    None => self.problem_of(r.id).map(|p| p.text),
                };
                // 刚添加、正在接入的：还没有结果，不用等用户做什么。
                if health.is_none() && reason.is_none() && self.busy.lock().unwrap().contains(&r.id)
                {
                    return None;
                }
                let reachable = self.reachable(r.id);
                let failed = health.is_some() || reason.is_some();
                Some(Waiting {
                    id: r.id,
                    attached: health.is_some(),
                    reachable,
                    auto: self.auto.plan(&r, failed, reachable),
                    name: r.name,
                    reason,
                })
            })
            .collect()
    }

    /// 还有调用没结束的、放开了的实例。
    fn released(&self) -> Vec<(LocationId, ManagedStore)> {
        let released = self.released.lock().unwrap();
        released
            .iter()
            .filter_map(|(id, s)| Some((*id, s.upgrade()?)))
            .collect()
    }

    /// 接入着的，和放开了还有调用没结束的实例。
    fn instances(&self) -> Vec<(LocationId, ManagedStore)> {
        let mut all: Vec<_> = {
            let attached = self.managed.read().unwrap();
            attached
                .iter()
                .map(|(id, m)| (*id, (**m).clone()))
                .collect()
        };
        all.extend(self.released());
        all
    }

    /// 核对放开了、还有调用没结束的实例的身份标记，在后台做，不等：和接入着的一样，没有回应的
    /// 才会判定离线。由后台维护定期调用。
    pub fn check_released(&self) {
        for (_, m) in self.released() {
            if m.in_use() {
                m.check_marker_in_background();
            }
        }
    }

    /// 接入着的、和放开了的存储位置，一共做完了多少次读写删。在变就是还有进展。
    pub fn calls_done(&self) -> u64 {
        let attached: u64 = self.managed().iter().map(|m| m.calls_done()).sum();
        let released = self.released.lock().unwrap();
        attached + released.iter().map(|(_, m)| m.calls_done()).sum::<u64>()
    }

    /// 关掉在线、没有调用在进行的实例，放开它们目录里的锁。停止时最后做：不靠系统在进程退出之后
    /// 才放开（有的系统会晚一会儿，马上再启动就接入不上）。没有回应的不动，关它会卡住。
    pub fn close_idle(&self) {
        for m in self.managed() {
            if m.health().online() && !m.in_use() {
                let _ = m.close();
            }
        }
    }

    /// 有没有接入着的存储位置正在确认是不是离线了：几秒后回到在线，或者判定离线。
    pub fn confirming(&self) -> bool {
        self.managed().iter().any(|m| m.health().confirming())
    }

    /// 停止时用：剩下的调用是不是都卡在没有回应的存储位置里（见 [`ManagedStore::stuck`]，放开了的
    /// 也一样看），是就返回它们的名字。别的存储位置上还有调用在做，或者什么调用都没有时是空的。
    pub fn stuck(&self) -> Vec<String> {
        let mut ids: Vec<LocationId> = Vec::new();
        for (id, m) in self.instances() {
            if m.stuck() {
                ids.push(id);
            } else if m.in_use() {
                return Vec::new();
            }
        }
        let all = names(&self.meta).unwrap_or_default();
        let mut names: Vec<String> = ids.into_iter().map(|id| all.show(id)).collect();
        names.sort();
        names.dedup();
        names
    }

    /// 不再使用一个存储位置，并且马上关掉它的驱动实例（包括之前放开、还有调用没结束的），这样
    /// 才能重新打开它（目录里的独占锁）。还没结束的调用随之失败，它们没写完的临时文件由重新
    /// 打开时清掉。
    fn close(&self, layer: &crate::data::DataLayer, id: LocationId) {
        self.detach(layer, id);
        let open: Vec<_> = self
            .released
            .lock()
            .unwrap()
            .iter()
            .filter(|(i, _)| *i == id)
            .filter_map(|(_, s)| s.upgrade())
            .collect();
        for s in open {
            let _ = s.close();
        }
    }

    /// 没能接入的原因（启动时或上线时），之后接入成功就清掉。
    pub fn problem_of(&self, id: LocationId) -> Option<Problem> {
        self.problems
            .lock()
            .unwrap()
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, p)| p.clone())
    }

    fn set_problem(&self, id: LocationId, problem: impl Into<Problem>) {
        let mut p = self.problems.lock().unwrap();
        p.retain(|(i, _)| *i != id);
        p.push((id, problem.into()));
    }

    /// 放开期望状态是下线、却还接入着的存储位置：不再经数据层访问它，进行中的调用结束后
    /// 驱动实例释放（目录上的锁随之放开）。期望状态可能是别的进程改的，所以直接读记录，不用缓存。
    /// 不访问存储位置，不会卡住。正在上线的跳过，下一次再看。
    pub fn release_taken_offline(&self, layer: &crate::data::DataLayer) {
        let taken_offline = || {
            list(&self.meta)
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.desired == DesiredState::Offline)
                .map(|r| r.id)
                .collect::<Vec<_>>()
        };
        for id in taken_offline() {
            if self.health_of(id).is_none() {
                continue;
            }
            let Some(_claim) = self.claim(id) else {
                continue;
            };
            // 占住之后再看一次：刚才可能正好上线完，期望状态已经不是下线了。
            if taken_offline().contains(&id) {
                self.detach(layer, id);
            }
        }
    }

    /// 上线：重新接入这个存储位置并核对身份标记，一致才交给数据层使用。
    ///
    /// 已经接入、在线（重新读一次身份标记确认）、期望状态不是下线的，什么也不做。离线的（判定离线，或者启动时、上次上线
    /// 时没接入）先关掉原来的实例再重新接入；期望状态是下线的，接入成功后回到下线之前的期望状态
    /// （启用或只读）。接入期间用户改了期望状态或移除了它的，以用户的为准。接入失败时
    /// 它保持离线（没有接入），原因留给视图。
    pub fn bring_online(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &dyn DriverSource,
        name: &str,
    ) -> Result<BroughtOnline, OnlineError> {
        let id = by_name(&self.meta, name)?.id;
        let _claim = self.claim(id).ok_or_else(|| {
            OnlineError::Failed("它正在接入、上线或放开，还没有结束，过一会儿再试".into())
        })?;
        self.reattach(layer, drivers, id, false)
    }

    /// 占住之后的上线。`auto`：是自动上线，不是用户要的：只接着做还要自动上线的（见
    /// [`Self::still_wanted`]），下线的不动。
    fn reattach(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &dyn DriverSource,
        id: LocationId,
        auto: bool,
    ) -> Result<BroughtOnline, OnlineError> {
        if auto {
            self.still_wanted(id, true)?;
        }
        let records = list(&self.meta).map_err(ControlError::from)?;
        let rec = records
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| OnlineError::Failed("它已经被移除了".into()))?;
        if auto && rec.desired == DesiredState::Offline {
            return Err(OnlineError::Unwanted("它的期望状态改成了下线"));
        }
        let current = self.store_of(rec.id);
        // 为什么不能用：不再用原来的实例之后靠它记着，没有重新接入成功也还算意外离线的。
        let mut why = None;
        // 记着在线的也重新读一次标记：盘可能刚被换掉，还没有别的调用发现。
        if rec.desired != DesiredState::Offline
            && let Some(m) = &current
        {
            match m.identity() {
                Ok(_) => return Ok(BroughtOnline::Already),
                // 是本进程的问题，说明不了它怎样：现在的实例照常用，不能关掉。
                Err(StorageError::ProcessLimit(e)) => {
                    return Err(OnlineError::Failed(format!(
                        "没能核对它的身份标记（{e}），它的状态没有变，过一会儿再试"
                    )));
                }
                Err(e) => {
                    let known = m.health().last_error().filter(|_| !m.health().online());
                    why = Some(known.map_or_else(|| e.to_string(), |e| e.message));
                }
            }
        }
        // 先记下再关：文件系统没有回应时，关掉也可能卡很久，这期间已经没有实例可看了。
        if let Some(why) = why {
            self.set_problem(rec.id, why);
        }
        self.close(layer, rec.id);
        let store = match attach_one(&self.meta, rec, drivers) {
            Ok(s) => s,
            Err(e) => {
                let err = match e {
                    AttachError::Mismatch(found) => OnlineError::Mismatch {
                        found,
                        found_name: records
                            .iter()
                            .find(|r| r.id == found)
                            .map(|r| r.name.clone()),
                        expected: rec.id,
                        path: rec.config.get("path").map(str::to_string),
                    },
                    other => OnlineError::Failed(other.to_string()),
                };
                self.set_problem(rec.id, err.to_string());
                if !auto && rec.desired != DesiredState::Offline {
                    self.auto.asked_online(rec.id);
                }
                self.invalidate();
                return Err(err);
            }
        };
        // 接入要花时间，这期间用户可能改了期望状态、或者移除了它：以用户新做的为准。
        // 交给数据层之前看一次，之后再看一次（这两步之间也可能改）。
        if rec.desired == DesiredState::Offline
            && let Err(e) = resume(&self.meta, id, DesiredState::Offline)
        {
            let _ = store.close();
            return Err(OnlineError::Failed(e.to_string()));
        }
        let loss = (self.problem_of(id), self.auto.lost_since(id));
        if let Err(e) = self.still_wanted(id, auto) {
            let _ = store.close();
            self.keep_loss(id, loss, &e);
            return Err(e.into());
        }
        self.put_attached(layer, id, store, auto);
        match self.still_wanted(id, auto) {
            Ok(desired) => Ok(BroughtOnline::Online(desired)),
            Err(e) => {
                self.close(layer, id);
                self.keep_loss(id, loss, &e);
                Err(e.into())
            }
        }
    }

    /// 原来的实例关掉了，却没有接入：还是意外离线的，记着原因和从什么时候起（`loss`），之后照样能
    /// 自动上线。用户下线了、移除了它的不算意外离线，不留。
    fn keep_loss(
        &self,
        id: LocationId,
        loss: (Option<Problem>, Option<auto_online::Lost>),
        e: &Stop,
    ) {
        let (reason, since) = match e {
            Stop::User(_) => (None, None),
            Stop::Paused | Stop::Unknown(_) => loss,
        };
        match reason {
            Some(reason) => self.set_problem(id, reason),
            None => self.problems.lock().unwrap().retain(|(i, _)| *i != id),
        }
        self.auto.set_lost(id, since);
    }

    /// 正在接入的存储位置现在的期望状态；接入期间它被移除了、或者被改成了下线，就不该再接入。
    /// 自动上线的（`auto`），用户关了这个设置、下线过它（又改了回来的也算）、或者常驻进程要停止了，
    /// 也不再接入。
    fn still_wanted(&self, id: LocationId, auto: bool) -> Result<DesiredState, Stop> {
        let now = list(&self.meta).map_err(|e| Stop::Unknown(e.to_string()))?;
        match now.iter().find(|r| r.id == id) {
            Some(r) if r.desired == DesiredState::Offline => {
                Err(Stop::User("接入期间它的期望状态改成了下线，没有接入"))
            }
            Some(r) if auto && !(self.auto.running() && auto_online::may_return(r)) => {
                Err(Stop::Paused)
            }
            Some(_) if auto && self.auto.user_offline(id) => {
                Err(Stop::User("接入期间用户下线过它，没有接入"))
            }
            Some(r) => Ok(r.desired),
            None => Err(Stop::User("接入期间它被移除了")),
        }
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

/// 存储位置的记录，和整个文件系统的保留空间。
type Records = (Vec<LocationRecord>, Option<Reserve>);

impl crate::placement::Locations for LiveLocations {
    /// 有调用没结束的实例（包括放开了的）都已经判定离线。
    fn lost(&self, id: LocationId) -> bool {
        let busy: Vec<ManagedStore> = self
            .instances()
            .into_iter()
            .filter(|(i, m)| *i == id && m.in_use())
            .map(|(_, m)| m)
            .collect();
        !busy.is_empty() && busy.iter().all(|m| m.health().offline_for().is_some())
    }

    fn locations(&self) -> Vec<LocationInfo> {
        let (records, global) = self.records();
        records
            .into_iter()
            .map(|r| {
                let h = self.health_of(r.id);
                let online = h.as_ref().is_some_and(|h| h.online());
                let (total, free) = h.as_ref().map_or((None, None), |h| h.space());
                let overhead = r.copy_overhead();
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
                    overhead,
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
    pub problems: Vec<(String, Problem)>,
}

/// 上线的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroughtOnline {
    /// 已经在线，什么也没做。
    Already,
    /// 重新接入了，身份标记核对过；带着现在的期望状态（下线的回到了下线之前的期望状态）。
    Online(DesiredState),
}

/// 上线失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnlineError {
    /// 读到的身份标记不是这个存储位置的：接错了盘，或者是别的文件系统的存储位置。
    Mismatch {
        expected: LocationId,
        found: LocationId,
        /// 读到的标记属于这个文件系统里的哪个存储位置；不认识时没有。
        found_name: Option<String>,
        /// 配置里的目录（驱动有这一项时）。
        path: Option<String>,
    },
    /// 接入期间用户改了主意（下线、移除、关了自动上线），或者在停止了：不是失败。
    Unwanted(&'static str),
    /// 没有这个存储位置，或者元数据库出错。
    Control(ControlError),
    /// 读不到，或者别的原因。
    Failed(String),
}

/// 接到一半不再接入的原因。
enum Stop {
    /// 用户下线了它，或者移除了它。
    User(&'static str),
    /// 不再自动上线：用户关了这个设置，或者常驻进程要停止了。它仍是意外离线的。
    Paused,
    /// 读不出还要不要它。
    Unknown(String),
}

impl From<ControlError> for OnlineError {
    fn from(e: ControlError) -> Self {
        Self::Control(e)
    }
}

impl From<Stop> for OnlineError {
    fn from(s: Stop) -> Self {
        match s {
            Stop::User(m) => Self::Unwanted(m),
            Stop::Paused => Self::Unwanted("不再自动上线它，没有接入"),
            Stop::Unknown(m) => Self::Failed(m),
        }
    }
}

impl fmt::Display for OnlineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mismatch {
                found, found_name, ..
            } => match found_name {
                Some(n) => write!(
                    f,
                    "身份标记不符：接上的像是存储位置 {n}（{found}），不是这一个。接错盘了吗？"
                ),
                None => write!(
                    f,
                    "身份标记不符：接上的不是这个存储位置（读到的标记是 {found}，这个文件系统里没有它）。接错盘了吗？"
                ),
            },
            Self::Unwanted(m) => write!(f, "{m}"),
            Self::Control(e) => write!(f, "{e}"),
            Self::Failed(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for OnlineError {}

/// 接入一个存储位置失败的原因。
#[derive(Debug)]
enum AttachError {
    /// 身份标记是另一个存储位置的。
    Mismatch(LocationId),
    /// 正被另一个实例占用。
    Busy(String),
    Other(String),
}

impl From<StorageError> for AttachError {
    fn from(e: StorageError) -> Self {
        match e {
            StorageError::Busy(_) => Self::Busy(e.to_string()),
            e => Self::Other(e.to_string()),
        }
    }
}

/// 一个存储位置没能接入的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// 给用户看的说明。
    pub text: String,
    /// 正被另一个实例占用：不是它自己有问题。
    pub busy: bool,
}

impl From<String> for Problem {
    fn from(text: String) -> Self {
        Self { text, busy: false }
    }
}

impl From<AttachError> for Problem {
    fn from(e: AttachError) -> Self {
        Self {
            text: e.to_string(),
            busy: matches!(e, AttachError::Busy(_)),
        }
    }
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mismatch(other) => write!(f, "身份标记不符：标记是 {}", hex(&other.0)),
            Self::Busy(m) | Self::Other(m) => write!(f, "{m}"),
        }
    }
}

/// 接入一个存储位置：打开实例并核对身份标记。
fn attach_one(
    meta: &Meta,
    rec: &LocationRecord,
    drivers: &dyn DriverSource,
) -> Result<Arc<dyn ObjectStore>, AttachError> {
    let d = drivers.find(&rec.driver).map_err(AttachError::Other)?;
    let store = d.open(&rec.config)?;
    // 从设备上读，不靠系统缓存里的：盘没了、它的文件系统还在时，缓存里的标记仍读得到。
    let r = match store.identity_from_device() {
        // 身份对上了才独占、清理（接着别的盘时那里的东西一点不动）。
        Ok(Some(id)) if id == rec.id => match store.claim(rec.id) {
            // 里面有这台机器打不开的内容时不接入：读不懂的副本不是坏了。
            Ok(()) => match crate::keys::file::check_in(
                meta,
                rec.id,
                store.as_ref(),
                rec.desired == DesiredState::Enabled,
            ) {
                Ok(()) => return Ok(Arc::from(store)),
                Err(e) => AttachError::Other(e.to_string()),
            },
            Err(e) => e.into(),
        },
        Ok(Some(other)) => AttachError::Mismatch(other),
        Ok(None) => AttachError::Other("没有身份标记，可能没有挂载".into()),
        Err(e) => e.into(),
    };
    let _ = store.close();
    Err(r)
}

/// 接入之后查第一次空间最多等多久。
const FIRST_STAT: std::time::Duration = std::time::Duration::from_secs(5);

/// 接入了的实例包上管理句柄，先查一次空间：一次性的命令没有后台的查询。
fn managed(id: LocationId, store: Arc<dyn ObjectStore>) -> Arc<ManagedStore> {
    let m = Arc::new(ManagedStore::new(id, store, ManagedOptions::default()));
    m.first_stat(FIRST_STAT);
    m
}

/// 对每个记录的存储位置尝试接入一次，并核对身份标记。期望状态是下线的不接入：它们等用户上线。
pub fn attach_all(meta: &Meta, drivers: &dyn DriverSource) -> Result<Attached, ControlError> {
    let mut out = Attached {
        stores: Vec::new(),
        managed: Vec::new(),
        problems: Vec::new(),
    };
    let records: Vec<_> = list(meta)?
        .into_iter()
        .filter(|r| r.desired != DesiredState::Offline)
        .collect();
    // 同时接入：有一个很久没有回应（网络上的、驱动卡住的）时，只等最慢的那一个，不一个个地等。
    let results: Vec<_> = std::thread::scope(|s| {
        let running: Vec<_> = records
            .iter()
            .map(|rec| {
                s.spawn(move || attach_one(meta, rec, drivers).map(|store| managed(rec.id, store)))
            })
            .collect();
        running
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(AttachError::Other("内部错误：接入时出错".into())))
            })
            .collect()
    });
    for (rec, result) in records.into_iter().zip(results) {
        match result {
            Ok(m) => {
                out.stores.push((rec.id, m.clone()));
                out.managed.push((rec.id, m));
            }
            Err(e) => out.problems.push((rec.name, e.into())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{ManualClock, Timestamp};
    use crate::storage::{Driver, builtin_drivers};

    fn setup() -> (Meta, Vec<Arc<dyn Driver>>, ManualClock) {
        let meta = Meta::open_memory().unwrap();
        meta.init(16, 0).unwrap();
        (meta, builtin_drivers(), ManualClock::new(Timestamp(5)))
    }

    /// 添加并启用。
    fn add(
        meta: &Meta,
        drivers: &dyn DriverSource,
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
            assert!(err.to_string().contains("还没有启用"), "{err}");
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

    /// 添加时元数据库出错，和“现在不允许”分得开；说明里照样有做到哪一步、标记撤掉了没有。
    #[test]
    fn a_metadata_error_while_adding_is_told_as_one() {
        let (meta, drivers, clock) = setup();
        let run = |sql: &str| meta.with(|c| Ok(c.execute_batch(sql)?)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let try_add = |encrypt| {
            let config = dir_config(dir.path());
            add_with(&meta, &drivers, &clock, "a", "local-dir", config, encrypt).unwrap_err()
        };
        // 没有备份过主密钥：现在不允许。
        assert!(matches!(try_add(true), ControlError::NotNow(_)));
        run("CREATE TRIGGER bad BEFORE INSERT ON location BEGIN SELECT RAISE(ABORT, '坏了'); END");
        let e = try_add(false);
        assert!(matches!(e, ControlError::Data(DataError::Meta(_))), "{e:?}");
        let text = e.to_string();
        assert!(
            text.contains("没能记下这个存储位置") && text.contains("坏了"),
            "{text}"
        );
        // 这个驱动撤不掉标记：说了要删哪个文件，删掉再试。
        assert!(text.contains(".location 文件"), "{text}");
        std::fs::remove_file(dir.path().join(".location")).unwrap();
        run("DROP TRIGGER bad; ALTER TABLE master_key RENAME TO gone");
        let e = try_add(true);
        assert!(matches!(e, ControlError::Data(DataError::Meta(_))), "{e:?}");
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
        assert!(
            add_it("a")
                .unwrap_err()
                .to_string()
                .contains("已有身份标记")
        );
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
        // 整个文件系统的设置整体替换内置默认。
        set_global(&meta, Some(Reserve::parse("5%").unwrap())).unwrap();
        assert_eq!(reserve(), (total as f64 * 0.05).ceil() as u64);
        // 存储位置自己的设置整体替换整个文件系统的；写 0 是不保留。
        set_reserve(&meta, "a", Some(Reserve::parse("3MiB").unwrap())).unwrap();
        assert_eq!(reserve(), 3 << 20);
        assert_eq!(
            list(&meta).unwrap()[0].reserve,
            Some(Reserve::parse("3MiB").unwrap())
        );
        set_reserve(&meta, "a", Some(Reserve::NONE)).unwrap();
        assert_eq!(reserve(), 0);
        // 去掉自己的设置：用整个文件系统的。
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
        assert!(err.unwrap_err().to_string().contains("身份标记"));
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

    /// 两块内存盘 a、b 上的文件系统，要求两份副本；数据层用运行时的存储位置视图。
    struct Rig {
        meta: Arc<Meta>,
        mem: Arc<crate::storage::memory::MemoryDriver>,
        drivers: Vec<Arc<dyn Driver>>,
        live: Arc<LiveLocations>,
        layer: crate::data::DataLayer,
        policy: Arc<SharedPolicy>,
    }

    /// 测试中途可以改的策略。
    struct SharedPolicy(std::sync::Mutex<crate::placement::Policy>);

    impl crate::placement::PolicyProvider for SharedPolicy {
        fn policy_of(
            &self,
            _: crate::data::BlobId,
        ) -> Result<crate::placement::Policy, crate::data::DataError> {
            Ok(self.0.lock().unwrap().clone())
        }
    }

    /// 判定离线要在后台再读两次身份标记，等它做完。
    fn wait_offline(m: &ManagedStore) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while m.health().offline_for().is_none() {
            assert!(std::time::Instant::now() < deadline, "没有判定离线");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn rig() -> Rig {
        use crate::placement::{Policy, ReplicaRequirementClause, Selector};
        let mem = Arc::new(crate::storage::memory::MemoryDriver::new());
        let drivers: Vec<Arc<dyn Driver>> = vec![mem.clone()];
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.init(16, 0).unwrap();
        let clock = ManualClock::new(Timestamp(5));
        for n in ["a", "b"] {
            add(
                &meta,
                &drivers,
                &clock,
                n,
                "memory",
                Config::new().with("name", n),
            )
            .unwrap();
        }
        let mut attached = attach_all(&meta, &drivers).unwrap();
        let live = Arc::new(LiveLocations::new(meta.clone(), &attached));
        let policy = Arc::new(SharedPolicy(std::sync::Mutex::new(Policy::new(vec![
            ReplicaRequirementClause::n_of(2, Selector::any()),
        ]))));
        let layer = crate::data::DataLayer::new(
            meta.clone(),
            std::mem::take(&mut attached.stores),
            Arc::new(crate::clock::SystemClock),
            crate::data::Options::default(),
        )
        .unwrap()
        .with_policy(policy.clone())
        .with_locations(live.clone());
        Rig {
            meta,
            mem,
            drivers,
            live,
            layer,
            policy,
        }
    }

    impl Rig {
        fn id(&self, name: &str) -> LocationId {
            by_name(&self.meta, name).unwrap().id
        }

        fn observed(&self, name: &str) -> ObservedState {
            use crate::placement::Locations;
            self.live.invalidate();
            let id = self.id(name);
            self.live
                .locations()
                .into_iter()
                .find(|l| l.id == id)
                .unwrap()
                .observed
        }

        fn store(&self, name: &str) -> Arc<ManagedStore> {
            let id = self.id(name);
            self.live
                .managed
                .read()
                .unwrap()
                .iter()
                .find(|(i, _)| *i == id)
                .unwrap()
                .1
                .clone()
        }

        fn objects_on(&self, name: &str) -> usize {
            self.mem.control(name).unwrap().object_count()
        }

        fn write_file(&self) {
            let id = self.layer.create().unwrap();
            self.layer.write_at(id, 0, b"0123456789").unwrap();
            self.layer.flush(id).unwrap();
            self.layer.wait_background_writes();
        }
    }

    /// 别的进程刚添加的接入一次；启动时就有的、判定离线的、下线的、没接入上的都等用户上线。
    #[test]
    fn locations_added_by_another_process_are_attached_once() {
        let r = rig();
        let layer = Arc::new(r.layer);
        let config = |n: &str| Config::new().with("name", n);
        let clock = ManualClock::new(Timestamp(5));
        let add = |n: &str| super::add(&r.meta, &r.drivers, &clock, n, "memory", config(n));
        let drivers: Arc<dyn DriverSource> = Arc::new(r.drivers.clone());
        let attach = || r.live.attach_added(&layer, &drivers);
        let id = |n: &str| by_name(&r.meta, n).unwrap().id;
        // 启动时就有的 a 判定离线，又能访问了：不碰。
        r.mem.control("a").unwrap().set_offline(true);
        let a = r.live.managed()[0].clone();
        for _ in 0..3 {
            let _ = a.get(crate::storage::ObjectId([1; 16]));
        }
        wait_offline(&a);
        r.mem.control("a").unwrap().set_offline(false);
        assert!(attach().is_empty());
        assert!(a.health().offline_for().is_some());

        for n in ["c", "d", "e"] {
            add(n).unwrap();
        }
        // d 已经不能访问；e 添加之后马上启用又下线了。
        r.mem.control("d").unwrap().set_offline(true);
        set_desired(&r.meta, "e", DesiredState::Enabled).unwrap();
        set_desired(&r.meta, "e", DesiredState::Offline).unwrap();
        assert_eq!(attach(), ["c"]);
        assert!(r.live.health_of(id("c")).is_some_and(|h| h.online()));
        assert!(r.live.problem_of(id("d")).is_some());
        // 只试一次。
        r.mem.control("d").unwrap().set_offline(false);
        set_desired(&r.meta, "e", DesiredState::Enabled).unwrap();
        assert!(attach().is_empty());
        for n in ["d", "e"] {
            assert!(r.live.health_of(id(n)).is_none(), "{n}");
        }
        // 正在被别处接入的等它，不重复接入。
        add("f").unwrap();
        r.live.attach_new(&layer, &r.drivers, "f").unwrap();
        assert!(attach().is_empty());
    }

    /// 接入要好一会儿的（网络上的），接入着的时候不说它没有接入、要用户上线。
    #[test]
    fn a_new_location_is_not_waiting_for_the_user_while_it_is_being_attached() {
        let r = rig();
        let clock = ManualClock::new(Timestamp(5));
        let config = Config::new().with("name", "c");
        super::add(&r.meta, &r.drivers, &clock, "c", "memory", config).unwrap();
        let waits = || r.live.waiting().iter().any(|w| w.name == "c");
        assert!(waits());
        let c = r.mem.control("c").unwrap();
        std::thread::scope(|s| {
            let held = c.hold_until_dropped(crate::storage::memory::Op::Identity);
            s.spawn(|| r.live.attach_new(&r.layer, &r.drivers, "c").unwrap());
            c.wait_held(1);
            let seen = waits();
            drop(held);
            assert!(!seen);
        });
        assert!(!waits());
    }

    /// 查空间很慢的不拖住启动，也不拖住别的：空间先不知道，查到了再补上。
    #[test]
    fn a_location_that_is_slow_to_tell_its_space_does_not_hold_up_the_start() {
        let r = rig();
        let a = r.mem.control("a").unwrap();
        a.set_capacity(Some(1000));
        for m in r.live.managed() {
            m.close().unwrap();
        }
        let held = a.hold_until_dropped(crate::storage::memory::Op::Stat);
        let begun = std::time::Instant::now();
        let attached = attach_all(&r.meta, &r.drivers).unwrap();
        assert!(begun.elapsed() < std::time::Duration::from_secs(30));
        assert!(attached.problems.is_empty());
        let of_a = attached.managed[0].1.health();
        assert_eq!(of_a.space().0, None);
        assert!(
            attached.managed[1..]
                .iter()
                .all(|(_, m)| m.health().online())
        );
        drop(held);
        while of_a.space().0 != Some(1000) {
            assert!(begun.elapsed() < std::time::Duration::from_secs(60));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// 待启用的丢失过、又上线了也还是待启用：只有启用（先有预览）才往那里放数据。
    #[test]
    fn a_location_never_enabled_stays_pending_when_it_is_lost_and_brought_online() {
        let r = rig();
        let config = Config::new().with("name", "c");
        let clock = ManualClock::new(Timestamp(5));
        super::add(&r.meta, &r.drivers, &clock, "c", "memory", config).unwrap();
        r.live.attach_new(&r.layer, &r.drivers, "c").unwrap();
        let c = r.mem.control("c").unwrap();
        c.set_offline(true);
        let m = r.store("c");
        for _ in 0..3 {
            let _ = m.get(crate::storage::ObjectId([1; 16]));
        }
        wait_offline(&m);
        c.set_offline(false);
        let desired = || {
            let list = list(&r.meta).unwrap();
            list.iter().find(|l| l.name == "c").unwrap().desired
        };
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "c"),
            Ok(BroughtOnline::Online(DesiredState::Pending))
        );
        assert_eq!(r.observed("c"), ObservedState::Online);
        assert!(cancel_drain(&r.meta, "c").is_err());
        assert_eq!(desired(), DesiredState::Pending);
        *r.policy.0.lock().unwrap() = crate::placement::Policy::new(vec![
            crate::placement::ReplicaRequirementClause::all_of(crate::placement::Selector::any()),
        ]);
        r.write_file();
        r.layer.reconcile().unwrap();
        let held = (r.objects_on("a"), r.objects_on("b"), r.objects_on("c"));
        assert_eq!(held, (1, 1, 0));
    }

    #[test]
    fn a_location_judged_offline_stays_out_of_use_until_brought_online() {
        let r = rig();
        let a = r.mem.control("a").unwrap();
        // 拔掉 a：连续失败，判定离线。
        a.set_offline(true);
        let m = r.store("a");
        for _ in 0..3 {
            let _ = m.get(crate::storage::ObjectId([1; 16]));
        }
        wait_offline(&m);
        assert_eq!(r.observed("a"), ObservedState::Offline);
        // 又接回来了：探测读到它自己的身份标记，只记下能访问了，仍然离线、不放数据。
        a.set_offline(false);
        m.check();
        assert!(m.health().reachable());
        assert_eq!(r.observed("a"), ObservedState::Offline);
        r.write_file();
        r.layer.reconcile().unwrap();
        assert_eq!((r.objects_on("a"), r.objects_on("b")), (0, 1));
        // 用户上线：重新接入、核对身份标记，回到使用中，调和补上这里的一份。
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Online(DesiredState::Enabled))
        );
        assert_eq!(r.observed("a"), ObservedState::Online);
        assert!(!Arc::ptr_eq(&m, &r.store("a")), "换了新的实例");
        r.layer.reconcile().unwrap();
        assert_eq!((r.objects_on("a"), r.objects_on("b")), (1, 1));
        // 已经在线的再上线一次：什么也不做。
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Already)
        );
    }

    /// 在另一个线程里做 `f`，卡住（5 秒内没做完）就失败。
    fn finishes<T: Send>(what: &str, f: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|s| {
            let h = s.spawn(f);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !h.is_finished() {
                if std::time::Instant::now() >= deadline {
                    eprintln!("卡住了：{what}");
                    std::process::abort();
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            h.join().unwrap()
        })
    }

    #[test]
    fn a_hung_location_does_not_hold_up_bringing_others_online_or_taking_them_offline() {
        use crate::storage::memory::Op;
        let r = rig();
        for n in ["a", "b"] {
            set_desired(&r.meta, n, DesiredState::Offline).unwrap();
        }
        r.live.release_taken_offline(&r.layer);
        let a = r.mem.control("a").unwrap();
        a.hold(Op::Identity);
        std::thread::scope(|s| {
            // a 卡在读身份标记里。
            let hung = s.spawn(|| r.live.bring_online(&r.layer, &r.drivers, "a"));
            a.wait_held(1);
            assert_eq!(
                finishes("上线 b", || r
                    .live
                    .bring_online(&r.layer, &r.drivers, "b")),
                Ok(BroughtOnline::Online(DesiredState::Enabled))
            );
            set_desired(&r.meta, "b", DesiredState::Offline).unwrap();
            finishes("放开 b", || r.live.release_taken_offline(&r.layer));
            assert!(r.live.health_of(r.id("b")).is_none());
            // 同一个存储位置再点一次：马上说还没有结束，不排队。
            let again = finishes("再上线 a", || {
                r.live.bring_online(&r.layer, &r.drivers, "a")
            });
            assert!(again.unwrap_err().to_string().contains("还没有结束"));
            a.release(Op::Identity);
            assert_eq!(
                hung.join().unwrap(),
                Ok(BroughtOnline::Online(DesiredState::Enabled))
            );
        });
    }

    #[test]
    fn the_space_reported_comes_from_the_record_and_does_not_touch_the_locations() {
        use crate::storage::memory::Op;
        let r = rig();
        for n in ["a", "b"] {
            r.mem.control(n).unwrap().set_capacity(Some(1000));
            r.store(n).stat().unwrap();
        }
        r.live.invalidate();
        let (_, before) = r.layer.capacity();
        // a 卡住：报告空间不等它，也不多占一个名额。
        let a = r.mem.control("a").unwrap();
        a.hold(Op::Stat);
        assert_eq!(finishes("报告空间", || r.layer.capacity()), (2000, before));
        assert!(!r.store("a").in_use());
        a.release(Op::Stat);
    }

    #[test]
    fn bringing_online_right_after_taking_offline_does_not_wait_for_calls_in_flight() {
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
        let mut attached = attach_all(&meta, &drivers).unwrap();
        let live = LiveLocations::new(meta.clone(), &attached);
        let layer = crate::data::DataLayer::new(
            meta.clone(),
            std::mem::take(&mut attached.stores),
            Arc::new(crate::clock::SystemClock),
            crate::data::Options::default(),
        )
        .unwrap();
        // 一个还没结束的调用拿着旧的句柄：目录里的独占锁还在它手里。
        let in_flight = attached.managed.pop().unwrap().1;
        set_desired(&meta, "a", DesiredState::Offline).unwrap();
        live.release_taken_offline(&layer);
        assert_eq!(
            live.bring_online(&layer, &drivers, "a"),
            Ok(BroughtOnline::Online(DesiredState::Enabled))
        );
        // 旧的句柄关掉了，那个调用接下来的访问失败，不会和新的实例一起写。
        let id = crate::storage::ObjectId([1; 16]);
        assert_eq!(
            in_flight.put(id, b"x"),
            Err(crate::storage::StorageError::Unavailable)
        );
        live.managed()[0].put(id, b"x").unwrap();
    }

    #[test]
    fn calls_stuck_in_a_location_that_does_not_answer_are_told_apart_from_work_in_progress() {
        use crate::storage::ObjectId;
        use crate::storage::memory::Op;
        let r = rig();
        let (a, b) = (r.mem.control("a").unwrap(), r.mem.control("b").unwrap());
        assert!(r.live.stuck().is_empty());
        let (ma, mb) = (r.store("a"), r.store("b"));
        std::thread::scope(|s| {
            a.hold(Op::Put);
            b.hold(Op::Put);
            s.spawn(|| ma.put(ObjectId([1; 16]), b"x"));
            s.spawn(|| mb.put(ObjectId([1; 16]), b"x"));
            a.wait_held(1);
            b.wait_held(1);
            // a 判定离线了，但 b 上还有没做完的：不算卡住。
            a.swap_identity(None);
            ma.check();
            assert!(r.live.stuck().is_empty());
            // b 做完了：只剩卡在 a 里的。放开 a 之后也还是它。
            b.release(Op::Put);
            while mb.in_use() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(r.live.stuck(), ["a"]);
            r.live.detach(&r.layer, r.id("a"));
            assert_eq!(r.live.stuck(), ["a"]);
            a.release(Op::Put);
        });
        drop(ma);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !r.live.stuck().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn a_slow_location_let_go_of_is_not_stuck_while_its_marker_can_be_read() {
        use crate::storage::ObjectId;
        use crate::storage::memory::Op;
        let r = rig();
        let a = r.mem.control("a").unwrap();
        let ma = r.store("a");
        std::thread::scope(|s| {
            let held = a.hold_until_dropped(Op::Put);
            // 调用自己拿着句柄，和数据层里的写一样；放开之后只剩它拿着。
            let slow = s.spawn(move || ma.put(ObjectId([1; 16]), b"x"));
            a.wait_held(1);
            // 写得慢、但盘好好的时候下线：放开了，还在写。
            set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
            r.live.release_taken_offline(&r.layer);
            for _ in 0..5 {
                r.live.check_released();
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(r.live.stuck().is_empty(), "还在写，不是卡住");
            // 写完的算进展。
            let before = r.live.calls_done();
            drop(held);
            slow.join().unwrap().unwrap();
            assert_ne!(r.live.calls_done(), before);
            assert!(r.live.stuck().is_empty());
        });
    }

    #[test]
    fn a_location_let_go_of_whose_marker_cannot_be_read_is_stuck() {
        use crate::storage::ObjectId;
        use crate::storage::memory::Op;
        let r = rig();
        let ida = r.id("a");
        let a = r.mem.control("a").unwrap();
        let ma = r.store("a");
        std::thread::scope(|s| {
            let held = a.hold_until_dropped(Op::Put);
            s.spawn(move || ma.put(ObjectId([1; 16]), b"x"));
            a.wait_held(1);
            r.live.detach(&r.layer, ida);
            assert!(r.live.stuck().is_empty());
            // 放开之后才卡住的，照样看得出来。
            a.swap_identity(None);
            let settled = |what: &str, stuck: &[&str]| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while r.live.stuck() != stuck {
                    assert!(std::time::Instant::now() < deadline, "{what}");
                    r.live.check_released();
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            };
            settled("读不到自己的身份标记：卡住了", &["a"]);
            // 又读得到了：可能只是慢，接着等。
            a.swap_identity(Some(ida));
            settled("又读得到了", &[]);
            drop(held);
        });
    }

    #[test]
    fn a_write_stuck_in_a_lost_location_goes_to_another_one() {
        use crate::placement::{ReplicaRequirementClause, Selector};
        use crate::storage::memory::Op;
        for released in [false, true] {
            let r = rig();
            r.policy.0.lock().unwrap().durable_requirement =
                vec![ReplicaRequirementClause::n_of(1, Selector::any())];
            let id = r.layer.create().unwrap();
            r.layer.write_at(id, 0, b"0123456789").unwrap();
            std::thread::scope(|s| {
                let controls = ["a", "b"].map(|n| r.mem.control(n).unwrap());
                let mut held = controls
                    .each_ref()
                    .map(|c| Some(c.hold_until_dropped(Op::Put)));
                let flush = s.spawn(|| r.layer.flush(id));
                // 看它写到了哪一个上，另一个放开。
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let stuck = loop {
                    if let Some(i) = ["a", "b"].iter().position(|n| r.store(n).in_use()) {
                        break i;
                    }
                    assert!(std::time::Instant::now() < deadline);
                };
                held[1 - stuck] = None;
                let (name, other) = (["a", "b"][stuck], ["b", "a"][stuck]);
                let m = r.store(name);
                let id_of = r.id(name);
                if released {
                    r.live.detach(&r.layer, id_of);
                }
                // 只是慢、还读得到标记：接着等它，不重复写。
                std::thread::sleep(std::time::Duration::from_millis(100));
                assert_eq!(r.objects_on(other), 0, "{released}");
                // 判定离线：换一个写，这次刷出照样成功。
                controls[stuck].swap_identity(None);
                m.check();
                while !flush.is_finished() {
                    assert!(std::time::Instant::now() < deadline, "刷出没有换地方");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                flush.join().unwrap().unwrap();
                assert_eq!(r.objects_on(other), 1);
                assert_eq!(occupancy(&r.meta, other).unwrap().replica_count, 1);
                // 卡住的那一份登记着，写成与否都有下落：没写成的由回收清理。
                assert_eq!(occupancy(&r.meta, name).unwrap().pending_delete_count, 1);
                // 它后来写成了：和别的后台写完的一样，补记成副本。
                controls[stuck].swap_identity(Some(id_of));
                held[stuck] = None;
                r.layer.wait_background_writes();
                let o = occupancy(&r.meta, name).unwrap();
                assert_eq!((o.replica_count, o.pending_delete_count), (1, 0));
            });
            assert_eq!(r.layer.read_at(id, 0, 10).unwrap(), b"0123456789");
        }
    }

    #[test]
    fn waiting_for_background_writes_ends_once_the_rest_is_in_lost_locations() {
        use crate::storage::memory::Op;
        let r = rig();
        let (a, b) = (r.mem.control("a").unwrap(), r.mem.control("b").unwrap());
        std::thread::scope(|s| {
            let held = b.hold_until_dropped(Op::Put);
            for _ in 0..2 {
                let id = r.layer.create().unwrap();
                r.layer.write_at(id, 0, b"01234").unwrap();
                r.layer.flush(id).unwrap();
            }
            b.wait_held(2);
            assert_eq!(a.object_count(), 2);
            let wait = s.spawn(|| r.layer.wait_background_writes_or_lost());
            // 只是慢：接着等。
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(!wait.is_finished());
            // 判定离线：不再等，说出是哪里的几份。
            b.swap_identity(None);
            r.store("b").check();
            assert_eq!(wait.join().unwrap(), vec![r.id("b"); 2]);
            drop(held);
        });
        r.layer.wait_background_writes();
        assert!(r.layer.wait_background_writes_or_lost().is_empty());
    }

    #[test]
    fn draining_a_location_taken_offline_waits_for_it_to_be_brought_online() {
        use crate::placement::{ReplicaRequirementClause, Selector};
        let r = rig();
        r.policy.0.lock().unwrap().durable_requirement =
            vec![ReplicaRequirementClause::n_of(1, Selector::any())];
        // 一份只写在 a 上。
        set_desired(&r.meta, "b", DesiredState::ReadOnly).unwrap();
        r.live.invalidate();
        r.write_file();
        assert_eq!((r.objects_on("a"), r.objects_on("b")), (1, 0));
        set_desired(&r.meta, "b", DesiredState::Enabled).unwrap();
        // 下线之后再排空：放开了它，只有它有的数据读不出来，搬不走。
        set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
        r.live.release_taken_offline(&r.layer);
        set_desired(&r.meta, "a", DesiredState::Drained).unwrap();
        r.live.invalidate();
        let _ = r.layer.reconcile();
        assert_eq!(occupancy(&r.meta, "a").unwrap().replica_count, 1);
        // 上线之后仍是排空，接着搬。
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Online(DesiredState::Drained))
        );
        r.layer.reconcile().unwrap();
        assert_eq!(occupancy(&r.meta, "a").unwrap().replica_count, 0);
        assert_eq!(r.objects_on("b"), 1);
    }

    /// 上线 a，趁它在读身份标记时做 `meanwhile`，返回上线的结果。
    fn online_while(r: &Rig, meanwhile: impl FnOnce()) -> Result<BroughtOnline, OnlineError> {
        use crate::storage::memory::Op;
        let a = r.mem.control("a").unwrap();
        a.hold(Op::Identity);
        std::thread::scope(|s| {
            let online = s.spawn(|| r.live.bring_online(&r.layer, &r.drivers, "a"));
            a.wait_held(1);
            meanwhile();
            a.release(Op::Identity);
            online.join().unwrap()
        })
    }

    #[test]
    fn a_choice_made_while_bringing_online_is_kept() {
        let r = rig();
        let ida = r.id("a");
        let attached = || r.live.health_of(ida).is_some() || r.layer.has_store(ida);
        let desired = || list(&r.meta).unwrap()[0].desired;
        // 下线的，上线期间用户改成了排空：接入它，期望状态仍是排空。
        set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
        r.live.release_taken_offline(&r.layer);
        assert_eq!(
            online_while(&r, || drain(&r.meta, "a", false).unwrap()),
            Ok(BroughtOnline::Online(DesiredState::Drained))
        );
        assert_eq!(desired(), DesiredState::Drained);
        assert!(!list(&r.meta).unwrap()[0].drain_fallback);
        assert!(attached());
        // 离线的，上线期间用户把它下线了：不接入。
        r.live.close(&r.layer, ida);
        let err = online_while(&r, || {
            set_desired(&r.meta, "a", DesiredState::Offline).unwrap()
        })
        .unwrap_err();
        assert!(err.to_string().contains("下线"), "{err}");
        assert_eq!(desired(), DesiredState::Offline);
        assert!(!attached());
        // 上线期间它被移除了：不留下接入着的实例。
        let err = online_while(&r, || {
            remove(&r.meta, "a", true).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("移除"), "{err}");
        assert!(!attached());
        assert_eq!(list(&r.meta).unwrap().len(), 1);
    }

    #[test]
    fn a_disk_swapped_under_its_directory_is_offline_at_once_and_does_not_count_as_a_copy() {
        use crate::placement::{ReplicaRequirementClause, Selector};
        let r = rig();
        r.write_file();
        assert_eq!((r.objects_on("a"), r.objects_on("b")), (1, 1));
        let (ida, idb) = (r.id("a"), r.id("b"));
        // a 的盘被换掉，目录还在；此后还没有人访问过它。要求降到一份，a、b 里有一份多余。
        r.mem.control("a").unwrap().swap_identity(None);
        r.policy.0.lock().unwrap().durable_requirement =
            vec![ReplicaRequirementClause::n_of(1, Selector::any())];
        let _ = r.layer.reconcile();
        let left: i64 = r
            .meta
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM replica WHERE location_id=?1",
                    params![idb.0.as_slice()],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(left, 1, "b 上的是唯一读得到的一份，不能当多余的移除");
        // 一次调用就看出来了：马上离线，说明原因，不等连续失败。
        assert_eq!(r.observed("a"), ObservedState::Offline);
        let error = r.store("a").health().last_error().unwrap();
        assert!(error.message.contains("身份标记不符"), "{error:?}");
        // 换回原来的盘也不自己回来，要上线。
        r.mem.control("a").unwrap().swap_identity(Some(ida));
        assert!(r.store("a").stat().is_err());
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Online(DesiredState::Enabled))
        );
    }

    #[test]
    fn a_surplus_copy_stays_when_the_other_one_is_on_a_dead_disk_with_a_cached_marker() {
        use crate::placement::{ReplicaRequirementClause, Selector};
        let r = rig();
        r.write_file();
        // a 的盘坏了，身份标记还在系统的缓存里；此后还没有人访问过它。
        let a = r.mem.control("a").unwrap();
        a.set_marker_cached(true);
        a.set_offline(true);
        r.policy.0.lock().unwrap().durable_requirement =
            vec![ReplicaRequirementClause::n_of(1, Selector::any())];
        r.live.invalidate();
        let _ = r.layer.reconcile();
        let left = occupancy(&r.meta, "b").unwrap().replica_count;
        assert_eq!(left, 1, "b 上的是唯一读得到的一份");
    }

    #[test]
    fn bringing_online_a_location_whose_disk_was_just_swapped_does_not_say_it_is_online() {
        let r = rig();
        // 没有任何调用发现它被换掉了，记着的还是在线。
        r.mem.control("a").unwrap().swap_identity(Some(r.id("b")));
        assert_eq!(r.observed("a"), ObservedState::Online);
        let err = r.live.bring_online(&r.layer, &r.drivers, "a").unwrap_err();
        assert!(matches!(err, OnlineError::Mismatch { .. }), "{err}");
        assert_eq!(r.observed("a"), ObservedState::Offline);
    }

    #[test]
    fn bringing_online_keeps_the_working_instance_when_this_process_cannot_read_the_marker() {
        use crate::storage::memory::Op;
        let r = rig();
        let before = r.store("a");
        let a = r.mem.control("a").unwrap();
        a.fail_next(
            Op::Identity,
            StorageError::ProcessLimit("打开的文件太多".into()),
            1,
        );
        let err = r.live.bring_online(&r.layer, &r.drivers, "a").unwrap_err();
        assert!(err.to_string().contains("打开的文件太多"), "{err}");
        // 它本来好好的：照常使用，还是原来的实例。
        assert_eq!(r.observed("a"), ObservedState::Online);
        assert!(Arc::ptr_eq(&before, &r.store("a")));
        assert_eq!(r.live.problem_of(r.id("a")), None);
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Already)
        );
    }

    #[test]
    fn bringing_online_checks_the_identity_marker_and_says_whose_disk_it_is() {
        let r = rig();
        let (ida, idb) = (r.id("a"), r.id("b"));
        r.mem.control("a").unwrap().set_offline(true);
        let m = r.store("a");
        for _ in 0..3 {
            let _ = m.get(crate::storage::ObjectId([1; 16]));
        }
        wait_offline(&m);
        // a 的位置上接的是 b 的盘：拒绝，并说出这像是哪个存储位置；a 保持离线。
        r.meta
            .with(|c| {
                c.execute("UPDATE location SET config='name=b\n' WHERE name='a'", [])?;
                Ok(())
            })
            .unwrap();
        let err = r.live.bring_online(&r.layer, &r.drivers, "a").unwrap_err();
        assert_eq!(
            err,
            OnlineError::Mismatch {
                expected: ida,
                found: idb,
                found_name: Some("b".into()),
                path: None,
            }
        );
        assert!(err.to_string().contains("存储位置 b"), "{err}");
        assert_eq!(r.observed("a"), ObservedState::Offline);
        assert!(
            r.live
                .problem_of(ida)
                .is_some_and(|p| p.text.contains("身份标记不符"))
        );
        // 一块没有标记的新盘：也拒绝。
        r.meta
            .with(|c| {
                c.execute(
                    "UPDATE location SET config='name=blank\n' WHERE name='a'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let err = r.live.bring_online(&r.layer, &r.drivers, "a").unwrap_err();
        assert!(
            matches!(err, OnlineError::Failed(ref m) if m.contains("没有身份标记")),
            "{err}"
        );
        // 换回原来的盘：上线成功，原因清掉。
        r.meta
            .with(|c| {
                c.execute("UPDATE location SET config='name=a\n' WHERE name='a'", [])?;
                Ok(())
            })
            .unwrap();
        r.mem.control("a").unwrap().set_offline(false);
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Online(DesiredState::Enabled))
        );
        assert_eq!(r.observed("a"), ObservedState::Online);
        assert_eq!(r.live.problem_of(ida), None);
    }

    #[test]
    fn bringing_online_a_foreign_directory_is_refused_and_leaves_it_untouched() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let dir = a.path().join("disk");
        std::fs::create_dir(&dir).unwrap();
        add(&meta, &drivers, &clock, "a", "local-dir", dir_config(&dir)).unwrap();
        let meta = Arc::new(meta);
        set_desired(&meta, "a", DesiredState::Offline).unwrap();
        let live = LiveLocations::new(meta.clone(), &attach_all(&meta, &drivers).unwrap());
        let layer = crate::data::DataLayer::new(
            meta.clone(),
            Vec::new(),
            Arc::new(crate::clock::SystemClock),
            crate::data::Options::default(),
        )
        .unwrap();
        // 原来的盘拔走了，同一个路径上接着别的盘：另一个文件系统的，或者不是存储位置的目录。里面的
        // incoming/ 有用户的照片，和名字像临时文件的。
        std::fs::rename(&dir, a.path().join("away")).unwrap();
        let files = [
            dir.join("incoming/photo.jpg"),
            dir.join(format!("incoming/filestore-object.{}", "0a".repeat(16))),
        ];
        std::fs::create_dir_all(dir.join("incoming")).unwrap();
        for f in &files {
            std::fs::write(f, b"mine").unwrap();
        }
        for marker in [None, Some("0b".repeat(16))] {
            if let Some(m) = &marker {
                std::fs::write(dir.join(".location"), m).unwrap();
            }
            let err = live.bring_online(&layer, &drivers, "a").unwrap_err();
            assert_eq!(
                matches!(err, OnlineError::Mismatch { .. }),
                marker.is_some(),
                "{err}"
            );
            assert!(files.iter().all(|f| f.exists()), "{marker:?}");
            assert!(!dir.join(".lock").exists(), "{marker:?}");
            assert_eq!(
                std::fs::read_dir(&dir).unwrap().count(),
                1 + usize::from(marker.is_some())
            );
        }
    }

    #[test]
    fn a_location_taken_offline_is_let_go_and_only_comes_back_through_bringing_online() {
        let r = rig();
        let ida = r.id("a");
        set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
        r.live.release_taken_offline(&r.layer);
        assert!(r.live.health_of(ida).is_none(), "下线之后放开了它");
        // 启动时也不接入下线的存储位置，也不当作没接入的问题。
        let attached = attach_all(&r.meta, &r.drivers).unwrap();
        assert_eq!(attached.managed.len(), 1);
        assert!(attached.problems.is_empty());
        // 只改期望状态不会接入它：它离线，等用户上线。
        set_desired(&r.meta, "a", DesiredState::Enabled).unwrap();
        r.live.release_taken_offline(&r.layer);
        assert_eq!(r.observed("a"), ObservedState::Offline);
        set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
        // 上线：接入、核对，期望状态改回启用。
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Online(DesiredState::Enabled))
        );
        assert_eq!(list(&r.meta).unwrap()[0].desired, DesiredState::Enabled);
        assert_eq!(r.observed("a"), ObservedState::Online);
        r.live.release_taken_offline(&r.layer);
        assert!(r.live.health_of(ida).is_some());
        r.write_file();
        assert_eq!((r.objects_on("a"), r.objects_on("b")), (1, 1));
    }

    #[test]
    fn bringing_online_goes_back_to_read_only_if_it_was_read_only_before() {
        let r = rig();
        let desired = || list(&r.meta).unwrap()[0].clone();
        set_desired(&r.meta, "a", DesiredState::ReadOnly).unwrap();
        set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
        assert_eq!(desired().resume_desired, DesiredState::ReadOnly);
        r.live.release_taken_offline(&r.layer);
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Online(DesiredState::ReadOnly))
        );
        assert_eq!(desired().desired, DesiredState::ReadOnly);
        assert_eq!(
            desired().resume_desired,
            DesiredState::Enabled,
            "回到使用中就清掉"
        );
        // 只读的排空、排空中又下线：记着的仍是只读，上线回到只读（排空随之取消）。
        set_desired(&r.meta, "a", DesiredState::Drained).unwrap();
        set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
        assert_eq!(desired().resume_desired, DesiredState::ReadOnly);
        r.live.release_taken_offline(&r.layer);
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Online(DesiredState::ReadOnly))
        );
        // 启用时下线：上线回到启用。
        set_desired(&r.meta, "a", DesiredState::Enabled).unwrap();
        set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
        r.live.release_taken_offline(&r.layer);
        assert_eq!(
            r.live.bring_online(&r.layer, &r.drivers, "a"),
            Ok(BroughtOnline::Online(DesiredState::Enabled))
        );
        assert_eq!(desired().desired, DesiredState::Enabled);
    }

    #[test]
    fn cancelling_a_drain_goes_back_to_the_state_before_it() {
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
        let desired = || list(&meta).unwrap()[0].desired;
        assert!(
            cancel_drain(&meta, "a")
                .unwrap_err()
                .to_string()
                .contains("没有在排空")
        );
        drain(&meta, "a", false).unwrap();
        assert_eq!(cancel_drain(&meta, "a"), Ok(DesiredState::Enabled));
        assert_eq!(desired(), DesiredState::Enabled);
        assert!(
            list(&meta).unwrap()[0].drain_fallback,
            "不再记着这次排空的选择"
        );
        set_desired(&meta, "a", DesiredState::ReadOnly).unwrap();
        drain(&meta, "a", true).unwrap();
        assert_eq!(cancel_drain(&meta, "a"), Ok(DesiredState::ReadOnly));
        assert_eq!(desired(), DesiredState::ReadOnly);
        assert!(cancel_drain(&meta, "nope").is_err());
    }
}
