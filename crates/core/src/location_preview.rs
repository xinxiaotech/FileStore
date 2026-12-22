//! 改动一个存储位置之前的预览：排空、改标签、启用、强制移除之后，调和预计要复制、移除多少数据，
//! 从哪里到哪里，各目标还放得下多少，哪些副本搬不走、为什么，哪些文件的副本会不够，强制移除会
//! 让哪些数据读不到。不改变任何东西。
//!
//! 对每个 object 分别按改动前后的存储位置视图预测调和会做什么（和调和器同一套判断，见
//! [`crate::data::forecast`]），只说两次预测的差别：改动前就该做、还没做完的事不算在这次改动上。
//! 副本多的时候大多数 object 的策略和副本分布都相同，同样的预测只算一次。几个 object 一起放得下
//! 放不下也算：按调和的先后一个一个地从目标的可用空间里扣掉。
//!
//! 是估计：调和时存储位置的状态、空间可能已经不同；没有刷出的数据不在里面。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::{Condvar, Mutex};

use rusqlite::{Connection, params};

use crate::data::forecast::{Forecast, forecast};
use crate::data::{BlobId, DataError, DataLayer, ObjectReplicas, Replica, to16};
use crate::locations::{LossDigest, LossKind};
use crate::placement::{
    DesiredState, LocationInfo, ObservedState, Policy, ReplicaRequirementClause, Selector, Tags,
    by_configuration, drain_stuck_by_naming, needing_room, plan_avoiding,
};
use crate::policy_preview::{Fewer, Later, reachable};
use crate::policy_store;
use crate::reserve::size_text;
use crate::storage::{LocationId, ObjectId};

/// 对一个存储位置的改动。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocationChange {
    /// 排空；这次排空可不可以用备用存储位置。
    Drain { fallback: bool },
    /// 标签整体换成这些。
    Tags(Tags),
    /// 期望状态改成启用。
    Enable,
    /// 强制移除：这里的副本记录都丢掉。
    Remove,
}

/// 多少份副本（或多少个 object），一共多少字节。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Amount {
    pub count: u64,
    pub bytes: u64,
}

impl Amount {
    fn add(&mut self, bytes: u64) {
        self.count += 1;
        self.bytes += bytes;
    }

    pub fn is_zero(&self) -> bool {
        self.count == 0
    }
}

/// 一条复制路线。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub from: String,
    pub to: String,
    pub amount: Amount,
}

/// 一个要接收副本的存储位置的空间。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub location: String,
    /// 会往这里放的。
    pub placed: Amount,
    /// 现在扣掉保留空间还能放多少字节；未知时为空。
    pub room: Option<u64>,
}

/// 副本为什么搬不走、缺的副本为什么补不上。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Obstacle {
    /// 条目点名了这个存储位置，点名的里面没有别的可选。
    Named,
    /// 符合条件的存储位置本来就不够（或者分散不开），等不来。
    NoMatch,
    /// 能放的存储位置上有这个 object 被隔离的副本，删掉之前那里不放新的。
    Quarantined,
    /// 能放的存储位置放不下：写满、触到保留空间，或者放下之后会低于保留空间。
    NoRoom,
    /// 能放的存储位置离线、下线或者只读。
    Unwritable,
    /// 这个 object 现在一份读得到的副本也没有，复制不了。
    Unreadable,
    /// 份数够，但其中有的在读不到的存储位置上：读得到之前这里的先留着。
    Unreachable,
    /// 有检查发现有问题、暂缓修复的副本：处理完之前不移除别的。
    Held,
    /// 恢复保护期间不移除副本。
    RecoveryHold,
    /// 去掉这份缓存副本就不够保底份数，别处又放不下。
    MinCopies,
}

impl Obstacle {
    /// 接口里的名字。
    pub fn code(self) -> &'static str {
        match self {
            Self::Named => "named",
            Self::NoMatch => "no_match",
            Self::Quarantined => "quarantined",
            Self::NoRoom => "no_room",
            Self::Unwritable => "unwritable",
            Self::Unreadable => "unreadable",
            Self::Unreachable => "unreachable",
            Self::Held => "held",
            Self::RecoveryHold => "recovery_hold",
            Self::MinCopies => "min_copies",
        }
    }
}

/// 搬不走的副本（排空），或者改动之后缺着补不上的（别的改动，一个 object 算一份）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stuck {
    pub why: Obstacle,
    pub amount: Amount,
    /// 和原因有关的存储位置：放不下的、写不了的、读不到的那几个。
    pub at: Vec<String>,
    /// [`Obstacle::Named`] 时是哪些设置。
    pub named_by: Vec<String>,
}

/// 只靠这里的副本的数据：强制移除之后读不到。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Loss {
    pub objects: Amount,
    /// 涉及的文件数。
    pub files: usize,
    /// 其中一些文件的路径，最多 [`LISTED`] 个。
    pub paths: Vec<String>,
    /// 涉及的、不属于任何文件的 blob 数。
    pub orphan_blobs: usize,
    /// 剩下的副本在哪些读不到的存储位置上；真的丢掉的没有。
    pub at: Vec<String>,
}

/// 预览里最多列出几个文件。
pub const LISTED: usize = 20;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocationPreview {
    /// 一共看了几个 object。
    pub checked: usize,
    /// 要复制的副本，和从哪里到哪里。
    pub copy: Amount,
    pub routes: Vec<Route>,
    /// `copy` 里放到备用存储位置上的。
    pub to_fallback: Amount,
    /// 接收副本的存储位置。
    pub targets: Vec<Target>,
    /// 会移除的副本，和在哪里。
    pub reclaim: Amount,
    pub reclaim_from: Vec<(String, Amount)>,
    /// 现在留着、等存储位置上线或恢复保护结束之后才移除的多余副本。排空的存储位置上的不在这里，在
    /// `stuck` 里。
    pub later: Option<Later>,
    /// 排空时：搬不走、留在这里的副本。别的改动：因此缺着、现在补不上的。
    pub stuck: Vec<Stuck>,
    /// 持久副本会变少的文件。
    pub fewer: Option<Fewer>,
    /// 改动之后副本少于策略要求的文件数（改动之前不少）。
    pub files_below_policy: usize,
    /// 改动之后副本少于保底份数的文件数（改动之前不少）。
    pub files_below_min: usize,
    /// 强制移除：别处没有好副本的数据。
    pub lost: Loss,
    /// 强制移除：别处的好副本都在现在读不到的存储位置上的数据。
    pub unreadable: Loss,
    /// 强制移除：现在就没有好的副本、但这里有它们被隔离的副本的数据：移除之后这里的也不再记着。
    pub quarantined: Loss,
    /// 上面三种是哪些 object 的摘要，确认移除时带回去（见 [`crate::locations::remove_confirmed`]）。
    pub loss_digest: LossDigest,
    /// 点名它的设置（排空和强制移除时）。
    pub named_by: Vec<String>,
    /// 启用、改标签之后这个存储位置现在还是放不了新副本的原因：预览按现在的状态估算，不含
    /// 以后能放时往这里的复制。
    pub cannot_write: Option<&'static str>,
    /// 强制移除、而放置设置读不懂时是原因：只有 `lost`、`unreadable`、`quarantined` 是算出来的。
    pub settings_unreadable: Option<String>,
}

