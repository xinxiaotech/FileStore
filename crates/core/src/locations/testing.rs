//! 各个测试都用的：一个空的元数据库，添加并启用一个存储位置。

use std::sync::Arc;

use super::*;
use crate::clock::{Clock, ManualClock, Timestamp};
use crate::meta::Meta;
use crate::placement::DesiredState;
use crate::storage::{Config, Driver, DriverSource, builtin_drivers};

pub(super) fn setup() -> (Meta, Vec<Arc<dyn Driver>>, ManualClock) {
    let meta = Meta::open_memory().unwrap();
    meta.init(16, 0).unwrap();
    (meta, builtin_drivers(), ManualClock::new(Timestamp(5)))
}

/// 添加并启用。
pub(super) fn add(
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

pub(super) fn dir_config(p: &std::path::Path) -> Config {
    Config::new().with("path", p.to_str().unwrap())
}

/// 目录里的全部东西（相对路径），用来核对什么都没多、没少。
pub(super) fn listing(dir: &std::path::Path) -> Vec<String> {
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
