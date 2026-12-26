//! `service`：把 `serve` 登记给操作系统，由它在登录后（Linux 上也可以在开机时）启动。
//!
//! 每个平台用系统自己的办法，一个平台一个后端：Linux 是 systemd，macOS 是 launchd，Windows 是注册表里
//! 登录时运行的那一项。登记的内容只在系统那里（Windows 上另有一个文件），这里不另外记：看状态、卸载都读
//! 它，所以手工删掉了也不会对不上。不是这条命令写的登记不动。
//!
//! 一个用户只登记一个。

use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Subcommand;

use crate::cli::Failure;
use crate::{daemon_lock, local_config};

mod from_web;
mod launchd;
mod systemd;
mod windows;

#[cfg(target_os = "macos")]
use launchd as os;
#[cfg(windows)]
use windows as os;
// 别的 Unix 没有 systemd 时，运行它会说明。
#[cfg(not(any(target_os = "macos", windows)))]
use systemd as os;

pub(crate) use from_web::FromWeb;

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// 登记并马上启动：以后登录后自动运行 serve
    ///
    /// 用 --db 指定的（或默认的）元数据库，它要已经存在。已经登记过同一个的，按这次给的重新登记。
    /// 运行这条命令时设置了环境变量 FILESTORE_AUTH 的，把它记进本机配置目录里只有你能读的文件，服务
    /// 用它登录；没有设置时沿用上次记下的。
    Install {
        /// 网页界面监听的地址
        #[arg(long, value_name = "地址", default_value = "127.0.0.1:8080")]
        listen: String,
        /// 开机就启动，不等登录（只有 Linux 有）；退出登录后也继续运行
        ///
        /// 会打开 systemd 的 linger：你的用户服务都会这样，不只是 FileStore。打开时列出别的受影响的；卸载，或者
        /// 不加它重新登记时关掉。原来就开着的不动。
        #[arg(long)]
        boot: bool,
    },
    /// 停止并去掉登记，不动文件系统和它的数据
    Uninstall,
    /// 有没有登记、在不在运行、日志在哪里
    Status,
    /// 启动登记了的服务
    Start,
    /// 停止登记了的服务，下次登录（或开机）时照样启动
    Stop,
    /// 按登记的文件启动，然后退出：Windows 登录时运行的就是它
    #[command(hide = true)]
    Launch { file: PathBuf },
}

/// 登记的内容：运行哪个程序，什么参数，什么环境变量。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Plan {
    program: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
}

/// 系统那里登记着的。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Installed {
    plan: Plan,
    boot: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Running,
    Stopped,
    /// 出错退出了，系统可能过一会儿再启动它。
    Failed(String),
}

impl Plan {
    /// 参数 `name` 后面的那个。
    fn value(&self, name: &str) -> Option<&str> {
        let at = self.args.iter().position(|a| a == name)?;
        self.args.get(at + 1).map(String::as_str)
    }

    fn db(&self) -> Option<&Path> {
        self.value("--db").map(Path::new)
    }

    fn command_line(&self) -> String {
        let quoted = |s: &String| match s.contains(char::is_whitespace) {
            true => format!("\"{s}\""),
            false => s.clone(),
        };
        let all = std::iter::once(&self.program).chain(&self.args);
        all.map(quoted).collect::<Vec<_>>().join(" ")
    }
}

/// 停下最多等多久：和系统关机时给它的一样。超过了由系统强行结束。
const STOP_WAIT: Duration = Duration::from_secs(120);

pub(crate) fn service(db: &Option<PathBuf>, cmd: ServiceCommand) -> Result<(), Failure> {
    match cmd {
        ServiceCommand::Install { listen, boot } => install(db, &listen, boot),
        ServiceCommand::Uninstall => uninstall(),
        ServiceCommand::Status => status(),
        ServiceCommand::Start => {
            let i = registered()?;
            let db = i.plan.db().map(Path::to_path_buf);
            if state(&i) == State::Running {
                println!("已经在运行");
                return Ok(());
            }
            if let Some(db) = &db {
                refuse_other_daemon(db)?;
            }
            os::start(&i)?;
            wait_ready(&i)
        }
        ServiceCommand::Stop => {
            let i = registered()?;
            if state(&i) == State::Stopped {
                println!("没有在运行");
                return Ok(());
            }
            os::stop(&i)?;
            println!("已停止；{}照样启动", when(i.boot));
            Ok(())
        }
        ServiceCommand::Launch { file } => windows::launch(&file),
    }
}

/// `serve` 一开始时调用，返回的要留到它退出。只在 Windows 上有用，见那里的说明。
pub(crate) fn hold_lock() -> Result<Option<std::fs::File>, Failure> {
    windows::hold_lock()
}

