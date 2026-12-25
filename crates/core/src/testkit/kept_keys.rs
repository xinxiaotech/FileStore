//! 密钥只退役，不销毁：不管做了什么，元数据库和密钥文件里的密钥只多不少；盘和元数据库哪一边是旧的，都
//! 读得到两边都有的内容。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::encryption::World;
use super::recovered_keys::{
    Files, assert_no_key_is_gone, change, copy_dir, key_files, put_files, restore_db, settle, take,
    take_files,
};
use crate::encryption;
use crate::keys::{self, Secret};
use crate::snapshot::{self, Unlock};

/// 元数据库和各存储位置的密钥文件里全部密钥（主密钥和数据密钥）的编号。
fn all_keys(w: &World, names: &[&str]) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = w
        .r()
        .meta
        .with(|c| {
            let mut st =
                c.prepare("SELECT key_id FROM data_key UNION SELECT key_id FROM master_key")?;
            let ids = st.query_map([], |r| keys::key_at(r, 0))?;
            Ok(ids.map(|k| k.unwrap().to_string()).collect())
        })
        .unwrap();
    for f in names.iter().flat_map(|n| key_files(w, n)) {
        let text = std::fs::read_to_string(f).unwrap_or_default();
        for part in text.split("\"id\":\"").skip(1) {
            out.insert(part[..32].to_string());
        }
    }
    out
}

/// 原样换掉元数据库，不经过恢复：像用户自己把旧文件拷回来。
pub(super) fn swap_db(w: &mut World, from: &Path) {
    w.stop();
    for s in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{s}", w.db().display()));
    }
    std::fs::copy(from, w.db()).unwrap();
}

fn swap_disk(w: &mut World, name: &str, from: &Path) {
    w.stop();
    copy_dir(from, &w.location_dir(name));
}

fn save_disk(w: &mut World, name: &str, what: &str) -> PathBuf {
    let to = w.dir.path().join(what);
    w.stop();
    copy_dir(&w.location_dir(name), &to);
    w.start();
    to
}

fn save_db(w: &World, what: &str) -> PathBuf {
    let to = w.dir.path().join(what);
    w.r().meta.backup_to(&to).unwrap();
    to
}

fn new_machine(w: &mut World, given: &[&Secret]) {
    w.stop();
    let _ = std::fs::remove_dir_all(&w.config);
    w.start();
    for m in given {
        keys::import_master(&w.r().meta, &keys::text(m)).unwrap();
    }
    w.start();
}

#[track_caller]
fn assert_attached(w: &World) {
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
}

fn one(encrypt: bool) -> (World, Secret) {
    let mut w = World::new(1);
    let m = w.master();
    w.add("a", encrypt);
    (w, m)
}

/// 随便什么操作的顺序：密钥只多不少。换掉元数据库、盘的那一下是用户换的，从换过之后接着数。
#[test]
fn whatever_is_done_the_known_keys_never_shrink() {
    const NAMES: [&str; 2] = ["a", "b"];
    for seed in 0..12u64 {
        let mut w = World::new(1);
        w.master();
        w.add("a", true);
        w.add("b", seed % 2 == 0);
        let mut x = seed + 1;
        let mut next = |n: u64| {
            x = x
                .wrapping_mul(0x5851_F42D_4C95_7F2D)
                .wrapping_add(0x1405_7B7E_F767_814F);
            (x >> 33) % n
        };
        let mut done = Vec::new();
        let mut saved: Vec<PathBuf> = vec![save_db(&w, "db-start")];
        let mut disks = vec![("a", save_disk(&mut w, "a", "disk-start"))];
        let mut known = all_keys(&w, &NAMES);
        for i in 0..30 {
            let op = next(14);
            done.push(op);
            let name = NAMES[next(2) as usize];
            // 换存储位置、重新启动之前不能还拿着它。
            let layer = (op != 11).then(|| w.r().layer.clone());
            let l = || layer.as_ref().unwrap();
            match op {
                0 => drop(encryption::set_encrypted(l(), name, next(2) == 0)),
                1 | 2 => drop(encryption::change_data_key(l(), name)),
                3 => drop(change(&w, false)),
                4 => drop(change(&w, true)),
                5 | 6 => settle(&w),
                7 => drop(w.reclaim()),
                8 => drop(l().check()),
                9 => drop(encryption::upkeep(l())),
                10 => saved.push(save_db(&w, &format!("db-{i}"))),
                11 => {
                    let d = save_disk(&mut w, name, &format!("disk-{i}"));
                    disks.push((name, d));
                }
                _ => {
                    w.write(i as u8, 3000);
                }
            }
            drop(layer);
            let swap = next(12);
            if swap < 3 {
                match swap {
                    0 => {
                        let from = saved[next(saved.len() as u64) as usize].clone();
                        restore_db(&mut w, &from);
                    }
                    1 => {
                        let from = saved[next(saved.len() as u64) as usize].clone();
                        swap_db(&mut w, &from);
                    }
                    _ => {
                        let (n, from) = disks[next(disks.len() as u64) as usize].clone();
                        swap_disk(&mut w, n, &from);
                    }
                }
                // 换过之后、打开之前两边有的。
                let on = w.open_meta();
                known = on
                    .with(|c| {
                        let mut st = c.prepare(
                            "SELECT key_id FROM data_key UNION SELECT key_id FROM master_key",
                        )?;
                        let ids = st.query_map([], |r| keys::key_at(r, 0))?;
                        Ok(ids.map(|k| k.unwrap().to_string()).collect())
                    })
                    .unwrap();
                drop(on);
                for f in NAMES.iter().flat_map(|n| key_files(&w, n)) {
                    let text = std::fs::read_to_string(f).unwrap();
                    known.extend(text.split("\"id\":\"").skip(1).map(|p| p[..32].to_string()));
                }
                w.start();
                assert!(
                    w.r().problems.is_empty(),
                    "{seed} {done:?}：{:?}",
                    w.r().problems
                );
            }
            let now = all_keys(&w, &NAMES);
            let gone: Vec<_> = known.difference(&now).collect();
            assert!(gone.is_empty(), "{seed} 第 {i} 步 {done:?}：没了 {gone:?}");
            known = now;
        }
    }
}

/// 盘换回怀疑泄露、换完主密钥之前的拷贝：接得上，读得到，密钥都在。
#[test]
fn a_disk_from_before_a_finished_leak_is_read_as_before() {
    let (mut w, _) = one(true);
    let all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
    let image = save_disk(&mut w, "a", "image");
    change(&w, true);
    settle(&w);
    settle(&w);
    assert_eq!(encryption::status(&w.r().meta).unwrap().leak, None);
    swap_disk(&mut w, "a", &image);
    w.start();
    assert_attached(&w);
    w.assert_reads(&all);
    assert!(w.status("a").unchecked);
    settle(&w);
    assert_no_key_is_gone(&w, "a", "换回以前的拷贝");
    w.assert_check_is_clean();
    settle(&w);
    w.assert_reads(&all);
    assert_eq!(w.status("a").left_count, 0);
}

