//! 按文件标签求策略，从命名层一直到副本：打标签、改绑定和文件系统级设置之后，调和把副本挪到
//! 该去的存储位置。

use std::collections::BTreeSet;
use std::sync::Arc;

use rusqlite::params;

use crate::clock::{ManualClock, Timestamp};
use crate::data::{BlobId, DataLayer, Options};
use crate::meta::Meta;
use crate::naming::{Ctx, Entry, Fs, ROOT, TagOrigin, TagPolicy, XattrFlag};
use crate::placement::{LocationInfo, Locations, ReplicaRequirementClause, Selector};
use crate::policy_preview::preview_change;
use crate::policy_store::{self, ConfigChange, PolicyParts};
use crate::storage::memory::MemoryStore;
use crate::storage::{LocationId, ObjectStore};

struct Fixed(Vec<LocationInfo>);

impl Locations for Fixed {
    fn locations(&self) -> Vec<LocationInfo> {
        self.0.clone()
    }
}

/// 两个 `tier=hdd`、一个 `tier=ssd` 的存储位置。
fn world() -> (Arc<Meta>, Fs) {
    let (meta, fs, _) = world_with_locations();
    (meta, fs)
}

fn world_with_locations() -> (Arc<Meta>, Fs, Vec<LocationInfo>) {
    let meta = Arc::new(Meta::open_memory().unwrap());
    meta.init_tile_size(16).unwrap();
    let clock = ManualClock::new(Timestamp(1_000_000));
    let mut stores: Vec<(LocationId, Arc<dyn ObjectStore>)> = Vec::new();
    let mut infos = Vec::new();
    for (i, tier) in ["hdd", "hdd", "ssd"].into_iter().enumerate() {
        let id = LocationId([i as u8 + 1; 16]);
        let (store, _) = MemoryStore::standalone(None);
        stores.push((id, Arc::new(store)));
        let mut info = LocationInfo::new(id, &format!("loc{i}")).tag("tier", tier);
        info.free = Some(1 << 30);
        infos.push(info);
    }
    let options = Options {
        max_object_size: 6,
        ..Options::default()
    };
    let data = DataLayer::new(meta.clone(), stores, Arc::new(clock.clone()), options)
        .unwrap()
        .with_policy(Arc::new(TagPolicy::new(meta.clone())))
        .with_locations(Arc::new(Fixed(infos.clone())));
    let fs = Fs::new(meta.clone(), Arc::new(data), Arc::new(clock)).unwrap();
    (meta, fs, infos)
}

/// 一个 blob 的持久副本所在的层（`hdd`、`ssd`）。
fn tiers(meta: &Meta, blob: BlobId) -> BTreeSet<String> {
    meta.with(|c| {
        let mut st = c.prepare(
            "SELECT DISTINCT r.location_id FROM replica r JOIN slice s ON s.object_id=r.object_id
             WHERE s.blob_id=?1 AND r.expire_at IS NULL AND r.quarantined_at IS NULL",
        )?;
        let rows = st.query_map(params![blob.0.to_vec()], |r| r.get::<_, Vec<u8>>(0))?;
        let mut out = BTreeSet::new();
        for row in rows {
            out.insert(if row?[0] == 3 { "ssd" } else { "hdd" }.to_string());
        }
        Ok(out)
    })
    .unwrap()
}

