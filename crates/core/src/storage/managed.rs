//! 存储管理：包在驱动实例外面，加上并发限制、健康状态和快速失败。
//!
//! 驱动的调用是阻塞的、没法中途取消，所以不做抢占式超时：调用多久都等它返回。
//!
//! 单个调用失败说明不了整个存储位置离线了（可能只是一个 object 读不出来）。所以连续失败达到阈值
//! 时，由后台线程读一次身份标记来确认（有时限，不挡着调用者）：读到它自己的就不算离线；读不到的，
//! 过几秒再读一次，还读不到才判定离线，这几秒里状态是“正在确认”，调用立刻失败。后台另外每隔几秒
//! 读一次身份标记、查一次空间，读不到的也算一次失败。读标记超时、但别的读写这期间照样成功的，
//! 盘只是忙不过来，不算读不到。读到的标记不是这个存储位置的（盘被拔掉或换掉、目录还在），马上离线，不用再确认：
//! 那里的东西不能当成它的。
//!
//! 离线之后的调用都立刻失败，不再拖住调用者。
//! 离线是这个实例的终点：它不会自己回到在线。后台的探测只核对身份标记，记下它又能访问了、
//! 接连读到了几次；上线时（用户上线，或者离线后自动上线）由存储位置管理关掉这个实例，
//! 重新接入一个新的（见 `locations`）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use super::{
    Capabilities, Limits, LocationId, MergeSpace, MergeStep, MergeUrgency, ObjectId, ObjectStore,
    Residue, SegmentInfo, Stat, StorageError,
};

#[derive(Clone, Debug)]
pub struct ManagedOptions {
    /// 同时进行的调用数上限（每个存储位置各自一份）。
    pub max_concurrent: usize,
    /// 连续失败多少次就读身份标记，确认是不是离线了。
    pub fail_threshold: u32,
    /// 读身份标记最多等多久，等不到算读不到。
    pub marker_timeout: Duration,
    /// 第一次读不到身份标记之后，隔多久再读一次。
    pub confirm_after: Duration,
}

impl Default for ManagedOptions {
    fn default() -> Self {
        // 初值，未实测。确认前隔的那几秒，单元测试里不用等；时限照旧：机器忙时短了会等不到。
        Self {
            max_concurrent: 8,
            fail_threshold: 3,
            marker_timeout: Duration::from_secs(10),
            confirm_after: Duration::from_millis(if cfg!(test) { 20 } else { 3000 }),
        }
    }
}

#[derive(Default)]
struct HealthState {
    failure_count: u32,
    offline_since: Option<Instant>,
    /// 读不到身份标记，过一会儿再读一次来确认：这期间不放行调用。
    confirming: bool,
    /// 离线之后，最近一次探测读到了这个存储位置自己的身份标记：它又能访问了，等着上线。
    reachable: bool,
    /// 离线之后，最近接连几次从设备上（不是系统的缓存里）读到了它自己的身份标记。
    own_in_a_row: u32,
    last_error: Option<LastError>,
    total: Option<u64>,
    free: Option<u64>,
    /// 所在文件系统的标识（驱动给出的）。
    filesystem: Option<u64>,
    /// 删掉了、还没有腾出来的字节数，和合并要知道的。
    reclaimable: Option<u64>,
    merge: Option<MergeSpace>,
    /// 正在写的字节数：开始写时已经从 `free` 里扣掉，写完之前查到的空间里可能还没有它们。
    writing: u64,
    /// 写成了的字节数的累计（回绕）。查空间期间写成的，查到的数里可能没有，也要扣掉。
    written: u64,
}

/// 最近一次出错。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastError {
    pub message: String,
    /// 出错的时间：自 UNIX 纪元起的毫秒数。
    pub at_ms: u64,
    /// 之后的操作已经成功，说明这个问题过去了：访问不到之类的错误，之后任何一次成功都算；
    /// 空间不足、只读这类写不进去的错误，要之后有一次写成功才算。
    pub resolved: bool,
    /// 是不是写不进去的那一类。
    write_only: bool,
}

/// 一个存储位置的运行状态，可以在驱动实例之外读取（存储位置视图、界面）。
#[derive(Default)]
pub struct Health {
    state: Mutex<HealthState>,
}

impl Health {
    /// 在线，可以使用。正在确认和离线时都是假。
    pub fn online(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.offline_since.is_none() && !s.confirming
    }

    /// 刚读不到身份标记，正在确认是不是离线了：几秒后回到在线，或者判定离线。
    pub fn confirming(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.offline_since.is_none() && s.confirming
    }

    fn offline(&self) -> bool {
        self.state.lock().unwrap().offline_since.is_some()
    }

    /// 离线了多久；没有判定离线返回 `None`。
    pub fn offline_for(&self) -> Option<Duration> {
        self.state
            .lock()
            .unwrap()
            .offline_since
            .map(|t| t.elapsed())
    }

    /// 离线之后又能访问了（最近一次探测读到了它自己的身份标记），等着上线。在线时是假。
    pub fn reachable(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.offline_since.is_some() && s.reachable
    }

    /// 离线之后，最近接连几次从设备上读到了它自己的身份标记；中间有一次没读到、或者只是从系统的
    /// 缓存里读到的，就从头数。自动上线靠它判断。
    pub fn own_in_a_row(&self) -> u32 {
        self.state.lock().unwrap().own_in_a_row
    }

    pub fn last_error(&self) -> Option<LastError> {
        self.state.lock().unwrap().last_error.clone()
    }

    /// 最近一次查到的空间。
    pub fn stat(&self) -> Stat {
        let h = self.state.lock().unwrap();
        Stat {
            total: h.total,
            free: h.free,
            filesystem: h.filesystem,
            reclaimable: h.reclaimable,
            merge: h.merge,
        }
    }

    /// 最近一次查到的（总空间，可用空间）。
    pub fn space(&self) -> (Option<u64>, Option<u64>) {
        let s = self.state.lock().unwrap();
        (s.total, s.free)
    }
}