/// 两段历史写到了同一个序号：对方的密钥照样收下，先查过再动那里的东西。
#[test]
fn a_key_file_of_another_history_with_the_same_number_is_taken_in() {
    let (mut w, _) = one(true);
    let all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
    let db = save_db(&w, "start.db");
    let start = save_disk(&mut w, "a", "start");
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    settle(&w);
    let other = save_disk(&mut w, "a", "other");
    swap_db(&mut w, &db);
    swap_disk(&mut w, "a", &start);
    w.start();
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    settle(&w);
    let seq = |w: &World| {
        let f = key_files(w, "a").pop().unwrap();
        f.file_name().unwrap().to_string_lossy().to_string()
    };
    let here = seq(&w);
    let before = all_keys(&w, &["a"]);
    swap_disk(&mut w, "a", &other);
    assert_eq!(seq(&w), here, "序号要一样才说明得了什么");
    w.start();
    assert_attached(&w);
    w.assert_reads(&all);
    assert!(w.status("a").unchecked);
    settle(&w);
    assert!(all_keys(&w, &["a"]).is_superset(&before));
    assert_no_key_is_gone(&w, "a", "两段历史");
    w.assert_check_is_clean();
    settle(&w);
    w.assert_reads(&all);
}

/// 停用加密之后恢复换主密钥之前的备份，存储位置上的密钥文件没了，旧主密钥也找不到了：盘上全是没有加密的，
/// 不能因为一把没有东西用的密钥就不让接入。
#[test]
fn a_key_nothing_needs_does_not_keep_a_location_out() {
    for encrypted_in_backup in [false, true] {
        let (mut w, _) = one(true);
        let all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
        let mut old = save_db(&w, "encrypted.db");
        encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
        if !encrypted_in_backup {
            // 停用了、副本还没有重写。
            old = save_db(&w, "off.db");
        }
        settle(&w);
        change(&w, false);
        settle(&w);
        restore_db(&mut w, &old);
        for f in key_files(&w, "a") {
            std::fs::remove_file(f).unwrap();
        }
        new_machine(&mut w, &[]);
        if encrypted_in_backup {
            // 写入用的那把打不开，不能接入：说得出怎么办，照着做就行。
            let why = w.r().problems[0].1.clone();
            assert!(why.text.contains("停用"), "{why:?}");
            encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
            w.start();
        }
        assert_attached(&w);
        w.assert_reads(&all);
        w.assert_check_is_clean();
        w.assert_reads(&all);
    }
}

/// 元数据库说的那份坏了，另一把密钥的名字下有好的：读那一份。
#[test]
fn a_good_copy_under_another_key_is_read_when_the_recorded_one_is_damaged() {
    for encrypted_before in [false, true] {
        let (mut w, _) = one(encrypted_before);
        let all: Files = (0..2).map(|i| w.write(i, 9000)).collect();
        let old = save_db(&w, "old.db");
        let recorded = w.object_files("a");
        match encrypted_before {
            true => encryption::change_data_key(&w.r().layer, "a").unwrap(),
            false => drop(encryption::set_encrypted(&w.r().layer, "a", true).unwrap()),
        }
        w.rewrite();
        restore_db(&mut w, &old);
        for f in &recorded {
            let mut b = std::fs::read(f).unwrap();
            let at = b.len() / 2;
            b[at] ^= 1;
            std::fs::write(f, b).unwrap();
        }
        w.start();
        assert_attached(&w);
        w.assert_reads(&all);
        w.assert_check_is_clean();
        w.assert_reads(&all);
    }
}

/// 盘换成了启用加密之前的拷贝：没有加密的好副本照样读，查过之后重写成加密的，不说丢了。
#[test]
fn a_disk_from_before_encryption_is_read_and_encrypted_again() {
    let (mut w, _) = one(false);
    let all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
    let image = save_disk(&mut w, "a", "image");
    encryption::set_encrypted(&w.r().layer, "a", true).unwrap();
    settle(&w);
    swap_disk(&mut w, "a", &image);
    w.start();
    assert_attached(&w);
    assert!(w.status("a").unchecked);
    w.assert_reads(&all);
    let r = w.r().layer.check().unwrap();
    assert!(r.missing.is_empty() && r.lost.is_empty(), "{r:?}");
    settle(&w);
    settle(&w);
    assert!(!super::encryption::found_in(
        &w.location_dir("a").join("object"),
        super::encryption::PLAINTEXT
    ));
    let s = w.status("a");
    assert!(!s.unchecked && s.left_count == 0, "{s:?}");
    w.assert_reads(&all);
}

/// 换了主密钥，存储位置上该删的旧快照没有删掉：旧主密钥还要留着，也还可能有没有加密的。
#[test]
fn a_snapshot_that_could_not_be_deleted_still_needs_the_old_master_key() {
    let (w, _) = one(true);
    w.write(1, 5000);
    take(&w);
    change(&w, false);
    settle(&w);
    assert!(encryption::old_master_use(&w.r().meta).unwrap().is_none());
    let key = format!("snapshot_at.{}", w.status("a").id);
    let now = w.r().meta.get_param(&key).unwrap().unwrap();
    let left = format!("{now} leftover");
    w.r().meta.put_param(&key, Some(&left)).unwrap();
    let need = encryption::old_master_use(&w.r().meta).unwrap();
    assert_eq!(
        need.locations,
        [("a".to_string(), vec![encryption::StillOld::Snapshot])]
    );
    assert!(w.status("a").plain_snapshots);
}

/// 被隔离的副本读不出来：说不准它是什么，不算查过了。
#[test]
fn a_quarantined_copy_that_cannot_be_read_keeps_the_location_unchecked() {
    let (mut w, _) = one(true);
    w.write(1, 3000);
    let old = save_db(&w, "old.db");
    restore_db(&mut w, &old);
    w.start();
    let f = w.object_files("a").pop().unwrap();
    std::fs::remove_file(&f).unwrap();
    std::fs::create_dir(&f).unwrap();
    let meta = &w.r().meta;
    meta.with(|c| Ok(c.execute("UPDATE replica SET quarantined_at=1", [])?))
        .unwrap();
    let r = w.r().layer.check().unwrap();
    assert!(!r.cancelled, "{r:?}");
    assert!(w.status("a").unchecked);
    assert!(w.r().layer.recovery_hold().unwrap().is_some());
}

/// 名字像密钥文件、序号到了头的东西：不跟着它往下排。
#[test]
fn a_file_numbered_at_the_very_end_does_not_break_the_numbering() {
    let (mut w, _) = one(true);
    let all: Files = vec![w.write(1, 5000)];
    let file = key_files(&w, "a").pop().unwrap();
    let name = file.file_name().unwrap().to_string_lossy().to_string();
    let end = format!("{}-{}.json", name.rsplit_once('-').unwrap().0, 1u64 << 53);
    let junk = file.with_file_name(&end);
    std::fs::write(&junk, b"junk").unwrap();
    let e = encryption::change_data_key(&w.r().layer, "a").unwrap_err();
    assert!(e.to_string().contains(&end), "{e}");
    let numbers = |w: &World| -> Vec<Option<u64>> {
        let name = |f: &PathBuf| f.file_name().unwrap().to_string_lossy().to_string();
        let seq = |f: &PathBuf| keys::file::parse_name(&name(f)).map(|n| n.2);
        key_files(w, "a").iter().map(seq).collect()
    };
    assert!(numbers(&w).iter().all(Option::is_some));
    assert!(junk.exists());
    std::fs::remove_file(&junk).unwrap();
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    assert!(numbers(&w).iter().all(|n| n.is_some_and(|n| n < 10)));
    w.start();
    assert_attached(&w);
    w.assert_reads(&all);
}

