//! macOS：launchd 的 LaunchAgent，登录后启动。

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::PathBuf;

use super::{
    Installed, Plan, State, not_ours, read_file, remove_file, tail, tool, wait_stopped, write_file,
};
use crate::cli::Failure;

const LABEL: &str = "filestore";
const HEAD: &str =
    "<!-- 由 filestore service install 写入：要改就再运行一次它，不要改这个文件。 -->";

pub fn check(boot: bool) -> Result<(), Failure> {
    if boot {
        return Err("macOS 上只能登录后启动，不能加 --boot".into());
    }
    if filestore_core::accounts::current().is_some_and(|(uid, _)| uid == 0) {
        return Err("不要用 root 运行：直接以自己的用户运行就行".into());
    }
    Ok(())
}

/// 正在运行的服务里能不能登记自己；不能时说明原因。
pub fn check_here() -> Result<(), Failure> {
    check(false)
}

pub fn can_boot() -> bool {
    false
}

fn home() -> Result<PathBuf, Failure> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    home.map(PathBuf::from)
        .ok_or_else(|| "没有设置环境变量 HOME".into())
}

fn path() -> Result<PathBuf, Failure> {
    Ok(home()?.join("Library/LaunchAgents/filestore.plist"))
}

fn log() -> Result<PathBuf, Failure> {
    Ok(home()?.join("Library/Logs/FileStore/service.log"))
}

pub fn place() -> Result<String, Failure> {
    Ok(path()?.display().to_string())
}

/// 登录了图形界面的这个用户。
fn domain() -> String {
    let uid = filestore_core::accounts::current().map_or(0, |(uid, _)| uid);
    format!("gui/{uid}")
}

fn target() -> String {
    format!("{}/{LABEL}", domain())
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn render(i: &Installed, log: &str) -> String {
    let string = |s: &str| format!("<string>{}</string>\n", escape(s));
    let all = std::iter::once(&i.plan.program).chain(&i.plan.args);
    let args: String = all.map(|a| string(a)).collect();
    let env = i.plan.env.iter();
    let env: String = env
        .map(|(k, v)| format!("<key>{}</key>\n{}", escape(k), string(v)))
        .collect();
    let log = string(log);
    let wait = super::STOP_WAIT.as_secs();
    // 在网页上停止的算正常退出，不再启动。
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
{HEAD}
<plist version="1.0">
<dict>
<key>Label</key>
<string>{LABEL}</string>
<key>ProgramArguments</key>
<array>
{args}</array>
<key>EnvironmentVariables</key>
<dict>
{env}</dict>
<key>RunAtLoad</key>
<true/>
<key>KeepAlive</key>
<dict>
<key>SuccessfulExit</key>
<false/>
</dict>
<key>ExitTimeOut</key>
<integer>{wait}</integer>
<key>StandardOutPath</key>
{log}<key>StandardErrorPath</key>
{log}</dict>
</plist>
"#
    )
}

/// 只读得懂 [`render`] 写的，一行一个。
fn parse(text: &str) -> Option<Plan> {
    text.lines().any(|l| l == HEAD).then_some(())?;
    let inside = |from: &str, to: &str| -> Option<Vec<&str>> {
        let mut lines = text.lines().skip_while(|l| *l != from).skip(2);
        let mut all = Vec::new();
        loop {
            match lines.next()? {
                l if l == to => return Some(all),
                l => all.push(l),
            }
        }
    };
    let string = |l: &str| {
        let s = l.strip_prefix("<string>")?.strip_suffix("</string>")?;
        Some(unescape(s))
    };
    let args = inside("<key>ProgramArguments</key>", "</array>")?;
    let mut all = args.into_iter().map(string);
    let program = all.next()??;
    let env = inside("<key>EnvironmentVariables</key>", "</dict>")?;
    let env = env.chunks(2).map(|kv| {
        let k = kv[0].strip_prefix("<key>")?.strip_suffix("</key>")?;
        Some((unescape(k), string(kv.get(1)?)?))
    });
    Some(Plan {
        program,
        args: all.collect::<Option<_>>()?,
        env: env.collect::<Option<_>>()?,
    })
}

