//! 存储管理：包在驱动实例外面，加上并发限制、健康状态和快速失败。
//!
//! 驱动的调用是阻塞的、没法中途取消，所以不做抢占式超时：调用多久都等它返回，
//! 但连续失败达到阈值后这个存储位置记为离线，之后的调用立刻失败，不再拖住调用者。
//! 读到的身份标记不是这个存储位置的（盘被拔掉或换掉、目录还在）时不用等连续失败，马上离线：
//! 那里的东西不能当成它的。
//! 离线是这个实例的终点：它不会自己回到在线。后台的探测只核对身份标记，记下它又能访问了；
//! 用户上线时由存储位置管理关掉这个实例，重新接入一个新的（见 `locations`）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{Capabilities, Limits, LocationId, ObjectId, ObjectStore, Stat, StorageError};

#[derive(Clone, Debug)]
pub struct ManagedOptions {
    /// 同时进行的调用数上限（每个存储位置各自一份）。
    pub max_concurrent: usize,
    /// 连续失败多少次记为离线。
    pub fail_threshold: u32,
}

impl Default for ManagedOptions {
    fn default() -> Self {
        // 初值，未实测。
        Self {
            max_concurrent: 8,
            fail_threshold: 3,
        }
    }
}

#[derive(Default)]
struct HealthState {
    failure_count: u32,
    offline_since: Option<Instant>,
    /// 离线之后，最近一次探测读到了这个存储位置自己的身份标记：它又能访问了，等用户上线。
    reachable: bool,
    last_error: Option<LastError>,
    total: Option<u64>,
    free: Option<u64>,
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
    pub fn online(&self) -> bool {
        self.state.lock().unwrap().offline_since.is_none()
    }

    /// 离线了多久；在线返回 `None`。
    pub fn offline_for(&self) -> Option<Duration> {
        self.state
            .lock()
            .unwrap()
            .offline_since
            .map(|t| t.elapsed())
    }

    /// 离线之后又能访问了（最近一次探测读到了它自己的身份标记），等用户上线。在线时是假。
    pub fn reachable(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.offline_since.is_some() && s.reachable
    }

    pub fn last_error(&self) -> Option<LastError> {
        self.state.lock().unwrap().last_error.clone()
    }

    /// 最近一次查到的（总空间，可用空间）。
    pub fn space(&self) -> (Option<u64>, Option<u64>) {
        let s = self.state.lock().unwrap();
        (s.total, s.free)
    }
}

pub struct ManagedStore {
    /// 记录里的存储位置 id：探测时和读到的身份标记核对。
    id: LocationId,
    inner: Arc<dyn ObjectStore>,
    health: Arc<Health>,
    opts: ManagedOptions,
    in_flight: Mutex<usize>,
    freed: Condvar,
    /// 后台正在查空间（[`ManagedStore::refresh_space`]），不再另起一次。
    refreshing: AtomicBool,
}

impl ManagedStore {
    pub fn new(id: LocationId, inner: Arc<dyn ObjectStore>, opts: ManagedOptions) -> Self {
        Self {
            id,
            inner,
            health: Arc::new(Health::default()),
            opts,
            in_flight: Mutex::new(0),
            freed: Condvar::new(),
            refreshing: AtomicBool::new(false),
        }
    }

    /// 同一个驱动实例上的新的管理句柄，状态从头开始：测试里代替“关掉再重新接入”。
    #[cfg(test)]
    pub(crate) fn reopened(&self) -> Self {
        Self::new(self.id, self.inner.clone(), self.opts.clone())
    }

    pub fn health(&self) -> Arc<Health> {
        self.health.clone()
    }

    /// 后台探测。在线时查一次空间（和别的调用一样计入健康状况）。离线时只读身份标记：
    /// 读到的是这个存储位置自己的，就记下它又能访问了；不会因此回到在线，那要用户上线。
    pub fn probe(&self) {
        if self.health.online() {
            let _ = self.stat();
            return;
        }
        let ok = matches!(self.inner.identity(), Ok(Some(id)) if id == self.id);
        let mut h = self.health.state.lock().unwrap();
        if h.offline_since.is_some() {
            h.reachable = ok;
        }
    }