fn when(boot: bool) -> &'static str {
    match boot {
        true => "下次开机时",
        false => "下次登录后",
    }
}

fn registered() -> Result<Installed, Failure> {
    os::read()?.ok_or_else(|| "没有登记，先运行 filestore service install".into())
}

fn state(i: &Installed) -> State {
    os::state(i)
}

/// 记着登录（`用户名:密码`）的文件。
fn auth_file() -> Result<PathBuf, Failure> {
    Ok(local_config::dir()?.join("service-auth"))
}

fn text(p: &Path) -> Result<String, Failure> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("路径不是有效的 UTF-8，登记不了：{}", p.display()))?;
    match s.contains(char::is_control) {
        true => Err(format!("路径里有控制字符，登记不了：{s:?}")),
        false => Ok(s.into()),
    }
}

/// 别的 serve、mount 正在用这个元数据库时，服务启动不了。
fn refuse_other_daemon(db: &Path) -> Result<(), Failure> {
    match daemon_lock::held(db) {
        true => Err(format!(
            "{} 正被另一个 serve、mount 或正在改动数据的命令使用；先停止它，再运行这条命令",
            db.display()
        )),
        false => Ok(()),
    }
}

/// 用 Nix 装的程序会出现在哪些目录里：升级之后这些路径不变，指向新的程序。
fn nix_profiles() -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = [
        "/run/current-system/sw/bin",
        "/nix/var/nix/profiles/default/bin",
    ]
    .map(Into::into)
    .into();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        all.push(home.join(".nix-profile/bin"));
        all.push(home.join(".local/state/nix/profile/bin"));
        if let Some(name) = home.file_name() {
            all.push(Path::new("/etc/profiles/per-user").join(name).join("bin"));
        }
    }
    all
}

/// 以后还在的路径。`/nix/store` 里的在升级、清理旧版本之后就没有了，换成 `profiles` 里指向它的那个。
fn lasting(program: PathBuf, profiles: &[PathBuf]) -> Result<PathBuf, Failure> {
    if !program.starts_with("/nix/store") {
        return Ok(program);
    }
    same_program(&program, profiles).ok_or_else(|| {
        format!(
            "这个程序在 {}，升级、清理旧版本之后这个路径就没有了，不能登记。NixOS 上在系统配置里用 \
             services.filestore；或者先装进系统或用户的 profile，再用装好的那个登记。刚升级过的，重新启动服务再试",
            program.display()
        )
    })
}

fn same_program(program: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    let real = program.canonicalize().ok()?;
    let mut all = dirs.iter().map(|d| d.join(program.file_name().unwrap()));
    all.find(|p| p.canonicalize().is_ok_and(|r| r == real))
}

const WEBDAV: &str = "--webdav";

/// 服务用的登录。
enum Login {
    None,
    /// `用户名:密码`，要记下来。
    New(String),
    /// 用以前记下的。
    Kept,
}

/// 要登记的内容；新的登录在这里记下。
fn plan(db: &Path, listen: &str, webdav: bool, login: &Login) -> Result<Plan, Failure> {
    let program = std::env::current_exe().map_err(|e| format!("找不到这个程序在哪里：{e}"))?;
    if !program.exists() {
        return Err(format!(
            "运行中的程序已经不在原来的地方（{}），可能是刚升级过；重新启动服务之后再登记",
            program.display()
        ));
    }
    let program = lasting(program, &nix_profiles())?;
    let mut args = vec!["--db".into(), text(db)?, "serve".into()];
    args.extend(["--listen".into(), listen.into()]);
    if webdav {
        args.push(WEBDAV.into());
    }
    let mut env = vec![(
        local_config::DIR_VAR.to_string(),
        text(&local_config::dir()?)?,
    )];
    // 系统启动它时的搜索路径很短，外部驱动要的程序（例如 rclone）可能找不到。Windows 上本来就用用户的。
    if cfg!(unix)
        && let Ok(path) = std::env::var("PATH")
        && !path.contains(char::is_control)
    {
        env.push(("PATH".into(), path));
    }
    if !matches!(login, Login::None) {
        let auth = auth_file()?;
        args.extend(["--auth-file".into(), text(&auth)?]);
        if let Login::New(v) = login {
            filestore_web::check_login(v)?;
            write_private(&auth, &format!("{v}\n"))?;
        }
    }
    Ok(Plan {
        program: text(&program)?,
        args,
        env,
    })
}

