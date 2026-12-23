//! 端到端：加密，用真实的命令行进程和常驻进程。

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PLAINTEXT: &str = "KNOWN-PLAINTEXT-MARKER";
const FILE_NAME: &str = "very-secret-file-name.txt";

struct Rig {
    dir: tempfile::TempDir,
    serve: Option<Child>,
    /// 命令和常驻进程打印过的全部东西：里面不能有密钥和内容。
    said: Arc<Mutex<String>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Rig {
    fn new() -> Self {
        let r = Self {
            dir: tempfile::tempdir().unwrap(),
            serve: None,
            said: Arc::default(),
        };
        r.ok(&["fs", "create"]);
        r.ok(&["fs", "reserve", "0"]);
        r
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        c.env("FILESTORE_CONFIG_DIR", self.at("config"))
            .arg("--db")
            .arg(self.at("fs.db"))
            .args(args);
        c
    }

    /// 返回成功没有，和打印的全部。
    fn with_input(&self, args: &[&str], input: &[u8]) -> (bool, String) {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // 不读输入就结束的命令，写到一半会断。
        let _ = child.stdin.take().unwrap().write_all(input);
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string()
            + &String::from_utf8_lossy(&out.stderr);
        // 专门显示主密钥、读出内容的命令不算。
        if args[..2] != ["key", "backup"] && args[..2] != ["file", "cat"] {
            self.said.lock().unwrap().push_str(&text);
        }
        (out.status.success(), text)
    }

    fn ok(&self, args: &[&str]) -> String {
        let (ok, text) = self.with_input(args, b"");
        assert!(ok, "{args:?} 失败：{text}");
        text
    }

    fn fails(&self, args: &[&str]) -> String {
        let (ok, text) = self.with_input(args, b"");
        assert!(!ok, "{args:?} 应当失败：{text}");
        text
    }

    fn start(&mut self) {
        let mut child = self
            .command(&["serve", "--listen", "127.0.0.1:0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        self.serve = Some(child);
        let said = self.said.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Some(Ok(l)) = lines.next() {
                if l.contains("网页界面：http://") {
                    let _ = tx.send(());
                }
                said.lock().unwrap().push_str(&(l + "\n"));
            }
        });
        rx.recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("serve 没有起来：{}", self.said.lock().unwrap()));
    }

