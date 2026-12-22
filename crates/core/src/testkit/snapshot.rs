//! 元数据库快照：取、放、核对、清理、恢复。

use std::sync::{Arc, Mutex};

use crate::clock::SystemClock;
use crate::data::{DataLayer, Options};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, Locations, ObservedState};
use crate::snapshot::{self, SnapshotName, Source};
use crate::storage::memory::{Control, MemoryStore, Op};
use crate::storage::{LocationId, ObjectStore, StorageError};

struct View(Mutex<Vec<LocationInfo>>);

impl Locations for View {
    fn locations(&self) -> Vec<LocationInfo> {
        self.0.lock().unwrap().clone()
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    db: std::path::PathBuf,
    meta: Arc<Meta>,
    layer: DataLayer,
    view: Arc<View>,
    stores: Vec<Arc<MemoryStore>>,
    controls: Vec<Control>,
}

fn lid(i: usize) -> LocationId {
    LocationId([i as u8 + 1; 16])
}

/// 一个放在临时目录里的元数据库，`n` 个内存存储位置（名字 l0、l1……），都启用、在线、不保留空间。
fn rig(n: usize) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let meta = Arc::new(Meta::open(&db).unwrap());
    meta.init_tile_size(16).unwrap();
    let mut stores = Vec::new();
    let mut controls = Vec::new();
    let mut infos = Vec::new();
    for i in 0..n {
        let (s, c) = MemoryStore::standalone(None);
        stores.push(Arc::new(s));
        controls.push(c);
        infos.push(LocationInfo::new(lid(i), &format!("l{i}")));
    }
    let view = Arc::new(View(Mutex::new(infos)));
    let layer = DataLayer::new(
        meta.clone(),
        stores
            .iter()
            .enumerate()
            .map(|(i, s)| (lid(i), s.clone() as Arc<dyn ObjectStore>))
            .collect(),
        Arc::new(SystemClock),
        Options::default(),
    )
    .unwrap()
    .with_locations(view.clone());
    Rig {
        _dir: dir,
        db,
        meta,
        layer,
        view,
        stores,
        controls,
    }
}

fn take(r: &Rig) -> Result<snapshot::SnapshotReport, crate::data::DataError> {
    snapshot::take(&r.layer, &mut |_, _| true)
}

fn ours(c: &Control) -> Vec<SnapshotName> {
    c.snapshot_names()
        .iter()
        .filter_map(|n| SnapshotName::parse(n))
        .collect()
}

#[test]
fn names_carry_the_file_system_the_time_the_size_and_the_checksum() {
    let n = SnapshotName {
        fs_id: "0123456789abcdef0123456789abcdef".into(),
        at_ms: 1_797_934_500_123,
        size: 4096,
        crc: 0xdead_beef,
    };
    let s = n.format();
    assert_eq!(
        s,
        "fs-0123456789abcdef0123456789abcdef-20261222T101500123Z-4096-deadbeef.db"
    );
    assert_eq!(SnapshotName::parse(&s), Some(n));
    for bad in [
        "fs-0123-20261222T101500123Z-4096-deadbeef.db",
        "fs-0123456789abcdef0123456789abcdef-20261322T101500123Z-4096-deadbeef.db",
        "fs-0123456789abcdef0123456789abcdef-20261222T101500123Z--deadbeef.db",
        "fs-0123456789abcdef0123456789abcdef-20261222T101500123Z-4096-deadbeef.db.part",
        "notes.txt",
    ] {
        assert_eq!(SnapshotName::parse(bad), None, "{bad}");
    }
    assert_eq!(snapshot::format_time(0), "19700101T000000000Z");
}

