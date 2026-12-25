//! 放置规划：给定策略、存储位置视图和一个 object 已有的副本，算出应该在哪些存储位置
//! 新增副本、哪些副本多余，以及每条要求的状态。
//!
//! 规划是不改变任何状态的纯函数。把它建模成最小费用最大流求精确解：
//! 先让尽可能多的要求得到满足（与要求的书写顺序无关），再在这些方案里尽量达到保底份数
//! （持久副本按计数键算的份数），再尽量保留已有的副本，其次选可用空间多的存储位置。

use std::collections::{BTreeMap, BTreeSet};

use crate::reserve::{Reserve, effective};
use crate::storage::{LocationId, Stat};

/// 存储位置的标签：键值对，全部由用户设置。
pub type Tags = BTreeMap<String, String>;

/// 筛选存储位置：按标签，或者点名若干个存储位置，两种写法二选一。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    /// 所有条件都满足才匹配；没有条件时匹配所有存储位置。
    Tags(Vec<(String, String)>),
    /// 点名的存储位置，记的是存储位置的 id，改名后仍然指向它。已经移除的留在集合里，不匹配
    /// 任何存储位置；集合空着（存不下）也什么都不匹配。
    Named(BTreeSet<LocationId>),
}

/// 点名的选择器存下来的写法的开头。标签条件每一段都有等号，这种写法里没有，两者不会混淆。
const NAMED: &str = "location:";

impl Selector {
    pub fn any() -> Self {
        Selector::Tags(Vec::new())
    }

    pub fn tag(key: &str, value: &str) -> Self {
        Selector::Tags(vec![(key.to_string(), value.to_string())])
    }

    pub fn named(ids: impl IntoIterator<Item = LocationId>) -> Self {
        Selector::Named(ids.into_iter().collect())
    }

    /// 再加一个标签条件。只用在按标签的选择器上。
    pub fn and(self, key: &str, value: &str) -> Self {
        let Selector::Tags(mut conditions) = self else {
            panic!("点名的选择器不带标签条件");
        };
        conditions.push((key.to_string(), value.to_string()));
        Selector::Tags(conditions)
    }

    /// 没有条件：匹配所有存储位置。
    pub fn is_any(&self) -> bool {
        matches!(self, Selector::Tags(c) if c.is_empty())
    }

    pub fn matches(&self, location: &LocationInfo) -> bool {
        match self {
            Selector::Tags(c) => c.iter().all(|(k, v)| location.tags.get(k) == Some(v)),
            Selector::Named(ids) => ids.contains(&location.id),
        }
    }

    /// 点名的存储位置；按标签的没有。
    pub fn named_ids(&self) -> impl Iterator<Item = LocationId> + '_ {
        match self {
            Selector::Tags(_) => None,
            Selector::Named(ids) => Some(ids.iter().copied()),
        }
        .into_iter()
        .flatten()
    }

    /// 点名的存储位置里有几个不在 `locations` 里：已经移除了。
    pub fn removed(&self, locations: &[LocationInfo]) -> usize {
        self.named_ids()
            .filter(|id| !locations.iter().any(|l| l.id == *id))
            .count()
    }

    /// 标签条件的写法：`键=值`，几个条件用逗号分隔；键和值里的逗号和反斜杠前面加一个反斜杠
    /// （`\,`、`\\`），存储位置标签里可以有逗号。点名的没有这种写法，是 `None`。
    pub fn conditions_text(&self) -> Option<String> {
        match self {
            Selector::Tags(c) => Some(
                c.iter()
                    .map(|(k, v)| format!("{}={}", escape(k), escape(v)))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            Selector::Named(_) => None,
        }
    }

    /// 存进元数据库的写法：标签条件照 [`Selector::conditions_text`]，点名的写成
    /// `location:id,id`。只给存和读用，用户不写它。
    pub fn to_stored(&self) -> String {
        self.conditions_text().unwrap_or_else(|| {
            let ids: Vec<String> = self.named_ids().map(|id| id.to_string()).collect();
            format!("{NAMED}{}", ids.join(","))
        })
    }

    /// 存下来的点名的写法；不是这种写法时 `None`，写法不对时 `Some(None)`。
    pub(crate) fn parse_named(s: &str) -> Option<Option<Self>> {
        let ids = s.strip_prefix(NAMED).filter(|r| !r.contains('='))?;
        Some(
            ids.split(',')
                .map(LocationId::parse)
                .collect::<Option<BTreeSet<_>>>()
                .map(Selector::Named),
        )
    }

    /// 给人看的写法：标签条件原样，点名的写存储位置现在的名字。
    pub fn text(&self, names: &LocationNames) -> String {
        self.conditions_text().unwrap_or_else(|| {
            self.named_ids()
                .map(|id| names.show(id))
                .collect::<Vec<_>>()
                .join("、")
        })
    }
}

/// 各存储位置现在的名字，显示点名的选择器用。
#[derive(Clone, Debug, Default)]
pub struct LocationNames(BTreeMap<LocationId, String>);

impl LocationNames {
    pub fn get(&self, id: LocationId) -> Option<&str> {
        self.0.get(&id).map(String::as_str)
    }

    /// 名字；已经移除的写成“已移除的存储位置”加 id 的开头，几个移除了的分得开。
    pub fn show(&self, id: LocationId) -> String {
        self.get(id).map_or_else(
            || format!("已移除的存储位置 {}", &id.to_string()[..8]),
            str::to_string,
        )
    }
}

impl FromIterator<(LocationId, String)> for LocationNames {
    fn from_iter<T: IntoIterator<Item = (LocationId, String)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl From<&[LocationInfo]> for LocationNames {
    fn from(locations: &[LocationInfo]) -> Self {
        locations.iter().map(|l| (l.id, l.name.clone())).collect()
    }
}

fn escape(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains(['\\', ',']) {
        s.replace('\\', "\\\\").replace(',', "\\,").into()
    } else {
        s.into()
    }
}

/// 按没有转义的逗号把选择器的写法分成一个个条件，各段原样（转义还在）。
pub fn split_conditions(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut escaped) = (0, false);
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            ',' => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// 去掉转义：`\,` 是逗号，`\\` 是反斜杠；反斜杠后面是别的字符（或者在末尾）时原样留着。
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next @ ('\\' | ',')) = chars.peek()
        {
            out.push(next);
            chars.next();
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    /// 从符合条件的存储位置里挑 n 个。
    N(usize),
    /// 每个符合条件的存储位置各一份（带分散条件时，每个取值一份）。
    All,
}

/// 一条持久副本的要求：`n of 选择器`，可带分散条件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplicaRequirementClause {
    pub count: Count,
    pub selector: Selector,
    /// 标签 `键` 取值相同的存储位置至多选一个。
    pub spread_by: Option<String>,
}

impl ReplicaRequirementClause {
    pub fn n_of(n: usize, selector: Selector) -> Self {
        Self {
            count: Count::N(n),
            selector,
            spread_by: None,
        }
    }

    pub fn all_of(selector: Selector) -> Self {
        Self {
            count: Count::All,
            selector,
            spread_by: None,
        }
    }

    pub fn spread_over(mut self, key: &str) -> Self {
        self.spread_by = Some(key.to_string());
        self
    }
}

/// 保底份数：任何时候至少保有几份互相独立的副本。持久副本和缓存副本都算。
///
/// 按存储位置数；写了计数键时，存储位置标签 `count_by` 取值相同的存储位置只算一份，
/// 缺少这个键的存储位置各算一份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinCopies {
    /// 正整数；零按一处理（至少要有一份）。
    pub copies: usize,
    pub count_by: Option<String>,
}

impl Default for MinCopies {
    fn default() -> Self {
        MinCopies::of(1)
    }
}

/// 按计数键算份数时，一个存储位置属于哪一组：同一组里的副本只算一份。
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CopyGroup {
    /// 计数键取这个值的所有存储位置。
    Value(String),
    /// 没有计数键、或缺少这个键的存储位置，自己一组。
    Location(LocationId),
}

impl MinCopies {
    pub fn of(copies: usize) -> Self {
        Self {
            copies,
            count_by: None,
        }
    }

    pub fn counted_by(mut self, key: &str) -> Self {
        self.count_by = Some(key.to_string());
        self
    }

    /// 实际要求的份数：不少于一份。
    pub fn required(&self) -> usize {
        self.copies.max(1)
    }

    /// 存储位置 `id` 上的副本算在哪一组。视图里没有的存储位置自己一组。
    pub fn group(&self, locations: &[LocationInfo], id: LocationId) -> CopyGroup {
        match locations.iter().find(|l| l.id == id) {
            Some(l) => self.group_of(l),
            None => CopyGroup::Location(id),
        }
    }

    /// 这个存储位置上的副本算在哪一组。
    pub fn group_of(&self, location: &LocationInfo) -> CopyGroup {
        self.count_by
            .as_ref()
            .and_then(|key| location.tags.get(key))
            .map_or(CopyGroup::Location(location.id), |v| {
                CopyGroup::Value(v.clone())
            })
    }

    /// 这些存储位置上各有一份副本时，按计数键算是几份。
    pub fn count(
        &self,
        locations: &[LocationInfo],
        at: impl IntoIterator<Item = LocationId>,
    ) -> usize {
        at.into_iter()
            .map(|id| self.group(locations, id))
            .collect::<BTreeSet<_>>()
            .len()
    }
}

/// 缓存要求：一个副本要求（一组条目，希望在哪些存储位置各留一份缓存副本），加上有效期。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheRequirement {
    pub clauses: Vec<ReplicaRequirementClause>,
    pub ttl: std::time::Duration,
}

/// 写策略：写入时同时写哪些副本。写成的副本达到保底份数才回报完成。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WritePolicy {
    /// 写入时同时直接写几份持久副本，其余由调和器补齐。`All` 是持久副本要求规划出的全部；
    /// 大于规划出的份数时等同于全部。`N(0)` 只在配了写缓存时有意义：写入时只写写缓存。
    /// 这个份数不够达到保底份数时，按达到保底需要的份数写。
    pub concurrent_copies: Count,
    /// 写缓存：写入时总是同时按它写好全部缓存副本，不算在 `concurrent_copies` 里。
    /// 它要求的存储位置现在都不能接收新数据时按没有处理。
    pub cache: Option<CacheRequirement>,
}

impl Default for WritePolicy {
    /// 同时写全部，不用写缓存。
    fn default() -> Self {
        Self {
            concurrent_copies: Count::All,
            cache: None,
        }
    }
}

/// 策略是一个值：持久副本要求（一组条目）、保底份数、读缓存和写策略。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub durable_requirement: Vec<ReplicaRequirementClause>,
    pub min_copies: MinCopies,
    /// 读到没有缓存副本的 object 时，按它在这些存储位置建缓存副本。
    pub read_cache: Option<CacheRequirement>,
    pub write: WritePolicy,
}

impl Policy {
    /// 只给出持久副本要求，其余取默认：保底一份、同时写全部、不用缓存。
    pub fn new(durable_requirement: Vec<ReplicaRequirementClause>) -> Self {
        Self {
            durable_requirement,
            min_copies: MinCopies::default(),
            read_cache: None,
            write: WritePolicy::default(),
        }
    }

