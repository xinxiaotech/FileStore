//! 元数据库和存储位置不是同一个时候的：密钥怎么也不能少一把，读得到的不能变成读不到。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::encryption::{World, confirm, files, sources};
use crate::data::BlobId;
use crate::encryption::{self, StillOld};
use crate::keys::{self, KeyId, Secret};
use crate::snapshot::{self, Unlock};

pub(super) type Files = Vec<(BlobId, Vec<u8>)>;

/// 把 `from` 整个拷成 `to`（原来有的先去掉）。
pub(super) fn copy_dir(from: &Path, to: &Path) {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let to = to.join(e.file_name());
        match e.path().is_dir() {
            true => copy_dir(&e.path(), &to),
            false => drop(std::fs::copy(e.path(), to).unwrap()),
        }
    }
}

/// 用备份 `from` 换掉现在的元数据库，像用户恢复那样。
pub(super) fn restore_db(w: &mut World, from: &Path) {
    w.stop();
    for s in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{s}", w.db().display()));
    }
    crate::recovery::restore(from, &w.db()).unwrap();
}

/// 存储位置上的文件实际用着的密钥，从每个文件明文的开头读。
pub(super) fn keys_in_use(w: &World, name: &str) -> BTreeSet<KeyId> {
    let mut out = BTreeSet::new();
    for f in w.object_files(name) {
        let b = std::fs::read(f).unwrap();
        if b.starts_with(b"FSCOPY\0") {
            out.insert(KeyId(b[8..24].try_into().unwrap()));
        }
    }
    out
}

/// 实际用着的密钥，元数据库里都打得开。
pub(super) fn assert_no_key_is_gone(w: &World, name: &str, what: &str) {
    let loc = w.status(name).id;
    for k in keys_in_use(w, name) {
        let r = w.r().meta.data_key(loc, k);
        assert!(r.is_ok(), "{what}：{name} 上的文件还用着密钥 {k}，它没了");
    }
}

pub(super) fn settle(w: &World) {
    encryption::upkeep(&w.r().layer);
    // 恢复后保护期间不重写。
    let _ = w.r().layer.rewrite_copies_with(&mut |_, _| true);
    w.reclaim();
    let _ = snapshot::take(&w.r().layer, &mut |_, _| true);
    encryption::upkeep(&w.r().layer);
    encryption::upkeep(&w.r().layer);
}

/// 一个存储位置的一生，每一步之后停下来都是一个阶段。
const STAGES: [&str; 13] = [
    "没有加密",
    "启用了，旧的没有重写",
    "都加密了",
    "换了数据密钥，没有重写",
    "又换了一次，还是没有重写",
    "都换过来了",
    "停用了，没有重写",
    "都换成不加密的了",
    "又启用了，重写过",
    "平常地换了主密钥",
    "怀疑泄露，换完了",
    "换过主密钥之后停用了，没有重写",
    "都换成不加密的了，又做了快照",
];

/// 这个阶段写入要加密。不加密的那几个，除了开头，都是用户停用的。
fn encrypts(stage: usize) -> bool {
    !matches!(stage, 0 | 6 | 7 | 11 | 12)
}

/// 加密的存储位置不会没人说就变成不加密的：元数据库、更新的盘有一边说加密，就加密。盘旧的只听元数据库的。
#[track_caller]
fn assert_encrypted_as_said(w: &World, older: usize, now: usize, what: &str) {
    let said = encrypts(older) || (now > older && encrypts(now));
    assert_eq!(w.status("a").encrypted, said, "{what}");
}

fn step(w: &World, stage: usize) {
    let l = &w.r().layer;
    let next = |fresh| {
        let id = keys::prepare_master(&w.r().meta, fresh).unwrap();
        confirm(&w.r().meta, id);
    };
    match stage {
        0 => {}
        1 => drop(encryption::set_encrypted(l, "a", true).unwrap()),
        3 | 4 => encryption::change_data_key(l, "a").unwrap(),
        2 | 5 | 7 | 12 => settle(w),
        6 | 11 => drop(encryption::set_encrypted(l, "a", false).unwrap()),
        8 => {
            encryption::set_encrypted(l, "a", true).unwrap();
            settle(w);
        }
        9 => {
            next(false);
            encryption::change_master(l, false).unwrap();
            settle(w);
        }
        _ => {
            next(true);
            encryption::change_master(l, true).unwrap();
            settle(w);
            settle(w);
        }
    }
}

