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
        .args(["file", "put", path])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(data).unwrap();
    assert!(c.wait().unwrap().success());
}

/// 测试自己起的常驻进程。丢掉时强杀，当作断电。
struct Serve(Child);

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
        loop {
            let Some(Ok(l)) = lines.next() else {
                let _ = child.kill();
                let _ = child.wait();
                panic!("serve 没有起来：{seen}");
            };
            seen += &l;
            seen.push('\n');
            if l.contains("网页界面：http://") {
                break;
            }
        }
        std::thread::spawn(move || lines.for_each(drop));
        Serve(child)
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
        ok(&db, &["fs", "reserve", "0"]);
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

    /// `metadata recover` 加上从这几个存储位置恢复的参数。
    fn recover_args(&self, disks: &[usize], more: &[&str]) -> Vec<String> {
        let mut v = vec!["metadata".to_string(), "recover".into()];
        for i in disks {
            v.push("--from".into());
            v.push(self.disk(*i).display().to_string());
        }
        v.extend(more.iter().map(|s| s.to_string()));
        v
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
    ok(&r.db, &["metadata", "snapshot"]);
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
    ok(&r.db, &["metadata", "verify"]);
    // 从备份恢复同样能用，备份文件本身一个字节也没变。
    let other = r.dir.path().join("other.db");
    let before = std::fs::read(&bak).unwrap();
    ok(&other, &["metadata", "restore", bak_arg]);
    ok(&other, &["metadata", "verify"]);
    assert_eq!(std::fs::read(&bak).unwrap(), before);
    assert!(!beside(&bak, "-wal").exists() && !beside(&bak, "-shm").exists());
}
