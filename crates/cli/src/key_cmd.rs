//! 主密钥和加密的命令：`key …`、`location encrypt …`，以及恢复时要用户给出主密钥。
//!
//! 主密钥只在用户明确要看、要存时才打印（`key backup`）；输入都走标准输入或文件，不放在参数里：参数会
//! 留在 shell 的历史和进程列表里。

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use filestore_core::data::DataLayer;
use filestore_core::encryption;
use filestore_core::keys::{self, KeyId, Secret};
use filestore_core::meta::Meta;
use filestore_core::snapshot::{RecoverError, Unlock};
use filestore_core::storage::DriverSource;

use crate::cli::{EncryptTo, Failure, KeyCommand};
use crate::open::{Need, open_all, open_meta};

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// 放主密钥的目录：本机配置目录里的 `keys`。
pub(crate) fn dir() -> Result<PathBuf, String> {
    Ok(crate::local_config::dir()?.join("keys"))
}

/// 不经常驻进程、在这个进程里做的：只读写本机配置和元数据库。
pub(crate) fn key(db: &Option<PathBuf>, cmd: KeyCommand) -> Result<(), Failure> {
    let out = &mut std::io::stdout();
    match cmd {
        KeyCommand::Status => status(&*open_meta(db, true)?, out),
        KeyCommand::Backup { file, new } => backup(&*open_meta(db, true)?, file, new),
        KeyCommand::Confirm { groups } => {
            let meta = open_meta(db, true)?;
            let s = keys::master_status(&meta).map_err(text)?;
            let id = waiting(&s).ok_or("没有等着确认备份的主密钥")?;
            confirm(&meta, id, &parse_groups(&groups)?)
        }
        KeyCommand::Import { file } => {
            let input = read_backup(file.as_deref())?;
            let o = open_all(db, Need::Report)?;
            import(&o.meta, &o.live, &o.layer, &input, out)
        }
        KeyCommand::Change { leaked } => {
            let o = open_all(db, Need::Report)?;
            change(&o.layer, leaked, out)
        }
    }
}

/// 等着用户确认备份的那一把：新准备的，没有的话是当前的。
fn waiting(s: &keys::MasterStatus) -> Option<KeyId> {
    s.pending
        .as_ref()
        .or(s.current.as_ref())
        .filter(|m| !m.confirmed)
        .map(|m| m.id)
}

fn status(meta: &Meta, out: &mut dyn Write) -> Result<(), Failure> {
    let s = encryption::status(meta).map_err(text)?;
    write!(out, "{}", describe(&s)).map_err(text)
}

/// 加密现在怎样，给人看的几行。
pub(crate) fn describe(s: &encryption::Status) -> String {
    let mut out = String::new();
    let mut line = |l: String| out += &(l + "\n");
    if let Some(p) = &s.problem {
        line(format!("主密钥读不出来：{p}"));
    }
    match &s.master.current {
        None => line("还没有用过加密".into()),
        Some(m) if !m.present => line(format!(
            "主密钥（编号 {}）不在这台机器上，加密的存储位置打不开：用 key import 导入它的备份",
            m.id.short()
        )),
        Some(m) => line(format!(
            "主密钥：编号 {}，在这台机器上，备份确认过",
            m.id.short()
        )),
    }
    if let Some(p) = &s.master.pending {
        line(format!(
            "准备好的新主密钥：编号 {}，{}",
            p.id.short(),
            match (p.confirmed, s.master.current.is_some()) {
                (false, _) => "还没有确认备份（key backup）",
                (true, true) => "备份确认过了，还没有换上（key change）",
                (true, false) => "备份确认过了，可以启用加密（location encrypt 名字 on）",
            }
        ));
    }
    for l in &s.locations {
        let mut state = if l.encrypted { "加密" } else { "不加密" }.to_string();
        if l.left_count > 0 {
            state += &format!(
                "，还有 {} 份以前写的副本（{} 字节）没有换过来，serve 或 mount 运行时会接着换",
                l.left_count, l.left_bytes
            );
        }
        if l.behind {
            state += "，上面的密钥还没有换成新主密钥锁着的（上线之后更新）：之前旧主密钥的备份别扔";
        }
        if l.leaked {
            state += "，还有数据用着泄露之前的密钥";
        }
        line(format!("{}：{state}", l.name));
    }
    line(
        if s.snapshots_encrypted {
            "元数据库快照：放到哪个存储位置的都加密"
        } else {
            "元数据库快照：不加密（没有存储位置启用加密），里面有全部文件名"
        }
        .into(),
    );
    if let Some(l) = &s.leak {
        line(format!(
            "正在换掉可能泄露了的主密钥锁着的一切{}",
            if l.snapshots_left.is_empty() {
                String::new()
            } else {
                format!("；旧快照还没有换掉的：{}", l.snapshots_left.join("、"))
            }
        ));
    }
    out
}