/// 还没有查过的存储位置，记录说它是空的也不能就这么移除。
#[test]
fn a_location_that_was_not_checked_is_only_removed_by_force() {
    let (mut w, _) = one(true);
    let old = save_db(&w, "old.db");
    w.write(1, 3000);
    restore_db(&mut w, &old);
    w.stop();
    let away = w.dir.path().join("away");
    super::plug::rename(w.location_dir("a"), &away).unwrap();
    w.start();
    w.r().layer.check().unwrap();
    crate::recovery::release(&w.r().meta).unwrap();
    let meta = &w.r().meta;
    crate::locations::set_desired(meta, "a", crate::placement::DesiredState::Offline).unwrap();
    let e = crate::locations::remove(meta, "a", false).unwrap_err();
    assert!(e.to_string().contains("查过"), "{e}");
    crate::locations::remove(meta, "a", true).unwrap();
}

/// 还没有查过时盘又换了一次：换之前核对过的不算数，要重新读。
#[test]
fn what_was_read_before_the_disk_changed_again_is_read_again() {
    let (mut w, _) = one(true);
    w.write(1, 9000);
    let image = save_disk(&mut w, "a", "image");
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    let db = save_db(&w, "db");
    let since = |w: &World| {
        let all = crate::unchecked::all(&w.r().meta).unwrap();
        all.first().map(|u| u.since_ms)
    };
    restore_db(&mut w, &db);
    w.start();
    let first = since(&w).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    swap_disk(&mut w, "a", &image);
    w.start();
    let second = since(&w).unwrap();
    assert!(second > first);
    // 没有再换时不重新算起。
    std::thread::sleep(std::time::Duration::from_millis(5));
    w.start();
    assert_eq!(since(&w), Some(second));
}

/// 停用之后密钥文件留着：以前的备份、拷贝还要靠它打开。
#[test]
fn the_key_file_stays_when_encryption_is_turned_off() {
    let (mut w, _) = one(true);
    let all: Files = vec![w.write(1, 9000)];
    let old = save_db(&w, "old.db");
    let image = save_disk(&mut w, "a", "image");
    encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
    settle(&w);
    settle(&w);
    assert_eq!(key_files(&w, "a").len(), 1);
    // 停用之后没有存储位置加密：快照不加密，也不再说还有没换完的。
    let s = encryption::status(&w.r().meta).unwrap();
    assert!(!s.snapshots_encrypted && !s.locations[0].plain_snapshots);
    // 又换了主密钥，只有新的那把：旧的没有加密的备份、旧的盘都还打得开。
    let new = change(&w, false);
    settle(&w);
    let last = save_disk(&mut w, "a", "last");
    for disk in [&last, &image] {
        restore_db(&mut w, &old);
        swap_disk(&mut w, "a", disk);
        if disk == &image {
            // 这块盘上的密钥文件还是旧主密钥锁着的：先接过新的那块。
            swap_disk(&mut w, "a", &last);
            new_machine(&mut w, &[&new]);
            assert_attached(&w);
            swap_disk(&mut w, "a", disk);
            w.start();
        } else {
            new_machine(&mut w, &[&new]);
        }
        assert_attached(&w);
        w.assert_reads(&all);
        w.assert_check_is_clean();
    }
}

/// 说旧主密钥不要了，就真的不要：每个阶段做的不加密的备份，恢复之后只有新的那把也打得开；加密的备份列在
/// 还要旧的那把的里面。
#[test]
fn when_the_old_master_key_is_said_to_go_the_new_one_opens_everything() {
    for leaked in [false, true] {
        let mut w = World::new(1);
        let old = w.master();
        w.add("a", true);
        w.add("b", false);
        let all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
        take(&w);
        let plain = w.dir.path().join("plain.db");
        let sealed = w.dir.path().join("sealed");
        assert!(!snapshot::backup(&w.r().meta, &plain, true).unwrap());
        assert!(snapshot::backup(&w.r().meta, &sealed, false).unwrap());
        let new = change(&w, leaked);
        settle(&w);
        settle(&w);
        let need = encryption::old_master_use(&w.r().meta).unwrap();
        assert!(need.locations.is_empty(), "{need:?}");
        assert_eq!(need.backups.unwrap().last_name, "sealed");
        // 又做了一份新的，旧的那份还是只有旧的打得开。
        let again = w.dir.path().join("again");
        snapshot::backup(&w.r().meta, &again, false).unwrap();
        let need = encryption::old_master_use(&w.r().meta).unwrap();
        assert_eq!(need.backups.map(|b| b.count), Some(1));
        let with = |s: &Secret| Unlock {
            dir: None,
            given: vec![s.clone()],
        };
        assert!(snapshot::check_backup(&sealed, &sealed, &with(&new)).is_err());
        snapshot::check_backup(&sealed, &sealed, &with(&old)).unwrap();
        for name in ["a", "b"] {
            let target = w.dir.path().join("from-snapshot.db");
            let from = super::encryption::sources(&[w.location_dir(name)]);
            snapshot::recover(&from, None, None, &target, &with(&new)).unwrap();
            std::fs::remove_file(target).unwrap();
        }
        restore_db(&mut w, &plain);
        // 没有主密钥时说的是要新的那把。
        new_machine(&mut w, &[]);
        let id = new.master_id();
        assert!(
            w.r().meta.wanted_masters().contains(&id),
            "{:?}",
            w.r().problems
        );
        new_machine(&mut w, &[]);
        keys::import_master(&w.r().meta, &keys::text(&new)).unwrap();
        w.start();
        assert_attached(&w);
        w.assert_reads(&all);
        w.assert_check_is_clean();
        let s = keys::master_status(&w.r().meta).unwrap();
        assert_eq!((s.current.unwrap().id, s.pending), (id, None));
    }
}

/// 两个存储位置停在不同的阶段，元数据库又是另一个阶段的：两边都有的都读得到，密钥一把不少。
#[test]
fn two_locations_and_the_database_from_three_different_times_lose_nothing() {
    const NAMES: [&str; 2] = ["a", "b"];
    let mut w = World::new(1);
    w.master();
    w.add("a", true);
    w.add("b", true);
    let mut all: Files = Vec::new();
    let mut counts = Vec::new();
    let at = |w: &World, i: usize, what: &str| w.dir.path().join(format!("at-{i}-{what}"));
    const N: usize = 5;
    for i in 0..N {
        let l = w.r().layer.clone();
        match i {
            0 => {}
            1 => encryption::change_data_key(&l, "a").unwrap(),
            2 => drop(change(&w, true)),
            3 => drop(encryption::set_encrypted(&l, "a", false).unwrap()),
            _ => drop(change(&w, false)),
        }
        drop(l);
        settle(&w);
        settle(&w);
        all.push(w.write(i as u8, 9000));
        counts.push(all.len());
        w.r().meta.backup_to(&at(&w, i, "db")).unwrap();
        w.stop();
        for n in NAMES {
            copy_dir(&w.location_dir(n), &at(&w, i, n));
        }
        w.start();
    }
    for db in 0..N {
        for a in 0..N {
            for b in 0..N {
                {
                    // 两种换法轮着来：恢复的，和直接把旧文件拷回来的。
                    let restored = (db + a + b) % 2 == 0;
                    let what = format!("元数据库 {db}，a {a}，b {b}，恢复的 {restored}");
                    let from = at(&w, db, "db");
                    match restored {
                        true => restore_db(&mut w, &from),
                        false => swap_db(&mut w, &from),
                    }
                    for (n, i) in [("a", a), ("b", b)] {
                        let from = at(&w, i, n);
                        swap_disk(&mut w, n, &from);
                    }
                    w.start();
                    assert!(w.r().problems.is_empty(), "{what}：{:?}", w.r().problems);
                    // 哪个阶段的文件都在 a 或 b 上；三边都到了那时候的一定读得到。
                    let known: Files = all[..counts[db.min(a).min(b)]].to_vec();
                    let before = all_keys(&w, &NAMES);
                    w.assert_reads(&known);
                    settle(&w);
                    w.assert_reads(&known);
                    w.r().layer.check().unwrap();
                    settle(&w);
                    settle(&w);
                    w.assert_reads(&known);
                    assert!(all_keys(&w, &NAMES).is_superset(&before), "{what}");
                    for n in NAMES {
                        assert_no_key_is_gone(&w, n, &what);
                    }
                    w.start();
                    assert!(w.r().problems.is_empty(), "{what}：{:?}", w.r().problems);
                    w.assert_reads(&known);
                }
            }
        }
    }
}

