//! 测试工具：参照模型和随机操作。只在测试时编译。

mod benchmark;
mod compression;
mod confirm;
mod confirm_attack;
pub mod data_layer;
pub mod encryption;
mod fallback;
mod kept_keys;
mod last_look;
mod location_preview;
mod merge_rounds;
mod merging;
pub mod multi_location;
pub mod naming;
pub mod object_store;
mod periodic;
pub mod plug;
mod quarantine;
mod read_order;
mod recovered_keys;
mod recovery;
mod refind;
mod removal;
mod repair_pause;
mod reserve;
mod rules;
mod snapshot;
mod tag_policy;
mod unreadable_segments;

/// 随机测试一半的时候把所有大小放大这么多倍：平时的 object 只有几个字节，小得不会去压缩。
pub(crate) const STRETCHED: u64 = 1024;

/// 把每个字节换成 `unit` 个字节：多数重复它自己（压得动），四分之一换成看着随机的（压不动）。
pub(crate) fn stretch(data: &[u8], unit: u64) -> Vec<u8> {
    if unit == 1 {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len() * unit as usize);
    for &b in data {
        let mut x = u64::from(b) + 1;
        out.extend((0..unit).map(|_| {
            if b % 4 != 0 {
                return b;
            }
            x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            (x >> 56) as u8
        }));
    }
    out
}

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