const KEEP_SAFE: &str = "拿到主密钥和你的盘的人看得到全部内容；丢了它、这台机器又坏了，加密的内容谁也打不开。\
                         抄在纸上或存在别处，不要和加密的盘放在一起。";

fn backup(meta: &Meta, file: Option<PathBuf>, new: bool) -> Result<(), Failure> {
    let s = keys::master_status(meta).map_err(text)?;
    let id = match (&s.current, new) {
        (Some(m), false) if s.pending.is_none() => m.id,
        // 第一次，或者要换的新的那一把：没有就新做，已经准备好的沿用。
        _ => keys::prepare_master(meta, new && s.pending.is_none()).map_err(text)?,
    };
    let secret = keys::export_master(meta, id).map_err(text)?;
    match &file {
        Some(p) => {
            let name = meta.fs_name().map_err(text)?.unwrap_or_default();
            let content = keys::file_text(&secret, &meta.fs_id().map_err(text)?, &name);
            keys::write_private_file(p, &content)?;
            println!("主密钥（编号 {}）存到了 {}", id.short(), p.display());
        }
        None => {
            println!("主密钥（编号 {}）：\n", id.short());
            println!("{}\n", keys::text(&secret).as_str());
        }
    }
    println!("{KEEP_SAFE}");
    let done = keys::master_status(meta).map_err(text)?;
    if waiting(&done) != Some(id) {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        println!(
            "存好之后确认一下：照着存下的输入其中两组，例如 key confirm 3=XXXXX 9=XXXXX（第几组=那一组的 5 个字符）"
        );
        return Ok(());
    }
    // 每次问的组不同；从不会用到的随机数里取。
    let pick = KeyId::random().0;
    let a = 1 + pick[0] as usize % keys::KEY_GROUPS;
    let b = 1 + (a + pick[1] as usize % (keys::KEY_GROUPS - 1)) % keys::KEY_GROUPS;
    println!(
        "\n存好了吗？照着存下的输入其中两组确认一下（不想现在确认就按 Ctrl-C，之后用 key confirm）。"
    );
    let mut typed = Vec::new();
    for n in [a, b] {
        print!("第 {n} 组：");
        std::io::stdout().flush().map_err(text)?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map_err(text)?;
        typed.push((n, line.trim().to_string()));
    }
    confirm(meta, id, &typed)
}

fn confirm(meta: &Meta, id: KeyId, typed: &[(usize, String)]) -> Result<(), Failure> {
    keys::confirm_backup(meta, id, typed).map_err(text)?;
    let first = keys::master_status(meta).map_err(text)?.current.is_none();
    println!(
        "对上了，备份确认过了。{}",
        if first {
            "现在可以启用加密：location encrypt 名字 on，或者添加时加 --encrypt"
        } else {
            "换上它：key change"
        }
    );
    Ok(())
}