#[test]
fn an_older_database_never_costs_a_key_or_a_copy() {
    from_every_stage(false, false);
}

#[test]
fn an_older_database_whose_location_comes_back_after_the_hold_never_costs_a_key_or_a_copy() {
    from_every_stage(true, false);
}

#[test]
fn an_older_database_on_a_new_machine_never_costs_a_key_or_a_copy() {
    from_every_stage(false, true);
}

#[test]
fn an_older_database_on_a_new_machine_whose_location_comes_back_later_never_costs_a_key_or_a_copy()
{
    from_every_stage(true, true);
}

/// 元数据库和存储位置各停在任何一个阶段，哪一边旧都有：在线、离线过，本机有密钥、换了机器只有
/// 现在的主密钥。两边那时都有的都读得到，密钥一把也不少，检查不说丢了什么。
fn from_every_stage(absent: bool, fresh: bool) {
    let mut w = World::new(1);
    w.master();
    w.add("a", false);
    let at = |w: &World, i: usize, what: &str| w.dir.path().join(format!("stage-{i}-{what}"));
    let mut all: Files = Vec::new();
    // 每个阶段那时有几个文件，和那时的主密钥。
    let mut counts = Vec::new();
    let mut masters: Vec<Option<Secret>> = Vec::new();
    for (i, name) in STAGES.iter().enumerate() {
        step(&w, i);
        all.push(w.write(i as u8, 5000));
        w.assert_reads(&all);
        assert_no_key_is_gone(&w, "a", name);
        counts.push(all.len());
        let current = keys::master_status(&w.r().meta).unwrap().current;
        masters.push(current.map(|m| keys::export_master(&w.r().meta, m.id).unwrap()));
        w.r().meta.backup_to(&at(&w, i, "db")).unwrap();
        w.stop();
        copy_dir(&w.location_dir("a"), &at(&w, i, "a"));
        copy_dir(&w.config, &at(&w, i, "config"));
        w.start();
    }
    let away = w.dir.path().join("away");
    for older in 0..STAGES.len() {
        for now in 0..STAGES.len() {
            // 盘是旧的：不靠恢复后保护，也就没有“先离线、解除”这一种。
            let disk_older = now < older;
            if !(disk_older && absent) {
                let what = format!(
                    "元数据库是“{}”的，盘是“{}”的，{}，{}",
                    STAGES[older],
                    STAGES[now],
                    if absent { "先离线" } else { "在线" },
                    if fresh {
                        "新机器"
                    } else {
                        "原来的机器"
                    }
                );
                let from = at(&w, older, "db");
                match disk_older {
                    true => super::kept_keys::swap_db(&mut w, &from),
                    false => restore_db(&mut w, &from),
                }
                let last = now.max(older);
                copy_dir(&at(&w, now, "a"), &w.location_dir("a"));
                copy_dir(&at(&w, last, "config"), &w.config);
                if fresh {
                    std::fs::remove_dir_all(&w.config).unwrap();
                }
                // 元数据库知道、盘上也有的文件。
                let known: Files = all[..counts[older.min(now)]].to_vec();
                if absent {
                    super::plug::rename(w.location_dir("a"), &away).unwrap();
                    w.start();
                    w.r().layer.check().unwrap();
                    crate::recovery::release(&w.r().meta).unwrap();
                    encryption::upkeep(&w.r().layer);
                    w.stop();
                    super::plug::rename(&away, w.location_dir("a")).unwrap();
                }
                w.start();
                // 停用了的不用主密钥也接得上，里面还有加密的副本：主密钥没有的话说得出来。
                let absent_master = |w: &World| {
                    !w.r().problems.is_empty()
                        || !keys::master_status(&w.r().meta).unwrap().wanted.is_empty()
                };
                if fresh
                    && let Some(m) = &masters[last]
                    && absent_master(&w)
                {
                    keys::import_master(&w.r().meta, &keys::text(m)).unwrap();
                    w.start();
                }
                assert!(w.r().problems.is_empty(), "{what}：{:?}", w.r().problems);
                w.assert_reads(&known);
                assert_encrypted_as_said(&w, older, now, &what);
                assert_eq!(
                    w.status("a").unchecked,
                    now != older || !disk_older,
                    "{what}"
                );
                // 查过之前：什么都做一遍，什么也不删。
                let before = w.object_files("a");
                settle(&w);
                w.assert_reads(&known);
                assert_no_key_is_gone(&w, "a", &what);
                assert!(
                    before.iter().all(|f| f.exists()),
                    "{what}：查过之前删了文件"
                );
                w.start();
                assert!(w.r().problems.is_empty(), "{what}：{:?}", w.r().problems);
                w.assert_reads(&known);
                // 查过之后：收拾干净，照样读得到，只靠现在的主密钥也打得开。
                let r = w.r().layer.check().unwrap();
                if disk_older {
                    // 之后写的不在盘上，是真的没有了；两边都有的一份也没有丢。
                    settle(&w);
                    settle(&w);
                    w.assert_reads(&known);
                    assert_no_key_is_gone(&w, "a", &what);
                    assert_encrypted_as_said(&w, older, now, &what);
                    w.start();
                    assert!(w.r().problems.is_empty(), "{what}：{:?}", w.r().problems);
                    w.assert_reads(&known);
                    continue;
                }
                assert!(
                    r.missing.is_empty()
                        && r.corrupt.is_empty()
                        && r.lost.is_empty()
                        && r.unreachable == 0,
                    "{what}：{r:?}"
                );
                settle(&w);
                w.assert_reads(&known);
                w.assert_check_is_clean();
                assert_eq!(w.status("a").left_count, 0, "{what}");
                assert_encrypted_as_said(&w, older, now, &what);
                if let Some(m) = &masters[now]
                    && w.status("a").encrypted
                {
                    let s = keys::master_status(&w.r().meta).unwrap();
                    assert_eq!(s.current.unwrap().id, m.master_id(), "{what}");
                    w.stop();
                    std::fs::remove_dir_all(&w.config).unwrap();
                    w.start();
                    keys::import_master(&w.r().meta, &keys::text(m)).unwrap();
                    w.start();
                    assert!(w.r().problems.is_empty(), "{what}：{:?}", w.r().problems);
                    w.assert_reads(&known);
                }
            }
        }
    }
}

