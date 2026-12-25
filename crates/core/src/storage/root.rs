//! 存储位置的根目录：身份标记、独占锁、`incoming/` 的清理、快照区、找出盘被换掉。
//! 把数据放在本机目录里的两种驱动共用。

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::sys::{self, Private, device_of, sync_dir};
use super::{LocationId, Stat, StorageError};
use crate::util::{hex, parse_hex16, random16};

/// 把 object 放到最终路径的方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkMode {
    /// 硬链接再删除临时文件：目标存在则失败，不会覆盖。
    HardLink,
    /// 文件系统不支持硬链接时：在实例内按 id 串行，确认目标不存在再改名。
    Rename,
}

/// 把 I/O 错误归入存储层的错误分类。
pub fn classify(e: &io::Error) -> StorageError {
    use io::ErrorKind::*;
    if sys::process_limit(e) {
        return StorageError::ProcessLimit(e.to_string());
    }
    match e.kind() {
        NotFound => StorageError::Unavailable,
        StorageFull | QuotaExceeded => StorageError::NoSpace,
        ReadOnlyFilesystem => StorageError::ReadOnly,
        PermissionDenied => StorageError::NeedsAttention(format!("没有权限：{e}")),
        Interrupted | TimedOut | WouldBlock => StorageError::Transient(e.to_string()),
        _ => StorageError::Transient(e.to_string()),
    }
}