impl Stuck {
    /// 给人看的原因。`targets` 里有放不下的存储位置还能放多少。
    pub fn reason(&self, targets: &[Target]) -> String {
        let at = self.at.join("、");
        match self.why {
            Obstacle::Named => format!(
                "点名它的设置（{}）没有别的存储位置可选，换成或加上别的存储位置之后才放得到别处",
                self.named_by.join("、")
            ),
            Obstacle::NoMatch => "按策略，符合条件的存储位置不够（或者分散不开）".into(),
            Obstacle::Quarantined => {
                format!("能放的存储位置 {at} 上有它们被隔离的副本，删掉那些副本之前不放新的")
            }
            Obstacle::NoRoom => {
                let room = targets.iter().filter(|t| self.at.contains(&t.location));
                let room: Vec<String> = room
                    .map(|t| match t.room {
                        Some(r) => {
                            format!("{} 扣掉保留空间现在还能放 {}", t.location, size_text(r))
                        }
                        None => t.location.clone(),
                    })
                    .collect();
                format!("能放的存储位置放不下：{}", room.join("，"))
            }
            Obstacle::Unwritable => {
                format!("能放的存储位置 {at} 现在不能写（离线、下线或者只读）")
            }
            Obstacle::Unreadable => format!("副本都在现在读不到的存储位置上（{at}），复制不了"),
            Obstacle::Unreachable => {
                format!("别处要留的副本里有的在 {at} 上，现在读不到：读得到之前先留着")
            }
            Obstacle::Held => {
                format!("它们在 {at} 上有检查发现有问题、暂缓修复的副本：处理完之前不移除别的副本")
            }
            Obstacle::RecoveryHold => "恢复保护期间不移除副本，结束之后接着搬".into(),
            Obstacle::MinCopies => "保底份数还要它们，别处放不下，也没有能放的备用存储位置".into(),
        }
    }
}

impl Loss {
    pub fn is_none(&self) -> bool {
        self.objects.is_zero()
    }

    fn text(&self) -> String {
        let mut out = format!(
            "{} 个 object（{}），涉及 {} 个文件",
            self.objects.count,
            size_text(self.objects.bytes),
            self.files
        );
        if self.orphan_blobs > 0 {
            out += &format!("和 {} 个不属于任何文件的 blob", self.orphan_blobs);
        }
        for p in &self.paths {
            out += &format!("\n    {p}");
        }
        if self.files > self.paths.len() && !self.paths.is_empty() {
            out += &format!("\n    ……还有 {} 个", self.files - self.paths.len());
        }
        out
    }
}

impl LocationPreview {
    /// 给人看的几句话，丢失数据的在最前面。
    pub fn lines(&self, changes: &[LocationChange]) -> Vec<String> {
        let removing = changes.contains(&LocationChange::Remove);
        let draining = changes
            .iter()
            .any(|c| matches!(c, LocationChange::Drain { .. }));
        let copies = |a: &Amount| format!("{} 份副本（{}）", a.count, size_text(a.bytes));
        let mut out = Vec::new();
        if removing {
            if !self.lost.is_none() {
                out.push(format!(
                    "移除后读不到（别处没有好的副本）：{}",
                    self.lost.text()
                ));
            } else if self.quarantined.is_none() {
                out.push("没有数据只靠这里的副本".into());
            }
            if !self.quarantined.is_none() {
                out.push(format!(
                    "现在就没有好的副本、但这里有被隔离的副本，移除之后不再记着，不能再从这里恢复（还在的文件留在存储位置里）：{}",
                    self.quarantined.text()
                ));
            }
            if !self.unreadable.is_none() {
                out.push(format!(
                    "别处的好副本都在现在读不到的存储位置上（{}），它们上线之前读不到：{}",
                    self.unreadable.at.join("、"),
                    self.unreadable.text()
                ));
            }
        }
        if !self.copy.is_zero() {
            let routes: Vec<String> = self
                .routes
                .iter()
                .map(|r| format!("{} → {} {}", r.from, r.to, copies(&r.amount)))
                .collect();
            out.push(format!(
                "预计复制 {}：{}",
                copies(&self.copy),
                routes.join("；")
            ));
        }
        if !self.to_fallback.is_zero() {
            out.push(format!(
                "其中 {}放到备用存储位置",
                copies(&self.to_fallback)
            ));
        }
        if !self.reclaim.is_zero() {
            let from: Vec<String> = self
                .reclaim_from
                .iter()
                .map(|(l, a)| format!("{l} {}", copies(a)))
                .collect();
            out.push(format!(
                "预计移除 {}：{}",
                copies(&self.reclaim),
                from.join("；")
            ));
        }
        for s in &self.stuck {
            let reason = s.reason(&self.targets);
            out.push(if draining {
                format!("搬不走、留在这里 {}：{reason}", copies(&s.amount))
            } else {
                format!(
                    "{} 个 object（{}）会缺副本，现在补不上：{reason}",
                    s.amount.count,
                    size_text(s.amount.bytes)
                )
            });
        }
        if self.files_below_policy > 0 {
            out.push(format!(
                "{} 个文件的副本会少于策略要求的",
                self.files_below_policy
            ));
        }
        if self.files_below_min > 0 {
            out.push(format!(
                "{} 个文件的副本会少于保底份数",
                self.files_below_min
            ));
        }
        if let Some(l) = &self.later {
            out.push(l.text());
        }
        if !self.named_by.is_empty() {
            out.push(format!("点名它的设置：{}", self.named_by.join("、")));
        }
        if let Some(why) = self.cannot_write {
            out.push(format!(
                "它现在放不了新副本（{why}），能放之前不会往这里复制，估算不含这部分"
            ));
        }
        if let Some(why) = &self.settings_unreadable {
            out.push(format!(
                "放置设置读不懂（{why}），算不出会引起什么复制和移除"
            ));
        }
        if out.is_empty() {
            out.push("不会引起数据的复制和移除".into());
        }
        out
    }
}

/// 预览进行到哪里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// 排队：别的预览还没有算完。
    Queued,
    /// 看过几个 object，一共几个；刚开始还没有数时都是 0。
    Looked { done: usize, total: usize },
}

impl std::fmt::Display for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queued => write!(f, "正在排队：另一次预览还没有算完"),
            Self::Looked { total: 0, .. } => write!(f, "正在估算"),
            Self::Looked { done, total } => write!(f, "正在估算：{done} / {total} 个 object"),
        }
    }
}

/// 有没有预览正在算。每一次都要读一遍副本表、占几十 MiB 内存，所以一个进程里一次只算一个。
static BUSY: Mutex<bool> = Mutex::new(false);
static FREED: Condvar = Condvar::new();

/// 轮到自己算；丢弃时轮到下一个。
struct Turn;