/// 一次调用是做什么的：成功了能说明什么。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    /// 往里写数据：写得进去。
    Write,
    /// 别的读写删：访问得到。
    Read,
    /// 查空间：有的系统不访问设备也能回答，说明不了访问得到，不打断连续失败。
    Space,
}

/// 读一次身份标记的结果。
#[derive(Clone, Debug)]
enum Marker {
    /// 是这个存储位置自己的。
    Own,
    /// 是别的存储位置的，或者没有标记。
    Foreign,
    /// 读不到，或者等太久。
    Unreadable(StorageError),
    /// 说明不了存储位置怎样：因为本进程的问题没读成（例如打开的文件太多），或者等太久、但别的读写
    /// 这期间照样成功、或者还在驱动前面排着队（只是忙不过来）。
    Unknown(StorageError),
}

/// 读身份标记在单独的线程里进行，同一时刻至多一次：驱动卡住时也只占住这一个线程，
/// 同时要读的人等的是同一次。
#[derive(Default)]
struct MarkerRead {
    running: bool,
    /// 正在读的这一次是从设备上读的，没有用缓存。
    from_device: bool,
    /// 读完了几次。
    done: u64,
    last: Option<Marker>,
}

#[derive(Clone)]
pub struct ManagedStore(Arc<Shared>);

/// 见 [`ManagedStore::downgrade`]。
pub struct WeakManaged {
    shared: Weak<Shared>,
    calls_done: Arc<AtomicU64>,
}

impl WeakManaged {
    /// 见 [`ManagedStore::calls_done`]；实例已经释放的是最后的数。
    pub fn calls_done(&self) -> u64 {
        self.calls_done.load(Ordering::Relaxed)
    }

    pub fn upgrade(&self) -> Option<ManagedStore> {
        self.shared.upgrade().map(ManagedStore)
    }
}

/// 管理句柄和它的后台线程共用的部分。
struct Shared {
    /// 记录里的存储位置 id：和读到的身份标记核对。
    id: LocationId,
    inner: Arc<dyn ObjectStore>,
    health: Arc<Health>,
    opts: ManagedOptions,
    in_flight: Mutex<usize>,
    freed: Condvar,
    /// 做完了多少次读写删；实例释放之后还看得到（见 [`WeakManaged`]）。
    calls_done: Arc<AtomicU64>,
    /// 其中驱动做成了的次数：读身份标记超时的时候靠它分清是忙还是没有回应。
    succeeded: AtomicU64,
    marker: Mutex<MarkerRead>,
    marker_read: Condvar,
    /// 这几件事后台正在做，不再另起一次：确认是不是离线了，定期核对身份标记，查空间。
    confirming: AtomicBool,
    checking: AtomicBool,
    refreshing: AtomicBool,
    /// 离线之后的探测都从设备上读（见 [`ManagedStore::probe_device`]）。
    probe_device: AtomicBool,
}

impl ManagedStore {
    /// 没有接入的存储位置：一开始就是离线的，只用来探测它是不是又能访问了，不放行任何读写。
    pub fn unattached(id: LocationId, inner: Arc<dyn ObjectStore>, opts: ManagedOptions) -> Self {
        let m = Self::new(id, inner, opts);
        m.0.update(HealthState::go_offline);
        m
    }

    pub fn new(id: LocationId, inner: Arc<dyn ObjectStore>, opts: ManagedOptions) -> Self {
        Self(Arc::new(Shared {
            id,
            inner,
            health: Arc::new(Health::default()),
            opts,
            in_flight: Mutex::new(0),
            freed: Condvar::new(),
            calls_done: Arc::default(),
            succeeded: AtomicU64::new(0),
            marker: Mutex::default(),
            marker_read: Condvar::new(),
            confirming: AtomicBool::new(false),
            checking: AtomicBool::new(false),
            refreshing: AtomicBool::new(false),
            probe_device: AtomicBool::new(false),
        }))
    }

    /// 离线之后的探测是不是都从设备上读身份标记。要自动上线的才这样做：不靠系统缓存里的下结论；
    /// 等用户上线的不必，免得一直叫醒那块盘。
    pub fn probe_device(&self, on: bool) {
        self.0.probe_device.store(on, Ordering::Relaxed);
    }

    /// 同一个驱动实例上的新的管理句柄，状态从头开始：测试里代替“关掉再重新接入”。
    #[cfg(test)]
    pub(crate) fn reopened(&self) -> Self {
        Self::new(self.0.id, self.0.inner.clone(), self.0.opts.clone())
    }

    /// 后台没有正在做的检查：测试里等它们做完，不和下一步抢。
    #[cfg(test)]
    pub(crate) fn settled(&self) -> bool {
        let s = &self.0;
        [&s.confirming, &s.checking, &s.refreshing]
            .iter()
            .all(|b| !b.load(Ordering::SeqCst))
    }

    /// 有没有正在驱动里的调用。
    pub fn in_use(&self) -> bool {
        *self.0.in_flight.lock().unwrap() > 0
    }

    /// 做完了多少次读写删（查空间这类不算）：在变就是还有进展。
    pub fn calls_done(&self) -> u64 {
        self.0.calls_done.load(Ordering::Relaxed)
    }

    /// 一次读写删，做完了计进 [`Self::calls_done`]。
    fn count<T>(
        &self,
        write: bool,
        op: impl FnOnce(&dyn ObjectStore) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let r = self.0.call(if write { Use::Write } else { Use::Read }, op);
        self.0.calls_done.fetch_add(1, Ordering::Relaxed);
        if r.is_ok() {
            self.0.succeeded.fetch_add(1, Ordering::Relaxed);
        }
        r
    }

    /// 弱引用：句柄都放开之后，进行中的调用（和后台线程）结束之前还能从它取回句柄。
    pub fn downgrade(&self) -> WeakManaged {
        WeakManaged {
            shared: Arc::downgrade(&self.0),
            calls_done: self.0.calls_done.clone(),
        }
    }

