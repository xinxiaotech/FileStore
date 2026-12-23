//! 内存缓存：最近读过的 object 的内容，交给读者的样子，留在内存里。
//!
//! 一次读的范围多半比 object 小得多（内核一次只要 128 KiB），不留的话每次都要把整个 object 重新取回、
//! 核对。object 写好之后不会变，所以不用管内容过时；总大小有上限，一段时间没有人读的去掉。同一个
//! object 同时只取一次，别的读者等它。
//!
//! 满了先去掉没有人接着读的：只读过一次的，和已经读到末尾的。正在一段段往下读的不去掉，这时新取的
//! 不留：同时顺着读的文件比留得下的多时，如果总是去掉最久没读的，每一个都会在再次读到之前被挤掉，
//! 等于谁也没有留。留着的读完一个 object 就让出地方，所以大家轮着用。
//!
//! 只给读 blob 用。检查、修复、复制、整理都直接读副本：从内存里读到的说明不了盘上那份的好坏。

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::{DataError, DataLayer, SliceRow};
use crate::clock::Timestamp;
use crate::storage::ObjectId;

/// 一个 object 的全部内容。去掉之后，正在用的读者手里的照样有效。
pub(super) type Content = Arc<Vec<u8>>;

/// 一个 object 至少算占多少：很小的 object 很多时，记录本身也占内存。
const MIN_COST: u64 = 1024;
/// 这么久没有人读的去掉：文件可能已经删了，闲着的时候也不占内存。
const IDLE: Duration = Duration::from_secs(60);
/// 正在一段段往下读的，别的读了这么多次还没有再轮到它，就不算在读了。
const ACTIVE_READS: u64 = 64;
/// 等别人取的时候，多久看一次它是不是卡住了。
const RECHECK: Duration = Duration::from_millis(100);

struct Entry {
    data: Content,
    /// 正在被一段段往下读：读过不止一次，最近一次没有读到末尾。
    active: bool,
    /// 在 `State::order` 里的键的后一半。
    turn: u64,
}

/// 一次进行中的取回，结果给等着的读者。
#[derive(Default)]
struct Fetch {
    result: Mutex<Option<Result<Content, DataError>>>,
    done: Condvar,
}

#[derive(Default)]
struct State {
    kept: HashMap<ObjectId, Entry>,
    /// 键是（是不是正在往下读，第几次读），所以排在最前的最先去掉；值带着最后读的时间。
    order: BTreeMap<(bool, u64), (ObjectId, Timestamp)>,
    next_turn: u64,
    bytes: u64,
    fetching: HashMap<ObjectId, Arc<Fetch>>,
}

fn cost(data: &Content) -> u64 {
    (data.len() as u64).max(MIN_COST)
}

impl State {
    fn read(&mut self, id: ObjectId, end: u64, now: Timestamp) -> Option<Content> {
        self.next_turn += 1;
        let e = self.kept.get_mut(&id)?;
        self.order.remove(&(e.active, e.turn));
        e.active = end < e.data.len() as u64;
        e.turn = self.next_turn;
        self.order.insert((e.active, e.turn), (id, now));
        Some(e.data.clone())
    }

    fn remove(&mut self, id: ObjectId) {
        if let Some(e) = self.kept.remove(&id) {
            self.order.remove(&(e.active, e.turn));
            self.bytes -= cost(&e.data);
        }
    }

    /// 留下刚取回的；腾不出地方就不留。
    fn put(&mut self, id: ObjectId, data: &Content, now: Timestamp, limit: u64) {
        let size = cost(data);
        if size > limit || self.kept.contains_key(&id) {
            return;
        }
        self.next_turn += 1;
        while self.bytes + size > limit {
            match self.order.first_key_value() {
                Some((&(active, turn), &(first, _)))
                    if !active || self.next_turn - turn > ACTIVE_READS =>
                {
                    self.remove(first);
                }
                _ => return,
            }
        }
        let (active, turn) = (false, self.next_turn);
        self.order.insert((active, turn), (id, now));
        let data = data.clone();
        self.kept.insert(id, Entry { data, active, turn });
        self.bytes += size;
    }
}

pub(super) struct MemoryCache {
    state: Mutex<State>,
    limit: u64,
}

/// 取完（不论成败，包括中途崩溃）把结果交给等着的读者。
struct Finish<'a> {
    cache: &'a MemoryCache,
    id: ObjectId,
    fetch: Arc<Fetch>,
    result: Option<Result<Content, DataError>>,
}

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        let result = self
            .result
            .take()
            .unwrap_or(Err(DataError::ObjectUnavailable(self.id)));
        self.cache.state.lock().unwrap().fetching.remove(&self.id);
        *self.fetch.result.lock().unwrap() = Some(result);
        self.fetch.done.notify_all();
    }
}