    /// 没有命名层时用的固定策略：任意一个存储位置存一份。
    pub fn single_copy_anywhere() -> Self {
        Self::new(vec![ReplicaRequirementClause::n_of(1, Selector::any())])
    }
}

/// 用户设置的期望状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesiredState {
    /// 待启用：添加了，还没有启用过。什么都不往这里放，条目和备用存储位置都不算它。
    Pending,
    Enabled,
    ReadOnly,
    /// 下线：按离线处理，已有副本仍算已满足、暂不可用。
    Offline,
    /// 排空：其上的副本不再算满足要求，会被放置到别处。
    Drained,
}

impl DesiredState {
    /// 给人看的说法。排空是目标：搬完了的说成“已排空”，见 [`crate::locations::desired_text`]。
    pub fn label(self) -> &'static str {
        match self {
            DesiredState::Pending => "待启用",
            DesiredState::Enabled => "启用",
            DesiredState::ReadOnly => "只读",
            DesiredState::Offline => "下线",
            DesiredState::Drained => "排空中",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObservedState {
    Online,
    Offline,
}

/// 存储位置视图里的一个存储位置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationInfo {
    pub id: LocationId,
    pub name: String,
    pub tags: Tags,
    pub desired: DesiredState,
    /// 排空时可以用备用存储位置：保底份数需要、别处放不下的副本放到那里，排空因此能完成。
    /// 只在期望状态是排空时有意义；为假时这样的副本留在这里，排空不会完成。
    pub drain_fallback: bool,
    pub observed: ObservedState,
    /// 可用空间；`None` 表示未知。
    pub free: Option<u64>,
    /// 生效的保留空间（字节）：可用空间不高于它时不再往这里放新数据。0 表示不保留。
    pub reserve: u64,
    /// 正在合并的占着、做完就还回来的已经算进 `free`。删掉了、还占着的字节数，要合并才腾得出来（见
    /// [`crate::storage::Stat::reclaimable`]），删掉就腾出来的没有。
    pub reclaimable: Option<u64>,
    /// 其中现在合并就能腾出来的：为腾空间淘汰副本时先算上它。
    pub merge_gain: u64,
    /// 往这里写的每份副本比内容多占的字节：加密的存储位置上不是 0。
    pub overhead: u64,
}

impl LocationInfo {
    pub fn new(id: LocationId, name: &str) -> Self {
        Self {
            id,
            name: name.to_string(),
            tags: Tags::new(),
            desired: DesiredState::Enabled,
            drain_fallback: true,
            observed: ObservedState::Online,
            free: None,
            reserve: 0,
            reclaimable: None,
            merge_gain: 0,
            overhead: 0,
        }
    }

    /// 填上空间：`st` 是最近查到的，保留空间按设置和合并要留的算。
    pub fn with_space(mut self, st: &Stat, own: Option<Reserve>, global: Option<Reserve>) -> Self {
        let merge = st.merge.unwrap_or_default();
        self.free = st.free.map(|f| f.saturating_add(merge.copied));
        self.reserve = effective(own, global, st.total, merge.keep_free).2;
        self.reclaimable = st.reclaimable;
        self.merge_gain = merge.gain;
        self
    }

    pub fn tag(mut self, key: &str, value: &str) -> Self {
        self.tags.insert(key.to_string(), value.to_string());
        self
    }

    /// 条目匹配存储位置时算不算它：待启用的、排空中的不算。
    pub fn participates(&self) -> bool {
        !matches!(self.desired, DesiredState::Pending | DesiredState::Drained)
    }

    /// 能接受新写入：期望状态是启用、在线、可用空间高于保留空间（不知道可用空间时算有）。
    pub fn writable(&self) -> bool {
        self.desired == DesiredState::Enabled
            && self.observed == ObservedState::Online
            && self.has_room()
    }

    /// 可用空间高于保留空间（不保留时就是还没满）；不知道可用空间时算有。
    pub fn has_room(&self) -> bool {
        self.free.is_none_or(|f| f > self.reserve)
    }

    /// 触到保留空间：设了保留空间，可用空间已经不高于它。
    pub fn reserve_hit(&self) -> bool {
        self.reserve > 0 && !self.has_room()
    }

    /// 正在排空，而且这次排空不用备用存储位置：保底份数需要、别处放不下的副本留在这里。
    pub fn drains_without_fallback(&self) -> bool {
        self.desired == DesiredState::Drained && !self.drain_fallback
    }

    /// 其上的已有副本现在读得到。
    pub fn available(&self) -> bool {
        self.observed == ObservedState::Online && self.desired != DesiredState::Offline
    }
}

/// 提供存储位置视图。由存储位置管理实现，数据层只读取。
pub trait Locations: Send + Sync {
    fn locations(&self) -> Vec<LocationInfo>;

    /// 往这个存储位置的调用不用再等了：它已经判定离线（正在确认的、只是慢的不算），调用不知道
    /// 还会不会返回。
    fn lost(&self, _: LocationId) -> bool {
        false
    }
}

/// 提供策略。由使用数据层的一方实现，数据层不保存策略定义。
///
/// 读不出策略时返回错误，不退回某个默认值：按错的策略调和会把多出的副本当多余的去掉。
/// 数据层遇到错误时，写入失败，调和、淘汰跳过这个 object，留到下一次。
pub trait PolicyProvider: Send + Sync {
    fn policy_of(&self, blob: crate::data::BlobId) -> Result<Policy, crate::data::DataError>;

    /// 一次问很多个：给每个 blob 的策略调用一次 `each`。
    fn policies_of(
        &self,
        blobs: &[crate::data::BlobId],
        each: &mut dyn FnMut(crate::data::BlobId, Policy),
    ) -> Result<(), crate::data::DataError> {
        for &blob in blobs {
            each(blob, self.policy_of(blob)?);
        }
        Ok(())
    }
}

/// 提供备用存储位置：持久副本要求和写缓存凑不够保底份数时临时放副本的存储位置。它是整个文件系统的
/// 一个设置，不属于策略，由使用数据层的一方实现；`None` 表示不用。
pub trait FallbackProvider: Send + Sync {
    fn fallback_locations(&self) -> Option<Selector>;
}

/// 固定的备用存储位置设置。
pub struct FixedFallback(pub Option<Selector>);

impl FallbackProvider for FixedFallback {
    fn fallback_locations(&self) -> Option<Selector> {
        self.0.clone()
    }
}

/// 对所有 blob 返回同一个策略。
pub struct FixedPolicy(pub Policy);

impl PolicyProvider for FixedPolicy {
    fn policy_of(&self, _: crate::data::BlobId) -> Result<Policy, crate::data::DataError> {
        Ok(self.0.clone())
    }
}

/// 每条要求的规划结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClausePlan {
    /// 需要几份（`all` 为符合条件的存储位置数或取值数，点名的里面已经移除的也各算一份）。
    pub needed: usize,
    /// 已经分配到的存储位置数（已有副本加要新增的）。
    pub assigned: usize,
    /// 其中已有副本的存储位置数。
    pub have: usize,
    /// 已有副本里，所在存储位置现在读不到的份数。
    pub have_unavailable: usize,
    /// 还缺的份数里，因为符合条件的存储位置离线、不可写，或者那里有这个 object 被隔离的副本
    /// 而暂时补不了的份数。
    pub waiting: usize,
    /// 没有任何存储位置符合选择器。
    pub no_match: bool,
    /// 点名的存储位置里已经移除的个数。不是零时提示用户改掉副本要求；达没达成照样只看份数
    /// （`all` 的把它们也算进要的份数，所以达不成）。
    pub removed: usize,
    /// 有符合条件的存储位置缺少分散用的标签键。
    pub spread_key_missing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// 每条要求分到的存储位置（与策略里的要求同序）。
    pub assigned: Vec<Vec<LocationId>>,
    /// 需要新增副本的存储位置。
    pub add: Vec<LocationId>,
    /// 已有、但不满足任何要求的副本所在的存储位置。
    pub surplus: Vec<LocationId>,
    pub clauses: Vec<ClausePlan>,
}

impl Plan {
    /// 每条要求都达成了：要的份数都分配满了。多余的副本、排空中的存储位置上的副本这时才能去掉。
    /// 点名了已经移除的存储位置的条目，剩下的凑得满就算达成，另外提示（见 [`ClausePlan::removed`]）。
    pub fn full(&self) -> bool {
        self.clauses
            .iter()
            .all(|r| r.assigned >= r.needed && !r.no_match)
    }

    /// 已经分配的副本里，现在读不到的份数。
    pub fn unavailable(&self) -> usize {
        self.clauses.iter().map(|r| r.have_unavailable).sum()
    }
}

// ---- 最小费用最大流 ----

struct Edge {
    to: usize,
    cap: i64,
    cost: i64,
}

struct Flow {
    edges: Vec<Edge>,
    graph: Vec<Vec<usize>>,
}

impl Flow {
    fn new(nodes: usize) -> Self {
        Self {
            edges: Vec::new(),
            graph: vec![Vec::new(); nodes],
        }
    }

    /// 返回正向边的编号；反向边是编号加一。
    fn add(&mut self, from: usize, to: usize, cap: i64, cost: i64) -> usize {
        let id = self.edges.len();
        self.edges.push(Edge { to, cap, cost });
        self.edges.push(Edge {
            to: from,
            cap: 0,
            cost: -cost,
        });
        self.graph[from].push(id);
        self.graph[to].push(id + 1);
        id
    }

    fn flow_on(&self, edge: usize) -> i64 {
        self.edges[edge + 1].cap
    }

    /// 反复沿费用最小的增广路推流，直到不能再增广。
    fn run(&mut self, source: usize, sink: usize) {
        let n = self.graph.len();
        loop {
            let mut dist = vec![i64::MAX; n];
            let mut prev: Vec<Option<usize>> = vec![None; n];
            let mut in_queue = vec![false; n];
            let mut queue = std::collections::VecDeque::new();
            dist[source] = 0;
            queue.push_back(source);
            while let Some(u) = queue.pop_front() {
                in_queue[u] = false;
                for &e in &self.graph[u] {
                    let edge = &self.edges[e];
                    if edge.cap > 0 && dist[u] != i64::MAX && dist[u] + edge.cost < dist[edge.to] {
                        dist[edge.to] = dist[u] + edge.cost;
                        prev[edge.to] = Some(e);
                        if !in_queue[edge.to] {
                            in_queue[edge.to] = true;
                            queue.push_back(edge.to);
                        }
                    }
                }
            }
            if dist[sink] == i64::MAX {
                return;
            }
            let mut v = sink;
            while let Some(e) = prev[v] {
                self.edges[e].cap -= 1;
                self.edges[e ^ 1].cap += 1;
                v = self.edges[e ^ 1].to;
            }
        }
    }
}