    /// 剩下的调用是不是卡住了：还有调用在驱动里，而它已经判定离线，最近一次探测也读不到它自己的
    /// 身份标记。读得到的可能只是慢。
    pub fn stuck(&self) -> bool {
        self.in_use() && self.0.health.offline() && !self.0.health.reachable()
    }

    pub fn health(&self) -> Arc<Health> {
        self.0.health.clone()
    }

    /// 定期检查一次，由后台维护调用。都在后台线程里做，不等结果：驱动卡住时不拖住调用者，
    /// 上一次还没做完的不再另做。在线的核对身份标记、查一次空间；离线的看是不是又能访问了。
    pub fn check_in_background(&self) {
        self.check_marker_in_background();
        if self.0.health.online() {
            in_background(&self.0, |s| &s.refreshing, |s| drop(s.stat()));
        }
    }

    /// 接入之后查第一次空间：保留空间的判断从第一次写入起就要用。最多等 `limit`，等不到的在后台接着
    /// 查，这期间不知道空间有多少：查空间很慢的存储位置不能拖住启动。
    pub fn first_stat(&self, limit: Duration) {
        let s = self.0.clone();
        if s.refreshing.swap(true, Ordering::SeqCst) {
            return;
        }
        let (done, wait) = std::sync::mpsc::channel();
        let started = std::thread::Builder::new().spawn(move || {
            let _ = s.stat();
            s.refreshing.store(false, Ordering::SeqCst);
            let _ = done.send(());
        });
        match started {
            Ok(_) => drop(wait.recv_timeout(limit)),
            Err(_) => self.0.refreshing.store(false, Ordering::SeqCst),
        }
    }

    /// 同 [`Self::check_in_background`]，只核对身份标记，不查空间。
    ///
    /// 平时可以用系统缓存里的，免得盘一直睡不着；有调用在驱动里时盘本来就醒着，从设备上读，
    /// 卡住的盘才看得出来。
    pub fn check_marker_in_background(&self) {
        let job: fn(&Arc<Shared>) = if self.in_use() {
            |s| s.check(true)
        } else {
            |s| s.check(false)
        };
        in_background(&self.0, |s| &s.checking, job);
    }

    /// 核对一次身份标记，做完才返回（读有时限）。
    pub fn check(&self) {
        self.0.check(false);
    }
}

/// 在后台线程里做 `job`；`busy` 标着上一次还没做完时不做。
fn in_background(s: &Arc<Shared>, busy: fn(&Shared) -> &AtomicBool, job: fn(&Arc<Shared>)) {
    if busy(s).swap(true, Ordering::SeqCst) {
        return;
    }
    let me = s.clone();
    let started = std::thread::Builder::new().spawn(move || {
        job(&me);
        busy(&me).store(false, Ordering::SeqCst);
    });
    if started.is_err() {
        busy(s).store(false, Ordering::SeqCst);
    }
}

impl Shared {
    fn check(self: &Arc<Self>, from_device: bool) {
        if self.health.offline() {
            self.probe(from_device || self.probe_device.load(Ordering::Relaxed));
        } else {
            let _ = self.identity(from_device);
        }
    }

    /// 靠身份标记确认这个存储位置还在不在（见模块说明）。
    fn confirm(self: &Arc<Self>) {
        let since = self.succeeded.load(Ordering::Relaxed);
        match self.read_marker(true, since) {
            Marker::Unreadable(e) => {
                self.update(|h| {
                    h.last_error = Some(failure(&e, false));
                    h.confirming = true;
                });
                std::thread::sleep(self.opts.confirm_after);
                // 从开始确认算起有别的调用做成了的，也不算没有回应。
                match self.read_marker(true, since) {
                    Marker::Unreadable(e) => self.go_offline(&e),
                    m => self.settle(m),
                }
            }
            m => self.settle(m),
        }
    }

    /// 读到了（或者说明不了什么）：是自己的就照常使用，不是自己的马上离线。
    fn settle(&self, m: Marker) {
        match m {
            Marker::Foreign => self.go_offline(&StorageError::IdentityMismatch),
            Marker::Unreadable(e) => self.go_offline(&e),
            Marker::Own | Marker::Unknown(_) => self.update(|h| {
                h.confirming = false;
                h.failure_count = 0;
            }),
        }
    }

    /// 离线的存储位置：读到的是它自己的身份标记，就记下又能访问了。
    ///
    /// 不因此回到在线：那要重新接入，由用户上线，或者由存储位置管理看着这里记下的次数自动做
    /// （见 `locations::auto_online`）。
    fn probe(self: &Arc<Self>, from_device: bool) {
        let since = self.succeeded.load(Ordering::Relaxed);
        let reachable = match self.read_marker(from_device, since) {
            Marker::Own => true,
            Marker::Foreign | Marker::Unreadable(_) => false,
            Marker::Unknown(_) => return,
        };
        self.update(|h| {
            h.reachable = reachable;
            h.own_in_a_row = if reachable && from_device {
                h.own_in_a_row.saturating_add(1)
            } else {
                0
            };
        });
    }

    fn go_offline(&self, e: &StorageError) {
        self.update(|h| {
            h.last_error = Some(failure(e, false));
            h.go_offline();
        });
    }

    /// 改健康状况；因此不能再用的，叫醒排队等名额的调用，让它们马上失败。
    fn update(&self, f: impl FnOnce(&mut HealthState)) {
        let was_online = self.health.online();
        f(&mut self.health.state.lock().unwrap());
        if was_online && !self.health.online() {
            // 等着的人在这把锁里看完健康状况才睡下：经过它再叫，不会漏掉谁。
            drop(self.in_flight.lock().unwrap());
            self.freed.notify_all();
        }
    }

