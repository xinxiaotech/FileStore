//! 真的登记成系统服务：启动、出错退出后自己再启动、停止、卸载。
//!
//! 会改运行测试的用户的系统设置，所以平时不跑，只在 CI 和容器里跑（`tests/service/run.sh`）：
//! `cargo test -p filestore-cli --test service -- --ignored`

mod common;

use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use common::{cli, http, request};

const LISTEN: &str = "127.0.0.1:18091";

/// 一个用户只有一份登记，端口也是同一个：几个测试同时运行时一个一个来。
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

struct Fs {
    dir: tempfile::TempDir,
    /// 去掉登记之后才放开。
    _turn: MutexGuard<'static, ()>,
}

impl Fs {
    fn new() -> Self {
        // 前一个失败了，不影响这一个。
        let turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            dir: tempfile::tempdir().unwrap(),
            _turn: turn,
        }
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        c.arg("--db").arg(self.db()).args(args);
        c.env("FILESTORE_CONFIG_DIR", self.dir.path().join("conf ig"));
        c.env_remove("FILESTORE_AUTH");
        c
    }
    fn db(&self) -> std::path::PathBuf {
        self.dir.path().join("fs 100%.db")
    }
    fn ok(&self, args: &[&str]) -> String {
        let o = self.command(args).output().unwrap();
        assert!(o.status.success(), "{args:?}：{}", text(&o));
        text(&o)
    }
    fn status(&self) -> String {
        self.ok(&["service", "status"])
    }
}

/// 中途失败也不留下登记。
impl Drop for Fs {
    fn drop(&mut self) {
        let _ = self.command(&["service", "uninstall"]).output();
    }
}

fn text(o: &Output) -> String {
    let all = [&o.stdout[..], &o.stderr[..]].concat();
    String::from_utf8_lossy(&all).into_owned()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < Duration::from_secs(60), "等不到：{what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn answers() -> bool {
    std::net::TcpStream::connect(LISTEN).is_ok()
}

/// 强行结束监听着的那个进程。
#[cfg(unix)]
fn kill(db: &std::path::Path) {
    let found = Command::new("pgrep")
        .args([
            "-f",
            &format!("^[^ ]*filestore --db {} serve", db.display()),
        ])
        .output()
        .unwrap();
    let pid = String::from_utf8(found.stdout).unwrap();
    let pid = pid.trim();
    assert!(!pid.is_empty() && !pid.contains('\n'), "{pid:?}");
    let done = Command::new("kill").args(["-9", pid]).status().unwrap();
    assert!(done.success());
}

#[test]
#[ignore = "会改这个用户的系统设置"]
fn a_registered_service_starts_stops_and_leaves_nothing_behind() {
    let fs = Fs::new();
    let install = ["service", "install", "--listen", LISTEN];

    // 元数据库还没有时不登记。
    let o = fs.command(&install).output().unwrap();
    assert!(
        !o.status.success() && text(&o).contains("还不存在"),
        "{}",
        text(&o)
    );
    assert!(fs.status().contains("没有登记"));

    cli(&fs.db(), &["fs", "create"]);
    let said = fs.ok(&install);
    assert!(
        said.contains("已启动") && said.contains("没有设置，只接受"),
        "{said}"
    );
    assert_eq!(http(LISTEN, "GET", "/api/status", &[], b"").0, 200);
    assert!(fs.status().contains("状态：在运行"), "{}", fs.status());

    // 重新登记，带上登录；再登记一次时沿用。
    let o = fs
        .command(&install)
        .env("FILESTORE_AUTH", "me:se cret%")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let said = fs.ok(&install);
    assert!(said.contains("沿用以前记下的"), "{said}");
    assert_eq!(http(LISTEN, "GET", "/api/status", &[], b"").0, 401);
    let login = ("Authorization", "Basic bWU6c2UgY3JldCU=");
    assert_eq!(request(LISTEN, "GET", "/api/status", &[login], b"").0, 200);
    // 密码只在只有本人能读的文件里。
    assert!(!fs.status().contains("cret"));

    // 出错退出的，系统再启动它。
    #[cfg(unix)]
    {
        kill(&fs.db());
        until("停下", || !answers());
        until("又启动", answers);
    }

    let said = fs.ok(&["service", "stop"]);
    assert!(said.contains("已停止"), "{said}");
    assert!(!answers());
    assert!(fs.status().contains("没有在运行"), "{}", fs.status());
    // 正常停下的，过一会儿也不会自己又起来。
    std::thread::sleep(Duration::from_secs(12));
    assert!(!answers());

    // 别的 serve 在用时说清楚。
    let (other, _) = common::serve(&fs.db(), &[]);
    let o = fs.command(&["service", "start"]).output().unwrap();
    assert!(
        !o.status.success() && text(&o).contains("正被另一个 serve"),
        "{}",
        text(&o)
    );
    assert!(fs.status().contains("正由另外运行的"), "{}", fs.status());
    drop(other);

    fs.ok(&["service", "start"]);
    assert!(answers());

    // 端口被占着时说起不来，写出原因。
    fs.ok(&["service", "stop"]);
    let taken = std::net::TcpListener::bind(LISTEN).unwrap();
    let o = fs.command(&["service", "start"]).output().unwrap();
    assert!(
        !o.status.success() && text(&o).contains(LISTEN),
        "{}",
        text(&o)
    );
    drop(taken);

    fs.ok(&["service", "uninstall"]);
    assert!(fs.status().contains("没有登记"));
    until("停下", || !answers());
    // Windows 上刚退出的进程可能还没有放开它的日志。
    until("配置目录空了", || {
        std::fs::read_dir(fs.dir.path().join("conf ig")).is_ok_and(|mut d| d.next().is_none())
    });
    // 数据还在。
    cli(&fs.db(), &["file", "ls", "/"]);
}

