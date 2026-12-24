//! 新文件规则的命令（`file rule`）：查看、设置、删除、把失效的规则重新设到目录上，以及对已有
//! 文件应用。和别的 `file` 命令一样，有常驻进程时转给它执行。

use clap::Subcommand;
use filestore_core::clock::{Clock, SystemClock};
use filestore_core::naming::path::resolve;
use filestore_core::naming::{
    ApplyGroup, Fs, Kind, NewFileRule, ROOT, RuleLine, Selection, TagChange, extensions_text,
    parse_extensions, parse_rule_tags,
};

use crate::files::{Io, outln};

#[derive(Subcommand)]
pub enum RuleCommand {
    /// 列出全部新文件规则（目录已删除的失效规则也列出，带编号）
    #[command(alias = "ls")]
    List,
    /// 查看一个目录的规则，以及它从哪个上级目录继承规则
    Show { dir: String },
    /// 设置一个目录的规则（整组替换）；已经打下的标签不动
    Set {
        dir: String,
        #[arg(
            long = "line",
            value_name = "扩展名:标签",
            required = true,
            help = concat!(
                "一条规则：扩展名条件:标签，例如 '.ts,.flv:类型=录像,用途=录制'；扩展名条件为空",
                "（':重要度=高'）表示其他所有普通文件。可以给几条；同一个扩展名只能写在一条里，",
                "所以先后不影响结果"
            )
        )]
        lines: Vec<String>,
    },
    /// 去掉一个目录的规则；它打过的标签保留
    ///
    /// 给目录，或者用 --id 给编号（失效的规则只能用编号）。
    #[command(alias = "rm")]
    Remove {
        #[arg(required_unless_present = "id", conflicts_with = "id")]
        dir: Option<String>,
        #[arg(long)]
        id: Option<i64>,
    },
    /// 把一条失效的规则（按编号）重新设到一个目录上
    Attach { id: i64, dir: String },
    /// 对一个目录下已有的普通文件应用规则
    ///
    /// 按规则算一遍，列出改动，再按选中的组执行。
    Apply {
        dir: String,
        /// 只列出改动，不执行
        #[arg(long)]
        dry_run: bool,
        // 说明写成一个字符串：文档注释折行处会多出空格。
        #[arg(
            long,
            value_delimiter = ',',
            value_parser = parse_group,
            help = concat!(
                "执行哪几组，逗号分隔：add（补上）、rewrite（改写）、remove（去掉）、",
                "overwrite（覆盖非规则的标签）、links（硬链接的各条路径算出的不同）。",
                "默认前三组"
            )
        )]
        groups: Vec<ApplyGroup>,
    },
}

fn parse_group(s: &str) -> Result<ApplyGroup, String> {
    ApplyGroup::parse(s.trim())
        .ok_or_else(|| format!("不认识的组：{s}（add、rewrite、remove、overwrite、links）"))
}

/// 命令行上的一条规则：`扩展名条件:标签`。
fn parse_line(s: &str) -> Result<RuleLine, String> {
    let (exts, tags) = s
        .split_once(':')
        .ok_or_else(|| format!("规则要写成 扩展名条件:标签，例如 .ts,.flv:类型=录像：{s}"))?;
    Ok(RuleLine {
        extensions: parse_extensions(exts).map_err(|e| e.to_string())?,
        tags: parse_rule_tags(tags).map_err(|e| e.to_string())?,
    })
}

fn line_text(l: &RuleLine) -> String {
    let cond = if l.extensions.is_empty() {
        "其他所有文件".to_string()
    } else {
        extensions_text(&l.extensions)
    };
    let tags: Vec<String> = l.tags.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("{cond} → {}", tags.join(", "))
}

fn show_rule(fs: &Fs, r: &NewFileRule, io: &mut Io) -> Result<(), String> {
    let counts = fs.new_file_rule_counts(r).map_err(|e| e.to_string())?;
    match r.orphaned_at {
        None => outln!(io, "{}  （编号 {}）", r.path, r.id),
        Some(at) => {
            let now = SystemClock.now().0;
            outln!(
                io,
                "{}  （编号 {}，失效的规则：目录{}删除）",
                r.path,
                r.id,
                if now.saturating_sub(at.0) < 1000 {
                    "刚刚".to_string()
                } else {
                    format!(" {}", crate::time_text::ago(now, at.0))
                }
            )
        }
    }
    for (l, n) in r.lines.iter().zip(&counts.lines) {
        outln!(io, "  {}  （{n} 个文件带着）", line_text(l));
    }
    outln!(io, "  带着这里的规则打的标签的文件：{}", counts.files);
    Ok(())
}

fn dir_of(fs: &Fs, path: &str) -> Result<filestore_core::naming::Ino, String> {
    let ino = resolve(fs, &fs.admin_ctx(), path)?;
    if fs.getattr(ino).map_err(|e| e.to_string())?.kind != Kind::Dir {
        return Err(format!("{path} 不是目录"));
    }
    Ok(ino)
}

fn changes_text(c: &[TagChange]) -> String {
    c.iter().map(TagChange::text).collect::<Vec<_>>().join("；")
}

