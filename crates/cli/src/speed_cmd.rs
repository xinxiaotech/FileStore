//! 测速的命令：`location speed-test`（直接测一个存储位置）和 `file speed-test`（经过整个文件系统，
//! 或者测这台机器上的一个普通目录）。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::data::DataLayer;
use filestore_core::events::Events;
use filestore_core::locations::{self, LiveLocations};
use filestore_core::meta::Meta;
use filestore_core::naming::Fs;
use filestore_core::speed::{self, Options, SpeedReport, SpeedResult, dir};
use filestore_core::storage::LocationId;
use filestore_core::tasks::{Kind, Tasks};

use crate::cli::{Failure, NoWait};
use crate::commands::follow;
use crate::open::{Need, open_all, open_meta};
use crate::remote;

/// 隔两秒说一次在做什么、做到哪里；一样的不重复说。
fn told(tell: impl Fn(&str)) -> impl FnMut(&str, usize, usize) {
    let started = std::time::Instant::now();
    let (mut turn, mut last) = (0, String::new());
    move |what, done, total| {
        let now = started.elapsed().as_secs() / 2;
        let line = format!("{what}：{}%", done * 100 / total.max(1));
        if now > turn && line != last {
            turn = now;
            tell(&line);
            last = line;
        }
    }
}

/// 没有常驻进程时，按了 Ctrl-C 先停下、清理再退出。
fn interrupted() -> Result<Arc<AtomicBool>, Failure> {
    let flag = Arc::new(AtomicBool::new(false));
    let set = flag.clone();
    ctrlc::set_handler(move || set.store(true, Ordering::Relaxed)).map_err(|e| e.to_string())?;
    Ok(flag)
}

/// 一次有结果的测速，写成几行。
fn write_result(r: &SpeedResult, out: &mut dyn Write) -> std::io::Result<()> {
    for line in r.speeds.lines() {
        writeln!(out, "{line}")?;
    }
    writeln!(out, "看起来：{}", r.speeds.verdict())?;
    for n in r.notes() {
        writeln!(out, "注意：{n}")?;
    }
    writeln!(
        out,
        "大约的数字，每样测了 {} 轮，一个接一个地读写；写都等到落盘",
        r.rounds
    )
}

fn id_of(meta: &Meta, name: &str) -> Result<LocationId, Failure> {
    let all = locations::list(meta).map_err(|e| e.to_string())?;
    let found = all.iter().find(|l| l.name == name).map(|l| l.id);
    found.ok_or_else(|| format!("没有名为 {name} 的存储位置"))
}

/// 在常驻进程里测一个存储位置：作为后台任务，等它做完给出结果。
#[allow(clippy::too_many_arguments)]
pub(crate) fn location_in_daemon(
    meta: &Meta,
    tasks: &Arc<Tasks>,
    layer: &Arc<DataLayer>,
    live: &Arc<LiveLocations>,
    events: &Arc<Events>,
    name: &str,
    yes: bool,
    wait: NoWait,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    if !yes && let Some(q) = speed::question(live, name) {
        return Err(ask(&q));
    }
    let s = speed::submit(tasks, layer, live, events, name, yes).map_err(|e| e.to_string())?;
    if follow(tasks, s, Kind::SpeedTest, wait.no_wait, out)?.is_some()
        && let Some(r) = speed::last(meta, id_of(meta, name)?).map_err(|e| e.to_string())?
    {
        write_result(&r, out).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `--last`：只看记下的，不接入存储位置。
pub(crate) fn print_last(db: &Option<PathBuf>, name: &str) -> Result<(), Failure> {
    let meta = open_meta(db, true)?;
    match speed::last(&meta, id_of(&meta, name)?).map_err(|e| e.to_string())? {
        Some(r) => {
            let ago = crate::commands::ago(SystemClock.now().0, r.at_ms);
            println!("上次测速（{ago}）：");
            write_result(&r, &mut std::io::stdout().lock()).map_err(|e| e.to_string())
        }
        None => {
            println!("{name} 还没有测过速：filestore location speed-test {name}");
            Ok(())
        }
    }
}

/// 没有常驻进程时测一个存储位置。
pub(crate) fn location_here(db: &Option<PathBuf>, name: &str, yes: bool) -> Result<(), Failure> {
    let o = open_all(db, Need::Data)?;
    let id = id_of(&o.meta, name)?;
    if !yes && let Some(q) = speed::question(&o.live, name) {
        return Err(ask(&q));
    }
    let stop = interrupted()?;
    eprintln!("正在测 {name}，一般不到一分钟。按 Ctrl-C 停下并清理");
    let mut told = told(|line| eprintln!("  {line}"));
    let r = speed::test_location(
        &o.layer,
        &o.live,
        id,
        &Options::default(),
        &|| false,
        &mut |done, total| {
            told("已测", done, total);
            !stop.load(Ordering::Relaxed)
        },
    )
    .map_err(|e| e.to_string())?;
    match r {
        SpeedReport {
            result: Some(r), ..
        } => write_result(&r, &mut std::io::stdout().lock()).map_err(|e| e.to_string()),
        r => Err(r.message()),
    }
}

fn ask(question: &str) -> Failure {
    format!("没有开始：{question}。可以的话加上 --yes")
}

fn run_dir(
    fs: &Fs,
    live: &LiveLocations,
    dir: &str,
    yes: bool,
    copying: &dyn Fn() -> bool,
    out: &mut dyn Write,
    progress: &mut dyn FnMut(&str, usize, usize) -> bool,
) -> Result<(), Failure> {
    if let Some(q) = dir::question(fs, live)?.filter(|_| !yes) {
        return Err(ask(&q));
    }
    let r = dir::test_dir(fs, live, dir, yes, &Options::default(), copying, progress)?;
    for line in r.lines() {
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
    }
    writeln!(
        out,
        "大约的数字。测速写的数据占的空间，过几分钟由后台回收放出来"
    )
    .map_err(|e| e.to_string())
}

/// 在常驻进程里做目录测速；命令行那一头走了就停下、清理。
pub(crate) fn dir_in_daemon(
    fs: &Fs,
    live: &LiveLocations,
    tasks: &Tasks,
    dir: &str,
    yes: bool,
    out: &mut dyn Write,
    client: &remote::Client<'_>,
) -> Result<(), Failure> {
    let mut told = told(|line| client.note(line));
    run_dir(
        fs,
        live,
        dir,
        yes,
        &|| speed::copying(tasks),
        out,
        &mut |what, done, total| {
            told(what, done, total);
            !client.gone()
        },
    )
}

/// 没有常驻进程时做目录测速。
pub(crate) fn dir_here(fs: &Fs, live: &LiveLocations, dir: &str, yes: bool) -> Result<(), Failure> {
    let stop = interrupted()?;
    let mut told = told(|line| eprintln!("  {line}"));
    run_dir(
        fs,
        live,
        dir,
        yes,
        &|| false,
        &mut std::io::stdout().lock(),
        &mut |what, done, total| {
            told(what, done, total);
            !stop.load(Ordering::Relaxed)
        },
    )
}

/// 测这台机器上的一个普通目录。
pub(crate) fn os_dir(dir: &str) -> Result<(), Failure> {
    let stop = interrupted()?;
    let mut told = told(|line| eprintln!("  {line}"));
    let lines = dir::test_os_dir(Path::new(dir), &Options::default(), &mut |done, total| {
        told("已测", done, total);
        !stop.load(Ordering::Relaxed)
    })?;
    for line in lines {
        println!("{line}");
    }
    Ok(())
}
