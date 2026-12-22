//! 改动放置设置之前的预览：哪些文件的策略会变，调和之后预计要复制、回收多少数据，从哪里到
//! 哪里，目标空间够不够，持久副本会不会变少，新的设置有什么矛盾。
//!
//! 按现在的副本和存储位置，对策略变了的文件的每个 object 分别按改动前后的策略规划一次，只算
//! 两次规划的差别：改动前就该做、还没做完的事不算在这次改动上。是估计：调和时存储位置的状态
//! 可能已经不同，保底份数不够时多余的副本也会先留着。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::params;

use crate::data::{BlobId, DataError};
use crate::meta::Meta;
use crate::placement::{
    DesiredState, LocationInfo, ObservedState, Policy, Selector, Tags, plan_avoiding,
};
use crate::policy_store::{self, ConfigChange, PolicyConfig};
use crate::storage::LocationId;

/// 一条复制路线：从哪个存储位置（没有可读的持久副本时为空）复制到哪个，多少字节。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub from: Option<String>,
    pub to: String,
    pub bytes: u64,
}

/// 目标空间不够的存储位置：要放多少，还能放多少（未知时为空）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Short {
    pub location: String,
    pub need: u64,
    pub room: Option<u64>,
}

/// 持久副本会变少的文件：多少个，以及按预期位置的份数从几份到几份（各文件不同时取最常见的）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fewer {
    pub files: usize,
    pub from: usize,
    pub to: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Preview {
    /// 策略会变的文件数（有 inode 的普通文件）。
    pub files: usize,
    /// 策略会变的、不属于任何文件的 blob（没有文件时用文件系统级设置）。
    pub orphan_blobs: usize,
    /// 其中有数据（有 object）的文件和没有文件的 blob 一起算出下面的量。
    pub copy_bytes: u64,
    pub routes: Vec<Route>,
    pub reclaim_bytes: u64,
    /// 回收的副本在哪些存储位置上，各多少字节。
    pub reclaim_from: Vec<(String, u64)>,
    pub fewer: Option<Fewer>,
    /// 空的是够（或者不用复制）。
    pub short: Vec<Short>,
    /// 新的设置下能看出的矛盾（每条一句话，去重）。
    pub conflicts: Vec<String>,
}

impl Preview {
    /// 给人看的几句话，不含矛盾（[`Preview::conflicts`]）。
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![if self.files == 0 {
            "没有文件的策略会变".to_string()
        } else {
            format!("{} 个文件的策略会变", self.files)
        }];
        if self.orphan_blobs > 0 {
            out.push(format!(
                "另有 {} 个不属于任何文件的 blob 的策略会变",
                self.orphan_blobs
            ));
        }
        if self.copy_bytes > 0 {
            let routes: Vec<String> = self
                .routes
                .iter()
                .map(|r| {
                    format!(
                        "{} → {} {} 字节",
                        r.from.as_deref().unwrap_or("（没有可读的持久副本）"),
                        r.to,
                        r.bytes
                    )
                })
                .collect();
            out.push(format!(
                "预计复制 {} 字节：{}",
                self.copy_bytes,
                routes.join("；")
            ));
        }
        if self.reclaim_bytes > 0 {
            let from: Vec<String> = self
                .reclaim_from
                .iter()
                .map(|(l, b)| format!("{l} {b} 字节"))
                .collect();
            out.push(format!(
                "预计回收 {} 字节：{}",
                self.reclaim_bytes,
                from.join("；")
            ));
        }
        if let Some(f) = &self.fewer {
            out.push(format!(
                "{} 个文件的持久副本会变少（例如从 {} 份减到 {} 份）",
                f.files, f.from, f.to
            ));
        }
        for s in &self.short {
            out.push(match s.room {
                Some(room) => format!(
                    "存储位置 {} 空间不够：要放 {} 字节，扣掉保留空间还能放 {room} 字节",
                    s.location, s.need
                ),
                None => format!(
                    "存储位置 {} 的可用空间未知，要放 {} 字节",
                    s.location, s.need
                ),
            });
        }
        out
    }
}

/// 预览一次改动：改动不合理时返回和保存时一样的错误。
pub fn preview_change(
    meta: &Meta,
    locations: &[LocationInfo],
    fallback: Option<&Selector>,
    change: &ConfigChange,
) -> Result<Preview, DataError> {
    let before = policy_store::config(meta)?;
    let after = before.apply(change)?;
    preview(meta, locations, fallback, &before, &after)
}

