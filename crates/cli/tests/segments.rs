//! 端到端：用段文件驱动（`local-segments`）的存储位置，从添加、读写、重启到从它上面的快照恢复。

mod common;

use common::{X, create_fs, http, serve};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn run(db: &Path, args: &[&str], stdin: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(stdin);
    child.wait_with_output().unwrap()
}

fn ok(db: &Path, args: &[&str]) -> String {
    let out = run(db, args, b"");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?} 失败：{err}");
    String::from_utf8(out.stdout).unwrap()
}

fn fails(db: &Path, args: &[&str]) -> String {
    let out = run(db, args, b"");
    assert!(!out.status.success(), "{args:?} 应当失败");
    String::from_utf8(out.stderr).unwrap()
}

fn put(db: &Path, path: &str, data: &[u8]) {
    let out = run(db, &["file", "put", "-", path], data);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{path}：{err}");
}

fn cat(db: &Path, path: &str) -> Vec<u8> {
    let out = run(db, &["file", "cat", path], b"");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{path}：{err}");
    out.stdout
}

fn add<'a>(name: &'a str, driver: &'a str, path: &'a str) -> [&'a str; 8] {
    let add = ["location", "add", "--enable"];
    [add[0], add[1], add[2], name, "--driver", driver, "-c", path]
}

fn segments(disk: &Path) -> Vec<PathBuf> {
    let dir = std::fs::read_dir(disk.join("segment")).unwrap();
    let all = dir.map(|e| e.unwrap().path());
    all.filter(|p| p.extension().is_some_and(|e| e == "seg"))
        .collect()
}

/// 压不动的内容。
fn noise(n: u64, len: usize) -> Vec<u8> {
    let mut x = n;
    let next = |_| {
        x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(11);
        (x >> 56) as u8
    };
    (0..len).map(next).collect()
}

#[test]
fn many_small_files_go_into_one_segment_and_come_back() {
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
    ok(&db, &add("d1", "local-segments", &path));
    for n in 0..12 {
        put(&db, &format!("/{n}"), &noise(n, 3000 * n as usize));
    }
    // 每条命令是一个进程，都接着写同一个。
    assert_eq!(segments(&disk).len(), 1);
    assert!(!disk.join("object").exists());
    for n in 0..12 {
        assert_eq!(cat(&db, &format!("/{n}")), noise(n, 3000 * n as usize));
    }
    ok(&db, &["file", "rm", "/3"]);
    ok(&db, &["maintain", "reclaim"]);
    let checked = ok(&db, &["check"]);
    assert!(checked.contains("丢失 0，损坏 0"), "{checked}");

    // 坏一处：只丢那一处的，说得出来。
    let segment = &segments(&disk)[0];
    let mut bytes = std::fs::read(segment).unwrap();
    let hurt = noise(7, 21000);
    let at = bytes.windows(64).position(|w| w == &hurt[..64]);
    bytes[at.expect("内容原样在段文件里") + 9] ^= 1;
    std::fs::write(segment, bytes).unwrap();
    let out = run(&db, &["check"], b"");
    let checked = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(checked.contains("损坏 1"), "{checked}");
    assert_eq!(cat(&db, "/8"), noise(8, 24000));
}

