//! 改动存储位置之前的预览：空间、文件、按标签的策略、不挡着别的操作，和很多副本时的开销。
//! 和调和做的是不是一样由 `multi_location` 里的随机测试核对。

use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::params;

use super::multi_location::{Multi, copies, lid, preview_change_at};
use crate::clock::{ManualClock, Timestamp};
use crate::data::{DataLayer, Options};
use crate::location_preview::{Amount, LocationChange, Obstacle, Policies, preview};
use crate::locations::Losses;
use crate::meta::Meta;
use crate::naming::{Ctx, Entry, Fs, ROOT, TagOrigin, TagPolicy, XattrFlag};
use crate::placement::{LocationInfo, Locations, ReplicaRequirementClause, Selector, Tags};
use crate::policy_store::{self, ConfigChange, PolicyParts};
use crate::storage::memory::MemoryStore;
use crate::storage::{LocationId, ObjectStore};

const DRAIN: LocationChange = LocationChange::Drain { fallback: true };

fn amount(count: u64, bytes: u64) -> Amount {
    Amount { count, bytes }
}

/// 每个单独都放得下、一起放不下：放满一个再放下一个，都放不下的留着，说明是哪几个没有空间。
/// 共用一个底层文件系统的几个只算一份空间。
#[test]
fn objects_that_only_fit_one_by_one_are_counted_together() {
    let m = Multi::new(3, copies(1));
    for i in [1, 2] {
        m.edit_location(i, |l| l.free = Some(1));
    }
    for _ in 0..4 {
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, &[7; 6]).unwrap();
        m.flush(id).unwrap();
    }
    let policies = Policies::new(copies(1));
    assert!(m.replicas().values().all(|l| l.contains(&lid(0))));
    m.edit_location(1, |l| (l.free, l.reserve) = (Some(112), 100));
    m.edit_location(2, |l| l.free = Some(7));

    let p = preview_change_at(&m, &policies, &[], 0, &DRAIN);
    let stuck = &p.stuck[0];
    assert_eq!(
        (stuck.why, &stuck.at[..]),
        (Obstacle::NoRoom, &["loc1".into(), "loc2".into()][..])
    );
    assert_eq!((p.copy, stuck.amount), (amount(3, 18), amount(1, 6)));
    assert_eq!(p.reclaim, p.copy);
    let t: Vec<_> = p.targets.iter().map(|t| (t.placed, t.room)).collect();
    assert_eq!(t, [(amount(2, 12), Some(12)), (amount(1, 6), Some(7))]);

    // 同一块盘上的两个目录：可用空间是同一份。
    for i in [1, 2] {
        m.edit_location(i, |l| (l.free, l.reserve) = (Some(12), 0));
    }
    let apart = preview_change_at(&m, &policies, &[], 0, &DRAIN);
    assert!(apart.stuck.is_empty(), "{apart:?}");
    let together = preview_change_at(&m, &policies, &[(lid(1), 1), (lid(2), 1)], 0, &DRAIN);
    assert_eq!(together.copy.bytes, 12);
    assert_eq!(together.stuck[0].amount.bytes, 12);
}

struct Fixed(Vec<LocationInfo>);

impl Locations for Fixed {
    fn locations(&self) -> Vec<LocationInfo> {
        self.0.clone()
    }
}

/// 元数据库在文件里的文件系统，三个存储位置：a、b 是 `tier=hdd`，c 是 `tier=ssd`。
fn world(dir: &std::path::Path, clock: &ManualClock) -> (Arc<Meta>, Arc<DataLayer>) {
    let infos = [("a", "hdd"), ("b", "hdd"), ("c", "ssd")];
    let infos = infos.iter().enumerate().map(|(i, (name, tier))| {
        let mut info = LocationInfo::new(lid(i), name).tag("tier", tier);
        info.free = Some(1 << 50);
        info
    });
    layer_of(dir, clock, infos.collect())
}

/// 元数据库在 `dir` 里的文件系统，已经有时接着用；存储位置是 `infos`。
fn layer_of(
    dir: &std::path::Path,
    clock: &ManualClock,
    infos: Vec<LocationInfo>,
) -> (Arc<Meta>, Arc<DataLayer>) {
    let path = dir.join("fs.db");
    let new = !path.exists();
    let meta = Arc::new(Meta::open(&path).unwrap());
    if new {
        meta.init_tile_size(1 << 20).unwrap();
        crate::naming::init_root(&meta, 0, 0, Timestamp(1)).unwrap();
        super::record_locations(&meta, infos.iter().map(|l| (l.id, l.name.as_str())));
    }
    let stores = infos.iter().map(|l| {
        let (store, _) = MemoryStore::standalone(None);
        (l.id, Arc::new(store) as Arc<dyn ObjectStore>)
    });
    let layer = DataLayer::new(
        meta.clone(),
        stores.collect(),
        Arc::new(clock.clone()),
        Options::default(),
    )
    .unwrap()
    .with_policy(Arc::new(TagPolicy::new(meta.clone())))
    .with_locations(Arc::new(Fixed(infos)));
    (meta, Arc::new(layer))
}

