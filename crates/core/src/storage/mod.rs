//! 存储层：驱动接口、错误分类，以及内存驱动。

pub mod contract;
mod error;
pub mod external;
pub mod local;
pub mod managed;
pub mod memory;
mod root;
pub mod segments;
pub(crate) mod sys;
pub(super) mod types;

pub use error::StorageError;

/// 每个线程经存储管理器读写了多少字节：后台任务在自己的线程里执行，靠它按任务限速。
pub mod meter {
    use std::cell::Cell;

    thread_local! {
        static BYTES: Cell<u64> = const { Cell::new(0) };
    }

    /// 记下这个线程读写了 `n` 字节。
    pub fn add(n: u64) {
        BYTES.with(|b| b.set(b.get().saturating_add(n)));
    }

    /// 这个线程上次取走之后读写的字节数，取走后清零。
    pub fn take() -> u64 {
        BYTES.with(|b| b.replace(0))
    }
}
/// 按名字找驱动的地方：内置的一张表，或者连同这台机器上装着的外部驱动（见 [`external::Registry`]）。
pub trait DriverSource: Send + Sync {
    /// 找不到、用不了时说明原因，给用户看。每次现找：外部驱动可能在运行中启用、停用。
    fn find(&self, name: &str) -> Result<std::sync::Arc<dyn Driver>, String>;
}

impl DriverSource for Vec<std::sync::Arc<dyn Driver>> {
    fn find(&self, name: &str) -> Result<std::sync::Arc<dyn Driver>, String> {
        self.iter()
            .find(|d| d.info().name == name)
            .cloned()
            .ok_or_else(|| format!("没有名为 {name} 的驱动"))
    }
}

/// 内置驱动的静态注册表：把数据放在本机目录里的两种。内存驱动只用于测试，不在其中。
pub fn builtin_drivers() -> Vec<std::sync::Arc<dyn Driver>> {
    vec![
        std::sync::Arc::new(local::LocalDirDriver),
        std::sync::Arc::new(segments::SegmentDriver),
    ]
}

/// 这个驱动的存储位置是不是本机的一个目录，在配置项 `path` 里。
pub fn is_local_directory(driver: &str) -> bool {
    builtin_drivers().iter().any(|d| d.info().name == driver)
}

/// 只读地打开一个目录，恢复元数据库时用：是哪一种驱动的，看里面的身份标记；没有标记的按本地目录。
/// 另外返回它是不是正被另一个实例使用。
pub fn read_only(
    path: &std::path::Path,
) -> Result<(std::sync::Arc<dyn ObjectStore>, bool), StorageError> {
    match root::layout_of(path)? {
        root::Layout::Files => {
            let s = local::LocalStore::read_only(path)?;
            let in_use = s.in_use();
            Ok((std::sync::Arc::new(s), in_use))
        }
        root::Layout::Segments => {
            let s = segments::SegmentStore::read_only(path)?;
            let in_use = s.in_use();
            Ok((std::sync::Arc::new(s), in_use))
        }
    }
}

#[cfg(test)]
pub(crate) use segments::{TunedDriver, Tuning};
pub use types::{
    Capabilities, Config, DriverInfo, Limits, LocationId, MergeBlocked, MergeSpace, MergeStep,
    MergeUrgency, ObjectId, Residue, SegmentInfo, SegmentState, Stat,
};

/// 驱动（类型）：一种存储实现，无状态。
///
/// 一个驱动可以创建任意多个实例，每个实例对应一个存储位置。
pub trait Driver: Send + Sync {
    fn info(&self) -> DriverInfo;

    /// 检查一份配置是否有效，失败时返回可展示给用户的原因。
    fn check(&self, config: &Config) -> Result<(), String>;

    /// 有哪些配置项，各是什么，给人看。外部驱动的在说明文件里。
    fn settings(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }

    /// 补上用户没填的配置项的默认值；添加存储位置时用，补上的一起记下来。
    fn complete(&self, config: Config) -> Config {
        config
    }

