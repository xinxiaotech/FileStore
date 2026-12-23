//! 意外离线后自动恢复：不是用户下线的存储位置离线了（或者没有接入成功），又能访问、确认还是它
//! 自己之后，不等用户就上线。
//!
//! 常驻进程每次巡视调用一次 [`LiveLocations::auto_online`]。它看着后台的探测接连从设备上读到了
//! 几次这个存储位置自己的身份标记，读到得够久就在单独的线程里上线，和用户上线走同一条路
//! （关掉原来的实例、重新接入、再核对）。没有接入的存储位置没有驱动实例，这里给它一个只会读
//! 身份标记的实例来探测，标记对上之前不上锁、不清理、不写。
//!
//! 时好时坏的（接触不良、网络抖动）：刚恢复不久又离线的，要能访问得更久才再恢复。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{BroughtOnline, LiveLocations, LocationRecord, OnlineError, list};
use crate::data::DataLayer;
use crate::placement::DesiredState;
use crate::snapshot::readable_time;
use crate::storage::managed::{Health, ManagedOptions, ManagedStore};
use crate::storage::{
    Capabilities, Config, Driver, DriverSource, Limits, LocationId, ObjectId, ObjectStore, Stat,
    StorageError,
};
use crate::tasks::now_ms;

// 下面几个数是初值，推测，没有实测。

/// 又能访问之后，要连着这么久都能访问才自动恢复。
const STABLE: Duration = Duration::from_secs(10);
/// 刚恢复不久又离线的，每次把要等的时间加倍，最多到这么久。
const STABLE_MAX: Duration = Duration::from_secs(600);
/// 在线这么久没有再离线，要等的时间回到最初的。
const CALM: Duration = Duration::from_secs(1800);
/// 至少接连几次从设备上读到它自己的身份标记。
const PROBES: u32 = 3;
/// 一次自动上线过了这么久还没有做完，就告诉用户没有回应。
const STUCK: Duration = Duration::from_secs(10);

/// 第 `losses` 次离线之后，要连着能访问多久才自动恢复。
fn wait_after(losses: u32) -> Duration {
    let doubled = STABLE * 2u32.pow(losses.saturating_sub(1).min(16));
    doubled.min(STABLE_MAX)
}

/// 一个等着的存储位置会自动恢复。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoBack {
    /// 又能访问之后，要连着多久都能访问。
    pub wait: Duration,
    /// 又能访问了：大约还有多久恢复；还访问不到时是 `None`。刚又能访问、还没有开始数的，是
    /// 要等的全部时间。
    pub back_in: Option<Duration>,
    /// 这次离线之后已经试过，上一次没有成功的原因。
    pub failed: Option<String>,
    /// 正在自动上线，过了好一会儿还没有回应。
    pub stuck: bool,
}

/// 自动恢复做了什么，交给调用方记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoEvent {
    /// 恢复使用了。
    Back {
        name: String,
        /// 使用中离线的；假是之前没有接入成功。
        was_attached: bool,
        /// 从什么时候起不能用（毫秒）。
        lost_ms: u64,
        back_ms: u64,
    },
    /// 又能访问了，但没有接入成功；原因和上次一样的不再报告。
    Failed {
        name: String,
        reason: String,
        /// 之后要连着多久都能访问才再试。
        wait: Duration,
    },
}

impl AutoEvent {
    pub fn describe(&self) -> String {
        match self {
            Self::Back {
                name,
                was_attached,
                lost_ms,
                back_ms,
            } => {
                let (lost, back) = (readable_time(*lost_ms), readable_time(*back_ms));
                if *was_attached {
                    format!(
                        "存储位置 {name} 自动恢复了：{lost} 离线，{back} 恢复使用（身份标记核对一致）"
                    )
                } else {
                    format!(
                        "存储位置 {name} 自动接入了：从 {lost} 起没有接入，{back} 开始使用（身份标记核对一致）"
                    )
                }
            }
            Self::Failed { name, reason, wait } => format!(
                "存储位置 {name} 又能访问了，但自动恢复没有成功（{reason}）；连着 {}都能访问时再试",
                duration_text(*wait)
            ),
        }
    }
}

/// 给人看的一段时间：“10 秒”“3 分钟”，不满的进一。
pub(super) fn duration_text(d: Duration) -> String {
    let secs = d.as_millis().div_ceil(1000);
    if secs < 60 {
        format!("{} 秒", secs.max(1))
    } else {
        format!("{} 分钟", secs.div_ceil(60))
    }
}

/// 不能用了：从什么时候起（毫秒），那时是不是使用中。
pub(super) type Lost = (u64, bool);

/// 看着的一个存储位置。
#[derive(Default)]
struct Track {
    /// 用户让它下线过，那之后没有再接入：等用户上线。
    user_offline: bool,
    /// 看到它在线的时候。
    online_since: Option<Instant>,
    lost: Option<Lost>,
    /// 接连离线了几次（没能恢复的尝试也算），在线够久之后从头数。
    losses: u32,
    /// 又能访问了：从什么时候起一直能访问，和那时起看到的探测次数。
    reachable: Option<(Instant, u32)>,
    /// 正在上线：从什么时候开始的。
    attempting: Option<Instant>,
    /// 上一次没有成功的原因。
    failure: Option<String>,
}

/// 只用来探测的实例，和它按哪份配置打开。
type Watched = (LocationId, (String, Config), Arc<ManagedStore>);

#[derive(Default)]
pub(super) struct AutoOnline {
    /// 有没有在自动恢复：一次性的命令、正在停止的常驻进程没有。
    running: AtomicBool,
    tracks: Mutex<BTreeMap<LocationId, Track>>,
    watched: Mutex<Vec<Watched>>,
}