/// 在 `root` 里创建目录 `sub`（可以有几级）。`root` 自己不在时失败，绝不把它建出来：存储位置的目录被
/// 移走（盘被拔掉、改了名）时，建出来的空目录会占着原来的路径。新建出来的每一级都要把它的名字写进
/// 上一级并落盘，否则崩溃后新目录里已经落盘的 object 会因为目录项丢失而找不到。
pub fn make_dir(root: &Path, sub: &Path) -> io::Result<()> {
    if root.join(sub).is_dir() {
        return Ok(());
    }
    let mut parent = root.to_path_buf();
    for level in sub.components() {
        let dir = parent.join(level);
        // 只建这一级：上一级（包括 `root`）不在时系统报“不存在”，不看一眼再建，免得中间被移走。
        match DirBuilder::new().private().create(&dir) {
            Ok(()) => sync_dir(&parent)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        parent = dir;
    }
    Ok(())
}

/// 在目录里实测创建、`fsync`、硬链接（用得着时）、改名和删除，完成后清理。
pub fn probe_writable(root: &Path, link: LinkMode) -> io::Result<()> {
    let name = format!(".probe-{}", hex(&random16()));
    make_dir(root, Path::new(&name))?;
    let dir = root.join(name);
    let result = (|| {
        let a = dir.join("a");
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open(&a)?;
        f.write_all(b"probe")?;
        f.sync_all()?;
        match link {
            LinkMode::HardLink => fs::hard_link(&a, dir.join("b"))?,
            LinkMode::Rename => fs::rename(&a, dir.join("b"))?,
        }
        fs::rename(dir.join("b"), dir.join("c"))?;
        sync_dir(&dir)?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

/// 实例拿着根目录的哪种权利。
enum Hold {
    /// 刚打开，还没有确认这里就是要用的那个存储位置：什么也不建、不删，只能查看。用
    /// [`ObjectStore::claim`] 接入，或者用 [`ObjectStore::init`] 新建之后才能存取。
    Unclaimed,
    /// 持有独占锁。
    Locked(File),
    /// 只读地看一眼（[`LocalStore::read_only`]）：不上锁，什么也不写。
    ReadOnly,
    Closed,
}

/// 写入时在 incoming/ 里起的临时文件名的开头：object 的、合并的和快照的。之后是 `.` 和 32 个十六进制字符。
/// 目录成为存储位置之前里面就可能有别人的文件，用日期、校验和起的名字不能和它一样。
pub const OBJECT: &str = "filestore-object";
/// 合并时抄出来的段文件。
pub const SEGMENT_TEMP: &str = "filestore-segment";
const SNAPSHOT: &str = "filestore-snapshot";

/// 一个新的临时文件名：每次写入各用各的，互不冲突。
pub fn temp_name(what: &str) -> String {
    format!("{what}.{}", hex(&random16()))
}

/// 是不是 [`temp_name`] 起的名字。
pub fn is_temp_name(name: &str) -> bool {
    name.split_once('.').is_some_and(|(what, tag)| {
        matches!(what, OBJECT | SEGMENT_TEMP | SNAPSHOT)
            && tag.len() == 32
            && tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// 数据在根目录里怎么放。写在身份标记的第二行：两种驱动不会认错，把另一种的当成“里面什么都没有”。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// 一个 object 一个文件。标记里没有第二行。
    Files,
    /// 段文件。
    Segments,
}

impl Layout {
    pub fn driver(self) -> &'static str {
        match self {
            Self::Files => "local-dir",
            Self::Segments => "local-segments",
        }
    }

    /// 放数据的目录。
    fn data(self) -> &'static str {
        match self {
            Self::Files => "object",
            Self::Segments => "segment",
        }
    }

    fn marker(self, id: LocationId) -> String {
        match self {
            Self::Files => id.to_string(),
            Self::Segments => format!("{id}\n{}\n", self.driver()),
        }
    }

    /// 标记里写的驱动是不是它。
    fn check(self, marker: &str) -> Result<(), StorageError> {
        let found = driver_in(marker);
        if found == self.driver() {
            return Ok(());
        }
        Err(StorageError::NeedsAttention(format!(
            "这个目录是驱动 {found} 的存储位置，不能用 {} 打开：要用 {found}",
            self.driver()
        )))
    }
}

/// 身份标记里写的是哪个驱动的。
fn driver_in(marker: &str) -> &str {
    let second = marker.lines().nth(1).unwrap_or("").trim();
    match second {
        "" => Layout::Files.driver(),
        name => name,
    }
}

/// 目录是哪一种驱动的存储位置；没有身份标记的算本地目录。
pub fn layout_of(path: &Path) -> Result<Layout, StorageError> {
    let marker = match fs::read_to_string(path.join(".location")) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Layout::Files),
        Err(e) => return Err(classify(&e)),
    };
    let name = driver_in(&marker);
    [Layout::Files, Layout::Segments]
        .into_iter()
        .find(|l| l.driver() == name)
        .ok_or_else(|| {
            StorageError::NeedsAttention(format!(
                "这个目录是驱动 {name} 的存储位置，这个版本没有这个驱动"
            ))
        })
}

struct Inner {
    hold: Hold,
    /// 接入时读到的身份标记，用于设备变化时重新核对。
    expected: Option<LocationId>,
}

pub struct Root {
    path: PathBuf,
    link: LinkMode,
    layout: Layout,
    device: u64,
    /// 打开时看的，见 [`super::ObjectStore::network`]。
    network: bool,
    inner: Mutex<Inner>,
    /// `Rename` 方式下，保证“确认不存在再改名”不被同一实例内的并发打断。
    place: Mutex<()>,
}

impl Root {
    pub fn open(path: PathBuf, link: LinkMode, layout: Layout) -> Result<Self, StorageError> {
        let meta = fs::metadata(&path).map_err(|e| classify(&e))?;
        if !meta.is_dir() {
            return Err(StorageError::NeedsAttention(format!(
                "{} 不是目录",
                path.display()
            )));
        }
        Ok(Self {
            network: sys::on_network(&path),
            path,
            link,
            layout,
            device: device_of(&meta),
            inner: Mutex::new(Inner {
                hold: Hold::Unclaimed,
                expected: None,
            }),
            place: Mutex::new(()),
        })
    }

    /// 只读地打开：什么也不建、不删，不要求目录可写，也不要求它是存储位置。
    pub fn read_only(path: PathBuf, layout: Layout) -> Result<Self, StorageError> {
        let root = Self::open(path, LinkMode::HardLink, layout)?;
        if let Some(marker) = root.read_marker(false)? {
            layout.check(&marker)?;
        }
        root.inner.lock().unwrap().hold = Hold::ReadOnly;
        Ok(root)
    }

    pub fn is_read_only(&self) -> bool {
        matches!(self.inner.lock().unwrap().hold, Hold::ReadOnly)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn network(&self) -> bool {
        self.network
    }

    pub fn stat(&self) -> Result<Stat, StorageError> {
        self.guard()?;
        let (total, free) = sys::space(&self.path).map_err(|e| classify(&e))?;
        Ok(Stat {
            total: Some(total),
            free: Some(free),
            filesystem: sys::filesystem_of(&self.path),
            reclaimable: None,
            merge: None,
        })
    }

    /// 写一个新文件：`fill` 写进 `incoming/` 里名字以 `what` 开头的临时文件，落盘，再放到 `target`，把
    /// 目录也落盘。目标已存在返回“已存在”，不覆盖。失败时不留下临时文件。
    pub fn write_new(
        &self,
        what: &str,
        target: &Path,
        fill: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> Result<(), StorageError> {
        // `incoming/` 不在时不建：接入时就有了，现在没有，多半是盘没了、只剩空的挂载点。
        let tmp = self.path.join("incoming").join(temp_name(what));
        let parent = target.parent().expect("里面的文件总有父目录");
        let placed = (|| {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .private()
                .open(&tmp)?;
            fill(&mut f)?;
            f.sync_all()?;
            drop(f);
            self.make_parent(target)?;
            self.place_new(&tmp, target)
        })();
        match placed {
            Ok(()) => sync_dir(parent).map_err(|e| classify(&e)),
            Err(e) => {
                let _ = sys::patiently(|| fs::remove_file(&tmp));
                Err(match e.kind() {
                    io::ErrorKind::AlreadyExists => StorageError::AlreadyExists,
                    _ => classify(&e),
                })
            }
        }
    }

    /// 目录是不是正被另一个实例独占着。只看已有的锁文件，没有就不建。
    pub fn in_use(&self) -> bool {
        File::open(self.path.join(".lock"))
            .is_ok_and(|f| matches!(f.try_lock_shared(), Err(fs::TryLockError::WouldBlock)))
    }

    /// 上独占锁。
    fn take_lock(&self, inner: &mut Inner) -> Result<(), StorageError> {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .private()
            .open(self.path.join(".lock"))
            .map_err(|e| classify(&e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(StorageError::Busy(String::new()));
            }
            Err(fs::TryLockError::Error(e)) => return Err(classify(&e)),
        }
        inner.hold = Hold::Locked(lock);
        Ok(())
    }

    /// 清掉崩溃时留在 incoming/ 里的临时文件。只在持有独占锁、确认是自己的存储位置之后调用，这时
    /// 遗留的必是崩溃留下的。只删驱动自己起的名字：目录成为存储位置之前里面就可能有别人的文件。
    fn clean_incoming(&self) {
        if let Ok(entries) = fs::read_dir(self.path.join("incoming")) {
            for entry in entries.flatten() {
                if entry.file_name().to_str().is_some_and(is_temp_name) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    /// 清掉以 `what` 起名的临时文件，返回是不是确实一个也没有了。只在这时没有别人在写这种的时候调用。
    pub fn clean_temp(&self, what: &str) -> bool {
        let dir = self.path.join("incoming");
        let ours = |name: &std::ffi::OsStr| {
            let name = name.to_str().filter(|n| is_temp_name(n));
            name.is_some_and(|n| n.starts_with(what))
        };
        let clean = || -> io::Result<()> {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                if ours(&entry.file_name()) {
                    let path = entry.path();
                    sys::patiently(|| fs::remove_file(&path))?;
                    // Windows 上做成了，名字也可能还在：别处还打开着。
                    if cfg!(windows)
                        && !matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
                    {
                        return Err(io::ErrorKind::ResourceBusy.into());
                    }
                }
            }
            Ok(())
        };
        clean().map_or_else(|e| e.kind() == io::ErrorKind::NotFound, |()| true)
    }

    fn marker(&self) -> PathBuf {
        self.path.join(".location")
    }

    fn read_identity(&self, from_device: bool) -> Result<Option<LocationId>, StorageError> {
        let Some(marker) = self.read_marker(from_device)? else {
            return Ok(None);
        };
        parse_hex16(marker.lines().next().unwrap_or(""))
            .map(|b| Some(LocationId(b)))
            .ok_or_else(|| StorageError::NeedsAttention("身份标记内容无法识别".into()))
    }

    fn read_marker(&self, from_device: bool) -> Result<Option<String>, StorageError> {
        let read = || {
            let mut f = sys::patiently(|| File::open(self.marker()))?;
            if from_device {
                sys::skip_cache(&f);
            }
            io::read_to_string(&mut f)
        };
        match read() {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // 标记不存在，区分“目录不见了”和“这个目录没有标记”。
                if self.path.is_dir() {
                    Ok(None)
                } else {
                    Err(StorageError::Unavailable)
                }
            }
            Err(e) => Err(classify(&e)),
        }
    }

    /// 存取数据之前的检查：已经接入或新建，加上 [`Root::guard_present`]。
    pub fn guard(&self) -> Result<(), StorageError> {
        if matches!(self.inner.lock().unwrap().hold, Hold::Unclaimed) {
            return Err(StorageError::NeedsAttention("还没有核对身份标记".into()));
        }
        self.guard_present()
    }

    /// 写入和删除之前的检查：不是只读打开的，加上 [`Root::guard`]。
    pub fn guard_write(&self) -> Result<(), StorageError> {
        if matches!(self.inner.lock().unwrap().hold, Hold::ReadOnly) {
            return Err(StorageError::ReadOnly);
        }
        self.guard()
    }

    pub fn check_identity(&self, from_device: bool) -> Result<Option<LocationId>, StorageError> {
        self.guard_present()?;
        let id = self.read_identity(from_device)?;
        self.inner.lock().unwrap().expected = id;
        Ok(id)
    }

    /// 没有关闭，目录还在，所在设备没有变（盘没被换掉或没挂载）。
    ///
    /// 访问目录时不拿着 `inner` 的锁：目录所在的文件系统卡住时，`close` 还能马上放开独占锁。
    pub fn guard_present(&self) -> Result<(), StorageError> {
        let expected = {
            let inner = self.inner.lock().unwrap();
            if matches!(inner.hold, Hold::Closed) {
                return Err(StorageError::Unavailable);
            }
            inner.expected
        };
        let meta = fs::metadata(&self.path).map_err(|e| classify(&e))?;
        if device_of(&meta) != self.device {
            // 设备变了：重新核对标记，和接入时一致才继续。
            let now = self.read_identity(false)?;
            if expected.is_none() || now != expected {
                return Err(StorageError::IdentityMismatch);
            }
        }
        Ok(())
    }

    /// 路径上现在就是接入的那个存储位置：读一次身份标记，不只看设备号（同一个设备号可能换给了另一块盘，
    /// Windows 上拿不到）。
    ///
    /// 写入之前的检查（[`Root::guard_write`]）之后，写入可能还要排队，这期间盘可能没了：在根目录里新建文件
    /// 之前、说新建的已经落盘之前，用它再核对。
    pub fn guard_marker(&self) -> Result<(), StorageError> {
        self.guard_present()?;
        let expected = self.inner.lock().unwrap().expected;
        if expected.is_none() || self.read_identity(false)? != expected {
            return Err(StorageError::IdentityMismatch);
        }
        Ok(())
    }

    /// 建好 `target` 所在的目录，在放数据的目录里面的话。放数据的目录自己不在时失败，理由和 `incoming/` 一样。
    fn make_parent(&self, target: &Path) -> io::Result<()> {
        let dir = target.parent().expect("里面的文件总有父目录");
        let data = self.path.join(self.layout.data());
        match dir.strip_prefix(&data) {
            Ok(sub) => make_dir(&data, sub),
            // 快照区：第一次放快照时才建。
            Err(_) => make_dir(
                &self.path,
                dir.strip_prefix(&self.path).expect("在根目录里面"),
            ),
        }
    }

    /// 建好 `incoming/` 和放数据的目录。只在新建、接入时：运行中它们不在了，路径上的就不是这个存储位置了。
    fn make_dirs(&self) -> io::Result<()> {
        make_dir(&self.path, Path::new("incoming"))?;
        make_dir(&self.path, Path::new(self.layout.data()))
    }

    /// 接入：核对身份和是哪一种驱动的，上锁，清理临时文件。已经接入过的返回假。
    pub fn claim(&self, expected: LocationId) -> Result<bool, StorageError> {
        let matches = || Ok::<_, StorageError>(self.check_identity(false)? == Some(expected));
        if !matches()? {
            return Err(StorageError::IdentityMismatch);
        }
        self.layout
            .check(&self.read_marker(false)?.unwrap_or_default())?;
        {
            let mut inner = self.inner.lock().unwrap();
            match inner.hold {
                Hold::Unclaimed => self.take_lock(&mut inner)?,
                Hold::Locked(_) => return Ok(false),
                Hold::ReadOnly => return Err(StorageError::ReadOnly),
                Hold::Closed => return Err(StorageError::Unavailable),
            }
        }
        // 上锁期间盘可能刚被换掉：再核对一次，才动里面的文件。
        if !matches()? {
            self.close()?;
            return Err(StorageError::IdentityMismatch);
        }
        self.clean_incoming();
        // 空的目录，有的拷贝工具不拷。建不了（只读的）也能读。
        let _ = self.make_dirs();
        Ok(true)
    }

    /// 接入之后没能用起来：放开锁，回到刚打开的样子。
    pub fn release(&self) {
        let mut inner = self.inner.lock().unwrap();
        if matches!(inner.hold, Hold::Locked(_)) {
            inner.hold = Hold::Unclaimed;
        }
    }

    /// 写入身份标记，把目录变成存储位置，放数据的目录一起建好。
    pub fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.guard_present()?;
        let fresh = {
            let mut inner = self.inner.lock().unwrap();
            match inner.hold {
                Hold::Unclaimed => {
                    self.take_lock(&mut inner)?;
                    true
                }
                Hold::ReadOnly => return Err(StorageError::ReadOnly),
                Hold::Locked(_) | Hold::Closed => false,
            }
        };
        let mut f = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open(self.marker())
        {
            Ok(f) => f,
            Err(e) => {
                // 没有新建成：不留着上面刚拿到的权利，放开锁。
                if fresh {
                    self.inner.lock().unwrap().hold = Hold::Unclaimed;
                }
                return Err(if e.kind() == io::ErrorKind::AlreadyExists {
                    StorageError::AlreadyExists
                } else {
                    classify(&e)
                });
            }
        };
        f.write_all(self.layout.marker(id).as_bytes())
            .map_err(|e| classify(&e))?;
        f.sync_all().map_err(|e| classify(&e))?;
        self.make_dirs().map_err(|e| classify(&e))?;
        sync_dir(&self.path).map_err(|e| classify(&e))?;
        self.inner.lock().unwrap().expected = Some(id);
        Ok(())
    }

    pub fn close(&self) -> Result<(), StorageError> {
        let mut inner = self.inner.lock().unwrap();
        if let Hold::Locked(lock) = std::mem::replace(&mut inner.hold, Hold::Closed) {
            let _ = lock.unlock();
        }
        Ok(())
    }

    pub fn put_snapshot(&self, name: &str, src: &mut dyn Read) -> Result<(), StorageError> {
        self.guard_write()?;
        self.guard_marker()?;
        let target = self.snapshot_path(name)?;
        self.write_new(SNAPSHOT, &target, |f| io::copy(src, f).map(|_| ()))
    }

    pub fn get_snapshot(&self, name: &str, dst: &mut dyn Write) -> Result<u64, StorageError> {
        self.guard()?;
        let path = self.snapshot_path(name)?;
        let mut f = match sys::patiently(|| File::open(&path)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.guard_root_present()?;
                return Err(StorageError::NotFound);
            }
            Err(e) => return Err(classify(&e)),
        };
        // 读出的错误按存储位置的问题分类；写不进 `dst` 是调用方那一侧的问题，也只能这样报。
        io::copy(&mut f, dst).map_err(|e| classify(&e))
    }

    pub fn list_snapshots(&self) -> Result<Vec<String>, StorageError> {
        self.guard()?;
        let entries = match fs::read_dir(self.path.join("metadata")) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.guard_root_present()?;
                return Ok(Vec::new());
            }
            Err(e) => return Err(classify(&e)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| classify(&e))?;
            if entry.file_type().is_ok_and(|t| t.is_file())
                && let Some(n) = entry.file_name().to_str()
                && super::snapshot_name_ok(n)
            {
                names.push(n.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    pub fn delete_snapshot(&self, name: &str) -> Result<(), StorageError> {
        self.guard_write()?;
        let path = self.snapshot_path(name)?;
        match sys::patiently(|| fs::remove_file(&path)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.guard_root_present()?;
                Err(StorageError::NotFound)
            }
            Err(e) => Err(classify(&e)),
        }
    }
    /// 快照区里名叫 `name` 的文件的路径；名字不合法时拒绝，免得写到快照区外面。
    fn snapshot_path(&self, name: &str) -> Result<PathBuf, StorageError> {
        if !super::snapshot_name_ok(name) {
            return Err(StorageError::NeedsAttention(format!(
                "快照的名字不合法：{name}"
            )));
        }
        Ok(self.path.join("metadata").join(name))
    }

    /// 把写好的临时文件放到 `target`，目标已存在则失败（错误种类是已存在），不覆盖。
    fn place_new(&self, tmp: &Path, target: &Path) -> io::Result<()> {
        match self.link {
            LinkMode::HardLink => {
                sys::patiently(|| fs::hard_link(tmp, target))?;
                let _ = sys::patiently(|| fs::remove_file(tmp));
                Ok(())
            }
            LinkMode::Rename => {
                let _serial = self.place.lock().unwrap();
                if target.exists() {
                    Err(io::Error::from(io::ErrorKind::AlreadyExists))
                } else {
                    sys::patiently(|| fs::rename(tmp, target))
                }
            }
        }
    }

    pub fn guard_root_present(&self) -> Result<(), StorageError> {
        if self.path.is_dir() {
            Ok(())
        } else {
            Err(StorageError::Unavailable)
        }
    }
}