/// 泄露了的那把又导入回来，元数据库是启用加密之前的：不会成为等着用的。
#[test]
fn an_imported_master_key_is_never_the_next_one() {
    let mut w = World::new(1);
    w.add("a", false);
    let before = save_db(&w, "before.db");
    let old = w.master();
    encryption::set_encrypted(&w.r().layer, "a", true).unwrap();
    let new = change(&w, true);
    settle(&w);
    settle(&w);
    new_machine(&mut w, &[&new, &old]);
    restore_db(&mut w, &before);
    let away = w.dir.path().join("away");
    super::plug::rename(w.location_dir("a"), &away).unwrap();
    w.start();
    let s = keys::master_status(&w.r().meta).unwrap();
    assert_ne!(s.pending.map(|p| p.id), Some(old.master_id()));
    w.stop();
    super::plug::rename(&away, w.location_dir("a")).unwrap();
    w.start();
    assert_attached(&w);
    let s = keys::master_status(&w.r().meta).unwrap();
    assert_eq!((s.current.unwrap().id, s.pending), (new.master_id(), None));
}

/// 检查期间整个存储位置读不到过、做完时又回来了：没有真的读过它，不算。
#[test]
fn a_location_that_was_away_during_the_check_was_not_read() {
    use super::multi_location::{Multi, copies, lid};
    use crate::storage::{StorageError, memory::Op};
    for (error, read) in [
        (StorageError::Unavailable, false),
        (StorageError::Transient("读不出来".into()), true),
    ] {
        let m = Multi::new(1, copies(1));
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, b"abcdef").unwrap();
        m.flush(id).unwrap();
        let mark = |c: &mut rusqlite::Connection| crate::unchecked::mark(c, lid(0));
        m.meta.with(mark).unwrap();
        m.controls[0].fail_next(Op::Get, error, 1);
        m.layer.check().unwrap();
        let u = crate::unchecked::all(&m.meta).unwrap();
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].read_at_ms.is_some(), read);
        m.layer.check().unwrap();
        assert!(crate::unchecked::all(&m.meta).unwrap().is_empty());
    }
}

/// 密钥文件一直写不进去：做出来、没有放到别处过的密钥不越攒越多，盘也不会看着像换过。
#[test]
fn keys_that_were_never_stored_do_not_pile_up() {
    use super::multi_location::{Multi, copies, lid};
    use crate::storage::{StorageError, memory::Op};
    let m = Multi::new(1, copies(1));
    let dir = tempfile::tempdir().unwrap();
    m.meta.keep_master_keys_in(dir.path().into());
    let id = keys::prepare_master(&m.meta, false).unwrap();
    super::encryption::confirm(&m.meta, id);
    encryption::set_encrypted(&m.layer, "loc0", true).unwrap();
    let count = || {
        m.meta
            .with(|c| Ok(keys::data_keys(c, lid(0))?.len()))
            .unwrap()
    };
    assert_eq!(count(), 1);
    for _ in 0..3 {
        m.controls[0].fail_next(Op::PutSnapshot, StorageError::NoSpace, 1);
        encryption::change_data_key(&m.layer, "loc0").unwrap_err();
        assert_eq!(count(), 1);
    }
    assert!(encryption::upkeep(&m.layer).is_empty());
    assert!(!encryption::status(&m.meta).unwrap().locations[0].unchecked);
    encryption::change_data_key(&m.layer, "loc0").unwrap();
    assert_eq!(count(), 2);
}

/// 打不开的密钥文件不悄悄跳过：列出来，直到用户拿走它。
#[test]
fn a_key_file_that_does_not_open_is_told_until_it_is_taken_away() {
    let (mut w, _) = one(true);
    let all: Files = vec![w.write(1, 5000)];
    w.stop();
    let bad = key_files(&w, "a").pop().unwrap();
    std::fs::write(&bad, b"bad").unwrap();
    let name = bad.file_name().unwrap().to_string_lossy().to_string();
    for _ in 0..2 {
        w.start();
        assert_attached(&w);
        let told = w.status("a").unopened;
        assert!(told.len() == 1 && told[0].contains(&name), "{told:?}");
        settle(&w);
        assert!(bad.exists());
        assert_eq!(key_files(&w, "a").len(), 2);
    }
    w.assert_reads(&all);
    std::fs::remove_file(&bad).unwrap();
    w.start();
    assert!(w.status("a").unopened.is_empty());
}

/// 把盘拿走，或者放回来。
pub(super) fn move_away(w: &mut World, name: &str) {
    w.stop();
    super::plug::rename(
        w.location_dir(name),
        w.location_dir(&format!("{name}.away")),
    )
    .unwrap();
}

pub(super) fn put_back(w: &mut World, name: &str) {
    w.stop();
    super::plug::rename(
        w.location_dir(&format!("{name}.away")),
        w.location_dir(name),
    )
    .unwrap();
}

/// 一份副本读得出来的 blob 有几个。
pub(super) fn readable(w: &World, all: &Files) -> usize {
    let read = |id| w.r().layer.read_at(id, 0, u64::MAX);
    all.iter()
        .filter(|(id, d)| read(*id).is_ok_and(|got| got == *d))
        .count()
}

/// 重写到一半时的盘的拷贝又换了回来，密钥文件看不出来：新的不在，旧的就不删，查过之后照旧用旧的。
#[test]
fn a_disk_from_the_middle_of_a_rewrite_keeps_the_old_files() {
    for encrypted_before in [true, false] {
        let (mut w, _) = one(encrypted_before);
        let all: Files = (0..4).map(|i| w.write(i, 3000)).collect();
        match encrypted_before {
            true => encryption::change_data_key(&w.r().layer, "a").unwrap(),
            false => drop(encryption::set_encrypted(&w.r().layer, "a", true).unwrap()),
        }
        let some = |n| {
            move |l: &crate::data::DataLayer| {
                l.rewrite_copies_with(&mut |done, _| done < n).unwrap();
            }
        };
        some(1)(&w.r().layer);
        let image = save_disk(&mut w, "a", "image");
        some(2)(&w.r().layer);
        swap_disk(&mut w, "a", &image);
        w.start();
        assert!(!w.status("a").unchecked, "看得出来的话这个测试就没有意义");
        w.reclaim();
        assert!(w.status("a").unchecked);
        assert_eq!(readable(&w, &all), 4, "以前加密 {encrypted_before}");
        w.assert_check_is_clean();
        settle(&w);
        settle(&w);
        w.assert_reads(&all);
        w.assert_check_is_clean();
        let s = w.status("a");
        assert!(!s.unchecked && s.left_count == 0, "{s:?}");
        w.assert_one_file_per_copy("a");
    }
}