fn install(db: &Option<PathBuf>, listen: &str, boot: bool) -> Result<(), Failure> {
    let db = db
        .as_ref()
        .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?;
    let db = std::path::absolute(db).map_err(|e| format!("{}：{e}", db.display()))?;
    os::check(boot)?;
    if !db.exists() {
        return Err(format!(
            "{} 还不存在：先用 filestore fs create 创建，或者运行 filestore serve 在网页上创建",
            db.display()
        ));
    }
    let old = os::read()?;
    if let Some(other) = old.as_ref().and_then(|o| o.plan.db()).filter(|d| *d != db) {
        return Err(format!(
            "已经登记了另一个文件系统的服务（{}），一个用户只能登记一个；先运行 filestore service uninstall",
            other.display()
        ));
    }
    let running = old.as_ref().is_some_and(|o| state(o) != State::Stopped);
    if !running {
        refuse_other_daemon(&db)?;
    }
    let login = match std::env::var("FILESTORE_AUTH") {
        Ok(v) if !v.is_empty() => Login::New(v),
        _ if old.is_some() && auth_file()?.exists() => Login::Kept,
        _ => Login::None,
    };
    // 在网页上登记时带着的。
    let webdav = old
        .as_ref()
        .is_some_and(|o| o.plan.args.iter().any(|a| a == WEBDAV));
    let new = Installed {
        plan: plan(&db, listen, webdav, &login)?,
        boot,
    };
    if running && let Some(o) = &old {
        os::stop(o)?;
    }
    for l in os::write(&new)? {
        println!("{l}");
    }
    println!(
        "已登记，{}自动启动：{}",
        if boot { "开机时" } else { "登录后" },
        os::place()?
    );
    let auth = auth_file()?;
    match login {
        Login::None => println!("登录：没有设置，只接受这台机器上的连接"),
        Login::New(_) => println!(
            "登录：用环境变量 FILESTORE_AUTH 里的，记在 {}",
            auth.display()
        ),
        Login::Kept => println!("登录：沿用以前记下的，在 {}", auth.display()),
    }
    os::start(&new)
        .and_then(|()| wait_ready(&new))
        .map_err(|e| format!("登记好了，但现在没有启动起来：{e}"))
}

fn uninstall() -> Result<(), Failure> {
    let Some(i) = os::read()? else {
        println!("没有登记，什么也没有做");
        return Ok(());
    };
    if state(&i) != State::Stopped {
        os::stop(&i)?;
    }
    for l in os::remove(&i)? {
        println!("{l}");
    }
    let auth = auth_file()?;
    if i.plan.value("--auth-file").map(Path::new) == Some(&auth) {
        remove_file(&auth)?;
    }
    println!("已停止并去掉登记。文件系统、它的数据和自动挂载的记录都没有动");
    Ok(())
}

fn status() -> Result<(), Failure> {
    let Some(i) = os::read()? else {
        println!("没有登记。用 filestore service install 登记，以后登录后自动启动");
        return Ok(());
    };
    println!(
        "已登记，{}自动启动：{}",
        if i.boot { "开机时" } else { "登录后" },
        os::place()?
    );
    println!("运行：{}", i.plan.command_line());
    if !Path::new(&i.plan.program).exists() {
        println!("注意：这个程序不在了，启动不了；用新的程序再运行一次 filestore service install");
    }
    match state(&i) {
        State::Running => println!("状态：在运行"),
        State::Stopped if i.plan.db().is_some_and(daemon_lock::held) => {
            println!("状态：没有在运行；这个文件系统正由另外运行的 serve 或 mount 使用");
        }
        State::Stopped => println!("状态：没有在运行"),
        State::Failed(why) => println!("状态：出错退出（{why}）"),
    }
    println!("日志：{}", os::log_hint()?);
    Ok(())
}

/// 等到它开始提供服务，或者看出它起不来。
fn wait_ready(i: &Installed) -> Result<(), Failure> {
    const LONGEST: Duration = Duration::from_secs(20);
    let listen = i.plan.value("--listen").unwrap_or_default();
    let begun = Instant::now();
    // 端口被别的程序占着时也连得上，要过一会儿它才退出：连着两次都好才算。
    let mut good = 0;
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let now = state(i);
        if let State::Failed(why) = now {
            return Err(format!(
                "出错退出（{why}）。日志：{}\n{}",
                os::log_hint()?,
                os::last_lines()
            ));
        }
        let ready =
            now == State::Running && i.plan.db().is_some_and(daemon_lock::held) && answers(listen);
        good = if ready { good + 1 } else { 0 };
        if good == 2 {
            println!("已启动，网页界面：http://{listen}/");
            return Ok(());
        }
        if begun.elapsed() > LONGEST {
            return match now {
                State::Running => {
                    println!(
                        "已启动，还在接入存储位置；好了之后网页界面在 http://{listen}/。日志：{}",
                        os::log_hint()?
                    );
                    Ok(())
                }
                _ => Err(format!(
                    "没有在运行。日志：{}\n{}",
                    os::log_hint()?,
                    os::last_lines()
                )),
            };
        }
    }
}

