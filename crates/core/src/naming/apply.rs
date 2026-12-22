//! 对已有文件应用新文件规则：对一个目录下已有的普通文件按规则算一遍（取法与新建文件时相同），
//! 先列出改动（[`ApplyPlan`]），用户挑选之后逐个文件执行。执行时对每个文件重新算一遍，结果与
//! 确认时列出的不同就跳过，不做用户没有看过的改动。

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{Connection, params};

use super::rules::{self, RuleId, RuleLine, RuleResult};
use super::{Fs, FsError, Ino, Kind, ROOT, require};
use crate::clock::Timestamp;
use crate::data::BlobId;
use crate::placement::Tags;

/// 改动的几组。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ApplyGroup {
    /// 补上文件还没有的键（包括用户删掉过的规则标签）。
    Add,
    /// 改写类别是规则、值与规则给的不同的标签。
    Rewrite,
    /// 去掉类别是规则、规则已不再给出的标签（打它的规则已被删除的不算）。
    Remove,
    /// 覆盖非规则的标签：键已经有，类别是非规则，值与规则给的不同。
    Overwrite,
    /// 有几个硬链接、各条路径按规则算出的标签不一致的文件：改动按这个目录下的那条路径算，
    /// 只含补上、改写和去掉。
    Links,
}

impl ApplyGroup {
    pub const ALL: [ApplyGroup; 5] = [
        ApplyGroup::Add,
        ApplyGroup::Rewrite,
        ApplyGroup::Remove,
        ApplyGroup::Overwrite,
        ApplyGroup::Links,
    ];

    pub fn code(self) -> &'static str {
        match self {
            ApplyGroup::Add => "add",
            ApplyGroup::Rewrite => "rewrite",
            ApplyGroup::Remove => "remove",
            ApplyGroup::Overwrite => "overwrite",
            ApplyGroup::Links => "links",
        }
    }

    pub fn parse(s: &str) -> Option<ApplyGroup> {
        Self::ALL.into_iter().find(|g| g.code() == s)
    }

    pub fn label(self) -> &'static str {
        match self {
            ApplyGroup::Add => "补上没有的标签",
            ApplyGroup::Rewrite => "改写规则打的标签",
            ApplyGroup::Remove => "去掉规则不再给出的标签",
            ApplyGroup::Overwrite => "覆盖非规则的标签",
            ApplyGroup::Links => "硬链接的各条路径算出的不同",
        }
    }

    /// 默认选中：前三组。
    pub fn default_on(self) -> bool {
        matches!(
            self,
            ApplyGroup::Add | ApplyGroup::Rewrite | ApplyGroup::Remove
        )
    }
}

/// 一个键的改动。`from` 为空：原来没有；`to` 为空：去掉。
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TagChange {
    pub key: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

impl TagChange {
    /// 写给人看：`类型：无 → 原始录像`。
    pub fn text(&self) -> String {
        let show = |v: &Option<String>| match v.as_deref() {
            None => "无".to_string(),
            Some("") => "（空）".to_string(),
            Some(v) => v.to_string(),
        };
        format!("{}：{} → {}", self.key, show(&self.from), show(&self.to))
    }
}

/// 一个文件在一组里的改动。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyItem {
    pub ino: Ino,
    /// 文件相对于应用的目录的路径（有几条时取这个目录下最小的那条）。
    pub path: String,
    pub group: ApplyGroup,
    pub changes: Vec<TagChange>,
}

impl ApplyItem {
    /// 所在的子目录，相对于应用的目录；空串是这个目录本身。
    pub fn dir(&self) -> &str {
        self.path.rsplit_once('/').map_or("", |(d, _)| d)
    }

    /// 文件名。
    pub fn name(&self) -> &str {
        self.path.rsplit_once('/').map_or(&self.path, |(_, n)| n)
    }
}

/// 列出的改动。
#[derive(Clone, Debug)]
pub struct ApplyPlan {
    pub dir: Ino,
    /// 应用的目录的路径（算的时候）。
    pub dir_path: String,
    pub computed_at: Timestamp,
    /// 这个目录下的普通文件数（有几个名字的算一个；正在上传的不算）。
    pub file_total: usize,
    /// 按组、路径排序。
    pub items: Vec<ApplyItem>,
    /// 正在上传、没有算的文件（相对于应用的目录的路径，用上传完的名字），按路径排序。上传在
    /// 建临时文件时已经按上传完的名字打了规则标签；按临时名字算会把它们当成规则不再给出的去掉。
    pub uploading: Vec<String>,
    /// 有改动的文件算的时候的标签和 blob：估算放置的影响用。
    pub(crate) before: HashMap<Ino, (Option<BlobId>, Tags)>,
}

