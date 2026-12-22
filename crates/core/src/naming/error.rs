use std::fmt;

use crate::data::DataError;

#[derive(Debug, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    /// 没有权限（权限位不允许）。
    Access,
    /// 操作不被允许（例如给目录建硬链接、非属主改权限）。
    Perm,
    /// 参数无效（例如把目录移进自己的子树）。
    Invalid,
    NameTooLong,
    /// 扩展属性不存在。
    NoAttr,
    /// 用户写的内容不合要求（例如新文件规则、标签的写法）。内容是给用户看的说明，显示时不加
    /// 前缀。
    Rejected(String),
    /// 用编号等指名的东西不存在（例如没有这个编号的新文件规则）。内容是给用户看的说明。
    NoSuch(String),
    Data(DataError),
    Meta(String),
}

impl FsError {
    /// 对应的 POSIX 错误号，供将来挂载时使用。
    pub fn errno(&self) -> i32 {
        match self {
            Self::NotFound => 2,
            Self::Exists => 17,
            Self::NotDir => 20,
            Self::IsDir => 21,
            Self::NotEmpty => 39,
            Self::Access => 13,
            Self::Perm => 1,
            Self::Invalid => 22,
            Self::NameTooLong => 36,
            Self::NoAttr => 61,
            Self::Rejected(_) => 22,
            Self::NoSuch(_) => 2,
            // 未刷出的数据太多，暂时不接受写入：对应“空间不足”。
            Self::Data(DataError::BufferFull) => 28,
            // 凑不够保底份数，缺的只是空间。
            Self::Data(DataError::MinCopiesNotMet { no_space: true, .. }) => 28,
            Self::Data(_) | Self::Meta(_) => 5,
        }
    }
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "不存在"),
            Self::Exists => write!(f, "已存在"),
            Self::NotDir => write!(f, "不是目录"),
            Self::IsDir => write!(f, "是目录"),
            Self::NotEmpty => write!(f, "目录非空"),
            Self::Access => write!(f, "权限不足"),
            Self::Perm => write!(f, "不允许这个操作"),
            Self::Invalid => write!(f, "参数无效"),
            Self::NameTooLong => write!(f, "名字或目标过长"),
            Self::NoAttr => write!(f, "扩展属性不存在"),
            Self::Rejected(m) | Self::NoSuch(m) => write!(f, "{m}"),
            Self::Data(e) => write!(f, "数据层错误：{e}"),
            Self::Meta(m) => write!(f, "元数据库错误：{m}"),
        }
    }
}

impl std::error::Error for FsError {}

impl FsError {
    /// 核对用户写的内容时数据层给的“不合要求”算作 [`FsError::Rejected`]，别的照旧。
    pub(crate) fn rejected(e: DataError) -> Self {
        match e {
            DataError::Invalid(m) => FsError::Rejected(m),
            other => FsError::Data(other),
        }
    }
}

impl From<DataError> for FsError {
    fn from(e: DataError) -> Self {
        FsError::Data(e)
    }
}

impl From<rusqlite::Error> for FsError {
    fn from(e: rusqlite::Error) -> Self {
        FsError::Meta(e.to_string())
    }
}
