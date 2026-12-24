//! 放置策略的设置，存在元数据库里，属于文件系统自己：起了名字的副本要求、绑定（文件标签条件
//! 加上策略的几个部分）、文件系统级设置（没有绑定给出某一部分时用的值），以及文件系统级的
//! 备用存储位置（不属于策略，和它们一起设置）。
//!
//! 求一个文件的策略时整套设置放在内存里（[`PolicyConfig`]），五部分各自按顺序取第一条命中并
//! 给出了这一部分的绑定，没有就用文件系统级设置，再没有用内置默认。存储形态还没有实现，
//! 绑定和文件系统级设置只有其余四部分。
//!
//! 任何改动都在同一个事务里把 `param` 里的 `policy_version` 加一（内存里的一套据此重读），并
//! 记下需要一次全量调和（[`crate::data::request_full_reconcile`]）。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};

use crate::data::DataError;
use crate::meta::{Meta, param, set_param};
use crate::placement::{
    CacheRequirement, Count, DesiredState, FallbackProvider, LocationInfo, LocationNames,
    MinCopies, Policy, ReplicaRequirementClause, Selector, Tags, WritePolicy, by_configuration,
    fallback_targets, plan, split_conditions, unescape, write_targets,
};
use crate::storage::LocationId;

/// 存在元数据库里的备用存储位置设置。
pub struct StoredFallback(pub Arc<Meta>);

/// 缓存有效期的内置默认（秒）：选了缓存而没有给有效期时用它。
pub const DEFAULT_CACHE_TTL: u64 = 7 * 24 * 3600;

/// `param` 里设置的版本号：任何改动都加一。
const VERSION_KEY: &str = "policy_version";
/// `param` 里备用存储位置的键。
const FALLBACK_KEY: &str = "fallback_locations";

pub type RequirementId = i64;
pub type BindingId = i64;

/// 起了名字的副本要求：一组条目，被预期位置、读缓存、写缓存引用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedRequirement {
    pub id: RequirementId,
    pub name: String,
    pub clauses: Vec<ReplicaRequirementClause>,
}

/// 读策略这一部分：读缓存引用的副本要求（`None` 是不建缓存）和它的有效期（秒）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadPart {
    pub cache: Option<RequirementId>,
    pub ttl: u64,
}

/// 写策略这一部分：同时写几份持久副本，写缓存引用的副本要求（`None` 是不用）和它的有效期。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WritePart {
    pub concurrent_copies: Count,
    pub cache: Option<RequirementId>,
    pub ttl: u64,
}

/// 策略的几个部分；`None` 表示没有给出，由后面的绑定、文件系统级设置或内置默认决定。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyParts {
    pub durable_requirement: Option<RequirementId>,
    pub min_copies: Option<MinCopies>,
    pub read: Option<ReadPart>,
    pub write: Option<WritePart>,
}

/// 策略的一个部分。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    DurableRequirement,
    MinCopies,
    Read,
    Write,
}

impl Part {
    pub const ALL: [Part; 4] = [
        Part::DurableRequirement,
        Part::MinCopies,
        Part::Read,
        Part::Write,
    ];

    /// 界面和命令行上的叫法。
    pub fn label(self) -> &'static str {
        match self {
            Part::DurableRequirement => "预期位置",
            Part::MinCopies => "保底份数",
            Part::Read => "读策略",
            Part::Write => "写策略",
        }
    }

    /// 接口和命令行里的代码名。
    pub fn code(self) -> &'static str {
        match self {
            Part::DurableRequirement => "durable_requirement",
            Part::MinCopies => "min_copies",
            Part::Read => "read",
            Part::Write => "write",
        }
    }

    pub fn parse(s: &str) -> Option<Part> {
        Part::ALL.into_iter().find(|p| p.code() == s)
    }
}

impl PolicyParts {
    pub fn has(&self, part: Part) -> bool {
        match part {
            Part::DurableRequirement => self.durable_requirement.is_some(),
            Part::MinCopies => self.min_copies.is_some(),
            Part::Read => self.read.is_some(),
            Part::Write => self.write.is_some(),
        }
    }

    pub fn is_empty(&self) -> bool {
        Part::ALL.iter().all(|p| !self.has(*p))
    }

    /// 引用的副本要求，按部分。
    fn references(&self) -> impl Iterator<Item = (Part, RequirementId)> + '_ {
        let read = self.read.as_ref().and_then(|r| r.cache);
        let write = self.write.as_ref().and_then(|w| w.cache);
        [
            (Part::DurableRequirement, self.durable_requirement),
            (Part::Read, read),
            (Part::Write, write),
        ]
        .into_iter()
        .filter_map(|(p, id)| id.map(|id| (p, id)))
    }
}

/// 绑定：文件标签条件（一个或多个 `键=值`，文件的标签全部符合才命中），加上策略的几个部分。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    /// 新建、还没有保存的绑定是 0。
    pub id: BindingId,
    pub condition: Vec<(String, String)>,
    pub parts: PolicyParts,
}

impl Binding {
    pub fn matches(&self, tags: &Tags) -> bool {
        self.condition.iter().all(|(k, v)| tags.get(k) == Some(v))
    }
}

/// 一个部分的值来自哪里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartOrigin {
    /// 按顺序的第几条绑定（从 0 起）和它的 id。
    Binding(usize, BindingId),
    DefaultPolicy,
    Builtin,
}

/// 整套设置。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyConfig {
    pub requirements: Vec<NamedRequirement>,
    /// 按先后顺序。
    pub bindings: Vec<Binding>,
    pub default_policy: PolicyParts,
}

/// 求出的策略，和每部分来自哪里（按 [`Part::ALL`] 的顺序）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub policy: Policy,
    pub origins: [PartOrigin; 4],
}

/// 对设置的一次改动。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigChange {
    CreateRequirement {
        name: String,
        clauses: Vec<ReplicaRequirementClause>,
    },
    UpdateRequirement {
        id: RequirementId,
        name: String,
        clauses: Vec<ReplicaRequirementClause>,
    },
    /// 还被引用时拒绝。
    DeleteRequirement(RequirementId),
    SetDefaultPolicy(PolicyParts),
    /// 加在最后。
    AddBinding {
        condition: Vec<(String, String)>,
        parts: PolicyParts,
    },
    UpdateBinding {
        id: BindingId,
        condition: Vec<(String, String)>,
        parts: PolicyParts,
    },
    DeleteBinding(BindingId),
    /// 新的先后顺序：现有全部绑定的 id 排一遍。
    ReorderBindings(Vec<BindingId>),
}

fn invalid(text: impl Into<String>) -> DataError {
    DataError::Invalid(text.into())
}

/// 标签的键：不能为空，不含等号、逗号和控制字符，首尾没有空白，至多 200 字节。
pub fn check_tag_key(key: &str) -> Result<(), DataError> {
    if key.is_empty() {
        return Err(invalid("标签的键不能为空"));
    }
    if key.len() > MAX_TAG_KEY {
        return Err(invalid(format!("标签的键至多 {MAX_TAG_KEY} 字节")));
    }
    check_tag_text(key, "键")
}

/// 标签的值：可以为空，不含等号、逗号和控制字符，首尾没有空白，至多 1024 字节。
pub fn check_tag_value(value: &str) -> Result<(), DataError> {
    if value.len() > MAX_TAG_VALUE {
        return Err(invalid(format!("标签的值至多 {MAX_TAG_VALUE} 字节")));
    }
    check_tag_text(value, "值")
}

/// 标签的键最长多少字节：经挂载用扩展属性读写时，名字要加上前缀，Linux 上属性名至多 255 字节。
pub const MAX_TAG_KEY: usize = 200;
/// 标签的值最长多少字节。
pub const MAX_TAG_VALUE: usize = 1024;

fn check_tag_text(s: &str, what: &str) -> Result<(), DataError> {
    if s.contains(['=', ',']) {
        return Err(invalid(format!("标签的{what}里不能有等号和逗号：{s}")));
    }
    if s.chars().any(char::is_control) {
        return Err(invalid(format!("标签的{what}里不能有换行等控制字符")));
    }
    if s.trim() != s {
        return Err(invalid(format!("标签的{what}首尾不能有空白：“{s}”")));
    }
    Ok(())
}

/// 文件标签条件的写法：`键=值`，几个用逗号分隔，全部符合才算；至少一个，同一个键只能写一次。
/// 条件前后的空白去掉。
pub fn parse_condition(s: &str) -> Result<Vec<(String, String)>, DataError> {
    let mut out: Vec<(String, String)> = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            return Err(invalid(
                "文件标签条件要写成 键=值，几个条件用逗号分隔，例如 类型=照片,重要度=高",
            ));
        };
        let (k, v) = (k.trim(), v.trim());
        check_tag_key(k)?;
        check_tag_value(v)?;
        if out.iter().any(|(x, _)| x == k) {
            return Err(invalid(format!("文件标签条件里键 {k} 写了两次")));
        }
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

/// 条件写成 `键=值,键=值`。
pub fn condition_text(condition: &[(String, String)]) -> String {
    condition
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// 备用存储位置的写法：`键=值`，几个条件用逗号分隔，全部符合才算；至少一个条件。
/// 条件前后的空白去掉；键不能为空。键和值里的逗号和反斜杠写成 `\,`、`\\`（存储位置标签里
/// 可以有逗号），和 [`Selector::conditions_text`] 写出来的一样。点名存储位置不写在这里：用户从列表里
/// 选，或者用单独的参数。
pub fn parse_selector(s: &str) -> Result<Selector, DataError> {
    let mut out = Vec::new();
    for part in split_conditions(s) {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            return Err(invalid(
                "备用存储位置要写成 键=值，几个条件用逗号分隔，例如 media=hdd,place=home",
            ));
        };
        let (k, v) = (k.trim(), v.trim());
        if k.is_empty() {
            return Err(invalid("备用存储位置的条件里，等号前的键不能为空"));
        }
        out.push((unescape(k), unescape(v)));
    }
    Ok(Selector::Tags(out))
}

/// 读回存下的选择器（[`Selector::to_stored`] 写出来的）。
fn stored_selector(s: &str) -> Result<Selector, DataError> {
    match Selector::parse_named(s) {
        Some(named) => named.ok_or_else(|| invalid("点名的存储位置写法不对")),
        None => parse_clause_selector(s),
    }
}

