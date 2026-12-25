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
    /// object 已经删掉、还没有腾出来的字节数，不算在可用空间里；要合并才腾得出来（见
    /// [`super::ObjectStore::merge_step`]）。删掉就腾出来的驱动不给。
    pub reclaimable: Option<u64>,
    /// 合并要知道的；删掉就腾出来的驱动不给。
    pub merge: Option<MergeSpace>,
}

/// 要靠合并腾出空间的存储位置，和空间有关的几个数。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct MergeSpace {
    /// 有平时就该合并的（见 [`MergeUrgency::Routine`]）。
    pub due: bool,
    /// 照 [`MergeUrgency::LowSpace`] 合并能腾出多少字节。
    pub gain: u64,
    /// 正在合并的这一次已经抄了多少字节：做完、旧的删掉之后还回来。可用空间里已经少了这么多。
    pub copied: u64,
    /// 可用空间要留这么多给合并用，不然删掉多少都腾不出来：到这里就不再接收新数据。
    pub keep_free: u64,
    /// 有几个段文件有读不出来、认不出来的地方（[`SegmentState::Damaged`]、[`SegmentState::Unreadable`]）。
    pub damaged: usize,
}

/// 一个段文件，给人看的（[`super::ObjectStore::segments`]）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentInfo {
    /// `segment/` 里的文件名。
    pub name: String,
    /// 多大；整个读不懂的不知道。
    pub len: Option<u64>,
    /// 在用的 object 几个，连同各自的记录开头一共多少字节。
    pub objects: u64,
    pub live: u64,
    /// 用不着的：删掉了的 object、没写完的尾巴、不用再留的删除记录和以前的目录。合并不了的只算前两样。
    pub unused: u64,
    pub state: SegmentState,
}

/// 一个段文件现在怎样。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SegmentState {
    /// 正往里写。
    Writing,
    /// 不再往里写了，也还不用合并。
    Done,
    /// 用不着的够多了，后台会合并它。
    Due,
    /// 正在合并它。
    Merging,
    /// 里面的都不用了，等着删掉。
    Deleting,
    /// 里面有写过两次的 object，别的段文件读得出来之前分不清哪一份算数，不合并。
    HeldBack,
    /// 有读不出来、认不出来的地方，和原因：不合并也不删，其余的 object 照样读得到。
    Damaged(String),
    /// 整个读不懂，和原因：不知道里面有什么，留着没有动。
    Unreadable(String),
}

impl SegmentState {
    /// 接口里的名字。
    pub fn name(&self) -> &'static str {
        match self {
            Self::Writing => "writing",
            Self::Done => "done",
            Self::Due => "due",
            Self::Merging => "merging",
            Self::Deleting => "deleting",
            Self::HeldBack => "held_back",
            Self::Damaged(_) => "damaged",
            Self::Unreadable(_) => "unreadable",
        }
    }

    /// 坏在哪里。
    pub fn why(&self) -> Option<&str> {
        match self {
            Self::Damaged(why) | Self::Unreadable(why) => Some(why),
            _ => None,
        }
    }
}

/// 盘上还有没有删掉了的内容（[`super::ObjectStore::residue`]）。查过、都清楚才说没有。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Residue {
    /// 一个 object 的内容也没有，删掉的、在用的都没有。
    Empty,
    /// 没有删掉了的。
    None,
    /// 可能有：有删掉了还没有合并的，有读不懂的，或者说不出来。
    #[default]
    Possible,
}

/// 合并到什么程度。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeUrgency {
    /// 平时：用不着的占到一半的才合并，每腾出 1 字节最多抄 1 字节。
    Routine,
    /// 快没有空间了：占一成就合并。
    LowSpace,
    /// 只要还有删掉了的内容就合并，不管占多少：启用加密之后去掉没有加密的旧内容。
    All,
    /// 同上，但只管 [`super::ObjectStore::merge_point`] 在这之前写下的：做的期间又删掉的不管，不然一边有人
    /// 删，一边就一直做不完。
    Before(u64),
}

/// 做了一步合并。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MergeStep {
    /// 抄了多少字节。
    pub copied: u64,
    /// 腾出了多少字节。一次合并要几步时，做完的那一步才有。
    pub freed: u64,
    /// 照这个程度做下去，还能腾出多少字节。
    pub remaining: u64,
    /// 照这个程度没有可做的了。
    pub done: bool,
    /// 有该合并的合并不了。
    pub blocked: Option<MergeBlocked>,
}

/// 为什么合并不了。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeBlocked {
    /// 抄完才能删，盘上放不下。`need`：要先腾出多少字节，说不出时没有。
    NoSpace { need: Option<u64> },
    /// 有读不出来的地方，那个文件留着没有动。
    Unreadable(String),
}

impl fmt::Display for MergeBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSpace { need: Some(n) } => write!(
                f,
                "空间不够：合并要先抄一份再删旧的，还要先腾出 {}",
                crate::reserve::size_text(*n)
            ),
            Self::NoSpace { need: None } => {
                write!(f, "空间不够：合并要先抄一份再删旧的")
            }
            Self::Unreadable(why) => write!(f, "{why}"),
        }
    }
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
