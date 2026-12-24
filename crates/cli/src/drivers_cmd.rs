//! `driver` 命令：列出、启用、停用、测试外部驱动。

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use clap::Subcommand;
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::placement::DesiredState;
use filestore_core::storage::contract;
use filestore_core::storage::external::{
    DriverState, ExternalStore, Installed, Kind, Manifest, Registry,
};
use filestore_core::storage::{Config, builtin_drivers};

use crate::cli::Failure;

#[derive(Subcommand)]
pub enum DriverCommand {
    /// 列出内置的和这台机器上装着的驱动：版本、状态、配置项、哪些存储位置在用
    ///
    /// 只读说明文件，不运行任何驱动。
    #[command(alias = "ls")]
    List,
    /// 启用一个外部驱动：同意在这台机器上运行它
    ///
    /// 程序变了（例如更新了）要重新启用。
    Enable {
        id: String,
        /// 不问，直接启用（脚本用）
        #[arg(long)]
        yes: bool,
    },
    /// 停用一个外部驱动：不再运行它
    ///
    /// 还有没下线的存储位置在用时拒绝。
    Disable { id: String },
    /// 测试一个外部驱动合不合乎存储的约定
    ///
    /// 给写驱动的人用，也可以先用它试试网盘通不通。在给出的目录下另起一个随机名字的子目录，做完删掉。驱动要先启用。
    Test {
        id: String,
        /// 驱动的配置项，可重复，例如 -c path=/tmp/x
        #[arg(short, long = "config", value_name = "键=值")]
        config: Vec<String>,
        /// 大的 object 用多少字节，默认 8 MiB（写数据时最大就是这么大）
        #[arg(long, value_name = "字节数", default_value_t = 8 * 1024 * 1024)]
        big: usize,
    },
}

/// 这个进程用的驱动：内置的和这台机器上装着的。
pub(crate) fn drivers() -> Arc<Registry> {
    static ONE: OnceLock<Arc<Registry>> = OnceLock::new();
    ONE.get_or_init(|| Arc::new(Registry::new(crate::local_config::dir())))
        .clone()
}

/// `键=值` 的列表。出错时不重复写了什么：里面可能有密钥。
pub(crate) fn parse_config(items: &[String]) -> Result<Config, Failure> {
    items.iter().try_fold(Config::new(), |c, item| {
        let (k, v) = item
            .split_once('=')
            .ok_or("配置项要写成 键=值，例如 -c path=/mnt/disk1")?;
        Ok(c.with(k, v))
    })
}

pub(crate) fn driver(db: &Option<PathBuf>, cmd: DriverCommand) -> Result<(), Failure> {
    match cmd {
        DriverCommand::List => list(db),
        DriverCommand::Enable { id, yes } => enable(&id, yes),
        DriverCommand::Disable { id } => {
            let users: Vec<String> = users(db, &id)?
                .into_iter()
                .filter(|(_, d)| *d != DesiredState::Offline)
                .map(|(n, _)| n)
                .collect();
            if !users.is_empty() {
                return Err(format!(
                    "存储位置 {} 在用驱动 {id}，没有停用。先把它们下线（filestore location offline 名字；还没有启用的移除）再停用",
                    users.join("、")
                ));
            }
            drivers().disable(&id)?;
            println!("已停用驱动 {id}，不再运行它；它的文件没有动");
            Ok(())
        }
        DriverCommand::Test { id, config, big } => {
            test(&id, &drivers().absolute(&id, parse_config(&config)?)?, big)
        }
    }
}

/// 一个存储位置的配置，给人看：密钥的值遮住。读不到驱动的说明时不知道哪些是密钥，外部驱动的只列出
/// 配置项的名字。
pub(crate) fn shown_config(driver: &str, config: &Config) -> String {
    let builtin = builtin_drivers().iter().any(|d| d.info().name == driver);
    let manifest = drivers().get(driver).ok().and_then(|d| d.manifest);
    let shown = |k: &str| {
        builtin
            || manifest.as_ref().is_some_and(|m| {
                let mut settings = m.settings.iter();
                settings.any(|s| s.key == k && s.kind != Kind::Secret)
            })
    };
    let items: Vec<String> = config
        .0
        .iter()
        .map(|(k, v)| match shown(k) {
            true => format!("{k}={v}"),
            false => format!("{k}=（不显示）"),
        })
        .collect();
    items.join("  ")
}