pub(crate) fn run(fs: &Fs, cmd: RuleCommand, io: &mut Io) -> Result<(), String> {
    let e = |x: filestore_core::naming::FsError| x.to_string();
    match cmd {
        RuleCommand::List => {
            let rules = fs.new_file_rules().map_err(e)?;
            if rules.is_empty() {
                outln!(io, "没有新文件规则。");
            }
            for r in &rules {
                show_rule(fs, r, io)?;
            }
        }
        RuleCommand::Show { dir } => {
            let ino = dir_of(fs, &dir)?;
            match fs.new_file_rule_of(ino).map_err(e)? {
                Some(r) => show_rule(fs, &r, io)?,
                None => outln!(io, "{dir} 自己没有新文件规则。"),
            }
            let rules = fs.new_file_rules().map_err(e)?;
            let mut cur = ino;
            while cur != ROOT {
                cur = fs.parent_of_dir(cur).map_err(e)?;
                if let Some(r) = rules.iter().find(|r| r.dir == Some(cur)) {
                    outln!(
                        io,
                        "上级目录 {} 设了规则，在这里新建的文件也按它打标签（同一个键以近的为准）。",
                        r.path
                    );
                    break;
                }
            }
        }
        RuleCommand::Set { dir, lines } => {
            let ino = dir_of(fs, &dir)?;
            let lines = lines
                .iter()
                .map(|l| parse_line(l))
                .collect::<Result<Vec<_>, _>>()?;
            let id = fs.set_new_file_rule(ino, &lines).map_err(e)?;
            let rule = fs.new_file_rule(id).map_err(e)?;
            show_rule(fs, &rule, io)?;
            let n = fs.new_file_rule_counts(&rule).map_err(e)?.files;
            outln!(
                io,
                "已保存。已有的文件不受影响{}；要按现在的规则重算，用 file rule apply {dir}",
                if n > 0 {
                    format!("，其中 {n} 个带着这里的规则以前打的标签")
                } else {
                    String::new()
                }
            );
        }
        RuleCommand::Remove { dir, id } => {
            let id = match (dir, id) {
                (_, Some(id)) => id,
                (Some(dir), None) => {
                    let ino = dir_of(fs, &dir)?;
                    fs.new_file_rule_of(ino)
                        .map_err(e)?
                        .ok_or_else(|| format!("{dir} 没有新文件规则"))?
                        .id
                }
                (None, None) => return Err("要给目录或 --id".into()),
            };
            let n = fs.delete_new_file_rule(id).map_err(e)?;
            outln!(
                io,
                "已删除。它打过的标签保留（{n} 个文件），来源显示为“规则已删除”。"
            );
        }
        RuleCommand::Attach { id, dir } => {
            let ino = dir_of(fs, &dir)?;
            fs.attach_new_file_rule(id, ino).map_err(e)?;
            show_rule(fs, &fs.new_file_rule(id).map_err(e)?, io)?;
        }
        RuleCommand::Apply {
            dir,
            dry_run,
            groups,
        } => {
            let ino = dir_of(fs, &dir)?;
            let plan = fs.plan_apply_rules(ino).map_err(e)?;
            outln!(
                io,
                "{} 下有 {} 个普通文件。",
                plan.dir_path,
                plan.file_total
            );
            if !plan.uploading.is_empty() {
                outln!(
                    io,
                    "另有 {} 个文件正在上传，没有算（建的时候已经按上传完的名字打了规则标签）：{}",
                    plan.uploading.len(),
                    plan.uploading.join("、")
                );
            }
            if plan.items.is_empty() {
                outln!(io, "没有要改的：文件带着的标签和现在的规则给的一致。");
                return Ok(());
            }
            let sel = Selection {
                groups: if groups.is_empty() {
                    Vec::new()
                } else {
                    ApplyGroup::ALL
                        .iter()
                        .map(|g| (*g, groups.contains(g)))
                        .collect()
                },
                ..Selection::default()
            };
            for g in ApplyGroup::ALL {
                let items: Vec<_> = plan.items.iter().filter(|i| i.group == g).collect();
                if items.is_empty() {
                    continue;
                }
                let on = items.iter().any(|i| sel.selects(i));
                outln!(
                    io,
                    "{}（{}）：{} 个文件{}",
                    g.label(),
                    g.code(),
                    items.len(),
                    if on { "，执行" } else { "，不执行" }
                );
                for i in items.iter().take(50) {
                    outln!(io, "  {}  {}", i.path, changes_text(&i.changes));
                }
                if items.len() > 50 {
                    outln!(io, "  ……还有 {} 个", items.len() - 50);
                }
            }
            let p = fs.preview_apply(&plan, &sel).map_err(e)?;
            outln!(io, "对放置的影响（只算选中的组）：");
            for line in p.lines() {
                outln!(io, "  {line}");
            }
            for c in &p.conflicts {
                outln!(io, "提示：{c}");
            }
            if dry_run {
                return Ok(());
            }
            let report = fs.apply_rules(&plan, &sel, &mut |_, _| true).map_err(e)?;
            outln!(io, "{}", report.message());
        }
    }
    let _ = io.out.flush();
    Ok(())
}