impl MemoryCache {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            state: Mutex::default(),
            limit,
        }
    }

    /// 取一个 object 的内容：内存里有就用，有人正在取就等它，都没有才用 `fetch` 取。失败的不留，
    /// 正在等的得到同一个错误。返回的第二项：不是自己取的。
    ///
    /// `end` 是这次读到 object 里的哪里为止。`stuck` 说正在取的那个会不会卡在没有回应的存储位置里：
    /// 会的不等它，自己取。
    fn get(
        &self,
        id: ObjectId,
        end: u64,
        now: &dyn Fn() -> Timestamp,
        stuck: &dyn Fn() -> bool,
        fetch: impl FnOnce() -> Result<Vec<u8>, DataError>,
    ) -> Result<(Content, bool), DataError> {
        let fetch = || {
            fetch().map(|mut d| {
                d.shrink_to_fit();
                Arc::new(d)
            })
        };
        let (current, mine) = {
            let mut st = self.state.lock().unwrap();
            if let Some(data) = st.read(id, end, now()) {
                return Ok((data, true));
            }
            match st.fetching.get(&id) {
                Some(f) => (f.clone(), false),
                None => {
                    let f = Arc::<Fetch>::default();
                    st.fetching.insert(id, f.clone());
                    (f, true)
                }
            }
        };
        if !mine {
            while !stuck() {
                let result = current.result.lock().unwrap();
                let (result, _) = current
                    .done
                    .wait_timeout_while(result, RECHECK, |r| r.is_none())
                    .unwrap();
                if let Some(r) = &*result {
                    let data = r.clone()?;
                    drop(result);
                    self.state.lock().unwrap().read(id, end, now());
                    return Ok((data, true));
                }
            }
        }
        let mut finish = mine.then(|| Finish {
            cache: self,
            id,
            fetch: current,
            result: None,
        });
        let result = fetch();
        if let Ok(data) = &result {
            // 先留下再放开等着的：之后来的读者要么还等着，要么已经看得到。
            let mut st = self.state.lock().unwrap();
            st.put(id, data, now(), self.limit);
        }
        if let Some(f) = &mut finish {
            f.result = Some(result.clone());
        }
        result.map(|d| (d, false))
    }

    pub(super) fn forget(&self, id: ObjectId) {
        self.state.lock().unwrap().remove(id);
    }

    /// 返回有没有去掉的。
    fn release_idle(&self, now: Timestamp) -> bool {
        let mut st = self.state.lock().unwrap();
        let idle: Vec<ObjectId> = st
            .order
            .values()
            .filter(|(_, at)| now.since(*at) >= IDLE)
            .map(|(id, _)| *id)
            .collect();
        for id in &idle {
            st.remove(*id);
        }
        !idle.is_empty()
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> u64 {
        self.state.lock().unwrap().bytes
    }
}

impl DataLayer {
    /// 读者要的一个 object 的内容，经过内存缓存；`end` 是这次读到 object 里的哪里为止。返回的第二项：
    /// 内容本来就在内存里，或者是别的读者取的。
    pub(super) fn object_content(
        &self,
        s: &SliceRow,
        end: u64,
    ) -> Result<(Content, bool), DataError> {
        let (data, remembered) = self.memory.get(
            s.object_id,
            end,
            &|| self.clock.now(),
            &|| s.locations.iter().any(|r| self.view.lost(r.loc)),
            || self.fetch_object(s),
        )?;
        // 有人读的缓存副本照样续期，不因为内容正好在内存里就算没有人读。
        if remembered && let Some(r) = s.locations.iter().find(|r| r.cache) {
            let mut touches = self.touches.lock().unwrap();
            touches.insert((s.object_id, r.loc), self.clock.now());
        }
        Ok((data, remembered))
    }

    /// 换掉内存缓存的上限。
    #[cfg(test)]
    pub(crate) fn set_memory_cache(&mut self, limit: u64) {
        self.memory = MemoryCache::new(limit);
    }

    /// 放开内存缓存里一段时间没有人读的内容，由后台维护调用。
    pub fn release_idle_memory(&self) {
        if self.memory.release_idle(self.clock.now()) {
            return_to_system();
        }
    }
}

/// 放开的内存还给系统：glibc 会把用过几次的大块留着，不说的话进程占的内存一直降不下来。
fn return_to_system() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: 只整理分配器自己的空闲内存，任何时候、任何线程都可以调用。
        unsafe { malloc_trim(0) };
    }
}

/// 内存缓存默认的上限：内存（容器有限制时按限制）的十六分之一，不少于 16 MiB，不多于 128 MiB，
/// 也就是够 2 到 16 个文件同时顺着读（object 默认最大 8 MiB）。只在 Linux 上看内存大小，别的系统上的机器内存不会那么小。
pub(super) fn default_limit() -> u64 {
    limit_for(memory_size())
}