/// 规划。`existing` 是该 object 已有的持久副本所在的存储位置。
///
/// 目标按先后：让尽可能多的要求得到满足；规划出的副本按计数键算尽量达到保底份数；
/// 尽量保留已有的副本；选可用空间多的存储位置。前一个目标分不出高下时才看后一个。
pub fn plan(policy: &Policy, locations: &[LocationInfo], existing: &[LocationId]) -> Plan {
    plan_with(
        policy,
        locations,
        existing,
        &BTreeSet::new(),
        &BTreeSet::new(),
    )
}

/// 同 [`plan`]，另外知道 `no_new` 这几个存储位置上不能给这个 object 放新副本（那里有它被隔离的
/// 副本，同一个 object 在一个存储位置上只能有一个文件）。它们照旧算符合条件的存储位置：
/// `all` 的条目把它们算进需要的份数，所以这样的条目不会显示成已经满足；缺的份数里
/// 它们算作暂时补不了的。
pub fn plan_avoiding(
    policy: &Policy,
    locations: &[LocationInfo],
    existing: &[LocationId],
    no_new: &BTreeSet<LocationId>,
) -> Plan {
    plan_with(policy, locations, existing, &BTreeSet::new(), no_new)
}

/// 同 [`plan`]，另外知道 `covered` 这几组里已经有别的副本（写入时同时写的写缓存副本）：
/// 在保底份数的目标分不出高下时，优先选不在这几组里的存储位置，让持久副本和那些副本合起来
/// 按计数键算的份数尽量多。它排在保底份数之后，所以不会让规划出的持久副本自己凑出的份数变少，
/// 调和器之后不带 `covered` 重新规划时不会因此搬动副本。
pub fn plan_beside(
    policy: &Policy,
    locations: &[LocationInfo],
    existing: &[LocationId],
    covered: &BTreeSet<CopyGroup>,
) -> Plan {
    plan_with(policy, locations, existing, covered, &BTreeSet::new())
}

fn plan_with(
    policy: &Policy,
    locations: &[LocationInfo],
    existing: &[LocationId],
    covered: &BTreeSet<CopyGroup>,
    no_new: &BTreeSet<LocationId>,
) -> Plan {
    let existing: BTreeSet<LocationId> = existing.iter().copied().collect();
    // 能不能往这里放一份新的。
    let can_add = |loc: &LocationInfo| loc.writable() && !no_new.contains(&loc.id);
    // 可用空间多的排在前面，空间相同按 id，结果确定。
    let mut rank: Vec<usize> = (0..locations.len()).collect();
    rank.sort_by(|&a, &b| {
        let (la, lb) = (&locations[a], &locations[b]);
        lb.free
            .unwrap_or(u64::MAX)
            .cmp(&la.free.unwrap_or(u64::MAX))
            .then(la.id.cmp(&lb.id))
    });
    let mut rank_of = vec![0usize; locations.len()];
    for (r, &i) in rank.iter().enumerate() {
        rank_of[i] = r;
    }

    let req_count = policy.durable_requirement.len();
    let mut result = Plan {
        assigned: vec![Vec::new(); req_count],
        clauses: vec![ClausePlan::default(); req_count],
        ..Plan::default()
    };

    // 节点编号：0 源，1 汇，之后是 要求、(要求,组)、存储位置。
    let mut next = 2;
    let source = 0;
    let sink = 1;
    let req_node: Vec<usize> = (0..req_count)
        .map(|_| {
            next += 1;
            next - 1
        })
        .collect();
    let loc_node: Vec<usize> = (0..locations.len())
        .map(|_| {
            next += 1;
            next - 1
        })
        .collect();
    // 每条要求的分组：键是分散取值（没有该键的存储位置各自一组），值是该组的存储位置下标。
    let mut group_defs: Vec<Vec<Vec<usize>>> = Vec::new();
    for (ri, req) in policy.durable_requirement.iter().enumerate() {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (li, loc) in locations.iter().enumerate() {
            if !loc.participates() || !req.selector.matches(loc) {
                continue;
            }
            let key = match &req.spread_by {
                Some(k) => match loc.tags.get(k) {
                    Some(v) => format!("v:{v}"),
                    None => {
                        result.clauses[ri].spread_key_missing = true;
                        format!("u:{li}")
                    }
                },
                None => format!("u:{li}"),
            };
            groups.entry(key).or_default().push(li);
        }
        group_defs.push(groups.into_values().collect());
    }
    let group_node: Vec<Vec<usize>> = group_defs
        .iter()
        .map(|gs| {
            gs.iter()
                .map(|_| {
                    next += 1;
                    next - 1
                })
                .collect()
        })
        .collect();

    // 保底份数用的节点：每个计数组一个，另加 `fresh` 和 `join`。
    let min = &policy.min_copies;
    let need = min.required() as i64;
    let mut copy_groups: Vec<CopyGroup> = Vec::new();
    let copy_group_of: Vec<usize> = locations
        .iter()
        .map(|l| {
            let g = min.group_of(l);
            copy_groups.iter().position(|x| *x == g).unwrap_or_else(|| {
                copy_groups.push(g);
                copy_groups.len() - 1
            })
        })
        .collect();
    let copy_node: Vec<usize> = (0..copy_groups.len())
        .map(|_| {
            next += 1;
            next - 1
        })
        .collect();
    let (fresh, join) = (next, next + 1);
    next += 2;
    // 费用分层，上一层的一份抵得过下面各层的总和：
    // 新增一份副本（`new_cost`）大于所有可用空间名次之和；`beside_bonus` 大于新增副本的费用总和；
    // `copy_bonus` 大于 `beside_bonus` 的总和加新增副本的费用总和。
    let count = locations.len() as i64;
    let new_cost = count * count + 1;
    let beside_bonus = count * (new_cost + count) + 1;
    let copy_bonus = (count + 1) * beside_bonus;

    let mut flow = Flow::new(next);
    let mut location_edges: Vec<Vec<(usize, usize)>> = vec![Vec::new(); req_count]; // (边编号, 存储位置下标)
    for (ri, req) in policy.durable_requirement.iter().enumerate() {
        let groups = &group_defs[ri];
        let matching: usize = groups.iter().map(Vec::len).sum();
        let removed = req.selector.removed(locations);
        let needed = match req.count {
            Count::N(n) => n,
            Count::All => (groups.len() + removed).max(1),
        };
        result.clauses[ri].needed = needed;
        result.clauses[ri].removed = removed;
        result.clauses[ri].no_match = matching == 0;
        flow.add(source, req_node[ri], needed as i64, 0);
        for (gi, members) in groups.iter().enumerate() {
            flow.add(req_node[ri], group_node[ri][gi], 1, 0);
            for &li in members {
                let loc = &locations[li];
                let has = existing.contains(&loc.id);
                if !has && !can_add(loc) {
                    continue;
                }
                let cost = if has {
                    0
                } else {
                    new_cost + rank_of[li] as i64
                };
                let e = flow.add(group_node[ri][gi], loc_node[li], 1, cost);
                location_edges[ri].push((e, li));
            }
        }
    }
    // 保底份数：存储位置按计数键分组，每组的第一份经过 `gate` 到 `join` 再到汇，其余直接到汇。
    // `join` 到汇有 `need` 个带奖励的容量：有副本的组里至多 `need` 组拿到奖励。
    // 不在 `covered` 里的组，第一份先经过 `fresh`，那里另有一份较小的奖励，
    // 至多给 `need - covered.len()` 组。
    for (li, &n) in loc_node.iter().enumerate() {
        flow.add(n, copy_node[copy_group_of[li]], 1, 0);
    }
    for (g, group) in copy_groups.iter().enumerate() {
        flow.add(copy_node[g], sink, count, 0);
        let gate = if covered.contains(group) { join } else { fresh };
        flow.add(copy_node[g], gate, 1, 0);
    }
    flow.add(
        fresh,
        join,
        need.saturating_sub(covered.len() as i64),
        -beside_bonus,
    );
    flow.add(fresh, join, count, 0);
    flow.add(join, sink, need, -copy_bonus);
    flow.add(join, sink, count, 0);
    flow.run(source, sink);

    let mut used: BTreeSet<LocationId> = BTreeSet::new();
    for ri in 0..req_count {
        for &(e, li) in &location_edges[ri] {
            if flow.flow_on(e) > 0 {
                let loc = &locations[li];
                result.assigned[ri].push(loc.id);
                used.insert(loc.id);
                let rp = &mut result.clauses[ri];
                rp.assigned += 1;
                if existing.contains(&loc.id) {
                    rp.have += 1;
                    if !loc.available() {
                        rp.have_unavailable += 1;
                    }
                } else {
                    result.add.push(loc.id);
                }
            }
        }
        let rp = &mut result.clauses[ri];
        // 缺的份数里，符合条件但暂时不能放新副本的存储位置（离线、只读、没空间，或者那里有
        // 这个 object 被隔离的副本）数量。
        let shortfall = rp.needed.saturating_sub(rp.assigned);
        let blocked = group_defs[ri]
            .iter()
            .flatten()
            .filter(|&&li| {
                let loc = &locations[li];
                !used.contains(&loc.id) && !existing.contains(&loc.id) && !can_add(loc)
            })
            .count();
        rp.waiting = shortfall.min(blocked);
    }
    result.add.sort();
    result.surplus = existing
        .iter()
        .filter(|id| !used.contains(id))
        .copied()
        .collect();
    result
}

/// 要放 `size` 字节时用的存储位置视图：放下之后可用空间仍不低于保留空间的存储位置才算有空间
/// （`writable`）。`allowance` 给出每个存储位置这次可以占用的那部分保留空间（整理用），
/// 参数是那里生效的保留空间。只改 `reserve`，可用空间和别的都不变，挑选的先后照旧。
pub fn needing_room(
    locations: &[LocationInfo],
    size: u64,
    allowance: impl Fn(u64) -> u64,
) -> Vec<LocationInfo> {
    locations
        .iter()
        .cloned()
        .map(|mut l| {
            // 可用空间要高于“保留值减可占用的部分，再加 size - 1”，即放下之后不低于前者。
            l.reserve = l
                .reserve
                .saturating_sub(allowance(l.reserve))
                .saturating_add(size.saturating_add(l.overhead).saturating_sub(1));
            l
        })
        .collect()
}

/// 按配置算时用的存储位置视图：所有存储位置都当作在线、可写、有空间，待启用的、排空中的照旧不算。
/// 用来判断一个策略按配置凑得出几份，不受存储位置暂时离线或写满的影响。
pub fn by_configuration(locations: &[LocationInfo]) -> Vec<LocationInfo> {
    locations
        .iter()
        .cloned()
        .map(|mut l| {
            if l.participates() {
                l.desired = DesiredState::Enabled;
            }
            l.observed = ObservedState::Online;
            l.free = None;
            l
        })
        .collect()
}

