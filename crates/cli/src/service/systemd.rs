//! Linux：普通用户用 systemd 的用户服务，要开机就启动时让用户的 systemd 不等登录就运行（linger）；root 用
//! 系统服务。

#![cfg_attr(any(target_os = "macos", windows), allow(dead_code))]

use std::path::PathBuf;

use super::{Installed, Plan, State, not_ours, read_file, remove_file, tool, write_file};
use crate::cli::Failure;

const UNIT: &str = "filestore.service";
const HEAD: &str = "# 由 filestore service install 写入：要改就再运行一次它，不要改这个文件。";
/// 是这里打开的 linger：卸载时关掉。原来就开着的不动，别的用户服务可能要它。
const LINGER: &str = "# linger 是 filestore service install 打开的";

fn root() -> bool {
    filestore_core::accounts::current().is_some_and(|(uid, _)| uid == 0)
}

pub fn check(boot: bool) -> Result<(), Failure> {
    if !root() {
        return Ok(());
    }
    if std::env::var_os("SUDO_USER").is_some() {
        return Err(
            "不要用 sudo 运行：服务会以 root 的身份运行，用 root 的元数据库。直接以自己的用户运行就行，\
             开机就启动也不需要 root"
                .into(),
        );
    }
    match boot {
        true => Ok(()),
        false => Err("root 没有“登录后启动”，请加上 --boot：登记成系统服务，开机时启动".into()),
    }
}

/// 正在运行的服务里能不能登记自己（登录后启动）；不能时说明原因。
pub fn check_here() -> Result<(), Failure> {
    let scope: &[&str] = if root() { &[] } else { &["--user"] };
    if tool(
        "systemctl",
        &[scope, &["show", "--property=Version"]].concat(),
    )
    .is_err()
    {
        return Err(
            "这里连不上 systemd（容器里通常没有它，由别的系统服务运行的也连不上用户的）。要自动启动，\
             用运行 FileStore 的那个办法来设，例如容器的重启策略"
                .into(),
        );
    }
    match root() {
        true => Err(
            "FileStore 是以 root 运行的，没有“登录后启动”。停止它之后运行 filestore service install --boot，\
             登记成开机就启动的系统服务"
                .into(),
        ),
        false => Ok(()),
    }
}

/// 能不能从登录后启动改成开机就启动：root 登记的本来就是。
pub fn can_boot() -> bool {
    !root()
}

fn path() -> Result<PathBuf, Failure> {
    if root() {
        return Ok(PathBuf::from("/etc/systemd/system").join(UNIT));
    }
    let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
    var("XDG_CONFIG_HOME")
        .filter(|d| d.is_absolute())
        .or_else(|| var("HOME").map(|h| h.join(".config")))
        .map(|d| d.join("systemd/user").join(UNIT))
        .ok_or_else(|| "没有设置环境变量 HOME".into())
}

pub fn place() -> Result<String, Failure> {
    Ok(path()?.display().to_string())
}

fn systemctl(args: &[&str]) -> Result<String, Failure> {
    let scope: &[&str] = if root() { &[] } else { &["--user"] };
    tool("systemctl", &[scope, args].concat()).map_err(|e| {
        format!(
            "{e}\n要有正在运行的 systemd（用户服务还要从登录的会话里运行，不能用 su）。\
             没有 systemd 的系统请用它自己的办法运行 filestore serve"
        )
    })
}

fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 拆开 [`quote`] 写的、用空格分开的几个。
fn unquote(line: &str) -> Option<Vec<String>> {
    let mut all = Vec::new();
    let mut rest = line.trim();
    while !rest.is_empty() {
        let mut chars = rest.strip_prefix('"')?.char_indices();
        let mut one = String::new();
        let end = loop {
            match chars.next()? {
                (i, '"') => break i,
                (_, '\\') => one.push(chars.next()?.1),
                (_, '%') => {
                    (chars.next()?.1 == '%').then_some(())?;
                    one.push('%');
                }
                (_, c) => one.push(c),
            }
        };
        all.push(one);
        rest = rest[end + 2..].trim_start();
    }
    Some(all)
}

