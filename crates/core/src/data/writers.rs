//! 写副本的线程，重复使用。
//!
//! 往一个没有回应的存储位置的写可能永远不返回，所以每一份都在自己的线程里写。为每一份新起一个线程
//! 要花零点几毫秒，小文件多的时候看得出来：写完的线程留一会儿，接着写下一份。
//!
//! 交来的写从不排在别人后面等：没有闲着的线程就再起一个，卡住的线程只占住它自己。同时写的份数由
//! 交来写的一方限制，这里不限。

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

type Job = Box<dyn FnOnce() + Send>;

/// 闲着的线程等多久没有事做就结束。
const IDLE: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct Writers(Arc<Shared>);

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// 交来了、还没有线程接手的：不会比闲着的线程多。
    queue: VecDeque<Job>,
    /// 闲着等事做的线程数，包括已经被叫醒、还没有接手的。
    idle: usize,
    /// 不再用了：闲着的线程马上结束。
    closed: bool,
}

impl Writers {
    /// 在一个线程里做 `job`，马上返回。起不了线程时 `job` 不做，直接丢掉。
    pub(crate) fn run(&self, job: impl FnOnce() + Send + 'static) {
        let job: Job = Box::new(job);
        let mut st = self.0.state.lock().unwrap();
        if st.idle > st.queue.len() {
            st.queue.push_back(job);
            drop(st);
            self.0.changed.notify_one();
            return;
        }
        drop(st);
        let shared = self.0.clone();
        // 线程没能启动时闭包和里面的 `job` 一起丢掉。
        let _ = std::thread::Builder::new()
            .name("filestore-write".into())
            .spawn(move || {
                job();
                while let Some(job) = shared.next() {
                    job();
                }
            });
    }
}

impl Drop for Writers {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().closed = true;
        self.0.changed.notify_all();
    }
}

impl Shared {
    /// 等下一件事；闲得太久，或者不再用了时返回 `None`。
    fn next(&self) -> Option<Job> {
        let mut st = self.state.lock().unwrap();
        st.idle += 1;
        st = self
            .changed
            .wait_timeout_while(st, IDLE, |st| st.queue.is_empty() && !st.closed)
            .unwrap()
            .0;
        st.idle -= 1;
        st.queue.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, channel};
    use std::thread::ThreadId;

    fn run(w: &Writers, f: impl FnOnce() + Send + 'static) -> Receiver<ThreadId> {
        let (tx, rx) = channel();
        w.run(move || {
            f();
            tx.send(std::thread::current().id()).unwrap();
        });
        rx
    }

    const SOON: Duration = Duration::from_secs(10);

    /// 等到有闲着、下一件事用得上的线程。可能不止一个：刚做完的和别的赶在一起时会多起一个。
    fn wait_idle(w: &Writers) {
        let deadline = std::time::Instant::now() + SOON;
        let free = |st: &State| st.idle > st.queue.len();
        while !free(&w.0.state.lock().unwrap()) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_finished_thread_is_used_again() {
        let w = Writers::default();
        let first = run(&w, || {}).recv_timeout(SOON).unwrap();
        for _ in 0..20 {
            wait_idle(&w);
            assert_eq!(run(&w, || {}).recv_timeout(SOON).unwrap(), first);
        }
    }

    #[test]
    fn stuck_threads_never_hold_up_the_others() {
        let w = Writers::default();
        let (release, stuck) = channel::<()>();
        let stuck = Arc::new(Mutex::new(stuck));
        let mut held = Vec::new();
        for _ in 0..5 {
            // 先有一个闲着的，卡住的正好用上它。
            run(&w, || {}).recv_timeout(SOON).unwrap();
            wait_idle(&w);
            let s = stuck.clone();
            held.push(run(&w, move || assert!(s.lock().unwrap().recv().is_err())));
        }
        // 同时交来一批，闲着的不够：每一件都有线程做，不等卡住的，也不互相等。
        let gate = Arc::new(std::sync::Barrier::new(8));
        let all: Vec<_> = (0..8)
            .map(|_| {
                let g = gate.clone();
                run(&w, move || {
                    g.wait();
                })
            })
            .collect();
        for r in all {
            r.recv_timeout(SOON).unwrap();
        }
        assert!(held.iter().all(|r| r.try_recv().is_err()));
        drop(release);
        for r in held {
            r.recv_timeout(SOON).unwrap();
        }
        // 做的事崩溃了也不影响之后的。
        w.run(|| panic!("测试里故意的"));
        run(&w, || {}).recv_timeout(SOON).unwrap();
    }

    #[test]
    fn idle_threads_end_when_it_is_no_longer_used() {
        let w = Writers::default();
        run(&w, || {}).recv_timeout(SOON).unwrap();
        wait_idle(&w);
        let shared = Arc::downgrade(&w.0);
        drop(w);
        let deadline = std::time::Instant::now() + SOON / 2;
        while shared.strong_count() > 0 {
            assert!(std::time::Instant::now() < deadline, "闲着的线程没有结束");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
