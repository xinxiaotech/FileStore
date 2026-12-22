//! 存储管理：包在驱动实例外面，加上并发限制、健康状态和快速失败。
//!
//! 驱动的调用是阻塞的、没法中途取消，所以不做抢占式超时：调用多久都等它返回，
//! 但连续失败达到阈值后这个存储位置记为离线，之后的调用立刻失败，不再拖住调用者；
//! 离线期间每隔一段时间放行一次试探，成功就恢复在线。后台的探测也走同一个入口。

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
    /// 离线之后，多久放行一次试探。
    pub retry_after: Duration,
}

impl Default for ManagedOptions {
    fn default() -> Self {
        // 初值，未实测。
        Self {
            max_concurrent: 8,
            fail_threshold: 3,
            retry_after: Duration::from_secs(5),
        }
    }
}

#[derive(Default)]
struct HealthState {
    failure_count: u32,
    offline_since: Option<Instant>,
    last_attempt: Option<Instant>,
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
    inner: Arc<dyn ObjectStore>,
    health: Arc<Health>,
    opts: ManagedOptions,
    in_flight: Mutex<usize>,
    freed: Condvar,
    /// 后台正在查空间（[`ManagedStore::refresh_space`]），不再另起一次。
    refreshing: AtomicBool,
}

impl ManagedStore {
    pub fn new(inner: Arc<dyn ObjectStore>, opts: ManagedOptions) -> Self {
        Self {
            inner,
            health: Arc::new(Health::default()),
            opts,
            in_flight: Mutex::new(0),
            freed: Condvar::new(),
            refreshing: AtomicBool::new(false),
        }
    }

    pub fn health(&self) -> Arc<Health> {
        self.health.clone()
    }

    /// 后台探测：离线与否都真的调用一次 `stat`，更新状态和空间。
    pub fn probe(&self) {
        let since = self.written();
        let r = self.call(true, false, |s| s.stat());
        self.remember_space(&r, since);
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

    /// `write`：这次操作是不是往里写数据（成功了能说明“写得进去”）。
    fn call<T>(
        &self,
        force: bool,
        write: bool,
        op: impl FnOnce(&dyn ObjectStore) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        {
            let mut h = self.health.state.lock().unwrap();
            if h.offline_since.is_some() && !force {
                // 离线：只放行间隔够久的试探，其余立刻失败。
                if h.last_attempt
                    .is_some_and(|t| t.elapsed() < self.opts.retry_after)
                {
                    return Err(StorageError::Unavailable);
                }
            }
            h.last_attempt = Some(Instant::now());
        }
        {
            let mut n = self.in_flight.lock().unwrap();
            while *n >= self.opts.max_concurrent.max(1) {
                n = self.freed.wait(n).unwrap();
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

    fn record<T>(&self, result: &Result<T, StorageError>, write: bool) {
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
            Ok(_) => {
                h.failure_count = 0;
                h.offline_since = None;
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
        let r = self.call(false, true, |s| s.put(id, data));
        self.end_put(len, &r);
        super::meter::add(len);
        r
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        let r = self.call(false, false, |s| s.get(id));
        if let Ok(d) = &r {
            super::meter::add(d.len() as u64);
        }
        r
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.call(false, false, |s| s.delete(id))
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        let since = self.written();
        let r = self.call(false, false, |s| s.stat());
        self.remember_space(&r, since);
        r
    }

    fn limits(&self) -> Limits {
        self.inner.limits()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.inner.identity()
    }

    fn claim(&self, expected: LocationId) -> Result<(), StorageError> {
        self.inner.claim(expected)
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.inner.init(id)
    }

    fn close(&self) -> Result<(), StorageError> {
        self.inner.close()
    }

    fn put_snapshot(
        &self,
        name: &str,
        src: &mut dyn std::io::Read,
        len: u64,
    ) -> Result<(), StorageError> {
        self.begin_put(len);
        let r = self.call(false, true, |s| s.put_snapshot(name, src, len));
        self.end_put(len, &r);
        super::meter::add(len);
        r
    }

    fn get_snapshot(&self, name: &str, dst: &mut dyn std::io::Write) -> Result<u64, StorageError> {
        let r = self.call(false, false, |s| s.get_snapshot(name, dst));
        if let Ok(n) = &r {
            super::meter::add(*n);
        }
        r
    }

    fn list_snapshots(&self) -> Result<Vec<String>, StorageError> {
        self.call(false, false, |s| s.list_snapshots())
    }

    fn delete_snapshot(&self, name: &str) -> Result<(), StorageError> {
        self.call(false, false, |s| s.delete_snapshot(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::memory::{MemoryStore, Op};

    fn managed(opts: ManagedOptions) -> (ManagedStore, crate::storage::memory::Control) {
        let (store, control) = MemoryStore::standalone(Some(1000));
        (ManagedStore::new(Arc::new(store), opts), control)
    }

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 16])
    }

    #[test]
    fn repeated_failures_mark_it_offline_and_calls_then_fail_fast() {
        let (m, c) = managed(ManagedOptions {
            retry_after: Duration::from_millis(100),
            ..Default::default()
        });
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
        // 间隔过后放行一次试探；底层恢复则回到在线。
        c.set_delay(Duration::ZERO);
        c.set_offline(false);
        std::thread::sleep(Duration::from_millis(120));
        m.put(oid(1), b"x").unwrap();
        assert!(m.health().online());
        assert_eq!(m.get(oid(1)).unwrap(), b"x");
        // 错误还留着给人看，但标明之后已经成功了。
        let e = m.health().last_error().unwrap();
        assert!(e.resolved && e.at_ms > 0);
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
    fn probing_recovers_an_offline_location_and_reports_space() {
        let (m, c) = managed(ManagedOptions {
            retry_after: Duration::from_secs(3600),
            ..Default::default()
        });
        c.set_offline(true);
        for _ in 0..3 {
            let _ = m.put(oid(1), b"x");
        }
        assert!(!m.health().online());
        c.set_offline(false);
        m.probe();
        assert!(m.health().online());
        assert_eq!(m.health().space().0, Some(1000));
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