/// 选择器能不能存：条件的键不能为空，点名至少要有一个存储位置。`what` 是它用在哪里。
fn check_selector(selector: &Selector, what: &str) -> Result<(), DataError> {
    match selector {
        Selector::Tags(c) if c.iter().any(|(k, _)| k.is_empty()) => Err(invalid(format!(
            "{what}的存储位置条件里，等号前的键不能为空"
        ))),
        Selector::Named(ids) if ids.is_empty() => {
            Err(invalid(format!("{what}点名存储位置时至少要选一个")))
        }
        _ => Ok(()),
    }
}

/// 备用存储位置的设置能不能存：没有“所有存储位置”的写法。
fn check_fallback(selector: &Selector) -> Result<(), DataError> {
    if selector.is_any() {
        return Err(invalid("备用存储位置至少要有一个条件，或者点名存储位置"));
    }
    check_selector(selector, "备用存储位置")
}

/// 条目的选择器的写法：和备用存储位置一样，但可以为空，表示任意存储位置。
pub fn parse_clause_selector(s: &str) -> Result<Selector, DataError> {
    if s.trim().is_empty() {
        return Ok(Selector::any());
    }
    parse_selector(s).map_err(|_| {
        invalid(format!(
            "条目的存储位置条件要写成 键=值，几个条件用逗号分隔；留空表示任意存储位置：{s}"
        ))
    })
}

/// 同时写几份持久副本的写法：非负整数，或 `all`（预期位置规划出的全部）。
pub fn parse_concurrent_copies(s: &str) -> Option<Count> {
    match s {
        "all" => Some(Count::All),
        _ => s.parse().ok().map(Count::N),
    }
}

/// 给人看的份数：“2 份”，或“全部”。
pub fn show_concurrent_copies(c: Count) -> String {
    match c {
        Count::All => "全部".into(),
        Count::N(n) => format!("{n} 份"),
    }
}

/// 一个条目写成一句话：“2 份，放在任意存储位置，disk 相同的至多一份”。和界面的写法一致。
/// 点名的写存储位置现在的名字。
pub fn clause_text(c: &ReplicaRequirementClause, names: &LocationNames) -> String {
    clause_text_at(c, &c.selector.text(names))
}

fn clause_text_at(c: &ReplicaRequirementClause, place: &str) -> String {
    let count = match c.count {
        Count::All => "每个各一份".to_string(),
        Count::N(n) => format!("{n} 份"),
    };
    let place = if c.selector.is_any() {
        "放在任意存储位置".to_string()
    } else {
        format!("放在 {place}")
    };
    match &c.spread_by {
        Some(k) => format!("{count}，{place}，{k} 相同的至多一份"),
        None => format!("{count}，{place}"),
    }
}

/// 几个条目写在一起，用分号隔开。
pub fn clauses_text(clauses: &[ReplicaRequirementClause], names: &LocationNames) -> String {
    clauses
        .iter()
        .map(|c| clause_text(c, names))
        .collect::<Vec<_>>()
        .join("；")
}

/// 自动生成的副本要求的名字：条目写成的一句话。点名的只说几个，不写存储位置的名字：名字存下来
/// 之后不会变，而存储位置可以改名，写进去的旧名字会指错存储位置。
fn auto_name(clauses: &[ReplicaRequirementClause]) -> String {
    clauses
        .iter()
        .map(|c| match &c.selector {
            Selector::Tags(_) => clause_text(c, &LocationNames::default()),
            Selector::Named(ids) => clause_text_at(c, &format!("点名的 {} 个存储位置", ids.len())),
        })
        .collect::<Vec<_>>()
        .join("；")
}

/// 内置默认的各部分写成一句话，写法同 [`part_text`]。
pub fn builtin_part_text(part: Part) -> &'static str {
    match part {
        Part::DurableRequirement => "1 份，放在任意存储位置",
        Part::MinCopies => "1 份，按存储位置计",
        Part::Read => "读缓存 不用",
        Part::Write => "同时写持久副本 全部；写缓存 不用",
    }
}

/// 名字是照条目自动生成的，或者只是另加了重名时的序号。
fn is_auto_name(r: &NamedRequirement) -> bool {
    r.name
        .strip_prefix(&auto_name(&r.clauses))
        .is_some_and(|rest| {
            rest.is_empty()
                || rest
                    .strip_prefix('（')
                    .and_then(|n| n.strip_suffix('）'))
                    .is_some_and(|n| n.parse::<u32>().is_ok())
        })
}

/// 策略的一个部分写成一句话（没有给出时 `None`）：引用的副本要求写名字和条目，名字是照条目
/// 自动生成的只写条目。
pub fn part_text(
    config: &PolicyConfig,
    parts: &PolicyParts,
    part: Part,
    names: &LocationNames,
) -> Option<String> {
    let req = |id: RequirementId| match config.requirement(id) {
        Some(r) if is_auto_name(r) => clauses_text(&r.clauses, names),
        Some(r) => format!("{}（{}）", r.name, clauses_text(&r.clauses, names)),
        None => format!("（不存在的副本要求 {id}）"),
    };
    let cache = |id: Option<RequirementId>, ttl: u64| match id {
        Some(id) => format!("{}，有效期 {ttl} 秒", req(id)),
        None => "不用".into(),
    };
    match part {
        Part::DurableRequirement => parts.durable_requirement.map(req),
        Part::MinCopies => parts.min_copies.as_ref().map(min_copies_text),
        Part::Read => parts
            .read
            .as_ref()
            .map(|r| format!("读缓存 {}", cache(r.cache, r.ttl))),
        Part::Write => parts.write.as_ref().map(|w| {
            format!(
                "同时写持久副本 {}；写缓存 {}",
                show_concurrent_copies(w.concurrent_copies),
                cache(w.cache, w.ttl)
            )
        }),
    }
}

/// 保底份数写成一句话。
pub fn min_copies_text(m: &MinCopies) -> String {
    match &m.count_by {
        Some(k) => format!("{} 份，按 {k} 计", m.copies),
        None => format!("{} 份，按存储位置计", m.copies),
    }
}

fn check_requirement(
    name: &str,
    clauses: &[ReplicaRequirementClause],
    others: &[NamedRequirement],
) -> Result<(), DataError> {
    let name_ok = !name.trim().is_empty() && name.trim() == name;
    if !name_ok || name.chars().any(char::is_control) {
        return Err(invalid(
            "副本要求的名字不能为空，首尾不能有空白，不能有换行等控制字符",
        ));
    }
    if others.iter().any(|r| r.name == name) {
        return Err(invalid(format!("已经有名为 {name} 的副本要求")));
    }
    if clauses.is_empty() {
        return Err(invalid("副本要求至少要有一个条目"));
    }
    for c in clauses {
        if c.count == Count::N(0) {
            return Err(invalid("条目的份数至少 1 份，或者写 all"));
        }
        check_selector(&c.selector, "条目")?;
        if let Some(k) = &c.spread_by
            && (k.is_empty() || k.contains(['=', ',']))
        {
            return Err(invalid("分散键是存储位置标签的键，不带等号和取值"));
        }
    }
    Ok(())
}

impl PolicyConfig {
    pub fn requirement(&self, id: RequirementId) -> Option<&NamedRequirement> {
        self.requirements.iter().find(|r| r.id == id)
    }

    pub fn requirement_named(&self, name: &str) -> Option<&NamedRequirement> {
        self.requirements.iter().find(|r| r.name == name)
    }

    fn clauses_of(&self, id: RequirementId) -> Result<&[ReplicaRequirementClause], DataError> {
        self.requirement(id)
            .map(|r| r.clauses.as_slice())
            .ok_or_else(|| DataError::Meta(format!("引用了不存在的副本要求 {id}")))
    }

    /// 带着这些文件标签的文件的策略。没有标签的文件（和没有文件的 blob）五部分都来自文件系统级
    /// 设置或内置默认。
    pub fn resolve(&self, tags: &Tags) -> Result<Resolved, DataError> {
        let hits: Vec<(usize, &Binding)> = if tags.is_empty() {
            Vec::new()
        } else {
            self.bindings
                .iter()
                .enumerate()
                .filter(|(_, b)| b.matches(tags))
                .collect()
        };
        let pick = |part: Part| -> (PartOrigin, &PolicyParts) {
            for (i, b) in &hits {
                if b.parts.has(part) {
                    return (PartOrigin::Binding(*i, b.id), &b.parts);
                }
            }
            if self.default_policy.has(part) {
                (PartOrigin::DefaultPolicy, &self.default_policy)
            } else {
                (PartOrigin::Builtin, &self.default_policy)
            }
        };
        let mut policy = Policy::single_copy_anywhere();
        let mut origins = [PartOrigin::Builtin; 4];
        for (i, part) in Part::ALL.into_iter().enumerate() {
            let (origin, parts) = pick(part);
            origins[i] = origin;
            if origin == PartOrigin::Builtin {
                continue;
            }
            match part {
                Part::DurableRequirement => {
                    let id = parts.durable_requirement.expect("有这一部分");
                    policy.durable_requirement = self.clauses_of(id)?.to_vec();
                }
                Part::MinCopies => {
                    policy.min_copies = parts.min_copies.clone().expect("有这一部分");
                }
                Part::Read => {
                    let r = parts.read.as_ref().expect("有这一部分");
                    policy.read_cache = match r.cache {
                        Some(id) => Some(CacheRequirement {
                            clauses: self.clauses_of(id)?.to_vec(),
                            ttl: std::time::Duration::from_secs(r.ttl),
                        }),
                        None => None,
                    };
                }
                Part::Write => {
                    let w = parts.write.as_ref().expect("有这一部分");
                    policy.write = WritePolicy {
                        concurrent_copies: w.concurrent_copies,
                        cache: match w.cache {
                            Some(id) => Some(CacheRequirement {
                                clauses: self.clauses_of(id)?.to_vec(),
                                ttl: std::time::Duration::from_secs(w.ttl),
                            }),
                            None => None,
                        },
                    };
                }
            }
        }
        Ok(Resolved { policy, origins })
    }

    /// 文件系统级设置（加内置默认）给出的策略：没有标签的文件用它。
    pub fn resolved_default_policy(&self) -> Result<Policy, DataError> {
        Ok(self.resolve(&Tags::new())?.policy)
    }