/// 排空 `loc` 时，持久副本要求是不是因为有条目点名了它才凑不满：按配置（都在线、可写、有空间）算，
/// 点名它的条目少了它就缺份数。点名的里面还有别的能放、只是现在离线或写满的不算；缺份数只是
/// 因为按标签的条目匹配到它的也不算。
pub fn drain_stuck_by_naming(policy: &Policy, locations: &[LocationInfo], loc: LocationId) -> bool {
    let clauses = &policy.durable_requirement;
    if !clauses
        .iter()
        .any(|c| c.selector.named_ids().any(|id| id == loc))
    {
        return false;
    }
    let mut view = by_configuration(locations);
    // 按标签的条目照排空时的样子固定下来：不管 `loc` 排不排空都不选它，剩下的差别都来自点名。
    let fixed = clauses.iter().cloned().map(|mut c| {
        if matches!(c.selector, Selector::Tags(_)) {
            let others = view
                .iter()
                .filter(|l| l.id != loc && c.selector.matches(l))
                .map(|l| l.id);
            c.selector = Selector::named(others);
        }
        c
    });
    let mut fixed_policy = policy.clone();
    fixed_policy.durable_requirement = fixed.collect();
    let mut missing = |desired| -> usize {
        for l in view.iter_mut().filter(|l| l.id == loc) {
            l.desired = desired;
        }
        let plan = plan(&fixed_policy, &view, &[]);
        let short = plan
            .clauses
            .iter()
            .map(|c| c.needed.saturating_sub(c.assigned));
        short.sum()
    };
    missing(DesiredState::Drained) > missing(DesiredState::Enabled)
}

/// 写入时要写的一份副本。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteTarget {
    pub location: LocationId,
    /// 写成的是带有效期的缓存副本（写缓存要求的、持久副本要求没有选中的存储位置）。
    pub cache: bool,
}

/// 写入一个新 object 时写哪些副本。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteTargets {
    /// 同时写的副本：先是写缓存要求的全部，再是挑出的持久副本。
    pub at_once: Vec<WriteTarget>,
    /// 规划里有、这次不同时写的持久副本，按挑选的先后。留给调和器；同时写的有失败、
    /// 还达不到保底份数时从这里补。
    pub deferred: Vec<LocationId>,
    /// 同时写的都写成时，按计数键算是几份。
    pub copies: usize,
    /// 连 `deferred` 也都写成时，按计数键算是几份。
    pub reachable: usize,
    /// 同时写的持久副本里，超出写策略给的份数、为达到保底份数才加上的份数。
    pub raised_by: usize,
    /// 配了写缓存，但它要求的存储位置现在都不能接收新数据：按没有写缓存处理。
    pub cache_unavailable: bool,
}

/// 按写策略和保底份数挑出写入时同时写的副本。不改变任何状态。
///
/// 写缓存要求的存储位置总是全部写，其中被持久副本要求选中的直接写成持久副本；规划持久副本时
/// 尽量避开写缓存副本所在的计数组（见 [`plan_beside`]）。持久副本按写策略
/// 给的份数挑，先挑能让保底计数多出一份的，其次可用空间多的；这些加上写缓存还达不到
/// 保底份数时，接着挑能让保底计数多出一份的，直到达到或者挑完。
pub fn write_targets(policy: &Policy, locations: &[LocationInfo]) -> WriteTargets {
    pick_write_targets(policy, locations, None)
}

/// 只挑达到保底份数必须写的那几份：回报之后还在写的副本要把数据留在内存里，这些内存
/// 占满时用它，别的副本这次不写。写缓存和持久副本都只在能让保底计数多出一份时才挑，
/// 并且先挑不在 `busy` 里的存储位置——`busy` 是还有写入没结束的存储位置，多半就是慢的那些，
/// 等它们会拖住这次写入。
pub fn needed_write_targets(
    policy: &Policy,
    locations: &[LocationInfo],
    busy: &BTreeSet<LocationId>,
) -> WriteTargets {
    pick_write_targets(policy, locations, Some(busy))
}

fn pick_write_targets(
    policy: &Policy,
    locations: &[LocationInfo],
    needed_only: Option<&BTreeSet<LocationId>>,
) -> WriteTargets {
    let min = &policy.min_copies;
    let need = min.required();
    let is_busy = |id: &LocationId| needed_only.is_some_and(|busy| busy.contains(id));
    let mut cache_targets = match &policy.write.cache {
        Some(spec) => {
            let mut only = Policy::new(spec.clauses.clone());
            only.min_copies = min.clone();
            plan(&only, locations, &[]).add
        }
        None => Vec::new(),
    };
    let cache_unavailable = policy.write.cache.is_some() && cache_targets.is_empty();
    let mut groups: BTreeSet<CopyGroup> = BTreeSet::new();
    if needed_only.is_some() {
        cache_targets.sort_by_key(|id| (is_busy(id), *id));
        cache_targets.retain(|id| groups.len() < need && groups.insert(min.group(locations, *id)));
    } else {
        groups.extend(cache_targets.iter().map(|id| min.group(locations, *id)));
    }
    // 持久副本尽量不和写缓存的副本落在同一个计数组里，两者合起来才凑得出更多份。
    let planned: BTreeSet<LocationId> = plan_beside(policy, locations, &[], &groups)
        .add
        .into_iter()
        .collect();
    let mut out = WriteTargets {
        cache_unavailable,
        ..WriteTargets::default()
    };
    for id in &cache_targets {
        out.at_once.push(WriteTarget {
            location: *id,
            cache: !planned.contains(id),
        });
    }
    let free_of = |id: LocationId| {
        locations
            .iter()
            .find(|l| l.id == id)
            .and_then(|l| l.free)
            .unwrap_or(u64::MAX)
    };
    let mut rest: Vec<LocationId> = planned
        .into_iter()
        .filter(|id| !cache_targets.contains(id))
        .collect();
    let want = match (needed_only, policy.write.concurrent_copies) {
        (Some(_), _) => 0,
        (None, Count::All) => rest.len(),
        (None, Count::N(n)) => n.min(rest.len()),
    };
    // 每挑一个，哪些还能让保底计数多出一份就变了，所以逐个重新挑。
    let next = |rest: &[LocationId], groups: &BTreeSet<CopyGroup>| {
        rest.iter()
            .enumerate()
            .min_by_key(|(_, id)| {
                (
                    groups.contains(&min.group(locations, **id)),
                    is_busy(id),
                    std::cmp::Reverse(free_of(**id)),
                    **id,
                )
            })
            .map(|(i, id)| (i, !groups.contains(&min.group(locations, *id))))
    };
    let mut taken = 0;
    while let Some((i, adds)) = next(&rest, &groups) {
        if taken >= want && (groups.len() >= need || !adds) {
            break;
        }
        let id = rest.remove(i);
        groups.insert(min.group(locations, id));
        out.at_once.push(WriteTarget {
            location: id,
            cache: false,
        });
        if taken >= want {
            out.raised_by += 1;
        }
        taken += 1;
    }
    out.copies = groups.len();
    while let Some((i, _)) = next(&rest, &groups) {
        let id = rest.remove(i);
        groups.insert(min.group(locations, id));
        out.deferred.push(id);
    }
    out.reachable = groups.len();
    out
}