/// 用这个驱动的存储位置和期望状态。没有元数据库时是空的。
fn users(db: &Option<PathBuf>, id: &str) -> Result<Vec<(String, DesiredState)>, Failure> {
    let Some(db) = db.as_ref().filter(|p| p.exists()) else {
        return Ok(Vec::new());
    };
    let meta = Meta::open(db).map_err(|e| e.to_string())?;
    Ok(locations::list(&meta)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|r| r.driver == id)
        .map(|r| (r.name, r.desired))
        .collect())
}

fn state_text(d: &Installed) -> String {
    match &d.state {
        DriverState::Enabled => "已启用".into(),
        DriverState::Disabled => "没有启用".into(),
        DriverState::Changed(what) => format!("程序和启用时不一样了{what}，要重新启用"),
        DriverState::Broken(why) => format!("用不了：{why}"),
    }
}

fn print_settings(m: &Manifest) {
    for s in &m.settings {
        let mut notes = vec![if s.required { "必填" } else { "可选" }.to_string()];
        if s.kind == Kind::Choice {
            notes.push(s.choices.join(" 或 "));
        }
        if let Some(d) = &s.default {
            notes.push(format!("默认 {d}"));
        }
        println!("    -c {}=…  {}（{}）", s.key, s.label, notes.join("，"));
        if !s.help.is_empty() {
            println!("        {}", s.help);
        }
    }
}

fn list(db: &Option<PathBuf>) -> Result<(), Failure> {
    let used_by = |id: &str| -> Result<(), Failure> {
        let names: Vec<_> = users(db, id)?.into_iter().map(|(n, _)| n).collect();
        if !names.is_empty() {
            println!("  在用它的存储位置：{}", names.join("、"));
        }
        Ok(())
    };
    for d in builtin_drivers() {
        let i = d.info();
        println!("{}  内置  {}", i.name, i.description);
        for (key, what) in d.settings() {
            println!("    -c {key}=…  {what}");
        }
        used_by(&i.name)?;
    }
    let registry = drivers();
    let dir = registry.dir()?;
    let list = registry.list()?;
    for d in &list {
        match &d.manifest {
            Some(m) => {
                println!("{}  {} {}  {}", d.id, m.name, m.version, state_text(d));
                if !m.description.is_empty() {
                    println!("  {}", m.description);
                }
                print_settings(m);
            }
            None => println!("{}  {}", d.id, state_text(d)),
        }
        used_by(&d.id)?;
    }
    if list.is_empty() {
        println!("这台机器上没有装外部驱动");
    }
    println!(
        "外部驱动放在 {}，每个驱动一个子目录，里面有 driver.json；用 filestore driver enable 启用",
        dir.display()
    );
    Ok(())
}

fn enable(id: &str, yes: bool) -> Result<(), Failure> {
    let registry = drivers();
    let d = registry.get(id)?;
    let (Some(m), Some(print)) = (&d.manifest, &d.fingerprint) else {
        return Err(format!("驱动 {id} {}", state_text(&d)));
    };
    match d.state {
        DriverState::Enabled => {
            println!("驱动 {id} 已经启用着，程序也没有变");
            return Ok(());
        }
        DriverState::Broken(_) => return Err(format!("驱动 {id} {}", state_text(&d))),
        DriverState::Changed(what) => println!("驱动 {id} 的程序和上次启用时不一样了{what}。"),
        DriverState::Disabled => {}
    }
    println!("驱动：{} {}（{id}）", m.name, m.version);
    println!("目录：{}", d.dir.display());
    println!("将要运行：{}", m.shown_command(&d.dir).unwrap_or_default());
    println!("指纹：{print}");
    println!(
        "启用之后，这个程序会以你的权限在这台机器上运行：能读写你能读写的一切，并看得到交给它的、\n\
         没有加密的数据。只启用信得过的来源。"
    );
    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err("没有启用：不是在终端里运行，确认要启用就加上 --yes".into());
        }
        print!("启用它吗？输入 yes 确认：");
        std::io::stdout().flush().map_err(|e| e.to_string())?;
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if line.trim() != "yes" {
            return Err("没有启用".into());
        }
    }
    registry.enable(id, print)?;
    println!("已启用驱动 {id}。添加存储位置：filestore location add 名字 --driver {id} -c 键=值…");
    print_settings(m);
    Ok(())
}

