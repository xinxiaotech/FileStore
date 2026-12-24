//! 放置策略的命令（`policy`）：默认策略、起了名字的副本要求（`policy requirement`）、
//! 绑定（`policy binding`）。改动先给出预览；带 `--dry-run` 时只预览。设置只改元数据库，常驻进程
//! 在运行时照样可以改，它看到设置变了会尽快做一次全量调和。

use std::collections::BTreeMap;
use std::sync::Arc;

use clap::{Args, Subcommand};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::placement::{
    Count, LocationInfo, LocationNames, MinCopies, ObservedState, ReplicaRequirementClause,
    Selector, by_configuration,
};
use filestore_core::policy_preview;
use filestore_core::policy_store::{
    self, Binding, ConfigChange, DEFAULT_CACHE_TTL, Part, PolicyConfig, PolicyParts, ReadPart,
    RequirementId, WritePart,
};

use crate::cli::Failure;

/// 策略几个部分的修改：没给的不动。绑定和默认策略共用。
#[derive(Args, Default, Debug)]
pub struct PartArgs {
    /// 持久副本要求：引用哪个副本要求（写名字）
    #[arg(long, value_name = "副本要求")]
    pub durable: Option<String>,
    /// 持久副本要求的简写：任意存储位置上存几份持久副本（引用自动生成的副本要求）
    #[arg(long, conflicts_with = "durable")]
    pub copies: Option<usize>,
    /// 和 --copies 一起用：分散条件，标签取值相同的存储位置至多放一份，例如 disk
    #[arg(long, requires = "copies")]
    pub spread_by: Option<String>,
    /// 保底份数：任何时候至少保有几份互相独立的副本（持久副本和缓存副本都算），
    /// 写入时达到才回报完成。正整数
    #[arg(long)]
    pub min_copies: Option<usize>,
    /// 保底份数的计数键：这个存储位置标签取值相同的存储位置只算一份，例如 disk；
    /// 空串表示按存储位置计
    #[arg(long)]
    pub count_by: Option<String>,
    /// 读缓存：副本要求的名字，或者 标签=值（引用自动生成的“1 份，放在 标签=值”）；
    /// 空串表示不用读缓存
    #[arg(long, value_name = "副本要求或标签=值")]
    pub read_cache: Option<String>,
    /// 读缓存放在点名的存储位置上：写名字，可重复，几个里挑一个放一份
    /// （引用自动生成的副本要求）
    #[arg(long, value_name = "存储位置", conflicts_with = "read_cache")]
    pub read_cache_at: Vec<String>,
    /// 读缓存的有效期（秒，从最后一次读取起算）
    #[arg(long)]
    pub read_ttl: Option<u64>,
    /// 写入时同时写几份持久副本，其余由后台补齐：非负整数，或 all（全部）。
    /// 0 表示只写写缓存，要先配写缓存
    #[arg(long, value_parser = parse_concurrent_copies)]
    pub concurrent_copies: Option<Count>,
    /// 写缓存：副本要求的名字，或者 标签=值；空串表示不用写缓存
    #[arg(long, value_name = "副本要求或标签=值")]
    pub write_cache: Option<String>,
    /// 写缓存放在点名的存储位置上：写名字，可重复，几个里挑一个放一份
    /// （引用自动生成的副本要求）
    #[arg(long, value_name = "存储位置", conflicts_with = "write_cache")]
    pub write_cache_at: Vec<String>,
    /// 写缓存的有效期（秒）
    #[arg(long)]
    pub write_ttl: Option<u64>,
    /// 已经设置了的读缓存、写缓存的有效期一起改（秒）
    #[arg(long)]
    pub cache_ttl: Option<u64>,
    /// 去掉这一部分，改由后面的绑定、默认策略或内置默认给出：
    /// durable、min-copies、read 或 write，可重复
    #[arg(long, value_name = "部分", value_parser = parse_part)]
    pub unset: Vec<Part>,
}

impl PartArgs {
    fn is_empty(&self) -> bool {
        self.durable.is_none()
            && self.copies.is_none()
            && self.min_copies.is_none()
            && self.count_by.is_none()
            && self.read_cache.is_none()
            && self.read_cache_at.is_empty()
            && self.read_ttl.is_none()
            && self.concurrent_copies.is_none()
            && self.write_cache.is_none()
            && self.write_cache_at.is_empty()
            && self.write_ttl.is_none()
            && self.cache_ttl.is_none()
            && self.unset.is_empty()
    }
}

