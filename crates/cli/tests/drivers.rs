//! 端到端：装上、启用一个外部驱动，经命令行和运行中的 `serve` 用它。用仓库里的 Python 例子，没有装
//! Python 时跳过。

use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn python() -> Option<&'static str> {
    let found = ["python3", "python"].into_iter().find(|p| {
        Command::new(p)
            .args(["-c", "import sys; sys.exit(sys.version_info < (3, 8))"])
            .status()
            .is_ok_and(|s| s.success())
    });
    if found.is_none() {
        eprintln!("跳过：这台机器上没有 Python 3.8 或更新的");
    }
    found
}

struct Rig {
    dir: tempfile::TempDir,
    serve: Option<Child>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(mut c) = self.serve.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Rig {
    /// 装上例子，还没有启用。
    fn new(python: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../drivers/example-dir");
        let own = dir.path().join("config/drivers/example-dir");
        std::fs::create_dir_all(&own).unwrap();
        let manifest = std::fs::read_to_string(source.join("driver.json"))
            .unwrap()
            .replace("[\"python3\"", &format!("[\"{python}\""))
            .replace("[\"python\"", &format!("[\"{python}\""));
        std::fs::write(own.join("driver.json"), manifest).unwrap();
        std::fs::copy(source.join("driver.py"), own.join("driver.py")).unwrap();
        let r = Self { dir, serve: None };
        r.ok(&["fs", "create"]);
        r.ok(&["fs", "set", "--reserve", "0"]);
        r
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        c.env("FILESTORE_CONFIG_DIR", self.dir.path().join("config"))
            .arg("--db")
            .arg(self.dir.path().join("fs.db"))
            .args(args)
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let e = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.success(), "{args:?}：{e}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?} 应当失败");
        String::from_utf8_lossy(&out.stderr).to_string()
    }

    fn start(&mut self) -> String {
        self.start_with_login("")
    }

    /// `login` 是 `用户名:密码`，空的是不设。
    fn start_with_login(&mut self, login: &str) -> String {
        let mut serve = self.command(&["serve", "--listen", "127.0.0.1:0"]);
        if !login.is_empty() {
            serve.env("FILESTORE_AUTH", login);
        }
        let mut child = serve.stderr(Stdio::piped()).spawn().unwrap();
        let mut err = std::io::BufReader::new(child.stderr.take().unwrap());
        self.serve = Some(child);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            while err.read_line(&mut line).is_ok_and(|n| n > 0) {
                if let Some(a) = line.trim().strip_prefix("网页界面：http://") {
                    let _ = tx.send(a.trim_end_matches('/').to_string());
                }
                line.clear();
            }
        });
        rx.recv_timeout(Duration::from_secs(60)).unwrap()
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    fn write_file(&self, name: &str, data: &[u8]) {
        let from = self.dir.path().join("in");
        std::fs::write(&from, data).unwrap();
        self.ok(&["file", "put", from.to_str().unwrap(), name]);
    }
}

fn http(addr: &str, method: &str, target: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    let host = if headers.iter().any(|(k, _)| *k == "Host") {
        String::new()
    } else {
        format!("Host: {addr}\r\n")
    };
    let extra: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    s.write_all(
        format!(
            "{method} {target} HTTP/1.1\r\n{host}X-Requested-With: filestore\r\nContent-Length: 0\r\n{extra}\r\n"
        )
        .as_bytes(),
    )
    .unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    let code = raw.split(' ').nth(1).unwrap().parse().unwrap();
    (code, raw.split_once("\r\n\r\n").unwrap().1.to_string())
}

fn text_field(json: &str, name: &str) -> String {
    let key = format!("\"{name}\":\"");
    let at = json.find(&key).unwrap_or_else(|| panic!("{name}：{json}")) + key.len();
    json[at..at + json[at..].find('"').unwrap()].to_string()
}

#[test]
fn a_driver_is_enabled_tested_used_and_disabled_from_the_command_line() {
    let Some(python) = python() else { return };
    let r = Rig::new(python);
    let place = r.dir.path().join("place");
    let path = format!("path={}", place.display());
    let add = [
        "location",
        "add",
        "ext",
        "--driver",
        "example-dir",
        "-c",
        &path,
        "--enable",
    ];
    assert!(r.ok(&["driver", "list"]).contains("没有启用"));
    assert!(
        r.fails(&add)
            .contains("filestore driver enable example-dir")
    );
    assert!(
        r.fails(&["driver", "enable", "example-dir"])
            .contains("--yes")
    );
    let said = r.ok(&["driver", "enable", "example-dir", "--yes"]);
    assert!(
        said.contains("以你的权限") && said.contains("driver.py"),
        "{said}"
    );

    let tested = r.ok(&[
        "driver",
        "test",
        "example-dir",
        "-c",
        &path,
        "--big",
        "300000",
    ]);
    assert!(tested.contains("全部通过"), "{tested}");
    assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);

    assert!(
        r.fails(&[&add[..5], &["-c", "way=x"]].concat())
            .contains("way")
    );
    r.ok(&add);
    r.write_file("/a", b"through a program");
    assert_eq!(r.ok(&["file", "cat", "/a"]), "through a program");
    assert!(place.join("object").exists());

    let e = r.fails(&["driver", "disable", "example-dir"]);
    assert!(e.contains("ext"), "{e}");
    r.ok(&["location", "offline", "ext"]);
    r.ok(&["driver", "disable", "example-dir"]);
    let e = r.fails(&["location", "online", "ext"]);
    assert!(e.contains("没有启用"), "{e}");
}

