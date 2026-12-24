//! 端到端：用段文件驱动（`local-segments`）的存储位置，从添加、读写、重启到从它上面的快照恢复。

mod common;

use common::create_fs;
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