    /// 强行结束，当作断电。
    fn kill(&mut self) {
        if let Some(mut c) = self.serve.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn put(&self, name: &str, data: &[u8]) {
        let (ok, text) = self.with_input(&["file", "put", name], data);
        assert!(ok, "{text}");
    }

    fn cat(&self, name: &str) -> String {
        self.ok(&["file", "cat", name])
    }

    fn add(&self, name: &str, more: &[&str]) -> String {
        std::fs::create_dir_all(self.at(name)).unwrap();
        let path = format!("path={}", self.at(name).display());
        let args = [
            &[
                "location",
                "add",
                name,
                "--enable",
                "--driver",
                "local-dir",
                "-c",
                &path,
            ],
            more,
        ];
        self.ok(&args.concat())
    }

    /// 备份主密钥并确认，返回它的各组。
    fn back_up_master(&self, more: &[&str]) -> Vec<String> {
        let text = self.ok(&[&["key", "backup"], more].concat());
        let groups: Vec<String> = text
            .lines()
            .filter(|l| l.len() == 7 * 6 - 1 && l.split('-').count() == 7)
            .flat_map(|l| l.split('-').map(str::to_string))
            .collect();
        assert_eq!(groups.len(), 14, "{text}");
        let (a, b) = (format!("3={}", groups[2]), format!("11={}", groups[10]));
        self.ok(&["key", "confirm", &a, &b]);
        groups
    }

    fn wait_for(&self, what: &str, f: impl Fn() -> bool) {
        let begun = Instant::now();
        while !f() {
            assert!(
                begun.elapsed() < Duration::from_secs(120),
                "等不到：{what}。{}",
                self.said.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn assert_nothing_leaked(&self, masters: &[&[String]]) {
        let said = self.said.lock().unwrap().clone();
        for groups in masters {
            for g in *groups {
                assert!(!said.contains(g.as_str()), "打印过主密钥的一组");
            }
        }
        assert!(!said.contains(PLAINTEXT));
        let config = std::fs::read_to_string(only_key_file(&self.at("config/keys"))).unwrap();
        for hex in config
            .split("\"secret\": \"")
            .skip(1)
            .map(|s| s.split('"').next().unwrap())
        {
            assert_eq!(hex.len(), 64);
            assert!(!said.contains(hex));
            for f in files(self.dir.path()) {
                if !f.starts_with(self.at("config")) {
                    assert!(!contains(&f, hex.as_bytes()), "{}", f.display());
                }
            }
        }
    }
}

fn only_key_file(dir: &Path) -> PathBuf {
    let mut all = files(dir);
    all.retain(|p| p.extension().is_some_and(|e| e == "json"));
    assert_eq!(all.len(), 1);
    all.remove(0)
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match e.path().is_dir() {
            true => out.extend(files(&e.path())),
            false => out.push(e.path()),
        }
    }
    out
}

fn contains(file: &Path, needle: &[u8]) -> bool {
    let mut bytes = Vec::new();
    let _ = std::fs::File::open(file).and_then(|mut f| f.read_to_end(&mut bytes));
    bytes.windows(needle.len()).any(|w| w == needle)
}

fn found_in(dir: &Path, needle: &str) -> bool {
    files(dir).iter().any(|f| contains(f, needle.as_bytes()))
}

fn content(n: usize) -> String {
    (0..2000)
        .map(|i| format!("{PLAINTEXT} {n} {i}\n"))
        .collect()
}

#[test]
fn encryption_is_set_up_used_and_survives_the_loss_of_the_machine() {
    let mut r = Rig::new();
    // 没有备份过主密钥：说清楚先做什么，什么也没有添加。
    std::fs::create_dir_all(r.at("a")).unwrap();
    let path = format!("path={}", r.at("a").display());
    let e = r.fails(&[
        "location",
        "add",
        "a",
        "--encrypt",
        "--driver",
        "local-dir",
        "-c",
        &path,
    ]);
    assert!(e.contains("key backup"), "{e}");
    assert!(files(&r.at("a")).is_empty());
    let master = r.back_up_master(&[]);
    r.add("a", &["--encrypt"]);
    r.add("b", &[]);
    r.ok(&["fs", "policy", "--copies", "2"]);
    r.start();
    r.put(&format!("/{FILE_NAME}"), content(1).as_bytes());
    assert_eq!(r.cat(&format!("/{FILE_NAME}")), content(1));
    // 没有加密的 b 上的快照也加密：里面有全部文件名。
    r.ok(&["metadata", "snapshot"]);
    for at in ["a", "b"] {
        assert!(!found_in(&r.at(at), FILE_NAME), "{at}");
    }
    assert!(!found_in(&r.at("a"), PLAINTEXT));
    r.wait_for("第二份", || files(&r.at("b/object")).len() == 1);
    let s = r.ok(&["key", "status"]);
    assert!(s.contains("a：加密") && s.contains("b：不加密"), "{s}");
    let e = r.fails(&["metadata", "restore", "x"]);
    assert!(e.contains("已存在") || e.contains("正在"), "{e}");
    r.assert_nothing_leaked(&[&master]);

    // 机器没了：只剩主密钥和 a。
    r.kill();
    for f in files(r.dir.path()) {
        if !f.starts_with(r.at("a")) {
            std::fs::remove_file(f).unwrap();
        }
    }
    let from = r.at("a").display().to_string();
    let recover = ["metadata", "recover", "--from", &from];
    let e = r.fails(&recover);
    assert!(e.contains("主密钥"), "{e}");
    let mut wrong = master.clone();
    wrong[4] = "00000".into();
    let (ok, e) = r.with_input(&recover, wrong.join("-").as_bytes());
    assert!(!ok && e.contains("第 5 组"), "{e}");
    let (ok, e) = r.with_input(&recover, master.join(" ").to_lowercase().as_bytes());
    assert!(ok, "{e}");
    // 恢复时给过了，不用再导入。
    r.start();
    assert_eq!(r.cat(&format!("/{FILE_NAME}")), content(1));
    r.put("/after.txt", content(2).as_bytes());
    assert!(!found_in(&r.at("a"), PLAINTEXT));
}

#[test]
fn a_running_service_switches_encryption_and_keys_while_files_stay_readable() {
    let mut r = Rig::new();
    r.add("a", &[]);
    r.start();
    for i in 0..5 {
        r.put(&format!("/{i}"), content(i).as_bytes());
    }
    // 重写要等旧文件过几分钟才回收，测试里直接看新的写好了没有。
    let old: Vec<PathBuf> = files(&r.at("a/object"));
    // 压缩过的，明文不在里面：看文件名对不对得上就行。
    assert_eq!(old.len(), 5);
    let master = r.back_up_master(&[]);
    let said = r.ok(&["location", "encrypt", "a", "on"]);
    assert!(
        said.contains("恢复工具"),
        "要说明旧内容可能找得回来：{said}"
    );
    r.put("/new", content(9).as_bytes());
    r.ok(&["maintain", "rewrite"]);
    let s = r.ok(&["key", "status"]);
    assert!(s.contains("a：加密\n"), "{s}");
    for i in 0..5 {
        assert_eq!(r.cat(&format!("/{i}")), content(i));
    }
    // 中途强行结束，再启动接着用。
    r.ok(&["location", "encrypt", "a", "renew"]);
    r.kill();
    r.start();
    r.wait_for("自己接着重写", || {
        r.ok(&["key", "status"]).contains("a：加密\n")
    });
    for i in 0..5 {
        assert_eq!(r.cat(&format!("/{i}")), content(i));
    }

    // 换主密钥：新的没有确认备份之前不能换。
    r.fails(&["key", "change"]);
    let second = r.back_up_master(&["--new"]);
    assert_ne!(second, master);
    let said = r.ok(&["key", "change"]);
    assert!(said.contains("旧主密钥的备份可以不要了"), "{said}");
    r.kill();
    std::fs::rename(r.at("config"), r.at("config-gone")).unwrap();
    r.start();
    let s = r.ok(&["location", "status"]);
    assert!(s.contains("主密钥"), "{s}");
    let (ok, e) = r.with_input(&["key", "import"], master.join("-").as_bytes());
    // 是这个文件系统以前的那一把：收下，但打不开现在的，说清楚还要哪一把。
    assert!(ok && e.contains("a 还没有接入"), "{e}");
    let (ok, e) = r.with_input(&["key", "import"], second.join("-").as_bytes());
    assert!(ok && e.contains("a 接入了"), "{e}");
    assert_eq!(r.cat("/new"), content(9));
    std::fs::remove_dir_all(r.at("config-gone")).unwrap();
    r.assert_nothing_leaked(&[&master, &second]);

    r.ok(&["location", "encrypt", "a", "off"]);
    r.ok(&["maintain", "rewrite"]);
    assert_eq!(r.cat("/new"), content(9));
}

#[test]
fn backups_are_encrypted_unless_asked_and_need_the_master_key() {
    let r = Rig::new();
    let file = r.at("master.txt").display().to_string();
    r.ok(&["key", "backup", "--file", &file]);
    let text = std::fs::read_to_string(&file).unwrap();
    let groups: Vec<&str> = text
        .lines()
        .filter(|l| l.split('-').count() == 7)
        .flat_map(|l| l.split('-'))
        .collect();
    let (a, b) = (format!("1={}", groups[0]), format!("13={}", groups[12]));
    // 输错了不算确认过。
    r.fails(&["key", "confirm", "1=AAAAA", &b]);
    r.ok(&["key", "confirm", &a, &b]);
    r.add("a", &["--encrypt"]);
    r.put(&format!("/{FILE_NAME}"), b"x");
    let (sealed, plain) = (r.at("sealed"), r.at("plain.db"));
    let said = r.ok(&["metadata", "backup", sealed.to_str().unwrap()]);
    assert!(said.contains("加密"), "{said}");
    r.ok(&["metadata", "backup", "--plain", plain.to_str().unwrap()]);
    assert!(!contains(&sealed, FILE_NAME.as_bytes()));
    assert!(contains(&plain, FILE_NAME.as_bytes()));
    // 这台机器上有主密钥：不用给。
    r.ok(&["metadata", "verify", sealed.to_str().unwrap()]);
    std::fs::remove_dir_all(r.at("config")).unwrap();
    r.fails(&["metadata", "verify", sealed.to_str().unwrap()]);
    let _ = std::fs::remove_file(r.at("fs.db"));
    r.ok(&[
        "metadata",
        "restore",
        "--master-key-file",
        &file,
        sealed.to_str().unwrap(),
    ]);
    assert!(r.ok(&["file", "ls", "/"]).contains(FILE_NAME));
    assert_eq!(r.cat(&format!("/{FILE_NAME}")), "x");
}

/// 例子驱动：它看到的只有加密过的；声明在网络上的默认加密。
#[test]
fn an_external_driver_only_ever_sees_encrypted_content() {
    let python = ["python3", "python"].into_iter().find(|p| {
        Command::new(p)
            .args(["-c", "import sys; sys.exit(sys.version_info < (3, 8))"])
            .status()
            .is_ok_and(|s| s.success())
    });
    let Some(python) = python else {
        eprintln!("跳过：这台机器上没有 Python 3.8 或更新的");
        return;
    };
    let mut r = Rig::new();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../drivers/example-dir");
    let own = r.at("config/drivers/example-dir");
    std::fs::create_dir_all(&own).unwrap();
    let manifest = std::fs::read_to_string(source.join("driver.json"))
        .unwrap()
        .replace("[\"python3\"", &format!("[\"{python}\""))
        .replace("[\"python\"", &format!("[\"{python}\""))
        .replace("\"concurrency\"", "\"network\": true,\n  \"concurrency\"");
    std::fs::write(own.join("driver.json"), manifest).unwrap();
    std::fs::copy(source.join("driver.py"), own.join("driver.py")).unwrap();
    r.ok(&["driver", "enable", "example-dir", "--yes"]);
    let path = format!("path={}", r.at("remote").display());
    let add = |more: &[&str]| {
        let args = [
            &[
                "location",
                "add",
                "net",
                "--enable",
                "--driver",
                "example-dir",
                "-c",
                &path,
            ],
            more,
        ]
        .concat();
        r.with_input(&args, b"")
    };
    let (ok, e) = add(&[]);
    assert!(
        !ok && e.contains("key backup") && e.contains("--no-encrypt"),
        "{e}"
    );
    let master = r.back_up_master(&[]);
    let (ok, e) = add(&[]);
    assert!(ok && e.contains("加密"), "{e}");
    r.start();
    r.put(&format!("/{FILE_NAME}"), content(1).as_bytes());
    r.ok(&["metadata", "snapshot"]);
    r.ok(&["location", "encrypt", "net", "renew"]);
    r.ok(&["maintain", "rewrite"]);
    assert_eq!(r.cat(&format!("/{FILE_NAME}")), content(1));
    let remote = r.at("remote");
    assert!(
        files(&remote.join("object")).len() == 2 && !files(&remote.join("metadata")).is_empty()
    );
    assert!(!found_in(&remote, PLAINTEXT) && !found_in(&remote, FILE_NAME));
    r.assert_nothing_leaked(&[&master]);
}