#[test]
fn a_running_service_takes_up_a_driver_enabled_later_and_only_from_this_machine() {
    let Some(python) = python() else { return };
    let mut r = Rig::new(python);
    let place = r.dir.path().join("place");
    r.ok(&["driver", "enable", "example-dir", "--yes"]);
    let path = format!("path={}", place.display());
    r.ok(&[
        "location",
        "add",
        "ext",
        "--driver",
        "example-dir",
        "-c",
        &path,
        "--enable",
    ]);
    // 程序更新了：启动时不运行它，存储位置离线，说明原因。
    let program = r.config().join("drivers/example-dir/driver.py");
    let mut text = std::fs::read(&program).unwrap();
    text.extend_from_slice(b"\n# new version\n");
    std::fs::write(&program, text).unwrap();
    let addr = r.start();
    let (_, list) = http(&addr, "GET", "/api/drivers", &[]);
    assert!(
        list.contains("\"state\":\"changed\"") && list.contains("\"used_by\":[\"ext\"]"),
        "{list}"
    );
    assert!(r.ok(&["location", "status"]).contains("重新启用"));

    let (_, info) = http(&addr, "GET", "/api/drivers/info", &[]);
    assert!(info.contains("\"cannot_enable\":null"), "{info}");
    let proxied = [("X-Real-IP", "192.0.2.1")];
    let (_, info) = http(&addr, "GET", "/api/drivers/info", &proxied);
    assert!(info.contains("不是在这台机器上"), "{info}");
    let enable = format!(
        "/api/drivers/enable?name=example-dir&fingerprint={}",
        text_field(&list, "fingerprint")
    );
    // 经过代理来的、别的网页发的、没说是哪个网页发的（代理不一定留下痕迹）、看过的不是现在这份的，
    // 都不行。
    let here = format!("http://{addr}");
    let page = [("Origin", here.as_str())];
    for h in [
        &[page[0], ("X-Forwarded-For", "192.0.2.1")][..],
        &[("Origin", "https://nas.example.com")],
        &[("Origin", "null")],
        &[],
    ] {
        assert_eq!(http(&addr, "POST", &enable, h).0, 403, "{h:?}");
    }
    let stale = format!(
        "/api/drivers/enable?name=example-dir&fingerprint={}",
        "0".repeat(64)
    );
    assert_eq!(http(&addr, "POST", &stale, &page).0, 409);
    assert_eq!(http(&addr, "GET", &enable, &page).0, 405);
    assert_eq!(http(&addr, "POST", &enable, &page).0, 200);
    // 在用着：不能停用。存储位置自己恢复。
    let disable = "/api/drivers/disable?name=example-dir";
    assert_eq!(http(&addr, "POST", disable, &[]).0, 409);
    let begun = Instant::now();
    while !r.ok(&["location", "status"]).contains("ext  在线") {
        assert!(begun.elapsed() < Duration::from_secs(90), "没有自动上线");
        std::thread::sleep(Duration::from_millis(300));
    }
    r.write_file("/b", b"after the update");
    assert_eq!(r.ok(&["file", "cat", "/b"]), "after the update");
}

/// 设了登录的服务可以经代理从别处用，那里的网页登录了也不能启用驱动，告诉用户怎么办。
#[test]
fn having_logged_in_is_not_enough_to_enable_a_driver_from_elsewhere() {
    let Some(python) = python() else { return };
    let mut r = Rig::new(python);
    let addr = r.start_with_login("u:p");
    let login = ("Authorization", "Basic dTpw");
    let (_, list) = http(&addr, "GET", "/api/drivers", &[login]);
    let enable = format!(
        "/api/drivers/enable?name=example-dir&fingerprint={}",
        text_field(&list, "fingerprint")
    );
    let here = format!("http://{addr}");
    for h in [
        &[login, ("Origin", "https://nas.example.com")][..],
        &[login],
        &[login, ("Origin", &here), ("Host", "nas.example.com")],
    ] {
        let (code, body) = http(&addr, "POST", &enable, h);
        assert_eq!(code, 403, "{h:?}");
        assert!(
            body.contains("filestore driver enable example-dir"),
            "{body}"
        );
    }
    let page = [login, ("Origin", here.as_str())];
    assert_eq!(http(&addr, "POST", &enable, &page).0, 200);
}