/// 段文件里坏一处，不管坏在记录的开头还是内容里，检查说得出，调和从另一份补回来，之后这边单独也读得出来。
#[test]
fn damage_in_a_segment_is_found_and_repaired_from_the_other_copy() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let [one, two] = ["one", "two"].map(|d| dir.path().join(d));
    create_fs(&db, &[]);
    for (name, driver, disk) in [("d1", "local-segments", &one), ("d2", "local-dir", &two)] {
        std::fs::create_dir(disk).unwrap();
        ok(&db, &add(name, driver, &format!("path={}", disk.display())));
    }
    ok(&db, &["policy", "set", "--copies", "2"]);
    // 最后几个小：停下时不为它们再写一遍目录，开头坏了就认不出是谁。
    let size = |n: u64| if n < 6 { 20_000 } else { 300 };
    for n in 0..9 {
        put(&db, &format!("/{n}"), &noise(n, size(n)));
    }
    ok(&db, &["maintain", "reconcile"]);
    let all = segments(&one);
    assert_eq!(all.len(), 1);
    let whole = std::fs::read(&all[0]).unwrap();
    let place = |n: u64| {
        let want = noise(n, size(n));
        let at = whole.windows(64).position(|w| w == &want[..64]);
        at.expect("内容原样在段文件里")
    };
    // 开头坏了、内容坏了、两处都坏了，和开头坏了而且目录里没有的。
    let mut bytes = whole.clone();
    bytes[place(1) - 64 + 20] ^= 1;
    bytes[place(2) + 100] ^= 1;
    bytes[place(3) - 64 + 20] ^= 1;
    bytes[place(3) + 100] ^= 1;
    bytes[place(8) - 64 + 20] ^= 1;
    std::fs::write(&all[0], bytes).unwrap();

    let checked = run(&db, &["check"], b"");
    let checked = String::from_utf8_lossy(&checked.stdout).into_owned();
    // 只坏了开头、目录里有的，内容核对得过，还能用。
    assert!(checked.contains("丢失 1，损坏 2，读不到 0"), "{checked}");
    // 坏了的留到用户确认删掉，同一个地方才再放一份。
    ok(&db, &["maintain", "quarantine", "delete", "--all", "--yes"]);
    ok(&db, &["maintain", "reclaim", "--now", "--yes"]);
    ok(&db, &["maintain", "reconcile"]);
    let checked = ok(&db, &["check"]);
    assert!(checked.contains("丢失 0，损坏 0，读不到 0"), "{checked}");
    // 只剩这一份时都对。
    ok(&db, &["location", "offline", "d2"]);
    std::fs::rename(&two, dir.path().join("away")).unwrap();
    for n in 0..9 {
        assert_eq!(cat(&db, &format!("/{n}")), noise(n, size(n)), "{n}");
    }
}

/// 网页上添加时，表单里有它的全部配置项，填了的有用。
#[test]
fn the_web_form_offers_every_setting() {
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let (_server, addr) = serve(&db, &[]);
    let (_, list) = http(&addr, "GET", "/api/drivers", &[], b"");
    let list = String::from_utf8(list).unwrap();
    let ours = &list[list.find("\"name\":\"local-segments\"").unwrap()..];
    for key in ["path", "max_object_size", "allow_fuse"] {
        assert!(
            ours.contains(&format!("\"key\":\"{key}\"")),
            "{key}：{ours}"
        );
    }
    let form = ("Content-Type", "application/x-www-form-urlencoded");
    let add = |name: &str, more: &str| {
        let body = format!("config=path={}%0A{more}", disk.display());
        let target = format!("/api/location/add?name={name}&driver=local-segments&encrypt=0");
        let (code, said) = http(&addr, "POST", &target, &[X, form], body.as_bytes());
        (code, String::from_utf8(said).unwrap())
    };
    let (code, said) = add("d1", "allow_fuse=maybe");
    assert!(code == 400 && said.contains("yes 或 no"), "{code} {said}");
    let (code, said) = add("d1", "allow_fuse=yes%0Amax_object_size=16777216");
    assert_eq!(code, 200, "{said}");
    let shown = ok(&db, &["location", "show", "d1"]);
    assert!(shown.contains("max_object_size=16777216"), "{shown}");
}

/// 网页上看段文件：列得出来；一个整个读不懂时，它和存储位置的详情、命令行都说。
#[test]
fn segments_are_listed_and_a_broken_one_is_pointed_out() {
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    let plain = dir.path().join("plain");
    std::fs::create_dir(&disk).unwrap();
    std::fs::create_dir(&plain).unwrap();
    create_fs(&db, &[]);
    ok(
        &db,
        &add("s", "local-segments", &format!("path={}", disk.display())),
    );
    let get = |addr: &str, target: &str| {
        let (code, said) = http(addr, "GET", target, &[], b"");
        (code, String::from_utf8(said).unwrap())
    };
    {
        let (_server, addr) = serve(&db, &[]);
        put(&db, "/a", &noise(1, 50_000));
        // 后加的：文件都在段文件里。
        ok(
            &db,
            &add("p", "local-dir", &format!("path={}", plain.display())),
        );
        let (code, list) = get(&addr, "/api/location/segments?name=s");
        assert_eq!(code, 200, "{list}");
        assert!(list.contains("\"state\":\"writing\""), "{list}");
        assert!(list.contains("\"why\":null"), "{list}");
        assert_eq!(get(&addr, "/api/location/segments?name=p").0, 400);
        assert_eq!(get(&addr, "/api/location/segments?name=none").0, 404);
        let (_, all) = get(&addr, "/api/locations");
        assert!(all.contains("\"damaged\":0"), "{all}");
    }
    let broken = &segments(&disk)[0];
    std::fs::write(broken, vec![7; 60_000]).unwrap();
    let (_server, addr) = serve(&db, &[]);
    let (code, list) = get(&addr, "/api/location/segments?name=s");
    assert_eq!(code, 200, "{list}");
    let name = broken.file_name().unwrap().to_str().unwrap();
    assert!(list.contains(name), "{list}");
    assert!(
        list.contains("\"bytes\":null") && list.contains("\"state\":\"unreadable\""),
        "{list}"
    );
    let (_, all) = get(&addr, "/api/locations");
    assert!(all.contains("\"damaged\":1"), "{all}");
    let shown = ok(&db, &["location", "show", "s"]);
    assert!(shown.contains("1 个段文件"), "{shown}");
}