fn parse_concurrent_copies(s: &str) -> Result<Count, String> {
    policy_store::parse_concurrent_copies(s).ok_or_else(|| "要写成非负整数或 all".to_string())
}

fn parse_part(s: &str) -> Result<Part, String> {
    match s {
        "durable" => Ok(Part::DurableRequirement),
        "min-copies" => Ok(Part::MinCopies),
        "read" => Ok(Part::Read),
        "write" => Ok(Part::Write),
        _ => Err("部分要写成 durable、min-copies、read 或 write".to_string()),
    }
}

#[derive(Subcommand)]
pub enum PolicyCommand {
    /// 查看默认策略和备用存储位置
    ///
    /// 默认策略是没有绑定给出某一部分时，这一部分用的值；没设置的部分写明用的是内置默认。
    Show,
    /// 修改默认策略和备用存储位置
    ///
    /// 只改给出的部分。先给出预览：影响多少文件，要复制多少数据。
    Set {
        #[command(flatten)]
        parts: Box<PartArgs>,
        /// 备用存储位置：凑不够保底份数时临时放副本的存储位置，写成 标签=值；空串表示不用（默认）
        ///
        /// 持久副本要求和写缓存凑不够时（存储位置离线、写满，或按配置就不够）用它，持久副本补齐之后那里
        /// 的副本会淘汰；不用的话，凑不够时写入失败。几个条件用逗号分隔，全部符合才算。
        #[arg(long, value_name = "标签=值")]
        fallback: Option<String>,
        /// 备用存储位置直接点名：写名字，可重复。记的是存储位置本身，之后改名不受影响
        #[arg(long, value_name = "存储位置", conflicts_with = "fallback")]
        fallback_at: Vec<String>,
        /// 只预览，不保存
        #[arg(long)]
        dry_run: bool,
    },
    /// 起了名字的副本要求：几份、放在哪些存储位置
    ///
    /// 被持久副本要求、读缓存、写缓存引用。
    #[command(subcommand)]
    Requirement(RequirementCommand),
    /// 绑定：带着某些文件标签的文件用哪些策略部分
    ///
    /// 按顺序，各部分取第一条命中并给出了它的。
    #[command(subcommand)]
    Binding(BindingCommand),
}