/// 在网页上登记：不影响正在运行的，下次由系统启动的是同一个。
#[test]
#[ignore = "会改这个用户的系统设置"]
fn registering_from_the_web_leaves_the_running_one_alone() {
    let fs = Fs::new();
    cli(&fs.db(), &["fs", "create"]);
    let mut serve = fs.command(&["serve", "--listen", LISTEN]);
    serve.stderr(std::process::Stdio::piped());
    let mut server = common::Server(serve.spawn().unwrap());
    common::web_address(&mut server.0);
    let state = || {
        let (code, body) = http(LISTEN, "GET", "/api/service", &[], b"");
        assert_eq!(code, 200);
        String::from_utf8(body).unwrap()
    };
    assert!(state().contains("\"not-registered\""), "{}", state());
    let (code, body) = http(LISTEN, "POST", "/api/service/register", &[common::X], b"");
    assert_eq!(code, 200, "{}", String::from_utf8_lossy(&body));
    assert!(state().contains("\"registered\""), "{}", state());
    assert!(server.0.try_wait().unwrap().is_none());
    assert!(fs.status().contains("正由另外运行的"), "{}", fs.status());

    drop(server);
    fs.ok(&["service", "start"]);
    assert!(state().contains("\"registered\""), "{}", state());
    fs.ok(&["service", "uninstall"]);
    until("停下", || !answers());
}

/// 开机就启动：linger 是这里打开的才关掉。
#[cfg(target_os = "linux")]
#[test]
#[ignore = "会改这个用户的系统设置"]
fn starting_at_boot_turns_lingering_on_and_off_again() {
    let fs = Fs::new();
    let lingers = || {
        let o = Command::new("sh")
            .args(["-c", "loginctl show-user $(id -u) --property=Linger"])
            .output()
            .unwrap();
        String::from_utf8(o.stdout).unwrap().trim() == "Linger=yes"
    };
    cli(&fs.db(), &["fs", "create"]);
    let install = ["service", "install", "--listen", LISTEN];
    let at_boot = [&install[..], &["--boot"]].concat();
    let before = lingers();
    let said = fs.ok(&at_boot);
    assert_eq!(
        said.contains("为此打开了 systemd 的 linger"),
        !before,
        "{said}"
    );
    assert!(lingers());
    assert!(fs.status().contains("开机时自动启动"));
    fs.ok(&install);
    assert_eq!(lingers(), before);
    fs.ok(&at_boot);
    let said = fs.ok(&["service", "uninstall"]);
    assert_eq!(
        said.contains("关掉了登记时打开的 linger"),
        !before,
        "{said}"
    );
    assert_eq!(lingers(), before);
}