impl AutoOnline {
    pub(super) fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// 接入了：之前的都过去了，只留着离线过几次。`auto`：不是用户要的，这期间用户下线过它的话还要
    /// 看得出来。
    pub(super) fn attached(&self, id: LocationId, auto: bool) {
        let mut tracks = self.tracks.lock().unwrap();
        let t = tracks.entry(id).or_default();
        t.user_offline &= auto;
        t.online_since = None;
        t.lost = None;
        t.reachable = None;
        t.failure = None;
    }

    /// 用户让它下线过，那之后没有再接入。
    pub(super) fn user_offline(&self, id: LocationId) -> bool {
        let tracks = self.tracks.lock().unwrap();
        tracks.get(&id).is_some_and(|t| t.user_offline)
    }

    /// 不能用了的，从什么时候起。
    pub(super) fn lost_since(&self, id: LocationId) -> Option<Lost> {
        let tracks = self.tracks.lock().unwrap();
        tracks.get(&id).and_then(|t| t.lost)
    }

    pub(super) fn set_lost(&self, id: LocationId, lost: Option<Lost>) {
        let mut tracks = self.tracks.lock().unwrap();
        tracks.entry(id).or_default().lost = lost;
    }

    /// 用户要它上线（虽然没有成功）：不再算是用户让它下线的。
    pub(super) fn asked_online(&self, id: LocationId) {
        let mut tracks = self.tracks.lock().unwrap();
        tracks.entry(id).or_default().user_offline = false;
    }

    /// 没有接入的存储位置的探测结果。
    pub(super) fn watched_health(&self, id: LocationId) -> Option<Arc<Health>> {
        let watched = self.watched.lock().unwrap();
        let (_, _, m) = watched.iter().find(|(i, _, _)| *i == id)?;
        Some(m.health())
    }

    /// 正在自动上线。
    pub(super) fn attempting(&self, id: LocationId) -> bool {
        let tracks = self.tracks.lock().unwrap();
        tracks.get(&id).is_some_and(|t| t.attempting.is_some())
    }

    /// 等着的存储位置会不会自动恢复、大约什么时候。`failed`：不是没有试过，而是使用中离线了，或者
    /// 没有接入成功。`reachable`：又能访问了。
    pub(super) fn plan(
        &self,
        r: &LocationRecord,
        failed: bool,
        reachable: bool,
    ) -> Option<AutoBack> {
        if !self.running() {
            return None;
        }
        let tracks = self.tracks.lock().unwrap();
        let t = tracks.get(&r.id);
        let failure = t.and_then(|t| t.failure.clone());
        if let Some(began) = t.and_then(|t| t.attempting) {
            return Some(AutoBack {
                wait: STABLE,
                back_in: Some(Duration::ZERO),
                failed: failure,
                stuck: began.elapsed() >= STUCK,
            });
        }
        if !failed || !may_return(r) || t.is_some_and(|t| t.user_offline) {
            return None;
        }
        // 巡视还没有看到这次离线的，算上它。
        let losses = t.map_or(1, |t| t.losses + u32::from(t.lost.is_none()));
        let wait = wait_after(losses);
        let waited = t
            .and_then(|t| t.reachable)
            .map_or(Duration::ZERO, |(since, _)| since.elapsed());
        Some(AutoBack {
            wait,
            back_in: reachable.then(|| wait.saturating_sub(waited)),
            failed: failure,
            stuck: false,
        })
    }
}

/// 设置上允许自动恢复：打开了，并且期望状态是要用它的。待启用的什么都不用它，等用户。
pub(super) fn may_return(r: &LocationRecord) -> bool {
    let wanted = match r.desired {
        DesiredState::Enabled | DesiredState::ReadOnly | DesiredState::Drained => true,
        DesiredState::Pending | DesiredState::Offline => false,
    };
    wanted && r.auto_online
}

impl LiveLocations {
    /// 开始自动恢复意外离线的存储位置；之后要定期调用 [`Self::auto_online`]。
    pub fn start_auto_online(&self) {
        self.auto.running.store(true, Ordering::SeqCst);
    }

    /// 不再自动恢复：常驻进程要停止了。正在做的不再交给数据层。
    pub fn stop_auto_online(&self) {
        self.auto.running.store(false, Ordering::SeqCst);
    }