/// 每个阶段之后 a 拿走，说主密钥泄露了，只有 b 换了；然后恢复那个阶段或更早的元数据库，从 b 上知道泄露了，
/// a 再放回来。它的密钥文件是泄露了的主密钥认证的：该加密的还是加密，泄露过的都换掉。
#[test]
fn a_leak_while_a_location_is_away_never_makes_it_plain_after_a_restore() {
    let mut w = World::new(2);
    w.master();
    w.add("a", false);
    w.add("b", true);
    let at = |w: &World, i: usize, what: &str| w.dir.path().join(format!("stage-{i}-{what}"));
    let mut all: Files = Vec::new();
    let mut counts = Vec::new();
    for i in 0..STAGES.len() {
        step(&w, i);
        all.push(w.write(i as u8, 5000));
        counts.push(all.len());
        w.r().meta.backup_to(&at(&w, i, "db")).unwrap();
        w.stop();
        copy_dir(&w.location_dir("a"), &at(&w, i, "a"));
        copy_dir(&w.location_dir("b"), &at(&w, i, "b"));
        copy_dir(&w.config, &at(&w, i, "config"));
        w.start();
    }
    for (now, disk) in STAGES.iter().enumerate() {
        let from = at(&w, now, "db");
        super::kept_keys::swap_db(&mut w, &from);
        copy_dir(&at(&w, now, "b"), &w.location_dir("b"));
        copy_dir(&at(&w, now, "config"), &w.config);
        std::fs::remove_dir_all(w.location_dir("a")).unwrap();
        w.start();
        change(&w, true);
        settle(&w);
        w.stop();
        copy_dir(&w.location_dir("b"), &at(&w, now, "b"));
        copy_dir(&w.config, &at(&w, now, "config"));
        for older in 0..=now {
            let what = format!(
                "元数据库是“{}”的，盘是“{disk}”的，之后泄露了",
                STAGES[older]
            );
            let from = at(&w, older, "db");
            restore_db(&mut w, &from);
            copy_dir(&at(&w, now, "b"), &w.location_dir("b"));
            copy_dir(&at(&w, now, "config"), &w.config);
            let _ = std::fs::remove_dir_all(w.location_dir("a"));
            w.start();
            w.r().layer.check().unwrap();
            crate::recovery::release(&w.r().meta).unwrap();
            assert!(
                encryption::status(&w.r().meta).unwrap().leak.is_some(),
                "{what}"
            );
            w.stop();
            copy_dir(&at(&w, now, "a"), &w.location_dir("a"));
            let bad = keys_in_use(&w, "a");
            w.start();
            assert!(w.r().problems.is_empty(), "{what}：{:?}", w.r().problems);
            assert_encrypted_as_said(&w, older, now, &what);
            // 一接上写进去的就已经是没有泄露过的密钥。
            let known: Files = all[..counts[older]].to_vec();
            let mut more = known.clone();
            more.push(w.write(99, 3000));
            let new = keys_in_use(&w, "a");
            assert!(
                !encrypts(older) && !encrypts(now) || new.difference(&bad).count() == 1,
                "{what}：{bad:?} {new:?}, {:?}",
                w.status("a")
            );
            for _ in 0..3 {
                w.r().layer.check().unwrap();
                settle(&w);
            }
            w.assert_reads(&more);
            assert_encrypted_as_said(&w, older, now, &what);
            // 恢复之前留下的、序号更大的快照要用户自己删，别的都换完了。
            if let Some(left) = encryption::status(&w.r().meta).unwrap().leak {
                assert_eq!(left.snapshots_left, left.snapshots_newer, "{what}");
                assert_eq!(left.waiting_deletion, 0, "{what}");
            }
            let s = w.status("a");
            assert!(!s.unchecked && s.left_count == 0, "{what}：{s:?}");
            assert!(w.r().problems.is_empty(), "{what}：{:?}", w.r().problems);
        }
    }
}

