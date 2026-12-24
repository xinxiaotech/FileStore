//! 接入：打开存储位置、核对身份标记，得到能用的实例。

use std::fmt;
use std::sync::Arc;

use crate::locations::ControlError;
use crate::locations::records::{LocationRecord, list};
use crate::meta::Meta;
use crate::placement::DesiredState;
use crate::storage::managed::{ManagedOptions, ManagedStore};
use crate::storage::{DriverSource, LocationId, ObjectStore, StorageError};
use crate::util::hex;

/// 启动时接入的结果。
pub struct Attached {
    /// 数据层用的存储位置（已经包上并发限制和健康状态）。
    pub stores: Vec<(LocationId, Arc<dyn ObjectStore>)>,
    /// 同一批存储位置的管理句柄，后台探测和存储位置视图用。
    pub managed: Vec<(LocationId, Arc<ManagedStore>)>,
    /// 没能接入的存储位置及原因。数据层只会用接入成功的存储位置。
    pub problems: Vec<(String, Problem)>,
}

/// 接入一个存储位置失败的原因。
#[derive(Debug)]
pub(super) enum AttachError {
    /// 身份标记是另一个存储位置的。
    Mismatch(LocationId),
    /// 正被另一个实例占用。
    Busy(String),
    Other(String),
}

impl From<StorageError> for AttachError {
    fn from(e: StorageError) -> Self {
        match e {
            StorageError::Busy(_) => Self::Busy(e.to_string()),
            e => Self::Other(e.to_string()),
        }
    }
}

/// 一个存储位置没能接入的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// 给用户看的说明。
    pub text: String,
    /// 正被另一个实例占用：不是它自己有问题。
    pub busy: bool,
}

impl From<String> for Problem {
    fn from(text: String) -> Self {
        Self { text, busy: false }
    }
}

impl From<AttachError> for Problem {
    fn from(e: AttachError) -> Self {
        Self {
            text: e.to_string(),
            busy: matches!(e, AttachError::Busy(_)),
        }
    }
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mismatch(other) => write!(f, "身份标记不符：标记是 {}", hex(&other.0)),
            Self::Busy(m) | Self::Other(m) => write!(f, "{m}"),
        }
    }
}

/// 接入一个存储位置：打开实例并核对身份标记。
pub(super) fn attach_one(
    meta: &Meta,
    rec: &LocationRecord,
    drivers: &dyn DriverSource,
) -> Result<Arc<dyn ObjectStore>, AttachError> {
    let d = drivers.find(&rec.driver).map_err(AttachError::Other)?;
    let store = d.open(&rec.config)?;
    // 从设备上读，不靠系统缓存里的：盘没了、它的文件系统还在时，缓存里的标记仍读得到。
    let r = match store.identity_from_device() {
        // 身份对上了才独占、清理（接着别的盘时那里的东西一点不动）。
        Ok(Some(id)) if id == rec.id => match store.claim(rec.id) {
            // 里面有这台机器打不开的内容时不接入：读不懂的副本不是坏了。
            Ok(()) => match crate::keys::file::check_in(
                meta,
                rec.id,
                store.as_ref(),
                rec.desired == DesiredState::Enabled,
            ) {
                Ok(()) => return Ok(Arc::from(store)),
                Err(e) => AttachError::Other(e.to_string()),
            },
            Err(e) => e.into(),
        },
        Ok(Some(other)) => AttachError::Mismatch(other),
        Ok(None) => AttachError::Other("没有身份标记，可能没有挂载".into()),
        Err(e) => e.into(),
    };
    let _ = store.close();
    Err(r)
}

/// 接入之后查第一次空间最多等多久。
const FIRST_STAT: std::time::Duration = std::time::Duration::from_secs(5);

/// 接入了的实例包上管理句柄，先查一次空间：一次性的命令没有后台的查询。
pub(super) fn managed(id: LocationId, store: Arc<dyn ObjectStore>) -> Arc<ManagedStore> {
    let m = Arc::new(ManagedStore::new(id, store, ManagedOptions::default()));
    m.first_stat(FIRST_STAT);
    m
}