/// 没有命中绑定的文件要两份，在哪都行。
fn two_copies(meta: &Meta) {
    let create = ConfigChange::CreateRequirement {
        name: "两份".into(),
        clauses: vec![ReplicaRequirementClause::n_of(2, Selector::any())],
    };
    let id = policy_store::change(meta, &create).unwrap().1;
    let parts = PolicyParts {
        expected_placement: id,
        ..PolicyParts::default()
    };
    policy_store::change(meta, &ConfigChange::SetFsLevel(parts)).unwrap();
}

/// 起一个只点名 `at` 的副本要求，命中 `类型=<value>` 的文件用它。
fn bind(meta: &Meta, value: &str, at: LocationId) {
    let clause = ReplicaRequirementClause::n_of(1, Selector::named([at]));
    let create = ConfigChange::CreateRequirement {
        name: value.into(),
        clauses: vec![clause],
    };
    let id = policy_store::change(meta, &create).unwrap().1.unwrap();
    let add = ConfigChange::AddBinding {
        condition: vec![("类型".into(), value.into())],
        parts: PolicyParts {
            expected_placement: Some(id),
            ..PolicyParts::default()
        },
    };
    policy_store::change(meta, &add).unwrap();
}

#[test]
fn a_preview_names_files_and_settings_and_holds_nobody_up() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::new(Timestamp(1_000_000));
    let (meta, layer) = world(dir.path(), &clock);
    let fs = Fs::new(meta.clone(), layer.clone(), Arc::new(clock)).unwrap();
    bind(&meta, "照片", lid(2));
    let ctx = Ctx::root();
    let sub = fs.mkdir(&ctx, ROOT, "相册", 0o755, 0).unwrap().ino;
    for (dir, name, tag) in [(sub, "只在c.jpg", Some("照片")), (ROOT, "别处.txt", None)] {
        let ino = fs.create(&ctx, dir, name, 0o644, 0).unwrap().ino;
        if let Some(v) = tag {
            let by = TagOrigin::new(Entry::Cli);
            fs.set_tag(&ctx, ino, "类型", v, XattrFlag::Any, &by)
                .unwrap();
        }
        fs.write(&ctx, ino, 0, b"hello").unwrap();
        fs.flush(ino).unwrap();
        fs.data.wait_background_writes();
    }
    let run = |change: &LocationChange| {
        preview(&layer, "c", std::slice::from_ref(change), &mut |_, _| true)
            .unwrap()
            .unwrap()
    };
    let p = run(&LocationChange::Remove);
    assert_eq!((p.lost.objects, p.lost.files), (amount(1, 5), 1));
    assert_eq!(p.lost.paths, ["/相册/只在c.jpg"]);
    assert_eq!(p.named_by.len(), 1);
    assert!(p.stuck.is_empty(), "丢失的不再说成补不上：{:?}", p.stuck);
    let p = run(&DRAIN);
    assert_eq!(
        (p.stuck[0].why, p.stuck[0].amount),
        (Obstacle::Named, amount(1, 5))
    );
    assert!(p.stuck[0].named_by[0].contains("照片"), "{:?}", p.stuck);
    assert_eq!((p.files_below_policy, p.lost.files), (1, 0));
    assert!(preview(&layer, "没有", &[DRAIN], &mut |_, _| true).is_err());
    // 确认的比现在会丢的少：拒绝。
    let view = layer.location_view();
    let remove = |lost| {
        let shown = Losses {
            lost,
            unreadable: 0,
        };
        crate::locations::remove_up_to(&meta, "c", true, &view, Some(shown))
    };
    assert!(remove(0).unwrap_err().0.contains("重新预览"));
    // 预览的时候别的操作照常写元数据库；中途能停下。
    let mut calls = 0;
    let stopped = preview(&layer, "c", &[DRAIN], &mut |_, _| {
        meta.set_fs_name(&format!("第 {calls} 次")).unwrap();
        calls += 1;
        false
    });
    assert_eq!((stopped.unwrap(), calls), (None, 1));
    assert_eq!(remove(1).unwrap().lost, 1);
}

/// 量一百万份副本时预览和强制移除的开销：几个存储位置、可用空间差得很多或者几乎一样。
/// `cargo test --release -p filestore-core a_million -- --ignored --nocapture`。
#[test]
#[ignore = "量耗时用，要几分钟"]
fn a_million_replicas_are_previewed_in_seconds() {
    for (locations, equal) in [(3, false), (3, true), (8, true), (16, true)] {
        measure(locations, equal);
    }
}