pub(super) fn key_files(w: &World, name: &str) -> Vec<std::path::PathBuf> {
    let all = files(&w.location_dir(name));
    let is_key = |p: &std::path::PathBuf| {
        let n = p.file_name().unwrap().to_string_lossy();
        n.starts_with("key-") && n.ends_with(".json")
    };
    all.into_iter().filter(is_key).collect()
}

/// 恢复了旧的元数据库，存储位置上最新的密钥文件坏了、是更新的版本写的：不接入，说明是哪个文件，什么也
/// 不说丢了；文件一个也不删。放回好的就照常用。
#[test]
fn after_a_restore_an_unreadable_key_file_keeps_the_location_out_and_is_never_deleted() {
    let newer = |b: &[u8]| {
        String::from_utf8(b.to_vec())
            .unwrap()
            .replace("\"format\":1", "\"format\":9")
            .into_bytes()
    };
    let changed = |b: &[u8]| {
        let mut b = b.to_vec();
        let at = b.len() / 2;
        b[at] ^= 1;
        b
    };
    for spoil in [&changed as &dyn Fn(&[u8]) -> Vec<u8>, &newer] {
        let mut w = World::new(1);
        w.master();
        w.add("a", true);
        let all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
        let old = w.dir.path().join("old.db");
        w.r().meta.backup_to(&old).unwrap();
        encryption::change_data_key(&w.r().layer, "a").unwrap();
        settle(&w);
        restore_db(&mut w, &old);
        let file = key_files(&w, "a").pop().unwrap();
        let good = std::fs::read(&file).unwrap();
        std::fs::write(&file, spoil(&good)).unwrap();
        w.start();
        let name = file.file_name().unwrap().to_string_lossy().to_string();
        let why = format!("{:?}", w.r().problems);
        assert!(w.r().problems.len() == 1 && why.contains(&name), "{why}");
        let r = w.r().layer.check().unwrap();
        assert!(r.missing.is_empty() && r.lost.is_empty(), "{r:?}");
        encryption::upkeep(&w.r().layer);
        assert!(w.r().layer.recovery_hold().unwrap().is_some());
        assert!(file.exists());
        std::fs::write(&file, &good).unwrap();
        w.start();
        assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
        w.assert_reads(&all);
        w.assert_check_is_clean();
    }
}

/// 元数据库没有换过、密钥都在：一个读不出、坏了的密钥文件不妨碍用这个存储位置，另写一个新的，坏的留着。
#[test]
fn a_bad_key_file_does_not_keep_a_healthy_location_out() {
    let mut w = World::new(1);
    w.master();
    w.add("a", true);
    let all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
    w.stop();
    let file = key_files(&w, "a").pop().unwrap();
    std::fs::write(&file, b"bad").unwrap();
    w.start();
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
    w.assert_reads(&all);
    encryption::upkeep(&w.r().layer);
    assert_eq!(key_files(&w, "a").len(), 2, "坏的留着，新写了一个");
    w.start();
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
}