impl Turn {
    /// 等到轮到自己。等的时候隔一会儿问一次 `progress`，不等了是 `None`。
    fn wait(progress: &mut dyn FnMut(Progress) -> bool) -> Option<Turn> {
        loop {
            let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
            if *busy {
                let wait = std::time::Duration::from_millis(200);
                busy = FREED
                    .wait_timeout(busy, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            if !*busy {
                *busy = true;
                return Some(Turn);
            }
            drop(busy);
            if !progress(Progress::Queued) {
                return None;
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *BUSY.lock().unwrap_or_else(|e| e.into_inner()) = false;
        FREED.notify_one();
    }
}

/// 预览对存储位置 `name` 的改动（几项一起改，比如改标签同时启用）。一个进程里一次只算一个，后来的
/// 排队。`progress` 返回假就停下（排队时也一样），这时返回 `None`。读元数据库另用一个只读连接，不挡着
/// 别的操作。改动不合理时返回和真的做时一样的错误。
pub fn preview(
    layer: &DataLayer,
    name: &str,
    changes: &[LocationChange],
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<Option<LocationPreview>, DataError> {
    // 不合理的马上说，不用排队。排到之后重新看现在的存储位置。
    checked_view(layer, name, changes)?;
    let Some(_turn) = Turn::wait(progress) else {
        return Ok(None);
    };
    let (before, loc) = checked_view(layer, name, changes)?;
    let progress = &mut |done, total| progress(Progress::Looked { done, total });
    if !progress(0, 0) {
        return Ok(None);
    }
    let shared = layer.filesystems();
    layer.meta().read(|c| {
        let settings = (|| {
            let config = policy_store::load_config(c)?;
            let policies = Policies::load(c, &config)?;
            Ok::<_, DataError>((policy_store::load_fallback(c)?, policies, Some(config)))
        })();
        let removing = changes.contains(&LocationChange::Remove);
        // 会丢失什么不看设置：读不懂设置时照样要说，强制移除不能因此不说就做。
        let ((fallback, policies, config), unreadable) = match settings {
            Ok(s) => (s, None),
            Err(e) if removing => {
                let any = Policies::new(Policy::new(Vec::new()));
                ((None, any, None), Some(e.to_string()))
            }
            Err(e) => return Err(e),
        };
        let input = Input {
            before: &before,
            shared: &shared,
            fallback: fallback.as_ref(),
            policies: &policies,
            loc,
            changes,
        };
        let Some((mut out, named)) = estimate(c, &input, progress)? else {
            return Ok(None);
        };
        let Some(config) = config else {
            return Ok(Some(LocationPreview {
                checked: out.checked,
                lost: out.lost,
                unreadable: out.unreadable,
                quarantined: out.quarantined,
                loss_digest: out.loss_digest,
                settings_unreadable: unreadable,
                ..LocationPreview::default()
            }));
        };
        if let Some(s) = out.stuck.iter_mut().find(|s| s.why == Obstacle::Named) {
            s.named_by = policy_store::placements_text(&config, &named);
        }
        if input.draining() || input.removing() {
            out.named_by = policy_store::naming(&config, fallback.as_ref(), loc);
        }
        Ok(Some(out))
    })
}

/// 现在的存储位置视图，和名为 `name` 的那个的 id；没有它、或者改动不合理时是真的做时一样的错误。
fn checked_view(
    layer: &DataLayer,
    name: &str,
    changes: &[LocationChange],
) -> Result<(Vec<LocationInfo>, LocationId), DataError> {
    let before = layer.view();
    let Some(now) = before.iter().find(|l| l.name == name) else {
        return Err(DataError::Invalid(format!("没有名为 {name} 的存储位置")));
    };
    for change in changes {
        let refused = match change {
            LocationChange::Remove => {
                crate::recovery::refuse_while_held(layer.meta())?;
                Ok(())
            }
            LocationChange::Tags(tags) => crate::locations::check_tags(tags),
            LocationChange::Drain { .. } => {
                crate::locations::check_leaves_pending(name, now.desired, DesiredState::Drained)
            }
            LocationChange::Enable => Ok(()),
        };
        refused.map_err(|e| DataError::Invalid(e.0))?;
    }
    let loc = now.id;
    Ok((before, loc))
}

/// 每个 blob 用哪个策略。相同的策略只留一份。
pub(crate) struct Policies {
    list: Vec<Policy>,
    /// 和第 0 个不同的。
    of_blob: HashMap<BlobId, usize>,
}

impl Policies {
    /// 没有另外给出的 blob 都用 `default`。
    pub(crate) fn new(default: Policy) -> Self {
        Self {
            list: vec![default],
            of_blob: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn set(&mut self, blob: BlobId, policy: Policy) {
        let i = self.index(policy);
        self.point(blob, i);
    }

    fn point(&mut self, blob: BlobId, i: usize) {
        if i > 0 {
            self.of_blob.insert(blob, i);
        }
    }

    fn index(&mut self, policy: Policy) -> usize {
        self.list
            .iter()
            .position(|p| *p == policy)
            .unwrap_or_else(|| {
                self.list.push(policy);
                self.list.len() - 1
            })
    }

    /// 带着文件标签的文件按标签求出策略；别的文件和没有文件的 blob 都用文件系统级设置。
    fn load(c: &Connection, config: &policy_store::PolicyConfig) -> Result<Self, DataError> {
        let mut out = Self::new(config.fs_level_policy()?);
        if config.bindings.is_empty() {
            return Ok(out);
        }
        let mut st = c.prepare(
            "SELECT i.blob_id, t.key, t.value FROM file_tag t JOIN inode i ON i.ino=t.ino
             WHERE i.blob_id IS NOT NULL ORDER BY t.ino, t.key",
        )?;
        let mut rows = st.query([])?;
        let mut memo: HashMap<Tags, usize> = HashMap::new();
        let mut current: Option<(BlobId, Tags)> = None;
        let mut done = |out: &mut Self, file: Option<(BlobId, Tags)>| -> Result<(), DataError> {
            let Some((blob, tags)) = file else {
                return Ok(());
            };
            let i = match memo.get(&tags) {
                Some(i) => *i,
                None => {
                    let i = out.index(config.resolve(&tags)?.policy);
                    memo.insert(tags, i);
                    i
                }
            };
            out.point(blob, i);
            Ok(())
        };
        while let Some(r) = rows.next()? {
            let blob = BlobId(id_at(r, 0)?);
            let (key, value) = (r.get::<_, String>(1)?, r.get::<_, String>(2)?);
            if current.as_ref().is_none_or(|(b, _)| *b != blob) {
                done(&mut out, current.replace((blob, Tags::new())))?;
            }
            if let Some((_, tags)) = &mut current {
                tags.insert(key, value);
            }
        }
        done(&mut out, current)?;
        Ok(out)
    }
}

pub(crate) struct Input<'a> {
    /// 现在的存储位置视图；没有接入的是离线。
    pub before: &'a [LocationInfo],
    /// 哪些存储位置在同一个底层文件系统上，共用可用空间：值相同的在一起。
    pub shared: &'a [(LocationId, u64)],
    pub fallback: Option<&'a Selector>,
    pub policies: &'a Policies,
    pub loc: LocationId,
    pub changes: &'a [LocationChange],
}

impl Input<'_> {
    fn draining(&self) -> bool {
        let drain = |c: &LocationChange| matches!(c, LocationChange::Drain { .. });
        self.changes.iter().any(drain)
    }

    fn removing(&self) -> bool {
        self.changes.contains(&LocationChange::Remove)
    }
}

/// 改动之后的存储位置视图。
pub(crate) fn changed_view(
    before: &[LocationInfo],
    loc: LocationId,
    changes: &[LocationChange],
) -> Vec<LocationInfo> {
    let mut after = before.to_vec();
    if changes.contains(&LocationChange::Remove) {
        after.retain(|l| l.id != loc);
    }
    let Some(l) = after.iter_mut().find(|l| l.id == loc) else {
        return after;
    };
    for change in changes {
        match change {
            LocationChange::Drain { fallback } => {
                l.desired = DesiredState::Drained;
                l.drain_fallback = *fallback;
            }
            LocationChange::Tags(tags) => l.tags = tags.clone(),
            LocationChange::Enable => l.desired = DesiredState::Enabled,
            LocationChange::Remove => {}
        }
    }
    after
}

/// 一种假定的情形（改动前或改动后）：存储位置视图，和按已经预测的复制扣过的可用空间。
struct World<'a> {
    view: Vec<LocationInfo>,
    /// 都在线、可写、有空间时的样子：看一个 object 有没有要放的，不看空间。
    ideal: Vec<LocationInfo>,
    /// 状态照旧、都有空间时的样子。
    roomy: Vec<LocationInfo>,
    shared: &'a [(LocationId, u64)],
    /// 可用空间从多到少的先后：规划只看先后，和放不放得下。
    rank: Vec<u16>,
}

impl<'a> World<'a> {
    fn new(view: Vec<LocationInfo>, shared: &'a [(LocationId, u64)]) -> Self {
        let mut roomy = view.clone();
        for l in &mut roomy {
            (l.free, l.reserve) = (None, 0);
        }
        let mut w = Self {
            ideal: by_configuration(&view),
            roomy,
            view,
            shared,
            rank: Vec::new(),
        };
        w.sort();
        w
    }

    fn sort(&mut self) {
        let mut order: Vec<u16> = (0..self.view.len() as u16).collect();
        order.sort_by_key(|i| {
            let l = &self.view[*i as usize];
            (std::cmp::Reverse(l.free.unwrap_or(u64::MAX)), l.id)
        });
        self.rank = order;
    }

    /// 往这几个存储位置各放了 `size` 字节。
    fn take(&mut self, at: &[LocationId], size: u64) {
        for id in at {
            let fs = |id: &LocationId| self.shared.iter().find(|(l, _)| l == id).map(|(_, f)| *f);
            let own = fs(id);
            for l in &mut self.view {
                if l.id == *id || (own.is_some() && fs(&l.id) == own) {
                    l.free = l.free.map(|f| f.saturating_sub(size));
                }
            }
        }
        if !at.is_empty() {
            self.sort();
        }
    }

    /// 放 `size` 字节、可以放到 `into` 里的几个时，规划的结果由它决定：哪几个放不下，放得下的里面
    /// 哪几个会被先看到。
    fn key(&self, into: &Candidates, size: u64) -> Vec<u16> {
        let fits = |i: usize| {
            let l = &self.view[i];
            let least = l.reserve.saturating_add(size.saturating_sub(1));
            l.free.is_none_or(|f| f > least)
        };
        let mut out: Vec<u16> = Vec::new();
        let listed = into.class_of.iter().enumerate();
        out.extend(
            listed
                .filter(|(i, class)| class.is_some() && !fits(*i))
                .map(|(i, _)| i as u16),
        );
        // 没有要放的：只看放不放得下。
        if into.depth == 0 {
            return out;
        }
        // 都要放、也都放得下时不看先后。
        if !(into.all && out.is_empty()) {
            out.push(u16::MAX);
            let mut seen = vec![0; into.classes];
            for &i in &self.rank {
                let Some(class) = into.class_of[i as usize] else {
                    continue;
                };
                if seen[class] < into.depth && fits(i as usize) {
                    seen[class] += 1;
                    out.push(i);
                }
            }
        }
        out
    }
}

/// 一个 object 缺的副本可以放到哪些存储位置，只看设置和它现在的副本，不看空间。
struct Candidates {
    /// 视图里的每个存储位置：不能放是空的；能放的分类，同一类的（满足同样的条目，分散和计数的取值也
    /// 相同）换着用结果只差是哪一个。
    class_of: Vec<Option<usize>>,
    classes: usize,
    /// 每一类里最多看可用空间最多的几个：要放的份数有限，再往后的轮不到。没有要放的是 0；这时放不放
    /// 得下仍要看：规划在一样好的几份里留下哪一份，会随能不能放到别处而变。
    depth: usize,
    /// 都放得下时每一个都会放。
    all: bool,
}

/// 策略和副本分布相同的 object 共同的：要不要预测，看哪些存储位置的空间。
struct Shape {
    /// 这次改动碰不到它，它也没有要放的副本。
    skip: bool,
    /// 改动前后各自可以放到哪里。
    into: [Candidates; 2],
}

/// 一个 object 改动前后的差别。
struct Delta {
    /// 复制来源：能读的副本里的一份。
    from: Option<LocationId>,
    /// 改动前、改动后调和会放的全部副本，用来扣可用空间。
    used: [Vec<LocationId>; 2],
    copied: Vec<LocationId>,
    to_fallback: usize,
    removed: Vec<LocationId>,
    /// 等存储位置上线或恢复保护结束之后才移除的份数，和在等哪些。
    later: usize,
    waiting: Vec<LocationId>,
    remain: (usize, usize),
    stuck: Option<(Obstacle, Vec<LocationId>)>,
    below_policy: bool,
    below_min: bool,
    /// 强制移除之后读不到：真的丢掉（空的），或者剩下的副本都在这些读不到的存储位置上。
    loss: Option<Vec<LocationId>>,
    /// 强制移除之后不再记着的被隔离的副本，是它剩下的唯一指望。
    last_quarantined: bool,
}

/// 一个 blob 里最差的 object。
#[derive(Default)]
struct BlobNote {
    fewer: Option<(usize, usize)>,
    below_policy: bool,
    below_min: bool,
    lost: bool,
    unreadable: bool,
    quarantined: bool,
}

/// 一次预览里不变的东西。
struct Compare<'a> {
    input: &'a Input<'a>,
    after_view: Vec<LocationInfo>,
    on_hold: bool,
    may_wait: bool,
}

impl Compare<'_> {
    /// 备用存储位置里有没有 `l`；没有条件的选择器按没有设置算。
    fn spare(&self, l: &LocationInfo) -> bool {
        let fallback = self.input.fallback.filter(|s| !s.is_any());
        fallback.is_some_and(|s| s.matches(l))
    }

    /// 这次改动的存储位置，改动前后有没有能让策略用到它的。
    fn wanted(&self, policy: &Policy) -> bool {
        let views = [self.input.before, &self.after_view];
        let here = views.iter().flat_map(|v| v.iter());
        here.filter(|l| l.id == self.input.loc).any(|l| {
            let clauses = &policy.expected_placement;
            clauses.iter().any(|c| c.selector.matches(l)) || self.spare(l)
        })
    }

    fn shape(&self, policy: &Policy, replicas: &ObjectReplicas, worlds: &[World<'_>; 2]) -> Shape {
        let loc = self.input.loc;
        let into = [
            self.candidates(policy, replicas, &worlds[0]),
            self.candidates(policy, &self.replicas_after(replicas), &worlds[1]),
        ];
        let here = replicas.any_held
            || replicas.quarantined.contains(&loc)
            || replicas.counted.iter().any(|r| r.loc == loc);
        Shape {
            skip: !here && !self.wanted(policy) && into.iter().all(|c| c.depth == 0),
            into,
        }
    }

    /// 按配置（都在线、可写、有空间）也没有要放的，就不会往任何地方放。
    fn candidates(
        &self,
        policy: &Policy,
        replicas: &ObjectReplicas,
        world: &World<'_>,
    ) -> Candidates {
        let durable = replicas.durable();
        let plan = plan_avoiding(policy, &world.ideal, &durable, &replicas.quarantined);
        let ideal = forecast(policy, self.input.fallback, &world.ideal, replicas, false);
        let adds = !(plan.add.is_empty() && ideal.copy.is_empty());
        let roomy = plan_avoiding(policy, &world.roomy, &durable, &replicas.quarantined);
        let clauses = &policy.expected_placement;
        let min = &policy.min_copies;
        let takes = |l: &LocationInfo| {
            l.desired == DesiredState::Enabled && l.observed == ObservedState::Online
        };
        // 现在读不到、上线之后放得了的，以后才移除的副本（`later`）要看。
        let later = reachable(&world.view);
        let mut classes = Vec::new();
        let class_of: Vec<Option<usize>> = world
            .view
            .iter()
            .zip(&later)
            .map(|(l, later)| {
                let open = takes(l);
                let matched: Vec<bool> = clauses.iter().map(|c| c.selector.matches(l)).collect();
                let spare = self.spare(l);
                if !(open || self.may_wait && takes(later))
                    || durable.contains(&l.id)
                    || replicas.quarantined.contains(&l.id)
                    || !(spare || matched.contains(&true))
                {
                    return None;
                }
                let keys = clauses.iter().map(|c| c.spread_by.as_ref());
                let values = keys
                    .chain([min.count_by.as_ref()])
                    .map(|k| k.and_then(|k| l.tags.get(k)).cloned());
                let cached = replicas.counted.iter().any(|r| r.loc == l.id);
                let class = (open, matched, spare, values.collect::<Vec<_>>(), cached);
                Some(classes.iter().position(|c| *c == class).unwrap_or_else(|| {
                    classes.push(class);
                    classes.len() - 1
                }))
            })
            .collect();
        let count = |only_open: bool| {
            let known = class_of.iter().zip(&world.view);
            known
                .filter(|(c, l)| c.is_some() && (!only_open || takes(l)))
                .count()
        };
        let most = [plan.add.len(), ideal.copy.len(), roomy.add.len()];
        let all_later = || {
            let roomy = reachable(&world.roomy);
            let plan = plan_avoiding(policy, &roomy, &durable, &replicas.quarantined);
            plan.add.len() == count(false)
        };
        Candidates {
            classes: classes.len(),
            // 有的放不下时可能换着多放几份才凑得够，多看保底份数那么几个。
            depth: if adds {
                most.into_iter().max().unwrap_or(0) + min.required()
            } else {
                0
            },
            all: roomy.add.len() == count(true) && (!self.may_wait || all_later()),
            class_of,
        }
    }

    /// 改动之后的副本记录：强制移除时去掉这里的。
    fn replicas_after(&self, replicas: &ObjectReplicas) -> ObjectReplicas {
        let mut out = replicas.clone();
        if self.input.removing() {
            out.counted.retain(|r| r.loc != self.input.loc);
            out.quarantined.remove(&self.input.loc);
            // 记着的不在算数的副本里时，是别的存储位置留下的，照旧算。
            let elsewhere = out.any_held && !replicas.counted.iter().any(|r| r.held);
            out.any_held = elsewhere || out.counted.iter().any(|r| r.held);
        }
        out
    }

    fn delta(
        &self,
        policy: &Policy,
        replicas: &ObjectReplicas,
        worlds: &[World<'_>; 2],
        size: u64,
    ) -> Delta {
        let loc = self.input.loc;
        let sized = |w: &World<'_>| needing_room(&w.view, size, |_| 0);
        let views = [sized(&worlds[0]), sized(&worlds[1])];
        let after_replicas = self.replicas_after(replicas);
        let predict = |view: &[LocationInfo], replicas: &ObjectReplicas, on_hold| {
            forecast(policy, self.input.fallback, view, replicas, on_hold)
        };
        let old = predict(&views[0], replicas, self.on_hold);
        let new = predict(&views[1], &after_replicas, self.on_hold);
        // 真的放得下去的：一份读得到的都没有时复制不了。
        let placed = |f: &Forecast, had: &ObjectReplicas| -> Vec<Replica> {
            let kept = |l: &LocationId| had.counted.iter().any(|r| r.loc == *l);
            let copies = f.after.counted.iter().filter(|r| !kept(&r.loc));
            copies.copied().collect()
        };
        let (was, now) = (placed(&old, replicas), placed(&new, &after_replicas));
        let extra: Vec<Replica> = now
            .iter()
            .filter(|r| !was.iter().any(|w| w.loc == r.loc))
            .copied()
            .collect();
        let readable = |r: &&Replica| views[1].iter().any(|l| l.id == r.loc && l.available());
        // 先用要搬走的那份：说得出是从哪里搬走的。
        let from = after_replicas
            .counted
            .iter()
            .filter(readable)
            .min_by_key(|r| (r.held, r.loc != loc, r.cache, r.loc))
            .map(|r| r.loc);
        let min = &policy.min_copies;
        let gone = |l: &&LocationId| !old.remove.contains(l);
        let mut removed: Vec<_> = new.remove.iter().filter(gone).copied().collect();
        // 排空中的存储位置上的缓存副本由淘汰去掉，不等有效期。
        let spare =
            |r: &Replica| r.cache && new.after.min_copies_kept_without(min, &views[1], r.loc);
        let here = new.after.counted.iter().find(|r| r.loc == loc);
        if self.input.draining() && !self.on_hold && here.is_some_and(spare) {
            removed.push(loc);
        }
        let plan_of = |view: &[LocationInfo], f: &Forecast| {
            plan_avoiding(policy, view, &f.after.durable(), &f.after.quarantined)
        };
        let enough = |view: &[LocationInfo], f: &Forecast| {
            min.count(view, f.after.counted.iter().map(|r| r.loc)) >= min.required()
        };
        // 缺的副本：做完之后规划里还有要加的，或者分配不满。
        let met = |p: &crate::placement::Plan| p.full() && p.add.is_empty();
        let (plan_before, plan_after) = (plan_of(&views[0], &old), plan_of(&views[1], &new));
        let below_policy = met(&plan_before) && !met(&plan_after);
        let below_min = enough(&views[0], &old) && !enough(&views[1], &new);
        let stays = here.filter(|_| !removed.contains(&loc));
        let stuck = match (self.input.draining(), stays) {
            // 一份副本也不剩：不是补不上，是丢失了（见 `loss`）。
            _ if after_replicas.counted.is_empty() => None,
            (true, None) => None,
            (true, Some(r)) if spare(r) => Some((Obstacle::RecoveryHold, Vec::new())),
            (true, Some(r)) if r.cache => Some((Obstacle::MinCopies, Vec::new())),
            (true, Some(_)) => Some(self.obstacle(policy, &views[1], &worlds[1].view, &new)),
            (false, _) => (below_policy || below_min)
                .then(|| self.obstacle(policy, &views[1], &worlds[1].view, &new)),
        };
        let (later, waiting) = if self.may_wait {
            let views = [reachable(&views[0]), reachable(&views[1])];
            let old = predict(&views[0], replicas, false);
            let later = predict(&views[1], &after_replicas, false);
            let kept = later.remove.iter().filter(|l| {
                !old.remove.contains(l)
                    && !new.remove.contains(l)
                    && !(self.input.draining() && **l == loc)
            });
            let involved = |id: &LocationId| {
                after_replicas.counted.iter().any(|r| r.loc == *id) || later.copy.contains(id)
            };
            let waiting = self.after_view.iter();
            let waiting = waiting.filter(|l| !l.available() && involved(&l.id));
            (kept.count(), waiting.map(|l| l.id).collect())
        } else {
            (0, Vec::new())
        };
        Delta {
            from,
            to_fallback: extra.iter().filter(|r| r.fallback).count(),
            copied: extra.iter().map(|r| r.loc).collect(),
            used: [&was, &now].map(|v| v.iter().map(|r| r.loc).collect()),
            removed,
            later,
            waiting,
            remain: (old.remain.len(), new.remain.len()),
            stuck,
            below_policy,
            below_min,
            loss: self.loss(replicas, &after_replicas),
            last_quarantined: self.input.removing()
                && replicas.quarantined.contains(&loc)
                && after_replicas.counted.iter().all(|r| r.held),
        }
    }

    /// 强制移除之后别处还有没有好的、读得到的副本。暂缓修复的、确认丢失的多半是坏的，不算好的。
    fn loss(&self, before: &ObjectReplicas, after: &ObjectReplicas) -> Option<Vec<LocationId>> {
        let here = |r: &Replica| r.loc == self.input.loc;
        if !self.input.removing() || !before.counted.iter().any(here) {
            return None;
        }
        let good: Vec<LocationId> = after
            .counted
            .iter()
            .filter(|r| !r.held)
            .map(|r| r.loc)
            .collect();
        let read = |id: &LocationId| self.after_view.iter().any(|l| l.id == *id && l.available());
        (!good.iter().any(read)).then_some(good)
    }

    /// 调和做完之后（`done`），为什么还缺副本、或者排空中的这份还留着。`view` 按 object 的大小算过
    /// 空间，`plain` 没有。
    fn obstacle(
        &self,
        policy: &Policy,
        view: &[LocationInfo],
        plain: &[LocationInfo],
        done: &Forecast,
    ) -> (Obstacle, Vec<LocationId>) {
        let replicas = &done.after;
        let durable = replicas.durable();
        let available = |id: &LocationId| plain.iter().any(|l| l.id == *id && l.available());
        let plan = plan_avoiding(policy, view, &durable, &replicas.quarantined);
        if plan.full() {
            let unread: BTreeSet<LocationId> = plan
                .assigned
                .iter()
                .flatten()
                .filter(|id| durable.contains(id) && !available(id))
                .copied()
                .collect();
            if !plan.add.is_empty() {
                let at = replicas.counted.iter().map(|r| r.loc);
                return (Obstacle::Unreadable, at.collect());
            }
            if !unread.is_empty() {
                return (Obstacle::Unreachable, unread.into_iter().collect());
            }
            if self.input.draining() && replicas.any_held {
                let held = replicas.counted.iter().filter(|r| r.held);
                return (Obstacle::Held, held.map(|r| r.loc).collect());
            }
            if self.input.draining() && self.on_hold {
                return (Obstacle::RecoveryHold, Vec::new());
            }
            return (Obstacle::MinCopies, Vec::new());
        }
        let loc = self.input.loc;
        if (self.input.removing() || self.input.draining())
            && drain_stuck_by_naming(policy, self.input.before, loc)
        {
            return (Obstacle::Named, Vec::new());
        }
        let quarantined = |l: &LocationInfo| replicas.quarantined.contains(&l.id);
        // 还没有副本、可以满足没凑满的条目的存储位置里，因为 `why` 放不了的。
        let blocked = |why: &dyn Fn(&LocationInfo) -> bool| -> Vec<LocationId> {
            view.iter()
                .filter(|l| l.participates() && !durable.contains(&l.id) && why(l))
                .filter(|l| {
                    let clauses = policy.expected_placement.iter().zip(&plan.clauses);
                    clauses
                        .filter(|(_, p)| p.assigned < p.needed)
                        .any(|(c, _)| c.selector.matches(l))
                })
                .map(|l| l.id)
                .collect()
        };
        let ideal = by_configuration(plain);
        if !plan_avoiding(policy, &ideal, &durable, &BTreeSet::new()).full() {
            return (Obstacle::NoMatch, Vec::new());
        }
        if !plan_avoiding(policy, &ideal, &durable, &replicas.quarantined).full() {
            let at = blocked(&quarantined);
            return (Obstacle::Quarantined, at);
        }
        let mut roomy = plain.to_vec();
        for l in &mut roomy {
            (l.free, l.reserve) = (None, 0);
        }
        if plan_avoiding(policy, &roomy, &durable, &replicas.quarantined).full() {
            let at = blocked(&|l| {
                // 有它被隔离的副本的，有空间也不放。
                !quarantined(l)
                    && l.desired == DesiredState::Enabled
                    && l.observed == ObservedState::Online
                    && !l.has_room()
            });
            return (Obstacle::NoRoom, at);
        }
        let at = blocked(&|l| {
            !quarantined(l)
                && (l.desired != DesiredState::Enabled || l.observed != ObservedState::Online)
        });
        (Obstacle::Unwritable, at)
    }
}

/// 预计的结果，加上 [`Obstacle::Named`] 涉及的预期位置的条目（去重）。
type Estimated = (LocationPreview, Vec<Vec<ReplicaRequirementClause>>);

/// 最多记住几种 object 的预测：再多也只占几十 MiB。
const REMEMBERED: usize = 1 << 15;

/// 按 object id 的先后（和调和一样）逐个比较改动前后，累加起来。
pub(crate) fn estimate(
    c: &Connection,
    input: &Input<'_>,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Option<Estimated>, DataError> {
    estimate_remembering(c, input, REMEMBERED, progress)
}

/// 同 [`estimate`]，最多记住 `remember` 种；0 是每个 object 都重新预测，结果应当一样。
pub(crate) fn estimate_remembering(
    c: &Connection,
    input: &Input<'_>,
    remember: usize,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Option<Estimated>, DataError> {
    let after_view = changed_view(input.before, input.loc, input.changes);
    let on_hold = crate::recovery::on_hold(c)?;
    let compare = Compare {
        may_wait: on_hold
            || reachable(input.before) != input.before
            || reachable(&after_view) != after_view,
        on_hold,
        after_view: after_view.clone(),
        input,
    };
    let mut worlds = [
        World::new(input.before.to_vec(), input.shared),
        World::new(after_view, input.shared),
    ];
    let total: i64 = c.query_row("SELECT COUNT(*) FROM object", [], |r| r.get(0))?;
    let total = total.max(0) as usize;

    // 按策略和副本分布；再按各自的编号和空间。
    let mut shapes: HashMap<(usize, ObjectReplicas), (usize, Rc<Shape>)> = HashMap::new();
    let mut memo: HashMap<(usize, [Vec<u16>; 2]), Rc<Delta>> = HashMap::new();
    let mut out = LocationPreview::default();
    let mut routes: BTreeMap<(LocationId, LocationId), Amount> = BTreeMap::new();
    let mut reclaim: BTreeMap<LocationId, Amount> = BTreeMap::new();
    let mut stuck: BTreeMap<Obstacle, (Amount, BTreeSet<LocationId>)> = BTreeMap::new();
    let mut named: Vec<Vec<ReplicaRequirementClause>> = Vec::new();
    let (mut later, mut waiting) = (0, BTreeSet::new());
    let (mut lost_at, mut notes) = (BTreeSet::new(), HashMap::<BlobId, BlobNote>::new());

    // 加号让 SQLite 顺着表读、自己排序：按主键的索引走要在表里来回跳，缓存小时慢一倍。
    let mut objects = c.prepare(
        "SELECT o.object_id, o.stored_size,
                (SELECT s.blob_id FROM slice s WHERE s.object_id=o.object_id LIMIT 1)
         FROM object o ORDER BY +o.object_id",
    )?;
    let mut objects = objects.query([])?;
    let mut done = 0;
    if !progress(0, total) {
        return Ok(None);
    }
    // 排序，副本很多时要几秒，期间停不下来。
    let mut replicas = ReplicaStream::open(c)?;
    let mut replicas = replicas.start()?;
    while let Some(row) = objects.next()? {
        done += 1;
        if done % 1024 == 0 && !progress(done, total.max(done)) {
            return Ok(None);
        }
        let object = ObjectId(id_at(row, 0)?);
        let size = row.get::<_, i64>(1)?.max(0) as u64;
        let of_object = replicas.of(object)?;
        // 没有被引用的是等着回收的垃圾，不参与放置。
        if row.get_ref(2)? == rusqlite::types::ValueRef::Null {
            continue;
        }
        let blob = BlobId(id_at(row, 2)?);
        let policy = input.policies.of_blob.get(&blob).copied().unwrap_or(0);
        // 种类多到记不下时从头记：只是多算几次，不多占内存。
        if shapes.len() >= remember || memo.len() >= remember {
            shapes.clear();
            memo.clear();
        }
        let key = (policy, of_object);
        let policy = &input.policies.list[policy];
        let (number, shape) = match shapes.get(&key) {
            Some(known) => known.clone(),
            None => {
                let shape = Rc::new(compare.shape(policy, &key.1, &worlds));
                let new = (shapes.len(), shape);
                shapes.insert(key.clone(), new.clone());
                new
            }
        };
        if shape.skip && remember > 0 {
            continue;
        }
        let room = [0, 1].map(|i| worlds[i].key(&shape.into[i], size));
        let delta = match memo.get(&(number, room.clone())) {
            Some(d) => d.clone(),
            None => {
                let d = Rc::new(compare.delta(policy, &key.1, &worlds, size));
                if d.stuck.as_ref().is_some_and(|s| s.0 == Obstacle::Named)
                    && !named.contains(&policy.expected_placement)
                {
                    named.push(policy.expected_placement.clone());
                }
                memo.insert((number, room), d.clone());
                d
            }
        };
        for (world, used) in worlds.iter_mut().zip(&delta.used) {
            world.take(used, size);
        }
        if let Some(from) = delta.from {
            for to in &delta.copied {
                routes.entry((from, *to)).or_default().add(size);
                out.copy.add(size);
            }
        }
        for _ in 0..delta.to_fallback {
            out.to_fallback.add(size);
        }
        for l in &delta.removed {
            reclaim.entry(*l).or_default().add(size);
            out.reclaim.add(size);
        }
        if delta.later > 0 {
            later += delta.later as u64 * size;
            waiting.extend(delta.waiting.iter().copied());
        }
        if let Some((why, at)) = &delta.stuck {
            let e = stuck.entry(*why).or_default();
            e.0.add(size);
            e.1.extend(at.iter().copied());
        }
        if let Some(at) = &delta.loss {
            if at.is_empty() {
                out.lost.objects.add(size);
                out.loss_digest.add(LossKind::Lost, object);
            } else {
                out.unreadable.objects.add(size);
                out.loss_digest.add(LossKind::Unreadable, object);
                lost_at.extend(at.iter().copied());
            }
        }
        if delta.last_quarantined {
            out.quarantined.objects.add(size);
            out.loss_digest.add(LossKind::QuarantinedOnly, object);
        }
        let (a, b) = delta.remain;
        let gone = delta.loss.is_some() || delta.last_quarantined;
        if b < a || delta.below_policy || delta.below_min || gone {
            let n = notes.entry(blob).or_default();
            if b < a && n.fewer.is_none_or(|(x, y)| x - y < a - b) {
                n.fewer = Some((a, b));
            }
            n.below_policy |= delta.below_policy;
            n.below_min |= delta.below_min;
            n.quarantined |= delta.last_quarantined;
            if let Some(at) = &delta.loss {
                n.lost |= at.is_empty();
                n.unreadable |= !at.is_empty();
            }
        }
    }
    progress(done, total.max(done));

    // 移除之后视图里没有它了，名字从改动前的视图里找。
    let name = |id: &LocationId| {
        let l = input.before.iter().find(|l| l.id == *id);
        l.map_or_else(|| "（未知的存储位置）".into(), |l| l.name.clone())
    };
    let mut targets: BTreeMap<LocationId, Amount> = BTreeMap::new();
    for ((_, to), a) in &routes {
        let t = targets.entry(*to).or_default();
        t.count += a.count;
        t.bytes += a.bytes;
    }
    // 放不下的也列出来，说明还剩多少。
    if let Some((_, at)) = stuck.get(&Obstacle::NoRoom) {
        for l in at {
            targets.entry(*l).or_default();
        }
    }
    out.checked = done;
    out.targets = targets
        .into_iter()
        .map(|(id, placed)| Target {
            location: name(&id),
            placed,
            room: input
                .before
                .iter()
                .find(|l| l.id == id)
                .and_then(|l| l.free.map(|f| f.saturating_sub(l.reserve))),
        })
        .collect();
    out.routes = routes
        .into_iter()
        .map(|((from, to), amount)| Route {
            from: name(&from),
            to: name(&to),
            amount,
        })
        .collect();
    out.reclaim_from = reclaim.into_iter().map(|(l, a)| (name(&l), a)).collect();
    out.stuck = stuck
        .into_iter()
        .map(|(why, (amount, at))| Stuck {
            why,
            amount,
            at: at.iter().map(&name).collect(),
            named_by: Vec::new(),
        })
        .collect();
    out.later = (later > 0).then(|| Later {
        bytes: later,
        waiting: waiting.iter().map(&name).collect(),
        on_hold,
    });
    out.unreadable.at = lost_at.iter().map(&name).collect();
    if !input.draining() && !input.removing() {
        out.cannot_write = compare
            .after_view
            .iter()
            .find(|l| l.id == input.loc)
            .and_then(cannot_write);
    }
    count_files(c, notes, &mut out)?;
    Ok(Some((out, named)))
}

/// 这个存储位置现在为什么放不了新副本；能放是 `None`。
fn cannot_write(l: &LocationInfo) -> Option<&'static str> {
    if l.desired == DesiredState::Offline {
        Some("下线")
    } else if l.observed == ObservedState::Offline {
        Some("离线")
    } else {
        match l.desired {
            DesiredState::Pending => Some("还没有启用"),
            DesiredState::Drained => Some("排空中"),
            DesiredState::ReadOnly => Some("只读"),
            _ if l.reserve_hit() => Some("触到保留空间"),
            _ if !l.has_room() => Some("没有空间"),
            _ => None,
        }
    }
}

/// 把按 blob 记下的归到文件上。
fn count_files(
    c: &Connection,
    mut notes: HashMap<BlobId, BlobNote>,
    out: &mut LocationPreview,
) -> Result<(), DataError> {
    if notes.is_empty() {
        return Ok(());
    }
    // (从几份, 到几份) → 文件数。
    let mut fewer: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut listed = [Vec::new(), Vec::new(), Vec::new()];
    let mut st = c.prepare("SELECT blob_id, ino FROM inode WHERE blob_id IS NOT NULL")?;
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        let Some(n) = notes.remove(&BlobId(id_at(r, 0)?)) else {
            continue;
        };
        if let Some(pair) = n.fewer {
            *fewer.entry(pair).or_default() += 1;
        }
        out.files_below_policy += usize::from(n.below_policy);
        out.files_below_min += usize::from(n.below_min);
        let losses = [
            (n.lost, &mut out.lost),
            (n.unreadable, &mut out.unreadable),
            (n.quarantined, &mut out.quarantined),
        ];
        for ((yes, loss), list) in losses.into_iter().zip(&mut listed) {
            if yes {
                loss.files += 1;
                if list.len() < LISTED {
                    list.push(r.get::<_, i64>(1)?);
                }
            }
        }
    }
    // 剩下的不属于任何文件。
    for n in notes.values() {
        out.lost.orphan_blobs += usize::from(n.lost);
        out.unreadable.orphan_blobs += usize::from(n.unreadable);
        out.quarantined.orphan_blobs += usize::from(n.quarantined);
    }
    let losses = [&mut out.lost, &mut out.unreadable, &mut out.quarantined];
    for (loss, list) in losses.into_iter().zip(listed) {
        for ino in list {
            // 打开着就删掉了的文件没有名字，不列。
            let path = crate::naming::dir_path(c, ino as u64)
                .map_err(|e| DataError::Meta(e.to_string()))?;
            loss.paths.extend(path);
        }
        loss.paths.sort();
    }
    let total: usize = fewer.values().sum();
    if let Some(((from, to), _)) = fewer.iter().max_by_key(|(_, n)| **n) {
        out.fewer = Some(Fewer {
            files: total,
            from: *from,
            to: *to,
        });
    }
    Ok(())
}

fn id_at(r: &rusqlite::Row<'_>, at: usize) -> Result<[u8; 16], DataError> {
    let bytes = r.get_ref(at)?.as_blob().map_err(rusqlite::Error::from)?;
    to16(bytes.to_vec())
}

/// 按 object id 的先后读出全部副本记录，和 object 一起往前走：每个 object 查一次太慢。
struct ReplicaStream<'c> {
    replicas: rusqlite::Statement<'c>,
    held: BTreeMap<ObjectId, BTreeSet<LocationId>>,
}

struct ReplicaRows<'s> {
    rows: rusqlite::Rows<'s>,
    held: &'s BTreeMap<ObjectId, BTreeSet<LocationId>>,
    /// 已经读出、还没轮到的一行。
    next: Option<(ObjectId, Replica, bool)>,
}

impl<'c> ReplicaStream<'c> {
    fn open(c: &'c Connection) -> Result<Self, DataError> {
        let mut held: BTreeMap<ObjectId, BTreeSet<LocationId>> = BTreeMap::new();
        let mut st = c.prepare("SELECT object_id, location_id FROM repair_held")?;
        let mut rows = st.query(params![])?;
        while let Some(r) = rows.next()? {
            held.entry(ObjectId(id_at(r, 0)?))
                .or_default()
                .insert(LocationId(id_at(r, 1)?));
        }
        Ok(Self {
            replicas: c.prepare(
                "SELECT object_id, location_id, expire_at IS NOT NULL, fallback,
                        quarantined_at IS NOT NULL
                 FROM replica ORDER BY +object_id, +location_id",
            )?,
            held,
        })
    }