/// 用户的挑选：按组、按子目录、按文件，后者优先；没有提到的按组的默认。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub groups: Vec<(ApplyGroup, bool)>,
    pub dirs: Vec<(ApplyGroup, String, bool)>,
    pub files: Vec<(ApplyGroup, Ino, bool)>,
}

impl Selection {
    pub fn selects(&self, item: &ApplyItem) -> bool {
        if let Some((_, _, on)) = self
            .files
            .iter()
            .rfind(|(g, i, _)| *g == item.group && *i == item.ino)
        {
            return *on;
        }
        if let Some((_, _, on)) = self
            .dirs
            .iter()
            .rfind(|(g, d, _)| *g == item.group && d == item.dir())
        {
            return *on;
        }
        self.groups
            .iter()
            .rfind(|(g, _)| *g == item.group)
            .map_or(item.group.default_on(), |(_, on)| *on)
    }
}

/// 一个文件执行之后怎样。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// 改了。
    Applied,
    /// 重新算出的改动和确认时列出的不同，跳过了。
    Changed,
    /// 文件已经不在这个目录下（删除或移走了），跳过了。
    Gone,
}

/// 一次执行的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyReport {
    /// 应用的目录。
    pub dir: String,
    pub applied: usize,
    /// 跳过的文件（相对于应用的目录的路径）：重新算出的改动和确认时的不同。
    pub changed: Vec<String>,
    /// 跳过的文件：已经不在这个目录下。
    pub gone: Vec<String>,
    pub cancelled: bool,
}

impl ApplyReport {
    /// 列出跳过的文件时最多列几个。
    const LISTED: usize = 20;

    pub fn message(&self) -> String {
        let list = |v: &[String]| {
            let mut s = v
                .iter()
                .take(Self::LISTED)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("、");
            if v.len() > Self::LISTED {
                s.push_str(&format!(" 等 {} 个", v.len()));
            }
            s
        };
        let mut out = format!(
            "{}对 {} 应用新文件规则：改了 {} 个文件的标签",
            if self.cancelled { "已取消，" } else { "" },
            self.dir,
            self.applied
        );
        if !self.changed.is_empty() {
            out.push_str(&format!(
                "；跳过 {} 个，规则或标签在确认之后变了、算出的改动和确认时的不同：{}",
                self.changed.len(),
                list(&self.changed)
            ));
        }
        if !self.gone.is_empty() {
            out.push_str(&format!(
                "；跳过 {} 个，已经删除或移出了这个目录：{}",
                self.gone.len(),
                list(&self.gone)
            ));
        }
        out
    }
}

/// 一个文件选中的各组和确认时列出的改动。
type Confirmed = Vec<(ApplyGroup, Vec<TagChange>)>;

/// 一个文件现在的一条标签：值、是不是规则打的、打它的规则还在不在（已删除的是 `None`）。
struct Current {
    value: String,
    by_rule: bool,
    rule: Option<RuleId>,
}

/// 算的时候反复用到的：目录相对于应用的目录的路径（不在下面的是 `None`）、各目录的规则。
struct Walk {
    rel: HashMap<Ino, Option<String>>,
    chains: HashMap<Ino, Vec<(RuleId, Vec<RuleLine>)>>,
}

impl Walk {
    fn new(top: Ino) -> Self {
        let mut rel = HashMap::new();
        rel.insert(top, Some(String::new()));
        Walk {
            rel,
            chains: HashMap::new(),
        }
    }

    /// 目录 `dir` 相对于应用的目录的路径；不在它下面时是 `None`。
    fn rel(&mut self, c: &Connection, dir: Ino) -> Result<Option<String>, FsError> {
        if let Some(r) = self.rel.get(&dir) {
            return Ok(r.clone());
        }
        let r = if dir == ROOT {
            None
        } else {
            let up: Option<(i64, String)> = c
                .prepare_cached("SELECT parent, name FROM dentry WHERE ino=?1 LIMIT 1")?
                .query_row(params![dir as i64], |r| Ok((r.get(0)?, r.get(1)?)))
                .ok();
            match up {
                Some((p, name)) if p as Ino != dir => self.rel(c, p as Ino)?.map(|p| {
                    if p.is_empty() {
                        name
                    } else {
                        format!("{p}/{name}")
                    }
                }),
                _ => None,
            }
        };
        self.rel.insert(dir, r.clone());
        Ok(r)
    }

