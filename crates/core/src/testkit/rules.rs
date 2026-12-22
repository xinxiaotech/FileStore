//! 新文件规则：新建普通文件时打标签，规则跟着目录，目录删除后变成失效的规则，删除和修改规则
//! 不动已经打下的标签，改名覆盖留下原文件的标签。

use std::sync::Arc;

use crate::clock::{ManualClock, Timestamp};
use crate::data::{DataLayer, Options};
use crate::meta::Meta;
use crate::naming::{
    Ctx, Entry, FileTag, Fs, FsError, Ino, ROOT, RenameFlags, RuleLine, RuleTag, TagOrigin,
    TagPolicy, XattrFlag,
};
use crate::storage::memory::MemoryStore;
use crate::storage::{LocationId, ObjectStore};

pub(crate) fn world() -> (Arc<Meta>, Fs, ManualClock) {
    let meta = Arc::new(Meta::open_memory().unwrap());
    meta.init_tile_size(16).unwrap();
    let clock = ManualClock::new(Timestamp(1_000_000));
    let (store, _) = MemoryStore::standalone(None);
    let stores: Vec<(LocationId, Arc<dyn ObjectStore>)> =
        vec![(LocationId([1; 16]), Arc::new(store))];
    let data = DataLayer::new(
        meta.clone(),
        stores,
        Arc::new(clock.clone()),
        Options::default(),
    )
    .unwrap()
    .with_policy(Arc::new(TagPolicy::new(meta.clone())));
    let fs = Fs::new(meta.clone(), Arc::new(data), Arc::new(clock.clone())).unwrap();
    (meta, fs, clock)
}

