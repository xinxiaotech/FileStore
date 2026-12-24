//! 存储位置管理：记录存储位置，添加时核对并写入身份标记，启动时接入，上线和下线。
//!
//! 记录里带标签和期望状态（待启用、启用、只读、下线、排空）；观察状态（在线、离线）不持久化，
//! 由接入结果和运行中的健康状况决定。接入总要核对身份标记：启动时各接入一次（下线的不接入），
//! 之后由用户上线；不是用户下线的，又能访问之后由常驻进程自动上线（见 [`auto_online`]，每个
//! 存储位置有一个开关）。

mod attach;
mod auto_online;
mod live;
mod records;
mod removal;
#[cfg(test)]
mod testing;

pub use attach::{Attached, Problem, attach_all};
pub use auto_online::{AutoBack, AutoEvent};
pub use live::{BroughtOnline, LiveLocations, OnlineError, Waiting, view};
pub use records::{
    LocationRecord, add, add_with, by_name, cancel_drain, desired_name, desired_text, drain,
    effective_reserve, list, names, parse_desired, parse_settable_desired, rename, set_auto_online,
    set_check_every, set_desired, set_reserve, set_tags,
};
pub(crate) use records::{check_leaves_pending, check_tags};
pub use removal::{LossDigest, Occupancy, Removed, occupancy, remove, remove_confirmed};
pub(crate) use removal::{LossKind, ids};
#[cfg(test)]
pub(crate) use removal::{forget_replicas, losses};

use std::fmt;

use crate::data::DataError;
use crate::keys::KeyError;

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
