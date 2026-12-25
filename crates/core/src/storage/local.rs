//! 本地目录驱动：把 object 存成一个目录下的文件。
//!
//! 目录布局：
//! ```text
//! <根目录>/
//!   .location                  身份标记，内容是 location_id
//!   .lock                      独占锁文件
//!   incoming/                  写入中、尚未放到最终位置的文件
//!   object/ab/<object_id>      object 文件
//!   metadata/<名字>            快照区：元数据库快照
//! ```

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::util::hex;

use super::root::{Layout, LinkMode, OBJECT, Root, classify, probe_writable};
use super::{
    Capabilities, Config, Driver, DriverInfo, Limits, LocationId, ObjectId, ObjectStore, Stat,
    StorageError, sys,
};

const MIB: u64 = 1024 * 1024;

fn default_limits() -> Limits {
    Limits {
        min: 0,
        max: 1024 * MIB,
        preferred: 8 * MIB,
    }
}

/// 本地目录驱动。配置项：
/// - `path`（必填）：根目录，必须已经存在；
/// - `max_object_size`（可选）：object 大小的硬上限，字节；
/// - `link`（可选）：`hardlink`（默认）或 `rename`，放置文件的方式。
#[derive(Default)]
pub struct LocalDirDriver;

struct Parsed {
    path: PathBuf,
    limits: Limits,
    link: LinkMode,
}

fn parse(config: &Config) -> Result<Parsed, String> {
    let path = config
        .get("path")
        .filter(|p| !p.is_empty())
        .ok_or("缺少配置项 path")?;
    let mut limits = default_limits();
    if let Some(v) = config.get("max_object_size") {
        limits.max = v
            .parse()
            .map_err(|_| format!("max_object_size 不是整数：{v}"))?;
        limits.preferred = limits.preferred.min(limits.max);
    }
    let link = match config.get("link") {
        None | Some("hardlink") => LinkMode::HardLink,
        Some("rename") => LinkMode::Rename,
        Some(other) => return Err(format!("link 只能是 hardlink 或 rename：{other}")),
    };
    Ok(Parsed {
        path: PathBuf::from(path),
        limits,
        link,
    })
}

impl Driver for LocalDirDriver {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: Layout::Files.driver().into(),
            description: "把 object 存成本地目录下的文件".into(),
            default_limits: default_limits(),
            capabilities: Capabilities::default(),
        }
    }

    fn settings(&self) -> &'static [(&'static str, &'static str)] {
        &[
            ("path", "目录，要已经存在（必填）"),
            (
                "max_object_size",
                "object 大小的上限，字节（可选，默认 1 GiB）",
            ),
            (
                "link",
                "hardlink 或 rename：把写好的文件放到位的办法，没有硬链接的文件系统（exFAT）用 rename（可选，默认 hardlink）",
            ),
        ]
    }

    fn check(&self, config: &Config) -> Result<(), String> {
        let p = parse(config)?;
        let meta =
            fs::metadata(&p.path).map_err(|e| format!("无法访问 {}：{e}", p.path.display()))?;
        if !meta.is_dir() {
            return Err(format!("{} 不是目录", p.path.display()));
        }
        fs::read_dir(&p.path).map_err(|e| format!("目录不可读：{e}"))?;
        // 已有身份标记的目录只能只读接入，这里不再要求可写。
        if p.path.join(".location").exists() {
            return Ok(());
        }
        probe_writable(&p.path, p.link)
            .map_err(|e| format!("目录不可写，或文件系统缺少需要的操作：{e}"))
    }

    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError> {
        let p = parse(config).map_err(StorageError::NeedsAttention)?;
        Ok(Box::new(LocalStore::open(p)?))
    }
}

pub struct LocalStore {
    root: Root,
    limits: Limits,
}

impl LocalStore {
    fn open(p: Parsed) -> Result<Self, StorageError> {
        Ok(Self {
            root: Root::open(p.path, p.link, Layout::Files)?,
            limits: p.limits,
        })
    }