pub(crate) fn line(exts: &[&str], tags: &[(&str, &str)]) -> RuleLine {
    RuleLine {
        extensions: exts.iter().map(|e| e.to_string()).collect(),
        tags: tags
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

pub(crate) fn mkdir(fs: &Fs, parent: Ino, name: &str) -> Ino {
    fs.mkdir(&Ctx::root(), parent, name, 0o755, 0).unwrap().ino
}

pub(crate) fn touch(fs: &Fs, parent: Ino, name: &str) -> Ino {
    fs.create(&Ctx::root(), parent, name, 0o644, 0).unwrap().ino
}

/// 标签写成 `键=值`，规则打的后面加 `@规则所在目录`，已删除的规则加 `@已删除:目录`，失效的
/// 加 `@失效:目录`。
pub(crate) fn tags(fs: &Fs, ino: Ino) -> Vec<String> {
    fs.tags(&Ctx::root(), ino)
        .unwrap()
        .iter()
        .map(|t: &FileTag| match t.source.rule {
            None => format!("{}={}", t.key, t.value),
            Some(RuleTag::Live(_)) => format!("{}={}@{}", t.key, t.value, t.source.name),
            Some(RuleTag::Orphaned(_)) => {
                format!("{}={}@失效:{}", t.key, t.value, t.source.name)
            }
            Some(RuleTag::Deleted) => format!("{}={}@已删除:{}", t.key, t.value, t.source.name),
        })
        .collect()
}

#[test]
fn a_new_file_gets_tags_from_the_rules_of_its_directory_and_the_ones_above() {
    let (_, fs, _) = world();
    let rec = mkdir(&fs, ROOT, "录播");
    let y = mkdir(&fs, rec, "2024");
    fs.set_new_file_rule(
        rec,
        &[
            line(&["ts", "flv"], &[("类型", "录像"), ("用途", "录制")]),
            line(&[], &[("重要度", "高")]),
        ],
    )
    .unwrap();
    fs.set_new_file_rule(y, &[line(&[], &[("类型", "其他")])])
        .unwrap();
    // 近处的目录给了“类型”，远处的不改它；远处这一级按扩展名取第一条符合的。
    let a = touch(&fs, y, "a.TS");
    assert_eq!(tags(&fs, a), ["用途=录制@/录播", "类型=其他@/录播/2024"]);
    let b = touch(&fs, rec, "b.jpg");
    assert_eq!(tags(&fs, b), ["重要度=高@/录播"]);
    // 目录、符号链接、硬链接、改名都不按规则算。
    let d = mkdir(&fs, rec, "sub.ts");
    assert!(tags(&fs, d).is_empty());
    let l = fs.symlink(&Ctx::root(), rec, "l.ts", "/x").unwrap().ino;
    assert!(tags(&fs, l).is_empty());
    let c = touch(&fs, ROOT, "c.ts");
    assert!(tags(&fs, c).is_empty());
    fs.link(&Ctx::root(), c, rec, "c.ts").unwrap();
    fs.rename(
        &Ctx::root(),
        ROOT,
        "c.ts",
        y,
        "c2.flv",
        RenameFlags::default(),
    )
    .unwrap();
    assert!(tags(&fs, c).is_empty());
    // 改名、移动文件不改它的标签。
    fs.rename(
        &Ctx::root(),
        y,
        "a.TS",
        ROOT,
        "a.txt",
        RenameFlags::default(),
    )
    .unwrap();
    assert_eq!(tags(&fs, a), ["用途=录制@/录播", "类型=其他@/录播/2024"]);
    // 规则跟着目录：改了名，来源显示新的路径，在新名字下新建的文件照样按它打。
    fs.rename(
        &Ctx::root(),
        ROOT,
        "录播",
        ROOT,
        "录像",
        RenameFlags::default(),
    )
    .unwrap();
    assert_eq!(tags(&fs, a), ["用途=录制@/录像", "类型=其他@/录像/2024"]);
    let e = touch(&fs, rec, "e");
    assert_eq!(tags(&fs, e), ["重要度=高@/录像"]);
    assert_eq!(
        fs.rule_tags_for(rec, "x.flv").unwrap(),
        [
            ("用途".to_string(), "录制".to_string()),
            ("类型".to_string(), "录像".to_string())
        ]
    );
}

#[test]
fn a_temporary_upload_is_tagged_by_its_final_name_and_an_overwrite_keeps_the_old_tags() {
    let (_, fs, _) = world();
    let dir = mkdir(&fs, ROOT, "下载");
    fs.set_new_file_rule(
        dir,
        &[
            line(&["mkv"], &[("类型", "视频")]),
            line(&["part"], &[("类型", "未完成")]),
        ],
    )
    .unwrap();
    let root = Ctx::root();
    let t = fs
        .create_as(&root, dir, ".upload-1", "电影.mkv", 0o644, 0)
        .unwrap()
        .ino;
    assert_eq!(tags(&fs, t), ["类型=视频@/下载"]);
    fs.rename(
        &root,
        dir,
        ".upload-1",
        dir,
        "电影.mkv",
        RenameFlags::default(),
    )
    .unwrap();
    assert_eq!(tags(&fs, t), ["类型=视频@/下载"]);
    // 用户改了标签、又加了一个；再上传同名的覆盖它：留下原文件的标签和来源。
    fs.set_tag(
        &root,
        t,
        "类型",
        "精选",
        XattrFlag::Any,
        &TagOrigin::new(Entry::Web),
    )
    .unwrap();
    fs.set_tag(
        &root,
        t,
        "重要度",
        "高",
        XattrFlag::Any,
        &TagOrigin::new(Entry::Web),
    )
    .unwrap();
    let u = fs
        .create_as(&root, dir, ".upload-2", "电影.mkv", 0o644, 0)
        .unwrap()
        .ino;
    fs.rename(
        &root,
        dir,
        ".upload-2",
        dir,
        "电影.mkv",
        RenameFlags::default(),
    )
    .unwrap();
    assert_eq!(tags(&fs, u), ["类型=精选", "重要度=高"]);
    // 编辑器先写临时文件再改名覆盖：按临时名字算的规则标签不留，自己打的非规则标签留下。
    let tmp = touch(&fs, dir, "电影.mkv.part");
    assert_eq!(tags(&fs, tmp), ["类型=未完成@/下载"]);
    fs.set_tag(
        &root,
        tmp,
        "来源",
        "编辑器",
        XattrFlag::Any,
        &TagOrigin::new(Entry::Mount),
    )
    .unwrap();
    fs.rename(
        &root,
        dir,
        "电影.mkv.part",
        dir,
        "电影.mkv",
        RenameFlags::default(),
    )
    .unwrap();
    assert_eq!(tags(&fs, tmp), ["来源=编辑器", "类型=精选", "重要度=高"]);
    // 被覆盖的文件还有别的名字（硬链接）：它的标签照旧。
    let v = touch(&fs, dir, "v.mkv");
    fs.link(&root, v, ROOT, "v-link").unwrap();
    let w = touch(&fs, ROOT, "w");
    fs.rename(&root, ROOT, "w", dir, "v.mkv", RenameFlags::default())
        .unwrap();
    assert_eq!(tags(&fs, v), ["类型=视频@/下载"]);
    assert_eq!(tags(&fs, w), ["类型=视频@/下载"]);
}

#[test]
fn a_deleted_directory_leaves_an_orphaned_rule_that_can_be_moved_or_deleted() {
    let (_, fs, clock) = world();
    let a = mkdir(&fs, ROOT, "a");
    let inner = mkdir(&fs, a, "整理中");
    let id = fs
        .set_new_file_rule(inner, &[line(&[], &[("用途", "临时")])])
        .unwrap();
    let f = touch(&fs, inner, "x");
    fs.rename(&Ctx::root(), inner, "x", ROOT, "x", RenameFlags::default())
        .unwrap();
    clock.set(Timestamp(2_000_000));
    fs.rmdir(&Ctx::root(), a, "整理中").unwrap();
    let rules = fs.new_file_rules().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].dir, None);
    assert_eq!(rules[0].path, "/a/整理中");
    assert_eq!(rules[0].orphaned_at, Some(Timestamp(2_000_000)));
    assert_eq!(tags(&fs, f), ["用途=临时@失效:/a/整理中"]);
    // 同名的目录重建后不会自动接回。
    let again = mkdir(&fs, a, "整理中");
    assert!(tags(&fs, touch(&fs, again, "y")).is_empty());
    assert!(fs.new_file_rule_of(again).unwrap().is_none());
    // 重新设到另一个目录；那个目录已经有规则时拒绝。
    let b = mkdir(&fs, ROOT, "b");
    fs.set_new_file_rule(b, &[line(&[], &[("k", "v")])])
        .unwrap();
    assert!(fs.attach_new_file_rule(id, b).is_err());
    fs.attach_new_file_rule(id, again).unwrap();
    assert!(fs.attach_new_file_rule(id, again).is_err());
    assert_eq!(tags(&fs, f), ["用途=临时@/a/整理中"]);
    assert_eq!(tags(&fs, touch(&fs, again, "z")), ["用途=临时@/a/整理中"]);
    // 被空目录改名覆盖也算删除。
    fs.unlink(&Ctx::root(), again, "y").unwrap();
    fs.rename(&Ctx::root(), again, "z", ROOT, "z", RenameFlags::default())
        .unwrap();
    let c = mkdir(&fs, ROOT, "c");
    fs.rename(&Ctx::root(), ROOT, "c", a, "整理中", RenameFlags::default())
        .unwrap();
    let orphan = fs.new_file_rule(id).unwrap();
    assert_eq!((orphan.dir, orphan.path.as_str()), (None, "/a/整理中"));
    assert!(tags(&fs, touch(&fs, c, "w")).is_empty());
    // 删除失效的规则：标签留着，显示规则已删除和原来的目录。
    assert_eq!(fs.delete_new_file_rule(id).unwrap(), 2);
    assert_eq!(tags(&fs, f), ["用途=临时@已删除:/a/整理中"]);
    assert_eq!(fs.new_file_rules().unwrap().len(), 1);
}

