//! 等着离线的存储位置的事：`maintain waiting …`，列出来，不等了就删掉。

use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::placement::LocationNames;
use filestore_core::reserve::size_text;

use crate::cli::*;

/// 别的副本读不出来、因而没有删的：多少，读不出来的在哪里，怎么办。
pub(crate) fn unread_text(u: &filestore_core::data::Unconfirmed, names: &LocationNames) -> String {
    let mut out = format!(
        "{} 个 object 的其他副本读不出来，多余的、到期的副本和等着删的旧文件先留着",
        u.objects
    );
    if !u.at.is_empty() {
        let at: Vec<String> =
            u.at.iter()
                .map(|(l, n)| format!("{} 上 {n} 份", names.show(*l)))
                .collect();
        out += &format!("（读不出来的：{}）", at.join("，"));
    }
    if !u.too_many.is_empty() {
        let at: Vec<String> = u.too_many.iter().map(|l| names.show(*l)).collect();
        out += &format!("；{} 上读不出来的太多，暂时不再读那里来确认", at.join("、"));
    }
    out + "：读出错的过一小时会再试，丢了、坏了的过一天；看看那些盘是不是坏了，修好之后运行 filestore check \
           马上重新检查"
}

/// 等待确认的副本，按在等哪个存储位置；和别的副本读不出来、因而没有删的。
pub(crate) fn print_waiting(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    out: &mut dyn std::io::Write,
) -> Result<(), Failure> {
    let waits = layer.waits().map_err(|e| e.to_string())?;
    let mut lines = Vec::new();
    if waits.at.is_empty() {
        lines.push("没有等待确认的副本。".to_string());
    }
    let names = locations::names(meta).map_err(|e| e.to_string())?;
    let blobs: Vec<_> = waits.at.values().flat_map(|w| &w.listed).copied().collect();
    let files =
        filestore_core::naming::path::files_of_blobs(meta, &blobs).map_err(|e| e.to_string())?;
    for (loc, w) in &waits.at {
        let copies =
            |what: &str, a: (usize, u64)| format!("{what} {} 份（{}）", a.0, size_text(a.1));
        lines.push(format!(
            "等 {} 上线，确认它上面的副本完好之后删除：{}，{}",
            names.show(*loc),
            copies("到期的缓存副本", w.cache),
            copies("多余的副本", w.surplus)
        ));
        let on: Vec<String> =
            w.on.iter()
                .map(|(l, a)| copies(&names.show(*l), *a))
                .collect();
        lines.push(format!("  现在在：{}", on.join("，")));
        if w.with_others.0 > 0 {
            let others: Vec<String> = w.others.iter().map(|l| names.show(*l)).collect();
            lines.push(format!(
                "  其中 {}，还要 {} 一起上线",
                copies("", w.with_others).trim_start(),
                others.join("、")
            ));
        }
        lines.push(format!("  涉及 {} 个文件", w.files));
        let mut paths: Vec<_> = w.listed.iter().filter_map(|b| files.get(b)).collect();
        paths.sort_by(|a, b| a.path.cmp(&b.path));
        lines.extend(paths.iter().map(|f| format!("    {}", f.path)));
        if w.files > paths.len() && !paths.is_empty() {
            lines.push(format!("    ……还有 {} 个", w.files - paths.len()));
        }
        if w.batch != Default::default() {
            // 默认只删到期的缓存副本：在等的都是多余的副本时，不加 --surplus 什么也删不了。
            let surplus = if w.batch.cache.0 == 0 {
                " --surplus"
            } else {
                ""
            };
            lines.push(format!(
                "  不想等：maintain waiting delete {}{surplus}",
                names.show(*loc)
            ));
        }
    }
    let unread = layer.unconfirmed().map_err(|e| e.to_string())?;
    if unread != Default::default() {
        lines.push(unread_text(&unread, &names));
    }
    for l in lines {
        writeln!(out, "{l}").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 不等 `location` 上线直接删：没有给确认码时说明会删掉什么，返回 `None`；给了的返回要做的事。
pub(crate) fn delete_waiting_of(
    layer: &filestore_core::data::DataLayer,
    meta: &Meta,
    location: &str,
    cache: bool,
    surplus: bool,
    confirm: Option<String>,
    out: &mut dyn std::io::Write,
) -> Result<Option<filestore_core::data::DeleteWaiting>, Failure> {
    let id = locations::by_name(meta, location)
        .map_err(|e| e.to_string())?
        .id;
    if let Some(code) = confirm {
        let confirm = filestore_core::digest::Digest::parse(&code)
            .ok_or("确认码要照抄不带 --confirm 时给出的")?;
        return Ok(Some(filestore_core::data::DeleteWaiting {
            location: id,
            cache,
            surplus,
            confirm,
        }));
    }
    let waits = layer.waits().map_err(|e| e.to_string())?;
    let batch = waits
        .at
        .get(&id)
        .map(|w| w.batch.clone())
        .unwrap_or_default();
    let mark = |on: bool| if on { "会删" } else { "不删" };
    let only = batch.only_there[match (cache, surplus) {
        (true, false) => 0,
        (false, _) => 1,
        (true, true) => 2,
    }];
    let picked = if cache { batch.cache.0 } else { 0 } + if surplus { batch.surplus.0 } else { 0 };
    let mut lines = vec![
        format!(
            "{}：到期的缓存副本 {} 份（{}）",
            mark(cache),
            batch.cache.0,
            size_text(batch.cache.1)
        ),
        format!(
            "{}：多余的副本 {} 份（{}）{}",
            mark(surplus),
            batch.surplus.0,
            size_text(batch.surplus.1),
            if surplus {
                ""
            } else {
                "，也要删就加上 --surplus"
            }
        ),
    ];
    if picked == 0 {
        lines.push(format!("没有只等 {location} 上线、可以这样删的副本"));
    } else {
        lines.push(format!(
            "删完后，{only} 个文件只剩 {location} 上的副本。它上面的副本不会先核对；在线的副本照样先读出来核对"
        ));
        lines.push(format!(
            "文件过了宽限期才真的删：到时候 {location} 还离线，也照删；那时别处已经没有副本的记录了（比如移除了 {location}），就不删，重新算作副本"
        ));
        lines.push(format!(
            "如果 {location} 已经坏了、找不回来，不要这样删，应当强制移除它：location remove {location} --force，先看会丢失什么"
        ));
        let mut again = format!("maintain waiting delete {location}");
        if surplus {
            again += " --surplus";
        }
        if !cache {
            again += " --no-cache";
        }
        lines.push(format!(
            "确认要删：{again} --confirm {}",
            batch.confirm(cache, surplus)
        ));
    }
    for l in lines {
        writeln!(out, "{l}").map_err(|e| e.to_string())?;
    }
    Ok(None)
}
