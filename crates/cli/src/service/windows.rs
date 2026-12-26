//! Windows：注册表里当前用户登录时运行的那一项，不需要管理员。
//!
//! 那一项的长度有限，也不能带环境变量，所以要运行什么写在本机配置目录的一个文件里，登录时先运行
//! `service launch <文件>`，由它在没有窗口的情况下启动 `serve`。没有谁看着它：出错退出后要到下次登录才
//! 再启动。

#![cfg_attr(not(windows), allow(dead_code))]

use std::path::{Path, PathBuf};

use super::{
    Installed, Plan, State, not_ours, read_file, remove_file, tail, tool, wait_stopped, write_file,
};
use crate::cli::Failure;
use crate::local_config::{escape, unescape};
use crate::remote;

const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const NAME: &str = "FileStore";
const HEAD: &str = "filestore-service 1";

pub fn check(boot: bool) -> Result<(), Failure> {
    match boot {
        true => Err("Windows 上只能登录后启动，不能加 --boot".into()),
        false => Ok(()),
    }
}

/// 正在运行的服务里能不能登记自己；不能时说明原因。
pub fn check_here() -> Result<(), Failure> {
    check(false)
}

pub fn can_boot() -> bool {
    false
}

fn path() -> Result<PathBuf, Failure> {
    Ok(crate::local_config::dir()?.join("service.txt"))
}

/// 由 [`launch`] 启动的 `serve` 运行期间拿着的锁：别人手工运行的 `serve` 不拿，这样才分得清。
fn lock_of(file: &Path) -> PathBuf {
    file.with_extension("lock")
}

/// 告诉 `serve` 要拿着哪把锁的环境变量。
const LOCK_VAR: &str = "FILESTORE_SERVICE_LOCK";

/// `serve` 一开始时调用。返回的要留到它退出。
pub fn hold_lock() -> Result<Option<std::fs::File>, Failure> {
    let Some(path) = std::env::var_os(LOCK_VAR).map(PathBuf::from) else {
        return Ok(None);
    };
    let fail = |e: String| format!("{}：{e}", path.display());
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| fail(e.to_string()))?;
    f.try_lock()
        .map_err(|_| fail("登记的服务已经在运行".into()))?;
    Ok(Some(f))
}

fn lock_held(path: &Path) -> bool {
    std::fs::File::open(path)
        .is_ok_and(|f| matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)))
}

fn log_of(file: &Path) -> PathBuf {
    file.with_extension("log")
}

pub fn place() -> Result<String, Failure> {
    Ok(format!("{KEY} 里的 {NAME}，内容在 {}", path()?.display()))
}

fn render(p: &Plan) -> String {
    let mut s = format!(
        "# 由 filestore service install 写入：要改就再运行一次它，不要改这个文件。\n{HEAD}\nprogram {}\n",
        escape(&p.program)
    );
    for a in &p.args {
        s.push_str(&format!("arg {}\n", escape(a)));
    }
    for (k, v) in &p.env {
        s.push_str(&format!("env {} {}\n", escape(k), escape(v)));
    }
    s
}

fn parse(text: &str) -> Option<Plan> {
    let mut lines = text.lines().filter(|l| !l.starts_with('#'));
    (lines.next()? == HEAD).then_some(())?;
    let mut plan = Plan {
        program: String::new(),
        args: Vec::new(),
        env: Vec::new(),
    };
    for l in lines {
        match l.split(' ').collect::<Vec<_>>()[..] {
            ["program", p] => plan.program = unescape(p)?,
            ["arg", a] => plan.args.push(unescape(a)?),
            ["env", k, v] => plan.env.push((unescape(k)?, unescape(v)?)),
            _ => return None,
        }
    }
    (!plan.program.is_empty()).then_some(plan)
}

fn load(file: &Path) -> Result<Option<Plan>, Failure> {
    let Some(text) = read_file(file)? else {
        return Ok(None);
    };
    parse(&text).map(Some).ok_or_else(|| not_ours(file))
}

fn listed() -> bool {
    tool("reg", &["query", KEY, "/v", NAME]).is_ok()
}

pub fn read() -> Result<Option<Installed>, Failure> {
    match (load(&path()?)?, listed()) {
        (Some(plan), _) => Ok(Some(Installed { plan, boot: false })),
        (None, false) => Ok(None),
        (None, true) => Err(format!(
            "{KEY} 里已经有 {NAME}，但找不到它的内容 {}；没有动它。不要了的话，用注册表编辑器删掉那一项",
            path()?.display()
        )),
    }
}