    /// 引用了这个副本要求的地方，写成“第 2 条 · 预期位置”“文件系统级设置 · 读缓存”。
    pub fn used_by(&self, id: RequirementId) -> Vec<String> {
        let mut out = Vec::new();
        let label = |p: Part| match p {
            Part::Read => "读缓存",
            Part::Write => "写缓存",
            p => p.label(),
        };
        for (i, b) in self.bindings.iter().enumerate() {
            for (p, r) in b.parts.references() {
                if r == id {
                    out.push(format!("第 {} 条 · {}", i + 1, label(p)));
                }
            }
        }
        for (p, r) in self.default_policy.references() {
            if r == id {
                out.push(format!("文件系统级设置 · {}", label(p)));
            }
        }
        out
    }

    fn check_parts(&self, parts: &PolicyParts) -> Result<(), DataError> {
        for (_, id) in parts.references() {
            if self.requirement(id).is_none() {
                return Err(invalid(format!("没有编号为 {id} 的副本要求")));
            }
        }
        if let Some(m) = &parts.min_copies {
            if m.copies == 0 {
                return Err(invalid("保底份数必须是正整数"));
            }
            if m.count_by
                .as_ref()
                .is_some_and(|k| k.is_empty() || k.contains(['=', ',']))
            {
                return Err(invalid("计数键是存储位置标签的键，不带等号和取值"));
            }
        }
        if let Some(r) = &parts.read
            && r.cache.is_some()
            && r.ttl == 0
        {
            return Err(invalid("读缓存的有效期要大于零"));
        }
        if let Some(w) = &parts.write {
            if w.cache.is_some() && w.ttl == 0 {
                return Err(invalid("写缓存的有效期要大于零"));
            }
            if w.concurrent_copies == Count::N(0) && w.cache.is_none() {
                return Err(invalid(
                    "没有写缓存时，同时写的持久副本不能是 0 份：那样写入时什么都没有写下。先设置写缓存，或把份数改成正整数或 all",
                ));
            }
        }
        Ok(())
    }

    /// 还没保存的副本要求或绑定用的临时编号（负数），保存时换成正式的。
    fn temp_id(ids: impl Iterator<Item = i64>) -> i64 {
        ids.min().unwrap_or(0).min(0) - 1
    }

    /// 用这些条目的副本要求：有一模一样的就用它，没有就加一个，名字由条目写成（重名时加
    /// 序号），编号是临时的，保存时才有正式的。命令行的简写（`--copies`、`--read-cache 标签=值`）
    /// 用它。
    pub fn auto_requirement(&mut self, clauses: &[ReplicaRequirementClause]) -> RequirementId {
        if let Some(r) = self.requirements.iter().find(|r| r.clauses == clauses) {
            return r.id;
        }
        let base = auto_name(clauses);
        let mut name = base.clone();
        let mut n = 2;
        while self.requirement_named(&name).is_some() {
            name = format!("{base}（{n}）");
            n += 1;
        }
        let id = Self::temp_id(self.requirements.iter().map(|r| r.id));
        self.requirements.push(NamedRequirement {
            id,
            name,
            clauses: clauses.to_vec(),
        });
        id
    }

    /// 整套设置是否合理：保存一套整体编辑过的设置之前核对。
    pub fn check(&self) -> Result<(), DataError> {
        for (i, r) in self.requirements.iter().enumerate() {
            check_requirement(&r.name, &r.clauses, &self.requirements[..i])?;
        }
        for b in &self.bindings {
            check_binding(&b.condition, &b.parts)?;
            self.check_parts(&b.parts)?;
        }
        self.check_parts(&self.default_policy)
    }

    /// 改动之后的设置；改动不合理时返回错误，什么都不改。新建的副本要求和绑定的编号是临时的
    /// （负数），保存时才有正式的。
    pub fn apply(&self, change: &ConfigChange) -> Result<PolicyConfig, DataError> {
        let mut out = self.clone();
        match change {
            ConfigChange::CreateRequirement { name, clauses } => {
                check_requirement(name, clauses, &self.requirements)?;
                out.requirements.push(NamedRequirement {
                    id: Self::temp_id(self.requirements.iter().map(|r| r.id)),
                    name: name.clone(),
                    clauses: clauses.clone(),
                });
            }
            ConfigChange::UpdateRequirement { id, name, clauses } => {
                let others: Vec<_> = self
                    .requirements
                    .iter()
                    .filter(|r| r.id != *id)
                    .cloned()
                    .collect();
                check_requirement(name, clauses, &others)?;
                let r = out
                    .requirements
                    .iter_mut()
                    .find(|r| r.id == *id)
                    .ok_or_else(|| invalid("没有这个副本要求"))?;
                r.name = name.clone();
                r.clauses = clauses.clone();
            }
            ConfigChange::DeleteRequirement(id) => {
                let r = self
                    .requirement(*id)
                    .ok_or_else(|| invalid("没有这个副本要求"))?;
                let users = self.used_by(*id);
                if !users.is_empty() {
                    return Err(invalid(format!(
                        "副本要求 {} 还在用：{}。改掉这些引用后才能删除",
                        r.name,
                        users.join("、")
                    )));
                }
                out.requirements.retain(|r| r.id != *id);
            }
            ConfigChange::SetDefaultPolicy(parts) => {
                self.check_parts(parts)?;
                out.default_policy = parts.clone();
            }
            ConfigChange::AddBinding { condition, parts } => {
                check_binding(condition, parts)?;
                self.check_parts(parts)?;
                out.bindings.push(Binding {
                    id: Self::temp_id(self.bindings.iter().map(|b| b.id)),
                    condition: condition.clone(),
                    parts: parts.clone(),
                });
            }
            ConfigChange::UpdateBinding {
                id,
                condition,
                parts,
            } => {
                check_binding(condition, parts)?;
                self.check_parts(parts)?;
                let b = out
                    .bindings
                    .iter_mut()
                    .find(|b| b.id == *id)
                    .ok_or_else(|| invalid("没有这条绑定"))?;
                b.condition = condition.clone();
                b.parts = parts.clone();
            }
            ConfigChange::DeleteBinding(id) => {
                if !self.bindings.iter().any(|b| b.id == *id) {
                    return Err(invalid("没有这条绑定"));
                }
                out.bindings.retain(|b| b.id != *id);
            }
            ConfigChange::ReorderBindings(ids) => {
                let mut have: Vec<_> = self.bindings.iter().map(|b| b.id).collect();
                let mut want = ids.clone();
                have.sort_unstable();
                want.sort_unstable();
                if have != want {
                    return Err(DataError::NotNow(
                        "新的顺序要把现有的每条绑定各列一次（绑定可能刚被别处改过，刷新后再试）"
                            .into(),
                    ));
                }
                out.bindings = ids
                    .iter()
                    .map(|id| self.bindings.iter().find(|b| b.id == *id).unwrap().clone())
                    .collect();
            }
        }
        Ok(out)
    }
}

fn check_binding(condition: &[(String, String)], parts: &PolicyParts) -> Result<(), DataError> {
    if condition.is_empty() {
        return Err(invalid("绑定至少要有一个文件标签条件"));
    }
    for (i, (k, v)) in condition.iter().enumerate() {
        check_tag_key(k)?;
        check_tag_value(v)?;
        if condition[..i].iter().any(|(x, _)| x == k) {
            return Err(invalid(format!("文件标签条件里键 {k} 写了两次")));
        }
    }
    if parts.is_empty() {
        return Err(invalid("绑定至少要给出策略的一个部分"));
    }
    Ok(())
}

// ---- 读写元数据库 ----

/// 策略五部分在表里的列（绑定和文件系统级设置相同）。
const PART_COLUMNS: &str = "durable_requirement, min_copies, count_by, read_set, read_cache, \
     read_ttl, write_set, concurrent_copies, write_cache, write_ttl";

fn parts_from_row(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<PolicyParts> {
    let min: Option<i64> = r.get(at + 1)?;
    let count_by: Option<String> = r.get(at + 2)?;
    let read_set: bool = r.get(at + 3)?;
    let write_set: bool = r.get(at + 6)?;
    let concurrent: Option<String> = r.get(at + 7)?;
    Ok(PolicyParts {
        durable_requirement: r.get(at)?,
        min_copies: min.map(|n| MinCopies {
            copies: n as usize,
            count_by: count_by.filter(|k| !k.is_empty()),
        }),
        read: read_set
            .then(|| -> rusqlite::Result<ReadPart> {
                Ok(ReadPart {
                    cache: r.get(at + 4)?,
                    ttl: r.get::<_, Option<i64>>(at + 5)?.unwrap_or(0) as u64,
                })
            })
            .transpose()?,
        write: write_set
            .then(|| -> rusqlite::Result<WritePart> {
                Ok(WritePart {
                    concurrent_copies: concurrent
                        .as_deref()
                        .and_then(parse_concurrent_copies)
                        .unwrap_or(Count::All),
                    cache: r.get(at + 8)?,
                    ttl: r.get::<_, Option<i64>>(at + 9)?.unwrap_or(0) as u64,
                })
            })
            .transpose()?,
    })
}

fn part_values(p: &PolicyParts) -> [rusqlite::types::Value; 10] {
    use rusqlite::types::Value;
    let int = |v: Option<i64>| v.map_or(Value::Null, Value::Integer);
    let text = |v: Option<String>| v.map_or(Value::Null, Value::Text);
    [
        int(p.durable_requirement),
        int(p.min_copies.as_ref().map(|m| m.copies as i64)),
        text(p.min_copies.as_ref().and_then(|m| m.count_by.clone())),
        Value::Integer(p.read.is_some() as i64),
        int(p.read.as_ref().and_then(|r| r.cache)),
        int(p.read.as_ref().map(|r| r.ttl as i64)),
        Value::Integer(p.write.is_some() as i64),
        text(p.write.as_ref().map(|w| match w.concurrent_copies {
            Count::All => "all".to_string(),
            Count::N(n) => n.to_string(),
        })),
        int(p.write.as_ref().and_then(|w| w.cache)),
        int(p.write.as_ref().map(|w| w.ttl as i64)),
    ]
}

/// 读出整套设置。
pub fn load_config(c: &Connection) -> Result<PolicyConfig, DataError> {
    let mut clauses: BTreeMap<RequirementId, Vec<ReplicaRequirementClause>> = BTreeMap::new();
    {
        let mut st = c.prepare(
            "SELECT requirement_id, count, selector, spread_by FROM replica_requirement_clause
             ORDER BY requirement_id, position",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (id, count, selector, spread_by) = row?;
            clauses
                .entry(id)
                .or_default()
                .push(ReplicaRequirementClause {
                    count: count.map_or(Count::All, |n| Count::N(n as usize)),
                    selector: stored_selector(&selector).map_err(|_| {
                        DataError::Meta(format!("副本要求的条目写法不对：{selector}"))
                    })?,
                    spread_by: spread_by.filter(|k| !k.is_empty()),
                });
        }
    }
    let mut requirements = Vec::new();
    {
        let mut st =
            c.prepare("SELECT requirement_id, name FROM replica_requirement ORDER BY name")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, name) = row?;
            requirements.push(NamedRequirement {
                id,
                name,
                clauses: clauses.remove(&id).unwrap_or_default(),
            });
        }
    }
    let mut bindings = Vec::new();
    {
        let mut st = c.prepare(&format!(
            "SELECT binding_id, condition, {PART_COLUMNS} FROM binding ORDER BY position, binding_id"
        ))?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                parts_from_row(r, 2)?,
            ))
        })?;
        for row in rows {
            let (id, condition, parts) = row?;
            bindings.push(Binding {
                id,
                condition: parse_condition(&condition)
                    .map_err(|_| DataError::Meta(format!("绑定的条件写法不对：{condition}")))?,
                parts,
            });
        }
    }
    let default_policy = c
        .query_row(
            &format!("SELECT {PART_COLUMNS} FROM default_policy WHERE id=1"),
            [],
            |r| parts_from_row(r, 0),
        )
        .optional()?
        .unwrap_or_default();
    Ok(PolicyConfig {
        requirements,
        bindings,
        default_policy,
    })
}

