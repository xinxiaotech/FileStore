//! 主密钥和加密的命令：`key …`、`location encrypt …`，以及恢复时要用户给出主密钥。
//!
//! 主密钥只在用户明确要看、要存时才打印（`key backup`）；输入都走标准输入或文件，不放在参数里：参数会
//! 留在 shell 的历史和进程列表里。

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use filestore_core::data::{DataLayer, MergeState};
use filestore_core::encryption::{self, Lost, OldBackups, StillOld};
use filestore_core::keys::{self, KeyId, Secret};
use filestore_core::meta::Meta;
use filestore_core::snapshot::{RecoverError, Unlock};
use filestore_core::storage::{DriverSource, LocationId};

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
        KeyCommand::Status => status(&*open_meta(db, true)?, None, out),
        KeyCommand::Backup { file, new } => backup(&*open_meta(db, true)?, file, new),
        KeyCommand::Confirm => {
            let meta = open_meta(db, true)?;
            let s = keys::master_status(&meta).map_err(text)?;
            let id = waiting(&s).ok_or("没有等着确认备份的主密钥")?;
            if std::io::stdin().is_terminal() {
                return ask(&meta, id);
            }
            confirm(&meta, id, &parse_groups(&read_backup(None)?)?)
        }
        KeyCommand::Import { file } => {
            let input = read_backup(file.as_deref())?;
            let o = open_all(db, Need::Report)?;
            import(&o.meta, &o.live, &o.layer, &input, out)
        }
        KeyCommand::Change { leaked, lost, yes } => {
            let o = open_all(db, Need::Report)?;
            match lost {
                true => start_over(&o.meta, &o.live, &o.layer, yes, out),
                false => change(&o.meta, &o.layer, leaked, out),
            }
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

/// `layer`：常驻进程的；没有时说不出合并现在怎样。
fn status(meta: &Meta, layer: Option<&DataLayer>, out: &mut dyn Write) -> Result<(), Failure> {
    let s = encryption::status(meta).map_err(text)?;
    let merging = |l: LocationId| layer?.merge_state(l);
    write!(out, "{}", describe(&s, &merging)).map_err(text)
}

/// 加密现在怎样，给人看的几行。
fn describe(s: &encryption::Status, merging: &dyn Fn(LocationId) -> Option<MergeState>) -> String {
    let mut out = String::new();
    let mut line = |l: String| out += &(l + "\n");
    if let Some(p) = &s.problem {
        line(format!("主密钥读不出来：{p}"));
    }
    match &s.master.current {
        None => line("还没有用过加密".into()),
        Some(m) if !m.present => line(format!(
            "主密钥（编号 {}）不在这台机器上，加密的存储位置打不开：用 key import 导入它的备份。备份也找不回来了，用 key backup --new 准备一把新的，再用 key change --lost 重新开始",
            m.id.short()
        )),
        Some(m) => line(format!(
            "主密钥：编号 {}，在这台机器上，{}",
            m.id.short(),
            match m.confirmed {
                true => "备份确认过",
                false => "还没有确认过备份（key backup）",
            }
        )),
    }
    if let Some(p) = &s.master.pending {
        line(format!(
            "准备好的新主密钥：编号 {}，{}",
            p.id.short(),
            match (p.confirmed, &s.master.current) {
                (false, _) => "还没有确认备份（key backup）",
                (true, Some(m)) if !m.present =>
                    "备份确认过了。元数据库是换上它之前的话，接入已经用着它的存储位置就会换上；现在的主密钥找不回来了的话，用 key change --lost 换上",
                (true, Some(_)) => "备份确认过了，还没有换上（key change）",
                (true, None) => "备份确认过了，可以启用加密（location encrypt 名字 on）",
            }
        ));
    }
    for l in &s.locations {
        let mut state = if l.encrypted { "加密" } else { "不加密" }.to_string();
        if l.left_count > 0 {
            state += &format!(
                "，还有 {} 份以前写的副本（{}）没有换过来，serve 或 mount 运行时会接着换",
                l.left_count,
                filestore_core::reserve::size_text(l.left_bytes)
            );
        }
        if !l.behind.is_empty() {
            state += &format!("，{}，旧主密钥的备份别扔", still_old(&l.behind));
        }
        if l.unchecked {
            state += "，还没有整个查过（元数据库和它可能不是同一个时候的）：查过之前不删、不重写上面的副本。serve 或 mount 运行时、它在线时自动查；一直查不完、不要里面的东西了，可以移除它";
        }
        if l.plain_snapshots {
            state += "，上面可能还有没有加密的旧元数据库快照，里面有全部文件名（能写入时换掉）";
        }
        if l.plain_quarantined > 0 {
            state += &format!(
                "，有 {} 份启用加密之前就被隔离的副本没有加密（删掉它们之前一直在）",
                l.plain_quarantined
            );
        }
        for f in &l.unopened {
            state += &format!("，上面有打不开的密钥文件，没有动它：{f}");
        }
        if let Some(old) = &l.old_content {
            state += &format!("，{}", old.describe(l.leaked, merging(l.id).as_ref()));
        }
        if l.leaked {
            state += "，还有数据用着泄露之前的密钥";
        }
        if l.leaked_quarantined > 0 {
            state += &format!(
                "，其中 {} 份是被隔离的副本，不会重写：删掉它们才换得完（maintain quarantine delete --all --location {}）",
                l.leaked_quarantined, l.name
            );
        }
        line(format!("{}：{state}", l.name));
    }
    line(
        if s.snapshots_encrypted {
            "元数据库快照：新放的都加密，不管放到哪个存储位置"
        } else {
            "元数据库快照：不加密（没有存储位置启用加密），里面有全部文件名"
        }
        .into(),
    );
    if let Some(l) = &s.leak {
        let mut state = "正在换掉可能泄露了的主密钥锁着的一切".to_string();
        if !l.snapshots_left.is_empty() {
            state += &format!("；旧快照还没有换掉的：{}", l.snapshots_left.join("、"));
        }
        if !l.snapshots_newer.is_empty() {
            state += &format!(
                "。{} 上有恢复元数据库之前留下的、序号更大的快照，不会自动删：确认不要了就删掉它们，再运行 metadata snapshot create",
                l.snapshots_newer.join("、")
            );
        }
        if l.waiting_deletion > 0 {
            state += &format!(
                "。有 {} 个旧文件等着删除，过了宽限期、那里在线就删",
                l.waiting_deletion
            );
        }
        line(state);
    }
    if let Some(b) = &s.old_backups {
        line(old_backups(b));
    }
    if let Some(l) = &s.lost {
        line(lost(l));
    }
    out
}

/// 一个存储位置上还有什么要用旧主密钥打开。
fn still_old(what: &[StillOld]) -> String {
    let what: Vec<_> = what.iter().map(|w| w.label()).collect();
    what.join("，")
}

/// 主密钥不在、现在读不出来的有哪些。
fn lost(l: &Lost) -> String {
    let size = |bytes: u64| filestore_core::reserve::size_text(bytes);
    let ids: Vec<String> = l.masters.iter().map(|m| m.short()).collect();
    let mut out = String::new();
    if !l.locations.is_empty() {
        let at: Vec<String> = l
            .locations
            .iter()
            .map(|a| format!("{} 上 {} 份（{}）", a.name, a.count, size(a.bytes)))
            .collect();
        out += &format!(
            "这台机器上没有的主密钥（编号 {}）加密的副本读不出来：{}",
            ids.join("、"),
            at.join("、")
        );
        out += &match l.only_count {
            0 => "。它们在别处都有打得开的副本".to_string(),
            n => format!(
                "。其中 {n} 个 object（{}）别处没有打得开的副本，用到它们的文件读不全",
                size(l.only_bytes)
            ),
        };
    }
    if let Some(b) = &l.backups {
        let sep = if out.is_empty() { "" } else { "。" };
        out += &format!(
            "{sep}手动做的加密备份有 {} 份也打不开，最近的是 {}（{}）",
            b.count,
            b.last_name,
            filestore_core::snapshot::readable_time(b.last_at_ms)
        );
    }
    out + "。都没有动：找到那把主密钥的备份，导入就能读"
}

/// 主密钥找不回来了，用新的重新开始：先说清哪些读不出来，加了 `--yes` 才做。
fn start_over(
    meta: &Meta,
    live: &filestore_core::locations::LiveLocations,
    layer: &DataLayer,
    yes: bool,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let s = encryption::status(meta).map_err(text)?;
    // 主密钥在的，由它说清不用这样做。
    let absent = s.master.current.is_some_and(|m| !m.present);
    if absent && !yes {
        let what = s.lost.as_ref().map_or(String::new(), |l| lost(l) + "。\n");
        return Err(format!(
            "{what}先再找一找旧主密钥的备份：找到了用 key import 导入，不用重新开始。\n重新开始不删上面这些，只是不再等旧的主密钥；存储位置上用它加密的旧元数据库快照照常随新的快照换掉。确定要重新开始，加上 --yes"
        ));
    }
    encryption::start_over(layer).map_err(text)?;
    writeln!(out, "换上了新主密钥，重新开始用加密。").map_err(text)?;
    for (name, result) in attach_waiting(live, layer, crate::drivers_cmd::drivers().as_ref()) {
        match result {
            Ok(()) => writeln!(out, "存储位置 {name} 接入了"),
            Err(e) => writeln!(out, "存储位置 {name} 还没有接入：{e}"),
        }
        .map_err(text)?;
    }
    if let Some(l) = encryption::status(meta).map_err(text)?.lost {
        writeln!(out, "{}。", lost(&l)).map_err(text)?;
    }
    Ok(())
}

/// 换主密钥之前做的加密备份。
fn old_backups(b: &OldBackups) -> String {
    format!(
        "换主密钥之前用 metadata backup 做的加密备份有 {} 份，要用旧主密钥打开，最近的是 {}（{}）。还要这些备份的话，旧主密钥的备份别扔",
        b.count,
        b.last_name,
        filestore_core::snapshot::readable_time(b.last_at_ms)
    )
}

const KEEP_SAFE: &str = "拿到主密钥和你的盘的人看得到全部内容；丢了它、这台机器又坏了，加密的内容谁也打不开。\
                         抄在纸上或存在别处，不要和加密的盘放在一起。";

fn backup(meta: &Meta, file: Option<PathBuf>, new: bool) -> Result<(), Failure> {
    let s = keys::master_status(meta).map_err(text)?;
    let id = match (&s.current, new) {
        (Some(m), false) if s.pending.is_none() => m.id,
        // 说了 --new 总是另做一把：以前准备过、没有换上的那把也可能被人看到过。没有说时，准备好的沿用。
        _ => keys::prepare_master(meta, new).map_err(text)?,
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
        println!("存好之后用 key confirm 确认一下：照着存下的输入其中两组。没有确认过的不能用。");
        return Ok(());
    }
    println!("\n存好了吗？不想现在确认就按 Ctrl-C，之后用 key confirm。");
    ask(meta, id)
}

/// 在终端上随机问两组。
fn ask(meta: &Meta, id: KeyId) -> Result<(), Failure> {
    // 每次问的组不同；从不会用到的随机数里取。
    let pick = KeyId::random().0;
    let a = 1 + pick[0] as usize % keys::KEY_GROUPS;
    let b = 1 + (a + pick[1] as usize % (keys::KEY_GROUPS - 1)) % keys::KEY_GROUPS;
    println!("照着存下的（编号 {}）输入其中两组：", id.short());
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
    let next = match keys::master_status(meta).map_err(text)?.current {
        None => "现在可以启用加密：location encrypt 名字 on，或者添加时加 --encrypt",
        Some(m) if m.id == id => "",
        Some(m) if !m.present => "旧的找不回来了的话，换上它重新开始：key change --lost",
        Some(_) => "换上它：key change",
    };
    println!("对上了，备份确认过了。{next}");
    Ok(())
}

fn parse_groups(input: &str) -> Result<Vec<(usize, String)>, Failure> {
    let lines = input.lines().map(str::trim).filter(|l| !l.is_empty());
    lines
        .map(|a| {
            let (n, t) = a
                .split_once('=')
                .ok_or_else(|| format!("“{a}”要写成 第几组=那一组的 5 个字符"))?;
            let n = n.trim().parse().map_err(|_| format!("“{n}”不是第几组"))?;
            Ok((n, t.trim().to_string()))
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
pub(crate) fn change(
    meta: &Meta,
    layer: &DataLayer,
    leaked: bool,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let old = encryption::change_master(layer, leaked).map_err(text)?;
    let mut line = |l: &str| writeln!(out, "{l}").map_err(text);
    if leaked {
        line(
            "换上了新主密钥，各加密的存储位置也换了新的密钥。serve 或 mount 运行时会把已有的数据都重写一遍、\
             把旧的元数据库快照换掉（key status 看进度）；都做完之后，这些存储位置上的副本和快照，旧主密钥都打不开。\
             别人已经拷走的旧数据救不回来。",
        )?;
    } else {
        line("换上了新主密钥。数据没有动，不用重写。")?;
    }
    let lost_still = encryption::status(meta).map_err(text)?.lost;
    if let Some(l) = &lost_still {
        line(&format!("{}。", lost(l)))?;
    }
    if old.is_none() {
        return line(
            "各存储位置都更新了，上面的都用新主密钥打得开，刚换下的那把主密钥的备份可以不要了。自己另外留的旧拷贝（整盘的镜像、拷到别处的元数据库备份）除外：它们仍然要用旧的打开。",
        );
    }
    line("旧主密钥的备份现在别扔，这些还要用它打开：")?;
    for (name, what) in &old.locations {
        line(&format!("  {name}：{}", still_old(what)))?;
    }
    if let Some(b) = &old.backups {
        line(&format!("  {}", old_backups(b)))?;
    }
    if !old.locations.is_empty() {
        line("存储位置上的，serve 或 mount 运行时、能写入时自动更新。key status 看还剩什么。")?;
    }
    Ok(())
}

/// `location encrypt`。
pub(crate) fn encrypt(
    layer: &DataLayer,
    name: &str,
    to: EncryptTo,
    yes: bool,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let left = |layer: &DataLayer| -> Result<u64, Failure> {
        let s = encryption::status_of(layer, name).map_err(text)?;
        Ok(s.map_or(0, |l| l.left_count))
    };
    let merges = |layer: &DataLayer| {
        let mut all = layer.location_view().into_iter();
        let l = all.find(|l| l.name == name);
        l.is_some_and(|l| layer.merge_state(l.id).is_some())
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
                if merges(layer) {
                    line("它把数据接着写在段文件（装很多 object 的大文件）里：换过来之后、合并之前，没有加密的旧内容还在里面，直接看文件就找得到。全部换过来之后会自动合并掉，做完没有用 key status 看。".into())?;
                }
                line(
                    "换掉的旧内容只是删除：用专门的恢复工具可能还找得回来。很在意的话，换一块盘、从一开始就加密，再把旧盘彻底擦除。".into(),
                )?;
            }
        }
        EncryptTo::Off => {
            if !yes && encryption::is_last_encrypted(layer, name).map_err(text)? {
                return Err(format!(
                    "{name} 是最后一个加密的存储位置。停用之后，放到各存储位置的元数据库快照也不加密，里面有全部文件名。确定要停用就加 --yes"
                ));
            }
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
        KeyCommand::Change {
            lost: true, yes, ..
        } => start_over(meta, live, layer, yes, out),
        KeyCommand::Change { leaked, .. } => change(meta, layer, leaked, out),
        KeyCommand::Status => status(meta, Some(layer), out),
        KeyCommand::Backup { .. } | KeyCommand::Confirm => {
            Err("这条命令不能转给运行中的服务".into())
        }
    }
}
