//! 改动放置设置之前的预览：哪些文件的策略会变，调和之后预计要复制、回收多少数据，从哪里到
//! 哪里，目标空间够不够，持久副本会不会变少，新的设置有什么矛盾。
//!
//! 按现在的副本和存储位置，对策略变了的文件的每个 object 分别按改动前后的设置预测现在调和会做
//! 什么（和调和器同一套判断，见 [`crate::data::forecast`]），只算两次预测的差别：改动前就该做、
//! 还没做完的事不算在这次改动上；改动前因为要求凑不满而留着、改动后会被移除的副本算在内。
//! 现在因为有存储位置读不到、恢复保护还没结束而留着、以后才移除的副本另外说（[`Later`]）。
//! 是估计：调和时存储位置的状态可能已经不同。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::params;

use crate::confirm_window::Recent;
use crate::data::forecast::{Forecast, RoomViews, forecast};
use crate::data::{BlobId, DataError, replicas_judged};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, ObservedState, Policy, Selector, Tags};
use crate::policy_store::{self, ConfigChange, PolicyConfig};
use crate::storage::{LocationId, ObjectId};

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

/// 持久副本会变少的文件：多少个，以及调和之后真正留下的份数从几份到几份（各文件不同时取最
/// 常见的）。为保底份数留下的、放在备用存储位置上的也算留下的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fewer {
    pub files: usize,
    pub from: usize,
    pub to: usize,
}

/// 现在留着、以后才会移除的多余副本：多少字节，在等哪些存储位置上线、是不是在等恢复保护结束。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Later {
    pub bytes: u64,
    pub waiting: Vec<String>,
    pub on_hold: bool,
}

impl Later {
    /// 给人看的一句话。
    pub fn text(&self) -> String {
        let mut until = Vec::new();
        if !self.waiting.is_empty() {
            until.push(format!("{} 上线", self.waiting.join("、")));
        }
        if self.on_hold {
            until.push("恢复保护结束".into());
        }
        format!(
            "另有 {} 字节多余的副本现在先留着，等{}之后会回收",
            self.bytes,
            until.join("、")
        )
    }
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
    /// 不在 `reclaim_bytes` 和 `fewer` 里。
    pub later: Option<Later>,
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
        if let Some(l) = &self.later {
            out.push(l.text());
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
    let old_fallback = policy_store::fallback(meta)?;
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
        let old = Situation {
            locations,
            fallback: old_fallback.as_ref(),
        };
        let new = Situation {
            locations,
            fallback,
        };
        let (mut out, mut new_policies) = estimate(c, &old, &new, &changed, crate::util::now_ms())?;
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
    let ids = touched.flat_map(|r| r.clauses.iter().flat_map(|c| c.selector.named_ids()));
    unwritable(&ids.collect(), locations)
}

/// `ids` 里现在放不了新副本的存储位置，各一句话。
fn unwritable(ids: &BTreeSet<LocationId>, locations: &[LocationInfo]) -> Vec<String> {
    locations
        .iter()
        .filter(|l| ids.contains(&l.id))
        .filter_map(|l| {
            let state = if l.desired == DesiredState::Pending {
                return Some(format!(
                    "点名的存储位置 {} 还没有启用：不往那里放副本，条目里也不算它。",
                    l.name
                ));
            } else if l.desired == DesiredState::Drained {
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
                "点名的存储位置 {} 现在{state}：能写之前不会往那里放副本，估算的复制不含它。",
                l.name
            ))
        })
        .collect()
}

/// 同样的存储位置，离线、下线的都读得到之后的视图。下线的当作只读：读得到，但不往那里放。
pub(crate) fn reachable(locations: &[LocationInfo]) -> Vec<LocationInfo> {
    locations
        .iter()
        .cloned()
        .map(|mut l| {
            l.observed = ObservedState::Online;
            if l.desired == DesiredState::Offline {
                l.desired = DesiredState::ReadOnly;
            }
            l
        })
        .collect()
}

/// 预测时假定的情形：存储位置视图和备用存储位置。策略按 blob 另给。
#[derive(Clone, Copy)]
pub(crate) struct Situation<'a> {
    pub locations: &'a [LocationInfo],
    pub fallback: Option<&'a Selector>,
}