/// 设置的版本号：任何改动都会让它变。
pub fn version(c: &Connection) -> Result<String, DataError> {
    Ok(param(c, VERSION_KEY)?.unwrap_or_default())
}

/// 把整套设置写下，替换原来的；新建的（编号不是正数）在这里得到编号，引用它们的地方跟着
/// 换。返回写下之后的设置。同时让版本号加一，并记下需要一次全量调和。新点名的存储位置要还在
/// （见 [`check_named_exist`]）。
fn save(c: &Connection, config: &PolicyConfig) -> Result<PolicyConfig, DataError> {
    check_named_exist(c, &load_config(c)?, config)?;
    let mut out = config.clone();
    c.execute_batch(
        "DELETE FROM replica_requirement_clause; DELETE FROM replica_requirement;
         DELETE FROM binding;",
    )?;
    let mut renumbered: BTreeMap<RequirementId, RequirementId> = BTreeMap::new();
    for r in &mut out.requirements {
        let id = (r.id > 0).then_some(r.id);
        c.execute(
            "INSERT INTO replica_requirement(requirement_id, name) VALUES(?1, ?2)",
            params![id, r.name],
        )?;
        let new_id = c.last_insert_rowid();
        if new_id != r.id {
            renumbered.insert(r.id, new_id);
        }
        r.id = new_id;
        for (i, clause) in r.clauses.iter().enumerate() {
            c.execute(
                "INSERT INTO replica_requirement_clause(requirement_id, position, count, selector,
                   spread_by) VALUES(?1, ?2, ?3, ?4, ?5)",
                params![
                    r.id,
                    i as i64,
                    match clause.count {
                        Count::All => None,
                        Count::N(n) => Some(n as i64),
                    },
                    clause.selector.to_stored(),
                    clause.spread_by
                ],
            )?;
        }
    }
    let renumber = |parts: &mut PolicyParts| {
        let fix = |id: &mut Option<RequirementId>| {
            if let Some(new) = id.and_then(|i| renumbered.get(&i)) {
                *id = Some(*new);
            }
        };
        fix(&mut parts.durable_requirement);
        if let Some(r) = &mut parts.read {
            fix(&mut r.cache);
        }
        if let Some(w) = &mut parts.write {
            fix(&mut w.cache);
        }
    };
    renumber(&mut out.default_policy);
    for (i, b) in out.bindings.iter_mut().enumerate() {
        renumber(&mut b.parts);
        let id = (b.id > 0).then_some(b.id);
        let mut values: Vec<rusqlite::types::Value> = vec![
            id.map_or(
                rusqlite::types::Value::Null,
                rusqlite::types::Value::Integer,
            ),
            rusqlite::types::Value::Integer(i as i64),
            rusqlite::types::Value::Text(condition_text(&b.condition)),
        ];
        values.extend(part_values(&b.parts));
        c.execute(
            &format!(
                "INSERT INTO binding(binding_id, position, condition, {PART_COLUMNS})
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
            ),
            rusqlite::params_from_iter(values),
        )?;
        b.id = c.last_insert_rowid();
    }
    let mut values: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Integer(1)];
    values.extend(part_values(&out.default_policy));
    c.execute(
        &format!(
            "INSERT OR REPLACE INTO default_policy(id, {PART_COLUMNS})
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
        ),
        rusqlite::params_from_iter(values),
    )?;
    bump(c)?;
    // 和读出来时一样按名字排。
    out.requirements.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// 版本号加一，并记下需要一次全量调和。
fn bump(c: &Connection) -> Result<(), DataError> {
    c.execute(
        "INSERT INTO param(key, value) VALUES(?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
        params![VERSION_KEY],
    )?;
    crate::data::request_full_reconcile(c)
}

/// 读出整套设置。
pub fn config(meta: &Meta) -> Result<PolicyConfig, DataError> {
    meta.with(|c| load_config(c))
}

/// 现在的设置和它的版本号：整体编辑之后用 [`commit`] 保存。
pub fn snapshot(meta: &Meta) -> Result<(String, PolicyConfig), DataError> {
    meta.with(|c| Ok((version(c)?, load_config(c)?)))
}

/// 保存或者预览之前，设置被别处改过了。
pub const CHANGED: &str = "放置设置在这期间被别处改过，请重新查看后再改";

/// 保存一套整体编辑过的设置（例如加了自动生成的副本要求，又改了文件系统级设置）。从
/// [`snapshot`] 之后设置被别处改过时拒绝，免得覆盖别人的改动、也让预览和保存的是同一回事。
/// `fallback` 给了就同时改备用存储位置（`Some(None)` 表示不用），和设置在同一个事务里、同样让
/// 版本号加一。返回写下之后的设置（新建的有了正式编号）。
pub fn commit(
    meta: &Meta,
    base: &str,
    config: &PolicyConfig,
    fallback: Option<Option<&Selector>>,
) -> Result<PolicyConfig, DataError> {
    config.check()?;
    if let Some(Some(sel)) = fallback {
        check_fallback(sel)?;
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        if version(&tx)? != base {
            return Err(DataError::NotNow(CHANGED.into()));
        }
        let out = save(&tx, config)?;
        if let Some(v) = fallback {
            write_fallback(&tx, v)?;
        }
        tx.commit()?;
        Ok(out)
    })
}

/// 改动设置：在一个事务里读出、改、核对、写下。改动不合理时什么都不改。返回改完的设置，
/// 以及新建的副本要求或绑定的编号（别的改动是 `None`）。
pub fn change(
    meta: &Meta,
    change: &ConfigChange,
) -> Result<(PolicyConfig, Option<i64>), DataError> {
    meta.with(|c| {
        let tx = c.transaction()?;
        let before = load_config(&tx)?;
        let after = save(&tx, &before.apply(change)?)?;
        tx.commit()?;
        let new_id = match change {
            ConfigChange::CreateRequirement { name, .. } => {
                after.requirement_named(name).map(|r| r.id)
            }
            ConfigChange::AddBinding { .. } => after.bindings.last().map(|b| b.id),
            _ => None,
        };
        Ok((after, new_id))
    })
}

/// 备用存储位置的设置；没有设置（或者读不懂）时 `None`。
pub fn fallback(meta: &Meta) -> Result<Option<Selector>, DataError> {
    meta.with(|c| load_fallback(c))
}

pub(crate) fn load_fallback(c: &Connection) -> Result<Option<Selector>, DataError> {
    Ok(param(c, FALLBACK_KEY)?
        .and_then(|s| stored_selector(&s).ok())
        .filter(|s| !s.is_any()))
}

/// 写下备用存储位置的设置，`None` 是不用。新点名的存储位置要还在。
fn write_fallback(c: &Connection, selector: Option<&Selector>) -> Result<(), DataError> {
    if let Some(sel) = selector {
        check_fallback_exists(c, sel)?;
    }
    set_param(
        c,
        FALLBACK_KEY,
        selector.map(Selector::to_stored).as_deref(),
    )
}

// ---- 点名的存储位置 ----

/// `new` 里有、`old` 里没有的点名的存储位置都要还在。原来就点名了、后来被强制移除的可以留着：
/// 改别的地方时不必先去掉它。
fn check_new_names(
    c: &Connection,
    old: &[&Selector],
    new: &Selector,
    what: &str,
) -> Result<(), DataError> {
    let mut st = c.prepare("SELECT 1 FROM location WHERE location_id=?1")?;
    for id in new.named_ids() {
        if !st.exists(params![id.0.as_slice()])?
            && !old.iter().any(|s| s.named_ids().any(|x| x == id))
        {
            return Err(invalid(format!(
                "{what}点名的存储位置里有一个已经不在了（{id}），可能刚被移除：重新选择后再保存"
            )));
        }
    }
    Ok(())
}

/// 从 `before` 改成 `after` 时新点名的存储位置都要还在：保存和它之前的预览用同一个核对。
pub fn check_named_exist(
    c: &Connection,
    before: &PolicyConfig,
    after: &PolicyConfig,
) -> Result<(), DataError> {
    for r in &after.requirements {
        let old: Vec<&Selector> = before
            .requirement(r.id)
            .into_iter()
            .flat_map(|r| r.clauses.iter().map(|c| &c.selector))
            .collect();
        for clause in &r.clauses {
            check_new_names(c, &old, &clause.selector, &format!("副本要求 {} ", r.name))?;
        }
    }
    Ok(())
}

/// 同 [`check_named_exist`]，核对备用存储位置：和存着的比。
pub fn check_fallback_exists(c: &Connection, new: &Selector) -> Result<(), DataError> {
    let old = load_fallback(c)?;
    check_new_names(c, &old.iter().collect::<Vec<_>>(), new, "备用存储位置")
}