    /// 读一次身份标记，最多等 `marker_timeout`。已经有一次在读时等它的结果。`from_device`：从设备
    /// 上读，不用系统的缓存（见 [`ObjectStore::identity_from_device`]）；正在读的那一次可能来自缓存
    /// 时，等它读完再另读一次。
    ///
    /// 等不到时，别的读写删从 `since`（那时的 `succeeded`）之后又做成过的，盘只是忙不过来，不算读不到；
    /// 查空间不算，它不访问设备也能成功。驱动一次只做得了几件事、还没轮到读标记的也一样。
    fn read_marker(self: &Arc<Self>, from_device: bool, since: u64) -> Marker {
        let deadline = Instant::now() + self.opts.marker_timeout;
        let left = || deadline.saturating_duration_since(Instant::now());
        let (mut r, _) = self
            .marker_read
            .wait_timeout_while(self.marker.lock().unwrap(), left(), |r| {
                from_device && r.running && !r.from_device
            })
            .unwrap();
        let want = r.done + 1;
        if !r.running {
            let me = self.clone();
            let started = std::thread::Builder::new().spawn(move || {
                let read = if from_device {
                    me.inner.identity_from_device()
                } else {
                    me.inner.identity()
                };
                let m = match read {
                    Ok(Some(id)) if id == me.id => Marker::Own,
                    Ok(_) | Err(StorageError::IdentityMismatch) => Marker::Foreign,
                    Err(e @ StorageError::ProcessLimit(_)) => Marker::Unknown(e),
                    Err(e) => Marker::Unreadable(e),
                };
                let mut r = me.marker.lock().unwrap();
                r.running = false;
                r.done += 1;
                r.last = Some(m);
                me.marker_read.notify_all();
            });
            if let Err(e) = started {
                return Marker::Unknown(StorageError::ProcessLimit(e.to_string()));
            }
            r.running = true;
            r.from_device = from_device;
        }
        let (r, _) = self
            .marker_read
            .wait_timeout_while(r, left(), |r| r.done < want)
            .unwrap();
        match &r.last {
            Some(m) if r.done >= want => m.clone(),
            _ => {
                let late = StorageError::Transient(format!(
                    "读身份标记超过 {} 秒没有回应",
                    self.opts.marker_timeout.as_secs()
                ));
                let busy = self.inner.marker_queued();
                if !busy && self.succeeded.load(Ordering::Relaxed) == since {
                    Marker::Unreadable(late)
                } else {
                    Marker::Unknown(late)
                }
            }
        }
    }

    /// 开始写 `len` 字节之前，记下的可用空间先减掉它，不等下次查询：同时写的几个互相看得到，
    /// 两次查询之间连续写入时，判断保留空间用的数也不至于一直停在写之前。
    fn begin_put(&self, len: u64) {
        let mut h = self.health.state.lock().unwrap();
        h.free = h.free.map(|f| f.saturating_sub(len));
        h.writing += len;
    }

    /// 写完了：没写成的加回来；写的时候报空间不足，就记成没有可用空间，下次查询再更新。
    fn end_put(&self, len: u64, result: &Result<(), StorageError>) {
        let mut h = self.health.state.lock().unwrap();
        h.writing -= len;
        match result {
            Ok(()) => h.written = h.written.wrapping_add(len),
            Err(StorageError::NoSpace) => h.free = Some(0),
            Err(_) => h.free = h.free.map(|f| f.saturating_add(len)),
        }
    }

    /// 离线或正在确认时一律立刻失败，不进入驱动。
    fn call<T>(
        self: &Arc<Self>,
        what: Use,
        op: impl FnOnce(&dyn ObjectStore) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        if !self.health.online() {
            return Err(StorageError::Unavailable);
        }
        {
            // 排队时它可能离线了：拿到名额之后、和每次被叫醒时都再看一次。
            let mut n = self.in_flight.lock().unwrap();
            while self.health.online() && *n >= self.opts.max_concurrent.max(1) {
                n = self.freed.wait(n).unwrap();
            }
            if !self.health.online() {
                return Err(StorageError::Unavailable);
            }
            *n += 1;
        }
        let result = op(self.inner.as_ref());
        *self.in_flight.lock().unwrap() -= 1;
        self.freed.notify_one();
        self.record(&result, what);
        result
    }

    /// 重新读身份标记并和记录的 id 核对：不是它自己的（包括没有标记）就马上离线，返回
    /// “身份不符”；已经离线、正在确认的立刻失败。不占并发名额：别的调用占满时也要能核对。
    /// 有时限，驱动卡住时算读不到。
    fn identity(self: &Arc<Self>, from_device: bool) -> Result<Option<LocationId>, StorageError> {
        if !self.health.online() {
            return Err(StorageError::Unavailable);
        }
        let since = self.succeeded.load(Ordering::Relaxed);
        let r = match self.read_marker(from_device, since) {
            Marker::Own => Ok(Some(self.id)),
            Marker::Foreign => Err(StorageError::IdentityMismatch),
            Marker::Unreadable(e) => Err(e),
            // 没读到照实说，但不算它的错。
            Marker::Unknown(e) => return Err(e),
        };
        self.record(&r, Use::Read);
        r
    }

    fn stat(self: &Arc<Self>) -> Result<Stat, StorageError> {
        let since = self.health.state.lock().unwrap().written;
        let r = self.call(Use::Space, |s| s.stat());
        self.remember_space(&r, since);
        r
    }

    /// 记下查到的空间。`since` 是开始查时的 `written`：正在写的和查的期间写成的，查到的数里
    /// 可能还没有，照样扣掉（查的期间写成、其实已经算进去的会多扣一次，下次查询时更正）。
    fn remember_space(&self, r: &Result<Stat, StorageError>, since: u64) {
        if let Ok(st) = r {
            let mut h = self.health.state.lock().unwrap();
            let pending = h.writing.saturating_add(h.written.wrapping_sub(since));
            h.total = st.total;
            h.filesystem = st.filesystem;
            h.reclaimable = st.reclaimable;
            h.merge = st.merge;
            h.free = st.free.map(|f| f.saturating_sub(pending));
        }
    }