/// 副本搬到了另一块盘，那块盘又换回搬之前的拷贝：原来那份还没有删，就留着，查过之后又算数。
#[test]
fn a_moved_copy_stays_when_the_disk_it_went_to_is_put_back() {
    let mut w = World::new(1);
    w.add("a", false);
    let all: Files = (0..3).map(|i| w.write(i, 3000)).collect();
    w.add("b", false);
    let image = save_disk(&mut w, "b", "image");
    let meta = w.r().meta.clone();
    crate::locations::set_desired(&meta, "a", crate::placement::DesiredState::Drained).unwrap();
    w.start();
    w.r().layer.reconcile().unwrap();
    w.r().layer.wait_background_writes();
    w.r().layer.reconcile().unwrap();
    let on = |w: &World, n: &str| {
        let sql =
            "SELECT COUNT(*) FROM replica r JOIN location l USING(location_id) WHERE l.name=?1";
        w.r()
            .meta
            .with(|c| Ok(c.query_row(sql, [n], |r| r.get::<_, i64>(0))?))
            .unwrap()
    };
    assert_eq!(on(&w, "a"), 0, "都搬走了");
    drop(meta);
    swap_disk(&mut w, "b", &image);
    w.clock.advance(std::time::Duration::from_secs(1));
    w.start();
    w.reclaim();
    assert!(w.status("b").unchecked);
    let r = w.r().layer.check().unwrap();
    assert!(r.lost.is_empty() && r.refound.len() >= 3, "{r:?}");
    w.assert_reads(&all);
    w.reclaim();
    w.assert_reads(&all);
}

/// 没有换过盘时，搬走、重写之后旧的照常删掉，不多留。
#[test]
fn an_old_file_that_is_not_needed_goes_as_before() {
    let (w, _) = one(true);
    let all: Files = (0..3).map(|i| w.write(i, 3000)).collect();
    let old = w.object_files("a");
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    w.rewrite();
    // 一份旧的坏了也照样删。
    std::fs::write(&old[0], b"bad").unwrap();
    assert_eq!(w.reclaim(), 3);
    w.assert_one_file_per_copy("a");
    // 新旧都坏了：没有什么可留的，不一直留着，也不一遍遍检查。
    let old = w.object_files("a");
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    w.rewrite();
    for f in w.object_files("a") {
        std::fs::write(f, b"bad").unwrap();
    }
    assert_eq!(w.reclaim(), old.len());
    assert!(!w.status("a").unchecked && readable(&w, &all) == 0);
}

/// 重写完、旧的还等着删时做的快照，之后从它恢复：旧的还是会删掉，泄露了的不会一直留着又说换完了。
#[test]
fn files_that_waited_for_deletion_still_go_after_a_restore() {
    let (mut w, _) = one(true);
    let all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
    change(&w, true);
    w.rewrite();
    let db = save_db(&w, "db");
    let waiting = w.object_files("a").len();
    restore_db(&mut w, &db);
    w.start();
    assert_eq!(w.reclaim(), 0, "查过之前不删");
    w.assert_check_is_clean();
    for _ in 0..3 {
        settle(&w);
    }
    assert_eq!(encryption::status(&w.r().meta).unwrap().leak, None);
    assert!(w.object_files("a").len() < waiting);
    w.assert_one_file_per_copy("a");
    w.assert_reads(&all);
}

/// 换主密钥时一块盘不在，换之前的备份又恢复回来：从别的盘知道旧主密钥泄露了，这块盘上的也接着换掉。
#[test]
fn a_location_away_during_the_leak_gets_a_new_key_after_a_restore_too() {
    let mut w = World::new(2);
    let old = w.master();
    w.add("a", true);
    w.add("b", true);
    let all: Files = (0..4).map(|i| w.write(i, 3000)).collect();

    take(&w);
    let db = save_db(&w, "db");
    move_away(&mut w, "b");
    w.start();
    let new = change(&w, true);
    settle(&w);
    restore_db(&mut w, &db);
    w.start();
    // 恢复之后、知道泄露之前。
    let s = encryption::status(&w.r().meta).unwrap();
    assert!(s.leak.is_some());
    w.r().layer.check().unwrap();
    crate::recovery::release(&w.r().meta).unwrap();
    put_back(&mut w, "b");
    w.start();
    assert_attached(&w);
    let bad: BTreeSet<_> = super::recovered_keys::keys_in_use(&w, "b");
    assert!(!bad.is_empty());
    let loc = w.status("b").id;
    let written_with = |w: &World| w.r().meta.with(|c| keys::write_key(c, loc)).unwrap();
    for _ in 0..4 {
        w.r().layer.check().unwrap();
        settle(&w);
    }
    assert!(!bad.contains(&written_with(&w)));
    assert!(super::recovered_keys::keys_in_use(&w, "b").is_disjoint(&bad));
    assert_eq!(encryption::status(&w.r().meta).unwrap().leak, None);
    w.assert_reads(&all);
    assert_ne!(old.master_id(), new.master_id());
}

/// 用一把主密钥写一个密钥文件，放到存储位置上：说写入用的是自己的那把。返回那把的编号。
fn forge(w: &World, name: &str, master: &Secret, newer_by: u64) -> keys::KeyId {
    use crate::keys::{Holds, KeyId, LockedKey, file};
    let last = key_files(w, name).pop().unwrap();
    let text = last.file_name().unwrap().to_string_lossy().to_string();
    let (fs, location, seq) = file::parse_name(&text).unwrap();
    let id = KeyId::random();
    let with = (master.master_id(), master);
    let mine = LockedKey::lock(fs, Holds::Data(location), (id, &Secret::random(), 1), with);
    let f = file::KeyFile {
        fs,
        location,
        seq: seq + newer_by,
        master: master.master_id(),
        write_key: id,
        settled: false,
        data_keys: vec![mine],
        old_masters: Vec::new(),
    };
    let to = last.with_file_name(file::name(fs, location, f.seq));
    std::fs::write(to, f.encode(master)).unwrap();
    id
}

/// 拿着泄露了的主密钥、又能写存储位置的人放一个密钥文件，说写入用他的密钥：不跟着它。元数据库知道旧的泄露
/// 了，或者恢复成还不知道的，都一样。
#[test]
fn a_key_file_made_with_a_leaked_master_key_is_not_followed() {
    for restored in [false, true] {
        let (mut w, old) = one(true);
        let all: Files = (0..4).map(|i| w.write(i, 3000)).collect();
        let db = save_db(&w, "db");
        change(&w, true);
        settle(&w);
        settle(&w);
        assert_eq!(encryption::status(&w.r().meta).unwrap().leak, None);
        match restored {
            true => restore_db(&mut w, &db),
            false => w.stop(),
        }
        let theirs = forge(&w, "a", &old, 3);
        w.start();
        assert_attached(&w);
        let loc = w.status("a").id;
        let writes = w.r().meta.with(|c| keys::write_key(c, loc)).unwrap();
        assert_ne!(writes, theirs, "恢复过 {restored}");
        assert!(encryption::status(&w.r().meta).unwrap().leak.is_some());
        let more = w.write(9, 3000);
        for _ in 0..3 {
            w.r().layer.check().unwrap();
            settle(&w);
        }
        assert!(!super::recovered_keys::keys_in_use(&w, "a").contains(&theirs));
        assert_eq!(encryption::status(&w.r().meta).unwrap().leak, None);
        w.assert_reads(&all);
        w.assert_reads(&[more]);
    }
}