fn render(i: &Installed, system: bool, linger: bool) -> String {
    let mut s = format!("{HEAD}\n");
    if linger {
        s.push_str(&format!("{LINGER}\n"));
    }
    s.push_str("[Unit]\nDescription=FileStore\n\n[Service]\n");
    for (k, v) in &i.plan.env {
        s.push_str(&format!("Environment={}\n", quote(&format!("{k}={v}"))));
    }
    // 参数里的 $ 会被当成变量，程序的路径里的不会。
    let args = i.plan.args.iter().map(|a| quote(&a.replace('$', "$$")));
    let all: Vec<_> = std::iter::once(quote(&i.plan.program))
        .chain(args)
        .collect();
    s.push_str(&format!("ExecStart={}\n", all.join(" ")));
    // 在网页上停止的算正常退出，不再启动。
    s.push_str(&format!(
        "Restart=on-failure\nRestartSec=5\nTimeoutStopSec={}\n\n[Install]\nWantedBy={}\n",
        super::STOP_WAIT.as_secs(),
        if system {
            "multi-user.target"
        } else {
            "default.target"
        }
    ));
    s
}

fn parse(text: &str) -> Option<Plan> {
    if text.lines().next()? != HEAD {
        return None;
    }
    let env = text
        .lines()
        .filter_map(|l| l.strip_prefix("Environment="))
        .map(|l| {
            let one = unquote(l)?.pop()?;
            let (k, v) = one.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        });
    let env = env.collect::<Option<Vec<_>>>()?;
    let exec = text.lines().find_map(|l| l.strip_prefix("ExecStart="))?;
    let mut all = unquote(exec)?.into_iter();
    Some(Plan {
        program: all.next()?,
        args: all.map(|a| a.replace("$$", "$")).collect(),
        env,
    })
}

fn user_name() -> Option<String> {
    let me = filestore_core::accounts::current()?;
    filestore_core::accounts::Named::of(me).user
}

/// 用户的 systemd 是不是不等登录就运行。看 systemd 记着它的文件：`loginctl` 在用户没有登录时只会报错。
fn lingers() -> bool {
    user_name().is_some_and(|n| {
        std::path::Path::new("/var/lib/systemd/linger")
            .join(n)
            .exists()
    })
}

fn set_linger(on: bool) -> Result<(), Failure> {
    let what = if on {
        "enable-linger"
    } else {
        "disable-linger"
    };
    // 不写是谁的话，它按登录会话认：会话之外（例如 cron 里）就不行。
    let name = user_name().ok_or("查不到当前用户的名字")?;
    tool("loginctl", &[what, &name]).map(drop)
}

/// 别的会跟着开机就启动的用户服务和定时器：打开、关掉 linger 时说给用户听。
fn others() -> Vec<String> {
    let shown = systemctl(&[
        "show",
        "default.target",
        "timers.target",
        "--property=Wants",
    ]);
    let shown = shown.unwrap_or_default();
    let units = shown.lines().filter_map(|l| l.strip_prefix("Wants="));
    let mut all: Vec<String> = units
        .flat_map(str::split_whitespace)
        .filter(|u| *u != UNIT && (u.ends_with(".service") || u.ends_with(".timer")))
        .map(Into::into)
        .collect();
    all.sort();
    all.dedup();
    all
}

/// 打开 linger 影响的不只是这个服务。
fn opened_text() -> Vec<String> {
    vec![
        "为此打开了 systemd 的 linger：你的用户服务都会开机就启动、退出登录后也不停，不只是 FileStore"
            .into(),
        match &others()[..] {
            [] => "  现在没有别的受影响；以后启用的用户服务也会这样".into(),
            all => format!("  别的受影响的：{}", all.join("、")),
        },
        "  卸载，或者不加 --boot 重新登记时会关掉它".into(),
    ]
}

fn closed_text() -> Vec<String> {
    let mut said =
        vec!["关掉了登记时打开的 linger：你的用户服务恢复成登录后启动、退出登录后停止".to_string()];
    if let all @ [_, ..] = &others()[..] {
        said.push(format!("  别的受影响的：{}", all.join("、")));
    }
    said
}

fn text() -> Result<Option<String>, Failure> {
    read_file(&path()?)
}

