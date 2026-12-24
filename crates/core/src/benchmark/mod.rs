//! 测速：由用户开始，量一个存储位置（[`test_location`]）或者整个文件系统（[`dir`]）读写有多快。
//!
//! 临时数据是普通的 object，和进行中的写入一样登记在待删除表里：测完马上删掉，崩溃了由回收删掉。

pub mod dir;
mod measure;

use std::sync::Arc;
use std::time::Duration;

use rusqlite::params;

pub use measure::{Limits, Now, SMALL, Stop, real_time};
use measure::{MIB, Measured, Target, measure};

use crate::data::{DataError, DataLayer};
use crate::events::Events;
use crate::locations::{self, ControlError, LiveLocations};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, Locations, ObservedState};
use crate::reserve::size_text;
use crate::storage::managed::{ManagedStore, WeakManaged};
use crate::storage::{LocationId, ObjectId, ObjectStore, StorageError};
use crate::tasks::{Kind, Report, Submitted, Tasks};

// ---- 结果 ----

/// 几轮里最低的、中间的和最高的。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Range {
    pub lo: f64,
    pub mid: f64,
    pub hi: f64,
}

impl Range {
    fn of(values: impl Iterator<Item = f64>) -> Option<Range> {
        let mut v: Vec<f64> = values.collect();
        v.sort_by(f64::total_cmp);
        Some(Range {
            lo: *v.first()?,
            // 两轮时取低的那个。
            mid: v[(v.len() - 1) / 2],
            hi: *v.last()?,
        })
    }

    /// 接在汉字后面的写法：“ 80–120”，两头写出来一样时是“约 100”。
    fn text(&self, scale: f64) -> String {
        let show = |v: f64| match v / scale {
            v if v >= 9.95 => format!("{v:.0}"),
            v if v >= 0.05 => format!("{v:.1}"),
            _ => "不到 0.1".into(),
        };
        let (lo, hi) = (show(self.lo), show(self.hi));
        if lo == hi && lo.starts_with("不到") {
            lo
        } else if lo == hi {
            format!("约 {lo}")
        } else {
            format!(" {lo}–{hi}")
        }
    }
}

/// 四个数。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Speeds {
    /// 大文件写入、读取，每秒字节数。
    pub write: Range,
    pub read: Range,
    /// 写小文件，每秒个数。
    pub small_write: Range,
    /// 读小文件，每个多少毫秒。
    pub small_read_ms: Range,
}

impl Speeds {
    fn of(m: &Measured) -> Option<Speeds> {
        let r = &m.rounds;
        Some(Speeds {
            write: Range::of(r.iter().map(|r| r.write))?,
            read: Range::of(r.iter().map(|r| r.read))?,
            small_write: Range::of(r.iter().map(|r| r.small_write))?,
            small_read_ms: Range::of(r.iter().map(|r| r.small_read_ms))?,
        })
    }

    /// 给人看的两句：大文件、小文件。
    pub fn lines(&self) -> [String; 2] {
        [
            format!(
                "大文件：写入{} MiB/s，读取{} MiB/s",
                self.write.text(MIB as f64),
                self.read.text(MIB as f64)
            ),
            format!(
                "小文件（{}）：每秒写入{} 个，读取每个{} 毫秒",
                size_text(SMALL),
                self.small_write.text(1.0),
                self.small_read_ms.text(1.0)
            ),
        ]
    }

    /// 适合放什么，一句话。界限是初值（见设计文档）。
    pub fn verdict(&self) -> &'static str {
        let large = self.write.mid.min(self.read.mid) / MIB as f64;
        let many = self.small_write.mid >= 50.0;
        match (large, many) {
            (60.0.., true) => "大文件、小文件都合适",
            (60.0.., false) => "适合存大文件；一次写很多小文件会比较慢",
            (10.0.., true) => "日常文件合适；很大的文件要多等一会儿",
            (10.0.., false) => "存大文件可以；一次写很多小文件会比较慢",
            (_, true) => "小文件合适；大文件读写比较慢",
            (_, false) => "比较慢，适合放不常读写的数据，比如备份",
        }
    }
}