/// 泄露了的主密钥锁着的快照可能是别人造的：恢复时不自己选它，要用户指定。
#[test]
fn a_snapshot_made_with_a_leaked_master_key_is_not_picked_by_itself() {
    let (mut w, old) = one(true);
    w.write(1, 3000);
    take(&w);
    // 拿着旧主密钥的人自己做的：恢复旧的元数据库，把序号排到后面再取一份。
    let db = save_db(&w, "db");
    let before = save_disk(&mut w, "a", "before");
    let new = change(&w, true);
    settle(&w);
    settle(&w);
    let after = save_disk(&mut w, "a", "after");
    swap_disk(&mut w, "a", &before);
    swap_db(&mut w, &db);
    w.start();
    snapshot::raise_seq(&w.r().meta, 100).unwrap();
    w.write(2, 3000);
    take(&w);
    let forged = snapshot_files(&w).pop().unwrap();
    let name = forged.file_name().unwrap().to_string_lossy().to_string();
    let bytes = std::fs::read(&forged).unwrap();
    swap_disk(&mut w, "a", &after);
    std::fs::write(&forged, bytes).unwrap();
    w.stop();
    let from = super::encryption::sources(&[w.location_dir("a")]);
    let target = w.dir.path().join("recovered.db");
    let with = Unlock {
        dir: None,
        given: vec![new.clone(), old.clone()],
    };
    let e = snapshot::recover(&from, None, None, &target, &with).unwrap_err();
    assert!(e.to_string().contains(&name), "{e}");
    assert!(!target.exists());
    // 用户看过、指定它的照办。
    snapshot::recover(&from, None, Some(&name), &target, &with).unwrap();
}

fn snapshot_files(w: &World) -> Vec<PathBuf> {
    let all = super::encryption::files(&w.location_dir("a"));
    let is = |p: &PathBuf| {
        let n = p.file_name().unwrap().to_string_lossy();
        snapshot::SnapshotName::parse(&n).is_some()
    };
    all.into_iter().filter(is).collect()
}

/// 换完之后，用泄露了的数据密钥加密的旧文件又放了回来，现在的那份坏了：内容对就用，用新的密钥重写，坏了的
/// 删掉。
#[test]
fn after_a_finished_leak_a_right_copy_under_a_leaked_key_is_used_and_rewritten() {
    let (mut w, _) = one(true);
    let all: Files = vec![w.write(1, 3000)];
    let kept = take_files(&w, "a");
    change(&w, true);
    settle(&w);
    settle(&w);
    assert_eq!(encryption::status(&w.r().meta).unwrap().leak, None);
    put_files(&take_files(&w, "a"), true);
    put_files(&kept, false);
    w.start();
    assert!(!w.status("a").unchecked);
    w.assert_reads(&all);
    w.assert_check_is_clean();
    settle(&w);
    settle(&w);
    for (f, _) in &kept {
        assert!(!f.exists());
    }
    w.assert_one_file_per_copy("a");
    w.assert_reads(&all);
    w.assert_check_is_clean();
}

/// 平常换过一次主密钥、之后才知道以前的泄露了：更早的快照还是那把锁着的，也换掉。
#[test]
fn learning_of_a_leak_later_replaces_the_older_snapshots_too() {
    let (w, _) = one(true);
    w.write(1, 3000);
    take(&w);
    change(&w, false);
    settle(&w);
    assert!(snapshot_files(&w).len() > 1);
    w.r().meta.with(|c| encryption::begin_leak(c)).unwrap();
    assert!(
        !encryption::status(&w.r().meta)
            .unwrap()
            .leak
            .unwrap()
            .snapshots_left
            .is_empty()
    );
    settle(&w);
    assert_eq!(snapshot_files(&w).len(), 1);
}

/// 几把打不开的密钥里有一把有好的副本（这里是没有加密的）：找得到，不停在第一把打不开的上。
#[test]
fn a_good_copy_is_found_behind_several_keys_that_do_not_open() {
    let (mut w, _) = one(true);
    let all: Files = (0..2).map(|i| w.write(i, 3000)).collect();
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    settle(&w);
    let old = save_db(&w, "old.db");
    encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
    settle(&w);
    restore_db(&mut w, &old);
    for f in key_files(&w, "a") {
        std::fs::remove_file(f).unwrap();
    }
    new_machine(&mut w, &[]);
    encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
    w.start();
    assert_attached(&w);
    w.assert_reads(&all);
    w.assert_check_is_clean();
    assert!(!w.status("a").unchecked);
}

/// 用着泄露了的密钥的副本被隔离着：说得出是它在挡着，删掉它就换得完。
#[test]
fn a_quarantined_copy_under_a_leaked_key_is_named_and_deleting_it_ends_the_leak() {
    let mut w = World::new(2);
    w.master();
    w.add("a", true);
    w.add("b", true);
    let all: Files = vec![w.write(1, 3000)];
    std::fs::write(&w.object_files("a")[0], b"bad").unwrap();
    assert_eq!(w.r().layer.check().unwrap().quarantined_count, 1);
    change(&w, true);
    for _ in 0..3 {
        settle(&w);
    }
    let s = encryption::status(&w.r().meta).unwrap();
    assert_eq!(s.leak.unwrap().waiting_deletion, 0);
    let a = w.status("a");
    assert_eq!((a.leaked, a.leaked_quarantined, a.left_count), (true, 1, 0));
    let l = &w.r().layer;
    assert_eq!(l.quarantined_count().unwrap(), 1);
    l.delete_quarantined(&crate::data::QuarantineSelection::All {
        location: None,
        until: None,
    })
    .unwrap();
    assert_eq!(
        encryption::status(&w.r().meta)
            .unwrap()
            .leak
            .unwrap()
            .waiting_deletion,
        1
    );
    settle(&w);
    settle(&w);
    assert_eq!(encryption::status(&w.r().meta).unwrap().leak, None);
    w.assert_reads(&all);
}