    /// 在后台重新查一次空间，不等它查完：驱动卡住时不拖住调用者。上一次还没查完就不再查。
    /// 离线的存储位置这次调用会立刻失败（见 `call`），空间不变。
    pub fn refresh_space(self: &Arc<Self>) {
        if self.refreshing.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        std::thread::spawn(move || {
            let _ = me.stat();
            me.refreshing.store(false, Ordering::SeqCst);
        });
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

    fn written(&self) -> u64 {
        self.health.state.lock().unwrap().written
    }

    /// `write`：这次操作是不是往里写数据（成功了能说明“写得进去”）。离线之后一律立刻失败，
    /// 不进入驱动。
    fn call<T>(
        &self,
        write: bool,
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
        self.record(&result, write);
        result
    }

    /// 记下查到的空间。`since` 是开始查时的 `written`：正在写的和查的期间写成的，查到的数里
    /// 可能还没有，照样扣掉（查的期间写成、其实已经算进去的会多扣一次，下次查询时更正）。
    fn remember_space(&self, r: &Result<Stat, StorageError>, since: u64) {
        if let Ok(st) = r {
            let mut h = self.health.state.lock().unwrap();
            let pending = h.writing.saturating_add(h.written.wrapping_sub(since));
            h.total = st.total;
            h.free = st.free.map(|f| f.saturating_sub(pending));
        }
    }

    /// 按调用结果更新健康状况；因此离线的，叫醒排队等名额的调用，让它们马上失败。
    fn record<T>(&self, result: &Result<T, StorageError>, write: bool) {
        let was_online = self.health.online();
        self.record_health(result, write);
        if was_online && !self.health.online() {
            // 等着的人在这把锁里看完健康状况才睡下：经过它再叫，不会漏掉谁。
            drop(self.in_flight.lock().unwrap());
            self.freed.notify_all();
        }
    }

    fn record_health<T>(&self, result: &Result<T, StorageError>, write: bool) {
        let mut h = self.health.state.lock().unwrap();
        let failed = |e: &StorageError, write_only: bool| LastError {
            message: e.to_string(),
            at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            resolved: false,
            write_only,
        };
        match result {
            // 离线之前已经进入驱动的调用成功了，也不让它回到在线。
            Ok(_) => {
                h.failure_count = 0;
                if let Some(e) = &mut h.last_error
                    && (write || !e.write_only)
                {
                    e.resolved = true;
                }
            }
            // 访问不到或临时错误才算健康问题；找不到、已存在这类是正常的业务结果。
            Err(
                e @ (StorageError::Unavailable
                | StorageError::Transient(_)
                | StorageError::NeedsAttention(_)),
            ) => {
                h.failure_count += 1;
                h.last_error = Some(failed(e, false));
                if h.failure_count >= self.opts.fail_threshold && h.offline_since.is_none() {
                    h.offline_since = Some(Instant::now());
                    h.reachable = false;
                }
            }
            // 目录里现在是别的盘，或者没有挂载：一次就够判定，不是会过去的错误。
            Err(e @ StorageError::IdentityMismatch) => {
                h.last_error = Some(failed(e, false));
                if h.offline_since.is_none() {
                    h.offline_since = Some(Instant::now());
                    h.reachable = false;
                }
            }
            Err(e @ (StorageError::NoSpace | StorageError::ReadOnly)) => {
                h.last_error = Some(failed(e, true));
            }
            Err(_) => {}
        }
    }
}

impl ObjectStore for ManagedStore {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        let len = data.len() as u64;
        self.begin_put(len);
        let r = self.call(true, |s| s.put(id, data));
        self.end_put(len, &r);
        super::meter::add(len);
        r
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        let r = self.call(false, |s| s.get(id));
        if let Ok(d) = &r {
            super::meter::add(d.len() as u64);
        }
        r
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.call(false, |s| s.delete(id))
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        let since = self.written();
        let r = self.call(false, |s| s.stat());
        self.remember_space(&r, since);
        r
    }

    fn limits(&self) -> Limits {
        self.inner.limits()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    /// 重新读身份标记并和记录的 id 核对：不是它自己的（包括没有标记）就马上离线，返回
    /// “身份不符”；已经离线的立刻失败。不占并发名额：别的调用占满时也要能核对。
    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        if !self.health.online() {
            return Err(StorageError::Unavailable);
        }
        let r = match self.inner.identity() {
            Ok(Some(id)) if id == self.id => Ok(Some(id)),
            Ok(_) => Err(StorageError::IdentityMismatch),
            Err(e) => Err(e),
        };
        self.record(&r, false);
        r
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.inner.init(id)
    }

    fn close(&self) -> Result<(), StorageError> {
        self.inner.close()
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
        assert!(!m.health().online());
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
            m.probe();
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
        m.probe();
        assert_eq!(m.health().space().0, Some(1000));
        assert!(!m.health().reachable(), "在线时不说又能访问了");
        c.set_offline(true);
        for _ in 0..3 {
            let _ = m.put(oid(1), b"x");
        }
        assert!(!m.health().online());
        m.probe();
        assert!(!m.health().reachable());
        c.set_offline(false);
        m.probe();
        assert!(m.health().reachable());
        assert!(!m.health().online(), "探测成功也不回到在线");
        assert_eq!(m.get(oid(1)), Err(StorageError::Unavailable));
        // 又访问不到了：不再说能访问。
        c.set_offline(true);
        m.probe();
        assert!(!m.health().reachable());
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
        c.set_offline(false);
        m.probe();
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
        m.refresh_space();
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