#[test]
fn a_snapshot_goes_to_every_location_that_takes_new_data_and_reads_back_as_the_database() {
    let r = rig(6);
    {
        let mut v = r.view.0.lock().unwrap();
        v[1].desired = DesiredState::ReadOnly;
        v[2].desired = DesiredState::Drained;
        v[3].observed = ObservedState::Offline;
        // 放下快照之后会不高于保留空间。
        v[4].free = Some(1000);
        v[4].reserve = 900;
    }
    let rep = take(&r).unwrap();
    assert_eq!(rep.written, vec!["l0".to_string(), "l5".to_string()]);
    let skipped: Vec<&str> = rep.skipped.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(skipped, ["l1", "l2", "l3", "l4"]);
    assert!(rep.failed.is_empty());
    assert!(rep.skipped[3].1.contains("保留空间"), "{:?}", rep.skipped);
    for (i, c) in r.controls.iter().enumerate() {
        let n = c.snapshot_names();
        assert_eq!(n.len(), usize::from(i == 0 || i == 5), "l{i}: {n:?}");
    }
    let name = SnapshotName::parse(&rep.name).unwrap();
    assert_eq!(name.fs_id, r.meta.fs_id().unwrap());
    assert_eq!(name.size, rep.size);
    // 取回来是一个完整的、同一个文件系统的元数据库。
    let target = r.db.with_file_name("back.db");
    let got = snapshot::recover(
        &[Source {
            label: "l0".into(),
            store: r.stores[0].clone(),
        }],
        None,
        &target,
    )
    .unwrap();
    assert_eq!(got.name, name);
    let back = Meta::open(&target).unwrap();
    assert_eq!(back.fs_id().unwrap(), r.meta.fs_id().unwrap());
    assert_eq!(back.tile_size().unwrap(), Some(16));
    // 结果记下了，下一次从这次算起。
    let (last, ok) = snapshot::last(&r.meta).unwrap();
    let last = last.unwrap();
    assert_eq!(last.written, rep.written);
    assert_eq!(last.skipped, rep.skipped);
    assert_eq!(ok, Some(rep.at_ms));
    assert_eq!(
        snapshot::next_at(&r.meta).unwrap(),
        Some(rep.at_ms + snapshot::BUILTIN_EVERY.ms().unwrap())
    );
}