/// 停用、启用来回换几次：还剩几份没有换过来，一直说得对，也真的会换。
#[test]
fn what_is_left_to_rewrite_stays_right_however_often_the_switch_is_turned() {
    let w = {
        let mut w = World::new(1);
        w.master();
        w.add("a", true);
        w
    };
    let mut all: Files = vec![w.write(1, 9000)];
    let l = &w.r().layer;
    encryption::set_encrypted(l, "a", false).unwrap();
    w.rewrite();
    w.reclaim();
    assert_eq!(w.status("a").left_count, 0);
    assert!(!l.wants_rewrite());
    encryption::set_encrypted(l, "a", true).unwrap();
    all.push(w.write(2, 9000));
    encryption::set_encrypted(l, "a", false).unwrap();
    let n = keys_in_use_count(&w);
    assert!(n > 0);
    assert_eq!(w.status("a").left_count, n);
    assert!(l.wants_rewrite());
    w.rewrite();
    w.reclaim();
    assert_eq!(keys_in_use_count(&w), 0);
    w.assert_reads(&all);
}

fn keys_in_use_count(w: &World) -> u64 {
    let encrypted = |f: &std::path::PathBuf| std::fs::read(f).unwrap().starts_with(b"FSCOPY\0");
    w.object_files("a").iter().filter(|f| encrypted(f)).count() as u64
}

/// 盘换成了以前的拷贝：接入时就把现在的密钥写上去，才往那里写；拷贝上旧密钥的副本也还打得开。
#[test]
fn a_location_put_back_to_an_older_state_gets_the_present_keys_before_it_is_written() {
    let mut w = World::new(1);
    w.master();
    w.add("a", true);
    let mut all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
    let image = w.dir.path().join("image");
    w.stop();
    copy_dir(&w.location_dir("a"), &image);
    w.start();
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    settle(&w);
    w.stop();
    copy_dir(&image, &w.location_dir("a"));
    w.start();
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
    let loc = w.status("a").id;
    let write = w.r().meta.with(|c| keys::write_key(c, loc)).unwrap();
    let on_disk = |w: &World| {
        let f = key_files(w, "a").pop().unwrap();
        std::fs::read_to_string(f).unwrap()
    };
    assert!(on_disk(&w).contains(&write.to_string()));
    all.push(w.write(9, 5000));
    settle(&w);
    w.assert_reads(&all);
    assert_no_key_is_gone(&w, "a", "换成了以前的拷贝");
    w.assert_check_is_clean();
    settle(&w);
    w.assert_reads(&all);
}

/// 加密的存储位置上，副本换成了没有加密的（以前的那份又放了回来）：内容对就用，记下来，重写成加密的。
/// 内容被人改过的不接受。
#[test]
fn a_plain_file_in_place_of_an_encrypted_copy_is_used_only_if_its_content_is_right() {
    for changed in [false, true] {
        let mut w = World::new(1);
        w.master();
        w.add("a", false);
        let all: Files = vec![w.write(1, 3000)];
        let kept = take_files(&w, "a");
        encryption::set_encrypted(&w.r().layer, "a", true).unwrap();
        settle(&w);
        for f in w.object_files("a") {
            std::fs::remove_file(f).unwrap();
        }
        put_files(&kept, changed);
        w.start();
        assert!(!w.status("a").unchecked);
        if changed {
            assert!(w.r().layer.read_at(all[0].0, 0, u64::MAX).is_err());
            let r = w.r().layer.check().unwrap();
            assert!(!r.missing.is_empty() && !r.lost.is_empty(), "{r:?}");
            assert!(r.refound.is_empty(), "{r:?}");
            continue;
        }
        w.assert_reads(&all);
        assert!(w.r().layer.has_suspects(), "读到了就去改记录");
        w.assert_check_is_clean();
        settle(&w);
        assert!(!super::encryption::found_in(
            &w.location_dir("a").join("object"),
            super::encryption::PLAINTEXT
        ));
        w.assert_one_file_per_copy("a");
        w.assert_reads(&all);
    }
}

/// `name` 上现在的副本文件和内容。
pub(super) fn take_files(w: &World, name: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let read = |f: PathBuf| (f.clone(), std::fs::read(&f).unwrap());
    w.object_files(name).into_iter().map(read).collect()
}