/// 一次存储位置测速的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct BenchmarkResult {
    /// 测完的时间（毫秒）。
    pub at_ms: u64,
    /// 测完了几轮。
    pub rounds: usize,
    /// 大块多大。
    pub large_size: u64,
    pub speeds: Speeds,
    /// 读的速度可能来自系统缓存。
    pub cached: bool,
    /// 测的时候有别的读写。
    pub disturbed: bool,
    /// 没测完全部的轮数就停下了：为什么。
    pub stopped: Option<String>,
}

impl BenchmarkResult {
    /// 看数字时要知道的事，一句一条。
    pub fn notes(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.disturbed {
            out.push("测的时候有别的读写，结果可能偏低".to_string());
        }
        if self.cached {
            out.push("读的速度可能来自系统缓存，比盘实际的快".to_string());
        }
        if let Some(why) = &self.stopped {
            out.push(format!("只测完 {} 轮就停下了：{why}", self.rounds));
        }
        out
    }

    fn encode(&self) -> String {
        let s = &self.speeds;
        let mut f = vec![
            self.at_ms.to_string(),
            self.rounds.to_string(),
            self.large_size.to_string(),
            u8::from(self.cached).to_string(),
            u8::from(self.disturbed).to_string(),
        ];
        for r in [s.write, s.read, s.small_write, s.small_read_ms] {
            f.extend([r.lo, r.mid, r.hi].map(|v| v.to_string()));
        }
        let mut out = f.join("\t");
        if let Some(why) = &self.stopped {
            out.push('\n');
            out.push_str(why);
        }
        out
    }

    fn decode(s: &str) -> Option<BenchmarkResult> {
        let (head, stopped) = match s.split_once('\n') {
            Some((h, why)) => (h, Some(why.to_string())),
            None => (s, None),
        };
        let mut f = head.split('\t');
        let at_ms = f.next()?.parse().ok()?;
        let rounds = f.next()?.parse().ok()?;
        let large_size = f.next()?.parse().ok()?;
        let cached = f.next()? == "1";
        let disturbed = f.next()? == "1";
        let mut range = || {
            let mut n = || f.next()?.parse::<f64>().ok();
            Some(Range {
                lo: n()?,
                mid: n()?,
                hi: n()?,
            })
        };
        Some(BenchmarkResult {
            at_ms,
            rounds,
            large_size,
            speeds: Speeds {
                write: range()?,
                read: range()?,
                small_write: range()?,
                small_read_ms: range()?,
            },
            cached,
            disturbed,
            stopped,
        })
    }
}

/// 一次存储位置测速做完（或取消）时的报告。
#[derive(Clone, Debug)]
pub struct BenchmarkReport {
    pub location: String,
    /// 取消时没有。
    pub result: Option<BenchmarkResult>,
}

impl BenchmarkReport {
    pub fn message(&self) -> String {
        let Some(r) = &self.result else {
            return "已取消，测速用的数据已经清理".into();
        };
        let [large, small] = r.speeds.lines();
        let mut out = format!("{large}；{small}。{}", r.speeds.verdict());
        for n in r.notes() {
            out += &format!("。{n}");
        }
        out
    }
}

// ---- 记下的结果 ----

fn key(id: LocationId) -> String {
    format!("benchmark.{id}")
}

/// 一个存储位置上次测速的结果。
pub fn last(meta: &Meta, id: LocationId) -> Result<Option<BenchmarkResult>, DataError> {
    Ok(meta
        .get_param(&key(id))?
        .and_then(|s| BenchmarkResult::decode(&s)))
}

/// 存储位置移除时去掉它的结果。
pub(crate) fn forget(c: &rusqlite::Connection, id: LocationId) -> Result<(), DataError> {
    crate::meta::set_param(c, &key(id), None)
}

// ---- 能不能测 ----

/// 开始之前要告诉用户的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// 最多写入多少字节；读出的也这么多。
    pub max_bytes: u64,
    /// 存储位置在（或可能在）网络上：先问过用户。
    pub network: bool,
    /// 现在不能测的原因。
    pub blocked: Option<String>,
}

