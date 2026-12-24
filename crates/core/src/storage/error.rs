use std::fmt;

/// 驱动返回的错误，必须落在这些类别里。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageError {
    /// object 不在这个存储位置。
    NotFound,
    /// `put` 的 id 已存在。
    AlreadyExists,
    /// 访问不到（盘被拔掉、网络断开）。
    Unavailable,
    /// 可能重试成功的错误。
    Transient(String),
    /// 没有空间写入。
    NoSpace,
    /// 文件系统或设备是只读的。
    ReadOnly,
    /// 需要用户介入，例如无权限、网盘登录过期。
    NeedsAttention(String),
    /// 正被另一个实例占用，接入不了。内容是驱动说的原因，可以是空的。
    Busy(String),
    /// 身份标记与存储位置记录不一致。
    IdentityMismatch,
    /// 本进程自己的问题，和存储位置无关，例如打开的文件太多。
    ProcessLimit(String),
    /// 调用了驱动没有声明的能力。
    Unsupported,
    /// 打开那里的内容要用的密钥这时没有：不是驱动的错误，说明不了那里的文件好不好。
    NoKey(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "object 不存在"),
            Self::AlreadyExists => write!(f, "object 已存在"),
            Self::Unavailable => write!(f, "存储位置不可用"),
            Self::Transient(m) => write!(f, "临时错误：{m}"),
            Self::NoSpace => write!(f, "空间不足"),
            Self::ReadOnly => write!(f, "只读"),
            Self::NeedsAttention(m) => write!(f, "需要处理：{m}"),
            Self::Busy(m) if m.is_empty() => write!(f, "目录已被另一个实例占用"),
            Self::Busy(m) => write!(f, "目录已被另一个实例占用：{m}"),
            Self::IdentityMismatch => write!(
                f,
                "身份标记不符：目录里现在不是这个存储位置（盘被拔掉、换掉，或者没有挂载）"
            ),
            Self::ProcessLimit(m) => write!(f, "本进程的资源不够：{m}"),
            Self::Unsupported => write!(f, "不支持"),
            Self::NoKey(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for StorageError {}
