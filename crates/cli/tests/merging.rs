//! 端到端：合并段文件，腾出删掉了、还占着的空间。

mod common;

use common::{Server, X, create_fs, http, serve, web_address};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn ok(db: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?} 失败：{err}");
    String::from_utf8(out.stdout).unwrap()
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

fn post(addr: &str, target: &str, body: &[u8]) -> (u16, String) {
    let (code, body) = http(addr, "POST", target, &[X], body);
    (code, String::from_utf8_lossy(&body).to_string())
}

fn get(addr: &str, target: &str) -> Vec<u8> {
    let (code, body) = http(addr, "GET", target, &[], b"");
    assert_eq!(code, 200, "{target}：{}", String::from_utf8_lossy(&body));
    body
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let Ok(all) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    all.map(|e| e.unwrap().path()).collect()
}

#[test]
fn the_command_the_page_and_the_status_say_how_much_is_held_and_merge_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    for (name, driver) in [("big", "local-segments"), ("plain", "local-dir")] {
        let disk = dir.path().join(name);
        std::fs::create_dir(&disk).unwrap();
        let path = format!("path={}", disk.display());
        let add = ["location", "add", "--enable", name, "--driver", driver];
        ok(&db, &[&add[..], &["-c", &path]].concat());
    }
    ok(&db, &["policy", "set", "--copies", "2"]);
    let (_s, addr) = serve(&db, &[]);
    for i in 0..10 {
        let (c, e) = post(
            &addr,
            &format!("/api/upload?path=/f{i}"),
            &noise(i, 300_000),
        );
        assert_eq!(c, 200, "{e}");
    }
    for i in 0..3 {
        ok(&db, &["file", "rm", &format!("/f{i}")]);
    }
    // 等两份都写完再删：写着的不回收。
    ok(&db, &["maintain", "reconcile"]);
    ok(&db, &["maintain", "reclaim", "--now", "--yes"]);
    let shown = |name: &str| ok(&db, &["location", "show", name]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !shown("big").contains("删掉了、还占着：") {
        assert!(Instant::now() < deadline, "{}", shown("big"));
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(shown("big").contains("maintain merge big"));
    assert!(!shown("plain").contains("还占着"), "{}", shown("plain"));
    assert!(ok(&db, &["status"]).contains("删掉了、还占着"));
    let json = String::from_utf8(get(&addr, "/api/locations")).unwrap();
    assert!(json.contains(r#""reclaimable":9"#), "{json}");
    assert!(json.contains(r#""reclaimable":null"#), "{json}");
    // 接口和命令都能要求现在就合并；用不着合并的说明原因。
    let (c, e) = post(&addr, "/api/location/merge?name=plain", b"");
    assert!(c != 200 && e.contains("不用合并"), "{c} {e}");
    let (c, e) = post(&addr, "/api/location/merge?name=big", b"");
    assert_eq!(c, 200, "{e}");
    let said = ok(&db, &["maintain", "merge", "big"]);
    assert!(said.contains("合并：big 腾出"), "{said}");
    assert!(!shown("big").contains("还占着"), "{}", shown("big"));
    assert!(ok(&db, &["task", "list"]).contains("合并 big"));
    for i in 3..10 {
        let got = get(&addr, &format!("/api/download?path=/f{i}"));
        assert!(got == noise(i, 300_000), "f{i}");
    }
    drop(_s);
    // 没有常驻进程时在命令自己的进程里做。
    ok(&db, &["file", "rm", "/f3"]);
    ok(&db, &["maintain", "reclaim", "--now", "--yes"]);
    assert!(shown("big").contains("还占着"), "{}", shown("big"));
    ok(&db, &["maintain", "merge"]);
    assert!(!shown("big").contains("还占着"), "{}", shown("big"));
    assert!(ok(&db, &["check"]).contains("丢失 0，损坏 0"));
}

/// 合并着的时候强行结束常驻进程，好多次：一个文件也不丢，留着的半个结果清掉，之后照样合并得完。
#[test]
fn killing_the_server_during_merges_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
    let add = ["location", "add", "--enable", "s", "--driver"];
    ok(&db, &[&add[..], &["local-segments", "-c", &path]].concat());
    const LEN: usize = 200_000;
    let name = |i: u64| format!("/f{i}");
    let mut here: Vec<u64> = Vec::new();
    let mut next = 0;
    let mut hit = 0;
    for round in 0..8u64 {
        let (server, addr) = serve(&db, &[]);
        for &i in &here {
            let got = get(&addr, &format!("/api/download?path={}", name(i)));
            assert!(got == noise(i, LEN), "f{i}（第 {round} 轮）");
        }
        // 慢一点，好停在中间。
        post(&addr, "/api/tasks/limit?task=merge&bytes=60000000", b"");
        for _ in 0..60 {
            let (c, e) = post(
                &addr,
                &format!("/api/upload?path={}", name(next)),
                &noise(next, LEN),
            );
            assert_eq!(c, 200, "{e}");
            here.push(next);
            next += 1;
        }
        let mut k = round;
        here.retain(|&i| {
            k += 1;
            k % 3 != 0 || {
                ok(&db, &["file", "rm", &name(i)]);
                false
            }
        });
        ok(&db, &["maintain", "reclaim", "--now", "--yes"]);
        let (c, e) = post(&addr, "/api/location/merge?name=s", b"");
        assert_eq!(c, 200, "{e}");
        // 每一轮停在不同的时候：抄着的时候，或者抄完放好的前后。
        let began = Instant::now();
        while files(&disk.join("incoming")).is_empty() && began.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(round * 60));
        let tasks = String::from_utf8(get(&addr, "/api/tasks")).unwrap();
        let running = tasks.split("\"queued\"").next().unwrap();
        hit += usize::from(running.contains("\"merge\""));
        drop(server);
        let out = ok(&db, &["check"]);
        assert!(out.contains("丢失 0，损坏 0"), "第 {round} 轮：{out}");
        assert!(files(&disk.join("incoming")).is_empty());
    }
    assert!(hit >= 3, "只有 {hit} 次停在合并中间");
    let said = ok(&db, &["maintain", "merge"]);
    let shown = ok(&db, &["location", "show", "s"]);
    assert!(!shown.contains("还占着"), "{said}{shown}");
    let size = |f: &PathBuf| f.metadata().unwrap().len();
    let all: u64 = files(&disk.join("segment")).iter().map(size).sum();
    assert!(all < (here.len() * LEN) as u64 + (12 << 20), "{all}");
    for &i in &here {
        assert!(common_cat(&db, &name(i)) == noise(i, LEN), "f{i}");
    }
}

fn common_cat(db: &Path, path: &str) -> Vec<u8> {
    let out = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(["file", "cat", path])
        .output()
        .unwrap();
    assert!(out.status.success());
    out.stdout
}

/// 小盘写满，再零散地删掉大部分：没有人管，自己又能写进去。盘是另一个挂载命名空间里的 tmpfs，不能建时跳过。
#[cfg(target_os = "linux")]
#[test]
fn a_full_disk_becomes_writable_again_by_itself_after_deleting_most_of_it() {
    let apart = ["--map-root-user", "--mount"];
    let can = Command::new("unshare")
        .args(apart)
        .args(["sh", "-c", "mount -t tmpfs none /mnt"])
        .output();
    if !can.is_ok_and(|o| o.status.success()) {
        eprintln!("跳过：这里不能在自己的命名空间里挂 tmpfs");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let script = r#"mount -t tmpfs -o size=64m none "$3" &&
        "$1" --db "$2" location add --enable s --driver local-segments -c "path=$3" >/dev/null &&
        exec "$1" --db "$2" serve --listen 127.0.0.1:0"#;
    let child = Command::new("unshare")
        .args(apart)
        .args(["sh", "-c", script, "sh"])
        .arg(env!("CARGO_BIN_EXE_filestore"))
        .args([&db, &disk])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Server(child);
    let addr = web_address(&mut server.0);
    const LEN: usize = 150_000;
    let up = |i: u64| {
        let target = format!("/api/upload?path=/f{i}");
        let (code, _, body) = common::request(&addr, "POST", &target, &[X], &noise(i, LEN));
        (code, String::from_utf8_lossy(&body).to_string())
    };
    let mut n = 0;
    let full = loop {
        let (code, e) = up(n);
        if code != 200 {
            break e;
        }
        n += 1;
        assert!(n < 1000, "写不满");
    };
    assert!(n > 300, "{n} 个就满了：{full}");
    // 每四个留一个：没有一个段文件整个用不着。
    for i in (0..n).filter(|i| i % 4 != 0) {
        let (code, e) = post(&addr, &format!("/api/delete?path=/f{i}"), b"");
        assert_eq!(code, 200, "{e}");
    }
    // 只是不等宽限期。
    ok(&db, &["maintain", "reclaim", "--now", "--yes"]);
    let began = Instant::now();
    let (mut more, mut said) = (0, String::new());
    while more < n / 2 {
        let (code, e) = up(10_000 + more);
        if code == 200 {
            more += 1;
            continue;
        }
        if e.contains("还占着") {
            said = e;
        }
        assert!(
            began.elapsed() < Duration::from_secs(60),
            "一分钟了还写不进去（{more}）：{}\n{}",
            ok(&db, &["location", "show", "s"]),
            ok(&db, &["task", "list"])
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    eprintln!(
        "满了：{full}\n删掉之后：{said}\n{:?} 之后又写进 {more} 个",
        began.elapsed()
    );
    for i in (0..n).filter(|i| i % 4 == 0).chain(10_000..10_000 + more) {
        let got = get(&addr, &format!("/api/download?path=/f{i}"));
        assert!(got == noise(i, LEN), "f{i}");
    }
}

/// 合并暂停着的时候下线：几秒之内就不再打开着那里的任何文件，盘能卸载。
#[cfg(target_os = "linux")]
#[test]
fn a_location_taken_offline_while_its_merge_is_paused_can_be_unmounted() {
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
    let add = ["location", "add", "--enable", "s", "--driver"];
    ok(&db, &[&add[..], &["local-segments", "-c", &path]].concat());
    let (server, addr) = serve(&db, &[]);
    let fds = PathBuf::from(format!("/proc/{}/fd", server.0.id()));
    let open = || -> Vec<PathBuf> {
        let all = files(&fds).into_iter();
        all.filter_map(|f| std::fs::read_link(f).ok())
            .filter(|f| f.starts_with(&disk))
            .collect()
    };
    for i in 0..60 {
        let target = format!("/api/upload?path=/f{i}");
        let (code, e) = post(&addr, &target, &noise(i, 300_000));
        assert_eq!(code, 200, "{e}");
    }
    // 慢得停得住：腾出这些要抄好几秒，一步抄完等几秒。
    post(&addr, "/api/tasks/limit?task=merge&bytes=2000000", b"");
    for i in (0..60).step_by(3) {
        ok(&db, &["file", "rm", &format!("/f{i}")]);
    }
    ok(&db, &["maintain", "reclaim", "--now", "--yes"]);
    ok(&db, &["maintain", "merge", "s", "--no-wait"]);
    let listed = || ok(&db, &["task", "list"]);
    let merging = |said: &str| -> Option<String> {
        let now = said.split("定期：").next()?;
        let line = now.lines().find(|l| l.contains("] 合并"))?;
        Some(line.split(['[', ']']).nth(1)?.to_string())
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let began = Instant::now();
        while !done() {
            assert!(
                began.elapsed() < Duration::from_secs(20),
                "{what}：{:?}\n{}",
                open(),
                listed()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    until("没有开始合并", &|| merging(&listed()).is_some());
    let id = merging(&listed()).unwrap();
    let (code, e) = post(&addr, &format!("/api/tasks/pause?id={id}&paused=1"), b"");
    assert_eq!(code, 200, "{e}");
    until("没有停下来", &|| listed().contains("已暂停"));
    assert!(!open().is_empty());
    ok(&db, &["location", "offline", "s"]);
    until("下线了还打开着", &|| open().is_empty());
    assert!(listed().contains("已暂停"), "{}", listed());
    // 上线、继续之后没有丢什么。
    ok(&db, &["location", "online", "s"]);
    post(&addr, &format!("/api/tasks/pause?id={id}"), b"");
    post(&addr, "/api/tasks/limit?task=merge&bytes=0", b"");
    until("没有再接入", &|| !open().is_empty());
    for i in (0..60).filter(|i| i % 3 != 0) {
        let got = get(&addr, &format!("/api/download?path=/f{i}"));
        assert!(got == noise(i, 300_000), "f{i}");
    }
}