    /// 只读地打开一个目录，恢复元数据库时读里面的身份标记和快照用：什么也不建、不删，不要求目录
    /// 可写，也不要求它是存储位置。正被另一个实例使用时照样能读（见 [`LocalStore::in_use`]）。
    pub fn read_only(path: &Path) -> Result<Self, StorageError> {
        Ok(Self {
            root: Root::read_only(path.to_path_buf(), Layout::Files)?,
            limits: default_limits(),
        })
    }

    /// 目录是不是正被另一个实例独占着。只看已有的锁文件，没有就不建。
    pub fn in_use(&self) -> bool {
        self.root.in_use()
    }

    fn object_path(&self, id: ObjectId) -> PathBuf {
        let h = hex(&id.0);
        self.root.path().join("object").join(&h[0..2]).join(&h)
    }
}

impl ObjectStore for LocalStore {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        self.root.guard_write()?;
        let target = self.object_path(id);
        self.root.write_new(OBJECT, &target, |f| f.write_all(data))
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.read_object(id, false)
    }

    fn get_from_device(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.read_object(id, true)
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.root.guard_write()?;
        let path = self.object_path(id);
        match sys::patiently(|| fs::remove_file(&path)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.root.guard_root_present()?;
                Err(StorageError::NotFound)
            }
            Err(e) => Err(classify(&e)),
        }
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        self.root.stat()
    }

    fn limits(&self) -> Limits {
        self.limits
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn drop_cache(&self, id: ObjectId) -> bool {
        sys::drop_cache(&self.object_path(id))
    }

    /// 网络上的不问：多半说不出，白打开一次文件。
    fn position(&self, id: ObjectId) -> Option<u64> {
        if self.root.network() {
            return None;
        }
        sys::position(&self.object_path(id))
    }

    fn network(&self) -> bool {
        self.root.network()
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.root.check_identity(false)
    }

    fn identity_from_device(&self) -> Result<Option<LocationId>, StorageError> {
        self.root.check_identity(true)
    }

    fn claim(&self, expected: LocationId) -> Result<(), StorageError> {
        self.root.claim(expected).map(drop)
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.root.init(id)
    }

    fn close(&self) -> Result<(), StorageError> {
        self.root.close()
    }

    fn put_snapshot(&self, name: &str, src: &mut dyn Read, _len: u64) -> Result<(), StorageError> {
        self.root.put_snapshot(name, src)
    }

    fn get_snapshot(&self, name: &str, dst: &mut dyn Write) -> Result<u64, StorageError> {
        self.root.get_snapshot(name, dst)
    }

    fn list_snapshots(&self) -> Result<Vec<String>, StorageError> {
        self.root.list_snapshots()
    }

    fn delete_snapshot(&self, name: &str) -> Result<(), StorageError> {
        self.root.delete_snapshot(name)
    }
}