/// 放回 [`take_files`] 取走的，`changed` 时每个改动一个字节。
pub(super) fn put_files(files: &[(PathBuf, Vec<u8>)], changed: bool) {
    for (f, bytes) in files {
        let mut bytes = bytes.clone();
        bytes[0] ^= changed as u8;
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, bytes).unwrap();
    }
}

/// 准备新的主密钥（怀疑泄露）时，以前确认过备份的一把都不丢：恢复旧的元数据库之后，“还没有用过”的那把
/// 可能正锁着存储位置上的一切。
#[test]
fn preparing_a_fresh_master_key_never_drops_one_whose_backup_was_confirmed() {
    let mut w = World::new(1);
    let first = w.master();
    w.add("a", true);
    let all: Files = vec![w.write(1, 9000)];
    let old = w.dir.path().join("old.db");
    w.r().meta.backup_to(&old).unwrap();
    let id = keys::prepare_master(&w.r().meta, false).unwrap();
    confirm(&w.r().meta, id);
    encryption::change_master(&w.r().layer, false).unwrap();
    settle(&w);
    restore_db(&mut w, &old);
    let away = w.dir.path().join("away");
    super::plug::rename(w.location_dir("a"), &away).unwrap();
    w.start();
    keys::import_master(&w.r().meta, &keys::text(&first)).unwrap();
    keys::prepare_master(&w.r().meta, true).unwrap();
    assert!(
        w.r()
            .meta
            .stored_masters()
            .unwrap()
            .iter()
            .any(|m| m.id == id)
    );
    w.stop();
    super::plug::rename(&away, w.location_dir("a")).unwrap();
    w.start();
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
    w.assert_reads(&all);
}

pub(super) fn change(w: &World, leaked: bool) -> Secret {
    let id = keys::prepare_master(&w.r().meta, leaked).unwrap();
    let s = confirm(&w.r().meta, id);
    encryption::change_master(&w.r().layer, leaked).unwrap();
    s
}

pub(super) fn take(w: &World) -> snapshot::SnapshotReport {
    snapshot::take(&w.r().layer, &mut |_, _| true).unwrap()
}

/// 旧主密钥的备份什么时候能扔：没有加密的存储位置上的快照、换之前的手动备份也要它。
#[test]
fn the_old_master_key_is_needed_until_snapshots_and_manual_backups_are_replaced() {
    let mut w = World::new(1);
    w.master();
    w.add("a", true);
    w.add("b", false);
    w.write(1, 5000);
    take(&w);
    let x = w.dir.path().join("x.backup");
    assert!(snapshot::backup(&w.r().meta, &x, false).unwrap());
    let need = |w: &World| encryption::old_master_use(&w.r().meta).unwrap();
    assert!(need(&w).is_none());
    // b 拔走了。
    let away = w.dir.path().join("away");
    w.stop();
    super::plug::rename(w.location_dir("b"), &away).unwrap();
    w.start();
    change(&w, false);
    settle(&w);
    settle(&w);
    let n = need(&w);
    assert_eq!(n.locations, [("b".to_string(), vec![StillOld::Snapshot])]);
    let backups = n.backups.unwrap();
    assert_eq!((backups.count, backups.last_name.as_str()), (1, "x.backup"));
    // 现在的元数据库还在时，旧的备份照样打得开。
    let here = Unlock {
        dir: Some(w.config.clone()),
        given: vec![],
    };
    snapshot::check_backup(&x, &w.db(), &here).unwrap();
    w.stop();
    super::plug::rename(&away, w.location_dir("b")).unwrap();
    w.start();
    // 不等间隔，接上就该换。
    assert_eq!(snapshot::due_at(&w.r().layer).unwrap(), Some(0));
    take(&w);
    assert!(need(&w).locations.is_empty());
    // 又做了一份新的：旧的那份照样只有旧的打得开。
    let y = w.dir.path().join("y.backup");
    snapshot::backup(&w.r().meta, &y, false).unwrap();
    assert_eq!(need(&w).backups.unwrap().count, 1);
}