    /// 巡视一次：看各存储位置丢了没有、又能访问多久了，够久的在单独的线程里上线，做完用 `on_event`
    /// 报告。自己不访问存储位置，不会卡住。`now` 是现在（测试里可以往后拨）。
    pub fn auto_online(
        self: &Arc<Self>,
        layer: &Arc<DataLayer>,
        drivers: &Arc<dyn DriverSource>,
        now: Instant,
        on_event: &Arc<dyn Fn(AutoEvent) + Send + Sync>,
    ) {
        if !self.auto.running() {
            return;
        }
        let mut due = Vec::new();
        {
            // 拿着它读记录：用户刚做完的上线（见 `attached`）不会被之前读到的“下线”盖掉。
            let mut tracks = self.auto.tracks.lock().unwrap();
            let Ok(records) = list(&self.meta) else {
                return;
            };
            tracks.retain(|id, t| t.attempting.is_some() || records.iter().any(|r| r.id == *id));
            let mut watched = self.auto.watched.lock().unwrap();
            watched.retain(|(id, opened, _)| {
                records.iter().any(|r| {
                    r.id == *id
                        && (&r.driver, &r.config) == (&opened.0, &opened.1)
                        && r.desired != DesiredState::Offline
                        && self.health_of(*id).is_none()
                })
            });
            for r in &records {
                let t = tracks.entry(r.id).or_default();
                // 正在自动上线的也要记下：用户可能在它做完之前又改了回来。
                if r.desired == DesiredState::Offline {
                    t.user_offline = true;
                    t.online_since = None;
                    t.lost = None;
                    t.reachable = None;
                    t.failure = None;
                    continue;
                }
                if t.attempting.is_some() {
                    continue;
                }
                let attached = self.store_of(r.id);
                let lost_for = attached.as_ref().map(|m| m.health().offline_for());
                if lost_for == Some(None) {
                    // 在线，或者正在确认是不是离线了。
                    let since = *t.online_since.get_or_insert(now);
                    t.user_offline = false;
                    t.lost = None;
                    t.reachable = None;
                    if now.saturating_duration_since(since) >= CALM {
                        t.losses = 0;
                    }
                    continue;
                }
                if attached.is_none() && self.problem_of(r.id).is_none() {
                    // 没有试过接入它（例如下线之后只改了期望状态）：等用户上线。
                    t.lost = None;
                    continue;
                }
                if t.lost.is_none() {
                    let for_ms = lost_for.flatten().map_or(0, |d| d.as_millis() as u64);
                    t.lost = Some((now_ms().saturating_sub(for_ms), attached.is_some()));
                    t.online_since = None;
                    t.losses = t.losses.saturating_add(1);
                }
                let auto = may_return(r) && !t.user_offline;
                let m = match attached {
                    Some(m) => {
                        // 接入过的由后台维护探测。
                        m.probe_device(auto);
                        m
                    }
                    None => {
                        let m = watch(&mut watched, r, drivers);
                        m.probe_device(auto);
                        m.check_marker_in_background();
                        m
                    }
                };
                let count = m.health().own_in_a_row();
                t.reachable = match t.reachable {
                    _ if !auto || count == 0 => None,
                    Some((since, seen)) if count >= seen => Some((since, count)),
                    // 刚又能访问，或者中间断过。
                    _ => Some((now, count)),
                };
                let Some((since, _)) = t.reachable else {
                    continue;
                };
                if count >= PROBES && now.saturating_duration_since(since) >= wait_after(t.losses) {
                    t.attempting = Some(Instant::now());
                    due.push(r.id);
                }
            }
        }
        for id in due {
            let (live, layer, drivers, on_event) = (
                self.clone(),
                layer.clone(),
                drivers.clone(),
                on_event.clone(),
            );
            let started = std::thread::Builder::new().spawn(move || {
                if let Some(e) = live.come_back(&layer, drivers.as_ref(), id) {
                    on_event(e);
                }
            });
            if started.is_err() {
                // 开不了线程：下一次巡视再试。
                self.auto
                    .tracks
                    .lock()
                    .unwrap()
                    .entry(id)
                    .or_default()
                    .attempting = None;
            }
        }
    }

    /// 自动上线一个存储位置。
    fn come_back(
        &self,
        layer: &DataLayer,
        drivers: &dyn DriverSource,
        id: LocationId,
    ) -> Option<AutoEvent> {
        let lost = self.auto.lost_since(id);
        // 占不到：用户正在上线或下线它，以那边的为准。
        let result = self
            .claim(id)
            .map(|_claim| self.reattach(layer, drivers, id, true));
        // 没有接入时再看一次还要不要它：不要了的（用户刚下线、移除、关了这个设置，或者在停止）不算
        // 没有成功。
        let records = list(&self.meta).unwrap_or_default();
        let record = records.into_iter().find(|r| r.id == id);
        let wanted = self.auto.running() && record.as_ref().is_some_and(may_return);
        let mut tracks = self.auto.tracks.lock().unwrap();
        let t = tracks.entry(id).or_default();
        t.attempting = None;
        t.reachable = None;
        let name = record?.name;
        match result? {
            Ok(BroughtOnline::Already) => None,
            Ok(BroughtOnline::Online(_)) => {
                let back_ms = now_ms();
                let (lost_ms, was_attached) = lost.unwrap_or((back_ms, true));
                Some(AutoEvent::Back {
                    name,
                    was_attached,
                    lost_ms,
                    back_ms,
                })
            }
            Err(OnlineError::Unwanted(_)) => None,
            Err(_) if !wanted => None,
            Err(e) => {
                t.losses = t.losses.saturating_add(1);
                let reason = e.to_string();
                if t.failure.as_ref() == Some(&reason) {
                    return None;
                }
                t.failure = Some(reason.clone());
                Some(AutoEvent::Failed {
                    name,
                    reason,
                    wait: wait_after(t.losses),
                })
            }
        }
    }
}

/// 没有接入的存储位置的探测实例，没有就建一个；不访问存储位置。
fn watch(
    watched: &mut Vec<Watched>,
    r: &LocationRecord,
    drivers: &Arc<dyn DriverSource>,
) -> Arc<ManagedStore> {
    if let Some((_, _, m)) = watched.iter().find(|(id, _, _)| *id == r.id) {
        return m.clone();
    }
    let store = Arc::new(MarkerOnly {
        drivers: drivers.clone(),
        driver: r.driver.clone(),
        config: r.config.clone(),
        open: std::sync::Mutex::new(None),
    });
    let m = Arc::new(ManagedStore::unattached(
        r.id,
        store,
        ManagedOptions::default(),
    ));
    watched.push((r.id, (r.driver.clone(), r.config.clone()), m.clone()));
    m
}

/// 一直开着的实例，和打开它的驱动。
type Kept = (Arc<dyn Driver>, Arc<dyn ObjectStore>);

/// 只会读身份标记的实例：不接入（不上锁、不清理、不写）。每次现打开、读完就关；打开的代价大的驱动
/// （见 [`Driver::keep_open`]）一直开着。
struct MarkerOnly {
    drivers: Arc<dyn DriverSource>,
    driver: String,
    config: Config,
    open: std::sync::Mutex<Option<Kept>>,
}