#[test]
fn old_snapshots_are_pruned_only_after_a_new_good_one_and_never_the_new_one() {
    let r = rig(2);
    snapshot::set_keep(&r.meta, Some(3)).unwrap();
    let fs_id = r.meta.fs_id().unwrap();
    let stamp = |at_ms: u64| {
        SnapshotName {
            fs_id: fs_id.clone(),
            at_ms,
            size: 1,
            crc: 0,
        }
        .format()
    };
    // l0 上已有 4 份更早的（其中一份时间比现在还晚：时钟曾经拨快过），一份别的文件系统的，
    // 和一个读不懂名字的文件。
    let future = snapshot::SnapshotReport::default().at_ms + 4_000_000_000_000;
    for at in [1_000, 2_000, 3_000, future] {
        r.controls[0].overwrite_snapshot(&stamp(at), vec![0]);
    }
    let other = SnapshotName {
        fs_id: "ffffffffffffffffffffffffffffffff".into(),
        at_ms: 1,
        size: 1,
        crc: 0,
    }
    .format();
    r.controls[0].overwrite_snapshot(&other, vec![0]);
    r.controls[0].overwrite_snapshot("keep-me.txt", vec![0]);
    // l1 写不进去：它上面的旧快照不动。
    for at in [1_000, 2_000, 3_000, 4_000] {
        r.controls[1].overwrite_snapshot(&stamp(at), vec![0]);
    }
    r.controls[1].fail_next(Op::PutSnapshot, StorageError::NoSpace, 1);
    let rep = take(&r).unwrap();
    assert_eq!(rep.written, ["l0"]);
    assert_eq!(rep.failed.len(), 1);
    assert_eq!(rep.pruned, 2);
    let mut left = r.controls[0].snapshot_names();
    left.sort();
    let mut want = vec![
        rep.name.clone(),
        stamp(future),
        stamp(3_000),
        other,
        "keep-me.txt".to_string(),
    ];
    want.sort();
    assert_eq!(left, want);
    assert_eq!(r.controls[1].snapshot_names().len(), 4);
    // 只留 1 份：只剩刚放的这一份（它比“将来”的那份旧，照样留着）。
    snapshot::set_keep(&r.meta, Some(1)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let rep = take(&r).unwrap();
    let ours: Vec<String> = ours(&r.controls[0])
        .into_iter()
        .filter(|n| n.fs_id == fs_id)
        .map(|n| n.format())
        .collect();
    assert_eq!(ours, std::slice::from_ref(&rep.name));
    // 这一次 l1 写成了，它上面也只剩新的一份。
    assert_eq!(r.controls[1].snapshot_names(), [rep.name]);
}

#[test]
fn a_snapshot_that_reads_back_wrong_is_removed_and_counts_as_not_placed() {
    let r = rig(2);
    r.controls[0].fail_next(
        Op::GetSnapshot,
        StorageError::Transient("读不出来".into()),
        1,
    );
    r.controls[1].set_offline(true);
    let err = take(&r).unwrap_err().to_string();
    assert!(err.contains("一份也没有放成"), "{err}");
    assert!(r.controls[0].snapshot_names().is_empty());
    let (last, ok) = snapshot::last(&r.meta).unwrap();
    let last = last.unwrap();
    assert!(!last.ok());
    assert_eq!(last.failed.len(), 2, "{last:?}");
    assert_eq!(ok, None);
    // 从来没成功过：一份也没放成之后，过一小时再试。
    assert_eq!(
        snapshot::next_at(&r.meta).unwrap(),
        Some(last.at_ms + snapshot::RETRY_MS)
    );
}

#[test]
fn the_schedule_follows_the_setting_and_off_turns_it_off() {
    let r = rig(1);
    assert_eq!(snapshot::next_at(&r.meta).unwrap(), Some(0));
    snapshot::set_every(&r.meta, Some(snapshot::Every::parse("2d").unwrap())).unwrap();
    let rep = take(&r).unwrap();
    assert_eq!(
        snapshot::next_at(&r.meta).unwrap(),
        Some(rep.at_ms + 2 * 24 * 3600 * 1000)
    );
    snapshot::set_every(&r.meta, Some(snapshot::Every::Off)).unwrap();
    assert_eq!(snapshot::next_at(&r.meta).unwrap(), None);
    assert!(snapshot::Every::parse("30m").is_err());
    assert!(snapshot::Every::parse("0").is_err());
    assert_eq!(
        snapshot::Every::parse("12").unwrap(),
        snapshot::Every::Every(12 * 3600 * 1000)
    );
    assert!(snapshot::set_keep(&r.meta, Some(0)).is_err());
}

#[test]
fn a_cancelled_snapshot_keeps_what_it_placed() {
    let r = rig(3);
    let rep = snapshot::take(&r.layer, &mut |done, _| done < 1).unwrap();
    assert!(rep.cancelled);
    assert_eq!(rep.written, ["l0"]);
    assert_eq!(r.controls[1].snapshot_names().len(), 0);
}

/// 取快照的同时有写入：每一份都是某个时刻的完整状态（同一个事务里写的两张表行数相同），
/// 通过完整性检查；写入不用等快照。
#[test]
fn snapshots_taken_during_writes_are_consistent() {
    let r = rig(1);
    r.meta
        .with(|c| {
            c.execute_batch("CREATE TABLE t1(v BLOB); CREATE TABLE t2(v BLOB);")?;
            Ok(())
        })
        .unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (meta, stop) = (r.meta.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                meta.with(|c| {
                    let tx = c.transaction()?;
                    let blob = vec![n as u8; 2048];
                    tx.execute("INSERT INTO t1(v) VALUES(?1)", [&blob])?;
                    tx.execute("INSERT INTO t2(v) VALUES(?1)", [&blob])?;
                    tx.commit()?;
                    Ok(())
                })
                .unwrap();
                n += 1;
            }
            n
        })
    };
    let mut seen = Vec::new();
    for i in 0..5 {
        snapshot::set_keep(&r.meta, Some(100)).unwrap();
        let rep = take(&r).unwrap();
        let target = r.db.with_file_name(format!("check{i}.db"));
        snapshot::recover(
            &[Source {
                label: "l0".into(),
                store: r.stores[0].clone(),
            }],
            None,
            &target,
        )
        .unwrap();
        let c = rusqlite::Connection::open(&target).unwrap();
        let a: i64 = c
            .query_row("SELECT COUNT(*) FROM t1", [], |r| r.get(0))
            .unwrap();
        let b: i64 = c
            .query_row("SELECT COUNT(*) FROM t2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(a, b, "快照 {} 是半个事务", rep.name);
        seen.push(a);
        std::fs::remove_file(&target).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let written = writer.join().unwrap();
    assert!(written > 0);
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
}

#[test]
fn recovery_skips_torn_and_foreign_snapshots_and_takes_the_newest_good_one() {
    let r = rig(2);
    let first = take(&r).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let second = take(&r).unwrap();
    // l0 上最新的一份被截断了（名字还在：像写了一半的文件被人拷了进来）。
    let full = {
        let mut v = Vec::new();
        r.stores[0].get_snapshot(&second.name, &mut v).unwrap();
        v
    };
    r.controls[0].overwrite_snapshot(&second.name, full[..full.len() / 2].to_vec());
    let sources = |which: &[usize]| -> Vec<Source> {
        which
            .iter()
            .map(|&i| Source {
                label: format!("l{i}"),
                store: r.stores[i].clone(),
            })
            .collect()
    };
    let target = r.db.with_file_name("r1.db");
    let got = snapshot::recover(&sources(&[0]), None, &target).unwrap();
    assert_eq!(got.name.format(), first.name);
    assert_eq!(got.skipped.len(), 1);
    assert!(got.skipped[0].2.contains("校验和"), "{:?}", got.skipped);
    // 同一份在另一个存储位置上是好的：用那一份。
    let target2 = r.db.with_file_name("r2.db");
    let got = snapshot::recover(&sources(&[0, 1]), None, &target2).unwrap();
    assert_eq!(got.name.format(), second.name);
    assert_eq!(got.source, "l1");
    // 已经存在的不覆盖。
    assert!(
        snapshot::recover(&sources(&[1]), None, &target2)
            .unwrap_err()
            .contains("已存在")
    );
    // 名字和大小、校验和都对，但里面是另一个文件系统：不用。
    let other = rig(1);
    let theirs = take(&other).unwrap();
    let bytes = {
        let mut v = Vec::new();
        other.stores[0].get_snapshot(&theirs.name, &mut v).unwrap();
        v
    };
    let mut forged = SnapshotName::parse(&theirs.name).unwrap();
    forged.fs_id = r.meta.fs_id().unwrap();
    forged.at_ms += 10_000_000;
    r.controls[1].overwrite_snapshot(&forged.format(), bytes);
    let target3 = r.db.with_file_name("r3.db");
    let got = snapshot::recover(&sources(&[1]), None, &target3).unwrap();
    assert_eq!(got.name.format(), second.name);
    assert!(
        got.skipped[0].2.contains("文件系统 id"),
        "{:?}",
        got.skipped
    );
    // 有两个文件系统的快照时要指定。
    other.controls[0].overwrite_snapshot("x", vec![]);
    let mixed = vec![
        Source {
            label: "mine".into(),
            store: r.stores[1].clone(),
        },
        Source {
            label: "theirs".into(),
            store: other.stores[0].clone(),
        },
    ];
    let target4 = r.db.with_file_name("r4.db");
    let err = snapshot::recover(&mixed, None, &target4).unwrap_err();
    assert!(err.contains("--fs"), "{err}");
    let got = snapshot::recover(&mixed, Some(&other.meta.fs_id().unwrap()), &target4).unwrap();
    assert_eq!(got.name.format(), theirs.name);
    // 什么也没有。
    let empty = rig(1);
    let err = snapshot::recover(&sources(&[]), None, &empty.db.with_file_name("x.db"));
    assert!(err.unwrap_err().contains("没有找到"));
    let _ = empty;
}

#[test]
fn a_location_whose_driver_has_no_snapshot_area_is_skipped() {
    struct NoArea(Arc<MemoryStore>);
    impl ObjectStore for NoArea {
        fn put(&self, id: crate::storage::ObjectId, d: &[u8]) -> Result<(), StorageError> {
            self.0.put(id, d)
        }
        fn get(&self, id: crate::storage::ObjectId) -> Result<Vec<u8>, StorageError> {
            self.0.get(id)
        }
        fn delete(&self, id: crate::storage::ObjectId) -> Result<(), StorageError> {
            self.0.delete(id)
        }
        fn stat(&self) -> Result<crate::storage::Stat, StorageError> {
            self.0.stat()
        }
        fn limits(&self) -> crate::storage::Limits {
            self.0.limits()
        }
        fn capabilities(&self) -> crate::storage::Capabilities {
            self.0.capabilities()
        }
        fn identity(&self) -> Result<Option<LocationId>, StorageError> {
            self.0.identity()
        }
        fn init(&self, id: LocationId) -> Result<(), StorageError> {
            self.0.init(id)
        }
        fn close(&self) -> Result<(), StorageError> {
            Ok(())
        }
    }
    let r = rig(1);
    let layer = DataLayer::new(
        r.meta.clone(),
        vec![(
            lid(0),
            Arc::new(NoArea(r.stores[0].clone())) as Arc<dyn ObjectStore>,
        )],
        Arc::new(SystemClock),
        Options::default(),
    )
    .unwrap()
    .with_locations(r.view.clone());
    let err = snapshot::take(&layer, &mut |_, _| true).unwrap_err();
    assert!(err.to_string().contains("驱动没有快照区"), "{err}");
}