    fn result(&mut self, c: &Connection, dir: Ino, name: &str) -> Result<RuleResult, FsError> {
        if let std::collections::hash_map::Entry::Vacant(e) = self.chains.entry(dir) {
            e.insert(rules::chain(c, dir)?);
        }
        Ok(rules::evaluate(&self.chains[&dir], name))
    }
}

/// 一个文件按规则算出的改动：用这个目录下的哪条路径算的，各组的改动（没有改动的组不列），
/// 和按规则应当写下的值。文件不在这个目录下时是 `None`。
struct FileResult {
    path: String,
    groups: Vec<(ApplyGroup, Vec<TagChange>)>,
    wanted: RuleResult,
}

fn file_result(c: &Connection, walk: &mut Walk, ino: Ino) -> Result<Option<FileResult>, FsError> {
    let links: Vec<(i64, String)> = c
        .prepare_cached("SELECT parent, name FROM dentry WHERE ino=?1")?
        .query_map(params![ino as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut under: Option<(String, Ino, String)> = None;
    for (parent, name) in &links {
        if let Some(rel) = walk.rel(c, *parent as Ino)? {
            let path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if under.as_ref().is_none_or(|(p, _, _)| path < *p) {
                under = Some((path, *parent as Ino, name.clone()));
            }
        }
    }
    let Some((path, parent, name)) = under else {
        return Ok(None);
    };
    let wanted = walk.result(c, parent, &name)?;
    let values = |r: &RuleResult| -> BTreeMap<String, String> {
        r.iter().map(|(k, (v, _))| (k.clone(), v.clone())).collect()
    };
    let mut disagree = false;
    if links.len() > 1 {
        let mine = values(&wanted);
        for (p, n) in &links {
            if values(&walk.result(c, *p as Ino, n)?) != mine {
                disagree = true;
                break;
            }
        }
    }
    let current: BTreeMap<String, Current> = c
        .prepare_cached("SELECT key, value, by_rule, rule_id FROM file_tag WHERE ino=?1")?
        .query_map(params![ino as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Current {
                    value: r.get(1)?,
                    by_rule: r.get(2)?,
                    rule: r.get(3)?,
                },
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut groups: BTreeMap<ApplyGroup, Vec<TagChange>> = BTreeMap::new();
    for (k, (v, _)) in &wanted {
        let group = match current.get(k) {
            None => ApplyGroup::Add,
            Some(cur) if cur.value == *v => continue,
            Some(cur) if cur.by_rule => ApplyGroup::Rewrite,
            Some(_) => ApplyGroup::Overwrite,
        };
        groups.entry(group).or_default().push(TagChange {
            key: k.clone(),
            from: current.get(k).map(|c| c.value.clone()),
            to: Some(v.clone()),
        });
    }
    for (k, cur) in &current {
        if cur.by_rule && cur.rule.is_some() && !wanted.contains_key(k) {
            groups
                .entry(ApplyGroup::Remove)
                .or_default()
                .push(TagChange {
                    key: k.clone(),
                    from: Some(cur.value.clone()),
                    to: None,
                });
        }
    }
    let mut groups: Vec<(ApplyGroup, Vec<TagChange>)> = groups.into_iter().collect();
    if disagree {
        let mut all: Vec<TagChange> = groups
            .into_iter()
            .filter(|(g, _)| *g != ApplyGroup::Overwrite)
            .flat_map(|(_, c)| c)
            .collect();
        all.sort();
        groups = if all.is_empty() {
            Vec::new()
        } else {
            vec![(ApplyGroup::Links, all)]
        };
    }
    for (_, c) in &mut groups {
        c.sort();
    }
    Ok(Some(FileResult {
        path,
        groups,
        wanted,
    }))
}

fn tags_and_blob(c: &Connection, ino: Ino) -> Result<(Option<BlobId>, Tags), FsError> {
    let node = require(c, ino)?;
    let mut tags = Tags::new();
    let mut st = c.prepare_cached("SELECT key, value FROM file_tag WHERE ino=?1")?;
    for row in st.query_map(params![ino as i64], |r| Ok((r.get(0)?, r.get(1)?)))? {
        let (k, v) = row?;
        tags.insert(k, v);
    }
    Ok((node.blob, tags))
}

impl ApplyPlan {
    /// 按挑选执行之后各文件的标签：（blob，之前的标签，之后的标签），只列有改动的文件。
    pub fn tag_changes(&self, sel: &Selection) -> Vec<(Option<BlobId>, Tags, Tags)> {
        let mut after: BTreeMap<Ino, Tags> = BTreeMap::new();
        for item in self.items.iter().filter(|i| sel.selects(i)) {
            let Some((_, before)) = self.before.get(&item.ino) else {
                continue;
            };
            let tags = after.entry(item.ino).or_insert_with(|| before.clone());
            for ch in &item.changes {
                match &ch.to {
                    Some(v) => tags.insert(ch.key.clone(), v.clone()),
                    None => tags.remove(&ch.key),
                };
            }
        }
        after
            .into_iter()
            .map(|(ino, tags)| {
                let (blob, before) = self.before[&ino].clone();
                (blob, before, tags)
            })
            .collect()
    }

    /// 挑选出的文件（按路径）和各自选中的组的改动。
    fn chosen(&self, sel: &Selection) -> Vec<(Ino, String, Confirmed)> {
        let mut by_ino: BTreeMap<Ino, (String, Confirmed)> = BTreeMap::new();
        for item in self.items.iter().filter(|i| sel.selects(i)) {
            by_ino
                .entry(item.ino)
                .or_insert_with(|| (item.path.clone(), Vec::new()))
                .1
                .push((item.group, item.changes.clone()));
        }
        let mut out: Vec<_> = by_ino
            .into_iter()
            .map(|(ino, (path, groups))| (ino, path, groups))
            .collect();
        out.sort_by(|a, b| a.1.cmp(&b.1));
        out
    }
}

impl Fs {
    /// 列出对目录 `dir` 下已有的普通文件按规则算一遍会有哪些改动。只读。
    pub fn plan_apply_rules(&self, dir: Ino) -> Result<ApplyPlan, FsError> {
        let now = self.now();
        self.read_conn(|c| {
            let top = require(c, dir)?;
            if top.kind != Kind::Dir {
                return Err(FsError::NotDir);
            }
            let dir_path = rules::dir_path(c, dir)?.ok_or(FsError::NotFound)?;
            let mut walk = Walk::new(dir);
            let mut seen: HashSet<Ino> = HashSet::new();
            let mut items = Vec::new();
            let mut before = HashMap::new();
            let mut file_total = 0usize;
            let mut uploading = Vec::new();
            let uploads = self.uploads.lock().unwrap().clone();
            let mut stack = vec![dir];
            while let Some(d) = stack.pop() {
                let children: Vec<(i64, i64)> = c
                    .prepare_cached(
                        "SELECT d.ino, i.kind FROM dentry d JOIN inode i ON i.ino = d.ino
                         WHERE d.parent=?1",
                    )?
                    .query_map(params![d as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                for (ino, kind) in children {
                    let ino = ino as Ino;
                    if Kind::from_code(kind)? == Kind::Dir {
                        stack.push(ino);
                        continue;
                    }
                    if Kind::from_code(kind)? != Kind::File || !seen.insert(ino) {
                        continue;
                    }
                    if let Some((parent, name)) = uploads.get(&ino) {
                        if let Some(rel) = walk.rel(c, *parent)? {
                            uploading.push(if rel.is_empty() {
                                name.clone()
                            } else {
                                format!("{rel}/{name}")
                            });
                        }
                        continue;
                    }
                    file_total += 1;
                    let Some(r) = file_result(c, &mut walk, ino)? else {
                        continue;
                    };
                    if r.groups.is_empty() {
                        continue;
                    }
                    before.insert(ino, tags_and_blob(c, ino)?);
                    for (group, changes) in r.groups {
                        items.push(ApplyItem {
                            ino,
                            path: r.path.clone(),
                            group,
                            changes,
                        });
                    }
                }
            }
            items.sort_by(|a, b| a.group.cmp(&b.group).then_with(|| a.path.cmp(&b.path)));
            uploading.sort();
            Ok(ApplyPlan {
                dir,
                dir_path,
                computed_at: now,
                file_total,
                items,
                uploading,
                before,
            })
        })
    }

    /// 对一个文件执行确认过的改动（`confirmed` 是选中的各组和确认时列出的改动）：在一个事务里
    /// 重新算一遍，选中的任何一组算出的改动和确认时的不同就整个文件跳过。
    pub fn apply_rules_to_file(
        &self,
        dir: Ino,
        ino: Ino,
        confirmed: &[(ApplyGroup, Vec<TagChange>)],
    ) -> Result<ApplyOutcome, FsError> {
        let now = self.now();
        let (outcome, blob) = self.txn(|tx| {
            if rusqlite::OptionalExtension::optional(tx.query_row(
                "SELECT 1 FROM inode WHERE ino=?1 AND nlink > 0",
                params![ino as i64],
                |_| Ok(()),
            ))?
            .is_none()
            {
                return Ok((ApplyOutcome::Gone, None));
            }
            let mut walk = Walk::new(dir);
            let Some(r) = file_result(tx, &mut walk, ino)? else {
                return Ok((ApplyOutcome::Gone, None));
            };
            for (group, changes) in confirmed {
                let now_changes = r
                    .groups
                    .iter()
                    .find(|(g, _)| g == group)
                    .map_or(&[][..], |(_, c)| c.as_slice());
                if now_changes != changes.as_slice() {
                    return Ok((ApplyOutcome::Changed, None));
                }
            }
            let mut changed = false;
            for (_, changes) in confirmed {
                for ch in changes {
                    match &ch.to {
                        Some(v) => {
                            let rule =
                                r.wanted.get(&ch.key).map(|(_, id)| *id).ok_or_else(|| {
                                    FsError::Meta("规则算出的标签里没有要写的键".into())
                                })?;
                            rules::write_rule_tag(tx, ino, &ch.key, v, rule, now)?;
                        }
                        None => {
                            tx.execute(
                                "DELETE FROM file_tag WHERE ino=?1 AND key=?2",
                                params![ino as i64, ch.key],
                            )?;
                        }
                    }
                    changed = true;
                }
            }
            let node = require(tx, ino)?;
            if changed {
                tx.execute(
                    "UPDATE inode SET ctime=?1 WHERE ino=?2",
                    params![now.0 as i64, ino as i64],
                )?;
            }
            Ok((
                ApplyOutcome::Applied,
                if changed && node.kind == Kind::File {
                    node.blob
                } else {
                    None
                },
            ))
        })?;
        if let Some(b) = blob {
            self.data.invalidate(&[b]);
        }
        Ok(outcome)
    }

    /// 按挑选执行之后对放置的影响：和改动设置前的预览用同一套估算，按数据层现在看到的
    /// 存储位置和现在的设置算。
    pub fn preview_apply(
        &self,
        plan: &ApplyPlan,
        sel: &Selection,
    ) -> Result<crate::policy_preview::Preview, FsError> {
        let config = crate::policy_store::config(&self.meta)?;
        let fallback = crate::policy_store::fallback(&self.meta)?
            .and_then(|s| crate::policy_store::parse_selector(&s).ok());
        Ok(crate::policy_preview::preview_tag_changes(
            &self.meta,
            &self.data.location_view(),
            fallback.as_ref(),
            &config,
            &plan.tag_changes(sel),
        )?)
    }

    /// 按挑选执行一份列出的改动。`progress(已处理, 总数)` 返回假时在两个文件之间停下。
    /// 改了标签的文件交给数据层重新规划。
    pub fn apply_rules(
        &self,
        plan: &ApplyPlan,
        sel: &Selection,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<ApplyReport, FsError> {
        let chosen = plan.chosen(sel);
        let mut report = ApplyReport {
            dir: plan.dir_path.clone(),
            ..ApplyReport::default()
        };
        let total = chosen.len();
        for (done, (ino, path, groups)) in chosen.iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                return Ok(report);
            }
            match self.apply_rules_to_file(plan.dir, *ino, groups)? {
                ApplyOutcome::Applied => report.applied += 1,
                ApplyOutcome::Changed => report.changed.push(path.clone()),
                ApplyOutcome::Gone => report.gone.push(path.clone()),
            }
        }
        progress(total, total);
        Ok(report)
    }
}