impl Plan {
    /// 要问用户的那句话；不用问时是 `None`。
    pub fn question(&self) -> Option<String> {
        self.network.then(|| {
            format!(
                "它在网络上，或者可能在：测速最多会写入约 {0}、再读出约 {0}，占用流量，可能按次计费",
                size_text(self.max_bytes)
            )
        })
    }
}

fn limits_of(store: &ManagedStore) -> Limits {
    if store.network() {
        Limits::network()
    } else {
        Limits::default()
    }
}

/// 可用空间扣掉保留空间还有多少；不知道时是 `None`。
fn room(l: &LocationInfo) -> Option<u64> {
    Some(l.free?.saturating_sub(l.reserve))
}

/// 现在能不能往这里写测速的数据；不能时的原因。
fn unusable(l: &LocationInfo) -> Option<String> {
    Some(match l.desired {
        DesiredState::ReadOnly => "它是只读的，测速要往里写".into(),
        DesiredState::Drained => "它正在排空，不再往里写".into(),
        DesiredState::Offline => "它下线了".into(),
        _ if l.observed != ObservedState::Online => "它现在不在线".into(),
        DesiredState::Pending | DesiredState::Enabled => return None,
    })
}

/// 最多写多少、要不要先问、现在能不能测。不访问存储位置。
pub fn plan(live: &LiveLocations, id: LocationId) -> Plan {
    let store = live.managed_of(id);
    let limits = store.as_deref().map_or_else(Limits::default, limits_of);
    let info = live.locations().into_iter().find(|l| l.id == id);
    let need = limits.round_bytes();
    let blocked = match (&info, &store) {
        (None, _) => Some("这个存储位置已经移除了".into()),
        (Some(l), store) => unusable(l)
            .or_else(|| store.is_none().then(|| "它没有接入".into()))
            .or_else(|| {
                room(l).filter(|r| *r < need).map(|r| {
                    format!(
                        "空间不够：测速要约 {}，扣掉保留空间只剩 {}",
                        size_text(need),
                        size_text(r)
                    )
                })
            }),
    };
    Plan {
        max_bytes: limits.total_bytes(),
        network: store.is_some_and(|s| s.network()),
        blocked,
    }
}

/// 测 `name` 之前要问用户的；不用问、或者没有它时是 `None`。
pub fn question(live: &LiveLocations, name: &str) -> Option<String> {
    let l = live.locations().into_iter().find(|l| l.name == name)?;
    plan(live, l.id).question()
}

// ---- 存储位置测速 ----

struct LocationTarget<'a> {
    layer: &'a DataLayer,
    live: &'a LiveLocations,
    id: LocationId,
    /// 只认得出这几个实例，不拿着：测速可能暂停很久，这期间下线、移除要马上放开那块盘。
    store: WeakManaged,
    /// 一个 object 最小、最大多少；是不是在网络上。
    sizes: (u64, u64),
    network: bool,
    /// 这个存储位置和同一个底层文件系统上别的存储位置：数它们做完的调用，看有没有别的读写。
    watch: Vec<WeakManaged>,
    before: u64,
    mine: u64,
    disturbed: bool,
    /// 调和是不是正在复制副本。
    copying: &'a dyn Fn() -> bool,
    ids: Vec<ObjectId>,
    /// 这一轮写过（或试过写）几个。
    tried: Vec<bool>,
    renewed: Duration,
    now: Now,
}

impl LocationTarget<'_> {
    /// 从上次看过之后有没有别的读写。
    fn others(&mut self) -> bool {
        let done: u64 = self.watch.iter().map(|m| m.calls_done()).sum();
        let seen = done.wrapping_sub(self.before) > self.mine;
        self.before = done;
        self.mine = 0;
        self.disturbed |= seen;
        seen
    }

    /// 开始时的那个实例；期间放开了、重新接入过的不再测。
    fn store(&self) -> Result<ManagedStore, Stop> {
        (self.store.upgrade()).ok_or_else(|| Stop::Because("它下线过，或者重新接入了".into()))
    }
}

