//! 改动存储位置之前的预览：空间、文件、按标签的策略、不挡着别的操作，和很多副本时的开销。
//! 和调和做的是不是一样由 `multi_location` 里的随机测试核对。

use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::params;

use super::multi_location::{Multi, copies, lid, preview_change_at};
use crate::clock::{ManualClock, Timestamp};
use crate::data::{DataLayer, Options};
use crate::location_preview::{
    Amount, Input, LocationChange, Obstacle, Policies, Progress, estimate_remembering, preview,
};
use crate::locations::LossDigest;
use crate::meta::Meta;
use crate::naming::{Ctx, Entry, Fs, ROOT, TagOrigin, TagPolicy, XattrFlag};
use crate::placement::{
    DesiredState, LocationInfo, Locations, ObservedState, Policy, ReplicaRequirementClause,
    Selector, Tags,
};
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
        meta.init(1 << 20, 0).unwrap();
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
        durable_requirement: id,
        ..PolicyParts::default()
    };
    policy_store::change(meta, &ConfigChange::SetDefaultPolicy(parts)).unwrap();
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
            durable_requirement: Some(id),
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
        preview(&layer, "c", std::slice::from_ref(change), &mut |_| true)
            .unwrap()
            .unwrap()
    };
    let p = run(&LocationChange::Remove);
    assert_eq!((p.lost.objects, p.lost.files), (amount(1, 5), 1));
    assert_eq!(p.lost.paths, ["/相册/只在c.jpg"]);
    assert_eq!(p.named_by.len(), 1);
    assert!(p.stuck.is_empty(), "丢失的不再说成补不上：{:?}", p.stuck);
    // 这一份被隔离之后：没有好的副本可丢了，但它是剩下的唯一一份，照样说出来。
    let isolate = |at: Option<i64>| {
        let sql = "UPDATE replica SET quarantined_at=?1, quarantine_reason='corrupt'
                   WHERE location_id=?2";
        meta.with(|c| Ok(c.execute(sql, params![at, lid(2).0])?))
            .unwrap();
    };
    isolate(Some(1));
    let p = run(&LocationChange::Remove);
    assert!(p.lost.is_none());
    assert_eq!(
        (p.quarantined.objects, p.quarantined.files),
        (amount(1, 5), 1)
    );
    assert_eq!(p.quarantined.paths, ["/相册/只在c.jpg"]);
    let lines = p.lines(&[LocationChange::Remove]);
    assert!(lines[0].contains("不能再从这里恢复"), "{lines:?}");
    isolate(None);
    let p = run(&DRAIN);
    assert_eq!(
        (p.stuck[0].why, p.stuck[0].amount),
        (Obstacle::Named, amount(1, 5))
    );
    assert!(p.stuck[0].named_by[0].contains("照片"), "{:?}", p.stuck);
    assert_eq!((p.files_below_policy, p.lost.files), (1, 0));
    assert!(preview(&layer, "没有", &[DRAIN], &mut |_| true).is_err());
    // 确认的不是现在会丢的这些：拒绝。
    let view = layer.location_view();
    let remove = |shown| {
        crate::locations::remove_confirmed(&meta, "c", true, &view, Some(shown))
            .map_err(|e| e.to_string())
    };
    assert!(
        remove(LossDigest::default())
            .unwrap_err()
            .contains("重新预览")
    );
    let shown = run(&LocationChange::Remove).loss_digest;
    // 预览的时候别的操作照常写元数据库；中途能停下。
    let mut calls = 0;
    let stopped = preview(&layer, "c", &[DRAIN], &mut |at| {
        if at == Progress::Queued {
            return true;
        }
        meta.set_fs_name(&format!("第 {calls} 次")).unwrap();
        calls += 1;
        false
    });
    assert_eq!((stopped.unwrap(), calls), (None, 1));
    assert_eq!(remove(shown).unwrap().lost, 1);
}