#[derive(Subcommand)]
pub enum RequirementCommand {
    /// 列出副本要求，以及各自被哪里引用
    #[command(alias = "ls")]
    List,
    /// 新建副本要求
    Add {
        name: String,
        /// 条目，可重复，按顺序：份数[:存储位置条件[:分散键]]。份数是正整数或 all；
        /// 存储位置条件写成 键=值，几个用逗号连起来，全部符合才算，不写是任意存储位置；
        /// 例如 2、1:tier=ssd、2::disk、all:site=home:disk。条件里不能有冒号
        #[arg(long = "clause", value_name = "条目", required = true)]
        clauses: Vec<String>,
        /// 让第几个条目只放在点名的存储位置上：条目的序号（从 1 起）=存储位置的名字，可重复；
        /// 这个条目就不写存储位置条件。例如 --clause 2 --at 1=盘甲 --at 1=盘乙 --at 1=盘丙：
        /// 三个里挑两个各放一份。记的是存储位置本身，之后改名不受影响
        #[arg(long, value_name = "序号=存储位置")]
        at: Vec<String>,
        /// 只预览，不保存
        #[arg(long)]
        dry_run: bool,
    },
    /// 修改副本要求：改名，或者整体替换条目
    Set {
        name: String,
        #[arg(long, value_name = "新名字")]
        rename: Option<String>,
        /// 条目，写法同 add；给出任何一条时整体替换
        #[arg(long = "clause", value_name = "条目")]
        clauses: Vec<String>,
        /// 让第几个 --clause 只放在点名的存储位置上，写法同 add
        #[arg(long, value_name = "序号=存储位置", requires = "clauses")]
        at: Vec<String>,
        /// 只预览，不保存
        #[arg(long)]
        dry_run: bool,
    },
    /// 去掉副本要求（还被引用时不能去掉）
    #[command(alias = "rm")]
    Remove {
        name: String,
        /// 只预览，不保存
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
pub enum BindingCommand {
    /// 按顺序列出绑定：条件、命中多少文件、给出的部分
    #[command(alias = "ls")]
    List,
    /// 加一条绑定，排在最后
    Add {
        /// 文件标签条件：键=值，几个用逗号连起来，文件的标签全部符合才命中
        condition: String,
        #[command(flatten)]
        parts: Box<PartArgs>,
        /// 只预览，不保存
        #[arg(long)]
        dry_run: bool,
    },
    /// 修改第几条绑定（从 1 起，见 list）
    Set {
        number: usize,
        /// 新的文件标签条件
        #[arg(long)]
        condition: Option<String>,
        #[command(flatten)]
        parts: Box<PartArgs>,
        /// 只预览，不保存
        #[arg(long)]
        dry_run: bool,
    },
    /// 把第几条绑定挪到第几位
    Move {
        number: usize,
        to: usize,
        /// 只预览，不保存
        #[arg(long)]
        dry_run: bool,
    },
    /// 去掉第几条绑定
    #[command(alias = "rm")]
    Remove {
        number: usize,
        /// 只预览，不保存
        #[arg(long)]
        dry_run: bool,
    },
}

fn err(e: impl ToString) -> Failure {
    e.to_string()
}

/// `text` 写在要条件（`标签=值`）的地方，没有读懂，出错的说法是 `error`。里面有现有的存储位置的名字时
/// 改成提示用哪个参数点名（`how` 给出名字时的写法），别的照原来的说。
fn or_name_hint(meta: &Meta, text: &str, error: Failure, how: impl Fn(&str) -> String) -> Failure {
    let list = locations::list(meta).unwrap_or_default();
    let is_name = |t: &&str| list.iter().any(|r| r.name == *t);
    let name = std::iter::once(text)
        .chain(text.split([',', '，', '、']))
        .map(str::trim)
        .find(is_name);
    match name {
        Some(n) => format!(
            "{n} 是存储位置的名字，这里要写存储位置条件（标签=值）；点名存储位置用 {}",
            how(n)
        ),
        None => error,
    }
}

/// 引用一个副本要求：先按名字找；找不到又写成 `标签=值` 的，用自动生成的“1 份，放在 标签=值”。
/// `at` 是点名存储位置的参数。
fn cache_requirement(
    meta: &Meta,
    config: &mut PolicyConfig,
    text: &str,
    at: &str,
) -> Result<RequirementId, Failure> {
    if let Some(r) = config.requirement_named(text) {
        return Ok(r.id);
    }
    if text.contains('=') {
        let sel = policy_store::parse_selector(text).map_err(err)?;
        return Ok(config.auto_requirement(&[ReplicaRequirementClause::n_of(1, sel)]));
    }
    let error = format!("没有名为 {text} 的副本要求（缓存也可以写成 标签=值）");
    Err(or_name_hint(meta, text, error, |n| format!("{at} {n}")))
}

/// 点名的存储位置：执行命令这时的名字换成 id，没有这个名字就拒绝。
pub(crate) fn named_selector(
    meta: &Meta,
    names: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<Selector, Failure> {
    let list = locations::list(meta).map_err(err)?;
    let ids = names
        .into_iter()
        .map(|n| {
            let n = n.as_ref();
            list.iter()
                .find(|r| r.name == n)
                .map(|r| r.id)
                .ok_or_else(|| {
                    let have: Vec<&str> = list.iter().map(|r| r.name.as_str()).collect();
                    format!("没有名为 {n} 的存储位置（现有：{}）", have.join("、"))
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Selector::named(ids))
}

/// 把修改叠到 `parts` 上；用到的自动生成的副本要求加进 `config`。
fn edit_parts(
    meta: &Meta,
    config: &mut PolicyConfig,
    parts: &mut PolicyParts,
    a: &PartArgs,
) -> Result<(), Failure> {
    for p in &a.unset {
        match p {
            Part::DurableRequirement => parts.durable_requirement = None,
            Part::MinCopies => parts.min_copies = None,
            Part::Read => parts.read = None,
            Part::Write => parts.write = None,
        }
    }
    if let Some(name) = &a.durable {
        let r = config
            .requirement_named(name)
            .ok_or_else(|| format!("没有名为 {name} 的副本要求"))?;
        parts.durable_requirement = Some(r.id);
    }
    if let Some(n) = a.copies {
        if n == 0 {
            return Err("份数必须大于零".to_string());
        }
        let mut clause = ReplicaRequirementClause::n_of(n, Selector::any());
        clause.spread_by = a.spread_by.clone().filter(|s| !s.is_empty());
        parts.durable_requirement = Some(config.auto_requirement(&[clause]));
    }
    if a.min_copies.is_some() || a.count_by.is_some() {
        let m = parts.min_copies.get_or_insert(MinCopies::of(1));
        if let Some(n) = a.min_copies {
            m.copies = n;
        }
        if let Some(k) = &a.count_by {
            m.count_by = Some(k.clone()).filter(|k| !k.is_empty());
        }
    }
    let mut cache_at = |names: &[String]| -> Result<RequirementId, Failure> {
        let sel = named_selector(meta, names)?;
        Ok(config.auto_requirement(&[ReplicaRequirementClause::n_of(1, sel)]))
    };
    let read_at = (!a.read_cache_at.is_empty())
        .then(|| cache_at(&a.read_cache_at))
        .transpose()?;
    let write_at = (!a.write_cache_at.is_empty())
        .then(|| cache_at(&a.write_cache_at))
        .transpose()?;
    if a.read_cache.is_some() || read_at.is_some() || a.read_ttl.is_some() {
        let mut r = parts.read.clone().unwrap_or(ReadPart {
            cache: None,
            ttl: DEFAULT_CACHE_TTL,
        });
        if let Some(text) = &a.read_cache {
            r.cache = match text.as_str() {
                "" => None,
                t => Some(cache_requirement(meta, config, t, "--read-cache-at")?),
            };
        }
        if read_at.is_some() {
            r.cache = read_at;
        }
        if let Some(t) = a.read_ttl {
            r.ttl = t;
        }
        parts.read = Some(r);
    }
    if a.concurrent_copies.is_some()
        || a.write_cache.is_some()
        || write_at.is_some()
        || a.write_ttl.is_some()
    {
        let mut w = parts.write.clone().unwrap_or(WritePart {
            concurrent_copies: Count::All,
            cache: None,
            ttl: DEFAULT_CACHE_TTL,
        });
        if let Some(c) = a.concurrent_copies {
            w.concurrent_copies = c;
        }
        if let Some(text) = &a.write_cache {
            w.cache = match text.as_str() {
                "" => None,
                t => Some(cache_requirement(meta, config, t, "--write-cache-at")?),
            };
        }
        if write_at.is_some() {
            w.cache = write_at;
        }
        if let Some(t) = a.write_ttl {
            w.ttl = t;
        }
        parts.write = Some(w);
    }
    if let Some(t) = a.cache_ttl {
        if let Some(r) = &mut parts.read {
            r.ttl = t;
        }
        if let Some(w) = &mut parts.write {
            w.ttl = t;
        }
    }
    Ok(())
}

/// 默认策略，没设置的部分写出内置默认。
fn print_default_policy(config: &PolicyConfig, fallback: Option<&Selector>, names: &LocationNames) {
    println!("默认策略：");
    for part in Part::ALL {
        match policy_store::part_text(config, &config.default_policy, part, names) {
            Some(t) => println!("  {}：{t}", part.label()),
            None => println!(
                "  {}：{}（内置默认）",
                part.label(),
                policy_store::builtin_part_text(part)
            ),
        }
    }
    println!(
        "  备用存储位置：{}",
        fallback.map_or("不用".into(), |s| s.text(names))
    );
}

fn print_binding(
    config: &PolicyConfig,
    i: usize,
    b: &Binding,
    hits: Option<usize>,
    names: &LocationNames,
) {
    let hits = hits.map_or(String::new(), |n| format!("，命中 {n} 个文件"));
    println!(
        "第 {} 条：{}{hits}",
        i + 1,
        policy_store::condition_text(&b.condition)
    );
    for part in Part::ALL {
        if let Some(t) = policy_store::part_text(config, &b.parts, part, names) {
            println!("  {}：{t}", part.label());
        }
    }
}

/// 只看配置的存储位置（命令行不接入存储位置）：按配置算，空间未知。
fn configured_locations(meta: &Meta) -> Result<Vec<LocationInfo>, Failure> {
    let nothing = locations::Attached {
        stores: Vec::new(),
        managed: Vec::new(),
        problems: Vec::new(),
    };
    locations::view(meta, &nothing).map_err(err)
}

/// 预览从 `before` 改成 `after`，不合理时报错；`dry_run` 时到此为止，否则保存。
fn preview_and_commit(
    meta: &Meta,
    version: &str,
    before: &PolicyConfig,
    after: &PolicyConfig,
    dry_run: bool,
) -> Result<Option<PolicyConfig>, Failure> {
    preview_and_commit_with(meta, version, before, after, None, dry_run)
}

/// 同 [`preview_and_commit`]，`new_fallback` 给了就同时改备用存储位置（`Some(None)` 表示不用）：
/// 预览里的提示按新的算，和设置一起保存。
fn preview_and_commit_with(
    meta: &Meta,
    version: &str,
    before: &PolicyConfig,
    after: &PolicyConfig,
    new_fallback: Option<Option<&Selector>>,
    dry_run: bool,
) -> Result<Option<PolicyConfig>, Failure> {
    after.check().map_err(err)?;
    let view = configured_locations(meta)?;
    let fallback = match new_fallback {
        Some(v) => v.cloned(),
        None => policy_store::fallback(meta).map_err(err)?,
    };
    let p = policy_preview::preview(
        meta,
        &by_configuration(&view),
        fallback.as_ref(),
        before,
        after,
    )
    .map_err(err)?;
    let unknown = p.short.iter().any(|s| s.room.is_none());
    let shown = policy_preview::Preview {
        short: p.short.into_iter().filter(|s| s.room.is_some()).collect(),
        ..p
    };
    println!(
        "{}：",
        if dry_run {
            "预览（没有保存）"
        } else {
            "这次改动会引起"
        }
    );
    for line in shown.lines() {
        println!("  {line}");
    }
    if unknown && shown.copy_bytes > 0 {
        println!("  目标空间够不够：命令行不接入存储位置，看不出来（网页界面的预览会算）");
    }
    if shown.reclaim_bytes > 0 || shown.fewer.is_some() {
        println!(
            "  上面按存储位置都接入、在线算；分到的副本里有读不到的时，多余的副本先留着，等它上线再移除"
        );
    }
    // 预览把存储位置都当作能写；用户设成只读、下线的看得出来，点名了要说。在不在线看不出来。
    let known: Vec<LocationInfo> = view
        .into_iter()
        .map(|mut l| {
            l.observed = ObservedState::Online;
            l
        })
        .collect();
    let mut notes = shown.conflicts.clone();
    for n in policy_preview::unwritable_named(before, after, &known) {
        if !notes.contains(&n) {
            notes.push(n);
        }
    }
    for c in &notes {
        println!("提示：{c}");
    }
    if dry_run {
        return Ok(None);
    }
    let saved = policy_store::commit(meta, version, after, new_fallback).map_err(err)?;
    println!("已保存；serve 或 mount 在运行时会尽快按新的设置调和，没有时下次启动后调和。");
    Ok(Some(saved))
}

pub(crate) fn policy(meta: &Arc<Meta>, cmd: PolicyCommand) -> Result<(), Failure> {
    match cmd {
        PolicyCommand::Show => {
            let (_, config) = policy_store::snapshot(meta).map_err(err)?;
            show_default_policy(meta, &config)
        }
        PolicyCommand::Set {
            parts,
            fallback,
            fallback_at,
            dry_run,
        } => set_default_policy(meta, *parts, fallback, fallback_at, dry_run),
        PolicyCommand::Requirement(cmd) => requirement(meta, cmd),
        PolicyCommand::Binding(cmd) => binding(meta, cmd),
    }
}

/// 默认策略和备用存储位置。
fn show_default_policy(meta: &Meta, config: &PolicyConfig) -> Result<(), Failure> {
    let names = locations::names(meta).map_err(err)?;
    let fallback = policy_store::fallback(meta).map_err(err)?;
    print_default_policy(config, fallback.as_ref(), &names);
    Ok(())
}

fn set_default_policy(
    meta: &Arc<Meta>,
    parts: PartArgs,
    fallback: Option<String>,
    fallback_at: Vec<String>,
    dry_run: bool,
) -> Result<(), Failure> {
    if parts.is_empty() && fallback.is_none() && fallback_at.is_empty() {
        return Err("没有给出要改的部分，见 policy set --help；现在的值看 policy show".into());
    }
    let (version, before) = policy_store::snapshot(meta).map_err(err)?;
    let current = policy_store::fallback(meta).map_err(err)?;
    let mut after = before.clone();
    let mut default_policy = after.default_policy.clone();
    edit_parts(meta, &mut after, &mut default_policy, &parts)?;
    after.default_policy = default_policy;
    let fallback = if fallback_at.is_empty() {
        fallback
            .map(|v| match v.trim() {
                "" => Ok(None),
                v => policy_store::parse_selector(v)
                    .map(Some)
                    .map_err(|e| or_name_hint(meta, v, err(e), |n| format!("--fallback-at {n}"))),
            })
            .transpose()?
    } else {
        Some(Some(named_selector(meta, &fallback_at)?))
    }
    .filter(|v| *v != current);
    if after == before && fallback.is_none() {
        println!("没有变化");
    } else if preview_and_commit_with(
        meta,
        &version,
        &before,
        &after,
        fallback.as_ref().map(Option::as_ref),
        dry_run,
    )?
    .is_none()
    {
        return Ok(());
    }
    let (_, now) = policy_store::snapshot(meta).map_err(err)?;
    show_default_policy(meta, &now)
}

/// 第 `number` 个 `--clause`。
fn parse_clause(
    meta: &Meta,
    number: usize,
    text: &str,
) -> Result<ReplicaRequirementClause, Failure> {
    let mut it = text.splitn(3, ':');
    let count = it.next().unwrap_or_default().trim();
    let count = match count {
        "all" => Count::All,
        n => Count::N(
            n.parse()
                .map_err(|_| format!("条目的份数要是正整数或 all：{text}"))?,
        ),
    };
    let conditions = it.next().unwrap_or_default().trim();
    let selector = policy_store::parse_clause_selector(conditions).map_err(|e| {
        or_name_hint(meta, conditions, err(e), |n| {
            format!("--at {number}={n}，这个 --clause 里不写条件")
        })
    })?;
    let spread_by = it
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(ReplicaRequirementClause {
        count,
        selector,
        spread_by,
    })
}

/// 一组条目：`--clause` 的写法，加上 `--at 序号=存储位置` 点名的。
fn parse_clauses(
    meta: &Meta,
    clauses: &[String],
    at: &[String],
) -> Result<Vec<ReplicaRequirementClause>, Failure> {
    let mut out = clauses
        .iter()
        .enumerate()
        .map(|(i, c)| parse_clause(meta, i + 1, c))
        .collect::<Result<Vec<_>, _>>()?;
    let mut named: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
    for a in at {
        let (number, name) = a
            .split_once('=')
            .and_then(|(n, name)| Some((n.trim().parse::<usize>().ok()?, name)))
            .ok_or_else(|| format!("--at 要写成 条目的序号=存储位置的名字：{a}"))?;
        if number == 0 || number > out.len() {
            return Err(format!(
                "--at 说的第 {number} 个条目不存在：一共给了 {} 个 --clause",
                out.len()
            ));
        }
        named.entry(number).or_default().push(name);
    }
    for (number, names) in named {
        let clause = &mut out[number - 1];
        if !clause.selector.is_any() {
            return Err(format!(
                "第 {number} 个条目既写了存储位置条件又点了名，只能用一种"
            ));
        }
        clause.selector = named_selector(meta, names)?;
    }
    Ok(out)
}

fn requirement_id(config: &PolicyConfig, name: &str) -> Result<RequirementId, Failure> {
    Ok(config
        .requirement_named(name)
        .ok_or_else(|| format!("没有名为 {name} 的副本要求"))?
        .id)
}

fn requirement(meta: &Arc<Meta>, cmd: RequirementCommand) -> Result<(), Failure> {
    let names = locations::names(meta).map_err(err)?;
    let (version, before) = policy_store::snapshot(meta).map_err(err)?;
    let (change, dry_run) = match cmd {
        RequirementCommand::List => {
            if before.requirements.is_empty() {
                println!("还没有副本要求");
            }
            for r in &before.requirements {
                println!(
                    "{}：{}",
                    r.name,
                    policy_store::clauses_text(&r.clauses, &names)
                );
                let users = before.used_by(r.id);
                if users.is_empty() {
                    println!("  没有被引用");
                } else {
                    println!("  被引用：{}", users.join("、"));
                }
            }
            return Ok(());
        }
        RequirementCommand::Add {
            name,
            clauses,
            at,
            dry_run,
        } => (
            ConfigChange::CreateRequirement {
                name,
                clauses: parse_clauses(meta, &clauses, &at)?,
            },
            dry_run,
        ),
        RequirementCommand::Set {
            name,
            rename,
            clauses,
            at,
            dry_run,
        } => {
            let id = requirement_id(&before, &name)?;
            let old = before.requirement(id).expect("刚找到");
            let clauses = if clauses.is_empty() {
                old.clauses.clone()
            } else {
                parse_clauses(meta, &clauses, &at)?
            };
            (
                ConfigChange::UpdateRequirement {
                    id,
                    name: rename.unwrap_or(name),
                    clauses,
                },
                dry_run,
            )
        }
        RequirementCommand::Remove { name, dry_run } => (
            ConfigChange::DeleteRequirement(requirement_id(&before, &name)?),
            dry_run,
        ),
    };
    let after = before.apply(&change).map_err(err)?;
    preview_and_commit(meta, &version, &before, &after, dry_run)?;
    Ok(())
}

fn binding_at(config: &PolicyConfig, number: usize) -> Result<&Binding, Failure> {
    number
        .checked_sub(1)
        .and_then(|i| config.bindings.get(i))
        .ok_or_else(|| {
            format!(
                "没有第 {number} 条绑定（现在有 {} 条）",
                config.bindings.len()
            )
        })
}

fn binding(meta: &Arc<Meta>, cmd: BindingCommand) -> Result<(), Failure> {
    let names = locations::names(meta).map_err(err)?;
    let (version, before) = policy_store::snapshot(meta).map_err(err)?;
    let (after, dry_run) = match cmd {
        BindingCommand::List => {
            if before.bindings.is_empty() {
                println!("还没有绑定：所有文件都用默认策略");
            }
            let (hits, unmatched) = policy_preview::binding_hits(meta, &before).map_err(err)?;
            for (i, b) in before.bindings.iter().enumerate() {
                print_binding(&before, i, b, hits.get(i).copied(), &names);
            }
            println!("一条都没命中、全部用默认策略的文件：{unmatched} 个");
            return Ok(());
        }
        BindingCommand::Add {
            condition,
            parts,
            dry_run,
        } => {
            let mut config = before.clone();
            let mut p = PolicyParts::default();
            edit_parts(meta, &mut config, &mut p, &parts)?;
            let condition = policy_store::parse_condition(&condition).map_err(err)?;
            let after = config
                .apply(&ConfigChange::AddBinding {
                    condition,
                    parts: p,
                })
                .map_err(err)?;
            (after, dry_run)
        }
        BindingCommand::Set {
            number,
            condition,
            parts,
            dry_run,
        } => {
            let b = binding_at(&before, number)?.clone();
            let mut config = before.clone();
            let mut p = b.parts.clone();
            edit_parts(meta, &mut config, &mut p, &parts)?;
            let condition = match condition {
                Some(c) => policy_store::parse_condition(&c).map_err(err)?,
                None => b.condition.clone(),
            };
            let after = config
                .apply(&ConfigChange::UpdateBinding {
                    id: b.id,
                    condition,
                    parts: p,
                })
                .map_err(err)?;
            (after, dry_run)
        }
        BindingCommand::Move {
            number,
            to,
            dry_run,
        } => {
            let id = binding_at(&before, number)?.id;
            binding_at(&before, to)?;
            let mut order: Vec<_> = before.bindings.iter().map(|b| b.id).collect();
            order.remove(number - 1);
            order.insert(to - 1, id);
            let after = before
                .apply(&ConfigChange::ReorderBindings(order))
                .map_err(err)?;
            (after, dry_run)
        }
        BindingCommand::Remove { number, dry_run } => {
            let id = binding_at(&before, number)?.id;
            let after = before
                .apply(&ConfigChange::DeleteBinding(id))
                .map_err(err)?;
            (after, dry_run)
        }
    };
    if let Some(saved) = preview_and_commit(meta, &version, &before, &after, dry_run)? {
        for (i, b) in saved.bindings.iter().enumerate() {
            print_binding(&saved, i, b, None, &names);
        }
    }
    Ok(())
}