    /// 它的存储位置都在网络上（驱动自己声明的）：添加时默认加密。看某个存储位置在不在，用
    /// [`ObjectStore::network`]。
    fn network(&self) -> bool {
        false
    }

    /// 打开、关掉一个实例的代价大（要启动一个进程）：定期探测时一直开着，不每次重新打开。
    fn keep_open(&self) -> bool {
        false
    }

    /// 用配置创建实例。只拿到句柄，不核对身份，也不改动那里的任何东西：由调用方看过
    /// [`ObjectStore::identity`] 之后用 [`ObjectStore::claim`] 接入，或者用
    /// [`ObjectStore::init`] 新建。
    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError>;
}

/// 实例：一个已配置的存储位置，存取 object。
///
/// 方法都是阻塞的，超时和并发限制由存储管理器负责。
pub trait ObjectStore: Send + Sync {
    /// 只创建，不覆盖。成功返回时 object 已完整、持久、可见；失败不留下残缺的 object。
    /// id 已存在返回 [`StorageError::AlreadyExists`]；同一个 id 的并发调用至多一个成功。
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError>;

    /// 读取整个 object；不存在返回 [`StorageError::NotFound`]。
    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError>;

    /// 同 [`get`](Self::get)，但真的从存储设备上读，不用系统的缓存：要拿读到的内容断定那里的文件
    /// 完好时用。做不到的系统上和 `get` 一样。
    fn get_from_device(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.get(id)
    }

    /// 删除；不存在返回 [`StorageError::NotFound`]。不要求立即释放空间。
    fn delete(&self, id: ObjectId) -> Result<(), StorageError>;

    /// 做一步合并，把删掉的 object 还占着的空间腾出来：最多抄 `max` 字节（至少一个 object），做到一半的
    /// 下次接着做。删掉就腾出空间的驱动返回“不支持”。
    fn merge_step(&self, _max: u64, _how: MergeUrgency) -> Result<MergeStep, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 删掉的 object 还占着空间，要合并才腾得出来。为假的驱动不用管下面几个和合并有关的。
    fn merges(&self) -> bool {
        false
    }

    /// 到现在为止写下的，给 [`MergeUrgency::Before`] 用。
    fn merge_point(&self) -> Result<u64, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 编号小于 `before`（见 [`merge_point`](Self::merge_point)）的那些里还有没有删掉了的内容。判断旧内容
    /// 去掉了没有只能凭它，不能凭 [`Stat`] 里给人看的数：那些数不算合并不了的。弄不清的一律说可能有。
    fn residue(&self, _before: u64) -> Residue {
        Residue::Possible
    }

    /// 不接着合并了：扔掉做到一半的，它占着的空间还回来。没有在合并时什么也不做。
    fn abandon_merge(&self) {}

    /// 返回时，之前删掉的都记在盘上了：进程被强行结束、断电之后也不会又出现。不成时返回错误，之后可以
    /// 再来。删掉时就记下了的驱动什么也不用做。
    fn settle_deletes(&self) -> Result<(), StorageError> {
        Ok(())
    }

    /// 全部段文件，照写下的先后，给人看的；不碰盘。不是段文件驱动的返回“不支持”。
    fn segments(&self) -> Result<Vec<SegmentInfo>, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 做完了多少次读写删，和正在做的有几个：合并靠它看出别处在用这个存储位置，让着它。
    fn activity(&self) -> (u64, usize) {
        (0, 0)
    }

    /// 总空间和可用空间，按需查询。
    fn stat(&self) -> Result<Stat, StorageError>;

    /// 最近一次查到的空间，不访问存储位置；不记着的驱动现查。没有查到过时是空的。
    fn recorded_stat(&self) -> Stat {
        self.stat().unwrap_or_default()
    }

    fn limits(&self) -> Limits;

    fn capabilities(&self) -> Capabilities;

