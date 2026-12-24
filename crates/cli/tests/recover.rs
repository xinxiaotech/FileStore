//! 端到端：元数据库丢失或损坏之后，用真实的命令行进程从快照或备份恢复。
//! 恢复不能毁掉用户还有的任何东西，也不能在成功之前说成功。

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

fn filestore(db: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
    c.arg("--db").arg(db);
    c
}

fn run(db: &Path, args: &[&str]) -> Output {
    filestore(db)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr)
}

fn ok(db: &Path, args: &[&str]) -> String {
    let o = run(db, args);
    assert!(o.status.success(), "{args:?} 失败：{}", text(&o));
    text(&o)
}

/// 应该失败的命令：返回它的输出。
fn fails(db: &Path, args: &[&str]) -> String {
    let o = run(db, args);
    assert!(!o.status.success(), "{args:?} 应该失败：{}", text(&o));
    text(&o)
}

fn put(db: &Path, path: &str, data: &[u8]) {
    let mut c = filestore(db)
        .args(["file", "put", "-", path])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(data).unwrap();
    assert!(c.wait().unwrap().success());
}

/// 测试自己起的常驻进程。丢掉时强杀，当作断电。
struct Serve(Child, String);

impl Serve {
    fn start(db: &Path) -> Serve {
        let mut child = filestore(db)
            .args(["serve", "--listen", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut seen = String::new();
        let addr = loop {
            let Some(Ok(l)) = lines.next() else {
                let _ = child.kill();
                let _ = child.wait();
                panic!("serve 没有起来：{seen}");
            };
            seen += &l;
            seen.push('\n');
            if let Some(a) = l.split("网页界面：http://").nth(1) {
                break a.trim_end_matches('/').to_string();
            }
        };
        std::thread::spawn(move || lines.for_each(drop));
        Serve(child, addr)
    }
}

impl Serve {
    /// 请求网页接口，返回状态码和正文。
    fn http(&self, method: &str, target: &str) -> (u16, String) {
        use std::io::Read;
        let mut s = std::net::TcpStream::connect(&self.1).unwrap();
        write!(
            s,
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nX-Requested-With: filestore\r\nContent-Length: 0\r\n\r\n",
            self.1
        )
        .unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).unwrap();
        let code = raw.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = raw.split_once("\r\n\r\n").unwrap().1.to_string();
        (code, body)
    }

    /// 等到整体状态里的恢复后保护让 `done` 满意，返回它（JSON 原文）。
    fn wait_hold(&self, what: &str, done: impl Fn(&str) -> bool) -> String {
        let start = std::time::Instant::now();
        loop {
            let (_, body) = self.http("GET", "/api/status");
            let hold = body.split("\"recovery_hold\":").nth(1).unwrap().to_string();
            if done(&hold) {
                return hold;
            }
            assert!(start.elapsed().as_secs() < 60, "等待超时：{what}：{hold}");
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
}

#[cfg(target_os = "linux")]
impl Serve {
    /// 像按 Ctrl-C 一样停止。
    fn interrupt(mut self) {
        // SAFETY: 只给自己起的、还没有回收的子进程发信号。
        unsafe { libc::kill(self.0.id() as i32, libc::SIGINT) };
        assert!(self.0.wait().unwrap().success());
    }
}

impl Serve {
    /// 从网页接口停止，等它退出。
    fn stop(mut self) {
        assert_eq!(self.http("POST", "/api/stop").0, 200);
        assert!(self.0.wait().unwrap().success());
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 一个有几个存储位置（目录 d1、d2……，名字同目录）的文件系统。
struct Rig {
    dir: tempfile::TempDir,
    db: PathBuf,
}

impl Rig {
    fn new(disks: usize) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("fs.db");
        ok(&db, &["fs", "create", "--tile-size", "1024"]);
        ok(&db, &["fs", "set", "--reserve", "0"]);
        let r = Rig { dir, db };
        for i in 1..=disks {
            std::fs::create_dir(r.disk(i)).unwrap();
            r.add(i);
        }
        r
    }

    fn disk(&self, i: usize) -> PathBuf {
        self.dir.path().join(format!("d{i}"))
    }

    fn add(&self, i: usize) {
        let path = format!("path={}", self.disk(i).display());
        let name = format!("d{i}");
        ok(
            &self.db,
            &[
                "location",
                "add",
                "--enable",
                &name,
                "--driver",
                "local-dir",
                "-c",
                &path,
            ],
        );
    }

    fn beside(&self, suffix: &str) -> PathBuf {
        beside(&self.db, suffix)
    }

    /// `metadata snapshot restore` 加上从这几个存储位置恢复的参数。
    fn recover_args(&self, disks: &[usize], more: &[&str]) -> Vec<String> {
        let mut v = ["metadata", "snapshot", "restore"]
            .map(String::from)
            .to_vec();
        for i in disks {
            v.push("--from".into());
            v.push(self.disk(*i).display().to_string());
        }
        v.extend(more.iter().map(|s| s.to_string()));
        v
    }

    /// 这几个存储位置的目录里有哪些快照。
    fn list(&self, disks: &[usize]) -> Output {
        let mut args = self.recover_args(disks, &[]);
        args[2] = "list".into();
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        run(&self.db, &args)
    }

    fn recover(&self, disks: &[usize], more: &[&str]) -> Output {
        let args = self.recover_args(disks, more);
        run(
            &self.db,
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )
    }

    fn cat(&self, path: &str) -> Vec<u8> {
        let o = run(&self.db, &["file", "cat", path]);
        assert!(o.status.success(), "{}", text(&o));
        o.stdout
    }
}

fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// 旧的元数据库留下的 WAL：拒绝恢复，什么也不写；挪走之后恢复成功。
#[test]
fn a_leftover_wal_of_the_old_database_is_refused_and_kept() {
    let r = Rig::new(1);
    put(&r.db, "/a.txt", b"hello");
    ok(&r.db, &["metadata", "snapshot", "create"]);
    let bak = r.dir.path().join("fs.bak");
    ok(&r.db, &["metadata", "backup", bak.to_str().unwrap()]);
    // 常驻进程被强杀：WAL 里还有没写回的改动。
    let s = Serve::start(&r.db);
    ok(&r.db, &["file", "mkdir", "/after"]);
    drop(s);
    let wal = r.beside("-wal");
    assert!(std::fs::metadata(&wal).unwrap().len() > 0);
    let kept = std::fs::read(&wal).unwrap();
    std::fs::remove_file(&r.db).unwrap();
    let bak_arg = bak.to_str().unwrap();
    for out in [
        text(&r.recover(&[1], &[])),
        fails(&r.db, &["metadata", "restore", bak_arg]),
        fails(&r.db, &["fs", "create"]),
    ] {
        assert!(out.contains("fs.db-wal"), "{out}");
        assert!(!out.contains("已从") && !out.contains("已创建"), "{out}");
        assert!(!r.db.exists(), "{out}");
        assert_eq!(std::fs::read(&wal).unwrap(), kept, "WAL 不能动");
    }
    let aside = r.dir.path().join("aside");
    std::fs::create_dir(&aside).unwrap();
    for f in ["-wal", "-shm"] {
        std::fs::rename(r.beside(f), beside(&aside.join("fs.db"), f)).unwrap();
    }
    let out = r.recover(&[1], &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(r.cat("/a.txt"), b"hello");
    ok(&r.db, &["metadata", "check"]);
    // 从备份恢复同样能用，备份文件本身一个字节也没变。
    let other = r.dir.path().join("other.db");
    let before = std::fs::read(&bak).unwrap();
    ok(&other, &["metadata", "restore", bak_arg]);
    ok(&other, &["metadata", "check"]);
    assert_eq!(std::fs::read(&bak).unwrap(), before);
    assert!(!beside(&bak, "-wal").exists() && !beside(&bak, "-shm").exists());
}

/// 正常停止之后元数据库是单独一个完整的文件：旁边不留 WAL，只拷走它也有最后的改动，丢了它也能直接
/// 恢复，不会被当成“还留着旧的 WAL”拒绝。
#[test]
fn a_clean_stop_leaves_the_database_complete_in_one_file() {
    let r = Rig::new(1);
    type StopBy = fn(Serve);
    let stops: &[(&str, StopBy)] = &[
        ("web", Serve::stop),
        #[cfg(target_os = "linux")]
        ("sigint", Serve::interrupt),
    ];
    for (name, stop) in stops {
        let s = Serve::start(&r.db);
        put(&r.db, &format!("/{name}"), b"hello");
        ok(&r.db, &["metadata", "snapshot", "create"]);
        ok(&r.db, &["file", "mkdir", &format!("/{name}-last")]);
        stop(s);
        for f in ["-wal", "-shm", ".daemon.addr"] {
            assert!(!r.beside(f).exists(), "{name}：留下了 {f}");
        }
        let copy = r.dir.path().join(format!("{name}.db"));
        std::fs::copy(&r.db, &copy).unwrap();
        let ls = ok(&copy, &["file", "ls", "/"]);
        assert!(ls.contains(&format!("{name}-last")), "{ls}");
    }
    std::fs::remove_file(&r.db).unwrap();
    let out = r.recover(&[1], &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(r.cat("/web"), b"hello");
}

/// 目录里每个文件的路径和内容。
fn contents(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                out.insert(p.clone(), Vec::new());
                dirs.push(p);
            } else {
                out.insert(p.clone(), std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

/// 恢复只读给出的目录：普通目录里的文件（哪怕在叫 incoming 的目录里）、存储位置里的都不动，
/// 也不留下锁文件；正被常驻进程使用的、写不进去的目录也读得出来；同一个目录给几次只算一次。
#[test]
fn recovery_only_reads_the_directories_it_is_given() {
    let r = Rig::new(1);
    put(&r.db, "/a.txt", b"hello");
    ok(&r.db, &["metadata", "snapshot", "create"]);
    let plain = r.disk(9);
    std::fs::create_dir_all(plain.join("incoming")).unwrap();
    std::fs::write(plain.join("incoming").join("photo.jpg"), b"mine").unwrap();
    std::fs::remove_file(r.disk(1).join(".lock")).unwrap();
    let half = format!("filestore-snapshot.{}", "0a".repeat(16));
    std::fs::write(r.disk(1).join("incoming").join(half), b"x").unwrap();
    let before = (contents(&plain), contents(&r.disk(1)));
    let same = |what: &str| {
        assert!(contents(&plain) == before.0, "{what}");
        assert!(contents(&r.disk(1)) == before.1, "{what}");
    };
    let out = text(&r.list(&[9, 1]));
    assert!(out.contains("1 份快照"), "{out}");
    same("只列出");
    let out = text(&r.list(&[9]));
    assert!(out.contains("没有找到"), "{out}");
    // 把盘变成只读的样子；同一个目录换个写法再给一次。
    #[cfg(unix)]
    let ro = |mode| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(r.disk(1), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    #[cfg(not(unix))]
    let ro = |_: u32| {};
    ro(0o555);
    let again = r.dir.path().join("d9").join("..").join("d1");
    let aside = r.dir.path().join("old.db");
    std::fs::rename(&r.db, &aside).unwrap();
    let out = r.recover(&[1, 1, 9], &["--from", again.to_str().unwrap()]);
    ro(0o755);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        text(&out).matches("就是给出的").count(),
        1,
        "{}",
        text(&out)
    );
    same("恢复");
    assert_eq!(r.cat("/a.txt"), b"hello");
    // 正被另一个常驻进程使用：照样读得出来。
    let _s = Serve::start(&r.db);
    let out = text(&r.list(&[1]));
    assert!(out.contains("份快照"), "{out}");
    assert!(out.contains("正被运行中的 filestore 使用"), "{out}");
}

/// 目录里有没有 object 文件。
fn object_count(disk: &Path) -> usize {
    contents(&disk.join("object"))
        .keys()
        .filter(|p| p.is_file())
        .count()
}

/// 快照和备份里都记着“d1 上那份待删除”，而后来那份成了唯一的一份：恢复之后不能被回收删掉。
#[test]
fn a_stale_pending_deletion_does_not_delete_the_last_copy_after_recovery() {
    let r = Rig::new(2);
    ok(&r.db, &["policy", "set", "--copies", "1"]);
    ok(&r.db, &["location", "read-only", "d2"]);
    put(&r.db, "/a.txt", b"hello");
    assert_eq!(object_count(&r.disk(1)), 1);
    let drain = |from: &str, to: &str| {
        ok(&r.db, &["location", "enable", to]);
        ok(&r.db, &["location", "drain", from]);
        ok(&r.db, &["maintain", "reconcile"]);
    };
    // 搬到 d2，d1 上的文件待删除；这时取快照和备份。
    drain("d1", "d2");
    let bak = r.dir.path().join("fs.bak");
    ok(&r.db, &["metadata", "backup", bak.to_str().unwrap()]);
    ok(&r.db, &["metadata", "snapshot", "create"]);
    // 后来又搬回 d1，d2 上的删掉了。
    let file = |i: usize| {
        contents(&r.disk(i).join("object"))
            .into_keys()
            .find(|p| p.is_file())
    };
    drain("d2", "d1");
    std::fs::remove_file(file(2).unwrap()).unwrap();
    let old = r.dir.path().join("old.db");
    std::fs::rename(&r.db, &old).unwrap();
    for restore in [false, true] {
        let _ = std::fs::remove_file(&r.db);
        if restore {
            ok(&r.db, &["metadata", "restore", bak.to_str().unwrap()]);
        } else {
            let o = r.recover(&[1, 2], &[]);
            assert!(o.status.success(), "{}", text(&o));
            assert!(text(&o).contains("恢复后保护"), "{}", text(&o));
        }
        assert!(ok(&r.db, &["status"]).contains("恢复后保护"));
        // 不列出来问要不要现在就删：反正删不了。
        let now = fails(&r.db, &["maintain", "reclaim", "--now"]);
        assert!(now.contains("恢复后保护期间不删除任何文件"), "{now}");
        assert!(!now.contains("--yes"), "{now}");
        assert!(ok(&r.db, &["maintain", "reclaim"]).contains("没有回收"));
        // 强制移除也一样，不列出来问。
        for args in [&["--force"][..], &["--force", "--yes"]] {
            let args = [&["location", "remove", "d1"], args].concat();
            let why = fails(&r.db, &args);
            assert!(why.contains("恢复后保护") && !why.contains("预览"), "{why}");
        }
        fails(&r.db, &["maintain", "release-recovery-hold", "--yes"]);
        assert!(file(1).is_some());
        let out = ok(&r.db, &["check"]);
        assert!(out.contains("找回了 1 份"), "{out}");
        assert!(out.contains("恢复后保护解除"), "{out}");
        assert_eq!(r.cat("/a.txt"), b"hello");
        assert!(!ok(&r.db, &["status"]).contains("恢复后保护"));
    }
}

/// 恢复时说清楚：哪些存储位置没有给出（可能有更新的快照），给出的哪些不在恢复出的元数据库里。
#[test]
fn recovery_names_what_was_not_given_and_what_it_does_not_know() {
    let r = Rig::new(2);
    put(&r.db, "/a.txt", b"hello");
    ok(&r.db, &["metadata", "snapshot", "create"]);
    std::fs::create_dir(r.disk(3)).unwrap();
    r.add(3);
    std::fs::create_dir(r.disk(4)).unwrap();
    std::fs::rename(&r.db, r.dir.path().join("old.db")).unwrap();
    let o = r.recover(&[1, 3, 4], &[]);
    let out = text(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("没有给出 d2，那里可能有更新的快照"), "{out}");
    assert!(
        out.contains("d3 不在恢复出的元数据库里：可能是快照之后才添加的"),
        "{out}"
    );
    assert!(out.contains("d4 没有身份标记"), "{out}");
}

/// 常驻进程还在运行时元数据库文件被删掉：命令行照样找得到它，说清楚先别停、怎样保存；经它备份、
/// 取快照都行；从备份恢复之后一点没丢。
#[cfg(target_os = "linux")]
#[test]
fn a_database_deleted_under_a_running_serve_is_saved_through_it() {
    let r = Rig::new(1);
    let s = Serve::start(&r.db);
    put(&r.db, "/a.txt", b"hello");
    std::fs::remove_file(&r.db).unwrap();
    let bak = r.dir.path().join("fs.bak");
    for args in [
        vec!["location", "list"],
        vec!["metadata", "restore", bak.to_str().unwrap()],
        vec!["fs", "create"],
        vec!["serve", "--listen", "127.0.0.1:0"],
    ] {
        let out = fails(&r.db, &args);
        assert!(out.contains("先不要停止它"), "{args:?} {out}");
        assert!(out.contains("metadata backup"), "{args:?} {out}");
        assert!(!r.db.exists());
    }
    let out = text(&r.recover(&[1], &[]));
    assert!(out.contains("先不要停止它"), "{out}");
    // 转给它的照常能用。
    put(&r.db, "/b.txt", b"later");
    assert_eq!(r.cat("/b.txt"), b"later");
    let out = ok(&r.db, &["metadata", "snapshot", "create"]);
    assert!(out.contains("放到了 1 个存储位置"), "{out}");
    // 相对路径按命令行这一侧的目录算。
    let o = filestore(&r.db)
        .args(["metadata", "backup", "fs.bak"])
        .current_dir(r.dir.path())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(bak.exists());
    s.interrupt();
    for f in ["-wal", "-shm"] {
        let _ = std::fs::rename(r.beside(f), r.dir.path().join(format!("old{f}")));
    }
    ok(&r.db, &["metadata", "restore", bak.to_str().unwrap()]);
    assert_eq!(r.cat("/b.txt"), b"later");
    ok(&r.db, &["check"]);
}

/// 从最难的情形恢复，一步步照 README 做：旧的 WAL 还在、副本在快照之后搬过家、快照里记着的待删除
/// 指着后来成了唯一一份的文件、有一个存储位置一开始没接上。
#[cfg(target_os = "linux")]
#[test]
fn recovering_the_hard_way_keeps_everything_the_disks_still_have() {
    let r = Rig::new(4);
    let set = |i: usize, to: &str| {
        ok(&r.db, &["location", to, &format!("d{i}")]);
    };
    // 只让第 i 个接收新数据；`from` 给了时先排空它、搬过去。
    let only = |i: usize| (1..=4).for_each(|n| set(n, if n == i { "enable" } else { "read-only" }));
    let object_in = |i: usize, data: &[u8]| {
        contents(&r.disk(i).join("object"))
            .into_iter()
            .find(|(p, c)| p.is_file() && c == data)
            .map(|(p, _)| p)
    };
    let move_to = |from: usize, to: usize| {
        only(to);
        set(from, "drain");
        ok(&r.db, &["maintain", "reconcile"]);
        set(from, "read-only");
    };
    // back.txt 先在 d1，搬到 d2：d1 上那份等着删除。
    only(1);
    put(&r.db, "/back.txt", b"back");
    move_to(1, 2);
    only(4);
    put(&r.db, "/moved.txt", b"moved");
    only(1);
    put(&r.db, "/stay.txt", b"stay");
    ok(&r.db, &["metadata", "snapshot", "create"]);
    // 快照之后：back.txt 搬回 d1，moved.txt 搬到 d3，原来的文件都回收了；又写了一个新文件。
    move_to(2, 1);
    std::fs::remove_file(object_in(2, b"back").unwrap()).unwrap();
    move_to(4, 3);
    std::fs::remove_file(object_in(4, b"moved").unwrap()).unwrap();
    only(1);
    put(&r.db, "/after.txt", b"after");
    // 常驻进程被强杀，元数据库丢了，WAL 还在；d3 的盘没接上。
    let s = Serve::start(&r.db);
    ok(&r.db, &["file", "mkdir", "/later"]);
    drop(s);
    std::fs::remove_file(&r.db).unwrap();
    let away = r.dir.path().join("d3-away");
    std::fs::rename(r.disk(3), &away).unwrap();
    let objects = |disks: &[&Path]| -> Vec<PathBuf> {
        disks
            .iter()
            .flat_map(|d| contents(&d.join("object")).into_keys())
            .filter(|p| p.is_file())
            .collect()
    };
    let (d1, d2, d4) = (r.disk(1), r.disk(2), r.disk(4));
    let here = [d1.as_path(), &d2, &d4];
    let before = objects(&here);

    // 第 0 步没做：拒绝；做了之后恢复成。
    let o = r.recover(&[1, 2, 4], &[]);
    assert!(
        !o.status.success() && text(&o).contains("fs.db-wal"),
        "{}",
        text(&o)
    );
    assert!(!r.db.exists());
    for f in ["-wal", "-shm"] {
        std::fs::rename(r.beside(f), r.dir.path().join(format!("old.db{f}"))).unwrap();
    }
    let o = r.recover(&[1, 2, 4], &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("没有给出 d3"), "{}", text(&o));

    // 启动之后自己检查：找回 d1 上的 back.txt；d3 没接上，保护还在，moved.txt 不说丢失。
    let s = Serve::start(&r.db);
    let hold = s.wait_hold("第一次检查做完", |h| {
        h.contains("\"missing\":[\"d3\"]")
    });
    assert!(hold.contains("\"origin\":\"snapshot\""), "{hold}");
    assert_eq!(r.cat("/stay.txt"), b"stay");
    assert_eq!(r.cat("/back.txt"), b"back");
    fails(&r.db, &["file", "cat", "/moved.txt"]);
    fails(&r.db, &["file", "cat", "/after.txt"]);
    let tasks = ok(&r.db, &["task", "list"]);
    assert!(tasks.contains("可能在没查到的存储位置上"), "{tasks}");
    assert!(
        !tasks.contains("没有好副本，数据已丢失") && tasks.contains("恢复后保护："),
        "{tasks}"
    );
    assert!(ok(&r.db, &["maintain", "reclaim"]).contains("没有回收"));
    let now = objects(&here);
    assert!(before.iter().all(|p| now.contains(p)), "一个文件也没有删");
    s.interrupt();

    // 接上 d3，重新启动：再检查一次，全部认回，保护解除。
    std::fs::rename(&away, r.disk(3)).unwrap();
    let s = Serve::start(&r.db);
    s.wait_hold("保护解除", |h| h.starts_with("null"));
    assert_eq!(r.cat("/moved.txt"), b"moved");
    assert_eq!(r.cat("/back.txt"), b"back");
    assert_eq!(r.cat("/stay.txt"), b"stay");
    let out = ok(&r.db, &["check"]);
    assert!(out.contains("数据已丢失的 object 0"), "{out}");
    s.interrupt();
}

/// 恢复之后没查到的存储位置，在常驻进程运行时接上、上线：不用重新启动，自己再检查一次，保护解除。
#[test]
fn a_location_brought_online_after_a_recovery_is_checked_without_a_restart() {
    let r = Rig::new(2);
    put(&r.db, "/a.txt", b"hello");
    ok(&r.db, &["metadata", "snapshot", "create"]);
    std::fs::rename(&r.db, r.dir.path().join("old.db")).unwrap();
    let away = r.dir.path().join("d2-away");
    std::fs::rename(r.disk(2), &away).unwrap();
    assert!(r.recover(&[1], &[]).status.success());
    let s = Serve::start(&r.db);
    s.wait_hold("第一次检查做完", |h| {
        h.contains("\"missing\":[\"d2\"]")
    });
    let status = ok(&r.db, &["status"]);
    assert!(
        status.contains("恢复后保护") && status.contains("上线之后会自己再检查一次"),
        "{status}"
    );
    std::fs::rename(&away, r.disk(2)).unwrap();
    ok(&r.db, &["location", "online", "d2"]);
    s.wait_hold("保护解除", |h| h.starts_with("null"));
    s.stop();
}

/// 有的存储位置再也接不上了：做完过一次检查之后，可以从网页明确解除恢复后保护。
#[test]
fn the_hold_is_lifted_from_the_web_only_after_a_check() {
    let r = Rig::new(2);
    put(&r.db, "/a.txt", b"hello");
    ok(&r.db, &["metadata", "snapshot", "create"]);
    std::fs::rename(&r.db, r.dir.path().join("old.db")).unwrap();
    std::fs::rename(r.disk(2), r.dir.path().join("dead")).unwrap();
    assert!(r.recover(&[1], &[]).status.success());
    let s = Serve::start(&r.db);
    // 刚启动，检查还没做完：不能解除。
    let (code, body) = s.http("POST", "/api/recovery-hold/release");
    assert_eq!(code, 409, "{body}");
    s.wait_hold("检查做完", |h| h.contains("\"missing\":[\"d2\"]"));
    assert_eq!(s.http("GET", "/api/recovery-hold/release").0, 405);
    assert!(fails(&r.db, &["maintain", "release-recovery-hold"]).contains("--yes"));
    let (code, body) = s.http("POST", "/api/recovery-hold/release");
    assert_eq!(code, 200, "{body}");
    assert!(
        s.http("GET", "/api/status")
            .1
            .contains("\"recovery_hold\":null")
    );
    assert_eq!(s.http("POST", "/api/recovery-hold/release").0, 409);
}

/// 用户自己起的名字（日期最常见）和程序的临时文件再像也不删：取快照、启动、从快照恢复、从备份恢复
/// 都不动它们；从程序自己留下的临时文件恢复时，也不先把它清掉。
#[test]
fn files_the_user_named_are_never_cleaned_up() {
    let r = Rig::new(1);
    put(&r.db, "/a.txt", b"hello");
    let mine = [".snapshot-202612220614", ".recover-202612220614"].map(|s| r.beside(s));
    for m in &mine {
        ok(&r.db, &["metadata", "backup", m.to_str().unwrap()]);
    }
    let kept = |what: &str| {
        for m in &mine {
            assert!(m.exists(), "{what} 删掉了 {}", m.display());
        }
    };
    let left = |kind: &str| r.beside(&format!(".filestore-tmp-{kind}-{}", "0a".repeat(16)));
    std::fs::write(left("snapshot"), b"half").unwrap();
    ok(&r.db, &["metadata", "snapshot", "create"]);
    kept("metadata snapshot");
    assert!(!left("snapshot").exists(), "自己留下的要清掉");
    drop(Serve::start(&r.db));
    kept("serve");
    ok(&r.db, &["status"]);
    let away = |n: usize| {
        for f in ["", "-wal", "-shm"] {
            let _ = std::fs::rename(r.beside(f), r.dir.path().join(format!("old{n}.db{f}")));
        }
    };
    away(0);
    let o = r.recover(&[1], &[]);
    assert!(o.status.success(), "{}", text(&o));
    kept("metadata snapshot restore");
    for (n, source) in [&mine[0], &mine[1], &left("recover")]
        .into_iter()
        .enumerate()
    {
        away(n + 1);
        // 程序自己留下的一份临时文件其实是好的，用户拿它当来源。
        if n == 2 {
            std::fs::copy(&mine[0], source).unwrap();
        }
        // 换个写法给出来源，也认得出是同一个文件。
        let name = source.file_name().unwrap();
        let odd = r.disk(1).join("..").join(name);
        ok(&r.db, &["metadata", "restore", odd.to_str().unwrap()]);
        kept("metadata restore");
        assert!(source.exists(), "来源被删掉了");
        assert_eq!(r.cat("/a.txt"), b"hello");
    }
}

/// 恢复和检查完整性都不在数据库旁边留下 WAL 和共享内存：之后只挪开 fs.db 再恢复，不会被它们挡住。
#[test]
fn a_restored_or_verified_database_is_a_single_file() {
    let r = Rig::new(1);
    put(&r.db, "/a.txt", b"hello");
    ok(&r.db, &["metadata", "snapshot", "create"]);
    let bak = r.dir.path().join("fs.bak");
    let bak = bak.to_str().unwrap();
    ok(&r.db, &["metadata", "backup", bak]);
    let alone = |what: &str| {
        for db in [&r.db, &PathBuf::from(bak)] {
            for f in ["-wal", "-shm", "-journal"] {
                assert!(!beside(db, f).exists(), "{what} 留下了 {f}");
            }
        }
    };
    ok(&r.db, &["metadata", "check"]);
    ok(&r.db, &["metadata", "check", bak]);
    alone("metadata check");
    std::fs::remove_file(&r.db).unwrap();
    ok(&r.db, &["metadata", "restore", bak]);
    alone("metadata restore");
    std::fs::rename(&r.db, r.dir.path().join("aside.db")).unwrap();
    let o = r.recover(&[1], &[]);
    assert!(o.status.success(), "{}", text(&o));
    alone("metadata snapshot restore");
}

/// 从旧的备份恢复过之后元数据库又丢了：恢复之前那一段的快照序号更大，不能悄悄用它，请用户指定。
#[test]
fn after_an_older_backup_was_restored_the_user_says_which_history_to_use() {
    let r = Rig::new(1);
    put(&r.db, "/a.txt", b"hello");
    let bak = r.dir.path().join("fs.bak");
    ok(&r.db, &["metadata", "backup", bak.to_str().unwrap()]);
    for i in 0..3 {
        // 没有变化的不再放一份。
        put(&r.db, &format!("/{i}.txt"), b"x");
        ok(&r.db, &["metadata", "snapshot", "create"]);
    }
    std::fs::remove_file(&r.db).unwrap();
    ok(&r.db, &["metadata", "restore", bak.to_str().unwrap()]);
    put(&r.db, "/b.txt", b"later");
    let out = ok(&r.db, &["metadata", "snapshot", "create"]);
    assert!(out.contains("序号更大的快照没有清理"), "{out}");
    let names = || -> Vec<String> {
        let dir = std::fs::read_dir(r.disk(1).join("metadata")).unwrap();
        dir.map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    let names = names();
    assert_eq!(names.len(), 4);
    // 恢复之后的那一份：时间最晚的。
    let newest = names
        .iter()
        .max_by_key(|n| n.split('-').nth(3).unwrap().to_string())
        .unwrap();
    std::fs::remove_file(&r.db).unwrap();
    let out = text(&r.list(&[1]));
    assert!(
        out.contains("两段历史") && out.matches(newest.as_str()).count() == 2,
        "{out}"
    );
    let o = r.recover(&[1], &[]);
    let out = text(&o);
    assert!(!o.status.success() && !r.db.exists(), "{out}");
    assert!(names.iter().all(|n| out.contains(n.as_str())), "{out}");
    let o = r.recover(&[1], &["--snapshot", newest]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(r.cat("/b.txt"), b"later");
}