/// 往备用存储位置放哪几份，让保底计数达到 `need`。不改变任何状态。
///
/// `holding` 是这个 object 已有（或这次已经要写）副本的存储位置：它们的计数组已经算过，
/// 它们自己也不再挑。`exclude` 是这次不能放的存储位置（试过没写成的、有这个 object 被隔离的
/// 副本的）。只在符合选择器、能接受新写入（启用、在线、有空间；排空中的不算）的存储位置里挑，
/// 每次挑可用空间最多的、能让保底计数多出一份的那个，空间相同按 id；够了就停。
/// 凑不够时返回能挑出的全部，由调用方决定用不用。没有条件的选择器不挑任何存储位置：
/// 备用存储位置没有“所有存储位置”的写法。
pub fn fallback_targets(
    selector: &Selector,
    min: &MinCopies,
    locations: &[LocationInfo],
    holding: &[LocationId],
    exclude: &BTreeSet<LocationId>,
    need: usize,
) -> Vec<LocationId> {
    if selector.is_any() {
        return Vec::new();
    }
    let mut groups: BTreeSet<CopyGroup> =
        holding.iter().map(|id| min.group(locations, *id)).collect();
    let mut candidates: Vec<&LocationInfo> = locations
        .iter()
        .filter(|l| {
            selector.matches(l)
                && l.writable()
                && !holding.contains(&l.id)
                && !exclude.contains(&l.id)
        })
        .collect();
    candidates.sort_by_key(|l| (std::cmp::Reverse(l.free.unwrap_or(u64::MAX)), l.id));
    let mut picked = Vec::new();
    for l in candidates {
        if groups.len() >= need {
            break;
        }
        if groups.insert(min.group_of(l)) {
            picked.push(l.id);
        }
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn lid(n: u8) -> LocationId {
        LocationId([n; 16])
    }

    fn loc(n: u8) -> LocationInfo {
        LocationInfo::new(lid(n), &format!("l{n}"))
    }

    fn policy(reqs: Vec<ReplicaRequirementClause>) -> Policy {
        Policy::new(reqs)
    }

    #[test]
    fn a_location_at_or_below_its_reserve_is_not_writable() {
        let mut a = loc(1);
        assert!(a.writable() && !a.reserve_hit());
        a.free = Some(0);
        assert!(
            !a.writable() && !a.reserve_hit(),
            "写满了，不是触到保留空间"
        );
        a.reserve = 100;
        a.free = Some(101);
        assert!(a.writable() && !a.reserve_hit());
        a.free = Some(100);
        assert!(!a.writable() && a.reserve_hit());
        a.free = None;
        assert!(a.writable(), "不知道可用空间时照旧算有");
        // 要放 10 字节：放下之后不低于保留空间才算有空间；整理可以占用的部分从保留值里扣。
        a.free = Some(109);
        assert!(!needing_room(std::slice::from_ref(&a), 10, |_| 0)[0].writable());
        a.free = Some(110);
        assert!(needing_room(std::slice::from_ref(&a), 10, |_| 0)[0].writable());
        a.free = Some(85);
        assert!(needing_room(std::slice::from_ref(&a), 10, |r| r / 4)[0].writable());
        a.free = Some(84);
        assert!(!needing_room(std::slice::from_ref(&a), 10, |r| r / 4)[0].writable());
        // 不保留时就是放得下。
        let mut b = loc(2);
        b.free = Some(10);
        assert!(needing_room(std::slice::from_ref(&b), 10, |_| 0)[0].writable());
        assert!(!needing_room(std::slice::from_ref(&b), 11, |_| 0)[0].writable());
    }

    #[test]
    fn picks_the_roomiest_writable_locations() {
        let mut a = loc(1);
        a.free = Some(10);
        let mut b = loc(2);
        b.free = Some(500);
        let mut c = loc(3);
        c.free = Some(100);
        let p = plan(
            &policy(vec![ReplicaRequirementClause::n_of(2, Selector::any())]),
            &[a, b, c],
            &[],
        );
        assert_eq!(p.add, vec![lid(2), lid(3)]);
        assert!(p.full());
    }

    #[test]
    fn existing_replicas_are_kept_in_preference_to_roomier_locations() {
        let mut a = loc(1);
        a.free = Some(1);
        let mut b = loc(2);
        b.free = Some(1000);
        let p = plan(
            &policy(vec![ReplicaRequirementClause::n_of(1, Selector::any())]),
            &[a, b],
            &[lid(1)],
        );
        assert!(p.add.is_empty());
        assert!(p.surplus.is_empty());
        assert_eq!(p.assigned[0], vec![lid(1)]);
    }

    #[test]
    fn selector_and_shortfall() {
        let ssd = loc(1).tag("media", "ssd");
        let hdd = loc(2).tag("media", "hdd");
        let p = plan(
            &policy(vec![ReplicaRequirementClause::n_of(
                2,
                Selector::tag("media", "ssd"),
            )]),
            &[ssd, hdd],
            &[],
        );
        // 只有一个符合条件的存储位置：放一份，标为未达成。
        assert_eq!(p.add, vec![lid(1)]);
        assert!(!p.full());
        assert_eq!(p.clauses[0].needed, 2);
        assert_eq!(p.clauses[0].assigned, 1);
    }

    #[test]
    fn no_matching_location_is_never_satisfied() {
        let p = plan(
            &policy(vec![ReplicaRequirementClause::all_of(Selector::tag(
                "media", "tape",
            ))]),
            &[loc(1).tag("media", "ssd")],
            &[],
        );
        assert!(!p.full());
        assert!(p.clauses[0].no_match);
    }

    #[test]
    fn spread_puts_copies_on_different_disks() {
        let locs = [
            loc(1).tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b"),
        ];
        let p = plan(
            &policy(vec![
                ReplicaRequirementClause::n_of(2, Selector::any()).spread_over("disk"),
            ]),
            &locs,
            &[],
        );
        assert!(p.full());
        let disks: BTreeSet<_> = p
            .add
            .iter()
            .map(|id| locs.iter().find(|l| l.id == *id).unwrap().tags["disk"].clone())
            .collect();
        assert_eq!(disks.len(), 2);
    }

    #[test]
    fn all_with_spread_takes_one_per_value() {
        let locs = [
            loc(1).tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b"),
        ];
        let p = plan(
            &policy(vec![
                ReplicaRequirementClause::all_of(Selector::any()).spread_over("disk"),
            ]),
            &locs,
            &[lid(2)],
        );
        assert!(p.full());
        assert_eq!(p.clauses[0].needed, 2);
        // 已有的 2 号留着，另一块盘补一份。
        assert_eq!(p.add, vec![lid(3)]);
        assert!(p.surplus.is_empty());
    }

    #[test]
    fn a_missing_spread_key_makes_each_location_its_own_group() {
        let locs = [loc(1), loc(2)];
        let p = plan(
            &policy(vec![
                ReplicaRequirementClause::n_of(2, Selector::any()).spread_over("disk"),
            ]),
            &locs,
            &[],
        );
        assert!(p.full());
        assert!(p.clauses[0].spread_key_missing);
    }

    #[test]
    fn a_drain_is_stuck_by_naming_only_when_the_named_clause_has_nowhere_else() {
        let named = |ids: &[u8]| Selector::named(ids.iter().map(|n| lid(*n)));
        let of = ReplicaRequirementClause::n_of;
        let all = ReplicaRequirementClause::all_of;
        let mut locs = vec![loc(1).tag("t", "a"), loc(2).tag("t", "a"), loc(3)];
        locs[0].desired = DesiredState::Drained;
        // 点名的里面另一个离线：缺份数是因为它离线，不是因为点名。
        locs[1].observed = ObservedState::Offline;
        let stuck = |clauses: Vec<ReplicaRequirementClause>| {
            drain_stuck_by_naming(&policy(clauses), &locs, lid(1))
        };
        assert!(stuck(vec![of(1, named(&[1]))]));
        assert!(stuck(vec![all(named(&[1]))]));
        assert!(stuck(vec![of(2, named(&[1, 2]))]));
        assert!(!stuck(vec![of(1, named(&[1, 2]))]));
        // 排空中的不算在“每个各一份”里，剩下的凑得满。
        assert!(!stuck(vec![all(named(&[1, 2]))]));
        // 没有点名它；或者点名它的凑得满，凑不满的是按标签的。
        assert!(!stuck(vec![of(3, Selector::any())]));
        assert!(!stuck(vec![
            of(2, Selector::tag("t", "a")),
            of(1, named(&[1, 3]))
        ]));
        // 两个条目抢同一个别的存储位置：少了它就缺一份。
        assert!(stuck(vec![of(1, named(&[1, 3])), of(1, named(&[3]))]));
        // 点名的已经移除、本来就缺的，不算在排空的账上。
        assert!(!stuck(vec![all(named(&[2, 9])), of(1, named(&[1, 3]))]));
    }

    #[test]
    fn offline_replicas_still_count_but_are_reported_unavailable() {
        let mut a = loc(1);
        a.observed = ObservedState::Offline;
        let b = loc(2);
        let p = plan(
            &policy(vec![ReplicaRequirementClause::n_of(1, Selector::any())]),
            &[a, b],
            &[lid(1)],
        );
        assert!(p.full());
        assert!(p.add.is_empty(), "不会因为离线就往别处补副本");
        assert_eq!(p.unavailable(), 1);
    }

    #[test]
    fn draining_replicas_are_replaced_elsewhere_and_become_surplus() {
        let mut a = loc(1);
        a.desired = DesiredState::Drained;
        let b = loc(2);
        let p = plan(
            &policy(vec![ReplicaRequirementClause::n_of(1, Selector::any())]),
            &[a, b],
            &[lid(1)],
        );
        assert_eq!(p.add, vec![lid(2)]);
        assert_eq!(p.surplus, vec![lid(1)]);
    }

    #[test]
    fn read_only_and_full_locations_take_no_new_replicas() {
        let mut a = loc(1);
        a.desired = DesiredState::ReadOnly;
        let mut b = loc(2);
        b.free = Some(0);
        let c = loc(3);
        let p = plan(
            &policy(vec![ReplicaRequirementClause::n_of(1, Selector::any())]),
            &[a, b, c],
            &[],
        );
        assert_eq!(p.add, vec![lid(3)]);
    }

    #[test]
    fn all_waits_for_an_offline_location_instead_of_giving_up() {
        let a = loc(1);
        let mut b = loc(2);
        b.observed = ObservedState::Offline;
        let p = plan(
            &policy(vec![ReplicaRequirementClause::all_of(Selector::any())]),
            &[a, b],
            &[],
        );
        assert_eq!(p.add, vec![lid(1)]);
        assert!(!p.full());
        assert_eq!(p.clauses[0].waiting, 1);
    }

    #[test]
    fn a_location_that_takes_no_new_replica_of_this_object_is_passed_over() {
        // 1 号空间最多，本来会先选它；那里有这个 object 被隔离的副本，改选别处。
        let mut a = loc(1);
        a.free = Some(1 << 40);
        let locs = [a, loc(2), loc(3)];
        let two = policy(vec![ReplicaRequirementClause::n_of(2, Selector::any())]);
        let p = plan_avoiding(&two, &locs, &[lid(2)], &BTreeSet::from([lid(1)]));
        assert_eq!(p.add, vec![lid(3)]);
        assert!(p.full());
        assert!(p.surplus.is_empty());

        // 没有别处可放时不满足，缺的那份算作暂时补不了的。
        let p = plan_avoiding(&two, &locs[..2], &[lid(2)], &BTreeSet::from([lid(1)]));
        assert!(p.add.is_empty());
        assert!(!p.full());
        assert_eq!(p.clauses[0].waiting, 1);
    }

    #[test]
    fn all_stays_unsatisfied_while_one_location_takes_no_new_replica() {
        let locs = [loc(1), loc(2)];
        let p = plan_avoiding(
            &policy(vec![ReplicaRequirementClause::all_of(Selector::any())]),
            &locs,
            &[lid(2)],
            &BTreeSet::from([lid(1)]),
        );
        assert!(p.add.is_empty());
        assert_eq!(p.clauses[0].needed, 2);
        assert!(!p.full());
        assert_eq!(p.clauses[0].waiting, 1);
    }

    #[test]
    fn satisfaction_does_not_depend_on_the_order_of_requirements() {
        // 第一条要求如果贪心地拿走唯一的 ssd，第二条就满足不了。
        let locs = [
            loc(1).tag("media", "ssd").tag("disk", "a"),
            loc(2).tag("disk", "a"),
        ];
        let ssd_only = ReplicaRequirementClause::n_of(1, Selector::tag("media", "ssd"));
        let any = ReplicaRequirementClause::n_of(1, Selector::any());
        let p1 = plan(&policy(vec![any.clone(), ssd_only.clone()]), &locs, &[]);
        let p2 = plan(&policy(vec![ssd_only, any]), &locs, &[]);
        assert!(p1.full() && p2.full());
    }

    // ---- 保底份数的计数、写入时同时写哪些副本 ----

    #[test]
    fn copies_are_counted_per_location_or_per_value_of_the_count_key() {
        let locs = [
            loc(1).tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b"),
            loc(4),
        ];
        let all = || locs.iter().map(|l| l.id);
        assert_eq!(MinCopies::of(2).count(&locs, all()), 4);
        let by_disk = MinCopies::of(2).counted_by("disk");
        // 同一块盘上的两份只算一份；没有这个键的存储位置自己算一份。
        assert_eq!(by_disk.count(&locs, all()), 3);
        assert_eq!(by_disk.count(&locs, [lid(1), lid(2)]), 1);
        // 视图里没有的存储位置也各算一份。
        assert_eq!(by_disk.count(&locs, [lid(8), lid(9)]), 2);
        assert_eq!(MinCopies::of(0).required(), 1);
    }

    fn at_once(t: &WriteTargets) -> Vec<(LocationId, bool)> {
        t.at_once.iter().map(|w| (w.location, w.cache)).collect()
    }

    fn ssd_cache() -> Option<CacheRequirement> {
        Some(CacheRequirement {
            clauses: vec![ReplicaRequirementClause::n_of(
                1,
                Selector::tag("media", "ssd"),
            )],
            ttl: std::time::Duration::from_secs(60),
        })
    }

    #[test]
    fn by_default_every_planned_durable_replica_is_written_at_once() {
        let locs = [loc(1), loc(2), loc(3)];
        let t = write_targets(
            &policy(vec![ReplicaRequirementClause::n_of(2, Selector::any())]),
            &locs,
        );
        assert_eq!(at_once(&t), vec![(lid(1), false), (lid(2), false)]);
        assert!(t.deferred.is_empty());
        assert_eq!((t.copies, t.reachable, t.raised_by), (2, 2, 0));
    }

    #[test]
    fn a_lower_concurrent_count_defers_the_rest_and_prefers_roomier_locations() {
        let mut locs = [loc(1), loc(2), loc(3)];
        locs[2].free = Some(900);
        locs[1].free = Some(500);
        locs[0].free = Some(100);
        let mut p = policy(vec![ReplicaRequirementClause::n_of(3, Selector::any())]);
        p.write.concurrent_copies = Count::N(1);
        let t = write_targets(&p, &locs);
        assert_eq!(at_once(&t), vec![(lid(3), false)]);
        assert_eq!(t.deferred, vec![lid(2), lid(1)]);
        assert_eq!((t.copies, t.reachable, t.raised_by), (1, 3, 0));
        // 大于规划出的份数时等同于全部。
        p.write.concurrent_copies = Count::N(9);
        assert_eq!(write_targets(&p, &locs).at_once.len(), 3);
    }

    #[test]
    fn the_concurrent_count_is_raised_to_what_min_copies_needs() {
        let locs = [loc(1), loc(2), loc(3)];
        let mut p = policy(vec![ReplicaRequirementClause::n_of(3, Selector::any())]);
        p.write.concurrent_copies = Count::N(1);
        p.min_copies = MinCopies::of(2);
        let t = write_targets(&p, &locs);
        assert_eq!(t.at_once.len(), 2);
        assert_eq!((t.copies, t.raised_by), (2, 1));
        assert_eq!(t.deferred.len(), 1);
    }

    #[test]
    fn durable_targets_that_add_to_the_count_come_first() {
        // 1 号和 2 号在同一块盘上，空间也最多；按盘计 2 份时要挑 3 号，而不是它们俩。
        let mut locs = [
            loc(1).tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b"),
        ];
        locs[0].free = Some(900);
        locs[1].free = Some(800);
        locs[2].free = Some(100);
        let mut p = policy(vec![ReplicaRequirementClause::n_of(3, Selector::any())]);
        p.write.concurrent_copies = Count::N(2);
        p.min_copies = MinCopies::of(2).counted_by("disk");
        let t = write_targets(&p, &locs);
        assert_eq!(at_once(&t), vec![(lid(1), false), (lid(3), false)]);
        assert_eq!(t.deferred, vec![lid(2)]);
        assert_eq!((t.copies, t.reachable, t.raised_by), (2, 2, 0));
        // 按存储位置计时就是空间多的两个。
        p.min_copies = MinCopies::of(2);
        let t = write_targets(&p, &locs);
        assert_eq!(at_once(&t), vec![(lid(1), false), (lid(2), false)]);
    }

    #[test]
    fn the_write_cache_is_always_written_and_zero_durable_copies_means_cache_only() {
        let locs = [
            loc(1).tag("media", "ssd"),
            loc(2).tag("media", "hdd"),
            loc(3).tag("media", "hdd"),
        ];
        let mut p = policy(vec![ReplicaRequirementClause::n_of(
            2,
            Selector::tag("media", "hdd"),
        )]);
        p.write.cache = ssd_cache();
        // 默认同时写全部：写缓存一份加两份持久副本。
        let t = write_targets(&p, &locs);
        assert_eq!(
            at_once(&t),
            vec![(lid(1), true), (lid(2), false), (lid(3), false)]
        );
        // 0 份：只写写缓存。
        p.write.concurrent_copies = Count::N(0);
        let t = write_targets(&p, &locs);
        assert_eq!(at_once(&t), vec![(lid(1), true)]);
        assert_eq!((t.copies, t.reachable, t.raised_by), (1, 3, 0));
        assert_eq!(t.deferred.len(), 2);
        // 保底 2 份：写缓存算一份，另外直接写一份持久副本。
        p.min_copies = MinCopies::of(2);
        let t = write_targets(&p, &locs);
        assert_eq!(t.at_once.len(), 2);
        assert_eq!((t.copies, t.raised_by), (2, 1));
    }

    #[test]
    fn an_unusable_write_cache_counts_as_none_and_durable_copies_are_written_directly() {
        let mut locs = [loc(1).tag("media", "ssd"), loc(2).tag("media", "hdd")];
        let mut p = policy(vec![ReplicaRequirementClause::n_of(
            1,
            Selector::tag("media", "hdd"),
        )]);
        p.write.cache = ssd_cache();
        p.write.concurrent_copies = Count::N(0);
        for break_it in [
            (|l: &mut LocationInfo| l.free = Some(0)) as fn(&mut LocationInfo),
            |l| l.observed = ObservedState::Offline,
            |l| l.desired = DesiredState::ReadOnly,
        ] {
            let mut broken = locs.clone();
            break_it(&mut broken[0]);
            let t = write_targets(&p, &broken);
            assert!(t.cache_unavailable);
            assert_eq!(at_once(&t), vec![(lid(2), false)]);
            assert_eq!((t.copies, t.raised_by), (1, 1));
        }
        locs[0].free = Some(10);
        assert!(!write_targets(&p, &locs).cache_unavailable);
    }

    #[test]
    fn a_write_cache_location_the_durable_requirement_also_picked_gets_a_durable_replica() {
        let locs = [loc(1).tag("media", "ssd"), loc(2)];
        let mut p = policy(vec![ReplicaRequirementClause::all_of(Selector::any())]);
        p.write.cache = ssd_cache();
        p.write.concurrent_copies = Count::N(0);
        let t = write_targets(&p, &locs);
        // 写缓存要求的 1 号同时是持久副本要求选中的：只写一份，是持久副本。
        assert_eq!(at_once(&t), vec![(lid(1), false)]);
        assert_eq!(t.deferred, vec![lid(2)]);
    }

    #[test]
    fn min_copies_beyond_what_can_be_written_is_reported_as_unreachable() {
        let locs = [loc(1).tag("disk", "a"), loc(2).tag("disk", "a")];
        let mut p = policy(vec![ReplicaRequirementClause::n_of(2, Selector::any())]);
        p.min_copies = MinCopies::of(2).counted_by("disk");
        let t = write_targets(&p, &locs);
        assert_eq!((t.copies, t.reachable), (1, 1));
        assert!(t.reachable < p.min_copies.required());
    }

    #[test]
    fn only_what_min_copies_needs_is_picked_when_asked_and_idle_locations_come_first() {
        let mut locs = [
            loc(1).tag("media", "ssd"),
            loc(2).tag("media", "ssd"),
            loc(3).tag("media", "hdd"),
            loc(4).tag("media", "hdd"),
        ];
        locs[3].free = Some(900);
        locs[2].free = Some(100);
        let mut p = policy(vec![ReplicaRequirementClause::n_of(
            2,
            Selector::tag("media", "hdd"),
        )]);
        p.write.cache = Some(CacheRequirement {
            clauses: vec![ReplicaRequirementClause::n_of(
                2,
                Selector::tag("media", "ssd"),
            )],
            ttl: std::time::Duration::from_secs(60),
        });
        // 平时：写缓存两份加两份持久副本。
        assert_eq!(write_targets(&p, &locs).at_once.len(), 4);
        // 只挑必须的、保底 1 份：写缓存一份就够了。
        let none = BTreeSet::new();
        let t = needed_write_targets(&p, &locs, &none);
        assert_eq!(at_once(&t), vec![(lid(1), true)]);
        // 1 号还有写入没结束：换成 2 号。
        let t = needed_write_targets(&p, &locs, &BTreeSet::from([lid(1)]));
        assert_eq!(at_once(&t), vec![(lid(2), true)]);
        // 保底 3 份：写缓存两份，持久副本一份，先挑空着的，再看可用空间。
        p.min_copies = MinCopies::of(3);
        let t = needed_write_targets(&p, &locs, &none);
        assert_eq!(
            at_once(&t),
            vec![(lid(1), true), (lid(2), true), (lid(4), false)]
        );
        assert_eq!(t.deferred, vec![lid(3)]);
        let t = needed_write_targets(&p, &locs, &BTreeSet::from([lid(4)]));
        assert_eq!(
            at_once(&t),
            vec![(lid(1), true), (lid(2), true), (lid(3), false)]
        );
        // 没有写缓存、同时写全部、保底 1 份：只写一份。
        p.write.cache = None;
        p.min_copies = MinCopies::of(1);
        assert_eq!(write_targets(&p, &locs).at_once.len(), 2);
        let t = needed_write_targets(&p, &locs, &BTreeSet::from([lid(4)]));
        assert_eq!(t.at_once.len(), 1);
        assert_ne!(t.at_once[0].location, lid(4));
    }

    // ---- 规划里的保底份数 ----

    #[test]
    fn planning_reaches_min_copies_before_keeping_replicas_or_looking_at_free_space() {
        // 1、2 号是同一块盘的两个分区，空间最多；3 号在另一块盘上。
        let mut locs = [
            loc(1).tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b"),
        ];
        locs[0].free = Some(900);
        locs[1].free = Some(800);
        locs[2].free = Some(100);
        let mut p = policy(vec![ReplicaRequirementClause::n_of(2, Selector::any())]);
        // 不按盘计：挑空间多的两个，都在 a 盘上。
        assert_eq!(plan(&p, &locs, &[]).add, vec![lid(1), lid(2)]);
        // 保底 2 份、按盘计：条目照样满足，但两份要在不同的盘上。
        p.min_copies = MinCopies::of(2).counted_by("disk");
        let planned = plan(&p, &locs, &[]);
        assert!(planned.full());
        assert_eq!(planned.add, vec![lid(1), lid(3)]);
        // 已有的两份都在 a 盘：保底优先于保留已有副本，挪一份到 b 盘，只挪必要的那一份。
        let moved = plan(&p, &locs, &[lid(1), lid(2)]);
        assert_eq!(moved.add, vec![lid(3)]);
        assert_eq!(moved.surplus.len(), 1);
        // 已经分在两块盘上的不动，哪怕另一个分区空间更多。
        let kept = plan(&p, &locs, &[lid(2), lid(3)]);
        assert!(kept.add.is_empty() && kept.surplus.is_empty());
        // 保底 1 份时已有的都留着。
        p.min_copies = MinCopies::of(1).counted_by("disk");
        let kept = plan(&p, &locs, &[lid(1), lid(2)]);
        assert!(kept.add.is_empty() && kept.surplus.is_empty());
    }

    #[test]
    fn min_copies_never_costs_a_clause_its_replicas() {
        // 两份都只能放在 ssd 上，两个 ssd 在同一块盘：条目优先，保底达不到就达不到。
        let locs = [
            loc(1).tag("media", "ssd").tag("disk", "a"),
            loc(2).tag("media", "ssd").tag("disk", "a"),
            loc(3).tag("media", "hdd").tag("disk", "b"),
        ];
        let mut p = policy(vec![ReplicaRequirementClause::n_of(
            2,
            Selector::tag("media", "ssd"),
        )]);
        p.min_copies = MinCopies::of(2).counted_by("disk");
        let planned = plan(&p, &locs, &[]);
        assert!(planned.full());
        assert_eq!(planned.add, vec![lid(1), lid(2)]);
        assert_eq!(p.min_copies.count(&locs, planned.add.iter().copied()), 1);
    }

    #[test]
    fn the_count_key_works_across_clauses_where_spread_does_not() {
        // 两个条目各一份：分散条件管不到条目之间，计数键可以。
        let locs = [
            loc(1).tag("media", "ssd").tag("host", "x"),
            loc(2).tag("media", "hdd").tag("host", "x"),
            loc(3).tag("media", "hdd").tag("host", "y"),
        ];
        let mut p = policy(vec![
            ReplicaRequirementClause::n_of(1, Selector::tag("media", "ssd")),
            ReplicaRequirementClause::n_of(1, Selector::tag("media", "hdd")),
        ]);
        assert_eq!(plan(&p, &locs, &[]).add, vec![lid(1), lid(2)]);
        p.min_copies = MinCopies::of(2).counted_by("host");
        assert_eq!(plan(&p, &locs, &[]).add, vec![lid(1), lid(3)]);
    }

    #[test]
    fn durable_replicas_avoid_the_groups_the_write_cache_already_covers() {
        // 持久副本要求任意一份、保底 2 份、写缓存在 ssd 上：持久副本不能也落在 ssd 上，
        // 否则只有一份。
        let locs = [loc(1).tag("media", "ssd"), loc(2), loc(3)];
        let mut p = policy(vec![ReplicaRequirementClause::n_of(1, Selector::any())]);
        p.write.cache = ssd_cache();
        // 保底 1 份时不用避开：1 号空间名次最前，写缓存要求的也是它，只写一份持久副本。
        assert_eq!(at_once(&write_targets(&p, &locs)), vec![(lid(1), false)]);
        p.min_copies = MinCopies::of(2);
        let t = write_targets(&p, &locs);
        assert_eq!(at_once(&t), vec![(lid(1), true), (lid(2), false)]);
        assert_eq!((t.copies, t.reachable), (2, 2));

        // 避开只在保底份数分不出高下时起作用：持久副本自己能凑出的份数不会因此变少。
        // 两份持久副本、按盘计 2 份，写缓存在 a 盘：仍然是 a、b 各一份，而不是都去 b 盘。
        let locs = [
            loc(1).tag("media", "ssd").tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b"),
            loc(4).tag("disk", "b"),
        ];
        let mut p = policy(vec![ReplicaRequirementClause::n_of(2, Selector::any())]);
        p.write.cache = ssd_cache();
        p.min_copies = MinCopies::of(2).counted_by("disk");
        let beside: BTreeSet<CopyGroup> = [CopyGroup::Value("a".into())].into();
        let planned = plan_beside(&p, &locs, &[], &beside);
        assert_eq!(p.min_copies.count(&locs, planned.add.iter().copied()), 2);
        // 调和器不知道写缓存，按这些持久副本重新规划时一份也不动。
        let again = plan(&p, &locs, &planned.add);
        assert!(again.add.is_empty() && again.surplus.is_empty());
    }

    // ---- 对着暴力枚举 ----

    fn arb_location(n: u8) -> impl Strategy<Value = LocationInfo> {
        (
            prop::option::of(0u8..2),
            prop::option::of(0u8..2),
            prop::sample::select(vec![
                DesiredState::Pending,
                DesiredState::Enabled,
                DesiredState::Enabled,
                DesiredState::Enabled,
                DesiredState::ReadOnly,
                DesiredState::Offline,
                DesiredState::Drained,
            ]),
            any::<bool>(),
            prop::option::of(0u64..4),
        )
            .prop_map(move |(media, disk, desired, online, free)| {
                let mut l = loc(n);
                if let Some(m) = media {
                    l = l.tag("media", if m == 0 { "ssd" } else { "hdd" });
                }
                if let Some(d) = disk {
                    l = l.tag("disk", if d == 0 { "a" } else { "b" });
                }
                l.desired = desired;
                l.observed = if online {
                    ObservedState::Online
                } else {
                    ObservedState::Offline
                };
                l.free = free;
                l
            })
    }

    /// 任意、按标签，或者点名几个存储位置：点名的里面有些不在视图里（已经移除）。
    fn arb_selector() -> impl Strategy<Value = Selector> {
        prop_oneof![
            Just(Selector::any()),
            prop::sample::select(vec!["ssd", "hdd"]).prop_map(|m| Selector::tag("media", m)),
            prop::collection::btree_set(1u8..9, 1..4)
                .prop_map(|ids| Selector::named(ids.into_iter().map(lid))),
        ]
    }

    fn arb_requirement() -> impl Strategy<Value = ReplicaRequirementClause> {
        (
            prop_oneof![(1usize..4).prop_map(Count::N), Just(Count::All)],
            arb_selector(),
            any::<bool>(),
        )
            .prop_map(|(count, selector, spread)| ReplicaRequirementClause {
                count,
                selector,
                spread_by: spread.then(|| "disk".to_string()),
            })
    }

    #[test]
    fn a_named_selector_matches_only_the_named_locations_and_nothing_once_they_are_gone() {
        let locs = [loc(1).tag("media", "ssd"), loc(2), loc(3)];
        let named = Selector::named([lid(1), lid(2)]);
        let matched = |s: &Selector, locs: &[LocationInfo]| -> Vec<LocationId> {
            locs.iter().filter(|l| s.matches(l)).map(|l| l.id).collect()
        };
        assert_eq!(matched(&named, &locs), [lid(1), lid(2)]);
        assert_eq!(named.removed(&locs), 0);
        // 改名、改标签、名字给了别的存储位置：都不影响。
        let mut renamed = locs.clone();
        renamed[0].name = "l3".into();
        renamed[0].tags.clear();
        renamed[2].name = "l1".into();
        assert_eq!(matched(&named, &renamed), [lid(1), lid(2)]);
        // 都移除了：什么都不匹配，绝不是全部。空的集合也一样。
        assert!(matched(&named, &locs[2..]).is_empty());
        assert_eq!(named.removed(&locs[2..]), 2);
        let empty = Selector::named([]);
        assert!(matched(&empty, &locs).is_empty() && !empty.is_any());
        let min = MinCopies::of(1);
        for s in [&named, &empty] {
            assert!(fallback_targets(s, &min, &locs[2..], &[], &BTreeSet::new(), 1).is_empty());
            let p = plan(
                &policy(vec![ReplicaRequirementClause::n_of(1, s.clone())]),
                &locs[2..],
                &[lid(3)],
            );
            assert!(p.add.is_empty() && p.clauses[0].no_match && !p.full());
        }
    }

    #[test]
    fn a_clause_naming_a_removed_location_is_met_when_the_others_hold_the_copies_it_asks_for() {
        let locs = [loc(1), loc(2)];
        // 每个各一份：少了的那个也算要的份数，所以不会当成已经满了去删别处的副本。
        let all = policy(vec![ReplicaRequirementClause::all_of(Selector::named([
            lid(1),
            lid(9),
        ]))]);
        let p = plan(&all, &locs, &[lid(1), lid(2)]);
        let c = &p.clauses[0];
        assert_eq!((c.needed, c.assigned, c.removed), (2, 1, 1));
        assert!(!p.full());
        // 挑一份：剩下的那个上面有就达成了，多余的可以去掉；移除了的另外记着，提示用户。
        let n_of = |n| {
            let named = Selector::named([lid(1), lid(9)]);
            policy(vec![ReplicaRequirementClause::n_of(n, named)])
        };
        let p = plan(&n_of(1), &locs, &[lid(1), lid(2)]);
        assert!(p.full());
        assert_eq!((p.clauses[0].removed, &p.surplus[..]), (1, &[lid(2)][..]));
        // 要两份的，剩下的凑不满：未达成。
        assert!(!plan(&n_of(2), &locs, &[lid(1), lid(2)]).full());
    }

    #[test]
    fn a_named_location_keeps_its_copy_while_it_cannot_take_new_ones() {
        let clause = ReplicaRequirementClause::all_of(Selector::named([lid(1), lid(2)]));
        let named = policy(vec![clause]);
        for edit in [
            (|l: &mut LocationInfo| l.desired = DesiredState::ReadOnly) as fn(&mut LocationInfo),
            |l| l.desired = DesiredState::Offline,
            |l| l.observed = ObservedState::Offline,
        ] {
            let mut locs = [loc(1), loc(2), loc(3)];
            edit(&mut locs[0]);
            // 有副本：算已满足，不往没点名的地方补。
            let p = plan(&named, &locs, &[lid(1), lid(2)]);
            assert!(p.full() && p.add.is_empty());
            // 没有副本：等它能写，也不换别的存储位置。
            let p = plan(&named, &locs, &[lid(2)]);
            assert!(!p.full() && p.add.is_empty());
            assert_eq!((p.clauses[0].needed, p.clauses[0].waiting), (2, 1));
        }
        // 排空中的不再算在内，和按标签选到的一样。
        let mut locs = [loc(1), loc(2), loc(3)];
        locs[0].desired = DesiredState::Drained;
        let p = plan(&named, &locs, &[lid(1), lid(2)]);
        assert!(p.full());
        assert_eq!(p.surplus, [lid(1)]);
        locs[1].desired = DesiredState::Drained;
        let p = plan(&named, &locs, &[lid(1), lid(2)]);
        assert!(p.clauses[0].no_match && p.add.is_empty() && !p.full());
    }

    /// 一个分配方案的各项指标，按规划目标的先后排，越大越好：已分配的份数；按计数键算的份数
    /// （封顶在保底份数）；其中不在 `covered` 里的（封顶在除去 `covered` 还缺的份数）；
    /// 新增的份数（越少越好）。
    type Score = (usize, usize, usize, std::cmp::Reverse<usize>);

    /// 一个分配方案是否合法，以及它的指标。
    fn evaluate(
        policy: &Policy,
        locs: &[LocationInfo],
        existing: &BTreeSet<LocationId>,
        covered: &BTreeSet<CopyGroup>,
        no_new: &BTreeSet<LocationId>,
        assignment: &[Option<usize>],
    ) -> Option<Score> {
        let reqs = &policy.durable_requirement;
        let mut by_req: Vec<Vec<usize>> = vec![Vec::new(); reqs.len()];
        let mut new = 0;
        let mut groups: BTreeSet<CopyGroup> = BTreeSet::new();
        for (li, a) in assignment.iter().enumerate() {
            let Some(ri) = a else { continue };
            let (l, r) = (&locs[li], &reqs[*ri]);
            let has = existing.contains(&l.id);
            if matches!(l.desired, DesiredState::Drained | DesiredState::Pending)
                || !r.selector.matches(l)
                || (!has && (!l.writable() || no_new.contains(&l.id)))
            {
                return None;
            }
            by_req[*ri].push(li);
            new += usize::from(!has);
            groups.insert(policy.min_copies.group_of(l));
        }
        let mut total = 0;
        for (ri, r) in reqs.iter().enumerate() {
            let members = &by_req[ri];
            let need = match r.count {
                Count::N(n) => n,
                Count::All => {
                    let groups: BTreeSet<String> = locs
                        .iter()
                        .enumerate()
                        .filter(|(_, l)| {
                            !matches!(l.desired, DesiredState::Drained | DesiredState::Pending)
                                && r.selector.matches(l)
                        })
                        .map(|(li, l)| match &r.spread_by {
                            Some(k) => l.tags.get(k).map_or(format!("u{li}"), |v| format!("v{v}")),
                            None => format!("u{li}"),
                        })
                        .collect();
                    (groups.len() + r.selector.removed(locs)).max(1)
                }
            };
            if members.len() > need {
                return None;
            }
            if let Some(k) = &r.spread_by {
                let mut seen = BTreeSet::new();
                for &li in members {
                    if let Some(v) = locs[li].tags.get(k)
                        && !seen.insert(v.clone())
                    {
                        return None;
                    }
                }
            }
            total += members.len();
        }
        let need = policy.min_copies.required();
        Some((
            total,
            groups.len().min(need),
            groups
                .difference(covered)
                .count()
                .min(need.saturating_sub(covered.len())),
            std::cmp::Reverse(new),
        ))
    }

    /// 把规划结果写成“每个存储位置分给了哪条要求”。
    fn assignment_of(p: &Plan, locs: &[LocationInfo]) -> Result<Vec<Option<usize>>, String> {
        let mut assignment = vec![None; locs.len()];
        for (ri, ids) in p.assigned.iter().enumerate() {
            for id in ids {
                let li = locs.iter().position(|l| l.id == *id).unwrap();
                if assignment[li].is_some() {
                    return Err("一个存储位置被分给了两条要求".into());
                }
                assignment[li] = Some(ri);
            }
        }
        Ok(assignment)
    }

    fn arb_min_copies() -> impl Strategy<Value = MinCopies> {
        (
            1usize..4,
            prop::option::of(prop::sample::select(vec!["disk", "media"])),
        )
            .prop_map(|(copies, key)| MinCopies {
                copies,
                count_by: key.map(str::to_string),
            })
    }

    #[test]
    fn fallback_targets_pick_only_usable_matching_locations_that_add_a_copy() {
        let fast = Selector::tag("media", "ssd");
        let mut locs: Vec<LocationInfo> = (1..=7)
            .map(|n| loc(n).tag("media", "ssd").tag("disk", &format!("d{n}")))
            .collect();
        locs[0].observed = ObservedState::Offline;
        locs[1].desired = DesiredState::ReadOnly;
        locs[2].desired = DesiredState::Drained;
        locs[3].free = Some(0);
        locs[4].free = Some(10);
        locs[5].free = Some(500);
        locs[6].free = Some(100);
        let hdd = loc(8).tag("media", "hdd");
        locs.push(hdd);
        let min = MinCopies::of(3);
        let none = BTreeSet::new();
        // 离线、只读、排空中、写满、不符合选择器的都不挑；空间多的先挑，够了就停。
        assert_eq!(
            fallback_targets(&fast, &min, &locs, &[lid(8)], &none, 3),
            vec![lid(6), lid(7)]
        );
        // 已有副本的、这次不能放的不挑；凑不够时给出能挑的全部。
        assert_eq!(
            fallback_targets(&fast, &min, &locs, &[lid(6)], &BTreeSet::from([lid(7)]), 3),
            vec![lid(5)]
        );
        // 已经够了：一个也不挑。
        assert!(
            fallback_targets(&fast, &min, &locs, &[lid(1), lid(2), lid(3)], &none, 3).is_empty()
        );
        // 没有条件的选择器不挑任何存储位置。
        assert!(fallback_targets(&Selector::any(), &min, &locs, &[], &none, 3).is_empty());
    }

    #[test]
    fn fallback_targets_skip_locations_in_a_group_that_already_counts() {
        // 按 disk 计：和已有副本同一块盘的不算多一份，不挑。
        let a1 = loc(1).tag("disk", "a").tag("spare", "y");
        let mut a2 = loc(2).tag("disk", "a").tag("spare", "y");
        a2.free = Some(1000);
        let mut b1 = loc(3).tag("disk", "b").tag("spare", "y");
        b1.free = Some(5);
        let mut b2 = loc(4).tag("disk", "b").tag("spare", "y");
        b2.free = Some(50);
        let locs = [a1, a2, b1, b2];
        let min = MinCopies::of(2).counted_by("disk");
        let picked = fallback_targets(
            &Selector::tag("spare", "y"),
            &min,
            &locs,
            &[lid(1)],
            &BTreeSet::new(),
            2,
        );
        // b 盘上两个里挑空间多的那个。
        assert_eq!(picked, vec![lid(4)]);
        // 要三份也只凑得出两块盘：只多挑一份。
        let picked = fallback_targets(
            &Selector::tag("spare", "y"),
            &MinCopies::of(3).counted_by("disk"),
            &locs,
            &[lid(1)],
            &BTreeSet::new(),
            3,
        );
        assert_eq!(picked, vec![lid(4)]);
    }

    proptest! {
        /// 挑出的都合格、每份都让保底计数多一份；挑出的份数和穷举能达到的一样多（到 `need` 为止）。
        #[test]
        fn fallback_targets_reach_as_far_as_brute_force(
            locs in (1usize..7).prop_flat_map(|n| {
                (0..n).map(|i| arb_location(i as u8 + 1)).collect::<Vec<_>>()
            }),
            min in arb_min_copies(),
            holding_mask in 0u32..128,
            exclude_mask in 0u32..128,
            selector in arb_selector().prop_filter("备用存储位置没有“任意”", |s| !s.is_any()),
        ) {
            let pick = |mask: u32| -> Vec<LocationId> {
                locs.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, l)| l.id).collect()
            };
            let holding = pick(holding_mask);
            let exclude: BTreeSet<LocationId> = pick(exclude_mask).into_iter().collect();
            let need = min.required();
            let picked = fallback_targets(&selector, &min, &locs, &holding, &exclude, need);
            let mut groups: BTreeSet<CopyGroup> = holding.iter().map(|id| min.group(&locs, *id)).collect();
            let start = groups.len();
            for id in &picked {
                let l = locs.iter().find(|l| l.id == *id).unwrap();
                prop_assert!(selector.matches(l) && l.writable());
                prop_assert!(!holding.contains(id) && !exclude.contains(id));
                prop_assert!(groups.insert(min.group_of(l)), "{:?} 没有多出一份", id);
            }
            // 穷举候选的所有子集：能达到的最多份数。
            let usable: Vec<&LocationInfo> = locs
                .iter()
                .filter(|l| selector.matches(l) && l.writable() && !holding.contains(&l.id) && !exclude.contains(&l.id))
                .collect();
            let mut best = start;
            for mask in 0u32..(1 << usable.len()) {
                let mut g: BTreeSet<CopyGroup> = holding.iter().map(|id| min.group(&locs, *id)).collect();
                for (i, l) in usable.iter().enumerate() {
                    if mask & (1 << i) != 0 {
                        g.insert(min.group_of(l));
                    }
                }
                best = best.max(g.len());
            }
            prop_assert_eq!(groups.len(), best.min(need.max(start)));
        }
    }

    proptest! {
        /// 规划结果是合法的，并且按目标的先后是最优的：分配的份数最多；其中按计数键算的份数
        /// 最接近保底份数；其中避开 `covered` 的最多；其中新增的副本最少。
        /// （空间多少的偏好另有测试。）
        #[test]
        fn plan_matches_brute_force(
            locs in (1usize..6).prop_flat_map(|n| {
                (0..n).map(|i| arb_location(i as u8 + 1)).collect::<Vec<_>>()
            }),
            reqs in prop::collection::vec(arb_requirement(), 1..3),
            min_copies in arb_min_copies(),
            existing_mask in 0u32..64,
            covered_mask in 0u32..64,
            no_new_mask in 0u32..64,
        ) {
            let existing: BTreeSet<LocationId> = locs
                .iter()
                .enumerate()
                .filter(|(i, _)| existing_mask & (1 << i) != 0)
                .map(|(_, l)| l.id)
                .collect();
            let existing_vec: Vec<_> = existing.iter().copied().collect();
            let mut policy = Policy::new(reqs.clone());
            policy.min_copies = min_copies;
            // 一半的例子不带 `covered`（调和器的用法），其余从这些存储位置的计数组里任取几组。
            let all_groups: BTreeSet<CopyGroup> =
                locs.iter().map(|l| policy.min_copies.group_of(l)).collect();
            let covered: BTreeSet<CopyGroup> = all_groups
                .iter()
                .enumerate()
                .filter(|(i, _)| covered_mask & 32 != 0 && covered_mask & (1 << i) != 0)
                .map(|(_, g)| g.clone())
                .collect();
            // 一半的例子里有几个存储位置不能放新副本（那里有这个 object 被隔离的副本）；
            // 这样的存储位置上没有算数的副本。
            let no_new: BTreeSet<LocationId> = locs
                .iter()
                .enumerate()
                .filter(|(i, l)| {
                    no_new_mask & 32 != 0
                        && no_new_mask & (1 << i) != 0
                        && !existing.contains(&l.id)
                })
                .map(|(_, l)| l.id)
                .collect();
            let p = plan_with(&policy, &locs, &existing_vec, &covered, &no_new);
            for id in &no_new {
                prop_assert!(!p.add.contains(id), "往不能放新副本的存储位置 {id:?} 新增了副本");
            }

            // 规划结果自己的分配必须合法。
            let assignment = assignment_of(&p, &locs).map_err(TestCaseError::fail)?;
            let planned = evaluate(&policy, &locs, &existing, &covered, &no_new, &assignment)
                .expect("规划出的分配不合法");

            // 暴力枚举所有分配方案，找最优。
            let r = reqs.len();
            let mut best: Option<Score> = None;
            let combos = (r + 1).pow(locs.len() as u32);
            for code in 0..combos {
                let mut c = code;
                let mut a = Vec::new();
                for _ in 0..locs.len() {
                    let d = c % (r + 1);
                    c /= r + 1;
                    a.push(if d == 0 { None } else { Some(d - 1) });
                }
                if let Some(score) = evaluate(&policy, &locs, &existing, &covered, &no_new, &a) {
                    best = best.max(Some(score));
                }
            }
            let best = best.unwrap();
            prop_assert_eq!(planned.0, best.0, "分配的份数不是最多的");
            prop_assert_eq!(planned.1, best.1, "按计数键算的份数不是最多的");
            prop_assert_eq!(planned.2, best.2, "避开已有别的副本的组的份数不是最多的");
            prop_assert_eq!(planned.3, best.3, "新增的副本不是最少的");

            // 与顺序无关：把要求反过来，各项指标不变。
            let mut reversed = policy.clone();
            reversed.durable_requirement.reverse();
            let q = plan_with(&reversed, &locs, &existing_vec, &covered, &no_new);
            let assignment2 = assignment_of(&q, &locs).map_err(TestCaseError::fail)?;
            let again =
                evaluate(&reversed, &locs, &existing, &covered, &no_new, &assignment2).unwrap();
            prop_assert_eq!(again, planned);
            prop_assert_eq!(p.full(), q.full());

            // 稳定：把规划出的副本都建好之后再规划（调和器不带 `covered`），一份也不动。
            // 写入时避开写缓存所在的组，不会让调和器之后搬动副本。
            let placed: Vec<LocationId> = p.assigned.iter().flatten().copied().collect();
            let settled = plan_avoiding(&policy, &locs, &placed, &no_new);
            prop_assert!(settled.add.is_empty(), "建好之后又要新增 {:?}", settled.add);
            prop_assert!(settled.surplus.is_empty(), "建好之后又多出 {:?}", settled.surplus);
        }
    }
}