/// 正在放快照时说了主密钥泄露：用旧主密钥锁着的那份不算换掉了。
#[test]
fn a_snapshot_taken_before_the_leak_was_reported_does_not_count_as_replaced() {
    let mut w = World::new(1);
    let old = w.master();
    w.add("a", true);
    w.write(1, 5000);
    let calls = std::cell::Cell::new(0);
    snapshot::take(&w.r().layer, &mut |_, _| {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            change(&w, true);
        }
        true
    })
    .unwrap();
    assert!(calls.get() >= 2);
    let s = encryption::status(&w.r().meta).unwrap();
    assert_eq!(s.leak.unwrap().snapshots_left, ["a"]);
    settle(&w);
    settle(&w);
    let s = encryption::status(&w.r().meta).unwrap();
    assert_eq!(s.leak, None);
    let from = sources(&[w.location_dir("a")]);
    let target = w.dir.path().join("got.db");
    let with = Unlock {
        dir: None,
        given: vec![old],
    };
    assert!(snapshot::recover(&from, None, None, &target, &with).is_err());
}

/// 正在取快照时换了主密钥：那份是旧主密钥锁着的，放好之前就不能说旧的没有用了。
#[test]
fn a_snapshot_under_way_while_the_master_key_changes_still_needs_the_old_one() {
    let mut w = World::new(1);
    w.master();
    w.add("a", true);
    w.write(1, 5000);
    let calls = std::cell::Cell::new(0);
    snapshot::take(&w.r().layer, &mut |_, _| {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            change(&w, false);
            let need = encryption::old_master_use(&w.r().meta).unwrap();
            assert_eq!(
                need.locations,
                [("a".to_string(), vec![encryption::StillOld::Snapshot])]
            );
        }
        true
    })
    .unwrap();
    assert!(calls.get() >= 2);
    assert!(!encryption::old_master_use(&w.r().meta).unwrap().is_none());
    take(&w);
    assert!(encryption::old_master_use(&w.r().meta).unwrap().is_none());
}

/// 启用加密时没有接上的存储位置，上面没有加密的旧快照列得出来；接上之后不靠定期快照也会换掉。
#[test]
fn old_plain_snapshots_are_listed_and_replaced_once_the_location_is_back() {
    let mut w = World::new(1);
    w.add("a", false);
    w.add("b", false);
    w.write(1, 5000);
    take(&w);
    let away = w.dir.path().join("away");
    w.stop();
    super::plug::rename(w.location_dir("b"), &away).unwrap();
    w.start();
    snapshot::set_every(&w.r().meta, Some(snapshot::Every::parse("off").unwrap())).unwrap();
    w.master();
    encryption::set_encrypted(&w.r().layer, "a", true).unwrap();
    settle(&w);
    assert!(w.status("b").plain_snapshots && !w.status("a").plain_snapshots);
    assert_eq!(snapshot::due_at(&w.r().layer).unwrap(), None);
    w.stop();
    super::plug::rename(&away, w.location_dir("b")).unwrap();
    w.start();
    assert_eq!(snapshot::due_at(&w.r().layer).unwrap(), Some(0));
    take(&w);
    assert!(!w.status("b").plain_snapshots);
    assert_eq!(snapshot::due_at(&w.r().layer).unwrap(), None);
    let plain = |p: &std::path::PathBuf| p.to_string_lossy().ends_with(".db.zst");
    assert!(!files(&w.location_dir("b")).iter().any(plain));
}

/// 快照的名字谁都改得了：把旧的一份改成更大的序号，不会当成最新的。没有加密的放在加密的旁边，不悄悄用。
#[test]
fn a_renamed_or_plain_snapshot_is_not_taken_for_the_newest() {
    let mut w = World::new(1);
    let m = w.master();
    w.add("a", true);
    w.write(1, 5000);
    take(&w);
    let snap = |w: &World| -> std::path::PathBuf {
        let all = files(&w.location_dir("a"));
        let is = |p: &&std::path::PathBuf| p.to_string_lossy().ends_with(".db.zst.enc");
        all.iter().rfind(is).unwrap().clone()
    };
    let first = snap(&w);
    w.write(2, 5000);
    take(&w);
    let real = snap(&w);
    let parsed = |p: &Path| {
        snapshot::SnapshotName::parse(&p.file_name().unwrap().to_string_lossy()).unwrap()
    };
    let forged = snapshot::SnapshotName {
        seq: 99,
        at_ms: parsed(&real).at_ms + 1000,
        ..parsed(&first)
    };
    std::fs::copy(&first, first.with_file_name(forged.format())).unwrap();
    let from = sources(&[w.location_dir("a")]);
    let with = Unlock {
        dir: None,
        given: vec![m],
    };
    let target = w.dir.path().join("got.db");
    let got = snapshot::recover(&from, None, None, &target, &with).unwrap();
    assert_eq!(got.name, parsed(&real));
    assert!(got.skipped.iter().any(|(n, ..)| *n == forged.format()));
    std::fs::remove_file(&target).unwrap();
    // 停用之后的快照不加密：旁边还有加密过的，要用户指定。
    encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
    settle(&w);
    settle(&w);
    std::fs::remove_file(first.with_file_name(forged.format())).unwrap();
    let e = snapshot::recover(&from, None, None, &target, &with).unwrap_err();
    assert!(e.to_string().contains("--snapshot"), "{e}");
    assert!(!target.exists());
    let (by_fs, _) = snapshot::scan(&from);
    let newest = by_fs.values().next().unwrap()[0].name.format();
    assert!(newest.ends_with(".db.zst"));
    snapshot::recover(&from, None, Some(&newest), &target, &with).unwrap();
}