fn set(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn one_on(meta: &Meta, name: &str, tier: &str) -> i64 {
    let (_, id) = policy_store::change(
        meta,
        &ConfigChange::CreateRequirement {
            name: name.into(),
            clauses: vec![ReplicaRequirementClause::n_of(
                1,
                Selector::tag("tier", tier),
            )],
        },
    )
    .unwrap();
    id.unwrap()
}

fn placement(id: i64) -> PolicyParts {
    PolicyParts {
        expected_placement: Some(id),
        ..PolicyParts::default()
    }
}

/// 只重新规划请求了的 blob。
fn replan(fs: &Fs) {
    fs.data
        .reconcile_invalidated_with(&mut |_, _| true)
        .unwrap();
}

#[test]
fn a_file_is_placed_by_its_tags_and_follows_changes_to_tags_and_settings() {
    let (meta, fs) = world();
    let root = Ctx::root();
    let hdd = one_on(&meta, "机械盘一份", "hdd");
    let ssd = one_on(&meta, "固态盘一份", "ssd");
    policy_store::change(&meta, &ConfigChange::SetFsLevel(placement(hdd))).unwrap();
    policy_store::change(
        &meta,
        &ConfigChange::AddBinding {
            condition: vec![("类型".into(), "热".into())],
            parts: placement(ssd),
        },
    )
    .unwrap();
    let file = |name: &str| {
        let ino = fs.create(&root, ROOT, name, 0o644, 0).unwrap().ino;
        fs.write(&root, ino, 0, b"0123456789abcdef").unwrap();
        fs.flush(ino).unwrap();
        fs.data.wait_background_writes();
        (ino, fs.blob_of(ino).unwrap().unwrap())
    };
    let (_, plain) = file("plain");
    let (hot, hot_blob) = file("hot");
    // 硬链接是同一个 inode：从哪条路径打标签都一样。
    fs.link(&root, hot, ROOT, "hot2").unwrap();
    // 没有 inode 的 blob 用文件系统级设置。
    let orphan = fs.data.create().unwrap();
    fs.data.write_at(orphan, 0, b"xyz").unwrap();
    fs.data.flush(orphan).unwrap();
    fs.data.wait_background_writes();
    for b in [plain, hot_blob, orphan] {
        assert_eq!(tiers(&meta, b), set(&["hdd"]));
    }

    let cli = TagOrigin::new(Entry::Cli);
    fs.set_tag(&root, hot, "类型", "热", XattrFlag::Any, &cli)
        .unwrap();
    replan(&fs);
    assert_eq!(tiers(&meta, hot_blob), set(&["ssd"]));
    assert_eq!(tiers(&meta, plain), set(&["hdd"]), "只动标签变了的文件");

    // 条件不再符合：回到文件系统级设置。
    fs.set_tag(&root, hot, "类型", "冷", XattrFlag::Any, &cli)
        .unwrap();
    replan(&fs);
    assert_eq!(tiers(&meta, hot_blob), set(&["hdd"]));

    // 设置改了（版本号变了，内存里的一套重读），全量调和让所有文件按新的设置放。
    fs.data.persist_invalidated().unwrap();
    policy_store::change(&meta, &ConfigChange::SetFsLevel(placement(ssd))).unwrap();
    assert!(fs.data.full_reconcile_requested());
    fs.data.reconcile().unwrap();
    for b in [plain, hot_blob, orphan] {
        assert_eq!(tiers(&meta, b), set(&["ssd"]));
    }
    assert!(!fs.data.full_reconcile_requested());

    // 有标签、但没有命中任何绑定的文件和没有标签的一样。
    let binding = policy_store::config(&meta).unwrap().bindings[0].id;
    policy_store::change(
        &meta,
        &ConfigChange::UpdateBinding {
            id: binding,
            condition: vec![("类型".into(), "冷".into())],
            parts: placement(hdd),
        },
    )
    .unwrap();
    fs.data.reconcile().unwrap();
    assert_eq!(tiers(&meta, hot_blob), set(&["hdd"]));
    assert_eq!(tiers(&meta, plain), set(&["ssd"]));
    assert_eq!(tiers(&meta, orphan), set(&["ssd"]));
}

#[test]
fn a_preview_tells_what_reconcile_then_does() {
    let (meta, fs, locations) = world_with_locations();
    let root = Ctx::root();
    let hdd = one_on(&meta, "机械盘一份", "hdd");
    let ssd = one_on(&meta, "固态盘一份", "ssd");
    policy_store::change(&meta, &ConfigChange::SetFsLevel(placement(hdd))).unwrap();
    let cli = TagOrigin::new(Entry::Cli);
    let mut blobs = Vec::new();
    for (name, tag) in [("a", Some("热")), ("b", Some("热")), ("c", None)] {
        let ino = fs.create(&root, ROOT, name, 0o644, 0).unwrap().ino;
        fs.write(&root, ino, 0, b"0123456789").unwrap();
        fs.flush(ino).unwrap();
        if let Some(v) = tag {
            fs.set_tag(&root, ino, "类型", v, XattrFlag::Any, &cli)
                .unwrap();
        }
        blobs.push(fs.blob_of(ino).unwrap().unwrap());
    }
    // 没有数据的文件策略也会变，只是不用复制。
    let empty = fs.create(&root, ROOT, "empty", 0o644, 0).unwrap().ino;
    fs.set_tag(&root, empty, "类型", "热", XattrFlag::Any, &cli)
        .unwrap();
    fs.data.wait_background_writes();
    replan(&fs);
    let add = ConfigChange::AddBinding {
        condition: vec![("类型".into(), "热".into())],
        parts: placement(ssd),
    };
    let p = preview_change(&meta, &locations, None, &add).unwrap();
    assert_eq!(p.files, 3);
    assert!(p.copy_bytes > 0);
    assert_eq!(p.copy_bytes, p.reclaim_bytes);
    assert!(
        p.routes
            .iter()
            .all(|r| r.to == "loc2" && r.from.as_deref() != Some("loc2"))
    );
    assert!(p.reclaim_from.iter().all(|(l, _)| l != "loc2"));
    assert!(p.short.is_empty() && p.fewer.is_none() && p.conflicts.is_empty());
    // 照着做：预览里要复制的数据正是调和之后多出来的。
    let stored = |tier: &str| -> u64 {
        meta.with(|c| {
            Ok(c.query_row(
                "SELECT COALESCE(SUM(o.stored_size), 0) FROM replica r
                 JOIN object o ON o.object_id=r.object_id
                 WHERE r.location_id=?1 AND r.expire_at IS NULL",
                params![vec![if tier == "ssd" { 3u8 } else { 1u8 }; 16]],
                |r| r.get::<_, i64>(0),
            )? as u64)
        })
        .unwrap()
    };
    assert_eq!(stored("ssd"), 0);
    policy_store::change(&meta, &add).unwrap();
    fs.data.reconcile().unwrap();
    assert_eq!(stored("ssd"), p.copy_bytes);
    assert_eq!(tiers(&meta, blobs[2]), set(&["hdd"]));

    // 删掉这条绑定：同样的文件回到机械盘。
    let id = policy_store::config(&meta).unwrap().bindings[0].id;
    let p = preview_change(&meta, &locations, None, &ConfigChange::DeleteBinding(id)).unwrap();
    assert_eq!((p.files, p.reclaim_bytes), (3, stored("ssd")));
    // 被引用的副本要求不能删，预览和保存一样报错。
    assert!(
        preview_change(
            &meta,
            &locations,
            None,
            &ConfigChange::DeleteRequirement(ssd)
        )
        .is_err()
    );
    // 改名不改条目：没有文件的策略变。
    let rename = ConfigChange::UpdateRequirement {
        id: ssd,
        name: "快".into(),
        clauses: vec![ReplicaRequirementClause::n_of(
            1,
            Selector::tag("tier", "ssd"),
        )],
    };
    assert_eq!(
        preview_change(&meta, &locations, None, &rename)
            .unwrap()
            .files,
        0
    );
    // 两份都要放在固态盘上：凑不出来，列为矛盾；持久副本不会变少。
    let two = ConfigChange::UpdateRequirement {
        id: ssd,
        name: "固态盘一份".into(),
        clauses: vec![ReplicaRequirementClause::n_of(
            2,
            Selector::tag("tier", "ssd"),
        )],
    };
    let p = preview_change(&meta, &locations, None, &two).unwrap();
    assert_eq!((p.files, p.copy_bytes), (3, 0));
    assert_eq!(
        p.conflicts,
        ["预期位置的条目“2 份，放在 tier=ssd”按现在的存储位置凑不满：要 2 份，只凑得出 1 份"],
        "{:?}",
        p.lines()
    );
}

#[test]
fn a_preview_of_named_locations_tells_what_reconcile_then_does() {
    let (meta, fs, locations) = world_with_locations();
    let root = Ctx::root();
    for l in &locations {
        meta.with(|c| {
            Ok(c.execute(
                "INSERT INTO location(location_id, name, driver, config, created_at)
                 VALUES(?1, ?2, 'memory', '', 0)",
                params![l.id.0.as_slice(), l.name],
            )?)
        })
        .unwrap();
    }
    let hdd = one_on(&meta, "一份", "hdd");
    policy_store::change(&meta, &ConfigChange::SetFsLevel(placement(hdd))).unwrap();
    let ino = fs.create(&root, ROOT, "f", 0o644, 0).unwrap().ino;
    fs.write(&root, ino, 0, b"0123456789").unwrap();
    fs.flush(ino).unwrap();
    fs.data.wait_background_writes();
    let blob = fs.blob_of(ino).unwrap().unwrap();
    assert_eq!(tiers(&meta, blob), set(&["hdd"]));
    let to_ssd = ConfigChange::UpdateRequirement {
        id: hdd,
        name: "一份".into(),
        clauses: vec![ReplicaRequirementClause::n_of(
            1,
            Selector::named([locations[2].id]),
        )],
    };
    // 点名的离线：现在不会往那里复制，说清楚；不是配置的矛盾。
    let mut down = locations.clone();
    down[2].observed = crate::placement::ObservedState::Offline;
    let p = preview_change(&meta, &down, None, &to_ssd).unwrap();
    assert_eq!((p.files, p.copy_bytes, p.reclaim_bytes), (1, 0, 0));
    assert_eq!(p.conflicts.len(), 1, "{:?}", p.conflicts);
    assert!(p.conflicts[0].contains("点名的存储位置 loc2 现在离线"));
    // 在线：预览说复制到 loc2，调和照做。
    let p = preview_change(&meta, &locations, None, &to_ssd).unwrap();
    assert_eq!((p.copy_bytes, p.reclaim_bytes), (10, 10));
    assert!(p.routes.iter().all(|r| r.to == "loc2") && p.conflicts.is_empty());
    policy_store::change(&meta, &to_ssd).unwrap();
    fs.data.reconcile().unwrap();
    assert_eq!(tiers(&meta, blob), set(&["ssd"]));

    // 改标签让文件用上点名的副本要求：同样要说点名的现在不能写。
    let named = |name: &str, id| {
        let clause = ReplicaRequirementClause::n_of(1, Selector::named([id]));
        let create = ConfigChange::CreateRequirement {
            name: name.into(),
            clauses: vec![clause],
        };
        policy_store::change(&meta, &create).unwrap().1.unwrap()
    };
    let (cold, unused) = (
        named("冷", locations[0].id),
        named("没用到", locations[1].id),
    );
    let bind = ConfigChange::AddBinding {
        condition: vec![("类型".into(), "冷".into())],
        parts: placement(cold),
    };
    policy_store::change(&meta, &bind).unwrap();
    assert!(unused > 0);
    let mut down = locations.clone();
    for l in &mut down[..2] {
        l.desired = crate::placement::DesiredState::ReadOnly;
    }
    let tags = |v: &str| std::iter::once(("类型".to_string(), v.to_string())).collect();
    let p = crate::policy_preview::preview_tag_changes(
        &meta,
        &down,
        None,
        &policy_store::config(&meta).unwrap(),
        &[(Some(blob), tags("热"), tags("冷"))],
    )
    .unwrap();
    assert_eq!((p.files, p.copy_bytes), (1, 0));
    assert_eq!(p.conflicts.len(), 1, "{:?}", p.conflicts);
    assert!(p.conflicts[0].contains("点名的存储位置 loc0 现在只读"));
}

#[test]
fn a_blob_invalidated_again_during_a_full_reconcile_stays_waiting() {
    let (_meta, fs) = world();
    let blob = |data: &[u8]| {
        let b = fs.data.create().unwrap();
        fs.data.write_at(b, 0, data).unwrap();
        fs.data.flush(b).unwrap();
        b
    };
    let (a, b) = (blob(b"abc"), blob(b"xyz"));
    fs.data.wait_background_writes();
    fs.data.invalidate(&[a]);
    // 调和到一半时 a 的标签又改了：它的新策略可能是在它被调和之后才有的。
    let mut again = false;
    fs.data
        .reconcile_with(&mut |done, total| {
            if done + 1 == total && !again {
                fs.data.invalidate(&[a]);
                again = true;
            }
            true
        })
        .unwrap();
    assert!(again);
    assert!(fs.data.has_invalidated(), "又请求了一次的要留着");
    // 开始之前请求、这期间没再请求的去掉。
    fs.data.invalidate(&[b]);
    fs.data.reconcile().unwrap();
    assert!(!fs.data.has_invalidated());
}

#[test]
fn applying_new_file_rules_replans_the_files_as_its_preview_said() {
    use crate::naming::{RuleLine, Selection};
    let (meta, fs, locations) = world_with_locations();
    let root = Ctx::root();
    let hdd = one_on(&meta, "机械盘一份", "hdd");
    let ssd = one_on(&meta, "固态盘一份", "ssd");
    policy_store::change(&meta, &ConfigChange::SetFsLevel(placement(hdd))).unwrap();
    policy_store::change(
        &meta,
        &ConfigChange::AddBinding {
            condition: vec![("类型".into(), "热".into())],
            parts: placement(ssd),
        },
    )
    .unwrap();
    let dir = fs.mkdir(&root, ROOT, "热", 0o755, 0).unwrap().ino;
    let mut blobs = Vec::new();
    for name in ["a", "b"] {
        let ino = fs.create(&root, dir, name, 0o644, 0).unwrap().ino;
        fs.write(&root, ino, 0, b"0123456789").unwrap();
        fs.flush(ino).unwrap();
        blobs.push(fs.blob_of(ino).unwrap().unwrap());
    }
    fs.data.wait_background_writes();
    for b in &blobs {
        assert_eq!(tiers(&meta, *b), set(&["hdd"]));
    }
    fs.set_new_file_rule(
        dir,
        &[RuleLine {
            extensions: vec![],
            tags: vec![("类型".into(), "热".into())],
        }],
    )
    .unwrap();
    let plan = fs.plan_apply_rules(dir).unwrap();
    let sel = Selection::default();
    let config = policy_store::config(&meta).unwrap();
    let p = crate::policy_preview::preview_tag_changes(
        &meta,
        &locations,
        None,
        &config,
        &plan.tag_changes(&sel),
    )
    .unwrap();
    assert_eq!(p.files, 2);
    assert!(p.copy_bytes > 0);
    assert_eq!(p.copy_bytes, p.reclaim_bytes);
    assert!(p.routes.iter().all(|r| r.to == "loc2"));
    // 什么都不选：没有文件换策略。
    let none = Selection {
        groups: vec![(crate::naming::ApplyGroup::Add, false)],
        ..Selection::default()
    };
    let p0 = crate::policy_preview::preview_tag_changes(
        &meta,
        &locations,
        None,
        &config,
        &plan.tag_changes(&none),
    )
    .unwrap();
    assert_eq!((p0.files, p0.copy_bytes), (0, 0));
    let report = fs.apply_rules(&plan, &sel, &mut |_, _| true).unwrap();
    assert_eq!(report.applied, 2);
    // 标签变了的文件等着重新规划；调和先复制到新的地方，再移除原来的。
    assert!(fs.data.has_invalidated());
    replan(&fs);
    for b in &blobs {
        assert_eq!(tiers(&meta, *b), set(&["ssd"]));
    }
}