/// 对每个记录的存储位置尝试接入一次，并核对身份标记。期望状态是下线的不接入：它们等用户上线。
pub fn attach_all(meta: &Meta, drivers: &dyn DriverSource) -> Result<Attached, ControlError> {
    let mut out = Attached {
        stores: Vec::new(),
        managed: Vec::new(),
        problems: Vec::new(),
    };
    let records: Vec<_> = list(meta)?
        .into_iter()
        .filter(|r| r.desired != DesiredState::Offline)
        .collect();
    // 同时接入：有一个很久没有回应（网络上的、驱动卡住的）时，只等最慢的那一个，不一个个地等。
    let results: Vec<_> = std::thread::scope(|s| {
        let running: Vec<_> = records
            .iter()
            .map(|rec| {
                s.spawn(move || attach_one(meta, rec, drivers).map(|store| managed(rec.id, store)))
            })
            .collect();
        running
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(AttachError::Other("内部错误：接入时出错".into())))
            })
            .collect()
    });
    for (rec, result) in records.into_iter().zip(results) {
        match result {
            Ok(m) => {
                out.stores.push((rec.id, m.clone()));
                out.managed.push((rec.id, m));
            }
            Err(e) => out.problems.push((rec.name, e.into())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locations::testing::{add, dir_config, listing, setup};

    #[test]
    fn add_list_and_attach() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let ra = add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        let rb = add(
            &meta,
            &drivers,
            &clock,
            "b",
            "local-dir",
            dir_config(b.path()),
        )
        .unwrap();
        assert_ne!(ra.id, rb.id);
        let listed = list(&meta).unwrap();
        assert_eq!(
            listed.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(listed[0].config, dir_config(a.path()));
        let attached = attach_all(&meta, &drivers).unwrap();
        assert_eq!(attached.stores.len(), 2);
        assert!(attached.problems.is_empty());
    }

    /// 接入时路径上是别的盘：另一个存储位置（它的 incoming/ 里可能有正在进行的写入），或者用户自己的
    /// 目录。什么也不删、不留锁文件。
    #[test]
    fn attaching_with_the_wrong_disk_connected_changes_nothing_on_it() {
        let (meta, drivers, clock) = setup();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("disk");
        std::fs::create_dir(&path).unwrap();
        add(&meta, &drivers, &clock, "a", "local-dir", dir_config(&path)).unwrap();
        std::fs::rename(&path, root.path().join("mine")).unwrap();
        for marker in [Some("ff".repeat(16)), None] {
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(path.join("incoming")).unwrap();
            if let Some(m) = &marker {
                std::fs::write(path.join(".location"), m).unwrap();
            }
            std::fs::write(path.join("incoming/photo.jpg"), b"mine").unwrap();
            let writing = format!("incoming/filestore-object.{}", "0a".repeat(16));
            std::fs::write(path.join(writing), b"half").unwrap();
            let before = listing(&path);
            let attached = attach_all(&meta, &drivers).unwrap();
            assert!(attached.stores.is_empty());
            assert_eq!(attached.problems.len(), 1);
            assert_eq!(listing(&path), before, "{marker:?}");
        }
        // 接回自己的盘：照常接入，崩溃留下的临时文件清掉。
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::rename(root.path().join("mine"), &path).unwrap();
        let left = path.join(format!("incoming/filestore-object.{}", "0a".repeat(16)));
        std::fs::write(&left, b"half").unwrap();
        assert_eq!(attach_all(&meta, &drivers).unwrap().stores.len(), 1);
        assert!(!left.exists());
    }

    #[test]
    fn adding_a_directory_removes_nothing_from_its_incoming() {
        let (meta, drivers, clock) = setup();
        let writing = format!("incoming/filestore-object.{}", "0a".repeat(16));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("incoming")).unwrap();
        std::fs::write(dir.path().join("incoming/photo.jpg"), b"mine").unwrap();
        std::fs::write(dir.path().join(&writing), b"half").unwrap();
        // 已经属于别的文件系统：拒绝，一点不动。
        std::fs::write(dir.path().join(".location"), "ff".repeat(16)).unwrap();
        let before = listing(dir.path());
        let add_it = |name: &str| {
            add(
                &meta,
                &drivers,
                &clock,
                name,
                "local-dir",
                dir_config(dir.path()),
            )
        };
        assert!(
            add_it("a")
                .unwrap_err()
                .to_string()
                .contains("已有身份标记")
        );
        assert_eq!(listing(dir.path()), before);
        // 用户自己的目录：能添加，原来的文件都在。
        std::fs::remove_file(dir.path().join(".location")).unwrap();
        add_it("a").unwrap();
        assert!(dir.path().join("incoming/photo.jpg").exists());
        assert!(dir.path().join(&writing).exists());
        assert_eq!(attach_all(&meta, &drivers).unwrap().stores.len(), 1);
        assert!(dir.path().join("incoming/photo.jpg").exists());
    }

    #[test]
    fn a_missing_or_swapped_directory_is_reported_not_attached() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "b",
            "local-dir",
            dir_config(b.path()),
        )
        .unwrap();
        // a 的目录被换成了没有标记的空目录，b 的目录被整个挪走。
        std::fs::remove_file(a.path().join(".location")).unwrap();
        let moved = b.path().with_extension("moved");
        std::fs::rename(b.path(), &moved).unwrap();
        let attached = attach_all(&meta, &drivers).unwrap();
        assert!(attached.stores.is_empty());
        assert_eq!(attached.problems.len(), 2);
        std::fs::rename(&moved, b.path()).unwrap();
    }
}
