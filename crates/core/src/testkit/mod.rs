//! 测试工具：参照模型和随机操作。只在测试时编译。

mod confirm;
mod confirm_attack;
pub mod data_layer;
mod fallback;
mod location_preview;
pub mod multi_location;
pub mod naming;
pub mod object_store;
mod periodic;
mod quarantine;
mod recovery;
mod refind;
mod removal;
mod repair_pause;
mod reserve;
mod rules;
mod snapshot;
mod speed;
mod tag_policy;

/// 记下这几个存储位置（id 和名称），像真的添加、启用过一样：副本只能记在有记录的存储位置上。已经有
/// 记录的不动。
pub(crate) fn record_locations<'a>(
    meta: &crate::meta::Meta,
    locations: impl IntoIterator<Item = (crate::storage::LocationId, &'a str)>,
) {
    meta.with(|c| {
        for (id, name) in locations {
            c.execute(
                "INSERT OR IGNORE INTO location(location_id, name, driver, config, created_at)
                 VALUES(?1, ?2, 'memory', '', 0)",
                rusqlite::params![id.0.as_slice(), name],
            )?;
        }
        Ok(())
    })
    .unwrap();
}