/// 从 `before` 改成 `after` 的预览。`fallback` 是改完之后的备用存储位置。新点名的存储位置已经
/// 不在了时返回和保存时一样的错误。
pub fn preview(
    meta: &Meta,
    locations: &[LocationInfo],
    fallback: Option<&Selector>,
    before: &PolicyConfig,
    after: &PolicyConfig,
) -> Result<Preview, DataError> {
    meta.with(|c| {
        policy_store::check_named_exist(c, before, after)?;
        if let Some(sel) = fallback {
            policy_store::check_fallback_exists(c, sel)?;
        }
        let mut tags: HashMap<i64, Tags> = HashMap::new();
        {
            let mut st = c.prepare("SELECT ino, key, value FROM file_tag")?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (ino, k, v) = row?;
                tags.entry(ino).or_default().insert(k, v);
            }
        }
        // 有数据的 blob，和用它的 inode（没有文件的为空）。
        let mut blobs: Vec<(BlobId, Option<i64>)> = Vec::new();
        {
            let mut st = c.prepare(
                "SELECT b.blob_id, (SELECT i.ino FROM inode i WHERE i.blob_id=b.blob_id
                                    ORDER BY i.ino LIMIT 1)
                 FROM (SELECT DISTINCT blob_id FROM slice) b",
            )?;
            let rows = st.query_map([], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Option<i64>>(1)?))
            })?;
            for row in rows {
                let (b, ino) = row?;
                let b: [u8; 16] = b
                    .try_into()
                    .map_err(|_| DataError::Meta("blob id 长度不对".into()))?;
                blobs.push((BlobId(b), ino));
            }
        }
        // 没有数据的普通文件策略变了也算一个文件，只是不用复制。
        let mut files = 0usize;
        {
            let mut st = c.prepare("SELECT ino FROM inode WHERE blob_id IS NOT NULL")?;
            let rows = st.query_map([], |r| r.get::<_, i64>(0))?;
            let mut resolved: HashMap<Tags, bool> = HashMap::new();
            let empty = Tags::new();
            for row in rows {
                let t = tags.get(&row?).unwrap_or(&empty);
                if changes(before, after, t, &mut resolved)? {
                    files += 1;
                }
            }
        }

        let mut cache: HashMap<Tags, (Policy, Policy)> = HashMap::new();
        let empty = Tags::new();
        let mut changed = Vec::new();
        for (blob, ino) in blobs {
            let t = ino.and_then(|i| tags.get(&i)).unwrap_or(&empty);
            let (old, new) = match cache.get(t) {
                Some(p) => p.clone(),
                None => {
                    let p = (before.resolve(t)?.policy, after.resolve(t)?.policy);
                    cache.insert(t.clone(), p.clone());
                    p
                }
            };
            if old != new {
                changed.push((blob, ino.is_some(), old, new));
            }
        }
        let (mut out, mut new_policies) = estimate(c, locations, &changed)?;
        out.files = files;
        // 文件系统级设置总在用（没有标签的文件、没有文件的 blob），它的矛盾也列出。
        let fs_level = after.fs_level_policy()?;
        if !new_policies.contains(&fs_level) {
            new_policies.push(fs_level);
        }
        conflicts(&mut out, &new_policies, locations, fallback);
        out.conflicts
            .extend(unwritable_named(before, after, locations));
        Ok(out)
    })
}

/// 这次改动点名、现在放不了新副本的存储位置，各一句话：预览按现在的状态估算，不会算上往那里
/// 复制的数据，要说清楚。只看改了条目、或者引用变了的副本要求。
pub fn unwritable_named(
    before: &PolicyConfig,
    after: &PolicyConfig,
    locations: &[LocationInfo],
) -> Vec<String> {
    let touched = after.requirements.iter().filter(|r| {
        let users = after.used_by(r.id);
        let same = before
            .requirement(r.id)
            .is_some_and(|old| old.clauses == r.clauses && before.used_by(r.id) == users);
        !users.is_empty() && !same
    });
    let ids: BTreeSet<LocationId> = touched
        .flat_map(|r| r.clauses.iter().flat_map(|c| c.selector.named_ids()))
        .collect();
    locations
        .iter()
        .filter(|l| ids.contains(&l.id))
        .filter_map(|l| {
            let state = if l.desired == DesiredState::Drained {
                return Some(format!(
                    "点名的存储位置 {} 正在排空：不往那里放副本，条目里也不算它。",
                    l.name
                ));
            } else if l.desired == DesiredState::Offline {
                "已下线"
            } else if l.observed == ObservedState::Offline {
                "离线"
            } else if l.desired == DesiredState::ReadOnly {
                "只读"
            } else if l.reserve_hit() {
                "触到保留空间"
            } else if !l.has_room() {
                "没有空间"
            } else {
                return None;
            };
            Some(format!(
                "点名的存储位置 {} 现在{state}：能写之前不会往那里放副本，上面估算的复制不含它。",
                l.name
            ))
        })
        .collect()
}

