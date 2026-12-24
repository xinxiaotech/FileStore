//! 数起来可能要几秒的数，在只读的连接上另开线程数，数好的留着再用一会儿。
//!
//! 网页每隔几秒就要一遍存储位置的份数、大小，副本很多时每次都现数，数完又该数了。所以数了多久，之后
//! 几倍的时间里就还用这一次的；数得快的每次都现数。同一种同时只数一次。请求只等一小会儿：还没数完
//! 就先给上一次的，带着那是什么时候的数，由界面说明。

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use filestore_core::data::{PendingDeletes, Survey, Unconfirmed, Waits};
use filestore_core::locations;
use filestore_core::placement::Locations;
use filestore_core::policy_preview;
use filestore_core::policy_store::{self, PolicyConfig};
use filestore_core::storage::LocationId;
use filestore_core::util::now_ms;

use crate::Services;

/// 数了多久，之后这么多倍的时间里还用它。
const REUSE: u32 = 5;
/// 数得比这快的不留着：下一次请求重新数（[`State::quick`]）。
const QUICK: Duration = Duration::from_millis(200);
/// 已经有上一次的时，请求最多等这么久。
const PATIENCE: Duration = Duration::from_secs(1);

/// 一次数出来的。
pub(crate) struct Counted<T> {
    pub value: T,
    /// 从什么时候开始数的（毫秒）：数的是那时的样子。
    pub at_ms: u64,
    key: String,
    began: Instant,
    ended: Instant,
}

impl<T> Counted<T> {
    fn is_of(&self, key: &str) -> bool {
        self.key == key
    }

    /// 从 `asked` 开始等的请求，要 `key` 这种情形的数，现在能不能用它。`fresh`：只要那之后开始数的。
    /// `quick`：数得比这快的，只给那之前就在等的。
    fn usable(&self, key: &str, asked: Instant, fresh: bool, quick: Duration) -> bool {
        let took = self.ended - self.began;
        let reusable = !fresh && took >= quick && self.ended.elapsed() < took * REUSE;
        self.is_of(key) && (self.began >= asked || reusable)
    }
}

struct State<T> {
    last: Option<Arc<Counted<T>>>,
    running: bool,
    /// 数失败了多少次。
    failed: u64,
    /// 数得比这快的不留着。
    quick: Duration,
}

/// 一种数。
pub(crate) struct Counts<T>(Arc<(Mutex<State<T>>, Condvar)>);

impl<T> Default for Counts<T> {
    fn default() -> Self {
        let state = State {
            last: None,
            running: false,
            failed: 0,
            quick: QUICK,
        };
        Self(Arc::new((Mutex::new(state), Condvar::new())))
    }
}

