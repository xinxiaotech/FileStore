//! 被隔离的副本。
//!
//! 隔离是副本记录上的一个状态：修复时给损坏或丢失的副本标上。被隔离的副本不满足预期位置的
//! 条目、不算进保底份数、读取不用，记录和文件都留着，用户确认之后才删除。它的文件还占着
//! 那个存储位置上这个 object 的名字，所以用户删掉它之前，那里不再放这个 object 的新副本。

use super::DataError;

/// 副本被隔离的原因，存成副本记录里的一个名字。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuarantineReason {
    /// 文件在，内容和记录的大小或校验和对不上。
    Corrupt,
    /// 文件不在。
    Missing,
}

impl QuarantineReason {
    /// 存进元数据库、给接口用的名字。
    pub fn name(self) -> &'static str {
        match self {
            Self::Corrupt => "corrupt",
            Self::Missing => "missing",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "corrupt" => Self::Corrupt,
            "missing" => Self::Missing,
            _ => return None,
        })
    }
}

/// 读副本记录里的隔离原因。认不出的名字是元数据不符合预期。
pub(super) fn reason_of(name: Option<&str>) -> Result<QuarantineReason, DataError> {
    name.and_then(QuarantineReason::parse)
        .ok_or_else(|| DataError::Meta(format!("副本的隔离原因无法识别：{name:?}")))
}
