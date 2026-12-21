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
    let meta = Arc::new(Meta::open_memory().unwrap());
    meta.init_tile_size(16).unwrap();
    let clock = ManualClock::new(Timestamp(1_000_000));
    let mut stores: Vec<(LocationId, Arc<dyn ObjectStore>)> = Vec::new();
    let mut infos = Vec::new();
    for (i, tier) in ["hdd", "hdd", "ssd"].into_iter().enumerate() {
        let id = LocationId([i as u8 + 1; 16]);
        let (store, _) = MemoryStore::standalone(None);
        stores.push((id, Arc::new(store)));
        infos.push(LocationInfo::new(id, &format!("loc{i}")).tag("tier", tier));
    }
    let options = Options {
        max_object_size: 6,
        ..Options::default()
    };
    let data = DataLayer::new(meta.clone(), stores, Arc::new(clock.clone()), options)
        .unwrap()
        .with_policy(Arc::new(TagPolicy::new(meta.clone())))
        .with_locations(Arc::new(Fixed(infos)));
    let fs = Fs::new(meta.clone(), Arc::new(data), Arc::new(clock)).unwrap();
    (meta, fs)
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