/// 说是泄露了、又另做一把：等着换上的总是最新的那把，跳过去的不会之后又冒出来。
#[test]
fn a_prepared_master_key_that_was_passed_over_is_never_offered_again() {
    let mut w = World::new(1);
    w.master();
    w.add("a", true);
    let meta = &w.r().meta;
    let unused = keys::prepare_master(meta, false).unwrap();
    confirm(meta, unused);
    let fresh = keys::prepare_master(meta, true).unwrap();
    assert_ne!(unused, fresh);
    confirm(meta, fresh);
    encryption::change_master(&w.r().layer, true).unwrap();
    let s = keys::master_status(meta).unwrap();
    assert_eq!((s.current.unwrap().id, s.pending), (fresh, None));
}

/// 泄露了、换掉的主密钥又从备份导入：不会又成为当前的；它和它锁过的都由新的锁着。
#[test]
fn a_leaked_master_key_that_is_imported_again_does_not_become_current() {
    let mut w = World::new(1);
    let old = w.master();
    w.add("a", true);
    let all: Files = vec![w.write(1, 5000)];
    let backup = w.dir.path().join("old.db");
    w.r().meta.backup_to(&backup).unwrap();
    let new = change(&w, true);
    settle(&w);
    settle(&w);
    // 恢复的机器上只有新的，存储位置还没有接上；用户照旧的提示导入了泄露的那把。
    restore_db(&mut w, &backup);
    let away = w.dir.path().join("away");
    super::plug::rename(w.location_dir("a"), &away).unwrap();
    w.start();
    keys::import_master(&w.r().meta, &keys::text(&old)).unwrap();
    w.stop();
    super::plug::rename(&away, w.location_dir("a")).unwrap();
    w.start();
    w.assert_reads(&all);
    w.assert_check_is_clean();
    settle(&w);
    let s = keys::master_status(&w.r().meta).unwrap();
    assert_eq!((s.current.unwrap().id, s.pending), (new.master_id(), None));
    let id = old.master_id().to_string();
    for f in key_files(&w, "a") {
        let t = std::fs::read_to_string(f).unwrap();
        assert!(t.contains(&format!("\"id\":\"{id}\"")));
        assert!(!t.contains(&format!("\"locked_by\":\"{id}\"")));
    }
}

/// 移除了的存储位置的密钥留着，不让快照一直加密；序号大得离谱的名字不当作密钥文件。
#[test]
fn the_keys_of_a_removed_location_stay_and_do_not_keep_encryption_on() {
    let mut w = World::new(1);
    w.master();
    let loc = w.add("a", true);
    let meta = &w.r().meta;
    let fs = keys::fs_bytes(meta).unwrap();
    for bad in ["18446744073709551615", "9223372036854775808"] {
        let name = format!("key-{}-{loc}-{bad}.json", crate::util::hex(&fs));
        assert!(keys::file::parse_name(&name).is_none());
        let beside = key_files(&w, "a").pop().unwrap().with_file_name(name);
        std::fs::write(beside, b"x").unwrap();
    }
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    crate::locations::remove(meta, "a", true).unwrap();
    let left: i64 = meta
        .with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM data_key WHERE location_id=?1",
                [loc.0.as_slice()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(left, 2);
    assert!(!encryption::status(meta).unwrap().snapshots_encrypted);
    w.add("b", false);
    change(&w, true);
    settle(&w);
    let s = encryption::status(&w.r().meta).unwrap();
    assert_eq!(s.leak, None, "{s:?}");
}