/// 点名了已经移除的存储位置的设置，各写成一句，提醒用户改掉。
pub fn naming_removed(c: &Connection) -> Result<Vec<String>, DataError> {
    let config = load_config(c)?;
    let fallback = load_fallback(c)?;
    let mut st = c.prepare("SELECT 1 FROM location WHERE location_id=?1")?;
    let named: BTreeSet<LocationId> = config
        .requirements
        .iter()
        .flat_map(|r| r.clauses.iter().flat_map(|c| c.selector.named_ids()))
        .chain(fallback.iter().flat_map(|s| s.named_ids()))
        .collect();
    let mut out = Vec::new();
    for id in named {
        if !st.exists(params![id.0.as_slice()])? {
            out.push(format!(
                "{} 点名的{}",
                naming(&config, fallback.as_ref(), id).join("、"),
                LocationNames::default().show(id)
            ));
        }
    }
    Ok(out)
}

/// 哪些设置点名了这个存储位置，各写成一句：`副本要求 异地（第 2 条 · 预期位置）`、`备用存储位置`。
/// 没有被引用的副本要求也算。普通移除之前这些都要先改掉。
pub fn named_by(c: &Connection, id: LocationId) -> Result<Vec<String>, DataError> {
    Ok(naming(&load_config(c)?, load_fallback(c)?.as_ref(), id))
}

/// 同 [`named_by`]，设置已经读出来了。
pub fn naming(config: &PolicyConfig, fallback: Option<&Selector>, id: LocationId) -> Vec<String> {
    let names = |s: &Selector| s.named_ids().any(|x| x == id);
    let mut out: Vec<String> = config
        .requirements
        .iter()
        .filter(|r| r.clauses.iter().any(|c| names(&c.selector)))
        .map(|r| requirement_and_users(config, r))
        .collect();
    if fallback.is_some_and(names) {
        out.push(FALLBACK_LABEL.into());
    }
    out
}

/// [`naming`] 里备用存储位置的写法；别的都是副本要求。
pub const FALLBACK_LABEL: &str = "备用存储位置";

fn requirement_and_users(config: &PolicyConfig, r: &NamedRequirement) -> String {
    let users = config.used_by(r.id);
    let users = if users.is_empty() {
        "没有被引用".to_string()
    } else {
        users.join("、")
    };
    format!("副本要求 {}（{users}）", r.name)
}

/// 条目是 `placements` 里某一组、用作预期位置的副本要求，写法同 [`naming`]。用来说出排空因为
/// 哪些设置点名了它而完不成（[`crate::data::DrainWaits::named_placements`]）。
pub fn placements_text(
    config: &PolicyConfig,
    placements: &[Vec<ReplicaRequirementClause>],
) -> Vec<String> {
    let parts = config.bindings.iter().map(|b| &b.parts);
    let used: Vec<RequirementId> = parts
        .chain([&config.default_policy])
        .filter_map(|p| p.durable_requirement)
        .collect();
    config
        .requirements
        .iter()
        .filter(|r| used.contains(&r.id) && placements.contains(&r.clauses))
        .map(|r| requirement_and_users(config, r))
        .collect()
}

/// 没有命名层时的策略：文件系统级设置。
pub fn get(meta: &Meta) -> Result<Policy, DataError> {
    config(meta)?.resolved_default_policy()
}

/// 保存策略时指出的问题：不妨碍保存，但用户多半不是这个意思，或者需要知道后果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Warning {
    /// 固定的代号，给界面区分用。
    pub code: &'static str,
    /// 给用户看的说明。
    pub text: String,
}

/// 文件系统级设置和备用存储位置的一行说明，给命令行显示。
pub fn describe(meta: &Meta, names: &LocationNames) -> Result<String, DataError> {
    let config = config(meta)?;
    let mut out: Vec<String> = Part::ALL
        .into_iter()
        .map(|p| {
            let text = part_text(&config, &config.default_policy, p, names)
                .unwrap_or_else(|| builtin_part_text(p).into());
            match p {
                Part::DurableRequirement | Part::MinCopies => format!("{} {text}", p.label()),
                Part::Read | Part::Write => text,
            }
        })
        .collect();
    out.push(format!(
        "备用存储位置 {}",
        fallback(meta)?.map_or("不用".into(), |s| s.text(names))
    ));
    Ok(out.join("；"))
}

/// 符合 `selectors` 之一、只差启用的存储位置叫什么，和怎样启用；没有时是空的。凑不满多半是忘了启用。
pub fn pending_hint<'a>(
    selectors: impl IntoIterator<Item = &'a Selector>,
    locations: &[LocationInfo],
) -> String {
    let selectors: Vec<&Selector> = selectors.into_iter().collect();
    let names: Vec<&str> = locations
        .iter()
        .filter(|l| l.desired == DesiredState::Pending && selectors.iter().any(|s| s.matches(l)))
        .map(|l| l.name.as_str())
        .collect();
    if names.is_empty() {
        return String::new();
    }
    format!(
        "符合条件的存储位置 {} 还没有启用，不算在内：先启用（location set 名字 --desired enabled，或者在网页上点“启用”）。",
        names.join("、")
    )
}

/// 按配置（存储位置都在线、可写、有空间，排空中的不算），一个条目凑不凑得满它要的份数。
pub fn can_fill(clause: &ReplicaRequirementClause, locations: &[LocationInfo]) -> bool {
    let one = Policy::new(vec![clause.clone()]);
    plan(&one, &by_configuration(locations), &[]).full()
}

/// 按现有的存储位置核对一个策略和备用存储位置，指出保存时就看得出的矛盾和需要知道的后果。
///
/// 按配置算：存储位置都当作在线、可写、有空间，暂时的状态不算矛盾。
/// 一个存储位置都没有时无从判断，不提示。
pub fn warnings(
    policy: &Policy,
    fallback: Option<&Selector>,
    locations: &[LocationInfo],
) -> Vec<Warning> {
    let mut out = Vec::new();
    if locations.is_empty() {
        return out;
    }
    let clauses = |c: &Option<CacheRequirement>| c.iter().flat_map(|c| c.clauses.clone()).collect();
    for (what, clauses) in [
        ("预期位置", policy.durable_requirement.clone()),
        ("读缓存", clauses(&policy.read_cache)),
        ("写缓存", clauses(&policy.write.cache)),
    ] {
        for clause in &clauses {
            let removed = clause.selector.removed(locations);
            if removed > 0 {
                out.push(Warning {
                    code: "named_location_removed",
                    text: format!(
                        "{what}的条目“{}”点名的存储位置里有 {removed} 个已经移除{}：编辑它所在的副本要求，去掉或换掉它们。",
                        clause_text(clause, &locations.into()),
                        if what != "预期位置" {
                            ""
                        } else if can_fill(clause, locations) {
                            "，剩下的凑得满它要的份数，照常算达成"
                        } else {
                            "，剩下的凑不满它要的份数，算未达成"
                        }
                    ),
                });
            }
        }
    }
    if let Some(sel) = fallback {
        let text = sel.text(&locations.into());
        let (matched, removed) = (
            locations.iter().any(|l| sel.matches(l)),
            sel.removed(locations),
        );
        if !matched && removed > 0 {
            out.push(Warning {
                code: "fallback_no_match",
                text: "备用存储位置点名的都已经移除：凑不够保底份数时写入仍会失败。".into(),
            });
        } else if !matched {
            out.push(Warning {
                code: "fallback_no_match",
                text: format!(
                    "备用存储位置 {text} 没有匹配任何存储位置，多半是标签写错了：凑不够保底份数时写入仍会失败。"
                ),
            });
        } else if !locations
            .iter()
            .any(|l| l.desired != DesiredState::Pending && sel.matches(l))
        {
            out.push(Warning {
                code: "fallback_no_match",
                text: format!(
                    "备用存储位置 {text} 匹配到的存储位置都还没有启用：启用之前不往那里放，凑不够保底份数时写入仍会失败。{}",
                    pending_hint([sel], locations)
                ),
            });
        } else if removed > 0 {
            out.push(Warning {
                code: "named_location_removed",
                text: format!(
                    "备用存储位置（{text}）点名的里面有 {removed} 个已经移除：在文件系统级设置里去掉或换掉它们。"
                ),
            });
        }
    }
    let ideal = by_configuration(locations);
    let need = policy.min_copies.required();
    let min = &policy.min_copies;
    let counted = match &min.count_by {
        Some(key) => format!("按 {key} 计"),
        None => "按存储位置计".into(),
    };
    let targets = write_targets(policy, &ideal);
    // 预期位置自己凑得出几份：不看写策略，把规划出的持久副本都算上。
    let durable = min.count(
        &ideal,
        targets
            .at_once
            .iter()
            .filter(|t| !t.cache)
            .map(|t| t.location)
            .chain(targets.deferred.iter().copied()),
    );
    let cache_only = min.count(
        &ideal,
        targets
            .at_once
            .iter()
            .filter(|t| t.cache)
            .map(|t| t.location),
    );
    // 预期位置和写缓存凑不够时，加上备用存储位置按配置凑得出几份。
    let with_fallback = match fallback {
        Some(sel) if targets.reachable < need => {
            let planned: Vec<_> = targets
                .at_once
                .iter()
                .map(|t| t.location)
                .chain(targets.deferred.iter().copied())
                .collect();
            let spare = fallback_targets(sel, min, &ideal, &planned, &Default::default(), need);
            min.count(&ideal, planned.into_iter().chain(spare))
        }
        _ => targets.reachable,
    };
    let planned_by = if policy.write.cache.is_some() {
        "预期位置和写缓存加起来"
    } else {
        "预期位置"
    };
    let used = policy.durable_requirement.iter();
    let used = used.chain(policy.write.cache.iter().flat_map(|c| &c.clauses));
    let used = used.map(|c| &c.selector);
    let hint = pending_hint(used.chain(fallback), locations);
    let durable_hint = pending_hint(
        policy.durable_requirement.iter().map(|c| &c.selector),
        locations,
    );
    if with_fallback < need {
        out.push(Warning {
            code: "min_copies_unreachable",
            text: format!(
                "保底 {need} 份（{counted}），而按现在的存储位置，{planned_by}{}最多只凑得出 {with_fallback} 份：写入会失败。{hint}",
                if fallback.is_some() {
                    "再加上备用存储位置"
                } else {
                    ""
                },
            ),
        });
    } else if targets.reachable < need {
        out.push(Warning {
            code: "min_copies_needs_fallback",
            text: format!(
                "保底 {need} 份（{counted}），而按现在的存储位置，{planned_by}最多只凑得出 {} 份，缺的要靠备用存储位置补：这些副本会一直留在备用存储位置上。{durable_hint}",
                targets.reachable
            ),
        });
    } else if durable < need {
        out.push(Warning {
            code: "min_copies_needs_cache",
            text: format!(
                "保底 {need} 份（{counted}），预期位置最多只凑得出 {durable} 份，缺的要靠写缓存的副本补：这些缓存副本会一直受保护、不淘汰，占着写缓存所在的存储位置。{durable_hint}"
            ),
        });
    }
    if targets.raised_by > 0 && targets.reachable >= need {
        // 说用户填的份数：写缓存所在的存储位置也被预期位置选中时，那一份直接写成持久副本，
        // 同时写的持久副本比填的多，但那不是为保底加的。
        let asked = match policy.write.concurrent_copies {
            Count::N(n) => n,
            Count::All => targets.at_once.iter().filter(|t| !t.cache).count() - targets.raised_by,
        };
        out.push(Warning {
            code: "concurrent_copies_raised",
            text: format!(
                "同时写 {asked} 份持久副本{}达不到保底 {need} 份（{counted}）：写入时会多写 {} 份持久副本。",
                if policy.write.cache.is_some() {
                    "加上写缓存"
                } else {
                    ""
                },
                targets.raised_by
            ),
        });
    }
    if cache_only >= need {
        out.push(Warning {
            code: "durability_window",
            text: format!(
                "写缓存的副本独自就能达到保底 {need} 份：回报写入完成时可能还没有持久副本，这时写缓存所在的盘损坏会丢数据。"
            ),
        });
    }
    out
}