/// 一次只算一个：后来的排队，排队时也能取消；前一个停下之后接着轮到。
#[test]
fn previews_take_turns() {
    let dir = tempfile::tempdir().unwrap();
    let clock = ManualClock::new(Timestamp(1_000_000));
    let (_, layer) = world(dir.path(), &clock);
    let run = |progress: &mut dyn FnMut(Progress) -> bool| {
        preview(&layer, "c", &[DRAIN], progress).unwrap()
    };
    let mut queued = 0;
    let first = run(&mut |at| {
        // 第一个还没有算完。别的测试也可能在排队，所以只看它自己算着的时候。
        if at != Progress::Queued {
            let mut turn = Vec::new();
            let second = std::thread::scope(|s| {
                let second = s.spawn(|| {
                    run(&mut |at| {
                        turn.push(at);
                        turn.len() < 2
                    })
                });
                second.join().unwrap()
            });
            assert_eq!((second, turn), (None, vec![Progress::Queued; 2]));
            queued += 1;
        }
        queued == 0
    });
    assert_eq!((first, queued), (None, 1));
    assert!(run(&mut |_| true).is_some());
}

/// 存储位置（`disk` 的取值、可用空间、状态、保留不保留空间）、两个策略、各 object（大小、用不用第二个
/// 策略、各处的副本是哪一种）、改动、用不用备用存储位置。
type Case = (
    Vec<(u8, u64, u8, bool)>,
    [Policy; 2],
    Vec<(u64, bool, Vec<u8>)>,
    LocationChange,
    bool,
);