impl<T: Send + Sync + 'static> Counts<T> {
    /// 要 `key` 这种情形的数：`key` 是数出来的结果取决于的设置和状态，变了就马上重新数。
    ///
    /// 还没有数过时等到数完；有上一次的时最多等 `patience`（`None` 是一直等），到时候还没数完就给
    /// 上一次的，它的 `key` 可能不同。数不出来（正在停止、元数据库出错）时给上一次的，没有就是 `None`。
    pub fn get(
        &self,
        key: &str,
        patience: Option<Duration>,
        count: impl Fn() -> Option<T> + Clone + Send + 'static,
    ) -> Option<Arc<Counted<T>>> {
        self.wait(key, patience, false, count)
    }

    /// 做决定用的：一定等到数完一次从现在才开始数的，不拿上一次的充数。数不出来时是 `None`。
    pub fn fresh(
        &self,
        key: &str,
        count: impl Fn() -> Option<T> + Clone + Send + 'static,
    ) -> Option<Arc<Counted<T>>> {
        self.wait(key, None, true, count)
    }

    fn wait(
        &self,
        key: &str,
        patience: Option<Duration>,
        fresh: bool,
        count: impl Fn() -> Option<T> + Clone + Send + 'static,
    ) -> Option<Arc<Counted<T>>> {
        let (state, changed) = &*self.0;
        let asked = Instant::now();
        let mut st = lock(state);
        let failed = st.failed;
        loop {
            if let Some(last) = st
                .last
                .as_ref()
                .filter(|l| l.usable(key, asked, fresh, st.quick))
            {
                return Some(last.clone());
            }
            if st.failed != failed {
                return st.last.clone().filter(|_| !fresh);
            }
            if !st.running {
                st.running = true;
                self.start(key.to_string(), count.clone());
            }
            let left = patience.map(|p| p.saturating_sub(asked.elapsed()));
            st = match left.filter(|_| st.last.is_some()) {
                Some(Duration::ZERO) => return st.last.clone(),
                Some(left) => {
                    changed
                        .wait_timeout(st, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => changed.wait(st).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    fn start(&self, key: String, count: impl FnOnce() -> Option<T> + Send + 'static) {
        // 不管怎样结束（数不出来、中途崩溃、线程没开成）都要说一声，等着的请求才不会一直等。
        let done = Done(self.0.clone(), None);
        let _ = std::thread::Builder::new().spawn(move || {
            // 整个拿进来，数完才丢弃。
            let mut done = done;
            let (began, at_ms) = (Instant::now(), now_ms());
            done.1 = count().map(|value| Counted {
                value,
                at_ms,
                key,
                began,
                ended: Instant::now(),
            });
        });
    }
}

struct Done<T>(Arc<(Mutex<State<T>>, Condvar)>, Option<Counted<T>>);

impl<T> Drop for Done<T> {
    fn drop(&mut self) {
        let (state, changed) = &*self.0;
        let mut st = lock(state);
        st.running = false;
        match self.1.take() {
            Some(c) => st.last = Some(Arc::new(c)),
            None => st.failed += 1,
        }
        drop(st);
        changed.notify_all();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 每条绑定命中的文件数，和一条都没有命中的文件数。
type Hits = (Vec<usize>, usize);

/// 网页要的几种数。
#[derive(Default)]
pub struct PageCounts {
    survey: Counts<Survey>,
    waits: Counts<(Waits, Unconfirmed)>,
    hits: Counts<Hits>,
    pending: Counts<BTreeMap<LocationId, PendingDeletes>>,
}

/// 各存储位置和整个文件系统的份数和大小。存储位置的设置和状态、放置设置变了马上重新数（可能是命令行
/// 改的）；可用空间一直在变，不看。`fresh`：等到数完一次现在才开始数的。数不出来时是 `None`。
pub(crate) fn survey(svc: &Services, fresh: bool) -> Option<Arc<Counted<Survey>>> {
    let key = situation(svc)?;
    let layer = svc.layer.clone();
    let count = move || layer.survey().ok();
    if fresh {
        return svc.counts.survey.fresh(&key, count);
    }
    svc.counts.survey.get(&key, Some(PATIENCE), count)
}

/// 等待确认的副本，和别的副本读不出来、因而没有删的。和 [`survey`] 一样留着再用一会儿。
pub(crate) fn waits(svc: &Services, fresh: bool) -> Option<Arc<Counted<(Waits, Unconfirmed)>>> {
    let window = filestore_core::check_valid_for::get(&svc.meta).ok()?.value;
    let key = format!("{}\n{window}", situation(svc)?);
    let layer = svc.layer.clone();
    let count = move || Some((layer.waits().ok()?, layer.unconfirmed().ok()?));
    if fresh {
        return svc.counts.waits.fresh(&key, count);
    }
    svc.counts.waits.get(&key, Some(PATIENCE), count)
}

/// 各存储位置上等着删除的文件。
pub(crate) fn pending(
    svc: &Services,
) -> Option<Arc<Counted<BTreeMap<LocationId, PendingDeletes>>>> {
    let layer = svc.layer.clone();
    let count = move || layer.pending_deletes().ok();
    svc.counts.pending.get("", Some(PATIENCE), count)
}

/// 数出来的结果取决于的设置和存储位置的状态。
fn situation(svc: &Services) -> Option<String> {
    let mut key = svc.meta.with(|c| policy_store::version(c)).ok()?;
    key += &format!("{:?}", filestore_core::periodic::global(&svc.meta).ok()?);
    for r in locations::list(&svc.meta).ok()? {
        let (desired, every) = (r.desired, r.check_every);
        key += &format!(
            "\n{} {desired:?} {} {every:?} {:?}",
            r.id, r.drain_fallback, r.tags
        );
    }
    for l in svc.live.locations() {
        key += &format!("\n{} {:?} {}", l.id, l.observed, l.reserve_hit());
    }
    Some(key)
}

/// 每条绑定命中的文件数，和一条都没有命中的文件数。换了设置的一定等到数完：绑定不一样，上一次的
/// 对不上。
pub(crate) fn binding_hits(
    svc: &Services,
    version: &str,
    config: &PolicyConfig,
) -> Option<Arc<Counted<Hits>>> {
    let (meta, config) = (svc.meta.clone(), config.clone());
    let count = move || policy_preview::binding_hits(&meta, &config).ok();
    let hits = svc.counts.hits.get(version, None, count)?;
    hits.is_of(version).then_some(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::mpsc;

    /// 数一次就加一；`gate` 里有一个才数完一次。
    struct Slow {
        counts: Counts<usize>,
        calls: Arc<AtomicUsize>,
        gate: Arc<Mutex<mpsc::Receiver<bool>>>,
        open: mpsc::Sender<bool>,
    }

    impl Slow {
        fn new() -> Self {
            let (open, gate) = mpsc::channel();
            Self {
                counts: Counts::default(),
                calls: Arc::default(),
                gate: Arc::new(Mutex::new(gate)),
                open,
            }
        }

        fn get(&self, key: &str, patience: Option<Duration>) -> Option<usize> {
            let (calls, gate) = (self.calls.clone(), self.gate.clone());
            let count = move || {
                let n = calls.fetch_add(1, SeqCst) + 1;
                gate.lock().unwrap().recv().unwrap().then_some(n)
            };
            self.counts.get(key, patience, count).map(|c| c.value)
        }

        fn fresh(&self, key: &str) -> Option<usize> {
            let (calls, gate) = (self.calls.clone(), self.gate.clone());
            let count = move || {
                let n = calls.fetch_add(1, SeqCst) + 1;
                gate.lock().unwrap().recv().unwrap().then_some(n)
            };
            self.counts.fresh(key, count).map(|c| c.value)
        }

        /// 把上一次改成数了 `took`、`ago` 之前数完的。
        fn pretend(&self, took: Duration, ago: Duration) {
            let mut st = self.counts.0.0.lock().unwrap();
            let last = st.last.as_mut().unwrap();
            let (value, key) = (last.value, last.key.clone());
            let ended = Instant::now().checked_sub(ago).unwrap();
            *last = Arc::new(Counted {
                value,
                at_ms: 0,
                key,
                began: ended.checked_sub(took).unwrap(),
                ended,
            });
        }
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn quick_counts_are_made_anew_and_slow_ones_are_used_again_for_a_while() {
        let s = Slow::new();
        for n in 1..=2 {
            s.open.send(true).unwrap();
            assert_eq!(s.get("a", None), Some(n));
        }
        // 数了 1 秒的，之后 5 秒里不重新数；情形变了就重新数。
        s.pretend(SECOND, 4 * SECOND);
        assert_eq!(s.get("a", None), Some(2));
        s.open.send(true).unwrap();
        assert_eq!(s.get("b", None), Some(3));
        s.pretend(SECOND, 6 * SECOND);
        s.open.send(true).unwrap();
        assert_eq!(s.get("b", None), Some(4));
    }

    #[test]
    fn a_request_gets_the_last_counts_while_new_ones_are_made_once() {
        let s = Slow::new();
        // 机器慢时下面的等待本身就会超过 `QUICK`：这里怎么慢都算数得快的。
        s.counts.0.0.lock().unwrap().quick = Duration::MAX;
        s.open.send(true).unwrap();
        assert_eq!(s.get("a", None), Some(1));
        // 正在数，还没有数完：给上一次的，不另外再数。
        for key in ["a", "b", "a"] {
            assert_eq!(s.get(key, Some(Duration::from_millis(20))), Some(1));
        }
        assert_eq!(s.calls.load(SeqCst), 2);
        // 在那之后才来的请求，不拿它来之前开始数的充数。
        s.open.send(true).unwrap();
        s.open.send(true).unwrap();
        assert_eq!(s.get("a", None), Some(3));
    }

    #[test]
    fn a_fresh_count_never_settles_for_an_earlier_one() {
        let s = Slow::new();
        s.open.send(true).unwrap();
        assert_eq!(s.get("a", None), Some(1));
        // 别的请求还会接着用上一次的，要现数的不用。
        s.pretend(SECOND, SECOND);
        assert_eq!(s.get("a", None), Some(1));
        s.open.send(true).unwrap();
        assert_eq!(s.fresh("a"), Some(2));
        // 来之前就开始数的也不算：等它数完，再数一次。
        assert_eq!(s.get("b", Some(Duration::from_millis(20))), Some(2));
        s.open.send(true).unwrap();
        s.open.send(true).unwrap();
        assert_eq!(s.fresh("b"), Some(4));
        // 数不出来就说数不出来，不给上一次的。
        s.open.send(false).unwrap();
        assert_eq!(s.fresh("b"), None);
        assert_eq!(s.get("b", Some(Duration::ZERO)), Some(4));
        s.open.send(true).unwrap();
    }

    #[test]
    fn a_failed_count_does_not_leave_anyone_waiting() {
        let s = Slow::new();
        s.open.send(false).unwrap();
        assert_eq!(s.get("a", None), None);
        s.open.send(true).unwrap();
        assert_eq!(s.get("a", None), Some(2));
        s.open.send(false).unwrap();
        assert_eq!(s.get("a", None), Some(2));
        // 数的时候崩溃了也一样。
        let broken = s.counts.get("a", None, || panic!("数不下去"));
        assert_eq!(broken.map(|c| c.value), Some(2));
    }
}