fn limit_for(memory: Option<u64>) -> u64 {
    const MIB: u64 = 1 << 20;
    memory.map_or(128 * MIB, |m| (m / 16).clamp(16 * MIB, 128 * MIB))
}

fn memory_size() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let read = |p: &str| std::fs::read_to_string(p).ok();
    let total = read("/proc/meminfo").and_then(|s| {
        let line = s.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kib * 1024)
    });
    // 没有限制时内容是 `max`，不是数字。
    let limit = read("/sys/fs/cgroup/memory.max").and_then(|s| s.trim().parse().ok());
    total.into_iter().chain(limit).min()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;

    use super::*;

    const KIB: u64 = 1024;

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 16])
    }

    /// 读 object `n`（每个 4 KiB）到 `end` 为止，返回是不是现取的。
    fn read(c: &MemoryCache, n: u8, end: u64) -> bool {
        let content = vec![n; 4 * KIB as usize];
        let (data, remembered) = c
            .get(oid(n), end, &|| Timestamp(0), &|| false, || {
                Ok(content.clone())
            })
            .unwrap();
        assert_eq!(*data, content);
        !remembered
    }

    #[test]
    fn keeps_what_was_read_within_the_limit() {
        let c = MemoryCache::new(12 * KIB);
        assert!(read(&c, 1, 100));
        assert!(!read(&c, 1, 200));
        for n in 2..50 {
            assert!(read(&c, n, 4 * KIB));
            assert!(c.bytes() <= 12 * KIB);
        }
        // 只读一次的不会挤掉正在往下读的。
        assert!(!read(&c, 1, 300));
        assert_eq!(c.bytes(), 12 * KIB);
        // 比上限还大的不留。
        let big = || Ok(vec![0; 13 * KIB as usize]);
        c.get(oid(99), 1, &|| Timestamp(0), &|| false, big).unwrap();
        assert!(!read(&c, 1, 400));
        // 很小的也不会无限多。
        for n in 100..200 {
            c.get(oid(n), 1, &|| Timestamp(0), &|| false, || Ok(vec![0]))
                .unwrap();
        }
        assert!(c.state.lock().unwrap().kept.len() <= 12);
    }

    /// 顺着读的比留得下的多：留着的几个不被挤掉，读完一个 object 就轮到别的。
    #[test]
    fn more_readers_than_room_do_not_evict_each_other() {
        let c = MemoryCache::new(8 * KIB);
        let fetched = |n: u8, end: u64| usize::from(read(&c, n, end));
        // 1 和 2 正在往下读，3 留不下。
        assert_eq!(fetched(1, 100) + fetched(2, 100), 2);
        assert_eq!(fetched(1, 200) + fetched(2, 200), 0);
        for i in 3..10 {
            assert_eq!(fetched(3, i * 100), 1);
            assert_eq!(fetched(1, i * 100) + fetched(2, i * 100), 0);
        }
        // 1 读到末尾，让出地方。
        assert_eq!(fetched(1, 4 * KIB), 0);
        assert_eq!(fetched(3, 1000) + fetched(3, 1100), 1);
        assert_eq!(fetched(2, 1100), 0);
        // 读到一半就不读了的，别的读过很多次之后也让出地方。
        for _ in 0..=ACTIVE_READS {
            read(&c, 3, 1200);
        }
        assert_eq!(fetched(4, 100) + fetched(4, 200), 1);
        assert_eq!(fetched(2, 1200), 1);
    }

    #[test]
    fn idle_content_is_released() {
        let c = MemoryCache::new(12 * KIB);
        let read_at = |n, t| {
            c.get(oid(n), 1, &|| Timestamp(t), &|| false, || Ok(vec![0; 4096]))
                .unwrap()
                .1
        };
        let minute = IDLE.as_millis() as u64;
        read_at(1, 0);
        read_at(2, 0);
        read_at(2, 1000);
        assert!(!c.release_idle(Timestamp(minute - 1)));
        assert!(c.release_idle(Timestamp(minute)));
        assert_eq!(c.bytes(), 4 * KIB);
        assert!(read_at(2, minute) && !read_at(1, minute));
        c.forget(oid(1));
        c.forget(oid(2));
        assert_eq!(c.bytes(), 0);
    }

    /// 一个在取、别的在等；`result` 是取的结果。返回各自得到的，和一共取了几次。
    fn together(result: Result<Vec<u8>, DataError>) -> (Vec<Result<Content, DataError>>, usize) {
        let c = MemoryCache::new(12 * KIB);
        let fetches = AtomicUsize::new(0);
        let waiting = AtomicUsize::new(0);
        let (go, wait) = channel::<()>();
        let (started, begun) = channel::<()>();
        let got = std::thread::scope(|s| {
            let (c, fetches, waiting) = (&c, &fetches, &waiting);
            let first = {
                let result = result.clone();
                s.spawn(move || {
                    c.get(oid(1), 1, &|| Timestamp(0), &|| false, || {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        started.send(()).unwrap();
                        wait.recv().unwrap();
                        result
                    })
                })
            };
            begun.recv().unwrap();
            let rest: Vec<_> = (0..5)
                .map(|_| {
                    let result = result.clone();
                    s.spawn(move || {
                        let seen = std::cell::Cell::new(false);
                        let stuck = || {
                            // 问到这里就是在等别人取的了。
                            if !seen.replace(true) {
                                waiting.fetch_add(1, Ordering::SeqCst);
                            }
                            false
                        };
                        c.get(oid(1), 1, &|| Timestamp(0), &stuck, || {
                            fetches.fetch_add(1, Ordering::SeqCst);
                            result
                        })
                    })
                })
                .collect();
            while waiting.load(Ordering::SeqCst) < 5 {
                std::thread::yield_now();
            }
            // 别的 object 不用等它。
            assert!(read(c, 2, 1));
            go.send(()).unwrap();
            std::iter::once(first)
                .chain(rest)
                .map(|t| t.join().unwrap().map(|(d, _)| d))
                .collect()
        });
        assert!(c.state.lock().unwrap().fetching.is_empty());
        let kept = c.state.lock().unwrap().kept.contains_key(&oid(1));
        assert_eq!(kept, result.is_ok());
        (got, fetches.into_inner())
    }

    #[test]
    fn concurrent_readers_share_one_fetch() {
        let (got, fetches) = together(Ok(vec![7; 100]));
        assert_eq!(fetches, 1);
        assert!(got.iter().all(|r| **r.as_ref().unwrap() == vec![7; 100]));
    }

    #[test]
    fn errors_reach_the_waiting_and_are_not_kept() {
        let error = DataError::ObjectUnavailable(oid(1));
        let (got, fetches) = together(Err(error.clone()));
        assert_eq!(fetches, 1);
        assert!(got.iter().all(|r| r.as_ref() == Err(&error)));

        let c = MemoryCache::new(12 * KIB);
        let failed = c.get(oid(1), 1, &|| Timestamp(0), &|| false, || Err(error));
        assert!(failed.is_err());
        assert!(read(&c, 1, 1));
    }

    /// 取的那个卡在没有回应的存储位置里：后来的不等它，取到的留给之后的。
    #[test]
    fn readers_do_not_wait_for_a_stuck_fetch() {
        let c = MemoryCache::new(12 * KIB);
        let (go, wait) = channel::<()>();
        let (started, begun) = channel::<()>();
        std::thread::scope(|s| {
            let c = &c;
            let stuck = s.spawn(move || {
                c.get(oid(1), 1, &|| Timestamp(0), &|| false, || {
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                    Err(DataError::ObjectUnavailable(oid(1)))
                })
            });
            begun.recv().unwrap();
            // 等了一会儿才判定卡住的，这时也不再等。
            let asked = AtomicUsize::new(0);
            let lost = || asked.fetch_add(1, Ordering::SeqCst) >= 1;
            let own = || Ok(vec![1; 4 * KIB as usize]);
            let (_, remembered) = c.get(oid(1), 1, &|| Timestamp(0), &lost, own).unwrap();
            assert!(!remembered);
            assert!(!read(c, 1, 2));
            go.send(()).unwrap();
            assert!(stuck.join().unwrap().is_err());
        });
        assert!(!read(&c, 1, 3));
    }

    #[test]
    fn memory_stays_bounded_with_many_readers() {
        let c = MemoryCache::new(20 * KIB);
        std::thread::scope(|s| {
            for t in 0..8u64 {
                let c = &c;
                s.spawn(move || {
                    let mut x = t + 1;
                    for _ in 0..2000 {
                        x = x
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        let (n, end) = ((x >> 33) as u8 % 16, (x >> 40) % (4 * KIB) + 1);
                        read(c, n, end);
                        assert!(c.bytes() <= 20 * KIB);
                    }
                });
            }
        });
        let st = c.state.lock().unwrap();
        assert_eq!(st.kept.len(), st.order.len());
        assert_eq!(
            st.bytes,
            st.kept.values().map(|e| cost(&e.data)).sum::<u64>()
        );
    }

    #[test]
    fn limit_follows_the_memory() {
        let gib = 1u64 << 30;
        assert_eq!(limit_for(None), 128 << 20);
        assert_eq!(limit_for(Some(128 << 20)), 16 << 20);
        assert_eq!(limit_for(Some(gib)), 64 << 20);
        assert_eq!(limit_for(Some(16 * gib)), 128 << 20);
    }
}