impl FallbackProvider for StoredFallback {
    fn fallback_locations(&self) -> Option<Selector> {
        // 读不出来时按没有设置算：数据不去用户没说的地方。
        fallback(&self.0).ok()?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_requirements_get_their_numbers_on_commit_and_a_stale_edit_is_refused() {
        let meta = Meta::open_memory().unwrap();
        let (version, mut config) = snapshot(&meta).unwrap();
        let two = config.auto_requirement(&[ReplicaRequirementClause::n_of(2, Selector::any())]);
        let ssd = config.auto_requirement(&[ReplicaRequirementClause::n_of(
            1,
            Selector::tag("tier", "ssd"),
        )]);
        assert!(two < 0 && ssd < 0 && two != ssd);
        assert_eq!(
            config.auto_requirement(&[ReplicaRequirementClause::n_of(2, Selector::any())]),
            two,
            "一样的条目用同一个"
        );
        config.default_policy.durable_requirement = Some(two);
        let config = config
            .apply(&ConfigChange::AddBinding {
                condition: vec![("类型".into(), "热".into())],
                parts: PolicyParts {
                    durable_requirement: Some(ssd),
                    ..PolicyParts::default()
                },
            })
            .unwrap();
        let saved = commit(&meta, &version, &config, None).unwrap();
        assert_eq!(saved, policy_store_config(&meta));
        let name = |id: Option<i64>| saved.requirement(id.unwrap()).unwrap().name.clone();
        assert_eq!(
            name(saved.default_policy.durable_requirement),
            "2 份，放在任意存储位置"
        );
        assert_eq!(
            name(saved.bindings[0].parts.durable_requirement),
            "1 份，放在 tier=ssd"
        );
        assert!(saved.bindings[0].id > 0);
        // 拿着旧版本号再保存：设置已经变了，拒绝。
        assert!(matches!(
            commit(&meta, &version, &config, None),
            Err(DataError::NotNow(_))
        ));
    }

    fn policy_store_config(meta: &Meta) -> PolicyConfig {
        config(meta).unwrap()
    }

    fn tags(list: &[(&str, &str)]) -> Tags {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn cond(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn requirement(meta: &Meta, name: &str, clauses: Vec<ReplicaRequirementClause>) -> i64 {
        super::change(
            meta,
            &ConfigChange::CreateRequirement {
                name: name.into(),
                clauses,
            },
        )
        .unwrap()
        .1
        .unwrap()
    }

    /// 设计里的例子：类型=封面、重要度=高、用途=录制三条绑定，加文件系统级设置。
    #[test]
    fn each_part_comes_from_the_first_matching_binding_that_gives_it() {
        let meta = Meta::open_memory().unwrap();
        let online = requirement(
            &meta,
            "常在线",
            vec![ReplicaRequirementClause::n_of(
                1,
                Selector::tag("media", "ssd"),
            )],
        );
        let keep = requirement(
            &meta,
            "保留",
            vec![
                ReplicaRequirementClause::n_of(2, Selector::tag("media", "hdd"))
                    .spread_over("disk"),
            ],
        );
        let one = requirement(
            &meta,
            "一份",
            vec![ReplicaRequirementClause::n_of(1, Selector::any())],
        );
        let ssd = requirement(
            &meta,
            "SSD 一份",
            vec![ReplicaRequirementClause::n_of(
                1,
                Selector::tag("media", "ssd"),
            )],
        );
        let add = |condition: &[(&str, &str)], parts: PolicyParts| {
            super::change(
                &meta,
                &ConfigChange::AddBinding {
                    condition: cond(condition),
                    parts,
                },
            )
            .unwrap()
            .1
            .unwrap()
        };
        let cover = add(
            &[("类型", "封面")],
            PolicyParts {
                durable_requirement: Some(online),
                read: Some(ReadPart {
                    cache: None,
                    ttl: 0,
                }),
                ..Default::default()
            },
        );
        let important = add(
            &[("重要度", "高")],
            PolicyParts {
                durable_requirement: Some(keep),
                ..Default::default()
            },
        );
        let recording = add(
            &[("用途", "录制")],
            PolicyParts {
                write: Some(WritePart {
                    concurrent_copies: Count::All,
                    cache: Some(ssd),
                    ttl: 3600,
                }),
                ..Default::default()
            },
        );
        let fs_parts = PolicyParts {
            durable_requirement: Some(one),
            min_copies: Some(MinCopies::of(2)),
            read: Some(ReadPart {
                cache: Some(ssd),
                ttl: 60,
            }),
            write: Some(WritePart {
                concurrent_copies: Count::N(1),
                cache: None,
                ttl: 0,
            }),
        };
        let (config, _) = super::change(&meta, &ConfigChange::SetDefaultPolicy(fs_parts)).unwrap();
        let req = |id| config.requirement(id).unwrap().clauses.clone();

        let r = config
            .resolve(&tags(&[("重要度", "高"), ("用途", "录制"), ("别的", "x")]))
            .unwrap();
        assert_eq!(r.policy.durable_requirement, req(keep));
        assert_eq!(r.policy.write.cache.as_ref().unwrap().clauses, req(ssd));
        assert_eq!(r.policy.write.concurrent_copies, Count::All);
        assert_eq!(r.policy.min_copies, MinCopies::of(2));
        assert_eq!(r.policy.read_cache.as_ref().unwrap().ttl.as_secs(), 60);
        assert_eq!(
            r.origins,
            [
                PartOrigin::Binding(1, important),
                PartOrigin::DefaultPolicy,
                PartOrigin::DefaultPolicy,
                PartOrigin::Binding(2, recording),
            ]
        );
        // 排在前面的先用；“不建缓存”也是给出了读策略。
        let r = config
            .resolve(&tags(&[("重要度", "高"), ("类型", "封面")]))
            .unwrap();
        assert_eq!(r.policy.durable_requirement, req(online));
        assert_eq!(r.policy.read_cache, None);
        assert_eq!(r.origins[0], PartOrigin::Binding(0, cover));
        // 没有标签、标签都不符合、值不同：全部来自文件系统级设置。
        for t in [
            tags(&[]),
            tags(&[("类型", "照片")]),
            tags(&[("重要度", "低")]),
        ] {
            let r = config.resolve(&t).unwrap();
            assert_eq!(r.origins, [PartOrigin::DefaultPolicy; 4]);
            assert_eq!(r.policy, config.resolved_default_policy().unwrap());
        }
        // 文件系统级设置也没有的部分用内置默认。
        let (config, _) = super::change(
            &meta,
            &ConfigChange::SetDefaultPolicy(PolicyParts {
                min_copies: Some(MinCopies::of(2)),
                ..Default::default()
            }),
        )
        .unwrap();
        let r = config.resolve(&tags(&[])).unwrap();
        assert_eq!(
            r.origins,
            [
                PartOrigin::Builtin,
                PartOrigin::DefaultPolicy,
                PartOrigin::Builtin,
                PartOrigin::Builtin
            ]
        );
        assert_eq!(
            r.policy.durable_requirement,
            Policy::single_copy_anywhere().durable_requirement
        );
        // 调换顺序之后，封面和重要度=高一起时预期位置来自重要度=高。
        let (config, _) = super::change(
            &meta,
            &ConfigChange::ReorderBindings(vec![important, cover, recording]),
        )
        .unwrap();
        let r = config
            .resolve(&tags(&[("重要度", "高"), ("类型", "封面")]))
            .unwrap();
        assert_eq!(r.policy.durable_requirement, req(keep));
        assert_eq!(r.origins[0], PartOrigin::Binding(0, important));
        assert_eq!(r.origins[2], PartOrigin::Binding(1, cover));
    }

    #[test]
    fn changes_are_checked_as_a_whole_and_request_a_full_reconcile() {
        let meta = Meta::open_memory().unwrap();
        let version = || meta.with(|c| version(c)).unwrap();
        let requested = || crate::data::full_reconcile_requested(&meta).unwrap();
        assert_eq!((version(), requested()), (String::new(), None));
        let a = requirement(
            &meta,
            "a",
            vec![ReplicaRequirementClause::n_of(1, Selector::any())],
        );
        assert_eq!((version(), requested()), ("1".into(), Some("1".into())));
        let parts = PolicyParts {
            durable_requirement: Some(a),
            ..Default::default()
        };
        let (_, b) = super::change(
            &meta,
            &ConfigChange::AddBinding {
                condition: cond(&[("k", "v")]),
                parts: parts.clone(),
            },
        )
        .unwrap();
        let b = b.unwrap();
        // 还被引用的副本要求不能删，说出被谁用着。
        let err = super::change(&meta, &ConfigChange::DeleteRequirement(a)).unwrap_err();
        assert!(err.to_string().contains("第 1 条 · 预期位置"), "{err}");
        // 不合理的改动什么都不改，版本号也不变。
        let before = (config(&meta).unwrap(), version());
        let bad = [
            ConfigChange::AddBinding {
                condition: vec![],
                parts: parts.clone(),
            },
            ConfigChange::AddBinding {
                condition: cond(&[("k", "v")]),
                parts: PolicyParts::default(),
            },
            ConfigChange::AddBinding {
                condition: cond(&[("k", "a,b")]),
                parts: parts.clone(),
            },
            ConfigChange::AddBinding {
                condition: cond(&[("k", "v"), ("k", "w")]),
                parts: parts.clone(),
            },
            ConfigChange::AddBinding {
                condition: cond(&[("k", "v")]),
                parts: PolicyParts {
                    durable_requirement: Some(999),
                    ..Default::default()
                },
            },
            ConfigChange::SetDefaultPolicy(PolicyParts {
                write: Some(WritePart {
                    concurrent_copies: Count::N(0),
                    cache: None,
                    ttl: 0,
                }),
                ..Default::default()
            }),
            ConfigChange::CreateRequirement {
                name: "a".into(),
                clauses: vec![ReplicaRequirementClause::n_of(1, Selector::any())],
            },
            ConfigChange::CreateRequirement {
                name: "空".into(),
                clauses: vec![],
            },
            ConfigChange::ReorderBindings(vec![]),
            ConfigChange::ReorderBindings(vec![b, b]),
            ConfigChange::DeleteBinding(999),
        ];
        for c in bad {
            assert!(super::change(&meta, &c).is_err(), "{c:?}");
        }
        assert_eq!((config(&meta).unwrap(), version()), before);
        // 删掉绑定之后就能删副本要求。
        super::change(&meta, &ConfigChange::DeleteBinding(b)).unwrap();
        let (config, _) = super::change(&meta, &ConfigChange::DeleteRequirement(a)).unwrap();
        assert_eq!(config, PolicyConfig::default());
    }

    #[test]
    fn min_copies_and_concurrent_copies_are_stored_and_checked_as_a_whole() {
        let meta = Meta::open_memory().unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.min_copies, MinCopies::of(1));
        assert_eq!(p.write.concurrent_copies, Count::All);

        let set = |min_copies: MinCopies, concurrent_copies: Count| {
            let parts = PolicyParts {
                min_copies: Some(min_copies),
                write: Some(WritePart {
                    concurrent_copies,
                    cache: None,
                    ttl: 0,
                }),
                ..Default::default()
            };
            super::change(&meta, &ConfigChange::SetDefaultPolicy(parts))
        };
        let by_disk = MinCopies::of(2).counted_by("disk");
        set(by_disk.clone(), Count::N(3)).unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.min_copies, by_disk);
        assert_eq!(p.write.concurrent_copies, Count::N(3));

        assert!(set(MinCopies::of(0), Count::All).is_err());
        assert!(set(MinCopies::of(1).counted_by("disk=a"), Count::All).is_err());
        // 没有写缓存时不能是 0 份；出错时什么都不改，同一次里别的项也不生效。
        let err = set(MinCopies::of(5), Count::N(0)).unwrap_err();
        assert!(err.to_string().contains("写缓存"), "{err}");
        assert_eq!(get(&meta).unwrap(), p);

        set(MinCopies::of(2), Count::All).unwrap();
        let text = describe(&meta, &LocationNames::default()).unwrap();
        assert!(
            text.contains("保底份数 2 份，按存储位置计；读缓存 不用；同时写持久副本 全部"),
            "{text}"
        );
        assert_eq!(parse_concurrent_copies("all"), Some(Count::All));
        assert_eq!(parse_concurrent_copies("2"), Some(Count::N(2)));
        assert_eq!(parse_concurrent_copies("0"), Some(Count::N(0)));
        assert_eq!(parse_concurrent_copies("x"), None);
        assert_eq!(parse_concurrent_copies("-1"), None);
    }

    fn loc(n: u8) -> LocationInfo {
        LocationInfo::new(LocationId([n; 16]), &format!("l{n}"))
    }

    /// 预期位置是任意存储位置上存 `copies` 份，保底 `min` 份，别的是内置默认。
    fn plain(copies: usize, min: usize) -> Policy {
        let mut p = Policy::single_copy_anywhere();
        p.durable_requirement[0].count = Count::N(copies);
        p.min_copies = MinCopies::of(min);
        p
    }

    /// 同 [`plain`]，写缓存放在 `tier=ssd`，同时写 `concurrent` 份持久副本。
    fn cached(copies: usize, min: usize, concurrent: Count) -> Policy {
        let mut p = plain(copies, min);
        p.write = WritePolicy {
            concurrent_copies: concurrent,
            cache: Some(CacheRequirement {
                clauses: vec![ReplicaRequirementClause::n_of(
                    1,
                    Selector::tag("tier", "ssd"),
                )],
                ttl: std::time::Duration::from_secs(DEFAULT_CACHE_TTL),
            }),
        };
        p
    }

    fn codes(policy: &Policy, locations: &[LocationInfo]) -> Vec<&'static str> {
        warnings(policy, None, locations)
            .into_iter()
            .map(|w| w.code)
            .collect()
    }