impl MarkerOnly {
    fn read(
        &self,
        f: impl FnOnce(&dyn ObjectStore) -> Result<Option<LocationId>, StorageError>,
    ) -> Result<Option<LocationId>, StorageError> {
        // 每次现找：驱动可能刚被启用、停用，或者换了。
        let driver = self.drivers.find(&self.driver);
        let mut open = self.open.lock().unwrap();
        // 换了驱动、或者用不了了，原来开着的就关掉。
        open.take_if(|(d, _)| !driver.as_ref().is_ok_and(|now| Arc::ptr_eq(now, d)));
        let driver = driver.map_err(|_| StorageError::Unsupported)?;
        if let Some((_, store)) = &*open {
            let store = store.clone();
            drop(open);
            return f(store.as_ref());
        }
        let store: Arc<dyn ObjectStore> = Arc::from(driver.open(&self.config)?);
        if driver.keep_open() {
            *open = Some((driver, store.clone()));
            drop(open);
            return f(store.as_ref());
        }
        drop(open);
        let id = f(store.as_ref());
        let _ = store.close();
        id
    }
}

impl ObjectStore for MarkerOnly {
    fn put(&self, _: ObjectId, _: &[u8]) -> Result<(), StorageError> {
        Err(StorageError::Unavailable)
    }

    fn get(&self, _: ObjectId) -> Result<Vec<u8>, StorageError> {
        Err(StorageError::Unavailable)
    }

    fn delete(&self, _: ObjectId) -> Result<(), StorageError> {
        Err(StorageError::Unavailable)
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        Err(StorageError::Unavailable)
    }