    /// 按调用结果更新健康状况。连续失败达到阈值时在后台确认是不是离线了，不在这里等。
    fn record<T>(self: &Arc<Self>, result: &Result<T, StorageError>, what: Use) {
        match result {
            // 离线之前已经进入驱动的调用成功了，也不让它回到在线。
            Ok(_) => self.update(|h| {
                if what != Use::Space {
                    h.failure_count = 0;
                }
                if let Some(e) = &mut h.last_error
                    && (what == Use::Write || !e.write_only)
                {
                    e.resolved = true;
                }
            }),
            // 访问不到或临时错误才算健康问题；找不到、已存在这类是正常的业务结果。
            Err(
                e @ (StorageError::Unavailable
                | StorageError::Transient(_)
                | StorageError::NeedsAttention(_)
                | StorageError::Busy(_)),
            ) => {
                let mut suspicious = false;
                self.update(|h| {
                    h.failure_count += 1;
                    h.last_error = Some(failure(e, false));
                    suspicious = h.failure_count >= self.opts.fail_threshold;
                });
                if suspicious && self.health.online() {
                    in_background(self, |s| &s.confirming, Shared::confirm);
                }
            }
            // 目录里现在是别的盘，或者没有挂载：一次就够判定，不是会过去的错误。
            Err(e @ StorageError::IdentityMismatch) => self.go_offline(e),
            Err(e @ (StorageError::NoSpace | StorageError::ReadOnly)) => {
                self.update(|h| h.last_error = Some(failure(e, true)));
            }
            // 本进程的问题（打开的文件太多）和这个存储位置无关，也不计。
            Err(_) => {}
        }
    }
}

impl HealthState {
    fn go_offline(&mut self) {
        self.confirming = false;
        if self.offline_since.is_none() {
            self.offline_since = Some(Instant::now());
            self.reachable = false;
            self.own_in_a_row = 0;
        }
    }
}

fn failure(e: &StorageError, write_only: bool) -> LastError {
    LastError {
        message: e.to_string(),
        at_ms: crate::util::now_ms(),
        resolved: false,
        write_only,
    }
}