/// 进程用过的内存最多到多少（只在 Linux 上有），并从现在的用量重新算起。
fn peak_memory() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    let peak = status.lines().find_map(|l| l.strip_prefix("VmHWM:"));
    peak.map_or("不知道".into(), |v| v.trim().into())
}

/// `n` 个存储位置，每个 object 两份：最后一个存储位置上一份，另一份轮流放在别的上；一半文件按标签
/// 只要最后一个上的一份。`equal`：各处的可用空间几乎一样，放下一个 object 先后就变。
fn measure(n: usize, equal: bool) {
    const OBJECTS: u32 = 500_000;
    const FILES: u32 = 100_000;
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let clock = ManualClock::new(Timestamp(1_000_000));
    let last = n - 1;
    let infos: Vec<LocationInfo> = (0..n)
        .map(|i| {
            let tier = if i == last { "ssd" } else { "hdd" };
            let mut info = LocationInfo::new(lid(i), &format!("l{i}")).tag("tier", tier);
            let apart = if equal { 0 } else { (i as u64) << 45 };
            info.free = Some((1 << 50) + apart);
            info
        })
        .collect();
    let (meta, _) = layer_of(dir.path(), &clock, infos.clone());
    bind(&meta, "照片", lid(last));
    two_copies(&meta);
    let id = |kind: u8, n: u32| {
        // 打散：object id 是随机的。
        let mut b = [kind; 16];
        b[..8].copy_from_slice(
            &(u64::from(n) + 1)
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .to_be_bytes(),
        );
        b[8..12].copy_from_slice(&n.to_be_bytes());
        b.to_vec()
    };
    meta.with(|c| {
        let tx = c.transaction()?;
        for f in 0..FILES {
            tx.prepare_cached(
                "INSERT INTO inode(ino, kind, mode, uid, gid, atime, mtime, ctime, nlink, blob_id)
                 VALUES(?1, 0, 0, 0, 0, 0, 0, 0, 1, ?2)",
            )?
            .execute(params![f + 100, id(1, f)])?;
            if f % 2 == 0 {
                tx.prepare_cached(
                    "INSERT INTO file_tag(ino, key, value, entry, at) VALUES(?1, '类型', '照片', 'x', 0)",
                )?
                .execute(params![f + 100])?;
            }
        }
        for o in 0..OBJECTS {
            let (object, blob) = (id(2, o), id(1, o % FILES));
            tx.prepare_cached(
                "INSERT INTO object VALUES(?1, ?2, ?2, 0, 'none', NULL, ?2)",
            )?
            .execute(params![object, 1000 + o % 977])?;
            tx.prepare_cached("INSERT INTO slice VALUES(?1, 0, 0, 1000, ?2, 0, ?3)")?
                .execute(params![blob, object, o])?;
            for l in [o as usize % last, last] {
                tx.prepare_cached("INSERT INTO replica(object_id, location_id) VALUES(?1, ?2)")?
                    .execute(params![object, lid(l).0.as_slice()])?;
            }
        }
        Ok(tx.commit()?)
    })
    .unwrap();
    drop(meta);
    let (meta, layer) = layer_of(dir.path(), &clock, infos);
    println!(
        "== {n} 个存储位置，可用空间{}",
        if equal {
            "几乎一样"
        } else {
            "差得很多"
        }
    );
    let slowest = Arc::new(std::sync::Mutex::new(Duration::ZERO));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = std::thread::spawn({
        let (meta, slowest, stop) = (meta.clone(), slowest.clone(), stop.clone());
        move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let at = Instant::now();
                meta.set_fs_name("x").unwrap();
                let mut s = slowest.lock().unwrap();
                *s = (*s).max(at.elapsed());
                drop(s);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let slowest = || std::mem::take(&mut *slowest.lock().unwrap());
    let name = format!("l{last}");
    let changes = [
        DRAIN,
        LocationChange::Remove,
        LocationChange::Enable,
        LocationChange::Tags(Tags::from([("tier".into(), "hdd".into())])),
    ];
    peak_memory();
    for change in changes {
        let at = Instant::now();
        let p = preview(&layer, &name, std::slice::from_ref(&change), &mut |_, _| {
            true
        })
        .unwrap()
        .unwrap();
        println!(
            "{change:?}：{:?}，内存最多 {}，复制 {:?}，期间写元数据库最慢 {:?}",
            at.elapsed(),
            peak_memory(),
            p.copy,
            slowest()
        );
        assert_eq!(p.checked, OBJECTS as usize);
    }
    let at = Instant::now();
    crate::locations::remove(&meta, &name, true).unwrap();
    println!("强制移除：{:?}，期间元数据库一直占着", at.elapsed());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();
}