    #[test]
    fn saving_points_out_min_copies_that_the_configuration_cannot_reach() {
        let two = [loc(1).tag("disk", "a"), loc(2).tag("disk", "a")];
        // 默认策略没有可提示的。
        assert!(codes(&plain(1, 1), &two).is_empty());
        // 预期位置一份、保底两份，没有写缓存：写入会失败。
        let p = plain(1, 2);
        assert_eq!(codes(&p, &two), vec!["min_copies_unreachable"]);
        assert!(warnings(&p, None, &two)[0].text.contains("凑得出 1 份"));
        // 两份都在同一块盘上、按盘计两份：同样凑不够。
        let p = {
            let mut p = plain(2, 2);
            p.min_copies = p.min_copies.counted_by("disk");
            p
        };
        assert_eq!(codes(&p, &two), vec!["min_copies_unreachable"]);
        // 按存储位置计就够了。
        let p = plain(2, 2);
        assert!(codes(&p, &two).is_empty());
        // 存储位置暂时离线、写满不算矛盾：按配置算。
        let mut down = two.clone();
        down[1].observed = crate::placement::ObservedState::Offline;
        down[0].free = Some(0);
        assert!(codes(&p, &down).is_empty());
        // 还没有存储位置时不提示。
        assert!(codes(&plain(1, 3), &[]).is_empty());
    }