impl LocalStore {
    fn read_object(&self, id: ObjectId, from_device: bool) -> Result<Vec<u8>, StorageError> {
        self.root.guard()?;
        let path = self.object_path(id);
        let mut f = match sys::patiently(|| File::open(&path)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // 目录整个不见了是不可用，只是这个 object 不在才是不存在。
                self.root.guard_root_present()?;
                return Err(StorageError::NotFound);
            }
            Err(e) => return Err(classify(&e)),
        };
        if from_device {
            sys::skip_cache(&f);
        }
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(|e| classify(&e))?;
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::super::root::{is_temp_name, make_dir, temp_name};
    use super::*;
    use std::sync::Arc;

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 16])
    }

    fn lid(n: u8) -> LocationId {
        LocationId([n; 16])
    }

    fn open(dir: &Path, extra: &[(&str, &str)]) -> Result<Box<dyn ObjectStore>, StorageError> {
        let mut config = Config::new().with("path", dir.to_str().unwrap());
        for (k, v) in extra {
            config = config.with(k, v);
        }
        LocalDirDriver.open(&config)
    }

    fn fresh() -> (tempfile::TempDir, Box<dyn ObjectStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path(), &[]).unwrap();
        store.init(lid(1)).unwrap();
        (dir, store)
    }

    /// 盘没了、路径上只剩空的挂载点，写入在那之前就通过了检查时也一样：什么也不建，不说写成了。这里设备号没有
    /// 变，所以写入之前的检查看不出来。
    #[test]
    fn a_bare_mount_point_is_never_written_to() {
        for link in ["hardlink", "rename"] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path().join("mnt");
            let plug = crate::testkit::plug::Plug::new(&root);
            let s = open(&root, &[("link", link)]).unwrap();
            s.init(lid(1)).unwrap();
            plug.leave_bare();
            assert_eq!(s.put(oid(1), b"x"), Err(StorageError::Unavailable));
            assert_eq!(
                s.put_snapshot("fs-a.db", &mut &b"x"[..], 1),
                Err(StorageError::IdentityMismatch)
            );
            assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        }
    }

    #[test]
    fn a_location_copied_without_its_empty_directories_can_be_written_to() {
        let (dir, s) = fresh();
        s.close().unwrap();
        fs::remove_dir(dir.path().join("incoming")).unwrap();
        fs::remove_dir(dir.path().join("object")).unwrap();
        let s = open(dir.path(), &[]).unwrap();
        s.claim(lid(1)).unwrap();
        s.put(oid(1), b"x").unwrap();
        assert_eq!(s.get(oid(1)).unwrap(), b"x");
    }

    #[test]
    fn the_snapshot_area_is_separate_from_objects_and_never_overwrites() {
        for link in ["hardlink", "rename"] {
            let dir = tempfile::tempdir().unwrap();
            let s = open(dir.path(), &[("link", link)]).unwrap();
            s.init(lid(1)).unwrap();
            assert!(s.list_snapshots().unwrap().is_empty());
            let big = vec![7u8; 3 * 1024 * 1024 + 5];
            s.put_snapshot("fs-a.db", &mut &big[..], big.len() as u64)
                .unwrap();
            assert_eq!(
                s.put_snapshot("fs-a.db", &mut &b"other"[..], 5),
                Err(StorageError::AlreadyExists)
            );
            let mut back = Vec::new();
            assert_eq!(
                s.get_snapshot("fs-a.db", &mut back).unwrap(),
                big.len() as u64
            );
            assert_eq!(back, big);
            assert!(dir.path().join("metadata").join("fs-a.db").is_file());
            // 不留临时文件，object 目录里没有它。
            assert_eq!(
                fs::read_dir(dir.path().join("incoming")).unwrap().count(),
                0
            );
            assert!(!dir.path().join("object").join("fs-a.db").exists());
            // 快照区里别的东西：目录和读不懂的名字不列出。
            fs::create_dir(dir.path().join("metadata").join("sub")).unwrap();
            fs::write(dir.path().join("metadata").join(".hidden"), b"x").unwrap();
            assert_eq!(s.list_snapshots().unwrap(), ["fs-a.db"]);
            // 不合法的名字不能逃出快照区。
            assert!(matches!(
                s.put_snapshot("../escape", &mut &b"x"[..], 1),
                Err(StorageError::NeedsAttention(_))
            ));
            assert!(!dir.path().join("escape").exists());
            s.delete_snapshot("fs-a.db").unwrap();
            assert_eq!(s.delete_snapshot("fs-a.db"), Err(StorageError::NotFound));
            assert_eq!(
                s.get_snapshot("fs-a.db", &mut Vec::new()),
                Err(StorageError::NotFound)
            );
        }
    }

    #[test]
    fn round_trip_and_layout() {
        let (dir, s) = fresh();
        s.put(oid(0xab), b"hello").unwrap();
        assert_eq!(s.get(oid(0xab)).unwrap(), b"hello");
        let name = hex(&[0xab; 16]);
        let path = dir.path().join("object").join("ab").join(&name);
        assert!(path.is_file(), "{path:?}");
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&path).unwrap().permissions())
                & 0o777,
            0o600
        );
        // 写完之后 incoming 里不留文件。
        assert_eq!(
            fs::read_dir(dir.path().join("incoming")).unwrap().count(),
            0
        );
        s.delete(oid(0xab)).unwrap();
        assert_eq!(s.get(oid(0xab)), Err(StorageError::NotFound));
    }

    #[test]
    fn put_is_create_only_and_leaves_nothing_behind() {
        let (dir, s) = fresh();
        s.put(oid(1), b"first").unwrap();
        assert_eq!(s.put(oid(1), b"second"), Err(StorageError::AlreadyExists));
        assert_eq!(s.get(oid(1)).unwrap(), b"first");
        assert_eq!(
            fs::read_dir(dir.path().join("incoming")).unwrap().count(),
            0
        );
    }

    #[test]
    fn rename_mode_behaves_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[("link", "rename")]).unwrap();
        s.init(lid(1)).unwrap();
        s.put(oid(1), b"first").unwrap();
        assert_eq!(s.put(oid(1), b"second"), Err(StorageError::AlreadyExists));
        assert_eq!(s.get(oid(1)).unwrap(), b"first");
        assert_eq!(
            fs::read_dir(dir.path().join("incoming")).unwrap().count(),
            0
        );
    }

    #[test]
    fn a_read_only_instance_reads_and_never_writes() {
        let (dir, s) = fresh();
        s.put(oid(1), b"x").unwrap();
        s.put_snapshot("fs-a.db", &mut &b"snap"[..], 4).unwrap();
        // 另一个实例正拿着锁也读得到。
        let ro = LocalStore::read_only(dir.path()).unwrap();
        assert!(ro.in_use());
        assert_eq!(ro.identity().unwrap(), Some(lid(1)));
        assert_eq!(ro.get(oid(1)).unwrap(), b"x");
        assert_eq!(ro.list_snapshots().unwrap(), ["fs-a.db"]);
        assert_eq!(ro.put(oid(2), b"y"), Err(StorageError::ReadOnly));
        assert_eq!(ro.delete(oid(1)), Err(StorageError::ReadOnly));
        assert_eq!(ro.delete_snapshot("fs-a.db"), Err(StorageError::ReadOnly));
        assert_eq!(
            ro.put_snapshot("fs-b.db", &mut &b"y"[..], 1),
            Err(StorageError::ReadOnly)
        );
        assert_eq!(ro.init(lid(2)), Err(StorageError::ReadOnly));
        s.close().unwrap();
        assert!(!ro.in_use());
        let plain = tempfile::tempdir().unwrap();
        let ro = LocalStore::read_only(plain.path()).unwrap();
        assert!(!ro.in_use());
        assert_eq!(ro.identity().unwrap(), None);
        assert!(ro.list_snapshots().unwrap().is_empty());
        assert_eq!(fs::read_dir(plain.path()).unwrap().count(), 0);
    }

    #[test]
    fn identity_is_written_once() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        assert_eq!(s.identity().unwrap(), None);
        s.init(lid(7)).unwrap();
        assert_eq!(s.identity().unwrap(), Some(lid(7)));
        assert_eq!(s.init(lid(8)), Err(StorageError::AlreadyExists));
        s.close().unwrap();
        // 重新接入读到同一个标记。
        let again = open(dir.path(), &[]).unwrap();
        assert_eq!(again.identity().unwrap(), Some(lid(7)));
        // 核对过才能存取：不是记录里的那个时拒绝。
        assert!(again.put(oid(1), b"x").is_err());
        assert_eq!(again.claim(lid(8)), Err(StorageError::IdentityMismatch));
        again.claim(lid(7)).unwrap();
        again.put(oid(1), b"x").unwrap();
    }

    /// 目录已经是别人的存储位置：新建不成之后，这个实例还是什么也不能动，也不占着锁。
    #[test]
    fn a_refused_init_leaves_the_instance_without_any_rights() {
        let (dir, first) = fresh();
        first.put(oid(1), b"theirs").unwrap();
        first.close().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        assert_eq!(s.init(lid(2)), Err(StorageError::AlreadyExists));
        assert!(s.put(oid(2), b"x").is_err());
        assert!(s.delete(oid(1)).is_err());
        assert!(s.get(oid(1)).is_err());
        let owner = open(dir.path(), &[]).unwrap();
        owner.claim(lid(1)).unwrap();
        assert_eq!(owner.get(oid(1)).unwrap(), b"theirs");
    }

    #[test]
    fn second_instance_is_refused_until_the_first_closes() {
        let dir = tempfile::tempdir().unwrap();
        let first = open(dir.path(), &[]).unwrap();
        first.init(lid(1)).unwrap();
        let second = open(dir.path(), &[]).unwrap();
        assert!(matches!(second.claim(lid(1)), Err(StorageError::Busy(_))));
        first.close().unwrap();
        second.claim(lid(1)).unwrap();
    }

    #[test]
    fn closed_store_is_unavailable() {
        let (_dir, s) = fresh();
        s.close().unwrap();
        assert_eq!(s.get(oid(1)), Err(StorageError::Unavailable));
        assert_eq!(s.put(oid(1), b"x"), Err(StorageError::Unavailable));
    }

    #[test]
    fn leftovers_in_incoming_are_removed_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        s.init(lid(1)).unwrap();
        s.close().unwrap();
        let incoming = dir.path().join("incoming");
        let ours = [
            incoming.join(format!("filestore-object.{}", "0a".repeat(16))),
            incoming.join(format!("filestore-snapshot.{}", "0a".repeat(16))),
        ];
        // 不是驱动自己起的名字：别人放进来的，不动。
        let theirs = [
            incoming.join("photo.jpg"),
            incoming.join("snapshot.zip"),
            // 日期、校验和起的名字。
            incoming.join("snapshot.20261222"),
            incoming.join("filestore-snapshot.20261222"),
            incoming.join(format!("{}.20261222", "ab".repeat(16))),
            incoming.join(format!("filestore-backup.{}", "0a".repeat(16))),
        ];
        for p in ours.iter().chain(&theirs) {
            fs::write(p, b"half written").unwrap();
        }
        let s = open(dir.path(), &[]).unwrap();
        assert!(ours.iter().all(|p| p.exists()), "核对之前不清理");
        s.claim(lid(1)).unwrap();
        for p in &theirs {
            assert!(p.exists(), "删掉了 {}", p.display());
        }
        assert!(ours.iter().all(|p| !p.exists()));
        // 大写的也不认。只比名字：macOS 和 Windows 的文件名不分大小写，放不下只差大小写的两个文件。
        assert!(!is_temp_name(&format!(
            "filestore-object.{}",
            "0A".repeat(16)
        )));
    }

    /// 写入时用的名字就是清理认的名字：写到一半崩溃留下的才清得掉。
    #[test]
    fn what_a_write_leaves_in_incoming_has_a_name_that_is_cleaned() {
        struct Look(PathBuf, Vec<String>);
        impl Read for Look {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                let names = fs::read_dir(&self.0)?.flatten();
                self.1
                    .extend(names.map(|e| e.file_name().to_str().unwrap().to_string()));
                Ok(0)
            }
        }
        let (dir, s) = fresh();
        let mut look = Look(dir.path().join("incoming"), Vec::new());
        s.put_snapshot("fs-a.db", &mut look, 0).unwrap();
        assert_eq!(look.1.len(), 1);
        assert!(is_temp_name(&look.1[0]), "{}", look.1[0]);
        assert!(is_temp_name(&temp_name(OBJECT)));
    }

    #[test]
    fn opening_a_directory_that_is_not_a_storage_location_changes_nothing_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("incoming").join("photo.jpg");
        fs::create_dir(dir.path().join("incoming")).unwrap();
        fs::write(&photo, b"mine").unwrap();
        let s = open(dir.path(), &[]).unwrap();
        assert_eq!(s.identity().unwrap(), None);
        assert_eq!(fs::read(&photo).unwrap(), b"mine");
        assert!(!dir.path().join(".lock").exists());
        // 还不是存储位置：不收数据。
        assert!(s.put(oid(1), b"x").is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        // 明确添加之后才锁住、写标记；用户原来的文件还在，之后再打开也不删。
        s.init(lid(1)).unwrap();
        s.put(oid(1), b"x").unwrap();
        s.close().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        s.claim(lid(1)).unwrap();
        assert_eq!(s.get(oid(1)).unwrap(), b"x");
        assert_eq!(fs::read(&photo).unwrap(), b"mine");
    }

    // Windows 不允许改名正被占用的目录，也拿不到设备号。
    #[cfg(unix)]
    #[test]
    fn a_vanished_directory_is_unavailable_not_missing() {
        let (dir, s) = fresh();
        s.put(oid(1), b"x").unwrap();
        let moved = dir.path().with_extension("moved");
        fs::rename(dir.path(), &moved).unwrap();
        assert_eq!(s.get(oid(1)), Err(StorageError::Unavailable));
        assert_eq!(s.put(oid(2), b"y"), Err(StorageError::Unavailable));
        assert_eq!(s.stat(), Err(StorageError::Unavailable));
        fs::rename(&moved, dir.path()).unwrap();
        assert_eq!(s.get(oid(1)).unwrap(), b"x");
    }

    /// 写到一半目录被移走：写入失败，原来的路径上不留下空架子，目录挪得回来、照样能用。
    #[cfg(unix)]
    #[test]
    fn a_write_never_recreates_a_directory_that_was_moved_away() {
        /// 读第一次时把存储位置的目录移走。
        struct MoveAway(PathBuf, PathBuf);
        impl Read for MoveAway {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                if self.0.exists() {
                    fs::rename(&self.0, &self.1)?;
                }
                Ok(0)
            }
        }
        for link in ["hardlink", "rename"] {
            let outer = tempfile::tempdir().unwrap();
            let (root, moved) = (outer.path().join("disk"), outer.path().join("moved"));
            fs::create_dir(&root).unwrap();
            let s = open(&root, &[("link", link)]).unwrap();
            s.init(lid(1)).unwrap();
            // 快照第一次写时要建 `metadata/`：正好在移走之后。
            let mut src = MoveAway(root.clone(), moved.clone());
            assert_eq!(
                s.put_snapshot("fs-a.db", &mut src, 0),
                Err(StorageError::Unavailable)
            );
            assert!(!root.exists(), "{link}：把移走的目录又建了出来");
            assert_eq!(s.put(oid(1), b"x"), Err(StorageError::Unavailable));
            assert!(!root.exists(), "{link}");
            fs::rename(&moved, &root).unwrap();
            s.put(oid(1), b"x").unwrap();
            s.put_snapshot("fs-a.db", &mut &b"y"[..], 1).unwrap();
        }
    }

    #[test]
    fn directories_are_made_level_by_level_but_never_the_root_itself() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("disk");
        let sub = Path::new("object").join("ab");
        let e = make_dir(&root, &sub).unwrap_err();
        assert_eq!(classify(&e), StorageError::Unavailable);
        assert!(!root.exists());
        fs::create_dir(&root).unwrap();
        make_dir(&root, &sub).unwrap();
        make_dir(&root, &sub).unwrap();
        assert!(root.join(&sub).is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn too_many_open_files_is_about_this_process_not_the_location() {
        for code in [
            rustix::io::Errno::MFILE.raw_os_error(),
            rustix::io::Errno::NFILE.raw_os_error(),
        ] {
            let e = classify(&io::Error::from_raw_os_error(code));
            assert!(matches!(e, StorageError::ProcessLimit(_)), "{e:?}");
        }
        let e = classify(&io::Error::from_raw_os_error(
            rustix::io::Errno::IO.raw_os_error(),
        ));
        assert!(matches!(e, StorageError::Transient(_)), "{e:?}");
    }

    /// 说不说得出要看文件系统；说得出的，两个 object 不会在同一个地方，问了也不改变什么。
    #[test]
    fn the_position_on_the_disk_is_told_where_the_file_system_can() {
        let (_dir, s) = fresh();
        s.put(oid(1), &[1; 9000]).unwrap();
        s.put(oid(2), &[2; 9000]).unwrap();
        let (a, b) = (s.position(oid(1)), s.position(oid(2)));
        assert_eq!(a.is_some(), b.is_some());
        assert!(a.is_none() || a != b);
        assert_eq!(s.position(oid(1)), a);
        assert_eq!(s.position(oid(3)), None);
        assert_eq!(s.get(oid(1)).unwrap(), [1; 9000]);
    }

    #[test]
    fn stat_reports_real_space() {
        let (_dir, s) = fresh();
        let st = s.stat().unwrap();
        assert!(st.total.unwrap() > 0);
        assert!(st.free.unwrap() <= st.total.unwrap());
        // 同一个文件系统上的另一个目录：标识相同。
        let (_other, t) = fresh();
        assert!(st.filesystem.is_some());
        assert_eq!(t.stat().unwrap().filesystem, st.filesystem);
    }

    #[test]
    fn check_validates_config() {
        let dir = tempfile::tempdir().unwrap();
        let d = LocalDirDriver;
        let ok = Config::new().with("path", dir.path().to_str().unwrap());
        assert!(d.check(&ok).is_ok());
        assert!(d.check(&Config::new()).is_err());
        assert!(
            d.check(&Config::new().with("path", "/no/such/dir/at/all"))
                .is_err()
        );
        let file = dir.path().join("a_file");
        fs::write(&file, b"x").unwrap();
        assert!(
            d.check(&Config::new().with("path", file.to_str().unwrap()))
                .is_err()
        );
        assert!(d.check(&ok.clone().with("link", "magic")).is_err());
        assert!(d.check(&ok.with("max_object_size", "big")).is_err());
        // 检查不会在目录里留下任何东西。
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn limits_follow_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[("max_object_size", "1000")]).unwrap();
        assert_eq!(s.limits().max, 1000);
    }

    #[test]
    fn concurrent_puts_of_one_id_have_one_winner() {
        let (_dir, s) = fresh();
        let s: Arc<dyn ObjectStore> = Arc::from(s);
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || s.put(oid(1), &[i as u8]))
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter(|r| r.is_err())
                .all(|r| *r == Err(StorageError::AlreadyExists))
        );
    }

    #[test]
    fn matches_the_reference_model() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config as PConfig, TestRunner};
        let dir = tempfile::tempdir().unwrap();
        let counter = std::cell::Cell::new(0u32);
        let mut runner = TestRunner::new(PConfig::with_cases(40));
        runner
            .run(
                &crate::testkit::object_store::actions_strategy(),
                |actions| {
                    // 每个用例用自己的子目录，互不影响。
                    counter.set(counter.get() + 1);
                    let sub = dir.path().join(format!("case{}", counter.get()));
                    fs::create_dir(&sub).unwrap();
                    let mode = if counter.get().is_multiple_of(2) {
                        "rename"
                    } else {
                        "hardlink"
                    };
                    let store = open(&sub, &[("link", mode)]).unwrap();
                    store.init(lid(1)).unwrap();
                    crate::testkit::object_store::run_actions(store.as_ref(), &actions)
                        .map_err(TestCaseError::fail)
                },
            )
            .unwrap();
    }
}
