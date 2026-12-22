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
    super::record_locations(&meta, [(LocationId([1; 16]), "l")]);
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
fn an_upload_over_a_file_adds_the_rule_tags_the_old_file_lacks() {
    let (_, fs, _) = world();
    let root = Ctx::root();
    let dir = mkdir(&fs, ROOT, "下载");
    // 设规则之前就有的文件，用户打了一个标签。
    let old = touch(&fs, dir, "电影.mkv");
    fs.set_tag(
        &root,
        old,
        "重要度",
        "高",
        XattrFlag::Any,
        &TagOrigin::new(Entry::Web),
    )
    .unwrap();
    fs.set_new_file_rule(
        dir,
        &[line(&["mkv"], &[("类型", "视频"), ("重要度", "低")])],
    )
    .unwrap();
    // 上传覆盖它：原文件的标签留下，原文件没有的键按最终的名字补上规则标签。
    let up = fs
        .create_as(&root, dir, ".upload-1", "电影.mkv", 0o644, 0)
        .unwrap()
        .ino;
    fs.rename(
        &root,
        dir,
        ".upload-1",
        dir,
        "电影.mkv",
        RenameFlags::default(),
    )
    .unwrap();
    assert_eq!(tags(&fs, up), ["类型=视频@/下载", "重要度=高"]);
    // 上传的临时文件改名到别的名字上时，按临时文件处理的只有它上传完的名字。
    touch(&fs, dir, "别的.mkv");
    let other = fs
        .create_as(&root, dir, ".upload-2", "第三.mkv", 0o644, 0)
        .unwrap()
        .ino;
    fs.rename(
        &root,
        dir,
        ".upload-2",
        dir,
        "别的.mkv",
        RenameFlags::default(),
    )
    .unwrap();
    assert_eq!(tags(&fs, other), ["类型=视频@/下载", "重要度=低@/下载"]);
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

mod apply {
    use super::*;
    use crate::naming::{ApplyGroup, ApplyOutcome, ApplyPlan, Selection, TagChange};

    fn change(key: &str, from: Option<&str>, to: Option<&str>) -> TagChange {
        TagChange {
            key: key.into(),
            from: from.map(str::to_string),
            to: to.map(str::to_string),
        }
    }

    /// 每组列出的文件和改动：`组 路径 键：从 → 到；…`。
    fn listed(plan: &ApplyPlan) -> Vec<String> {
        plan.items
            .iter()
            .map(|i| {
                format!(
                    "{} {} {}",
                    i.group.code(),
                    i.path,
                    i.changes
                        .iter()
                        .map(TagChange::text)
                        .collect::<Vec<_>>()
                        .join("；")
                )
            })
            .collect()
    }

    #[test]
    fn existing_files_are_sorted_into_the_four_groups_and_hard_links_that_disagree_apart() {
        let (_, fs, _) = world();
        let root = Ctx::root();
        let web = TagOrigin::new(Entry::Web);
        let rec = mkdir(&fs, ROOT, "录播");
        let sub = mkdir(&fs, rec, "2024");
        let other = mkdir(&fs, ROOT, "别处");
        // 设规则之前就有的文件：补上。
        let old = touch(&fs, sub, "旧.ts");
        let id = fs
            .set_new_file_rule(
                rec,
                &[
                    line(&["ts"], &[("类型", "录像"), ("用途", "直播")]),
                    line(&[], &[("重要度", "高")]),
                ],
            )
            .unwrap();
        // 规则打的、之后规则改了：改写“类型”，去掉不再给出的“用途”。
        let a = touch(&fs, rec, "a.ts");
        // 用户改过值的（非规则）：覆盖；用户删掉的规则标签：补上。
        let b = touch(&fs, rec, "b.ts");
        fs.set_tag(&root, b, "类型", "精选", XattrFlag::Any, &web)
            .unwrap();
        fs.remove_tag(&root, b, "用途").unwrap();
        // 已删除的规则打的标签：不去掉。
        let gone_dir = mkdir(&fs, rec, "临时");
        let gone_id = fs
            .set_new_file_rule(gone_dir, &[line(&[], &[("临时", "是")])])
            .unwrap();
        let c = touch(&fs, gone_dir, "c.txt");
        fs.rename(
            &root,
            gone_dir,
            "c.txt",
            rec,
            "c.txt",
            RenameFlags::default(),
        )
        .unwrap();
        fs.delete_new_file_rule(gone_id).unwrap();
        // 失效的规则打的标签：按字面去掉。
        let orphan_dir = mkdir(&fs, rec, "整理中");
        fs.set_new_file_rule(orphan_dir, &[line(&[], &[("整理", "中")])])
            .unwrap();
        let d = touch(&fs, orphan_dir, "d.txt");
        fs.rename(
            &root,
            orphan_dir,
            "d.txt",
            rec,
            "d.txt",
            RenameFlags::default(),
        )
        .unwrap();
        fs.rmdir(&root, rec, "整理中").unwrap();
        // 硬链接：另一个名字在没有规则的目录里，算出的不同；两个名字都在下面的照常。
        let e = touch(&fs, other, "e.ts");
        fs.link(&root, e, sub, "e.ts").unwrap();
        let f = touch(&fs, rec, "f.ts");
        fs.link(&root, f, sub, "f.ts").unwrap();
        fs.set_new_file_rule(
            rec,
            &[
                line(&["ts"], &[("类型", "原始录像")]),
                line(&[], &[("重要度", "高")]),
            ],
        )
        .unwrap();
        // 和规则一致的文件：没有改动。每个目录只取第一条符合的。
        let ok = touch(&fs, rec, "ok.ts");
        assert_eq!(tags(&fs, ok), ["类型=原始录像@/录播"]);
        // 用户删掉的规则标签：补上。
        let g = touch(&fs, rec, "g.txt");
        fs.remove_tag(&root, g, "重要度").unwrap();

        let plan = fs.plan_apply_rules(rec).unwrap();
        assert_eq!(plan.dir_path, "/录播");
        assert_eq!(plan.file_total, 9);
        assert_eq!(
            listed(&plan),
            [
                "add 2024/旧.ts 类型：无 → 原始录像",
                "add g.txt 重要度：无 → 高",
                "rewrite 2024/f.ts 类型：录像 → 原始录像",
                "rewrite a.ts 类型：录像 → 原始录像",
                "remove 2024/f.ts 用途：直播 → 无",
                "remove a.ts 用途：直播 → 无",
                "remove d.txt 整理：中 → 无",
                "overwrite b.ts 类型：精选 → 原始录像",
                "links 2024/e.ts 类型：无 → 原始录像",
            ]
        );
        // 已删除的规则打的标签留着，不在“去掉”里。
        assert_eq!(
            tags(&fs, c),
            ["临时=是@已删除:/录播/临时", "重要度=高@/录播"]
        );
        let _ = (old, a, d, id);
        let item = &plan.items[0];
        assert_eq!((item.dir(), item.name()), ("2024", "旧.ts"));

        // 默认选中前三组；按组、子目录、文件取消，后者优先。
        let all = Selection::default();
        let on: Vec<bool> = plan.items.iter().map(|i| all.selects(i)).collect();
        assert_eq!(on, [true, true, true, true, true, true, true, false, false]);
        let sel = Selection {
            groups: vec![(ApplyGroup::Overwrite, true), (ApplyGroup::Remove, false)],
            dirs: vec![(ApplyGroup::Add, "2024".into(), false)],
            files: vec![(ApplyGroup::Remove, f, true)],
        };
        let on: Vec<bool> = plan.items.iter().map(|i| sel.selects(i)).collect();
        assert_eq!(
            on,
            [false, true, true, true, true, false, false, true, false]
        );
        // 估算用的标签：之前的、按选中的改动改过之后的。
        let changes = plan.tag_changes(&sel);
        let (_, before, after) = changes
            .iter()
            .find(|(blob, _, _)| *blob == fs.blob_of(b).unwrap())
            .unwrap();
        assert_eq!(before.get("类型").map(String::as_str), Some("精选"));
        assert_eq!(after.get("类型").map(String::as_str), Some("原始录像"));
        assert_eq!(changes.len(), 4);
    }

    #[test]
    fn applying_redoes_each_file_and_skips_the_ones_that_changed_since_the_list() {
        let (_, fs, _) = world();
        let root = Ctx::root();
        let dir = mkdir(&fs, ROOT, "照片");
        let a = touch(&fs, dir, "a.jpg");
        let b = touch(&fs, dir, "b.jpg");
        touch(&fs, dir, "c.jpg");
        let d = touch(&fs, dir, "d.jpg");
        fs.set_tag(
            &root,
            d,
            "类型",
            "我的",
            XattrFlag::Any,
            &TagOrigin::new(Entry::Cli),
        )
        .unwrap();
        let id = fs
            .set_new_file_rule(dir, &[line(&["jpg"], &[("类型", "照片")])])
            .unwrap();
        let plan = fs.plan_apply_rules(dir).unwrap();
        assert_eq!(plan.items.len(), 4);
        // 列出之后：b 被别人打了标签，c 被删了。
        fs.set_tag(
            &root,
            b,
            "类型",
            "别的",
            XattrFlag::Any,
            &TagOrigin::new(Entry::Cli),
        )
        .unwrap();
        fs.unlink(&root, dir, "c.jpg").unwrap();
        let sel = Selection {
            groups: vec![(ApplyGroup::Overwrite, true)],
            ..Selection::default()
        };
        let mut seen = Vec::new();
        let report = fs
            .apply_rules(&plan, &sel, &mut |done, total| {
                seen.push((done, total));
                true
            })
            .unwrap();
        assert_eq!(report.applied, 2);
        assert_eq!(report.changed, ["b.jpg"]);
        assert_eq!(report.gone, ["c.jpg"]);
        assert_eq!(seen.last(), Some(&(4, 4)));
        assert!(
            report.message().contains("跳过 1 个"),
            "{}",
            report.message()
        );
        assert_eq!(tags(&fs, a), ["类型=照片@/照片"]);
        assert_eq!(tags(&fs, b), ["类型=别的"]);
        assert_eq!(tags(&fs, d), ["类型=照片@/照片"]);
        let rule = fs.new_file_rule(id).unwrap();
        assert_eq!(fs.new_file_rule_counts(&rule).unwrap().files, 2);
        // 应用过了，再算一遍只剩 b。
        let again = fs.plan_apply_rules(dir).unwrap();
        assert_eq!(listed(&again), ["overwrite b.jpg 类型：别的 → 照片"]);
        // 只核对选中的那一组：b 的覆盖改动没变就照做。
        assert_eq!(
            fs.apply_rules_to_file(
                dir,
                b,
                &[(
                    ApplyGroup::Overwrite,
                    vec![change("类型", Some("别的"), Some("照片"))]
                )]
            )
            .unwrap(),
            ApplyOutcome::Applied
        );
        // 取消：在两个文件之间停下。
        let e = touch(&fs, ROOT, "e.jpg");
        fs.rename(&root, ROOT, "e.jpg", dir, "e.jpg", RenameFlags::default())
            .unwrap();
        let plan = fs.plan_apply_rules(dir).unwrap();
        let report = fs
            .apply_rules(&plan, &Selection::default(), &mut |_, _| false)
            .unwrap();
        assert!(report.cancelled);
        assert_eq!(report.applied, 0);
        assert!(tags(&fs, e).is_empty());
    }

    #[test]
    fn files_being_uploaded_are_left_out_and_keep_the_tags_of_their_final_name() {
        let (_, fs, _) = world();
        let root = Ctx::root();
        let dir = mkdir(&fs, ROOT, "下载");
        let sub = mkdir(&fs, dir, "电影");
        fs.set_new_file_rule(dir, &[line(&["mkv"], &[("类型", "视频")])])
            .unwrap();
        // 网页上传、WebDAV 写入先写临时名，规则按最终的名字算。
        let up = fs
            .create_as(&root, sub, ".upload-1", "电影.mkv", 0o644, 0)
            .unwrap()
            .ino;
        assert_eq!(tags(&fs, up), ["类型=视频@/下载"]);
        let plan = fs.plan_apply_rules(dir).unwrap();
        assert_eq!(listed(&plan), Vec::<String>::new());
        assert_eq!(plan.uploading, ["电影/电影.mkv"]);
        assert_eq!(plan.file_total, 0);
        let report = fs
            .apply_rules(&plan, &Selection::default(), &mut |_, _| true)
            .unwrap();
        assert_eq!(report.applied, 0);
        fs.rename(
            &root,
            sub,
            ".upload-1",
            sub,
            "电影.mkv",
            RenameFlags::default(),
        )
        .unwrap();
        assert_eq!(tags(&fs, up), ["类型=视频@/下载"]);
        // 改了名就不再算正在上传；没写完就删掉的也一样。
        let plan = fs.plan_apply_rules(dir).unwrap();
        assert!(plan.uploading.is_empty());
        assert_eq!(plan.file_total, 1);
        fs.create_as(&root, sub, ".upload-2", "b.mkv", 0o644, 0)
            .unwrap();
        fs.unlink(&root, sub, ".upload-2").unwrap();
        assert!(fs.plan_apply_rules(dir).unwrap().uploading.is_empty());
    }
}