    #[test]
    fn a_selector_with_commas_in_its_values_reads_back_as_written() {
        for sel in [
            Selector::tag("tier", "ssd,fast"),
            Selector::tag("a,b", r"c\").and("d", r"\,e"),
            Selector::tag("path", r"C:\x"),
        ] {
            let text = sel.to_stored();
            assert_eq!(parse_selector(&text).unwrap(), sel, "{text}");
            assert_eq!(parse_clause_selector(&text).unwrap(), sel, "{text}");
        }
        assert_eq!(
            Selector::tag("tier", "ssd,fast").to_stored(),
            r"tier=ssd\,fast"
        );
        // 反斜杠后面不是逗号或反斜杠时原样留着。
        assert_eq!(
            parse_selector(r"path=C:\x, media = hdd").unwrap(),
            Selector::tag("path", r"C:\x").and("media", "hdd")
        );
    }

    /// 备用存储位置的条件写得不对的不收，写对了的去掉多余的空白。
    #[test]
    fn fallback_conditions_are_checked_and_written_one_way() {
        for bad in ["media", "=hdd", "media=hdd,", "media=hdd,,a=b", ""] {
            assert!(parse_selector(bad).is_err(), "{bad}");
        }
        let sel = parse_selector(" media=hdd , place = home ").unwrap();
        assert_eq!(sel.to_stored(), "media=hdd,place=home");
    }

    /// 加一条存储位置的记录，返回它的 id。
    fn add_location(meta: &Meta, n: u8, name: &str) -> LocationId {
        let id = LocationId([n; 16]);
        meta.with(|c| {
            Ok(c.execute(
                "INSERT INTO location(location_id, name, driver, config, created_at)
                 VALUES(?1, ?2, 'local-dir', '', 0)",
                params![id.0.as_slice(), name],
            )?)
        })
        .unwrap();
        id
    }

    #[test]
    fn a_named_selector_is_stored_by_id_and_never_read_from_what_a_user_types() {
        let sel = Selector::named([LocationId([1; 16]), LocationId([0xab; 16])]);
        let text = sel.to_stored();
        assert_eq!(
            text,
            format!("location:{},{}", "01".repeat(16), "ab".repeat(16))
        );
        assert_eq!(stored_selector(&text).unwrap(), sel);
        assert!(parse_clause_selector(&text).is_err() && parse_selector(&text).is_err());
        // 看着像的标签仍是标签；写坏了的报错，不当成“任意”。
        for tag in [
            Selector::tag("location:a", "b"),
            Selector::tag("location:", "").and("x", "y"),
        ] {
            assert_eq!(stored_selector(&tag.to_stored()).unwrap(), tag);
        }
        for bad in ["location:", "location:01", "location:zz,"] {
            assert!(stored_selector(bad).is_err(), "{bad}");
        }
        assert!(stored_selector("").unwrap().is_any());
    }

    #[test]
    fn naming_a_location_needs_it_to_exist_unless_it_was_named_before() {
        let meta = Meta::open_memory().unwrap();
        let (a, b) = (add_location(&meta, 1, "a"), add_location(&meta, 2, "b"));
        let on = |ids: &[LocationId]| {
            vec![ReplicaRequirementClause::n_of(
                1,
                Selector::named(ids.iter().copied()),
            )]
        };
        let create = |name: &str, clauses| ConfigChange::CreateRequirement {
            name: name.into(),
            clauses,
        };
        assert!(super::change(&meta, &create("空", on(&[]))).is_err());
        let (config, id) = super::change(&meta, &create("两块", on(&[a, b]))).unwrap();
        let id = id.unwrap();
        assert_eq!(config, super::config(&meta).unwrap(), "读回来一样");
        assert_eq!(named_by_text(&meta, a), ["副本要求 两块（没有被引用）"]);
        let (version, before) = snapshot(&meta).unwrap();
        commit(&meta, &version, &before, Some(Some(&Selector::named([a])))).unwrap();
        assert_eq!(named_by_text(&meta, a).last().unwrap(), "备用存储位置");
        // 拿着旧的列表：选好之后 a 被移除了，版本号没有变，保存和预览都拒绝。
        let (version, before) = snapshot(&meta).unwrap();
        meta.with(|c| Ok(c.execute("DELETE FROM location WHERE name='a'", [])?))
            .unwrap();
        let after = before.apply(&create("新的", on(&[a]))).unwrap();
        assert!(commit(&meta, &version, &after, None).is_err());
        assert!(crate::policy_preview::preview(&meta, &[], None, &before, &after).is_err());
        assert_eq!(super::config(&meta).unwrap(), before);
        // 原来就点名它的副本要求照样能改名、能留着它，备用存储位置也是。
        let keep = ConfigChange::UpdateRequirement {
            id,
            name: "改了名".into(),
            clauses: on(&[a, b]),
        };
        let after = before.apply(&keep).unwrap();
        let fallback = Selector::named([a, b]);
        commit(&meta, &version, &after, Some(Some(&fallback))).unwrap();
        assert_eq!(super::fallback(&meta).unwrap(), Some(fallback));
        // 显示现在的名字，移除了的说明。
        let names = crate::locations::names(&meta).unwrap();
        assert_eq!(
            clauses_text(&on(&[a, b]), &names),
            "1 份，放在 已移除的存储位置 01010101、b"
        );
    }

    fn named_by_text(meta: &Meta, id: LocationId) -> Vec<String> {
        meta.with(|c| named_by(c, id)).unwrap()
    }

    #[test]
    fn an_automatic_requirement_does_not_put_location_names_into_its_own_name() {
        let meta = Meta::open_memory().unwrap();
        let (a, b) = (add_location(&meta, 1, "a"), add_location(&meta, 2, "b"));
        let one = |id| [ReplicaRequirementClause::n_of(1, Selector::named([id]))];
        let mut config = PolicyConfig::default();
        let first = config.auto_requirement(&one(a));
        assert_eq!(config.auto_requirement(&one(a)), first);
        let second = config.auto_requirement(&one(b));
        assert_ne!(second, first);
        assert!(is_auto_name(config.requirement(second).unwrap()));
        let name = &config.requirement(first).unwrap().name;
        assert_eq!(name, "1 份，放在 点名的 1 个存储位置");
        let parts = PolicyParts {
            durable_requirement: Some(first),
            ..PolicyParts::default()
        };
        let text = |names: &LocationNames| {
            part_text(&config, &parts, Part::DurableRequirement, names).unwrap()
        };
        assert_eq!(
            text(&[(a, "旧".to_string())].into_iter().collect()),
            "1 份，放在 旧"
        );
        assert_eq!(
            text(&[(a, "新".to_string())].into_iter().collect()),
            "1 份，放在 新"
        );
    }

    #[test]
    fn whether_a_clause_can_be_filled_follows_the_plan_not_the_number_of_matches() {
        let gone = LocationId([9; 16]);
        let mut locs = [loc(1), loc(2)];
        let named = Selector::named([locs[0].id, locs[1].id, gone]);
        let n_of = |n| ReplicaRequirementClause::n_of(n, named.clone());
        assert!(can_fill(&n_of(2), &locs) && !can_fill(&n_of(3), &locs));
        assert!(!can_fill(
            &ReplicaRequirementClause::all_of(named.clone()),
            &locs
        ));
        // 分散键取值相同的只算一个。
        for l in &mut locs {
            l.tags.insert("disk".into(), "same".into());
        }
        assert!(!can_fill(&n_of(2).spread_over("disk"), &locs));
        assert!(can_fill(&n_of(1).spread_over("disk"), &locs));
        // 离线只是暂时的；排空中的放不进去。
        locs[0].observed = crate::placement::ObservedState::Offline;
        assert!(can_fill(&n_of(2), &locs));
        locs[0].desired = crate::placement::DesiredState::Drained;
        assert!(!can_fill(&n_of(2), &locs) && can_fill(&n_of(1), &locs));
    }

    #[test]
    fn saving_points_out_named_locations_that_are_gone() {
        let gone = LocationId([9; 16]);
        let locs = [loc(1), loc(2)];
        let clause = |s| vec![ReplicaRequirementClause::n_of(1, s)];
        let codes = |p: &Policy, f: Option<&Selector>| -> Vec<&'static str> {
            warnings(p, f, &locs).into_iter().map(|w| w.code).collect()
        };
        let mut p = Policy::new(clause(Selector::named([locs[0].id, gone])));
        assert_eq!(codes(&p, None), ["named_location_removed"]);
        // 都移除了：写入会失败，也说出来。
        p.durable_requirement = clause(Selector::named([gone]));
        assert_eq!(
            codes(&p, None),
            ["named_location_removed", "min_copies_unreachable"]
        );
        p.durable_requirement = clause(Selector::any());
        p.read_cache = Some(CacheRequirement {
            clauses: clause(Selector::named([gone])),
            ttl: std::time::Duration::from_secs(1),
        });
        assert_eq!(codes(&p, None), ["named_location_removed"]);
        p.read_cache = None;
        let partly = Selector::named([locs[1].id, gone]);
        assert_eq!(codes(&p, Some(&partly)), ["named_location_removed"]);
        let all_gone = Selector::named([gone]);
        assert_eq!(codes(&p, Some(&all_gone)), ["fallback_no_match"]);
        assert!(
            !warnings(&p, Some(&all_gone), &locs)[0]
                .text
                .contains("标签")
        );
    }

    #[test]
    fn the_fallback_is_saved_with_the_settings_and_their_version() {
        let meta = Meta::open_memory().unwrap();
        let (base, config) = snapshot(&meta).unwrap();
        let spare = Selector::tag("spare", "y");
        assert_eq!(fallback(&meta).unwrap(), None);
        commit(&meta, &base, &config, Some(Some(&spare))).unwrap();
        assert_eq!(fallback(&meta).unwrap(), Some(spare.clone()));
        let said = || describe(&meta, &LocationNames::default()).unwrap();
        assert!(said().ends_with("备用存储位置 spare=y"));
        // 它不属于策略。
        assert_eq!(get(&meta).unwrap(), Policy::single_copy_anywhere());
        assert!(
            crate::data::full_reconcile_requested(&meta)
                .unwrap()
                .is_some()
        );
        // 只改了备用存储位置也算改动：拿着之前的版本号再保存被拒绝。
        assert!(commit(&meta, &base, &config, Some(None)).is_err());
        assert_eq!(fallback(&meta).unwrap(), Some(spare));
        let (now, _) = snapshot(&meta).unwrap();
        assert!(
            commit(&meta, &now, &config, Some(Some(&Selector::any()))).is_err(),
            "没有“所有存储位置”的写法"
        );
        commit(&meta, &now, &config, Some(None)).unwrap();
        assert_eq!(fallback(&meta).unwrap(), None);
        assert!(said().ends_with("备用存储位置 不用"));
    }

    #[test]
    fn saving_points_out_what_the_fallback_locations_change() {
        let three = [
            loc(1).tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b").tag("spare", "y"),
        ];
        let spare = Selector::tag("spare", "y");
        let codes = |p: &Policy, f: Option<&Selector>| -> Vec<&'static str> {
            warnings(p, f, &three).into_iter().map(|w| w.code).collect()
        };
        // 预期位置一份（只在 a 盘上）、保底两份按盘计：没有备用存储位置时写入会失败；
        // 有了就靠它补，副本会一直留在那里。
        let mut p = {
            let mut p = plain(1, 2);
            p.min_copies = p.min_copies.counted_by("disk");
            p
        };
        p.durable_requirement[0].selector = Selector::tag("disk", "a");
        assert_eq!(codes(&p, None), vec!["min_copies_unreachable"]);
        assert_eq!(codes(&p, Some(&spare)), vec!["min_copies_needs_fallback"]);
        let w = warnings(&p, Some(&spare), &three);
        assert!(
            w[0].text.contains("一直留在备用存储位置上"),
            "{}",
            w[0].text
        );
        // 备用存储位置和预期位置在同一块盘上：算不上多一份，仍会失败。
        let same_disk = Selector::tag("disk", "a");
        assert_eq!(codes(&p, Some(&same_disk)), vec!["min_copies_unreachable"]);
        assert!(
            warnings(&p, Some(&same_disk), &three)[0]
                .text
                .contains("再加上备用存储位置最多只凑得出 1 份")
        );
        // 备用存储位置离线不算矛盾：按配置算。
        let mut down = three.clone();
        down[2].observed = crate::placement::ObservedState::Offline;
        assert_eq!(
            warnings(&p, Some(&spare), &down)
                .into_iter()
                .map(|w| w.code)
                .collect::<Vec<_>>(),
            vec!["min_copies_needs_fallback"]
        );
        // 选择器没有匹配任何存储位置：多半写错了。
        let typo = Selector::tag("spare", "yes");
        assert_eq!(
            codes(&p, Some(&typo)),
            vec!["fallback_no_match", "min_copies_unreachable"]
        );
        // 预期位置自己就够：备用存储位置用不上，不提示。
        assert!(codes(&plain(1, 1), Some(&spare)).is_empty());
    }

    #[test]
    fn saving_points_out_a_concurrent_count_below_what_min_copies_needs() {
        let three = [loc(1), loc(2), loc(3)];
        let p = {
            let mut p = plain(3, 2);
            p.write.concurrent_copies = Count::N(1);
            p
        };
        let w = warnings(&p, None, &three);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].code, "concurrent_copies_raised");
        assert!(
            w[0].text.contains("同时写 1 份") && w[0].text.contains("会多写 1 份"),
            "{}",
            w[0].text
        );
        // 份数够了就不提示。
        let p = {
            let mut p = plain(3, 2);
            p.write.concurrent_copies = Count::N(2);
            p
        };
        assert!(codes(&p, &three).is_empty());
        // 写缓存所在的存储位置也被预期位置选中：那一份直接写成持久副本，提示里说的仍是填的份数。
        let two = [loc(1).tag("tier", "ssd"), loc(2)];
        let p = cached(2, 2, Count::N(0));
        let w = warnings(&p, None, &two);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].text.contains("同时写 0 份") && w[0].text.contains("会多写 1 份"),
            "{}",
            w[0].text
        );
    }

    #[test]
    fn saving_points_out_reliance_on_the_write_cache() {
        let locs = [loc(1), loc(2), loc(3).tag("tier", "ssd")];
        // 只写写缓存、保底一份：有持久性窗口。
        let p = cached(1, 1, Count::N(0));
        assert_eq!(codes(&p, &locs), vec!["durability_window"]);
        // 保底两份：写缓存一份，还要直接写一份持久副本；不再有窗口。
        let p = cached(2, 2, Count::N(0));
        assert_eq!(codes(&p, &locs), vec!["concurrent_copies_raised"]);
        // 预期位置只有一份、保底两份：靠写缓存的副本补足，它会一直留着。
        let p = cached(1, 2, Count::All);
        assert_eq!(codes(&p, &locs), vec!["min_copies_needs_cache"]);
    }
}