/// 一批策略变了的 blob（blob，有没有文件，之前的策略，之后的策略）调和之后预计的复制、回收、
/// 去向、空间和持久副本的变化；还返回出现过的新策略（去重），给 [`conflicts`] 用。
fn estimate(
    c: &rusqlite::Connection,
    locations: &[LocationInfo],
    changed: &[(BlobId, bool, Policy, Policy)],
) -> Result<(Preview, Vec<Policy>), DataError> {
    let names: HashMap<LocationId, &str> =
        locations.iter().map(|l| (l.id, l.name.as_str())).collect();
    let name = |id: &LocationId| {
        names
            .get(id)
            .map_or("（未知的存储位置）", |n| n)
            .to_string()
    };
    let mut out = Preview::default();
    let mut routes: BTreeMap<(Option<LocationId>, LocationId), u64> = BTreeMap::new();
    let mut reclaim: BTreeMap<LocationId, u64> = BTreeMap::new();
    let mut need: BTreeMap<LocationId, u64> = BTreeMap::new();
    // (从几份, 到几份) → 文件数。
    let mut fewer: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut new_policies: Vec<Policy> = Vec::new();
    let mut objects = c.prepare(
        "SELECT DISTINCT s.object_id, o.stored_size FROM slice s
         JOIN object o ON o.object_id=s.object_id WHERE s.blob_id=?1",
    )?;
    let mut replicas = c.prepare(
        "SELECT location_id, expire_at IS NULL, quarantined_at IS NOT NULL FROM replica
         WHERE object_id=?1",
    )?;
    for (blob, has_file, old, new) in changed {
        let (blob, old, new) = (*blob, old.clone(), new.clone());
        if !has_file {
            out.orphan_blobs += 1;
        }
        if !new_policies.contains(&new) {
            new_policies.push(new.clone());
        }
        let list: Vec<(Vec<u8>, i64)> = objects
            .query_map(params![blob.0.to_vec()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut worst: Option<(usize, usize)> = None;
        for (object, size) in list {
            let size = size.max(0) as u64;
            let mut durable = Vec::new();
            let mut avoid = BTreeSet::new();
            let rows = replicas.query_map(params![object], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            })?;
            for row in rows {
                let (loc, is_durable, quarantined) = row?;
                let loc = LocationId(
                    loc.try_into()
                        .map_err(|_| DataError::Meta("存储位置 id 长度不对".into()))?,
                );
                if quarantined {
                    avoid.insert(loc);
                } else if is_durable {
                    durable.push(loc);
                }
            }
            durable.sort();
            let p_old = plan_avoiding(&old, locations, &durable, &avoid);
            let p_new = plan_avoiding(&new, locations, &durable, &avoid);
            let from = durable
                .iter()
                .find(|l| locations.iter().any(|x| x.id == **l && x.available()))
                .copied();
            for to in p_new.add.iter().filter(|l| !p_old.add.contains(l)) {
                *routes.entry((from, *to)).or_default() += size;
                *need.entry(*to).or_default() += size;
                out.copy_bytes += size;
            }
            // 要的份数现在就能分配满才移除多余的副本（和调和一样）：目标还不能写时先留着。
            let removable = p_new.surplus.iter().filter(|_| p_new.full());
            for l in removable.filter(|l| !p_old.surplus.contains(l)) {
                *reclaim.entry(*l).or_default() += size;
                out.reclaim_bytes += size;
            }
            let count = |p: &crate::placement::Plan| p.assigned.iter().map(Vec::len).sum();
            let (a, b): (usize, usize) = (count(&p_old), count(&p_new));
            if b < a && worst.is_none_or(|(x, y)| x - y < a - b) {
                worst = Some((a, b));
            }
        }
        if let Some(pair) = worst
            && *has_file
        {
            *fewer.entry(pair).or_default() += 1;
        }
    }
    out.routes = routes
        .into_iter()
        .map(|((from, to), bytes)| Route {
            from: from.map(|f| name(&f)),
            to: name(&to),
            bytes,
        })
        .collect();
    out.reclaim_from = reclaim.into_iter().map(|(l, b)| (name(&l), b)).collect();
    let total: usize = fewer.values().sum();
    if let Some(((from, to), _)) = fewer.iter().max_by_key(|(_, n)| **n) {
        out.fewer = Some(Fewer {
            files: total,
            from: *from,
            to: *to,
        });
    }
    for (loc, bytes) in need {
        let info = locations.iter().find(|l| l.id == loc);
        let room = info.and_then(|l| l.free.map(|f| f.saturating_sub(l.reserve)));
        if room.is_none_or(|r| r < bytes) {
            out.short.push(Short {
                location: name(&loc),
                need: bytes,
                room,
            });
        }
    }
    Ok((out, new_policies))
}

/// 新的策略下能看出的矛盾：按配置（存储位置都在线、可写）也凑不满的预期位置，以及策略自己的
/// 警告。去重后加进 `out.conflicts`。
fn conflicts(
    out: &mut Preview,
    policies: &[Policy],
    locations: &[LocationInfo],
    fallback: Option<&Selector>,
) {
    let ideal = crate::placement::by_configuration(locations);
    for p in policies {
        let plan = crate::placement::plan(p, &ideal, &[]);
        for (clause, cp) in p.expected_placement.iter().zip(&plan.clauses) {
            if cp.no_match || cp.assigned < cp.needed {
                let text = format!(
                    "预期位置的条目“{}”按现在的存储位置凑不满：要 {} 份，只凑得出 {} 份",
                    policy_store::clause_text(clause, &locations.into()),
                    cp.needed,
                    if cp.no_match { 0 } else { cp.assigned }
                );
                if !out.conflicts.contains(&text) {
                    out.conflicts.push(text);
                }
            }
        }
        for w in policy_store::warnings(p, fallback, locations) {
            if !out.conflicts.contains(&w.text) {
                out.conflicts.push(w.text);
            }
        }
    }
}

/// 改动一批文件的标签（设置不变）的预览：`files` 是（blob，之前的标签，之后的标签）。
/// 只算策略变了的文件；矛盾只列这些文件的新策略的。
pub fn preview_tag_changes(
    meta: &Meta,
    locations: &[LocationInfo],
    fallback: Option<&Selector>,
    config: &PolicyConfig,
    files: &[(Option<BlobId>, Tags, Tags)],
) -> Result<Preview, DataError> {
    let mut memo: HashMap<Tags, Policy> = HashMap::new();
    let mut policy = |t: &Tags| -> Result<Policy, DataError> {
        if let Some(p) = memo.get(t) {
            return Ok(p.clone());
        }
        let p = config.resolve(t)?.policy;
        memo.insert(t.clone(), p.clone());
        Ok(p)
    };
    let mut changed = Vec::new();
    let mut count = 0;
    for (blob, before, after) in files {
        let (old, new) = (policy(before)?, policy(after)?);
        if old == new {
            continue;
        }
        count += 1;
        if let Some(b) = blob {
            changed.push((*b, true, old, new));
        }
    }
    meta.with(|c| {
        let (mut out, policies) = estimate(c, locations, &changed)?;
        out.files = count;
        conflicts(&mut out, &policies, locations, fallback);
        Ok(out)
    })
}

/// 带着这组标签的文件改动前后的策略是否不同。按标签记下结果。
fn changes(
    before: &PolicyConfig,
    after: &PolicyConfig,
    tags: &Tags,
    memo: &mut HashMap<Tags, bool>,
) -> Result<bool, DataError> {
    if let Some(v) = memo.get(tags) {
        return Ok(*v);
    }
    let v = before.resolve(tags)?.policy != after.resolve(tags)?.policy;
    memo.insert(tags.clone(), v);
    Ok(v)
}

/// 每条绑定的条件命中多少个普通文件（不论前面的绑定是否已经给出了各部分），按绑定的顺序；
/// 以及一条绑定都没命中、全部用文件系统级设置的普通文件数。
pub fn binding_hits(meta: &Meta, config: &PolicyConfig) -> Result<(Vec<usize>, usize), DataError> {
    meta.with(|c| {
        let mut tags: HashMap<i64, Tags> = HashMap::new();
        let mut st = c.prepare("SELECT ino FROM inode WHERE blob_id IS NOT NULL")?;
        for row in st.query_map([], |r| r.get::<_, i64>(0))? {
            tags.insert(row?, Tags::new());
        }
        let mut st = c.prepare(
            "SELECT t.ino, t.key, t.value FROM file_tag t
             JOIN inode i ON i.ino=t.ino WHERE i.blob_id IS NOT NULL",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (ino, k, v) = row?;
            tags.entry(ino).or_default().insert(k, v);
        }
        let mut hits = vec![0; config.bindings.len()];
        let mut unmatched = 0;
        for t in tags.values() {
            let mut any = false;
            // 没有标签的文件不参与绑定。
            if !t.is_empty() {
                for (i, b) in config.bindings.iter().enumerate() {
                    if b.matches(t) {
                        hits[i] += 1;
                        any = true;
                    }
                }
            }
            if !any {
                unmatched += 1;
            }
        }
        Ok((hits, unmatched))
    })
}
