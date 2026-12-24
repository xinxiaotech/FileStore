//! 存储位置的记录：添加，改名字、标签、期望状态和各项设置。每次都读写元数据库。

use rusqlite::{OptionalExtension, params};

use crate::clock::Clock;
use crate::data::DataError;
use crate::keys::KeyId;
use crate::locations::ControlError;
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationNames, Tags};
use crate::reserve::{Reserve, ReserveLayer};
use crate::storage::{Config, DriverSource, LocationId, ObjectStore};
use crate::util::random16;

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

    pub(super) fn copy_overhead(&self) -> u64 {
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
pub(super) fn resume(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locations::remove;
    use crate::locations::testing::{add, dir_config, setup};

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