    fn start(&mut self) -> Result<ReplicaRows<'_>, DataError> {
        let mut out = ReplicaRows {
            rows: self.replicas.query([])?,
            held: &self.held,
            next: None,
        };
        out.advance()?;
        Ok(out)
    }
}

impl ReplicaRows<'_> {
    fn advance(&mut self) -> Result<(), DataError> {
        self.next = match self.rows.next()? {
            Some(r) => Some((
                ObjectId(id_at(r, 0)?),
                Replica {
                    loc: LocationId(id_at(r, 1)?),
                    cache: r.get(2)?,
                    fallback: r.get(3)?,
                    held: false,
                },
                r.get(4)?,
            )),
            None => None,
        };
        Ok(())
    }

    /// `object` 的副本，写法和 [`crate::data::replicas_of`] 一样。要按 id 从小到大问。
    fn of(&mut self, object: ObjectId) -> Result<ObjectReplicas, DataError> {
        let held = self.held.get(&object);
        let mut out = ObjectReplicas {
            any_held: held.is_some(),
            ..Default::default()
        };
        while let Some((id, mut replica, quarantined)) = self.next {
            if id > object {
                break;
            }
            if id == object {
                if quarantined {
                    out.quarantined.insert(replica.loc);
                } else {
                    replica.held = held.is_some_and(|h| h.contains(&replica.loc));
                    out.counted.push(replica);
                }
            }
            self.advance()?;
        }
        Ok(out)
    }
}