/// 记住相同的 object 的预测（只看它放得了的存储位置）和每个都重新预测，结果一样：可用空间差不多、
/// 放着放着先后就变、有的会放满，有的离线、只读、排空中，条目有分散条件，保底份数按标签数。
#[test]
fn remembering_equal_objects_changes_nothing() {
    use proptest::prelude::*;
    use proptest::test_runner::{Config, TestRunner};

    let clause = |count: u8, disk: u8, spread: bool| {
        let selector = match disk {
            0 | 1 => Selector::any(),
            2 => Selector::tag("disk", "a"),
            _ => Selector::named([lid(0), lid(3)]),
        };
        let c = match count {
            0 => ReplicaRequirementClause::all_of(selector),
            n => ReplicaRequirementClause::n_of(n as usize, selector),
        };
        if spread { c.spread_over("disk") } else { c }
    };
    let clause = (0u8..3, 0u8..4, any::<bool>()).prop_map(move |(n, d, s)| clause(n, d, s));
    let policy = (
        prop::collection::vec(clause, 1..3),
        1usize..3,
        any::<bool>(),
    )
        .prop_map(|(clauses, least, by_disk)| {
            let mut p = Policy::new(clauses);
            p.min_copies.copies = least;
            p.min_copies.count_by = by_disk.then(|| "disk".into());
            p
        });
    // 可用空间有的不多，几个 object 就放满；有的够放全部。
    let free = prop_oneof![10u64..40, 40u64..120];
    let location = (0u8..4, free, 0u8..12, any::<bool>());
    // 每个 object：大小、哪个策略、各存储位置上有没有副本（和是哪一种）。副本分布只有几种，这样才有
    // 很多 object 相同；被隔离的多一些。
    let kind = prop_oneof![4 => 0u8..12, 1 => Just(5u8)];
    let spots = prop::collection::vec(prop::collection::vec(kind, 7), 1..5);
    let objects = prop::collection::vec(
        (1u64..9, any::<bool>(), any::<prop::sample::Index>()),
        1..60,
    );
    let objects = (spots, objects).prop_map(|(spots, objects)| {
        let of = |(size, second, i): (u64, bool, prop::sample::Index)| {
            (size, second, i.get(&spots).clone())
        };
        objects.into_iter().map(of).collect::<Vec<_>>()
    });
    let change = prop_oneof![
        Just(LocationChange::Drain { fallback: true }),
        Just(LocationChange::Drain { fallback: false }),
        Just(LocationChange::Enable),
        Just(LocationChange::Remove),
        Just(LocationChange::Tags(Tags::from([(
            "disk".into(),
            "a".into()
        )]))),
    ];
    let case = (
        prop::collection::vec(location, 2..8),
        [policy.clone(), policy],
        objects,
        change,
        any::<bool>(),
    );
    let run = |(locations, policies, objects, change, spare): Case| {
        let view: Vec<LocationInfo> = locations
            .iter()
            .enumerate()
            .map(|(i, (disk, free, state, reserve))| {
                let mut l = LocationInfo::new(lid(i), &format!("l{i}"));
                if *disk < 3 {
                    l = l.tag("disk", ["a", "b", "c"][*disk as usize]);
                }
                l.free = Some(*free);
                l.reserve = if *reserve { 20 } else { 0 };
                match state {
                    0 => l.observed = ObservedState::Offline,
                    1 => l.desired = DesiredState::ReadOnly,
                    2 => l.desired = DesiredState::Drained,
                    3 => l.desired = DesiredState::Pending,
                    _ => {}
                }
                l
            })
            .collect();
        let meta = Meta::open_memory().unwrap();
        let mut of = Policies::new(policies[0].clone());
        meta.with(|c| {
            for (n, (size, second, copies)) in objects.iter().enumerate() {
                let (object, blob) = ([n as u8 + 1; 16], [n as u8 + 1; 16]);
                if *second {
                    of.set(crate::data::BlobId(blob), policies[1].clone());
                }
                c.execute(
                    "INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes) VALUES(?1, ?2, ?2, zeroblob(32), 'none', ?2)",
                    params![object, *size as i64],
                )?;
                c.execute(
                    "INSERT INTO slice VALUES(?1, 0, 0, 1, ?2, 0, 1)",
                    params![blob, object],
                )?;
                for (i, kind) in copies.iter().enumerate().take(view.len()) {
                    // 持久、缓存、备用、被隔离、暂缓修复；别的没有副本。
                    let (expire, fallback, quarantined) = match kind {
                        0..=2 | 6 => (None, false, None),
                        3 => (Some(1), false, None),
                        4 => (Some(1), true, None),
                        5 => (None, false, Some(1)),
                        _ => continue,
                    };
                    c.execute(
                        "INSERT INTO replica(object_id, location_id, expire_at, fallback,
                                             quarantined_at)
                         VALUES(?1, ?2, ?3, ?4, ?5)",
                        params![object, lid(i).0, expire, fallback, quarantined],
                    )?;
                    if *kind == 6 {
                        c.execute(
                            "INSERT INTO repair_held VALUES(?1, ?2, 'corrupt', 0)",
                            params![object, lid(i).0],
                        )?;
                    }
                }
            }
            Ok(())
        })
        .unwrap();
        let selector = Selector::tag("disk", "b");
        let input = Input {
            before: &view,
            shared: &[(lid(0), 7), (lid(1), 7)],
            fallback: spare.then_some(&selector),
            policies: &of,
            loc: lid(1),
            changes: std::slice::from_ref(&change),
            now: 0,
        };
        let [all, some, none] = [usize::MAX, 3, 0].map(|remember| {
            meta.with(|c| estimate_remembering(c, &input, remember, &mut |_, _| true))
                .unwrap()
        });
        prop_assert_eq!(&all, &none);
        prop_assert_eq!(&some, &none);
        Ok(())
    };
    // 随机试出来过的几种。能放的不止一个、但因为别处只读只放得了一份；以后才移除的副本要看离线的
    // 存储位置放不放得下。
    let two = Policy::new(vec![
        ReplicaRequirementClause::n_of(1, Selector::any()),
        ReplicaRequirementClause::all_of(Selector::named([lid(0), lid(3)])),
    ]);
    let all = Policy::new(vec![ReplicaRequirementClause::all_of(Selector::any())]);
    let one = |at: [u8; 3]| [&at[..], &[7; 4][..]].concat();
    let objects = [
        (1, [0, 0, 0]),
        (5, [7, 7, 3]),
        (8, [0, 7, 3]),
        (7, [7, 7, 3]),
        (1, [0, 3, 7]),
        (1, [0, 7, 7]),
    ];
    run((
        vec![(0, 40, 1, false), (0, 105, 4, false), (2, 96, 4, false)],
        [two.clone(), two.clone()],
        objects.map(|(size, at)| (size, false, one(at))).to_vec(),
        LocationChange::Drain { fallback: true },
        false,
    ))
    .unwrap();
    let objects = [
        (2, [0, 7, 0]),
        (7, [7, 7, 0]),
        (5, [0, 7, 0]),
        (7, [7, 7, 0]),
    ];
    run((
        vec![(0, 40, 0, true), (0, 40, 4, false), (0, 40, 2, false)],
        [all.clone(), all.clone()],
        objects.map(|(size, at)| (size, false, one(at))).to_vec(),
        LocationChange::Remove,
        false,
    ))
    .unwrap();
    // 缺的那份只有一处可放、也放得下：放到第 7 个时先后变了，多余的那份换了一处。
    let mut by_disk = two.clone();
    by_disk.min_copies.copies = 2;
    by_disk.min_copies.count_by = Some("disk".into());
    run((
        vec![
            (1, 31, 4, false),
            (2, 10, 2, false),
            (1, 10, 4, false),
            (2, 10, 4, false),
        ],
        [by_disk, all.clone()],
        [3, 1, 5, 8, 3, 2, 1]
            .map(|size| (size, false, vec![7, 0, 0, 3, 0, 0, 0]))
            .to_vec(),
        LocationChange::Enable,
        false,
    ))
    .unwrap();
    // 放不下的原因里，不说那里有它被隔离的副本的：有空间也不放。
    let two_any = Policy::new(vec![ReplicaRequirementClause::n_of(2, Selector::any())]);
    let l = |disk, free| (disk, free, 4, false);
    run((
        vec![l(0, 29), l(0, 19), l(0, 10), l(1, 17), (1, 10, 4, true)],
        [two_any.clone(), two_any.clone()],
        [(1, one([0, 6, 0])), (8, one([0, 6, 0]))]
            .map(|(size, mut at)| {
                (at[3], at[4]) = (5, 3);
                (size, false, at)
            })
            .to_vec(),
        LocationChange::Remove,
        false,
    ))
    .unwrap();
    // 不缺副本的，留下哪几份也随别处放不放得下而变。
    let mut any = Policy::new(vec![ReplicaRequirementClause::n_of(1, Selector::any())]);
    any.min_copies.count_by = Some("disk".into());
    let all = Policy::new(vec![ReplicaRequirementClause::all_of(Selector::any())]);
    let states = [(0, 0), (2, 1), (0, 0), (0, 4), (1, 4), (0, 1), (2, 0)];
    run((
        states
            .map(|(disk, state)| (disk, 10, state, false))
            .to_vec(),
        [all, any],
        [(1, true), (6, false), (5, true)]
            .map(|(size, second)| (size, second, vec![5, 7, 0, 0, 0, 0, 0]))
            .to_vec(),
        LocationChange::Enable,
        false,
    ))
    .unwrap();
    let mut runner = TestRunner::new(Config {
        failure_persistence: None,
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(256),
        ..Config::default()
    });
    runner.run(&case, run).unwrap();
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