impl Target for LocationTarget<'_> {
    fn sizes(&self) -> (u64, u64) {
        self.sizes
    }

    fn begin(&mut self, n: usize) -> Result<(), Stop> {
        self.ids = self.layer.register_scratch(self.id, n)?;
        self.tried = vec![false; n];
        self.renewed = (self.now)();
        Ok(())
    }

    fn check(&mut self, bytes: u64) -> Result<(), Stop> {
        let info = self.live.locations().into_iter().find(|l| l.id == self.id);
        let Some(info) = info else {
            return Err(Stop::Because("存储位置被移除了".into()));
        };
        if let Some(why) = unusable(&info) {
            return Err(Stop::Because(why));
        }
        if bytes > 0 && room(&info).is_some_and(|r| r < bytes) {
            return Err(Stop::Because("空间不够了".into()));
        }
        if self.others() && (self.copying)() {
            return Err(Stop::Because("正在用它复制或核对副本，先让开".into()));
        }
        if (self.now)().saturating_sub(self.renewed) >= self.layer.scratch_lease() / 3 {
            self.renewed = (self.now)();
            if !self.layer.renew_scratch(self.id, &self.ids)? {
                return Err(Stop::Because(
                    "停得太久，测速用的数据已经被清理".to_string(),
                ));
            }
        }
        Ok(())
    }

    fn write(&mut self, i: usize, data: &[u8]) -> Result<(), Stop> {
        self.tried[i] = true;
        self.mine += 1;
        Ok(self.store()?.put(self.ids[i], data)?)
    }

    fn drop_cache(&mut self, i: usize) -> bool {
        (self.store()).is_ok_and(|s| s.drop_cache(self.ids[i])) || self.network
    }

    fn read(&mut self, i: usize) -> Result<Vec<u8>, Stop> {
        self.mine += 1;
        Ok(self.store()?.get(self.ids[i])?)
    }

    fn end(&mut self) {
        let (mut gone, mut left) = (Vec::new(), Vec::new());
        let store = self.store().ok();
        for (id, tried) in std::mem::take(&mut self.ids).into_iter().zip(&self.tried) {
            if !tried {
                gone.push(id);
                continue;
            }
            // 已经有删不掉的，别的多半也一样，不再一个个去试。
            let deleted = left.is_empty()
                && store.as_ref().is_some_and(|s| {
                    self.mine += 1;
                    matches!(s.delete(id), Ok(()) | Err(StorageError::NotFound))
                });
            if deleted { &mut gone } else { &mut left }.push(id);
        }
        // 删除还没有都落盘的，登记留着：进程这时被强行结束的话它们会又出现。
        self.mine += 1;
        if !store.is_some_and(|s| s.settle_deletes().is_ok()) {
            left.append(&mut gone);
        }
        // 没记成的，租约到期后由回收删掉。
        if let Err(e) = self.layer.drop_scratch(self.id, &gone, &left) {
            eprintln!("测速：没能去掉临时数据的登记，过一会儿由回收清理：{e}");
        }
    }
}

impl Drop for LocationTarget<'_> {
    fn drop(&mut self) {
        // 中途异常退出时也清理。
        if !self.ids.is_empty() {
            self.end();
        }
    }
}

/// 怎样测；测试里换掉。
#[derive(Clone)]
pub struct Options {
    /// `None` 按是不是在网络上取。
    pub limits: Option<Limits>,
    pub now: Now,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            limits: None,
            now: real_time(),
        }
    }
}