/// 一个存储位置的驱动查空间、接入都没有回应：别的照样启动，启动中也停得下来。
#[cfg(unix)]
#[test]
fn a_driver_that_does_not_answer_holds_up_neither_the_start_nor_ctrl_c() {
    let Some(python) = python() else { return };
    let mut r = Rig::new(python);
    let path = format!("path={}", r.dir.path().join("place").display());
    r.ok(&["driver", "enable", "example-dir", "--yes"]);
    r.ok(&[
        "location",
        "add",
        "ext",
        "--driver",
        "example-dir",
        "-c",
        &path,
    ]);
    let program = r.config().join("drivers/example-dir/driver.py");
    let original = std::fs::read_to_string(&program).unwrap();
    let hang_in = |op: &str| {
        let hangs = format!("def {op}(request, body):\n    import time; time.sleep(1000)\n");
        let text = original.replace(&format!("def {op}(request, body):\n"), &hangs);
        assert_ne!(text, original);
        std::fs::write(&program, text).unwrap();
        r.ok(&["driver", "enable", "example-dir", "--yes"]);
    };
    let interrupt = |c: &mut Child| {
        let sent = Command::new("kill")
            .args(["-INT", &c.id().to_string()])
            .status();
        assert!(sent.unwrap().success());
        let begun = Instant::now();
        assert!(c.wait().unwrap().success());
        begun.elapsed()
    };

    hang_in("op_claim");
    let mut child = r
        .command(&["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // 接入最多要等两分钟：这时还没有接入完。
    std::thread::sleep(Duration::from_secs(3));
    assert!(child.try_wait().unwrap().is_none());
    let took = interrupt(&mut child);
    assert!(took < Duration::from_secs(20), "{took:?}");

    hang_in("op_stat");
    let begun = Instant::now();
    r.start();
    let took = begun.elapsed();
    assert!(took < Duration::from_secs(40), "{took:?}");
    assert!(r.ok(&["location", "status"]).contains("ext  在线"));
    let took = interrupt(r.serve.as_mut().unwrap());
    assert!(took < Duration::from_secs(40), "{took:?}");
}

/// 测试中途按 Ctrl-C：写下的都删掉；连按两次说清楚留下了什么。
#[cfg(unix)]
#[test]
fn interrupting_a_test_cleans_up_or_says_what_is_left() {
    let Some(python) = python() else { return };
    let r = Rig::new(python);
    let place = r.dir.path().join("place");
    // 写得很慢，好在写到一半时打断；撤销标记也慢，第二次打断时清理还没有做完。
    let program = r.config().join("drivers/example-dir/driver.py");
    let text = std::fs::read_to_string(&program).unwrap();
    let slow = text.replace(
        "def op_put(request, body):\n",
        "def op_put(request, body):\n    import time; time.sleep(5)\n",
    );
    assert_ne!(text, slow);
    let text = slow;
    let slow = text.replace(
        "def op_uninit(request, body):\n",
        "def op_uninit(request, body):\n    import time; time.sleep(5)\n",
    );
    assert_ne!(text, slow);
    std::fs::write(&program, slow).unwrap();
    r.ok(&["driver", "enable", "example-dir", "--yes"]);
    let path = format!("path={}", place.display());
    let run = |times: u32| {
        let mut child = r
            .command(&["driver", "test", "example-dir", "-c", &path])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let begun = Instant::now();
        let marked = || {
            let dirs = std::fs::read_dir(&place).into_iter().flatten().flatten();
            dirs.into_iter()
                .any(|d| d.path().join(".location").exists())
        };
        while !marked() {
            assert!(begun.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(500));
        let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut said = String::new();
        for _ in 0..times {
            let sent = Command::new("kill")
                .args(["-INT", &child.id().to_string()])
                .status();
            assert!(sent.unwrap().success());
            // 等它说收到了再按下一次：挨得太近的两次，系统可能只送到一次。
            while !said.contains("再按一次 Ctrl-C") {
                assert_ne!(stderr.read_line(&mut said).unwrap(), 0, "{said}");
            }
        }
        stderr.read_to_string(&mut said).unwrap();
        assert!(!child.wait().unwrap().success());
        said
    };
    let said = run(1);
    assert!(said.contains("写下的都删掉了"), "{said}");
    assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);

    let said = run(2);
    let left = std::fs::read_dir(&place).unwrap().next().unwrap().unwrap();
    assert!(said.contains(left.path().to_str().unwrap()), "{said}");
}