pub fn read() -> Result<Option<Installed>, Failure> {
    let path = path()?;
    let Some(text) = read_file(&path)? else {
        return Ok(None);
    };
    let plan = parse(&text).ok_or_else(|| not_ours(&path))?;
    Ok(Some(Installed { plan, boot: false }))
}

/// 只写文件，下次登录时系统装入它；现在就要用它的话再 [`start`]。
pub fn write(i: &Installed) -> Result<Vec<String>, Failure> {
    let log = log()?;
    let dir = log.parent().expect("在一个目录里");
    std::fs::create_dir_all(dir).map_err(|e| format!("建 {} 失败：{e}", dir.display()))?;
    write_file(&path()?, &render(i, &super::text(&log)?))?;
    enable();
    Ok(Vec::new())
}

/// 用户以前停用过它的话，登录时不会装入，手工装入也会失败。
fn enable() {
    let _ = tool("launchctl", &["enable", &target()]);
}

fn loaded() -> Option<String> {
    tool("launchctl", &["print", &target()]).ok()
}

fn unload() -> Result<(), Failure> {
    if loaded().is_none() {
        return Ok(());
    }
    // 还在停下时它报错，等到真的没有了为止。
    let _ = tool("launchctl", &["bootout", &target()]);
    wait_stopped(|| loaded().is_none())
}

pub fn start(_: &Installed) -> Result<(), Failure> {
    // 装着的可能是旧的内容，重新装入；装入时就会启动。
    unload()?;
    enable();
    let path = place()?;
    tool("launchctl", &["bootstrap", &domain(), &path])
        .map(drop)
        .map_err(|e| format!("{e}\n要从登录了图形界面的用户里运行；下次登录后它会自己启动"))
}

pub fn stop(i: &Installed) -> Result<(), Failure> {
    if state(i) == State::Running {
        tool("launchctl", &["kill", "SIGTERM", &target()])?;
    } else {
        // 正等着再启动：只能整个去掉，下次登录时又会装入。
        return unload();
    }
    wait_stopped(|| state(i) != State::Running)
}

pub fn remove(_: &Installed) -> Result<Vec<String>, Failure> {
    unload()?;
    remove_file(&path()?)?;
    let log = log()?;
    remove_file(&log)?;
    // 里面还有别的就留着。
    let _ = std::fs::remove_dir(log.parent().expect("在一个目录里"));
    Ok(Vec::new())
}

fn read_state(shown: &str) -> State {
    let get = |k: &str| {
        let mut all = shown.lines().filter_map(|l| l.trim().split_once(" = "));
        all.find(|(n, _)| *n == k).map(|(_, v)| v)
    };
    match (get("pid"), get("last exit code")) {
        (Some(_), _) => State::Running,
        (None, Some(code)) if code.starts_with(|c: char| c.is_ascii_digit()) && code != "0" => {
            State::Failed(format!("退出码 {code}"))
        }
        _ => State::Stopped,
    }
}

pub fn state(_: &Installed) -> State {
    loaded().map_or(State::Stopped, |s| read_state(&s))
}

pub fn log_hint() -> Result<String, Failure> {
    Ok(log()?.display().to_string())
}

pub fn last_lines() -> String {
    log().map(|p| tail(&p)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_reads_back_the_same() {
        let i = super::super::example();
        let text = render(&i, "/Users/user/Library/Logs/FileStore/service.log");
        assert_eq!(parse(&text).as_ref(), Some(&i.plan), "{text}");
        assert!(text.contains("&lt;&amp;&gt;"));
    }

    #[test]
    fn a_plist_written_by_hand_is_not_ours() {
        assert_eq!(parse("<plist version=\"1.0\"></plist>"), None);
        assert_eq!(parse(HEAD), None);
    }

    #[test]
    fn the_state_is_read_from_what_launchctl_prints() {
        let running =
            "gui/501/filestore = {\n\tstate = running\n\tpid = 42\n\tlast exit code = 1\n}";
        assert_eq!(read_state(running), State::Running);
        let failed = "gui/501/filestore = {\n\tstate = not running\n\tlast exit code = 1\n}";
        assert_eq!(read_state(failed), State::Failed("退出码 1".into()));
        for code in ["0", "(never exited)"] {
            let stopped = format!("x = {{\n\tstate = not running\n\tlast exit code = {code}\n}}");
            assert_eq!(read_state(&stopped), State::Stopped);
        }
    }
}
