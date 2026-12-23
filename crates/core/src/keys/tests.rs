use super::*;

fn meta_with_keys() -> (tempfile::TempDir, Meta) {
    let dir = tempfile::tempdir().unwrap();
    let meta = Meta::open_memory().unwrap();
    meta.init_tile_size(16).unwrap();
    meta.keep_master_keys_in(dir.path().join("keys"));
    (dir, meta)
}

fn typed(s: &Secret, which: &[usize]) -> Vec<(usize, String)> {
    let g = groups(s);
    which.iter().map(|n| (*n, g[n - 1].clone())).collect()
}

#[test]
fn a_new_master_key_waits_until_its_backup_is_confirmed() {
    let (dir, meta) = meta_with_keys();
    assert_eq!(master_status(&meta).unwrap(), MasterStatus::default());
    let id = prepare_master(&meta, false).unwrap();
    let p = master_status(&meta).unwrap().pending.unwrap();
    assert!(p.id == id && !p.confirmed && p.present);
    // 没有用上的那一把沿用，不另做：用户可能已经抄下了它。
    assert_eq!(prepare_master(&meta, false).unwrap(), id);
    assert!(crate::encryption::ready(&meta).is_err());

    let s = export_master(&meta, id).unwrap();
    for bad in [
        vec![],
        typed(&s, &[3]),
        [typed(&s, &[3]), typed(&s, &[3])].concat(),
        vec![(3, groups(&s)[3].clone()), (5, groups(&s)[4].clone())],
        vec![(0, groups(&s)[0].clone()), (5, groups(&s)[4].clone())],
    ] {
        assert!(confirm_backup(&meta, id, &bad).is_err());
    }
    assert!(!master_status(&meta).unwrap().pending.unwrap().confirmed);
    confirm_backup(&meta, id, &typed(&s, &[3, 12])).unwrap();
    crate::encryption::ready(&meta).unwrap();

    // 怀疑泄露时另做一把。确认过备份的那把还留着，只是不再等着换上；没有确认过的丢掉。
    let unseen = prepare_master(&meta, true).unwrap();
    let other = prepare_master(&meta, true).unwrap();
    assert_ne!(other, id);
    assert!(export_master(&meta, unseen).is_err());
    assert!(export_master(&meta, id).is_ok());
    assert_eq!(master_status(&meta).unwrap().pending.unwrap().id, other);
    // 换一个程序打开还在：存在文件里。
    let again = Meta::open_memory().unwrap();
    again
        .put_param("fs_id", Some(&meta.fs_id().unwrap()))
        .unwrap();
    again.keep_master_keys_in(dir.path().join("keys"));
    assert_eq!(master_status(&again).unwrap().pending.unwrap().id, other);
}

#[test]
fn importing_tells_a_wrong_key_from_a_mistyped_one() {
    let (_dir, meta) = meta_with_keys();
    let ours = Secret::random();
    let e = import_master(&meta, &text(&ours)).unwrap_err().to_string();
    assert!(e.contains("没有用过加密"), "{e}");
    meta.with(|c| put_current_master(c, ours.master_id(), 1))
        .unwrap();
    assert!(!master_status(&meta).unwrap().current.unwrap().present);
    assert_eq!(master_status(&meta).unwrap().wanted, [ours.master_id()]);
    let e = import_master(&meta, &text(&Secret::random()))
        .unwrap_err()
        .to_string();
    assert!(e.contains("不是这个文件系统"), "{e}");
    let mut g = groups(&ours).clone();
    g[4] = "AAAAA".into();
    let e = import_master(&meta, &g.join("-")).unwrap_err().to_string();
    assert!(e.contains("第 5 组"), "{e}");
    // 新的主密钥不能代替丢了的那一把。
    assert!(prepare_master(&meta, false).is_err());
    assert_eq!(
        import_master(&meta, &file_text(&ours, "x", "y")).unwrap(),
        ours.master_id()
    );
    let s = master_status(&meta).unwrap();
    assert!(s.current.unwrap().confirmed && s.wanted.is_empty());
}

#[test]
fn locked_keys_open_only_as_what_they_were_locked_as() {
    let (master, data) = (Secret::random(), Secret::random());
    let loc = LocationId([1; 16]);
    let k = LockedKey::lock(
        [7; 16],
        Holds::Data(loc),
        (KeyId([2; 16]), &data, 9),
        (master.master_id(), &master),
    );
    let opens = |k: &LockedKey, fs, holds, m: &Secret| k.open(fs, holds, m).is_ok();
    assert_eq!(
        k.open([7; 16], Holds::Data(loc), &master).unwrap().0,
        data.0
    );
    assert!(!opens(&k, [8; 16], Holds::Data(loc), &master));
    assert!(!opens(
        &k,
        [7; 16],
        Holds::Data(LocationId([3; 16])),
        &master
    ));
    assert!(!opens(&k, [7; 16], Holds::Master, &master));
    assert!(!opens(&k, [7; 16], Holds::Data(loc), &data));
    let changed: [fn(&mut LockedKey); 5] = [
        |k| k.id = KeyId([4; 16]),
        |k| k.algorithm = "none".into(),
        |k| k.created_at_ms += 1,
        |k| k.locked_by = KeyId([4; 16]),
        |k| k.sealed[30] ^= 1,
    ];
    for change in changed {
        let mut bad = k.clone();
        change(&mut bad);
        assert!(!opens(&bad, [7; 16], Holds::Data(loc), &master), "{bad:?}");
    }
}

#[test]
fn a_key_record_that_was_changed_is_reported_as_damaged_not_as_a_missing_key() {
    let (_dir, meta) = meta_with_keys();
    let master = Secret::random();
    add_master(&meta, master.clone()).unwrap();
    let loc = LocationId([1; 16]);
    let id = KeyId::random();
    let mut k = LockedKey::lock(
        fs_bytes(&meta).unwrap(),
        Holds::Data(loc),
        (id, &Secret::random(), 9),
        (master.master_id(), &master),
    );
    meta.with(|c| put_data_key(c, loc, &k)).unwrap();
    meta.data_key(loc, id).unwrap();
    // 别的存储位置用不了它。
    assert!(meta.data_key(LocationId([2; 16]), id).is_err());
    meta.forget_data_key(id);
    k.sealed[40] ^= 1;
    meta.with(|c| put_data_key(c, loc, &k)).unwrap();
    assert!(matches!(meta.data_key(loc, id), Err(KeyError::Damaged(_))));
}

/// 各到了上限，合起来也写得进、读得回一个密钥文件。
#[test]
fn a_key_file_holds_as_many_keys_as_may_be_made() {
    let (m, d) = (Secret::random(), Secret::random());
    let loc = LocationId([1; 16]);
    let one = |holds| LockedKey {
        leaked: true,
        ..LockedKey::lock(
            [2; 16],
            holds,
            (KeyId([9; 16]), &d, u64::MAX),
            (m.master_id(), &m),
        )
    };
    let file = file::KeyFile {
        fs: [2; 16],
        location: loc,
        seq: 1 << 53,
        master: m.master_id(),
        write_key: KeyId([9; 16]),
        settled: true,
        data_keys: vec![one(Holds::Data(loc)); file::MAX_KEYS],
        old_masters: vec![one(Holds::Master); file::MAX_KEYS],
    };
    let bytes = file.encode(&m);
    assert!(bytes.len() <= file::MAX_SIZE, "{}", bytes.len());
    let (back, proof) = file::KeyFile::decode(&bytes).unwrap();
    assert!(back == file && proof.holds(&m));
}