    fn limits(&self) -> Limits {
        Limits {
            min: 0,
            max: 0,
            preferred: 0,
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.read(|s| s.identity())
    }

    fn identity_from_device(&self) -> Result<Option<LocationId>, StorageError> {
        self.read(|s| s.identity_from_device())
    }

    fn claim(&self, _: LocationId) -> Result<(), StorageError> {
        Err(StorageError::Unavailable)
    }

    fn init(&self, _: LocationId) -> Result<(), StorageError> {
        Err(StorageError::Unavailable)
    }

    fn close(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Attached, add, attach_all, set_auto_online, set_desired as desire};
    use super::*;
    use crate::meta::Meta;
    use crate::storage::memory::{Control, MemoryDriver, Op};

    /// 一块内存盘 a 上的存储位置，和可以往后拨的现在。
    struct Rig {
        meta: Arc<Meta>,
        disk: Control,
        drivers: Arc<dyn DriverSource>,
        live: Arc<LiveLocations>,
        layer: Arc<DataLayer>,
        events: Arc<Mutex<Vec<AutoEvent>>>,
        now: Instant,
        id: LocationId,
    }

    /// `before` 在接入之前做。
    fn rig(before: impl FnOnce(&Meta, &Control)) -> Rig {
        let mem = Arc::new(MemoryDriver::new());
        let drivers: Vec<Arc<dyn Driver>> = vec![mem.clone()];
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.init_tile_size(16).unwrap();
        let config = Config::new().with("name", "a");
        let clock = crate::clock::SystemClock;
        let id = add(&meta, &drivers, &clock, "a", "memory", config)
            .unwrap()
            .id;
        desire(&meta, "a", DesiredState::Enabled).unwrap();
        let disk = mem.control("a").unwrap();
        before(&meta, &disk);
        let mut attached: Attached = attach_all(&meta, &drivers).unwrap();
        let live = Arc::new(LiveLocations::new(meta.clone(), &attached));
        live.start_auto_online();
        let layer = DataLayer::new(
            meta.clone(),
            std::mem::take(&mut attached.stores),
            Arc::new(crate::clock::SystemClock),
            crate::data::Options::default(),
        )
        .unwrap()
        .with_locations(live.clone());
        Rig {
            meta,
            disk,
            drivers: Arc::new(drivers),
            live,
            layer: Arc::new(layer),
            events: Arc::default(),
            now: Instant::now(),
            id,
        }
    }

    impl Rig {
        fn online(&self) -> bool {
            self.live.health_of(self.id).is_some_and(|h| h.online())
        }

        fn events(&self) -> Vec<AutoEvent> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }

        fn desire(&self, d: DesiredState) {
            desire(&self.meta, "a", d).unwrap();
        }

        fn auto(&self) -> Option<AutoBack> {
            self.live.waiting().first().and_then(|w| w.auto.clone())
        }

        /// 过 5 秒，巡视一次：和常驻进程一样，先放开下线的，再看有没有要自动恢复的，再探测。
        fn patrol(&mut self) {
            self.now += Duration::from_secs(5);
            self.live.release_taken_offline(&self.layer);
            let events = self.events.clone();
            let log: Arc<dyn Fn(AutoEvent) + Send + Sync> =
                Arc::new(move |e| events.lock().unwrap().push(e));
            self.live
                .auto_online(&self.layer, &self.drivers, self.now, &log);
            // 做完的线程放开了 `log`：结果也报告过了。
            let deadline = Instant::now() + Duration::from_secs(60);
            while self.live.auto.attempting(self.id) || Arc::strong_count(&log) > 1 {
                assert!(Instant::now() < deadline, "自动上线没有做完");
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut all = self.live.managed();
            {
                let w = self.live.auto.watched.lock().unwrap();
                all.extend(w.iter().map(|(_, _, m)| m.clone()));
            }
            for m in all {
                m.check();
                // 巡视自己开始的那次探测也做完：真的常驻进程隔 5 秒才有下一次。
                while !m.settled() {
                    assert!(Instant::now() < deadline, "探测没有做完");
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }

        fn patrol_for(&mut self, secs: u64) {
            for _ in 0..secs / 5 {
                self.patrol();
            }
        }

        /// 巡视到它在线为止，返回用了几秒。
        fn seconds_until_online(&mut self) -> u64 {
            for n in 1..1000 {
                self.patrol();
                if self.online() {
                    return n * 5;
                }
            }
            panic!("一直没有恢复");
        }

        /// 拔掉，等到判定离线。
        fn lose(&mut self) {
            self.disk.set_offline(true);
            let m = self.live.store_of(self.id).unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            while m.health().offline_for().is_none() {
                assert!(Instant::now() < deadline, "没有判定离线");
                m.check();
                std::thread::sleep(Duration::from_millis(2));
            }
            self.patrol();
        }
    }

    #[test]
    fn the_wait_doubles_with_each_loss_up_to_a_limit() {
        let secs: Vec<u64> = [1, 2, 3, 6, 7, 8, 1000]
            .map(|n| wait_after(n).as_secs())
            .into();
        assert_eq!(secs, [10, 20, 40, 320, 600, 600, 600]);
        assert_eq!(duration_text(Duration::from_secs(10)), "10 秒");
        assert_eq!(duration_text(Duration::from_millis(9500)), "10 秒");
        assert_eq!(duration_text(Duration::from_secs(320)), "6 分钟");
    }

    #[test]
    fn a_lost_location_comes_back_after_being_reachable_for_a_while() {
        let mut r = rig(|_, _| {});
        r.patrol();
        let old = r.live.store_of(r.id).unwrap();
        r.lose();
        r.patrol_for(60);
        assert!(!r.online());
        let w = &r.live.waiting()[0];
        assert!(w.attached && !w.reachable);
        assert_eq!(
            w.auto,
            Some(AutoBack {
                wait: STABLE,
                back_in: None,
                failed: None,
                stuck: false,
            })
        );
        assert!(w.describe().contains("就自动恢复使用"), "{}", w.describe());
        // 接回来：不是一读到就恢复，要连着一会儿都读得到。
        r.disk.set_offline(false);
        r.patrol();
        r.patrol();
        assert!(!r.online());
        let w = &r.live.waiting()[0];
        assert!(w.reachable && r.auto().unwrap().back_in.is_some(), "{w:?}");
        assert!(w.describe().contains("后自动恢复使用"), "{}", w.describe());
        assert_eq!(r.events(), []);
        let took = r.seconds_until_online();
        assert!((5..=10).contains(&took), "{took}");
        let events = r.events();
        let [
            AutoEvent::Back {
                name,
                was_attached: true,
                lost_ms,
                back_ms,
            },
        ] = &events[..]
        else {
            panic!("{events:?}");
        };
        assert!(name == "a" && lost_ms <= back_ms);
        assert!(events[0].describe().contains("自动恢复了"));
        assert!(r.live.waiting().is_empty());
        // 换了新的实例，原来的关掉了。
        assert!(!Arc::ptr_eq(&old, &r.live.store_of(r.id).unwrap()));
        let blob = r.layer.create().unwrap();
        r.layer.write_at(blob, 0, b"x").unwrap();
        r.layer.flush(blob).unwrap();
        assert_eq!(r.disk.object_count(), 1);
    }

    /// 又能访问了的总说得出大约还有多久，说不出就会显示成要用户上线：刚发现它又能访问、刚试过一次没
    /// 成功，而巡视还没有开始数的时候也一样；又访问不到了的不说还有多久。
    #[test]
    fn a_reachable_location_always_says_when_it_comes_back() {
        let mut r = rig(|_, _| {});
        let says_when = |r: &Rig| {
            for w in r.live.waiting() {
                let auto = w.auto.as_ref().unwrap();
                assert_eq!(auto.back_in.is_some(), w.reachable, "{w:?}");
                let text = w.describe();
                assert!(!text.contains("不会自动恢复"), "{text}");
            }
        };
        r.lose();
        says_when(&r);
        r.disk.set_offline(false);
        r.patrol();
        assert_eq!(r.auto().unwrap().back_in, Some(STABLE), "从头等够");
        says_when(&r);
        r.patrol();
        says_when(&r);
        // 又断开：探测已经知道访问不到了，巡视还没有看到。
        r.disk.set_offline(true);
        r.patrol();
        assert!(!r.live.waiting()[0].reachable);
        says_when(&r);
        // 接入不了，一次次再试。
        r.disk.set_offline(false);
        r.disk.set_read_only(true);
        let mut failed = 0;
        for _ in 0..60 {
            r.patrol();
            says_when(&r);
            failed += r.events().len();
        }
        assert_eq!(failed, 1);
    }

    /// 又能访问却一直接入不了：说上次为什么没有成功、什么时候再试，不说成等着就行；恢复之后不再提。
    #[test]
    fn a_failed_attempt_is_named_until_it_is_back() {
        let mut r = rig(|_, _| {});
        r.lose();
        r.disk.set_offline(false);
        r.disk.set_read_only(true);
        let says = |r: &Rig| r.live.waiting()[0].describe();
        r.patrol();
        assert!(says(&r).contains("后自动恢复使用"), "{}", says(&r));
        while r.events().is_empty() {
            r.patrol();
        }
        let why = StorageError::ReadOnly.to_string();
        let failed = format!("上次自动恢复没有成功（{why}）");
        for _ in 0..30 {
            assert!(says(&r).contains(&failed), "{}", says(&r));
            assert!(says(&r).contains("再试"), "{}", says(&r));
            r.patrol();
        }
        // 刚试过一次就拔：下一次还早，不会正好在拔掉之后的那次巡视里又去试，换了原因。
        let losses = |r: &Rig| r.live.auto.tracks.lock().unwrap()[&r.id].losses;
        let before = losses(&r);
        while losses(&r) == before {
            r.patrol();
        }
        // 又拔掉了：原因和上次一样的只说一次。
        r.disk.set_offline(true);
        r.patrol();
        assert_eq!(says(&r).matches(&why).count(), 1, "{}", says(&r));
        assert!(says(&r).contains("能访问之后"), "{}", says(&r));
        r.disk.set_offline(false);
        r.disk.set_read_only(false);
        r.seconds_until_online();
        r.lose();
        assert!(!says(&r).contains("没有成功"), "{}", says(&r));
    }

    /// 自动上线卡在接入里很久：说还没有回应，不一直说马上恢复。
    #[test]
    fn an_attempt_that_hangs_says_that_there_is_no_answer() {
        let mut r = rig(|_, _| {});
        change_while_coming_back(&mut r, Op::Identity, |r| {
            let says = || r.live.waiting()[0].describe();
            assert!(says().contains("马上自动恢复使用"), "{}", says());
            {
                let mut tracks = r.live.auto.tracks.lock().unwrap();
                let t = tracks.get_mut(&r.id).unwrap();
                t.attempting = t.attempting.unwrap().checked_sub(STUCK);
            }
            assert!(says().contains("正在自动接入，还没有回应"), "{}", says());
        });
        assert!(r.online());
    }

    #[test]
    fn a_marker_seen_only_now_and_then_or_only_in_the_cache_does_not_bring_it_back() {
        let mut r = rig(|_, _| {});
        r.lose();
        for _ in 0..10 {
            r.disk.set_offline(false);
            r.patrol();
            r.patrol();
            r.disk.set_offline(true);
            r.patrol();
        }
        assert!(!r.online());
        r.disk.set_marker_cached(true);
        r.patrol_for(120);
        assert!(!r.online() && !r.live.reachable(r.id));
        assert_eq!(r.events(), []);
    }

    #[test]
    fn another_disk_or_no_marker_never_comes_back_by_itself() {
        let mut r = rig(|_, _| {});
        r.lose();
        r.disk.set_offline(false);
        for found in [None, Some(LocationId([9; 16]))] {
            r.disk.swap_identity(found);
            r.patrol_for(1800);
            assert!(!r.online() && !r.live.reachable(r.id));
            assert_eq!(r.events(), []);
        }
        r.disk.swap_identity(Some(r.id));
        r.seconds_until_online();
    }

    #[test]
    fn a_location_the_user_took_offline_waits_for_the_user() {
        let mut r = rig(|_, _| {});
        r.patrol();
        r.desire(DesiredState::Offline);
        r.patrol_for(120);
        assert!(!r.online());
        // 只把期望状态改回来，不是上线：照旧等用户，也不说会自动恢复。
        r.desire(DesiredState::Enabled);
        r.patrol_for(120);
        assert!(!r.online());
        assert_eq!(r.auto(), None);
        // 先意外离线，再被用户下线的也一样。
        r.live
            .bring_online(&r.layer, r.drivers.as_ref(), "a")
            .unwrap();
        r.lose();
        r.desire(DesiredState::Offline);
        r.patrol();
        r.disk.set_offline(false);
        r.patrol_for(120);
        r.desire(DesiredState::ReadOnly);
        r.patrol_for(120);
        assert!(!r.online());
        assert_eq!(r.events(), []);
        // 用户上线之后又意外离线：这回自己回来，仍是只读。
        r.live
            .bring_online(&r.layer, r.drivers.as_ref(), "a")
            .unwrap();
        r.lose();
        r.disk.set_offline(false);
        r.seconds_until_online();
        assert_eq!(list(&r.meta).unwrap()[0].desired, DesiredState::ReadOnly);
    }

    /// 待启用的没有人在用：离线了、没接入上，又能访问也只是说一声，等用户上线；启用之后和别的一样。
    #[test]
    fn a_location_that_is_not_enabled_yet_waits_for_the_user() {
        for attached in [true, false] {
            let mut r = rig(|m, disk| {
                desire(m, "a", DesiredState::Pending).unwrap();
                disk.set_offline(!attached);
            });
            if attached {
                r.lose();
            }
            r.patrol_for(60);
            r.disk.set_offline(false);
            r.patrol_for(1800);
            assert!(!r.online() && r.live.reachable(r.id));
            let w = r.live.waiting()[0].clone();
            assert!(w.describe().contains("不会自动恢复"), "{}", w.describe());
            assert_eq!((w.auto, r.events()), (None, vec![]));
            // 启用了，但还没有接入：它不是用户下线的，自己回来。
            r.desire(DesiredState::Enabled);
            let took = r.seconds_until_online();
            assert!((10..=20).contains(&took), "{took}");
        }
    }

    /// 命令行刚添加的，和意外离线的，由常驻进程的两处接入：同一个存储位置只接入一次。
    #[test]
    fn a_location_added_elsewhere_is_attached_once_and_then_looked_after() {
        let mut r = rig(|_, _| {});
        let config = Config::new().with("name", "b");
        let clock = crate::clock::SystemClock;
        let b = add(&r.meta, r.drivers.as_ref(), &clock, "b", "memory", config)
            .unwrap()
            .id;
        desire(&r.meta, "b", DesiredState::Enabled).unwrap();
        // 还没轮到接入它：不算意外离线，不抢着接入。
        r.patrol_for(60);
        assert!(r.live.health_of(b).is_none() && r.events().is_empty());
        assert_eq!(r.live.attach_added(&r.layer, &r.drivers), ["b"]);
        let store = r.live.store_of(b).unwrap();
        r.patrol_for(60);
        assert_eq!(r.live.attach_added(&r.layer, &r.drivers), [""; 0]);
        assert!(Arc::ptr_eq(&store, &r.live.store_of(b).unwrap()));
        assert_eq!(r.live.managed().len(), 2);
        assert_eq!(r.events(), []);
    }

    /// 刚添加的那次没有接入上：之后和启动时没接入上的一样自动恢复，不再当作新添加的。
    #[test]
    fn a_location_added_elsewhere_that_could_not_be_attached_comes_back() {
        let mut r = rig(|_, _| {});
        let config = Config::new().with("name", "b");
        let clock = crate::clock::SystemClock;
        let b = add(&r.meta, r.drivers.as_ref(), &clock, "b", "memory", config)
            .unwrap()
            .id;
        desire(&r.meta, "b", DesiredState::Enabled).unwrap();
        // 那时还没有这种驱动可用。
        let none: Arc<dyn DriverSource> = Arc::new(Vec::<Arc<dyn Driver>>::new());
        assert!(r.live.attach_added(&r.layer, &none).is_empty());
        assert!(r.live.problem_of(b).is_some());
        assert!(r.live.attach_added(&r.layer, &r.drivers).is_empty());
        r.id = b;
        r.seconds_until_online();
        assert!(matches!(
            &r.events()[..],
            [AutoEvent::Back { name, was_attached: false, .. }] if name == "b"
        ));
        assert_eq!(r.live.managed().len(), 2);
    }

    #[test]
    fn with_the_switch_off_it_is_only_reported_as_reachable() {
        let mut r = rig(|m, _| set_auto_online(m, "a", false).unwrap());
        assert!(!list(&r.meta).unwrap()[0].auto_online);
        r.lose();
        r.disk.set_offline(false);
        r.patrol_for(600);
        assert!(!r.online() && r.live.reachable(r.id));
        let w = &r.live.waiting()[0];
        assert!(
            w.auto.is_none() && w.describe().contains("不会自动恢复"),
            "{}",
            w.describe()
        );
        // 打开之后从头数够才恢复。
        set_auto_online(&r.meta, "a", true).unwrap();
        r.patrol();
        assert!(!r.online());
        let took = r.seconds_until_online();
        assert!((10..=20).contains(&took), "{took}");
    }

    #[test]
    fn a_location_that_keeps_getting_lost_waits_longer_each_time() {
        let mut r = rig(|_, _| {});
        let mut took = Vec::new();
        for _ in 0..8 {
            r.lose();
            r.disk.set_offline(false);
            took.push(r.seconds_until_online());
        }
        // 每次多等一倍，到 10 分钟为止；看到又能访问的那次巡视要多算几秒。
        for (n, secs) in took.iter().enumerate() {
            let wait = wait_after(n as u32 + 1).as_secs();
            assert!((wait..=wait + 10).contains(secs), "{took:?}");
        }
        assert_eq!(r.events().len(), 8);
        // 在线够久：从头算。
        r.patrol_for(CALM.as_secs() + 10);
        r.lose();
        r.disk.set_offline(false);
        assert!(r.seconds_until_online() <= 20);
    }

    #[test]
    fn a_location_that_could_not_be_attached_is_probed_and_comes_back() {
        let mut r = rig(|_, disk| disk.set_offline(true));
        r.patrol_for(60);
        let w = r.live.waiting()[0].clone();
        assert!(!w.attached && !w.reachable && w.auto.is_some());
        assert!(w.describe().contains("没有接入"), "{}", w.describe());
        // 探测不让别人用它，也不算接入。
        assert!(r.live.health_of(r.id).is_none() && r.live.managed().is_empty());
        r.disk.set_offline(false);
        r.patrol();
        assert!(r.live.reachable(r.id) && !r.online());
        r.seconds_until_online();
        assert!(matches!(
            r.events()[..],
            [AutoEvent::Back {
                was_attached: false,
                ..
            }]
        ));
        assert!(r.live.auto.watched_health(r.id).is_some());
        r.patrol();
        assert!(
            r.live.auto.watched_health(r.id).is_none(),
            "接入之后不再另外探测"
        );
    }

    #[test]
    fn a_failed_attempt_is_reported_once_and_tried_again_later() {
        let mut r = rig(|_, _| {});
        r.lose();
        r.disk.set_offline(false);
        // 探测读得到标记，上线时却接入不了。
        while r.events.lock().unwrap().is_empty() {
            r.patrol();
            assert!(!r.online());
            let due = {
                let t = r.live.auto.tracks.lock().unwrap();
                t[&r.id].reachable.is_some_and(|(since, _)| {
                    (r.now + Duration::from_secs(5)).saturating_duration_since(since) >= STABLE
                })
            };
            if due {
                let e = StorageError::Transient("还没准备好".into());
                r.disk.fail_next(Op::Identity, e, 1);
            }
        }
        let events = r.events();
        assert!(
            matches!(&events[..], [AutoEvent::Failed { reason, wait, .. }]
                if reason.contains("还没准备好") && wait.as_secs() == 20),
            "{events:?}"
        );
        r.disk.clear_failures();
        assert_eq!(r.auto().unwrap().wait.as_secs(), 20);
        let took = r.seconds_until_online();
        assert!((20..=35).contains(&took), "{took}");
    }

    /// 丢了又接回来，自动上线卡在 `at` 里的时候做 `change`，再让它做完。返回它报告的事。
    /// [`Op::Identity`] 在接入里，[`Op::Stat`] 在接入之后、交给数据层之前。
    fn change_while_coming_back(r: &mut Rig, at: Op, change: fn(&Rig)) -> Option<AutoEvent> {
        r.lose();
        r.disk.set_offline(false);
        let held = r.disk.hold_until_dropped(at);
        {
            let mut tracks = r.live.auto.tracks.lock().unwrap();
            tracks.get_mut(&r.id).unwrap().attempting = Some(Instant::now());
        }
        let (live, layer, drivers, id) = (r.live.clone(), r.layer.clone(), r.drivers.clone(), r.id);
        let coming = std::thread::spawn(move || live.come_back(&layer, drivers.as_ref(), id));
        r.disk.wait_held(1);
        // 用户同时点上线：马上告知还没有结束。
        let e = r
            .live
            .bring_online(&r.layer, r.drivers.as_ref(), "a")
            .unwrap_err();
        assert!(matches!(e, OnlineError::Failed(m) if m.contains("还没有结束")));
        change(r);
        drop(held);
        coming.join().unwrap()
    }

    /// 自动上线卡在接入里的时候，用户（可能是别的进程）下线、关了设置、移除了它，或者常驻进程开始
    /// 停止：以用户的为准，不接入，也不当作没有成功。
    #[test]
    fn what_the_user_does_while_it_is_coming_back_wins() {
        type Change = fn(&Rig);
        let gone: [Change; 2] = [
            |r| r.desire(DesiredState::Offline),
            |r| {
                super::super::remove(&r.meta, "a", true).unwrap();
            },
        ];
        // 这两样改回来之后，它还是意外离线的，照样自动恢复。
        let paused: [(Change, Change); 2] = [
            (
                |r| set_auto_online(&r.meta, "a", false).unwrap(),
                |r| set_auto_online(&r.meta, "a", true).unwrap(),
            ),
            (
                |r| r.live.stop_auto_online(),
                |r| r.live.start_auto_online(),
            ),
        ];
        let changes = gone.map(|c| (c, None)).into_iter();
        let changes = changes.chain(paused.map(|(c, back)| (c, Some(back))));
        for (n, (change, back)) in changes.enumerate() {
            for at in [Op::Identity, Op::Stat] {
                let mut r = rig(|_, _| {});
                let reported = change_while_coming_back(&mut r, at, change);
                assert_eq!(reported, None, "第 {n} 种 {at:?}");
                assert!(!r.online(), "第 {n} 种 {at:?}");
                r.patrol_for(120);
                assert!(!r.online(), "第 {n} 种 {at:?}");
                assert_eq!(r.events(), []);
                let Some(back) = back else {
                    assert_eq!(r.live.problem_of(r.id), None, "第 {n} 种 {at:?}");
                    continue;
                };
                let w = r.live.waiting()[0].clone();
                assert!(w.auto.is_none() && w.reason.is_some(), "{w:?}");
                back(&r);
                r.patrol();
                assert!(r.auto().is_some(), "第 {n} 种 {at:?}");
                r.seconds_until_online();
                // 仍记得是使用中离线的，不是没有接入过。
                assert!(
                    matches!(
                        r.events()[..],
                        [AutoEvent::Back {
                            was_attached: true,
                            ..
                        }]
                    ),
                    "第 {n} 种 {at:?}"
                );
            }
        }
    }

    /// 自动上线卡着的时候用户下线了它、又改回启用：下线过的等用户上线，不因为改了回来就接着接入。
    #[test]
    fn taking_it_offline_and_undoing_that_while_it_is_coming_back_still_waits_for_the_user() {
        for at in [Op::Identity, Op::Stat] {
            let mut r = rig(|_, _| {});
            let reported = change_while_coming_back(&mut r, at, |r| {
                let log: Arc<dyn Fn(AutoEvent) + Send + Sync> = Arc::new(|_| {});
                r.desire(DesiredState::Offline);
                r.live.auto_online(&r.layer, &r.drivers, r.now, &log);
                r.desire(DesiredState::Enabled);
            });
            assert_eq!(reported, None, "{at:?}");
            assert!(!r.online(), "{at:?}");
            r.patrol_for(120);
            assert!(!r.online(), "{at:?}");
            assert_eq!((r.auto(), r.events()), (None, vec![]), "{at:?}");
            assert_eq!(r.live.waiting()[0].reason, None);
            r.live
                .bring_online(&r.layer, r.drivers.as_ref(), "a")
                .unwrap();
            r.lose();
            r.disk.set_offline(false);
            r.seconds_until_online();
        }
    }

    /// 自动上线期间元数据库读不出来，不知道还要不要它：不接入，过一会儿再试。
    #[test]
    fn a_metadata_error_while_it_is_coming_back_does_not_lose_track_of_it() {
        for at in [Op::Identity, Op::Stat] {
            let mut r = rig(|_, _| {});
            change_while_coming_back(&mut r, at, |r| {
                let sql = "ALTER TABLE location RENAME TO location_away";
                r.meta.with(|c| Ok(c.execute_batch(sql)?)).unwrap();
            });
            let sql = "ALTER TABLE location_away RENAME TO location";
            r.meta.with(|c| Ok(c.execute_batch(sql)?)).unwrap();
            assert!(!r.online());
            r.patrol();
            assert!(r.auto().is_some(), "{at:?}");
            r.seconds_until_online();
        }
    }

    #[test]
    fn probing_a_directory_that_is_not_attached_leaves_it_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk");
        std::fs::create_dir(&disk).unwrap();
        let probe = MarkerOnly {
            drivers: Arc::new(crate::storage::builtin_drivers()),
            driver: "local-dir".into(),
            config: Config::new().with("path", disk.to_str().unwrap()),
            open: Default::default(),
        };
        assert_eq!(probe.identity_from_device(), Ok(None));
        std::fs::create_dir(disk.join("incoming")).unwrap();
        let left = disk.join(format!("incoming/filestore-object.{}", "0a".repeat(16)));
        std::fs::write(&left, b"mine").unwrap();
        std::fs::write(disk.join(".location"), "0b".repeat(16)).unwrap();
        let found = probe.identity_from_device();
        assert_eq!(found, Ok(Some(LocationId([0x0b; 16]))));
        assert!(left.exists() && !disk.join(".lock").exists());
        std::fs::rename(&disk, dir.path().join("away")).unwrap();
        assert!(probe.identity_from_device().is_err());
    }
}