#[test]
fn a_location_of_one_driver_is_not_taken_over_by_the_other() {
    let dir = tempfile::tempdir().unwrap();
    for (made, other) in [
        ("local-segments", "local-dir"),
        ("local-dir", "local-segments"),
    ] {
        let (db, disk) = (dir.path().join(format!("{made}.db")), dir.path().join(made));
        std::fs::create_dir(&disk).unwrap();
        create_fs(&db, &[]);
        let path = format!("path={}", disk.display());
        ok(&db, &add("d1", made, &path));
        put(&db, "/a", b"abc");
        let why = fails(&db, &add("d2", other, &path));
        assert!(why.contains("已有身份标记"), "{why}");
        assert_eq!(cat(&db, "/a"), b"abc");
    }
}

#[test]
fn drivers_and_their_settings_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let list = ok(&dir.path().join("none.db"), &["driver", "list"]);
    for part in [
        "local-dir  内置",
        "local-segments  内置",
        "allow_fuse=",
        "link=",
    ] {
        assert!(list.contains(part), "{part}：{list}");
    }
}

/// 元数据库丢了：目录里是哪种驱动的由恢复自己看。
#[test]
fn a_lost_metadata_database_is_recovered_from_a_segment_location() {
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
    ok(&db, &add("d1", "local-segments", &path));
    put(&db, "/a", &noise(1, 50_000));
    ok(&db, &["metadata", "snapshot", "create"]);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(dir.path().join(format!("fs.db{suffix}")));
    }
    let from = disk.to_str().unwrap();
    let list = ok(&db, &["metadata", "snapshot", "list", "--from", from]);
    assert!(list.contains("1 份快照"), "{list}");
    let out = ok(&db, &["metadata", "snapshot", "restore", "--from", from]);
    assert!(out.contains("d1：就是给出的"), "{out}");
    assert_eq!(cat(&db, "/a"), noise(1, 50_000));
}

/// 段文件读不出来时删掉的：每次要求回收都说没有删成、是哪个文件；又读得出来之后删掉。
#[cfg(unix)]
#[test]
fn reclaiming_says_which_file_keeps_old_data_from_being_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
    ok(&db, &add("s", "local-segments", &path));
    put(&db, "/f", &noise(1, 100_000));
    let (segment, away) = (segments(&disk).remove(0), dir.path().join("away"));
    let name = segment.file_name().unwrap().to_str().unwrap().to_string();
    std::fs::rename(&segment, &away).unwrap();
    // 打不开，用什么用户运行都一样。
    std::os::unix::fs::symlink(&segment, &segment).unwrap();
    let now = ["maintain", "reclaim", "--now", "--yes"];
    {
        let (_server, addr) = serve(&db, &[]);
        ok(&db, &["file", "rm", "/f"]);
        // 歇着的也马上再试，不然说不出为什么。
        for args in [&now[..], &now[..2], &now[..2]] {
            let said = ok(&db, args);
            assert!(said.contains("没有删成") && said.contains(&name), "{said}");
        }
        let (_, body) = http(&addr, "GET", "/api/locations", &[], b"");
        let body = String::from_utf8(body).unwrap();
        // 才几秒，还不算一直删不掉。
        assert!(
            body.contains(r#""problem":null},"pending_delete_count":1"#),
            "{body}"
        );
    }
    // 没有常驻进程时一样。
    let said = ok(&db, &["maintain", "reclaim"]);
    assert!(said.contains("没有删成") && said.contains(&name), "{said}");
    std::fs::remove_file(&segment).unwrap();
    std::fs::rename(&away, &segment).unwrap();
    assert!(ok(&db, &["maintain", "reclaim"]).contains("已回收 1 个 object"));
}
