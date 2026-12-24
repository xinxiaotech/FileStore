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
    /// 网页界面的地址。
    addr: String,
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
            addr: String::new(),
            said: Arc::default(),
        };
        r.ok(&["fs", "create"]);
        r.ok(&["fs", "set", "--reserve", "0"]);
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
        self.start_at("127.0.0.1:0");
    }

    fn start_at(&mut self, listen: &str) {
        let mut child = self
            .command(&["serve", "--listen", listen])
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
                if let Some((_, addr)) = l.split_once("网页界面：http://") {
                    let addr = addr.split(['/', ' ']).next().unwrap();
                    let _ = tx.send(addr.to_string());
                }
                said.lock().unwrap().push_str(&(l + "\n"));
            }
        });
        self.addr = rx
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("serve 没有起来：{}", self.said.lock().unwrap()));
    }

    /// 一次网页请求；`form` 是表单编码的请求体。除了导出主密钥的回答，都算“打印过的”。
    fn http(&self, method: &str, target: &str, form: &str) -> (u16, String) {
        let mut s = std::net::TcpStream::connect(&self.addr).unwrap();
        write!(
            s,
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nX-Requested-With: filestore\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{form}",
            self.addr,
            form.len()
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        let (head, body) = out.split_once("\r\n\r\n").unwrap();
        if !target.contains("/master/export") {
            self.said.lock().unwrap().push_str(body);
        }
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, body.to_string())
    }

    fn post(&self, target: &str, form: &str) -> String {
        let (status, body) = self.http("POST", target, form);
        assert_eq!(status, 200, "{target}：{body}");
        body
    }

    fn encryption(&self) -> String {
        let (status, body) = self.http("GET", "/api/encryption", "");
        assert_eq!(status, 200, "{body}");
        body
    }

    /// 在网页上准备、导出、确认一把主密钥，返回各组。
    fn back_up_on_the_page(&self, fresh: &str) -> Vec<String> {
        let id = field(
            &self.post(&format!("/api/encryption/master/prepare{fresh}"), ""),
            "id",
        );
        let shown = self.post(&format!("/api/encryption/master/export?id={id}"), "");
        let list = shown.split("\"groups\":[").nth(1).unwrap();
        let groups: Vec<String> = list[..list.find(']').unwrap()]
            .split(',')
            .map(|g| g.trim_matches('"').to_string())
            .collect();
        assert_eq!(groups.len(), 14);
        assert!(field(&shown, "file_text").contains(&groups[0]));
        let confirm = format!("/api/encryption/master/confirm?id={id}");
        let wrong = format!("group=3:{}&group=11:00000", groups[2]);
        assert_eq!(self.http("POST", &confirm, &wrong).0, 409);
        let right = format!("group=3:{}&group=11:{}", groups[2], groups[10]);
        // 写在地址里的不收：地址会被记下来。
        let (status, _) = self.http("POST", &format!("{confirm}&group=3:AAAAA"), &right);
        assert_eq!(status, 400);
        self.post(&confirm, &right);
        groups
    }

    /// 强行结束，当作断电。
    fn kill(&mut self) {
        if let Some(mut c) = self.serve.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn put(&self, name: &str, data: &[u8]) {
        let (ok, text) = self.with_input(&["file", "put", "-", name], data);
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
        // 从标准输入给：写在参数里会留在进程列表和 shell 的历史里。
        let typed = format!("3={}\n11={}\n", groups[2], groups[10]);
        let (ok, e) = self.with_input(&["key", "confirm"], typed.as_bytes());
        assert!(ok, "{e}");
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

/// JSON 里一个字符串字段的值（第一次出现的）。
fn field(json: &str, name: &str) -> String {
    let rest = json.split(&format!("\"{name}\":\"")).nth(1);
    let rest = rest.unwrap_or_else(|| panic!("没有 {name}：{json}"));
    rest[..rest.find('"').unwrap()].to_string()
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
    r.ok(&["policy", "set", "--copies", "2"]);
    r.start();
    r.put(&format!("/{FILE_NAME}"), content(1).as_bytes());
    assert_eq!(r.cat(&format!("/{FILE_NAME}")), content(1));
    // 没有加密的 b 上的快照也加密：里面有全部文件名。
    r.ok(&["metadata", "snapshot", "create"]);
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
    let recover = ["metadata", "snapshot", "restore", "--from", &from];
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
    // 没有加密的旧快照随后也换掉。
    r.wait_for("数据和快照都换过来", || {
        r.ok(&["key", "status"]).contains("a：加密\n")
    });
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
    assert!(
        said.contains("还要用它打开") && said.contains("a：上面的元数据库快照"),
        "{said}"
    );
    r.wait_for("旧主密钥没有用了", || {
        !r.ok(&["key", "status"]).contains("别扔")
    });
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

    // 最后一个加密的：快照之后也不加密，要明说才停用。
    let e = r.fails(&["location", "encrypt", "a", "off"]);
    assert!(e.contains("快照") && e.contains("--yes"), "{e}");
    assert!(r.ok(&["key", "status"]).contains("a：加密"));
    r.ok(&["location", "encrypt", "a", "off", "--yes"]);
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
    // 输错了不算确认过。
    let confirm = |first: &str| {
        let typed = format!("1={first}\n13={}\n", groups[12]);
        r.with_input(&["key", "confirm"], typed.as_bytes()).0
    };
    assert!(!confirm("AAAAA") && confirm(groups[0]));
    r.add("a", &["--encrypt"]);
    r.put(&format!("/{FILE_NAME}"), b"x");
    let (sealed, plain) = (r.at("sealed"), r.at("plain.db"));
    let said = r.ok(&["metadata", "backup", sealed.to_str().unwrap()]);
    assert!(said.contains("加密"), "{said}");
    r.ok(&["metadata", "backup", "--plain", plain.to_str().unwrap()]);
    assert!(!contains(&sealed, FILE_NAME.as_bytes()));
    assert!(contains(&plain, FILE_NAME.as_bytes()));
    // 这台机器上有主密钥：不用给。
    r.ok(&["metadata", "check", sealed.to_str().unwrap()]);
    std::fs::remove_dir_all(r.at("config")).unwrap();
    r.fails(&["metadata", "check", sealed.to_str().unwrap()]);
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

/// 换主密钥之后说的是实情：手动备份、没有更新的存储位置还要旧的；都不要了才说可以不要。
#[test]
fn the_old_master_key_can_go_only_when_nothing_needs_it() {
    let r = Rig::new();
    let first = r.back_up_master(&[]);
    r.add("a", &["--encrypt"]);
    r.add("b", &[]);
    r.put("/x", b"x");
    r.ok(&["metadata", "snapshot", "create"]);
    let kept = r.at("by-hand");
    r.ok(&["metadata", "backup", kept.to_str().unwrap()]);
    // 没有加密的 b 离线：上面的快照也是旧主密钥锁着的。
    std::fs::rename(r.at("b"), r.at("b-away")).unwrap();
    r.back_up_master(&["--new"]);
    let said = r.ok(&["key", "change"]);
    assert!(!said.contains("可以不要"), "{said}");
    assert!(
        said.contains("b：上面的元数据库快照") && said.contains("by-hand"),
        "{said}"
    );
    std::fs::rename(r.at("b-away"), r.at("b")).unwrap();
    r.ok(&["metadata", "snapshot", "create"]);
    let s = r.ok(&["key", "status"]);
    assert!(!s.contains("b：不加密，") && s.contains("by-hand"), "{s}");
    r.ok(&["metadata", "backup", r.at("again").to_str().unwrap()]);
    // 新做的一份不用旧的；以前那份照样要。
    let s = r.ok(&["key", "status"]);
    assert!(s.contains("1 份") && s.contains("by-hand"), "{s}");
    r.back_up_master(&["--new"]);
    r.ok(&["metadata", "snapshot", "create"]);
    r.assert_nothing_leaked(&[&first]);
}

/// 说了 --new 就总是另做一把：以前准备好、没有换上的那把也可能被人看到过。
#[test]
fn asking_for_a_new_master_key_never_gives_one_prepared_before() {
    let r = Rig::new();
    let first = r.back_up_master(&[]);
    r.add("a", &["--encrypt"]);
    let second = r.back_up_master(&["--new"]);
    let third = r.back_up_master(&["--new"]);
    assert!(third != second && third != first);
    r.ok(&["key", "change", "--leaked"]);
    let now = r.ok(&["key", "backup"]);
    assert!(now.contains(&third[..7].join("-")), "换上的不是最后那把");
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
    // 网页接口没有说要不要加密时一样：网络上的驱动加密，本地目录不加密。
    std::fs::create_dir_all(r.at("local")).unwrap();
    for (name, driver, at) in [
        ("net2", "example-dir", "remote2"),
        ("plain", "local-dir", "local"),
    ] {
        let at = r.at(at).display().to_string().replace('\\', "%5C");
        let add = format!("/api/location/add?name={name}&driver={driver}");
        r.post(&add, &format!("config=path%3D{at}"));
    }
    let s = r.ok(&["key", "status"]);
    assert!(
        s.contains("net2：加密") && s.contains("plain：不加密"),
        "{s}"
    );
    r.put(&format!("/{FILE_NAME}"), content(1).as_bytes());
    r.ok(&["metadata", "snapshot", "create"]);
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

/// 全部在网页上做：备份、启用、换主密钥、怀疑泄露、导入；回答里除了导出那一次都没有密钥。
#[test]
fn the_web_page_can_do_everything_and_shows_the_key_only_when_asked() {
    let mut r = Rig::new();
    r.add("a", &[]);
    r.start();
    r.put(&format!("/{FILE_NAME}"), content(1).as_bytes());
    let s = r.encryption();
    assert!(
        s.contains("\"current\":null") && s.contains("\"pending\":null"),
        "{s}"
    );
    // 还没有备份：不能启用，不能添加加密的，什么也没有留下。
    let (status, e) = r.http("POST", "/api/location/encryption?name=a&to=on", "");
    assert!(status == 409 && e.contains("备份主密钥"), "{e}");
    std::fs::create_dir_all(r.at("b")).unwrap();
    let path = r.at("b").display().to_string().replace('\\', "%5C");
    let add = "/api/location/add?name=b&driver=local-dir&enable=1&encrypt=1";
    let config = format!("config=path%3D{path}");
    assert_ne!(r.http("POST", add, &config).0, 200);
    assert!(files(&r.at("b")).is_empty());

    let first = r.back_up_on_the_page("");
    r.post(add, &config);
    let (_, l) = r.http("GET", "/api/locations", "");
    assert!(
        l.contains("\"encrypted\":true") && l.contains("\"encrypted\":false"),
        "{l}"
    );
    let on = r.post("/api/location/encryption?name=a&to=on", "");
    assert!(on.contains("\"left_count\":1"), "{on}");
    assert_eq!(
        r.http("POST", "/api/location/encryption?name=a&to=maybe", "")
            .0,
        400
    );
    let rewritten = || {
        let s = r.encryption();
        !s.contains("\"left_count\":1") && s.contains("\"running\":null")
    };
    r.wait_for("后台自己换过来", rewritten);
    // 没有等着备份的，不能换。
    let (status, _) = r.http("POST", "/api/encryption/master/change", "");
    assert_eq!(status, 409);

    let second = r.back_up_on_the_page("");
    let said = r.post("/api/encryption/master/change", "");
    // 数据用的密钥马上换好，快照随后换：换好之前旧的还用得上。
    assert!(!said.contains("\"keys\""), "{said}");
    r.wait_for("旧主密钥没有用了", || {
        r.encryption().matches("\"behind\":[]").count() == 2
    });
    let third = r.back_up_on_the_page("?fresh=1");
    r.post("/api/encryption/master/change?leaked=1", "");
    // 旧文件要过了宽限期才回收，那之后才算换完（核心库里用假的时钟测）；这里看数据和快照都换了。
    r.wait_for("数据和快照都换掉", || {
        let s = r.encryption();
        s.contains("\"snapshots_left\":[]")
            && s.matches("\"left_count\":0").count() == 2
            && s.contains("\"running\":null")
    });

    let (sealed, plain) = (r.at("sealed"), r.at("plain.db"));
    for (at, more) in [(&sealed, ""), (&plain, "&plain=1")] {
        let at = at.display().to_string().replace('\\', "%5C");
        r.post(&format!("/api/metadata/backup?path={at}{more}"), "");
    }
    assert!(!contains(&sealed, FILE_NAME.as_bytes()) && contains(&plain, FILE_NAME.as_bytes()));
    std::fs::remove_file(&plain).unwrap();

    // 换了机器，元数据库还在：页面说缺哪一把，导入就接着用。
    r.kill();
    std::fs::remove_dir_all(r.at("config")).unwrap();
    r.start();
    let (_, s) = r.http("GET", "/api/status", "");
    let missing = field(&s, "master_key_missing");
    assert!(r.encryption().contains(&missing));
    let import = "/api/encryption/master/import";
    let mut typo = third.clone();
    typo[4] = "00000".into();
    let (status, e) = r.http("POST", import, &format!("key={}", typo.join("+")));
    assert!(status == 409 && e.contains("第 5 组"), "{e}");
    let other = Rig::new().back_up_master(&[]);
    let (status, e) = r.http("POST", import, &format!("key={}", other.join("-")));
    assert!(status == 409 && e.contains("不是这个文件系统"), "{e}");
    let said = r.post(import, &format!("key={}", third.join("-")));
    assert!(said.contains("\"failed\":[]"), "{said}");
    assert_eq!(r.cat(&format!("/{FILE_NAME}")), content(1));
    r.assert_nothing_leaked(&[&first, &second, &third]);
}

/// 没有设置登录时，别的机器伪造了请求里的 Host 也不能启用、停用加密，不能取主密钥。
#[test]
fn another_machine_can_not_switch_encryption_without_a_login() {
    // 经这台机器对外的地址连自己，和别的机器连过来一样不是本机回环。只问路由，不发东西。
    let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let own = udp
        .connect("192.0.2.1:9")
        .and_then(|()| udp.local_addr())
        .map(|a| a.ip());
    let Some(own) = own.ok().filter(|ip| !ip.is_loopback()) else {
        eprintln!("跳过：这台机器没有对外的地址");
        return;
    };
    let mut r = Rig::new();
    r.back_up_master(&[]);
    r.add("a", &["--encrypt"]);
    r.start_at("0.0.0.0:0");
    let port = r.addr.rsplit(':').next().unwrap().to_string();
    for target in [
        "/api/location/encryption?name=a&to=off",
        "/api/encryption/master/prepare",
    ] {
        let mut s = std::net::TcpStream::connect(format!("{own}:{port}")).unwrap();
        write!(
            s,
            "POST {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             X-Requested-With: filestore\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 403"), "{target}：{out}");
        assert!(out.contains("只有本机能看和改主密钥"), "{out}");
    }
    assert!(r.ok(&["key", "status"]).contains("a：加密"));
}

/// 主密钥和备份都没有了：先说清哪些读不出来，确定了才用新的重新开始；以后找到旧的，导入就能读。
#[test]
fn encryption_starts_over_after_the_master_key_is_lost() {
    let mut r = Rig::new();
    let first = r.back_up_master(&[]);
    r.add("a", &["--encrypt"]);
    r.start();
    r.put("/old.txt", content(1).as_bytes());
    r.kill();
    let lost = files(&r.at("a/object"));
    let forget = |r: &Rig| std::fs::remove_dir_all(r.at("config")).unwrap();
    forget(&r);

    // 不经常驻进程。
    assert!(r.ok(&["key", "status"]).contains("--lost"));
    r.fails(&["key", "backup"]);
    let second = r.back_up_master(&["--new"]);
    let e = r.fails(&["key", "change"]);
    assert!(e.contains("key import"), "{e}");
    let e = r.fails(&["key", "change", "--lost"]);
    assert!(e.contains("a 上 1 份") && e.contains("别处没有"), "{e}");
    let said = r.ok(&["key", "change", "--lost", "--yes"]);
    assert!(said.contains("存储位置 a 接入了"), "{said}");
    r.fails(&["key", "change", "--lost", "--yes"]);
    r.put("/new.txt", content(2).as_bytes());
    assert_eq!(r.cat("/new.txt"), content(2));
    r.fails(&["file", "cat", "/old.txt"]);

    // 又丢了一次，这次从网页上。
    forget(&r);
    r.start();
    let s = r.encryption();
    assert!(s.contains("\"only_count\":2"), "{s}");
    let (status, _) = r.http("POST", "/api/encryption/master/prepare", "");
    assert_eq!(status, 409);
    let third = r.back_up_on_the_page("?fresh=1");
    r.post("/api/encryption/master/change?lost=1", "");
    r.put("/newer.txt", content(3).as_bytes());
    assert_eq!(r.cat("/newer.txt"), content(3));
    assert!(lost.iter().all(|f| f.exists()));

    for (key, name, n) in [(&first, "/old.txt", 1), (&second, "/new.txt", 2)] {
        let form = format!("key={}", key.join("-"));
        r.post("/api/encryption/master/import", &form);
        assert_eq!(r.cat(name), content(n));
    }
    r.wait_for("都用新的主密钥加密", || {
        let s = r.encryption();
        s.contains("\"lost\":null") && s.contains("\"left_count\":0")
    });
    r.assert_nothing_leaked(&[&first, &second, &third]);
}

/// 挂载着读写时启用、换主密钥、停用加密：文件一直对，重新挂载之后也对。
#[cfg(target_os = "linux")]
#[test]
fn a_mount_reads_and_writes_the_same_while_encryption_is_switched() {
    use std::os::unix::fs::FileExt;
    let fuse = Command::new("fusermount3").arg("-V").output();
    if !Path::new("/dev/fuse").exists() || !fuse.is_ok_and(|o| o.status.success()) {
        eprintln!("跳过：这台机器上不能挂载");
        return;
    }
    let mut r = Rig::new();
    let master = r.back_up_master(&[]);
    r.add("a", &[]);
    let mnt = r.at("mnt");
    std::fs::create_dir(&mnt).unwrap();
    let mount = |r: &mut Rig| {
        let child = r
            .command(&["mount", mnt.to_str().unwrap()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        r.serve = Some(child);
        let begun = Instant::now();
        while !std::fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .contains(mnt.to_str().unwrap())
        {
            assert!(begun.elapsed() < Duration::from_secs(60), "没有挂上");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let unmount = |r: &mut Rig| {
        r.wait_for("卸载", || {
            let mut c = Command::new("fusermount3");
            c.arg("-u").arg(&mnt).stderr(Stdio::null());
            c.status().unwrap().success()
        });
        assert!(r.serve.take().unwrap().wait().unwrap().success());
    };
    mount(&mut r);
    let mut want = content(1).into_bytes();
    let path = mnt.join(FILE_NAME);
    std::fs::write(&path, &want).unwrap();
    let mut change = |step: usize| {
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        let part = format!("改过的第 {step} 段").into_bytes();
        f.write_all_at(&part, (step * 7001) as u64).unwrap();
        f.sync_all().unwrap();
        want[step * 7001..step * 7001 + part.len()].copy_from_slice(&part);
        assert_eq!(std::fs::read(&path).unwrap(), want, "第 {step} 步");
        want.clone()
    };
    change(1);
    r.ok(&["location", "encrypt", "a", "on"]);
    change(2);
    r.ok(&["maintain", "rewrite"]);
    change(3);
    let second = r.back_up_master(&["--new"]);
    r.ok(&["key", "change", "--leaked"]);
    change(4);
    r.ok(&["maintain", "rewrite"]);
    let want = change(5);
    unmount(&mut r);
    mount(&mut r);
    assert_eq!(std::fs::read(&path).unwrap(), want);
    r.ok(&["location", "encrypt", "a", "off", "--yes"]);
    r.ok(&["maintain", "rewrite"]);
    unmount(&mut r);
    mount(&mut r);
    assert_eq!(std::fs::read(&path).unwrap(), want);
    unmount(&mut r);
    r.assert_nothing_leaked(&[&master, &second]);
}