/// 这个线程用了多少处理器时间（只在 Linux 上有）：机器忙的时候比过去了多久准。
fn cpu_time() -> Duration {
    let stat = std::fs::read_to_string("/proc/thread-self/schedstat").unwrap_or_default();
    let ns = stat.split(' ').next().and_then(|n| n.parse().ok());
    Duration::from_nanos(ns.unwrap_or(0))
}

/// 量很多缓存副本长期在等一个离线的存储位置时，每一轮淘汰要多久。
/// `cargo test --release -p filestore-core rounds_of_eviction -- --ignored --nocapture`。
#[test]
#[ignore = "量耗时用，要一两分钟"]
fn rounds_of_eviction_with_a_long_backlog_are_cheap() {
    for objects in [100_000u32, 1_000_000] {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let clock = ManualClock::new(Timestamp(1_000_000));
        let mut infos: Vec<LocationInfo> = (0..2)
            .map(|i| LocationInfo::new(lid(i), &format!("l{i}")))
            .collect();
        infos[1].observed = crate::placement::ObservedState::Offline;
        let (meta, layer) = layer_of(dir.path(), &clock, infos);
        let id = |kind: u8, n: u32| {
            let mut b = [kind; 16];
            let spread = (u64::from(n) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            b[..8].copy_from_slice(&spread.to_be_bytes());
            b.to_vec()
        };
        // 每个文件一个 object，缓存副本到期了，持久副本离线、没有核对过。
        let fill = |from: u32, to: u32| {
            meta.with(|c| {
                let tx = c.transaction()?;
                for n in from..to {
                    let (object, blob) = (id(2, n), id(1, n));
                    tx.prepare_cached(
                        "INSERT INTO inode(ino, kind, mode, uid, gid, atime, mtime, ctime, nlink, blob_id)
                         VALUES(?1, 0, 0, 0, 0, 0, 0, 0, 1, ?2)",
                    )?
                    .execute(params![n + 100, blob])?;
                    tx.prepare_cached("INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes) VALUES(?1, 1000, 1000, zeroblob(32), 'none', 1000)")?
                        .execute(params![object])?;
                    tx.prepare_cached("INSERT INTO slice VALUES(?1, 0, 0, 1000, ?2, 0, ?3)")?
                        .execute(params![blob, object, n])?;
                    let mut st = tx.prepare_cached(
                        "INSERT INTO replica(object_id, location_id, expire_at) VALUES(?1, ?2, ?3)",
                    )?;
                    st.execute(params![object, lid(0).0.as_slice(), 5])?;
                    st.execute(params![object, lid(1).0.as_slice(), None::<i64>])?;
                }
                Ok(tx.commit()?)
            })
            .unwrap();
        };
        fill(0, objects);
        let round = |what: &str, want: u32| {
            peak_memory();
            let (at, busy) = (Instant::now(), cpu_time());
            let r = layer.evict_with(&mut |_, _| true).unwrap();
            assert_eq!(r.waiting, want as usize);
            println!(
                "{want} 份在等，{what}：{:?}，其中处理器时间 {:?}，内存最多 {}",
                at.elapsed(),
                cpu_time().saturating_sub(busy),
                peak_memory()
            );
        };
        round("第一轮", objects);
        round("第二轮", objects);
        fill(objects, objects + 1000);
        round("又多了 1000 份", objects + 1000);
        round("再一轮", objects + 1000);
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
                "INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes) VALUES(?1, ?2, ?2, zeroblob(32), 'none', ?2)",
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
    let away = {
        let mut away = infos.clone();
        away[last].observed = crate::placement::ObservedState::Offline;
        away
    };
    let (_, offline) = layer_of(dir.path(), &clock, away);
    let (meta, layer) = layer_of(dir.path(), &clock, infos);
    println!(
        "== {n} 个存储位置，可用空间{}",
        if equal {
            "几乎一样"
        } else {
            "差得很多"
        }
    );
    // 最后一个存储位置离线：一半文件在别处的副本多余，要等它上线确认；都在线时没有在等的。
    let at = Instant::now();
    let waits = offline.waits().unwrap();
    println!(
        "等待确认：{} 份在等，{:?}，内存最多 {}",
        waits.at[&lid(last)].surplus.0,
        at.elapsed(),
        peak_memory()
    );
    let at = Instant::now();
    assert_eq!(layer.waits().unwrap(), Default::default());
    println!("都在线时：{:?}", at.elapsed());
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
        let p = preview(&layer, &name, std::slice::from_ref(&change), &mut |_| true)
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