/// 在这台机器上连得上监听的地址。
fn answers(listen: &str) -> bool {
    let local = listen
        .replace("0.0.0.0:", "127.0.0.1:")
        .replace("[::]:", "[::1]:");
    let Ok(mut all) = local.to_socket_addrs() else {
        return false;
    };
    all.any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(1)).is_ok())
}

/// 等 `done`，最多 [`STOP_WAIT`] 再加一点。
#[cfg_attr(
    not(any(target_os = "macos", windows)),
    expect(dead_code, reason = "systemctl 自己等")
)]
fn wait_stopped(mut done: impl FnMut() -> bool) -> Result<(), Failure> {
    let begun = Instant::now();
    while !done() {
        if begun.elapsed() > STOP_WAIT + Duration::from_secs(10) {
            return Err("等了两分钟还没有停下".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// 运行系统的一个命令，返回它的标准输出；失败时带出它说的。
fn tool(program: &str, args: &[&str]) -> Result<String, Failure> {
    let shown = || format!("{program} {}", args.join(" "));
    let out = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("运行 {} 失败：{e}", shown()))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(format!("{} 失败：{}", shown(), said.trim()))
}

fn write_file(path: &Path, text: &str) -> Result<(), Failure> {
    write_with(path, text, 0o644)
}

fn write_private(path: &Path, text: &str) -> Result<(), Failure> {
    write_with(path, text, 0o600)
}

/// 先写临时文件再改名：中途出错时原来的不受影响。
fn write_with(path: &Path, text: &str, mode: u32) -> Result<(), Failure> {
    use std::io::Write;
    let fail = |e: std::io::Error| format!("写 {} 失败：{e}", path.display());
    let dir = path.parent().expect("在一个目录里");
    std::fs::create_dir_all(dir).map_err(fail)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    // 上次没有写完留下的，权限不一定对。
    let _ = std::fs::remove_file(&tmp);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, mode);
    #[cfg(not(unix))]
    let _ = mode;
    let written = (|| {
        let mut f = o.open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.map_err(fail)
}

/// 读一个可能没有的文件。
fn read_file(path: &Path) -> Result<Option<String>, Failure> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("读 {} 失败：{e}", path.display())),
    }
}

fn remove_file(path: &Path) -> Result<(), Failure> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("删除 {} 失败：{e}", path.display()))
        }
        _ => Ok(()),
    }
}

/// 登记的文件不是这条命令写的，或者被改得看不懂了。
fn not_ours(path: &Path) -> Failure {
    format!(
        "{} 不是 filestore service install 写的，或者改过了，没有动它；不要了的话，先停掉它、移走这个文件",
        path.display()
    )
}

/// 一个日志文件的最后几行。
#[cfg_attr(
    not(any(target_os = "macos", windows)),
    expect(dead_code, reason = "日志在 journal 里")
)]
fn tail(path: &Path) -> String {
    let text = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

#[cfg(test)]
fn example() -> Installed {
    Installed {
        plan: Plan {
            program: "/opt/File Store/filestore".into(),
            args: [
                "--db",
                "/home/user/a \"b\" 100% $HOME \\ <&>'/数据.db",
                "serve",
                "--listen",
                "127.0.0.1:8080",
            ]
            .map(String::from)
            .into(),
            env: vec![("PATH".into(), "/usr/bin:/opt/a b/bin".into())],
        },
        boot: false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_program_from_nix_is_registered_by_a_path_that_lasts() {
        let dir = tempfile::tempdir().unwrap();
        let at = |p: &str| dir.path().join(p);
        for d in ["store", "old", "now"] {
            std::fs::create_dir(at(d)).unwrap();
        }
        std::fs::write(at("store/filestore"), "").unwrap();
        std::fs::write(at("old/filestore"), "").unwrap();
        std::os::unix::fs::symlink(at("store/filestore"), at("now/filestore")).unwrap();
        let program = at("store/filestore");
        let dirs = [at("none"), at("old"), at("now")];
        assert_eq!(same_program(&program, &dirs), Some(at("now/filestore")));
        assert_eq!(same_program(&program, &dirs[..2]), None);

        // 不是用 Nix 装的照原样；是的、又没有装进 profile 的不登记。
        assert_eq!(lasting(program.clone(), &dirs).unwrap(), program);
        assert!(lasting("/nix/store/x/bin/filestore".into(), &[]).is_err());
    }
}