/// 测一个存储位置，结果记进元数据库。`copying`：是不是正在复制或核对副本（见 [`copying`]）。取消、不能测、一轮也没测完
/// 的不改上次的结果。
pub fn test_location(
    layer: &DataLayer,
    live: &LiveLocations,
    id: LocationId,
    opts: &Options,
    copying: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<BenchmarkReport, DataError> {
    let refuse = |why: String| DataError::NotNow(format!("没有测成：{why}"));
    // 探测到的空间可能旧了（刚接入、刚删了东西），先查一次。
    let store = live.managed_of(id);
    if let Some(s) = &store {
        let _ = s.stat();
    }
    live.invalidate();
    if let Some(why) = plan(live, id).blocked {
        return Err(refuse(why));
    }
    if copying() {
        return Err(refuse("正在复制或核对副本，等做完再测".into()));
    }
    let store = store.ok_or_else(|| refuse("它没有接入".into()))?;
    let location = live
        .locations()
        .into_iter()
        .find(|l| l.id == id)
        .map(|l| l.name)
        .unwrap_or_default();
    let filesystem = store.recorded_stat().filesystem;
    let watch: Vec<_> = live
        .managed()
        .into_iter()
        .filter(|m| {
            Arc::ptr_eq(m, &store)
                || (filesystem.is_some() && m.recorded_stat().filesystem == filesystem)
        })
        .map(|m| m.downgrade())
        .collect();
    let limits = opts.limits.clone().unwrap_or_else(|| limits_of(&store));
    let before = watch.iter().map(|m| m.calls_done()).sum();
    let mut target = LocationTarget {
        layer,
        live,
        id,
        sizes: {
            let l = store.limits();
            (l.min, (8 * MIB).min(l.max))
        },
        network: store.network(),
        store: store.downgrade(),
        watch,
        before,
        mine: 0,
        disturbed: false,
        copying,
        ids: Vec::new(),
        tried: Vec::new(),
        renewed: Duration::ZERO,
        now: opts.now.clone(),
    };
    drop(store);
    let m = measure(&mut target, &limits, &opts.now, progress);
    target.others();
    let stopped = match &m.stopped {
        Some(Stop::Cancelled) => {
            return Ok(BenchmarkReport {
                location,
                result: None,
            });
        }
        Some(Stop::Because(why)) => Some(why.clone()),
        None => None,
    };
    let Some(speeds) = Speeds::of(&m) else {
        return Err(refuse(stopped.unwrap_or_default()));
    };
    let result = BenchmarkResult {
        at_ms: crate::util::now_ms(),
        rounds: m.rounds.len(),
        large_size: m.large_size,
        speeds,
        cached: m.cached,
        disturbed: target.disturbed,
        stopped,
    };
    // 刚移除的不记。
    layer.meta().with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO param(key, value)
             SELECT ?1, ?2 FROM location WHERE location_id=?3",
            params![key(id), result.encode(), id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(BenchmarkReport {
        location,
        result: Some(result),
    })
}

/// 正在复制副本，或者为删副本读出别的副本核对：调和、淘汰缓存、不等了直接删。
pub fn copying(tasks: &Tasks) -> bool {
    let kinds = [Kind::Reconcile, Kind::Evict, Kind::DeleteWaiting];
    tasks
        .running()
        .iter()
        .any(|t| kinds.contains(&t.kind) && !t.paused() && t.moved() > 0)
}

/// 交给登记处一次存储位置测速，在后台做。`accept_traffic`：用户知道会占用多少流量；在网络上的没有它
/// 就拒绝。
pub fn submit(
    tasks: &Arc<Tasks>,
    layer: &Arc<DataLayer>,
    live: &Arc<LiveLocations>,
    events: &Arc<Events>,
    name: &str,
    accept_traffic: bool,
) -> Result<Submitted, ControlError> {
    let id = locations::by_name(layer.meta(), name)?.id;
    let plan = plan(live, id);
    if let Some(why) = plan.blocked {
        return Err(ControlError::NotNow(format!("现在不能测 {name}：{why}")));
    }
    if let Some(q) = plan.question().filter(|_| !accept_traffic) {
        return Err(ControlError::NotNow(format!(
            "没有开始测 {name}：{q}。确认之后再开始"
        )));
    }
    let (all, layer, live) = (tasks.clone(), layer.clone(), live.clone());
    Ok(tasks.start(events, Kind::Benchmark, Some(name), move |p| {
        let copying = || copying(&all);
        test_location(&layer, &live, id, &Options::default(), &copying, p).map(Report::Benchmark)
    }))
}