impl ObjectStore for ManagedStore {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        let len = data.len() as u64;
        self.0.begin_put(len);
        let r = self.count(true, |s| s.put(id, data));
        self.0.end_put(len, &r);
        super::meter::add(len);
        r
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        let r = self.count(false, |s| s.get(id));
        if let Ok(d) = &r {
            super::meter::add(d.len() as u64);
        }
        r
    }

    fn get_from_device(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        let r = self.count(false, |s| s.get_from_device(id));
        if let Ok(d) = &r {
            super::meter::add(d.len() as u64);
        }
        r
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.count(false, |s| s.delete(id))
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        self.0.stat()
    }

    fn merge_step(&self, max: u64, how: MergeUrgency) -> Result<MergeStep, StorageError> {
        // 读一遍、写一遍。
        let r = self.count(false, |s| s.merge_step(max, how));
        if let Ok(step) = &r {
            super::meter::add(step.copied.saturating_mul(2));
        }
        r
    }

    fn recorded_stat(&self) -> Stat {
        self.0.health.stat()
    }

    fn merges(&self) -> bool {
        self.0.inner.merges()
    }

    fn merge_point(&self) -> Result<u64, StorageError> {
        self.0.call(Use::Space, |s| s.merge_point())
    }

    fn residue(&self, before: u64) -> Residue {
        self.0
            .call(Use::Space, |s| Ok(s.residue(before)))
            .unwrap_or_default()
    }

    fn abandon_merge(&self) {
        let _ = self.0.call(Use::Space, |s| {
            s.abandon_merge();
            Ok(())
        });
    }

    fn settle_deletes(&self) -> Result<(), StorageError> {
        self.count(false, |s| s.settle_deletes())
    }

    fn segments(&self) -> Result<Vec<SegmentInfo>, StorageError> {
        self.0.call(Use::Space, |s| s.segments())
    }

    fn activity(&self) -> (u64, usize) {
        (self.calls_done(), *self.0.in_flight.lock().unwrap())
    }

    fn limits(&self) -> Limits {
        self.0.inner.limits()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.inner.capabilities()
    }

    fn drop_cache(&self, id: ObjectId) -> bool {
        self.0
            .call(Use::Space, |s| Ok(s.drop_cache(id)))
            .unwrap_or(false)
    }

    fn position(&self, id: ObjectId) -> Option<u64> {
        let r = self.0.call(Use::Space, |s| Ok(s.position(id)));
        r.ok().flatten()
    }

    fn network(&self) -> bool {
        self.0.inner.network()
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.0.identity(false)
    }

    fn identity_from_device(&self) -> Result<Option<LocationId>, StorageError> {
        self.0.identity(true)
    }

    fn claim(&self, expected: LocationId) -> Result<(), StorageError> {
        self.0.inner.claim(expected)
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.0.inner.init(id)
    }

    fn close(&self) -> Result<(), StorageError> {
        self.0.inner.close()
    }

    fn put_snapshot(
        &self,
        name: &str,
        src: &mut dyn std::io::Read,
        len: u64,
    ) -> Result<(), StorageError> {
        self.0.begin_put(len);
        let r = self.count(true, |s| s.put_snapshot(name, src, len));
        self.0.end_put(len, &r);
        super::meter::add(len);
        r
    }

    fn get_snapshot(&self, name: &str, dst: &mut dyn std::io::Write) -> Result<u64, StorageError> {
        let r = self.count(false, |s| s.get_snapshot(name, dst));
        if let Ok(n) = &r {
            super::meter::add(*n);
        }
        r
    }

    fn list_snapshots(&self) -> Result<Vec<String>, StorageError> {
        self.count(false, |s| s.list_snapshots())
    }

    fn delete_snapshot(&self, name: &str) -> Result<(), StorageError> {
        self.count(false, |s| s.delete_snapshot(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::memory::{MemoryStore, Op};

    fn managed(opts: ManagedOptions) -> (ManagedStore, crate::storage::memory::Control) {
        let (store, control) = MemoryStore::standalone(Some(1000));
        store.init(ID).unwrap();
        (ManagedStore::new(ID, Arc::new(store), opts), control)
    }

    const ID: LocationId = LocationId([7; 16]);

    /// 判定离线要在后台再读两次身份标记，等它做完。
    fn wait_offline(m: &ManagedStore) {
        wait_until("判定离线", || m.health().offline());
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < deadline, "等待超时：{what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 16])
    }

    #[test]
    fn repeated_failures_mark_it_offline_and_calls_then_fail_fast() {
        let (m, c) = managed(ManagedOptions::default());
        assert!(m.health().online());
        c.set_offline(true);
        for _ in 0..3 {
            assert_eq!(m.put(oid(1), b"x"), Err(StorageError::Unavailable));
        }
        wait_offline(&m);
        assert!(m.health().last_error().is_some());
        // 离线后即使底层很慢，调用也立刻失败。
        c.set_delay(Duration::from_millis(300));
        let t = Instant::now();
        assert_eq!(m.get(oid(1)), Err(StorageError::Unavailable));
        assert!(t.elapsed() < Duration::from_millis(100));
        // 底层恢复了也不放行：离线之后不再进入驱动，要用户上线（换一个新的实例）。
        c.set_delay(Duration::ZERO);
        c.set_offline(false);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(m.put(oid(1), b"x"), Err(StorageError::Unavailable));
        assert_eq!(c.object_count(), 0);
        assert!(!m.health().online());
    }

    #[test]
    fn failures_of_one_object_do_not_take_the_location_out() {
        let (m, c) = managed(ManagedOptions::default());
        m.put(oid(1), b"x").unwrap();
        // 一个 object 一直读不出来，读多少次都一样：身份标记读得到，它还在线，错误照样报给调用者。
        c.fail_next(Op::Get, StorageError::Transient("坏扇区".into()), 20);
        for _ in 0..20 {
            assert!(matches!(m.get(oid(1)), Err(StorageError::Transient(_))));
            assert!(m.health().online());
        }
        let e = m.health().last_error().unwrap();
        assert!(e.message.contains("坏扇区") && !e.resolved, "{e:?}");
        wait_until("确认完了", || {
            !m.0.confirming.load(Ordering::SeqCst) && m.health().online()
        });
        assert_eq!(m.get(oid(1)).unwrap(), b"x");
    }

    #[test]
    fn a_short_outage_only_fails_calls_until_it_is_confirmed_to_be_back() {
        let (m, c) = managed(ManagedOptions {
            confirm_after: Duration::from_millis(500),
            ..Default::default()
        });
        c.set_offline(true);
        for _ in 0..3 {
            let _ = m.get(oid(1));
        }
        wait_until("正在确认", || m.health().confirming());
        // 确认期间：不算在线，调用立刻失败，不进入驱动、不排队，也还没有判定离线。
        c.set_offline(false);
        c.set_delay(Duration::from_millis(100));
        let t = Instant::now();
        assert_eq!(m.put(oid(1), b"x"), Err(StorageError::Unavailable));
        assert!(t.elapsed() < Duration::from_millis(80));
        assert!(!m.health().online() && !m.health().offline());
        assert_eq!(m.health().offline_for(), None);
        c.set_delay(Duration::ZERO);
        // 过一会儿再读到了它自己的标记：接着用，不用谁来上线。
        wait_until("回到在线", || m.health().online());
        assert!(!m.health().confirming());
        m.put(oid(1), b"x").unwrap();
    }

    #[test]
    fn a_marker_that_does_not_answer_counts_as_unreadable_and_callers_do_not_wait() {
        let (m, c) = managed(ManagedOptions {
            marker_timeout: Duration::from_millis(50),
            ..Default::default()
        });
        // 驱动卡住：读身份标记不返回。失败的调用马上返回自己的错误，后台等不到标记就判定离线。
        c.hold(Op::Identity);
        c.fail_next(Op::Get, StorageError::Transient("x".into()), 3);
        for _ in 0..3 {
            assert!(matches!(m.get(oid(1)), Err(StorageError::Transient(_))));
        }
        wait_offline(&m);
        let e = m.health().last_error().unwrap();
        assert!(e.message.contains("没有回应"), "{e:?}");
        // 卡住的读只有一次，再检查也不另起。
        m.check();
        m.check();
        assert!(!m.health().reachable());
        c.wait_held(1);
        c.release(Op::Identity);
        wait_until("又能访问了", || {
            m.check();
            m.health().reachable()
        });
        assert!(!m.health().online());
    }

    #[test]
    fn a_marker_still_in_the_cache_does_not_keep_a_dead_location_online() {
        let (m, c) = managed(ManagedOptions::default());
        c.set_marker_cached(true);
        c.set_offline(true);
        // 定期核对不访问设备（免得盘一直醒着），看不出来。
        m.check();
        assert!(m.health().online());
        for _ in 0..3 {
            let _ = m.get(oid(1));
        }
        wait_offline(&m);
    }

    #[test]
    fn a_location_that_hangs_with_its_marker_in_the_cache_is_noticed_by_the_periodic_check() {
        let (m, c) = managed(ManagedOptions {
            marker_timeout: Duration::from_millis(50),
            ..Default::default()
        });
        c.set_marker_cached(true);
        let held = [Op::Put, Op::Identity].map(|op| c.hold_until_dropped(op));
        std::thread::scope(|s| {
            s.spawn(|| m.put(oid(1), b"x"));
            c.wait_held(1);
            // 有调用卡在里面：盘本来就醒着，定期核对也从设备上读。
            wait_until("判定离线", || {
                m.check_marker_in_background();
                m.health().offline()
            });
            assert!(m.stuck());
            drop(held);
        });
    }

    /// 盘卡住了，查空间不访问设备、照样成功：定期核对一次次读不到标记，还是看得出来。
    #[test]
    fn answering_free_space_queries_does_not_hide_a_marker_that_cannot_be_read() {
        let (m, c) = managed(ManagedOptions {
            marker_timeout: Duration::from_millis(20),
            ..Default::default()
        });
        let held = c.hold_until_dropped(Op::Identity);
        for _ in 0..3 {
            m.stat().unwrap();
            m.check();
        }
        wait_offline(&m);
        drop(held);
    }

    /// 盘健康、只是忙不过来：读身份标记一直超时，别的读写照样成功。
    #[test]
    fn a_busy_location_with_a_slow_marker_stays_online_while_other_calls_succeed() {
        let (m, c) = managed(ManagedOptions {
            marker_timeout: Duration::from_millis(300),
            ..Default::default()
        });
        m.put(oid(1), b"x").unwrap();
        let held = c.hold_until_dropped(Op::Identity);
        let busy = Mutex::new(());
        std::thread::scope(|s| {
            // 拿着它的时候一直有别的读写；测试中途失败也会放开。
            let working = busy.lock().unwrap();
            s.spawn(|| {
                while matches!(busy.try_lock(), Err(std::sync::TryLockError::WouldBlock)) {
                    let _ = m.get(oid(1));
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            // 定期核对一次次超时，又有几次读出错、要确认是不是离线了：都不判定离线。
            for _ in 0..5 {
                m.check();
                c.fail_next(Op::Get, StorageError::Transient("x".into()), 3);
            }
            wait_until("确认完了", || !m.0.confirming.load(Ordering::SeqCst));
            assert!(!m.health().offline());
            assert!(m.identity().is_err(), "没有读到标记，照实说");
            assert!(m.health().online());
            // 别的调用也不再成功：照常判定离线。
            drop(working);
            wait_until("判定离线", || {
                m.check();
                m.health().offline()
            });
            drop(held);
        });
    }

    #[test]
    fn running_out_of_open_files_never_counts_against_the_location() {
        let (m, c) = managed(ManagedOptions::default());
        let e = StorageError::ProcessLimit("打开的文件太多".into());
        c.fail_next(Op::Put, e.clone(), 10);
        for _ in 0..10 {
            assert_eq!(m.put(oid(1), b"x"), Err(e.clone()));
        }
        assert_eq!(m.health().last_error(), None);
        // 核对身份标记时也遇到它：说明不了什么，照常使用。
        c.fail_next(Op::Identity, e, 1);
        c.fail_next(Op::Get, StorageError::Transient("x".into()), 3);
        for _ in 0..3 {
            let _ = m.get(oid(1));
        }
        wait_until("确认完了", || {
            !m.0.confirming.load(Ordering::SeqCst) && m.health().online()
        });
        m.put(oid(1), b"x").unwrap();
    }

    #[test]
    fn a_location_lost_while_nobody_uses_it_is_noticed_by_the_periodic_check() {
        let (m, c) = managed(ManagedOptions::default());
        c.set_offline(true);
        wait_until("判定离线", || {
            m.check_in_background();
            m.health().offline()
        });
    }

    #[test]
    fn a_foreign_identity_marker_marks_it_offline_at_once() {
        for found in [None, Some(LocationId([9; 16]))] {
            let (m, c) = managed(ManagedOptions::default());
            assert_eq!(m.identity(), Ok(Some(ID)));
            c.swap_identity(found);
            assert_eq!(m.put(oid(1), b"x"), Err(StorageError::IdentityMismatch));
            assert!(!m.health().online());
            assert!(!m.health().last_error().unwrap().resolved);
            // 换回来了：不再放行，只记下又能访问了。
            c.swap_identity(Some(ID));
            assert_eq!(m.put(oid(1), b"x"), Err(StorageError::Unavailable));
            assert_eq!(c.object_count(), 0);
            m.check();
            assert!(m.health().reachable());
        }
    }

    #[test]
    fn a_write_error_is_only_resolved_by_a_later_successful_write() {
        let (m, c) = managed(ManagedOptions::default());
        m.put(oid(1), b"x").unwrap();
        c.set_read_only(true);
        assert_eq!(m.put(oid(2), b"y"), Err(StorageError::ReadOnly));
        assert!(!m.health().last_error().unwrap().resolved);
        // 读得到不说明写得进去。
        assert_eq!(m.get(oid(1)).unwrap(), b"x");
        assert!(!m.health().last_error().unwrap().resolved);
        c.set_read_only(false);
        m.put(oid(2), b"y").unwrap();
        assert!(m.health().last_error().unwrap().resolved);
    }

    #[test]
    fn business_results_do_not_count_as_failures() {
        let (m, _c) = managed(ManagedOptions::default());
        for _ in 0..10 {
            assert_eq!(m.get(oid(9)), Err(StorageError::NotFound));
        }
        m.put(oid(1), b"x").unwrap();
        assert_eq!(m.put(oid(1), b"y"), Err(StorageError::AlreadyExists));
        assert!(m.health().online());
    }

    #[test]
    fn a_success_resets_the_failure_count() {
        let (m, c) = managed(ManagedOptions::default());
        c.fail_next(Op::Put, StorageError::Transient("x".into()), 2);
        assert!(m.put(oid(1), b"x").is_err());
        assert!(m.put(oid(1), b"x").is_err());
        m.put(oid(1), b"x").unwrap();
        c.fail_next(Op::Put, StorageError::Transient("x".into()), 2);
        assert!(m.put(oid(2), b"x").is_err());
        assert!(m.put(oid(2), b"x").is_err());
        assert!(m.health().online(), "失败被成功打断，没有连续达到阈值");
    }

    #[test]
    fn probing_reports_an_offline_location_reachable_but_leaves_it_offline() {
        let (m, c) = managed(ManagedOptions::default());
        m.check();
        assert!(m.health().online());
        assert!(!m.health().reachable(), "在线时不说又能访问了");
        c.set_offline(true);
        for _ in 0..3 {
            let _ = m.put(oid(1), b"x");
        }
        wait_offline(&m);
        m.check();
        assert!(!m.health().reachable());
        c.set_offline(false);
        m.check();
        assert!(m.health().reachable());
        assert!(!m.health().online(), "探测成功也不回到在线");
        assert_eq!(m.get(oid(1)), Err(StorageError::Unavailable));
        // 又访问不到了：不再说能访问。
        c.set_offline(true);
        m.check();
        assert!(!m.health().reachable());
    }

    #[test]
    fn only_markers_read_from_the_device_in_a_row_are_counted() {
        let (store, c) = MemoryStore::standalone(None);
        store.init(ID).unwrap();
        let m = ManagedStore::unattached(ID, Arc::new(store), ManagedOptions::default());
        assert!(!m.health().online() && !m.health().reachable());
        assert_eq!(m.put(oid(1), b"x"), Err(StorageError::Unavailable));
        // 平常的探测可能读的是缓存：记下又能访问了，但不计数。
        m.check();
        assert_eq!(
            (m.health().reachable(), m.health().own_in_a_row()),
            (true, 0)
        );
        m.probe_device(true);
        m.check();
        m.check();
        assert_eq!(m.health().own_in_a_row(), 2);
        // 盘没了，标记还在缓存里：从设备上读看得出来，从头数。
        c.set_marker_cached(true);
        c.set_offline(true);
        m.check();
        assert_eq!(
            (m.health().reachable(), m.health().own_in_a_row()),
            (false, 0)
        );
        c.set_offline(false);
        m.check();
        assert_eq!(m.health().own_in_a_row(), 1);
        c.swap_identity(Some(LocationId([9; 16])));
        m.check();
        assert_eq!(
            (m.health().reachable(), m.health().own_in_a_row()),
            (false, 0)
        );
        assert!(!m.health().online());
    }

    #[test]
    fn probing_does_not_call_another_location_reachable() {
        let (store, c) = MemoryStore::standalone(None);
        store.init(LocationId([9; 16])).unwrap();
        let m = ManagedStore::new(ID, Arc::new(store), ManagedOptions::default());
        c.set_offline(true);
        for _ in 0..3 {
            let _ = m.get(oid(1));
        }
        wait_offline(&m);
        c.set_offline(false);
        m.check();
        assert!(!m.health().online());
        assert!(!m.health().reachable(), "身份标记不是它的");
    }

    #[test]
    fn the_free_space_on_record_follows_writes_until_the_next_query() {
        let (m, c) = managed(ManagedOptions::default());
        assert_eq!(m.health().space(), (None, None));
        m.stat().unwrap();
        assert_eq!(m.health().space(), (Some(1000), Some(1000)));
        m.put(oid(1), &[0; 300]).unwrap();
        assert_eq!(m.health().space().1, Some(700));
        // 写不进去：记成没有可用空间。
        c.fail_next(Op::Put, StorageError::NoSpace, 1);
        assert_eq!(m.put(oid(2), b"x"), Err(StorageError::NoSpace));
        assert_eq!(m.health().space().1, Some(0));
        // 下次查询按实际的数更新（删掉之后空间回来了）。
        m.delete(oid(1)).unwrap();
        let m = Arc::new(m);
        m.check_in_background();
        let deadline = Instant::now() + Duration::from_secs(5);
        while m.health().space().1 != Some(1000) {
            assert!(Instant::now() < deadline, "后台的查询没有更新空间");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn writes_in_flight_count_against_the_free_space_on_record() {
        let (m, c) = managed(ManagedOptions::default());
        m.stat().unwrap();
        let m = Arc::new(m);
        // 三个写同时进行、都还没写完：记下的可用空间已经扣掉三份，后来的写入看得到它们。
        c.hold(Op::Put);
        let handles: Vec<_> = (0..3u8)
            .map(|i| {
                let m = m.clone();
                std::thread::spawn(move || m.put(oid(i + 1), &[0; 100]))
            })
            .collect();
        c.wait_held(3);
        assert_eq!(m.health().space().1, Some(700));
        // 这时查一次空间：盘上还没有它们，查到的数不能把正在写的冲掉。
        m.stat().unwrap();
        assert_eq!(m.health().space().1, Some(700));
        // 一个失败了：扣掉的加回来；写成的照旧扣着。
        c.fail_next(Op::Put, StorageError::Transient("x".into()), 1);
        c.release(Op::Put);
        let failed = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(Result::is_err)
            .count();
        assert_eq!(failed, 1);
        assert_eq!(m.health().space().1, Some(800));
        m.stat().unwrap();
        assert_eq!(m.health().space().1, Some(800));
    }

    #[test]
    fn calls_queued_for_a_slot_do_not_enter_the_driver_after_it_went_offline() {
        let (m, c) = managed(ManagedOptions {
            max_concurrent: 2,
            ..Default::default()
        });
        let m = Arc::new(m);
        c.hold(Op::Put);
        let handles: Vec<_> = (0..6u8)
            .map(|i| {
                let m = m.clone();
                std::thread::spawn(move || m.put(oid(i + 1), b"x"))
            })
            .collect();
        c.wait_held(2);
        // 两个在驱动里，其余排着队，这时它离线了：排队的马上失败，不等驱动里的返回。
        c.swap_identity(None);
        assert_eq!(m.identity(), Err(StorageError::IdentityMismatch));
        c.swap_identity(Some(ID));
        let deadline = Instant::now() + Duration::from_secs(5);
        while handles.iter().filter(|h| h.is_finished()).count() < 4 {
            assert!(Instant::now() < deadline, "排队的调用没有马上失败");
            std::thread::sleep(Duration::from_millis(5));
        }
        c.release(Op::Put);
        let ok = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(Result::is_ok)
            .count();
        assert_eq!((ok, c.object_count()), (2, 2), "只有已经进入驱动的写成了");
    }

    #[test]
    fn concurrency_is_limited_per_location() {
        let (m, c) = managed(ManagedOptions {
            max_concurrent: 2,
            ..Default::default()
        });
        c.set_delay(Duration::from_millis(50));
        let m = Arc::new(m);
        let start = Instant::now();
        let handles: Vec<_> = (0..6u8)
            .map(|i| {
                let m = m.clone();
                std::thread::spawn(move || m.put(oid(i + 1), b"x").unwrap())
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        // 6 个调用、同时最多 2 个、每个 50ms：至少 3 轮。
        assert!(
            start.elapsed() >= Duration::from_millis(140),
            "{:?}",
            start.elapsed()
        );
    }
}