pub fn read() -> Result<Option<Installed>, Failure> {
    let Some(text) = text()? else {
        return Ok(None);
    };
    let path = path()?;
    let plan = parse(&text).ok_or_else(|| not_ours(&path))?;
    let boot = root() || lingers();
    Ok(Some(Installed { plan, boot }))
}

pub fn write(i: &Installed) -> Result<Vec<String>, Failure> {
    let path = path()?;
    let mut said = Vec::new();
    let mut ours = text()?.is_some_and(|t| t.contains(LINGER));
    let mut opened = false;
    if !root() {
        // 先弄好这个：不成时什么也没有改。
        let on = lingers();
        if i.boot && !on {
            set_linger(true).map_err(|e| {
                format!("{e}\n不能让服务不等登录就启动；不加 --boot 可以登录后启动")
            })?;
            (ours, opened) = (true, true);
        } else if !i.boot && on && ours {
            set_linger(false)?;
            said = closed_text();
            ours = false;
        }
        if !i.boot && lingers() {
            said.push(
                "注意：你的用户服务已经设置成开机就启动（linger，不是这里设置的），这个也会开机就启动"
                    .into(),
            );
        }
    }
    let written = write_file(&path, &render(i, root(), ours));
    if written.is_err() && opened {
        let _ = set_linger(false);
    }
    written?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--quiet", UNIT])?;
    if opened {
        said = opened_text();
    }
    Ok(said)
}

pub fn start(_: &Installed) -> Result<(), Failure> {
    // 上次一直出错停下了的，也从头来。
    let _ = systemctl(&["reset-failed", UNIT]);
    systemctl(&["start", UNIT]).map(drop)
}

pub fn stop(_: &Installed) -> Result<(), Failure> {
    systemctl(&["stop", UNIT]).map(drop)
}

pub fn remove(_: &Installed) -> Result<Vec<String>, Failure> {
    let linger = text()?.is_some_and(|t| t.contains(LINGER));
    systemctl(&["disable", "--quiet", UNIT])?;
    remove_file(&path()?)?;
    systemctl(&["daemon-reload"])?;
    let _ = systemctl(&["reset-failed", UNIT]);
    if !linger {
        return Ok(Vec::new());
    }
    set_linger(false)?;
    Ok(closed_text())
}

pub fn state(_: &Installed) -> State {
    let Ok(shown) = systemctl(&["show", UNIT, "--property=ActiveState,SubState,Result"]) else {
        return State::Stopped;
    };
    let get = |k: &str| {
        let mut all = shown.lines().filter_map(|l| l.split_once('='));
        all.find(|(n, _)| *n == k).map_or("", |(_, v)| v)
    };
    match (get("ActiveState"), get("SubState")) {
        ("failed", _) | (_, "auto-restart") => State::Failed(get("Result").into()),
        ("active" | "activating" | "deactivating" | "reloading", _) => State::Running,
        _ => State::Stopped,
    }
}

pub fn log_hint() -> Result<String, Failure> {
    let scope = if root() { "-u" } else { "--user -u" };
    Ok(format!("journalctl {scope} filestore"))
}

pub fn last_lines() -> String {
    let scope: &[&str] = if root() { &[] } else { &["--user"] };
    let args = ["-u", UNIT, "-n", "5", "-o", "cat", "--no-pager"];
    tool("journalctl", &[scope, &args].concat()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_reads_back_the_same() {
        let i = super::super::example();
        for (system, linger) in [(false, false), (true, false), (false, true)] {
            let text = render(&i, system, linger);
            assert_eq!(parse(&text).as_ref(), Some(&i.plan), "{text}");
            assert_eq!(text.contains(LINGER), linger);
        }
        let text = render(&i, false, false);
        assert!(text.contains("100%% $$HOME"), "{text}");
        assert!(text.contains("\nWantedBy=default.target\n"));
    }

    #[test]
    fn a_unit_written_by_hand_is_not_ours() {
        assert_eq!(
            parse("[Service]\nExecStart=/usr/bin/filestore serve\n"),
            None
        );
        assert_eq!(parse(""), None);
        assert_eq!(
            parse(&format!("{HEAD}\nExecStart=/usr/bin/filestore serve\n")),
            None
        );
    }
}
