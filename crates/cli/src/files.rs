//! 按路径操作文件和目录的命令。路径从根目录起逐级解析成 inode，之后调用命名层。
//!
//! 命令行以超级用户身份操作；跟随符号链接只在路径的中间各级发生，最后一级不跟随。

use std::io::{Read, Write};
use std::path::PathBuf;

use clap::Subcommand;
use filestore_core::clock::{Clock, SystemClock};
use filestore_core::naming::path::{parent_of, resolve};
use filestore_core::naming::{
    Attr, Entry, Fs, FsError, Kind, ROOT, RenameFlags, RuleTag, SetAttr, TagOrigin, XattrFlag,
};

#[derive(Subcommand)]
pub enum FileCommand {
    /// 列出目录
    Ls {
        #[arg(default_value = "/")]
        path: String,
    },
    /// 创建目录
    Mkdir {
        path: String,
        /// 同时创建缺少的上级目录
        #[arg(short, long)]
        parents: bool,
    },
    /// 把本地文件写成一个文件，已存在则覆盖内容
    Put {
        /// 本地文件；写 - 是从标准输入读
        #[arg(value_name = "本地文件")]
        source: PathBuf,
        path: String,
    },
    /// 读出文件内容到标准输出
    Cat { path: String },
    /// 删除文件或符号链接
    Rm { path: String },
    /// 删除空目录
    Rmdir { path: String },
    /// 改名或移动；目标已存在时覆盖
    Mv {
        src: String,
        dst: String,
        /// 目标已存在则失败
        #[arg(long)]
        no_replace: bool,
        /// 两个名字互换
        #[arg(long)]
        exchange: bool,
    },
    /// 建链接：默认硬链接，-s 建符号链接
    Ln {
        target: String,
        link: String,
        #[arg(short, long)]
        symbolic: bool,
    },
    /// 查看属性
    Stat { path: String },
    /// 改权限位（八进制）
    Chmod { mode: String, path: String },
    /// 改属主和属组
    ///
    /// 只改这一个文件或目录，不改里面的。从网页、WebDAV、命令行新建的文件用根目录的，改 / 就改了它们
    /// 以后用的。
    Chown {
        /// 用户名、UID，或者 用户:组；不写组就只改属主
        #[arg(value_name = "用户[:组]")]
        owner: String,
        path: String,
    },
    /// 改长度
    Truncate { path: String, length: u64 },
    /// 扩展属性
    #[command(subcommand)]
    Xattr(XattrCommand),
    /// 文件标签：决定普通文件按哪条绑定放置
    #[command(subcommand)]
    Tag(TagCommand),
    /// 测速：看慢在盘还是慢在系统
    ///
    /// 在一个目录里建临时子目录，经过整个文件系统写、读、删一些文件，再直接测放了副本的存储位置。要
    /// 一两分钟，测完删掉。
    Benchmark {
        dir: String,
        /// 要用到的存储位置在网络上时，确认可以占用流量（不加时说明最多要多少，不开始）
        #[arg(long)]
        yes: bool,
        /// 目录是这台机器上的路径（例如挂载点里的），经过操作系统测，不和存储位置比
        #[arg(long)]
        mounted: bool,
    },
    /// 新文件规则：设在目录上，新建的普通文件自动打哪些标签
    #[command(subcommand)]
    Rule(crate::rules_cmd::RuleCommand),
}