/// 照提示扔掉了旧主密钥的备份，机器和加密的盘又都坏了：剩下的更早的快照靠别的快照开头带着的旧主密钥打开，
/// 恢复出来的元数据库当前的就是它。它要存到这台机器上，不然以后取不了快照，也再用不了加密。
#[test]
fn a_master_key_opened_along_the_way_is_kept_when_the_restored_database_uses_it() {
    let (mut w, old) = one(true);
    w.add("b", false);
    w.write(1, 3000);
    take(&w);
    let on_b = |w: &World| {
        let mut f = super::encryption::files(&w.location_dir("b"));
        f.retain(|p| {
            snapshot::SnapshotName::parse(&p.file_name().unwrap().to_string_lossy()).is_some()
        });
        f
    };
    let first: Vec<_> = on_b(&w)
        .into_iter()
        .map(|f| (std::fs::read(&f).unwrap(), f))
        .collect();
    let new = change(&w, false);
    settle(&w);
    w.write(2, 3000);
    take(&w);
    w.stop();
    // 换之后的快照，除了开头都坏了；换之前的还在。
    for f in on_b(&w) {
        let mut b = std::fs::read(&f).unwrap();
        *b.last_mut().unwrap() ^= 1;
        std::fs::write(&f, b).unwrap();
    }
    for (b, f) in &first {
        std::fs::write(f, b).unwrap();
    }
    std::fs::remove_dir_all(&w.config).unwrap();
    for s in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{s}", w.db().display()));
    }
    let given = Unlock {
        dir: Some(w.config.clone()),
        given: vec![new],
    };
    let from = super::encryption::sources(&[w.location_dir("b")]);
    snapshot::recover(&from, None, None, &w.db(), &given).unwrap();
    move_away(&mut w, "a");
    w.start();
    let s = keys::master_status(&w.r().meta).unwrap();
    let current = s.current.unwrap();
    assert_eq!(current.id, old.master_id());
    assert!(current.present);
    // 用户手里的备份是新的那把，这一把没有备份过。
    assert!(!current.confirmed);
    assert_eq!(s.pending, None);
    // 快照、换主密钥、启用加密都照常。
    take(&w);
    change(&w, false);
    w.r().layer.check().unwrap();
    crate::recovery::release(&w.r().meta).unwrap();
    encryption::set_encrypted(&w.r().layer, "b", true).unwrap();
}

/// 主密钥和它的备份都没有了：换一把新的重新开始。打不开的都留着，打得开的照常；以后找到了旧的，导入就能读。
#[test]
fn encryption_starts_over_when_the_master_key_is_lost() {
    let mut w = World::new(1);
    let old = w.master();
    w.add("a", true);
    let lost: Files = (0..3).map(|i| w.write(i, 9000)).collect();
    take(&w);
    let backup = w.dir.path().join("before.backup");
    assert!(snapshot::backup(&w.r().meta, &backup, false).unwrap());
    let objects = w.object_files("a");
    let old_file = key_files(&w, "a").pop().unwrap();
    new_machine(&mut w, &[]);
    assert!(
        w.r().problems[0].1.text.contains("--lost"),
        "{:?}",
        w.r().problems
    );
    let s = encryption::status(&w.r().meta).unwrap();
    let l = s.lost.unwrap();
    assert_eq!(l.masters, [old.master_id()]);
    assert_eq!(l.locations.len(), 1);
    assert_eq!(l.locations[0].count, objects.len() as u64);
    assert_eq!(l.only_count, objects.len() as u64);
    assert_eq!(l.backups.unwrap().count, 1);

    // 不能当成平常的换；没有准备好新的也不行。
    assert!(encryption::change_master(&w.r().layer, false).is_err());
    assert!(encryption::start_over(&w.r().layer).is_err());
    let id = keys::prepare_master(&w.r().meta, true).unwrap();
    let new = super::encryption::confirm(&w.r().meta, id);
    encryption::start_over(&w.r().layer).unwrap();
    assert!(encryption::start_over(&w.r().layer).is_err());
    w.start();
    assert_attached(&w);
    // 新写的用新的密钥加密，快照也取得了；旧的一个也没有动，说得出还有多少打不开。
    let fresh: Files = (5..8).map(|i| w.write(i, 9000)).collect();
    settle(&w);
    settle(&w);
    w.assert_reads(&fresh);
    assert_eq!(readable(&w, &lost), 0);
    for f in objects.iter().chain([&old_file]) {
        assert!(f.exists(), "{}", f.display());
    }
    let s = encryption::status(&w.r().meta).unwrap();
    assert!(
        s.master
            .current
            .as_ref()
            .is_some_and(|m| m.present && m.id == id)
    );
    let l = s.lost.unwrap();
    assert_eq!(
        (l.only_count, l.masters),
        (objects.len() as u64, vec![old.master_id()])
    );
    assert_eq!(w.status("a").left_count, 0);
    assert!(encryption::old_master_use(&w.r().meta).unwrap().is_none());
    // 换主密钥、怀疑泄露都照常，做得完：打不开的那些和现在的主密钥没有关系。
    change(&w, false);
    let last = change(&w, true);
    for _ in 0..3 {
        settle(&w);
    }
    assert_eq!(encryption::status(&w.r().meta).unwrap().leak, None);
    w.assert_reads(&fresh);
    // 又换了机器，元数据库是从快照恢复的：新的主密钥就够了。
    w.stop();
    std::fs::remove_dir_all(&w.config).unwrap();
    for s in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{s}", w.db().display()));
    }
    let given = Unlock {
        dir: Some(w.config.clone()),
        given: vec![last],
    };
    let from = super::encryption::sources(&[w.location_dir("a")]);
    snapshot::recover(&from, None, None, &w.db(), &given).unwrap();
    w.start();
    assert_attached(&w);
    w.assert_reads(&fresh);
    // 找到了旧的：导入就能读，重写之后不再要它。
    keys::import_master(&w.r().meta, &keys::text(&old)).unwrap();
    encryption::upkeep(&w.r().layer);
    w.assert_reads(&lost);
    w.r().layer.check().unwrap();
    settle(&w);
    settle(&w);
    let s = encryption::status(&w.r().meta).unwrap();
    assert_eq!(s.lost, None);
    assert_eq!(w.status("a").left_count, 0);
    assert!(!old_file.exists());
    w.assert_reads(&lost);
    drop(new);
}

/// 打不开的副本在别处有好的：照着重写，份数补得回来。
#[test]
fn a_copy_under_a_lost_master_key_is_rewritten_from_a_good_one() {
    let mut w = World::new(2);
    w.master();
    w.add("a", true);
    w.add("b", false);
    let all: Files = (0..3).map(|i| w.write(i, 9000)).collect();
    new_machine(&mut w, &[]);
    let id = keys::prepare_master(&w.r().meta, true).unwrap();
    super::encryption::confirm(&w.r().meta, id);
    encryption::start_over(&w.r().layer).unwrap();
    w.start();
    assert_attached(&w);
    let l = encryption::status(&w.r().meta).unwrap().lost.unwrap();
    assert!(l.locations[0].count > 0);
    assert_eq!((l.only_count, l.only_bytes), (0, 0));
    settle(&w);
    // 什么都不再要丢了的那把，就不再请用户导入它。
    let s = encryption::status(&w.r().meta).unwrap();
    assert_eq!((s.lost, s.master.wanted), (None, vec![]));
    w.assert_check_is_clean();
    w.assert_reads(&all);
}

/// 只读的存储位置写入用的密钥打不开了：照样接上读得到没有加密的，不写它；能写了再换密钥。
#[test]
fn a_read_only_location_attaches_after_starting_over() {
    let mut w = World::new(1);
    w.master();
    w.add("a", false);
    let all: Files = (0..2).map(|i| w.write(i, 9000)).collect();
    encryption::set_encrypted(&w.r().layer, "a", true).unwrap();
    use crate::placement::DesiredState;
    crate::locations::set_desired(&w.r().meta, "a", DesiredState::ReadOnly).unwrap();
    new_machine(&mut w, &[]);
    let id = keys::prepare_master(&w.r().meta, true).unwrap();
    super::encryption::confirm(&w.r().meta, id);
    encryption::start_over(&w.r().layer).unwrap();
    let files = key_files(&w, "a");
    w.start();
    assert_attached(&w);
    assert_eq!(key_files(&w, "a"), files);
    w.assert_reads(&all);
    crate::locations::set_desired(&w.r().meta, "a", DesiredState::Enabled).unwrap();
    w.start();
    settle(&w);
    let s = w.status("a");
    assert!(s.encrypted && s.left_count == 0, "{s:?}");
    w.assert_reads(&all);
}