fn test(id: &str, config: &Config, big: usize) -> Result<(), Failure> {
    let driver = drivers().external(id)?;
    let m = &driver.manifest;
    let mut config = m.complete(config);
    m.check(&config)?;
    match m.settings.iter().find(|s| s.test_subdir) {
        Some(s) => {
            let base = config.get(&s.key).unwrap_or("").trim_end_matches('/');
            let sub = format!(
                "{base}/filestore-driver-test-{:08x}",
                getrandom::u32().map_err(|e| e.to_string())?
            );
            println!("在 {} 里测试，做完删掉", sub);
            config = config.with(&s.key, &sub);
        }
        None => println!("驱动没有说哪个配置项是目录（test_subdir），直接在给出的地方测试"),
    }
    let place = m.settings.iter().find(|s| s.test_subdir);
    let folder = place.filter(|s| s.kind == Kind::Path);
    let folder = folder.and_then(|s| config.get(&s.key)).map(PathBuf::from);
    let place = place.and_then(|s| config.get(&s.key)).map(str::to_string);
    let running = Arc::new(Running {
        stopped: AtomicBool::new(false),
        last: Mutex::new(Weak::new()),
        left: Mutex::default(),
        place,
    });
    let r = running.clone();
    ctrlc::set_handler(move || r.interrupted()).map_err(|e| e.to_string())?;
    let good = contract::run(
        &contract::Subject::<ExternalStore> {
            open: &|| {
                let s = Arc::new(driver.open_store(&config)?);
                *running.last.lock().unwrap() = Arc::downgrade(&s);
                Ok(s)
            },
            crash: Some(ExternalStore::crash),
            claim: Some(ExternalStore::claim_unchecked),
            folder: folder.as_deref(),
            stopped: &|| running.stopped.load(Ordering::SeqCst),
            left: &running.left,
        },
        big,
        &mut |name, r| match r {
            Ok(note) if note.is_empty() => println!("  通过  {name}"),
            Ok(note) => println!("  通过  {name}：{note}"),
            Err(why) => println!("  不对  {name}：{why}"),
        },
    );
    let left = running.left_text();
    if running.stopped.load(Ordering::SeqCst) {
        return Err(match left {
            Some(l) => format!("测试没有做完就停下了。{l}"),
            None => "测试没有做完就停下了；写下的都删掉了".into(),
        });
    }
    println!(
        "  没有测  断网：没有通用的办法模拟；断电之后数据还在不在；两台机器同时用同一个存储位置，拦不拦得住{}",
        if folder.is_some() {
            ""
        } else {
            "；撤销新建时动不动原来就有的空目录（测试的地方不是这台机器上的目录）"
        }
    );
    if let Some(l) = left {
        println!("{l}");
    }
    if good {
        println!("全部通过");
        Ok(())
    } else {
        Err(format!("驱动 {id} 有不合约定的地方，见上面"))
    }
}

/// 正在做的测试，和 Ctrl-C 打断它时要用的。
struct Running {
    stopped: AtomicBool,
    /// 最近打开的实例：打断时结束它的进程，正等着它的调用马上失败。
    last: Mutex<Weak<ExternalStore>>,
    left: Mutex<contract::Left>,
    /// 测试另起的子目录。
    place: Option<String>,
}

impl Running {
    fn interrupted(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            // 第二次：不等清理了。
            let left = self.left_text();
            eprintln!("马上退出。{}", left.unwrap_or("什么都没有留下".into()));
            filestore_core::storage::external::kill_all();
            std::process::exit(130);
        }
        eprintln!("停下，正在删掉测试写下的东西；再按一次 Ctrl-C 马上退出");
        let last = self.last.lock().unwrap().upgrade();
        if let Some(s) = last {
            s.crash();
        }
    }

    /// 还留着什么、怎么删；什么都没有留下是 `None`。
    fn left_text(&self) -> Option<String> {
        let left = self.left.lock().unwrap();
        let marker = left.marker?;
        if let Some(p) = &self.place {
            return Some(format!(
                "留下了 {p}，里面全是测试写的，可以整个删掉（内容多半是身份标记和 {} 个 object）",
                left.objects.len()
            ));
        }
        let mut text = format!(
            "给出的地方留下了测试写的身份标记（一般是根目录里的 .location，内容是 {marker}），\
             可能还有下面这些 object，要自己删："
        );
        for id in &left.objects {
            text.push_str(&format!("\n  {id}"));
        }
        Some(text)
    }
}