fn parse_groups(args: &[String]) -> Result<Vec<(usize, String)>, Failure> {
    args.iter()
        .map(|a| {
            let (n, t) = a
                .split_once('=')
                .ok_or_else(|| format!("“{a}”要写成 第几组=那一组的 5 个字符"))?;
            let n = n.trim().parse().map_err(|_| format!("“{n}”不是第几组"))?;
            Ok((n, t.to_string()))
        })
        .collect()
}

/// 读主密钥的备份：文件，或者标准输入。从终端输入时读到够了为止，不用按 Ctrl-D。
pub(crate) fn read_backup(file: Option<&Path>) -> Result<String, Failure> {
    if let Some(p) = file {
        return std::fs::read_to_string(p).map_err(|e| format!("{}：{e}", p.display()));
    }
    let mut stdin = std::io::stdin().lock();
    if !stdin.is_terminal() {
        let mut out = String::new();
        stdin
            .by_ref()
            .take(1 << 16)
            .read_to_string(&mut out)
            .map_err(text)?;
        return Ok(out);
    }
    eprintln!(
        "输入主密钥的 {} 组（可以分几行，不分大小写，中间的 - 可以不写）：",
        keys::GROUPS
    );
    let mut out = String::new();
    let count = |s: &str| s.chars().filter(|c| c.is_ascii_alphanumeric()).count();
    while count(&out) < keys::GROUPS * keys::GROUP_LEN {
        if std::io::BufRead::read_line(&mut stdin, &mut out).map_err(text)? == 0 {
            break;
        }
    }
    Ok(out)
}

/// 导入主密钥，然后把因为没有它而接入不了的存储位置重新接入。
pub(crate) fn import(
    meta: &Meta,
    live: &filestore_core::locations::LiveLocations,
    layer: &DataLayer,
    input: &str,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let id = keys::import_master(meta, input).map_err(text)?;
    writeln!(out, "主密钥（编号 {}）导入了", id.short()).map_err(text)?;
    for (name, result) in attach_waiting(live, layer, crate::drivers_cmd::drivers().as_ref()) {
        match result {
            Ok(()) => writeln!(out, "存储位置 {name} 接入了"),
            Err(e) => writeln!(out, "存储位置 {name} 还没有接入：{e}"),
        }
        .map_err(text)?;
    }
    // 离线期间换过主密钥的，上面的密钥马上更新；出的错常驻进程会再试、说明。
    let _ = encryption::upkeep(layer);
    Ok(())
}

/// 没有接入的存储位置都再试一次。
pub(crate) fn attach_waiting(
    live: &filestore_core::locations::LiveLocations,
    layer: &DataLayer,
    drivers: &dyn DriverSource,
) -> Vec<(String, Result<(), String>)> {
    live.waiting()
        .into_iter()
        .filter(|w| !w.attached)
        .map(|w| {
            let r = live.bring_online(layer, drivers, &w.name);
            (w.name, r.map(drop).map_err(text))
        })
        .collect()
}

/// 换上准备好的新主密钥。
pub(crate) fn change(layer: &DataLayer, leaked: bool, out: &mut dyn Write) -> Result<(), Failure> {
    let behind = encryption::change_master(layer, leaked).map_err(text)?;
    let mut line = |l: &str| writeln!(out, "{l}").map_err(text);
    if leaked {
        line(
            "换上了新主密钥，各加密的存储位置也换了新的密钥。serve 或 mount 运行时会把已有的数据都重写一遍、\
             把旧的元数据库快照换掉，都做完之后销毁旧的（key status 看进度）。别人已经拷走的旧数据救不回来。",
        )?;
    } else {
        line("换上了新主密钥。数据没有动，不用重写。")?;
    }
    if behind.is_empty() {
        line("各存储位置都更新了，旧主密钥的备份可以不要了。")
    } else {
        line(&format!(
            "这些存储位置现在没有更新，上线之后会自动更新：{}。更新之前别扔旧主密钥的备份：机器和别的盘都没了、只剩它们时要用。",
            behind.join("、")
        ))
    }
}