#[derive(Subcommand)]
pub enum TagCommand {
    /// 列出标签和各自的来源
    #[command(alias = "ls")]
    List { path: String },
    /// 打标签：同一个键后写的生效，来源记成这次
    Set {
        path: String,
        /// 键=值，可以给几个
        #[arg(value_name = "键=值", required = true)]
        tags: Vec<String>,
        /// 键必须是新的
        #[arg(long, conflicts_with = "replace")]
        create: bool,
        /// 键必须已有
        #[arg(long)]
        replace: bool,
        /// 来源里自报的名字（例如脚本的名字）
        #[arg(long, default_value = "")]
        name: String,
        /// 来源里的一句说明
        #[arg(long, default_value = "")]
        note: String,
    },
    /// 去掉标签
    #[command(alias = "rm")]
    Remove {
        path: String,
        #[arg(value_name = "键", required = true)]
        keys: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum XattrCommand {
    /// 读出一个扩展属性
    Get { path: String, name: String },
    /// 设置一个扩展属性
    Set {
        path: String,
        name: String,
        value: String,
    },
    /// 列出扩展属性的名字
    #[command(alias = "ls")]
    List { path: String },
    /// 去掉一个扩展属性
    #[command(alias = "rm")]
    Remove { path: String, name: String },
}

/// `file put` 的本地文件写成 `-`：从标准输入读。
pub fn is_stdin(source: &std::path::Path) -> bool {
    source == std::path::Path::new("-")
}

fn e(err: FsError) -> String {
    err.to_string()
}

fn kind_char(k: Kind) -> char {
    match k {
        Kind::File => '-',
        Kind::Dir => 'd',
        Kind::Symlink => 'l',
        Kind::Fifo => 'p',
        Kind::Socket => 's',
        Kind::CharDev => 'c',
        Kind::BlockDev => 'b',
    }
}

fn describe(a: &Attr) -> String {
    format!(
        "{}{:04o} {:>3} {:>5} {:>5} {:>12}  ino={}",
        kind_char(a.kind),
        a.mode,
        a.nlink,
        a.uid,
        a.gid,
        a.length,
        a.ino
    )
}

/// 命令的输入输出。本地执行时是进程的标准输入输出，转给常驻进程执行时是连接的两端。
pub struct Io<'a> {
    pub stdin: &'a mut dyn Read,
    pub out: &'a mut dyn Write,
}

macro_rules! outln {
    ($io:expr) => {
        writeln!($io.out).map_err(|x| x.to_string())?
    };
    ($io:expr, $($arg:tt)*) => {
        writeln!($io.out, $($arg)*).map_err(|x| x.to_string())?
    };
}
pub(crate) use outln;

pub fn run(fs: &Fs, cmd: FileCommand, io: &mut Io) -> Result<(), String> {
    let ctx = fs.admin_ctx();
    match cmd {
        FileCommand::Ls { path } => {
            let ino = resolve(fs, &ctx, &path)?;
            let attr = fs.getattr(ino).map_err(e)?;
            if attr.kind != Kind::Dir {
                outln!(io, "{}  {}", describe(&attr), path);
                return Ok(());
            }
            let mut after: Option<String> = None;
            loop {
                let page = fs.readdir(&ctx, ino, after.as_deref(), 500).map_err(e)?;
                if page.is_empty() {
                    break;
                }
                for ent in &page {
                    let a = fs.getattr(ent.ino).map_err(e)?;
                    let suffix = if ent.kind == Kind::Symlink {
                        format!(" -> {}", fs.readlink(ent.ino).map_err(e)?)
                    } else {
                        String::new()
                    };
                    outln!(io, "{}  {}{}", describe(&a), ent.name, suffix);
                }
                after = page.last().map(|x| x.name.clone());
            }
        }
        FileCommand::Mkdir { path, parents } => {
            if parents {
                let mut cur = ROOT;
                for part in path.split('/').filter(|p| !p.is_empty()) {
                    cur = match fs.lookup(&ctx, cur, part) {
                        Ok(a) if a.kind == Kind::Dir => a.ino,
                        Ok(_) => return Err(format!("{part} 不是目录")),
                        Err(FsError::NotFound) => {
                            fs.mkdir(&ctx, cur, part, 0o755, 0o022).map_err(e)?.ino
                        }
                        Err(x) => return Err(e(x)),
                    };
                }
            } else {
                let (dir, name) = parent_of(fs, &ctx, &path)?;
                fs.mkdir(&ctx, dir, &name, 0o755, 0o022).map_err(e)?;
            }
        }
        FileCommand::Put { source, path } => {
            let mut data = Vec::new();
            if is_stdin(&source) {
                io.stdin.read_to_end(&mut data).map_err(|x| x.to_string())?;
            } else {
                data = std::fs::read(&source).map_err(|x| format!("{}：{x}", source.display()))?;
            }
            let (dir, name) = parent_of(fs, &ctx, &path)?;
            let ino = match fs.lookup(&ctx, dir, &name) {
                Ok(a) => a.ino,
                Err(FsError::NotFound) => fs.create(&ctx, dir, &name, 0o644, 0o022).map_err(e)?.ino,
                Err(x) => return Err(e(x)),
            };
            fs.open(&ctx, ino, false, true).map_err(e)?;
            let r = (|| {
                fs.setattr(
                    &ctx,
                    ino,
                    &SetAttr {
                        size: Some(0),
                        ..Default::default()
                    },
                )?;
                fs.write(&ctx, ino, 0, &data)?;
                fs.flush(ino)
            })();
            fs.close(ino).map_err(e)?;
            r.map_err(e)?;
            outln!(io, "已写入 {} 字节", data.len());
        }
        FileCommand::Cat { path } => {
            let ino = resolve(fs, &ctx, &path)?;
            fs.open(&ctx, ino, true, false).map_err(e)?;
            let r = (|| {
                let len = fs.getattr(ino)?.length;
                let mut off = 0;
                while off < len {
                    let chunk = fs.read(ino, off, (4 << 20).min(len - off))?;
                    if chunk.is_empty() {
                        break;
                    }
                    off += chunk.len() as u64;
                    io.out
                        .write_all(&chunk)
                        .map_err(|x| FsError::Meta(x.to_string()))?;
                }
                Ok(())
            })();
            fs.close(ino).map_err(e)?;
            r.map_err(e)?;
        }
        FileCommand::Rm { path } => {
            let (dir, name) = parent_of(fs, &ctx, &path)?;
            fs.unlink(&ctx, dir, &name).map_err(e)?;
        }
        FileCommand::Rmdir { path } => {
            let (dir, name) = parent_of(fs, &ctx, &path)?;
            fs.rmdir(&ctx, dir, &name).map_err(e)?;
        }
        FileCommand::Mv {
            src,
            dst,
            no_replace,
            exchange,
        } => {
            let (sd, sn) = parent_of(fs, &ctx, &src)?;
            // 目标是已存在的目录时，移到它里面（同 mv 的惯例）。
            let (dd, dn) = match resolve(fs, &ctx, &dst) {
                Ok(i) if !exchange && fs.getattr(i).map_err(e)?.kind == Kind::Dir => {
                    (i, sn.clone())
                }
                _ => parent_of(fs, &ctx, &dst)?,
            };
            fs.rename(
                &ctx,
                sd,
                &sn,
                dd,
                &dn,
                RenameFlags {
                    no_replace,
                    exchange,
                },
            )
            .map_err(e)?;
        }
        FileCommand::Ln {
            target,
            link,
            symbolic,
        } => {
            let (dir, name) = parent_of(fs, &ctx, &link)?;
            if symbolic {
                fs.symlink(&ctx, dir, &name, &target).map_err(e)?;
            } else {
                let ino = resolve(fs, &ctx, &target)?;
                fs.link(&ctx, ino, dir, &name).map_err(e)?;
            }
        }
        FileCommand::Stat { path } => {
            let ino = resolve(fs, &ctx, &path)?;
            let a = fs.getattr(ino).map_err(e)?;
            outln!(io, "{}", describe(&a));
            let at = filestore_core::snapshot::readable_time;
            outln!(io, "修改 {}", at(a.mtime.0));
            outln!(io, "变更 {}", at(a.ctime.0));
            outln!(io, "访问 {}", at(a.atime.0));
        }
        FileCommand::Chmod { mode, path } => {
            let m = u16::from_str_radix(&mode, 8).map_err(|_| format!("不是八进制权限：{mode}"))?;
            let ino = resolve(fs, &ctx, &path)?;
            fs.setattr(
                &ctx,
                ino,
                &SetAttr {
                    mode: Some(m),
                    ..Default::default()
                },
            )
            .map_err(e)?;
        }
        FileCommand::Chown { owner, path } => {
            let (uid, gid) = filestore_core::accounts::parse(&owner)?;
            let ino = resolve(fs, &ctx, &path)?;
            fs.setattr(
                &ctx,
                ino,
                &SetAttr {
                    uid: Some(uid),
                    gid,
                    ..Default::default()
                },
            )
            .map_err(e)?;
        }
        FileCommand::Truncate { path, length } => {
            let ino = resolve(fs, &ctx, &path)?;
            fs.setattr(
                &ctx,
                ino,
                &SetAttr {
                    size: Some(length),
                    ..Default::default()
                },
            )
            .map_err(e)?;
        }
        FileCommand::Tag(t) => match t {
            TagCommand::List { path } => {
                let ino = resolve(fs, &ctx, &path)?;
                let now = SystemClock.now().0;
                for t in fs.tags(&ctx, ino).map_err(e)? {
                    let s = &t.source;
                    let mut from = vec![match s.rule {
                        None => s.entry.label().to_string(),
                        Some(RuleTag::Live(_)) => format!("规则 {}", s.name),
                        Some(RuleTag::Orphaned(_)) => {
                            format!("失效的规则（目录已删除）{}", s.name)
                        }
                        Some(RuleTag::Deleted) => format!("规则已删除（原设在 {}）", s.name),
                    }];
                    if s.rule.is_none() && !s.name.is_empty() {
                        from.push(s.name.clone());
                    }
                    from.push(crate::time_text::ago(now, s.at.0));
                    if !s.note.is_empty() {
                        from.push(s.note.clone());
                    }
                    outln!(io, "{}={}  （{}）", t.key, t.value, from.join("，"));
                }
            }
            TagCommand::Set {
                path,
                tags,
                create,
                replace,
                name,
                note,
            } => {
                let ino = resolve(fs, &ctx, &path)?;
                let flag = if create {
                    XattrFlag::Create
                } else if replace {
                    XattrFlag::Replace
                } else {
                    XattrFlag::Any
                };
                let origin = TagOrigin {
                    entry: Entry::Cli,
                    name,
                    note,
                };
                for t in &tags {
                    let (k, v) = t
                        .split_once('=')
                        .ok_or_else(|| format!("标签要写成 键=值：{t}"))?;
                    fs.set_tag(&ctx, ino, k, v, flag, &origin)
                        .map_err(|x| format!("{t}：{x}"))?;
                }
            }
            TagCommand::Remove { path, keys } => {
                let ino = resolve(fs, &ctx, &path)?;
                for k in &keys {
                    fs.remove_tag(&ctx, ino, k)
                        .map_err(|x| format!("{k}：{x}"))?;
                }
            }
        },
        // 要用到存储位置，由调用方处理（见 `benchmark_cmd`）。
        FileCommand::Benchmark { .. } => return Err("测速不能这样执行".into()),
        FileCommand::Rule(r) => crate::rules_cmd::run(fs, r, io)?,
        FileCommand::Xattr(x) => match x {
            XattrCommand::Get { path, name } => {
                let ino = resolve(fs, &ctx, &path)?;
                let v = fs.get_xattr(&ctx, ino, &name).map_err(e)?;
                io.out.write_all(&v).map_err(|x| x.to_string())?;
                outln!(io);
            }
            XattrCommand::Set { path, name, value } => {
                let ino = resolve(fs, &ctx, &path)?;
                fs.set_xattr(
                    &ctx,
                    ino,
                    &name,
                    value.as_bytes(),
                    XattrFlag::Any,
                    Entry::Cli,
                )
                .map_err(e)?;
            }
            XattrCommand::List { path } => {
                let ino = resolve(fs, &ctx, &path)?;
                for n in fs.list_xattr(ino).map_err(e)? {
                    outln!(io, "{n}");
                }
            }
            XattrCommand::Remove { path, name } => {
                let ino = resolve(fs, &ctx, &path)?;
                fs.remove_xattr(&ctx, ino, &name).map_err(e)?;
            }
        },
    }
    Ok(())
}
