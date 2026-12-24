use std::fmt;

use crate::storage::{ObjectId, StorageError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataError {
    /// blob 不存在（没创建过，或已删除）。
    BlobNotFound,
    /// 读取需要的 object 没有任何可用副本。
    ObjectUnavailable(ObjectId),
    /// 读到的 object 校验和或大小不对。
    Corrupt(ObjectId),
    /// object 存下的字节核对过是对的，却解不开（第二项是原因）：每份副本都一样，不是哪份副本坏了。
    Undecodable(ObjectId, String),
    /// 提交时发现 object 在待删除表里的登记已失效，这次刷出放弃，缓冲保留，可以重试。
    RegistrationLost,
    /// 没有可写的存储位置，或所有存储位置都写入失败。
    Storage(StorageError),
    /// 元数据库错误，或元数据不符合预期。
    Meta(String),
    /// 给的设置不合理（例如份数为零）。内容是给用户看的说明。
    Invalid(String),
    /// 现在的状态不允许这样做（例如恢复后保护期间、看过之后又变了）。内容是给用户看的说明。
    NotNow(String),
    /// 没有配置任何存储位置。
    NoLocation,
    /// 写成的副本凑不够保底份数，写入失败，数据没有存下：要 `need` 份，按计数键算只凑得出
    /// `reached` 份。`reason` 是给用户看的原因（哪些存储位置写失败、离线、只读、没有空间）；
    /// `no_space` 表示缺的只是空间。
    MinCopiesNotMet {
        need: usize,
        reached: usize,
        no_space: bool,
        reason: String,
    },
    /// 内存里还没刷出的数据太多，刷出又没能成功，暂时不再接受写入。
    BufferFull,
    /// 要放副本的存储位置上有这个 object 被隔离的副本：用户删掉它之前不能再放一份。
    Quarantined(ObjectId),
}

impl DataError {
    /// 说明前后各加一段。元数据库出错的还是元数据库出错，别的都成了“现在的状态不允许”。
    pub(crate) fn told(self, before: &str, after: &str) -> Self {
        match self {
            Self::Meta(m) => Self::Meta(format!("{before}{m}{after}")),
            e => Self::NotNow(format!("{before}{e}{after}")),
        }
    }
}

impl fmt::Display for DataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlobNotFound => write!(f, "blob 不存在"),
            Self::ObjectUnavailable(id) => write!(f, "object {id} 没有可用的副本"),
            Self::Corrupt(id) => write!(f, "object {id} 校验失败"),
            Self::Undecodable(id, why) => write!(
                f,
                "object {id} 存下的内容没有损坏，但解不开：{why}。每份副本都一样，不是存储位置的问题"
            ),
            Self::RegistrationLost => write!(f, "待删除表里的登记已失效"),
            Self::Storage(e) => write!(f, "存储层错误：{e}"),
            Self::Meta(m) => write!(f, "元数据库错误：{m}"),
            Self::Invalid(m) | Self::NotNow(m) => write!(f, "{m}"),
            Self::NoLocation => write!(f, "没有可用的存储位置"),
            Self::MinCopiesNotMet {
                need,
                reached,
                no_space,
                reason,
            } => write!(
                f,
                "{}凑不够保底份数：要 {need} 份，只凑得出 {reached} 份。{reason}",
                if *no_space { "空间不足，" } else { "" }
            ),
            Self::BufferFull => write!(f, "未刷出的数据太多，刷出失败，暂不接受写入"),
            Self::Quarantined(id) => write!(
                f,
                "这个存储位置上有 object {id} 被隔离的副本，删掉它之前不能再放一份"
            ),
        }
    }
}

impl std::error::Error for DataError {}

impl From<rusqlite::Error> for DataError {
    fn from(e: rusqlite::Error) -> Self {
        DataError::Meta(e.to_string())
    }
}

impl From<StorageError> for DataError {
    fn from(e: StorageError) -> Self {
        DataError::Storage(e)
    }
}