/// 一批 blob（blob，有没有文件，之前的策略，之后的策略）从情形 `before` 变成 `after`，调和之后
/// 预计的复制、回收、去向、空间和持久副本的变化；还返回出现过的新策略（去重），给
/// [`conflicts`] 用。`now` 是现在的时间（毫秒），看哪些副本最近核对过。
pub(crate) fn estimate(
    c: &rusqlite::Connection,
    before: &Situation<'_>,
    after: &Situation<'_>,
    changed: &[(BlobId, bool, Policy, Policy)],
    now: u64,
) -> Result<(Preview, Vec<Policy>), DataError> {
    let recent = Recent::at(c, now)?;
    let on_hold = crate::recovery::on_hold(c)?;
    let locations = after.locations;
    let mut now = (
        RoomViews::new(before.locations),
        RoomViews::new(after.locations),
    );
    // 都读得到、恢复保护也结束了的情形：和现在的差别是现在留着、以后才移除的。
    let reached = (reachable(before.locations), reachable(after.locations));
    let mut later = (RoomViews::new(&reached.0), RoomViews::new(&reached.1));
    let may_wait =
        on_hold || (&reached.0[..], &reached.1[..]) != (before.locations, after.locations);
    let mut later_bytes = 0;
    let mut waiting: BTreeSet<LocationId> = BTreeSet::new();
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
            let object = ObjectId(crate::data::to16(object)?);
            let replicas = replicas_judged(c, object, Some(&recent))?;
            let predict = |views: &mut (RoomViews<'_>, RoomViews<'_>), size, on_hold| {
                (
                    forecast(&old, before.fallback, views.0.get(size), &replicas, on_hold),
                    forecast(&new, after.fallback, views.1.get(size), &replicas, on_hold),
                )
            };
            let new_in = |(old, new): &(Forecast, Forecast)| -> Vec<LocationId> {
                let more = new.copy.iter().filter(|l| !old.copy.contains(l));
                more.copied().collect()
            };
            let both = predict(&mut now, size, on_hold);
            let mut durable = replicas.durable();
            durable.sort();
            let from = durable
                .iter()
                .find(|l| locations.iter().any(|x| x.id == **l && x.available()))
                .copied();
            let copied = new_in(&both);
            for &to in &copied {
                *routes.entry((from, to)).or_default() += size;
                out.copy_bytes += size;
            }
            // 目标还有空间、只是放不下这一个 object 时调和不往那里放，也要说空间不够：要放多少按
            // 不看 object 大小的规划算。
            let wanted = if now.0.tight(size) || now.1.tight(size) {
                new_in(&predict(&mut now, 0, on_hold))
            } else {
                copied
            };
            for to in wanted {
                *need.entry(to).or_default() += size;
            }
            if may_wait {
                let (old, new) = predict(&mut later, size, false);
                let kept = new
                    .remove
                    .iter()
                    .filter(|l| !old.remove.contains(l) && !both.1.remove.contains(l))
                    .count() as u64;
                if kept > 0 {
                    later_bytes += kept * size;
                    // 有这个 object 的副本、或者要往那里复制，现在却读不到的。
                    let involved = |id: &LocationId| {
                        replicas.counted.iter().any(|r| r.loc == *id) || new.copy.contains(id)
                    };
                    waiting.extend(
                        locations
                            .iter()
                            .filter(|l| !l.available() && involved(&l.id))
                            .map(|l| l.id),
                    );
                }
            }
            let (old, new) = both;
            for l in new.remove.iter().filter(|l| !old.remove.contains(l)) {
                *reclaim.entry(*l).or_default() += size;
                out.reclaim_bytes += size;
            }
            let (a, b) = (old.remain.len(), new.remain.len());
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
    if later_bytes > 0 {
        out.later = Some(Later {
            bytes: later_bytes,
            waiting: waiting.iter().map(&name).collect(),
            on_hold,
        });
    }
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
                let hint = policy_store::pending_hint([&clause.selector], locations);
                let text = format!(
                    "预期位置的条目“{}”按现在的存储位置凑不满：要 {} 份，只凑得出 {} 份{}{hint}",
                    policy_store::clause_text(clause, &locations.into()),
                    cp.needed,
                    if cp.no_match { 0 } else { cp.assigned },
                    if hint.is_empty() { "" } else { "。" }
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
    // 新的策略点名的存储位置：预期位置和两种缓存。
    let mut named: BTreeSet<LocationId> = BTreeSet::new();
    for (blob, before, after) in files {
        let (old, new) = (policy(before)?, policy(after)?);
        if old == new {
            continue;
        }
        count += 1;
        let caches = [&new.read_cache, &new.write.cache].into_iter().flatten();
        let clauses = caches.flat_map(|c| &c.clauses);
        for clause in new.expected_placement.iter().chain(clauses) {
            named.extend(clause.selector.named_ids());
        }
        if let Some(b) = blob {
            changed.push((*b, true, old, new));
        }
    }
    meta.with(|c| {
        // 设置和存储位置都不变，变的是文件的标签。
        let now = Situation {
            locations,
            fallback,
        };
        let (mut out, policies) = estimate(c, &now, &now, &changed, crate::util::now_ms())?;
        out.files = count;
        conflicts(&mut out, &policies, locations, fallback);
        out.conflicts.extend(unwritable(&named, locations));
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
    meta.read(|c| {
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