/// 元数据库还是旧的：盘上的密钥文件里有它不知道的密钥，锁着它们的主密钥也找不回来了。放弃了就不再等。
#[test]
fn starting_over_does_not_wait_for_key_files_that_will_never_open() {
    let (mut w, _) = one(true);
    w.write(1, 3000);
    let old = save_db(&w, "old.db");
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    change(&w, false);
    settle(&w);
    let before = key_files(&w, "a");
    restore_db(&mut w, &old);
    new_machine(&mut w, &[]);
    assert_eq!(w.r().problems.len(), 1);
    let id = keys::prepare_master(&w.r().meta, true).unwrap();
    super::encryption::confirm(&w.r().meta, id);
    encryption::start_over(&w.r().layer).unwrap();
    w.start();
    assert_attached(&w);
    let all = [w.write(2, 3000)];
    w.start();
    w.assert_reads(&all);
    assert!(before.iter().all(|f| f.exists()));
    assert_eq!(w.status("a").unopened.len(), before.len());
}

/// 密钥多到不能再换的存储位置：怀疑泄露时先说换不了、怎么办，不能标了泄露又接着用泄露了的写。
#[test]
fn a_leak_is_refused_while_a_location_can_take_no_new_key() {
    let (w, m) = one(true);
    let meta = &w.r().meta;
    let loc = w.status("a").id;
    let fs = keys::fs_bytes(meta).unwrap();
    meta.with(|c| {
        let tx = c.transaction()?;
        for at in 1..keys::file::MAX_KEYS as u64 {
            let key = (keys::KeyId::random(), &Secret::random(), at);
            let holds = keys::Holds::Data(loc);
            let k = keys::LockedKey::lock(fs, holds, key, (m.master_id(), &m));
            keys::put_data_key(&tx, loc, &k)?;
        }
        tx.commit()?;
        Ok(())
    })
    .unwrap();
    let id = keys::prepare_master(meta, true).unwrap();
    super::encryption::confirm(meta, id);
    let e = encryption::change_master(&w.r().layer, true).unwrap_err();
    assert!(e.to_string().contains("a 换过太多次密钥"), "{e}");
    assert_eq!(encryption::status(meta).unwrap().leak, None);
    encryption::change_master(&w.r().layer, false).unwrap();
}

/// 有一把打不开的密钥，但它的名字下没有文件：删掉了的副本就是丢失，不说读不到。
#[test]
fn a_key_that_does_not_open_does_not_hide_a_missing_copy() {
    let (mut w, _) = one(true);
    let (locked, _) = w.write(0, 3000);
    new_machine(&mut w, &[]);
    encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
    w.start();
    assert_attached(&w);
    w.r().layer.check().unwrap();
    let before = w.object_files("a");
    let (gone, _) = w.write(1, 3000);
    for f in w.object_files("a") {
        if !before.contains(&f) {
            std::fs::remove_file(f).unwrap();
        }
    }
    w.start();
    for id in [locked, gone] {
        assert!(w.r().layer.read_at(id, 0, u64::MAX).is_err());
    }
    let r = w.r().layer.check().unwrap();
    assert_eq!((r.missing.len(), r.lost.len()), (1, 1), "{r:?}");
    assert_eq!(r.unreachable, before.len(), "{r:?}");
    // 记着的正是打不开的那把，也一样。
    for f in before {
        std::fs::remove_file(f).unwrap();
    }
    let r = w.r().layer.check().unwrap();
    assert_eq!((r.unreachable, r.lost.len()), (0, 2), "{r:?}");
}

/// 记着的那份坏了，旁边还有打不开的密钥的一个文件：坏了的就是坏了，核对时间不算数，别处有好的马上修复。别处
/// 没有好的，也不说丢了：打不开的那个文件可能是好的，说出要哪把主密钥；导入之后就读得到。
#[test]
fn a_damaged_copy_beside_one_whose_key_does_not_open_is_damaged_and_not_lost() {
    for good_elsewhere in [true, false] {
        let mut w = World::new(2);
        let master = w.master();
        w.add("a", true);
        w.add("b", false);
        let all: Files = vec![w.write(1, 3000)];
        let locked = w.object_files("a");
        new_machine(&mut w, &[]);
        encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
        w.start();
        w.r().layer.check().unwrap();
        w.rewrite();
        w.assert_check_is_clean();
        let damage = |mut files: Vec<(PathBuf, Vec<u8>)>| {
            files.retain(|(f, _)| !locked.contains(f));
            assert!(!files.is_empty());
            put_files(&files, true);
            files.len()
        };
        let mut damaged = damage(take_files(&w, "a"));
        if !good_elsewhere {
            damaged += damage(take_files(&w, "b"));
        }
        let r = w.r().layer.check().unwrap();
        assert_eq!((r.corrupt.len(), r.unreachable), (damaged, 0), "{r:?}");
        assert!(r.lost.is_empty(), "{r:?}");
        if good_elsewhere {
            assert_eq!(
                (r.quarantined_count, r.unopened.len()),
                (damaged, 0),
                "{r:?}"
            );
            w.assert_reads(&all);
            continue;
        }
        let verified: i64 = w
            .r()
            .meta
            .with(|c| Ok(c.query_row("SELECT COUNT(verified_at) FROM replica", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(verified, 0, "坏了的不能再靠它");
        assert_eq!(
            (r.quarantined_count, r.unopened.len()),
            (0, locked.len()),
            "{r:?}"
        );
        let id = master.master_id().short();
        assert!(r.unopened[0].1.contains(&id), "{r:?}");
        let runs = crate::data::VerifyRuns::default();
        let run = runs.begin(&w.r().layer, all[0].0).unwrap().unwrap();
        while run.step(&w.r().layer) {}
        let of_file = runs.report(&w.r().layer, all[0].0).unwrap();
        for p in &of_file.problems {
            assert!(
                p.waiting && p.unopened.as_ref().unwrap().contains(&id),
                "{p:?}"
            );
        }
        keys::import_master(&w.r().meta, &keys::text(&master)).unwrap();
        w.start();
        w.assert_reads(&all);
        let r = w.r().layer.check().unwrap();
        assert!(r.lost.is_empty() && r.unopened.is_empty(), "{r:?}");
        w.assert_reads(&all);
    }
}

/// 记录说的那把密钥打不开，好的那份在别的名字下：记录改过去之后，打不开的那个文件也登记删除，不一直占着地方。
#[test]
fn the_file_of_a_key_that_does_not_open_goes_once_the_record_moved_away() {
    let (mut w, _) = one(true);
    let all: Files = vec![w.write(1, 3000)];
    let locked = take_files(&w, "a");
    let old = save_db(&w, "old.db");
    encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
    settle(&w);
    restore_db(&mut w, &old);
    put_files(&locked, false);
    for f in key_files(&w, "a") {
        std::fs::remove_file(f).unwrap();
    }
    new_machine(&mut w, &[]);
    encryption::set_encrypted(&w.r().layer, "a", false).unwrap();
    w.start();
    w.assert_check_is_clean();
    settle(&w);
    settle(&w);
    assert!(!locked[0].0.exists());
    w.assert_one_file_per_copy("a");
    w.assert_reads(&all);
}