#[test]
fn deleting_or_editing_a_rule_keeps_the_tags_and_writing_a_tag_makes_it_a_non_rule_tag() {
    let (_, fs, _) = world();
    let d = mkdir(&fs, ROOT, "照片");
    let id = fs
        .set_new_file_rule(
            d,
            &[
                line(&["jpg"], &[("类型", "照片"), ("重要度", "高")]),
                line(&[], &[("重要度", "低")]),
            ],
        )
        .unwrap();
    let a = touch(&fs, d, "a.jpg");
    let b = touch(&fs, d, "b.txt");
    let rule = fs.new_file_rule(id).unwrap();
    let counts = fs.new_file_rule_counts(&rule).unwrap();
    assert_eq!((counts.files, counts.lines), (2, vec![1, 1]));
    // 改规则：已经打下的不动。
    assert_eq!(
        fs.set_new_file_rule(d, &[line(&[], &[("重要度", "中")])])
            .unwrap(),
        id
    );
    assert_eq!(tags(&fs, a), ["类型=照片@/照片", "重要度=高@/照片"]);
    assert_eq!(tags(&fs, touch(&fs, d, "c.jpg")), ["重要度=中@/照片"]);
    // 写一条值相同的标签：换成这次的来源，不再算规则打的。
    fs.set_tag(
        &Ctx::root(),
        a,
        "类型",
        "照片",
        XattrFlag::Any,
        &TagOrigin::new(Entry::Cli),
    )
    .unwrap();
    assert_eq!(tags(&fs, a), ["类型=照片", "重要度=高@/照片"]);
    // 整组替换时值没变的保持来源。
    fs.replace_tags(
        &Ctx::root(),
        b,
        &[("重要度".into(), "低".into()), ("新".into(), "1".into())],
        &TagOrigin::new(Entry::Web),
    )
    .unwrap();
    assert_eq!(tags(&fs, b), ["新=1", "重要度=低@/照片"]);
    // 删除规则：标签保留，来源显示规则已删除和原来的目录。
    fs.delete_new_file_rule(id).unwrap();
    assert_eq!(tags(&fs, a), ["类型=照片", "重要度=高@已删除:/照片"]);
    assert!(fs.new_file_rule_of(d).unwrap().is_none());
    assert!(tags(&fs, touch(&fs, d, "d.jpg")).is_empty());
    assert!(matches!(
        fs.set_new_file_rule(a, &[line(&[], &[("k", "v")])]),
        Err(FsError::NotDir)
    ));
}
