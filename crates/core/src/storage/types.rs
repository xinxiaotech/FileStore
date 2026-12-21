use std::collections::BTreeMap;
use std::fmt;

fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8; 16]) -> fmt::Result {
    for b in bytes {
        write!(f, "{b:02x}")?;
    }
    Ok(())
}

/// object 的 id：128 位随机数，由数据层生成。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId(pub [u8; 16]);

impl ObjectId {
    /// 从 32 位十六进制的写法读回来。
    pub fn parse(s: &str) -> Option<Self> {
        crate::util::parse_hex16(s).map(Self)
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({self})")
    }
}

/// 存储位置的 id，写在存储位置的身份标记里。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocationId(pub [u8; 16]);

impl LocationId {
    /// 从 32 位十六进制的写法读回来。
    pub fn parse(s: &str) -> Option<Self> {
        crate::util::parse_hex16(s).map(Self)
    }
}

impl fmt::Display for LocationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl fmt::Debug for LocationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LocationId({self})")
    }
}

/// 空间信息。`None` 表示驱动给不出，不当作错误。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Stat {
    pub total: Option<u64>,
    pub free: Option<u64>,
    /// 所在的底层文件系统的标识：同一个文件系统（分区）上的几个存储位置相同，它们共享空间。
    /// 报告剩余空间时这样的几个只算一次。给不出时 `None`，各算各的。
    pub filesystem: Option<u64>,
}

/// object 大小的限制，单位字节。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// 硬下限：更小的 object 不能放入。
    pub min: u64,
    /// 硬上限：更大的 object 会失败。
    pub max: u64,
    /// 偏好大小：性能上的建议。
    pub preferred: u64,
}

/// 驱动可选声明的能力。数据层只在声明了时才使用。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Capabilities {
    /// 枚举 object。
    pub list: bool,
    /// 读取 object 的一段范围。
    pub read_range: bool,
}

/// 一个实例的配置：键值对。配置项的描述等驱动管理设计后再补。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Config(pub BTreeMap<String, String>);

impl Config {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, key: &str, value: &str) -> Self {
        self.0.insert(key.to_string(), value.to_string());
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }
}

/// 驱动对自己的描述。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverInfo {
    pub name: String,
    pub description: String,
    /// 默认限制；用户可以在存储位置配置里覆盖。
    pub default_limits: Limits,
    pub capabilities: Capabilities,
}