    /// 把这个 object 从系统的缓存里去掉，之后读到的来自设备：测速时用。做不到时返回假。
    fn drop_cache(&self, _id: ObjectId) -> bool {
        false
    }

    /// 这个 object 的内容在盘上哪里：只用来和同一个存储位置上别的比先后，按它读，机械硬盘的磁头少来回跑。
    /// 不读内容。说不出、没有这个 object 时是 `None`。
    fn position(&self, _id: ObjectId) -> Option<u64> {
        None
    }

    /// 存储位置在网络上，或者可能在：读写占用流量。测速之前要问过用户；几份副本读哪份都行时先读
    /// 不在网络上的。不访问存储位置。
    fn network(&self) -> bool {
        false
    }

    /// 读出身份标记；没有标记返回 `None`。
    fn identity(&self) -> Result<Option<LocationId>, StorageError>;

    /// 同 [`identity`](Self::identity)，但真的从存储设备上读，不用系统的缓存：盘坏了、拔了，它的
    /// 文件系统还在时，读过的东西仍读得到。会把休眠的盘叫醒，所以只在要拿它下结论时用。
    fn identity_from_device(&self) -> Result<Option<LocationId>, StorageError> {
        self.identity()
    }

    /// 现在有读身份标记的调用在排队：实例一次只做得了几件事，都在做别的，还没有卡住。这时等不到标记
    /// 说明不了存储位置怎样。
    fn marker_queued(&self) -> bool {
        false
    }

    /// 接入记录里 id 是 `expected` 的存储位置：身份标记正是它时才独占根目录、清理上次留下的临时
    /// 文件，之后才能存取。不是它（接着别的盘）返回 [`StorageError::IdentityMismatch`]，没有标记
    /// 也算；这时什么都没有改动。
    fn claim(&self, expected: LocationId) -> Result<(), StorageError> {
        if self.identity()? == Some(expected) {
            Ok(())
        } else {
            Err(StorageError::IdentityMismatch)
        }
    }

    /// 新建存储位置时写入身份标记，之后就能存取。原来就在里面的文件不动。
    fn init(&self, id: LocationId) -> Result<(), StorageError>;

    /// 撤销 [`init`](Self::init)：身份标记正是 `id` 时删掉它。添加做到一半失败时用；做不到的驱动
    /// 返回“不支持”。
    fn uninit(&self, _id: LocationId) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 释放所有资源，用于下线。
    fn close(&self) -> Result<(), StorageError>;

    // ---- 快照区：和 object 分开、按名字存取整个文件，只放元数据库快照 ----
    // 没有快照区的驱动用默认实现，返回“不支持”。名字由调用方保证合法（见 [`snapshot_name_ok`]）。

    /// 把 `src` 读到底，写成快照区里名叫 `name` 的文件。只创建，不覆盖：已存在返回
    /// [`StorageError::AlreadyExists`]。成功返回时文件完整、持久、可见；失败不留下残缺的文件。
    /// `len` 是预计的字节数，只用来预先扣掉可用空间。
    fn put_snapshot(
        &self,
        _name: &str,
        _src: &mut dyn std::io::Read,
        _len: u64,
    ) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 把快照区里名叫 `name` 的文件整个写进 `dst`；不存在返回 [`StorageError::NotFound`]。
    /// 返回写出的字节数。
    fn get_snapshot(
        &self,
        _name: &str,
        _dst: &mut dyn std::io::Write,
    ) -> Result<u64, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 快照区里所有文件的名字。
    fn list_snapshots(&self) -> Result<Vec<String>, StorageError> {
        Err(StorageError::Unsupported)
    }

    /// 删除快照区里名叫 `name` 的文件；不存在返回 [`StorageError::NotFound`]。
    fn delete_snapshot(&self, _name: &str) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }
}

/// 快照区里的名字是否合法：非空、不太长，只用字母、数字、`-`、`.`、`_`，不以 `.` 开头。
pub fn snapshot_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}