pub fn write(i: &Installed) -> Result<Vec<String>, Failure> {
    /// 登录时运行的一项最多这么长，更长的系统不理会。
    const LONGEST: usize = 260;
    let file = path()?;
    let run = format!(
        "\"{}\" service launch \"{}\"",
        i.plan.program,
        super::text(&file)?
    );
    if run.encode_utf16().count() > LONGEST {
        return Err(format!(
            "登录时要运行的命令太长（最多 {LONGEST} 个字符），把程序放到短一些的路径里：{run}"
        ));
    }
    write_file(&file, &render(&i.plan))?;
    tool(
        "reg",
        &["add", KEY, "/v", NAME, "/t", "REG_SZ", "/d", &run, "/f"],
    )
    .map(|_| Vec::new())
}

/// 不让启动的进程继承这个进程的标准输入输出：接在管道上时，读的那一头会一直等到服务退出。
#[cfg(windows)]
fn keep_own_handles() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: 只改这个进程自己的句柄的一个标志；没有这个句柄时调用失败，没有别的影响。
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// 没有窗口地启动，不等它。
pub fn launch(file: &Path) -> Result<(), Failure> {
    let plan = load(file)?.ok_or_else(|| format!("没有 {}", file.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let log = log_of(file);
        // 只留上一份和这一份。
        if std::fs::metadata(&log).is_ok_and(|m| m.len() > 1 << 20) {
            let _ = std::fs::rename(&log, log.with_extension("old.log"));
        }
        keep_own_handles();
        let fail = |e: std::io::Error| format!("打不开日志 {}：{e}", log.display());
        let out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(fail)?;
        std::process::Command::new(&plan.program)
            .args(&plan.args)
            .envs(plan.env.iter().map(|(k, v)| (k, v)))
            .env(LOCK_VAR, lock_of(file))
            .stdin(std::process::Stdio::null())
            .stdout(out.try_clone().map_err(fail)?)
            .stderr(out)
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map(drop)
            .map_err(|e| format!("启动 {} 失败：{e}", plan.program))
    }
    #[cfg(not(windows))]
    {
        let _ = plan;
        Err("只在 Windows 上用".into())
    }
}

pub fn start(_: &Installed) -> Result<(), Failure> {
    launch(&path()?)
}

/// 请它自己停下，和网页上的“停止”一样。
pub fn stop(i: &Installed) -> Result<(), Failure> {
    let Some(db) = i.plan.db() else {
        return Ok(());
    };
    let ep = remote::read_endpoint(db)
        .ok_or("它还没有启动完，过一会儿再停；或者在任务管理器里结束 filestore.exe")?;
    let args = ["service", "stop"].map(Into::into);
    remote::call(&ep, &args, None, &mut std::io::sink())?;
    let lock = lock_of(&path()?);
    wait_stopped(|| !lock_held(&lock))
}

pub fn remove(_: &Installed) -> Result<Vec<String>, Failure> {
    if listed() {
        tool("reg", &["delete", KEY, "/v", NAME, "/f"])?;
    }
    let file = path()?;
    let log = log_of(&file);
    remove_file(&log.with_extension("old.log"))?;
    remove_file(&log)?;
    remove_file(&lock_of(&file))?;
    remove_file(&file)?;
    Ok(Vec::new())
}

pub fn state(_: &Installed) -> State {
    match path().is_ok_and(|p| lock_held(&lock_of(&p))) {
        true => State::Running,
        false => State::Stopped,
    }
}

pub fn log_hint() -> Result<String, Failure> {
    Ok(log_of(&path()?).display().to_string())
}

pub fn last_lines() -> String {
    path().map(|p| tail(&log_of(&p))).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_tells_whether_it_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = lock_of(&dir.path().join("service.txt"));
        assert!(!lock_held(&path));
        let f = std::fs::File::create(&path).unwrap();
        assert!(!lock_held(&path));
        f.try_lock().unwrap();
        assert!(lock_held(&path));
        drop(f);
        assert!(!lock_held(&path));
    }

    #[test]
    fn what_is_written_reads_back_the_same() {
        let plan = super::super::example().plan;
        let text = render(&plan);
        assert_eq!(parse(&text), Some(plan), "{text}");
        assert_eq!(parse("filestore-service 2\nprogram x\n"), None);
        assert_eq!(parse(""), None);
    }
}