/// `location encrypt`。
pub(crate) fn encrypt(
    layer: &DataLayer,
    name: &str,
    to: EncryptTo,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let left = |layer: &DataLayer| -> Result<u64, Failure> {
        let s = encryption::status_of(layer, name).map_err(text)?;
        Ok(s.map_or(0, |l| l.left_count))
    };
    let mut line = |l: String| writeln!(out, "{l}").map_err(text);
    match to {
        EncryptTo::On => {
            if !encryption::set_encrypted(layer, name, true).map_err(text)? {
                return line(format!("{name} 本来就是加密的"));
            }
            line(format!("{name} 启用了加密：之后写进去的都加密。"))?;
            let n = left(layer)?;
            if n > 0 {
                line(format!(
                    "以前写的 {n} 份还没有加密，serve 或 mount 运行时会在后台一份份换过来，期间照常读写。"
                ))?;
                line(
                    "换掉的旧内容只是删除：用专门的恢复工具可能还找得回来。很在意的话，换一块盘、从一开始就加密，再把旧盘彻底擦除。".into(),
                )?;
            }
        }
        EncryptTo::Off => {
            if !encryption::set_encrypted(layer, name, false).map_err(text)? {
                return line(format!("{name} 本来就没有加密"));
            }
            line(format!("{name} 停用了加密：之后写进去的不加密。"))?;
            let n = left(layer)?;
            if n > 0 {
                line(format!(
                    "以前加密的 {n} 份，serve 或 mount 运行时会在后台一份份换成不加密的，期间照常读写。"
                ))?;
            }
        }
        EncryptTo::Renew => {
            encryption::change_data_key(layer, name).map_err(text)?;
            line(format!(
                "{name} 换了新的密钥：以前写的，serve 或 mount 运行时会在后台重写一遍，期间照常读写。"
            ))?;
        }
    }
    Ok(())
}

/// 添加存储位置时要不要加密：说了的照说的；没说的，网络上的驱动默认加密。
pub(crate) fn encrypt_new(
    drivers: &dyn DriverSource,
    driver: &str,
    encrypt: bool,
    no_encrypt: bool,
) -> bool {
    encrypt || (!no_encrypt && drivers.find(driver).is_ok_and(|d| d.network()))
}

/// 做一件可能要主密钥的恢复：先用这台机器上有的和 `--master-key-file` 给的；不够时从标准输入要。
pub(crate) fn with_master<T>(
    file: Option<&Path>,
    mut work: impl FnMut(&Unlock) -> Result<T, RecoverError>,
) -> Result<T, Failure> {
    let given: Vec<Secret> = match file {
        Some(p) => vec![keys::parse(&read_backup(Some(p))?).map_err(text)?],
        None => Vec::new(),
    };
    let mut unlock = Unlock {
        dir: Some(dir()?),
        given,
    };
    loop {
        match work(&unlock) {
            Err(RecoverError::NeedsMaster(_, why)) if file.is_none() && unlock.given.is_empty() => {
                eprintln!("{why}");
                let input = read_backup(None)?;
                if input.trim().is_empty() {
                    return Err(
                        "没有给出主密钥：从标准输入输入，或者用 --master-key-file 指定存成的文件"
                            .into(),
                    );
                }
                unlock.given.push(keys::parse(&input).map_err(text)?);
            }
            r => return r.map_err(text),
        }
    }
}

/// 常驻进程里的几条：要用它接入着的存储位置。
pub(crate) fn in_daemon(
    meta: &Meta,
    live: &filestore_core::locations::LiveLocations,
    layer: &Arc<DataLayer>,
    cmd: KeyCommand,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    match cmd {
        KeyCommand::Import { .. } => {
            let mut input = String::new();
            stdin
                .take(1 << 16)
                .read_to_string(&mut input)
                .map_err(text)?;
            import(meta, live, layer, &input, out)
        }
        KeyCommand::Change { leaked } => change(layer, leaked, out),
        _ => Err("这条命令不能转给运行中的服务".into()),
    }
}
