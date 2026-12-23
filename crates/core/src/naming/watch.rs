//! 告诉各个挂载：它的内核缓存着的哪些 inode 在别处改了。
//!
//! 改的一方只记下编号就走，从不等挂载那边：通知内核在另外的线程里做，那边慢了、卡住了也不拖住这里。

use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex};

use super::{Ctx, Fs, Ino};

/// 记着没通知的最多这么多个，再多的不记：内核缓存的属性自己也很快过期，漏掉的只是晚一点看到。
const MAX_PENDING: usize = 10_000;

/// 一个挂载在等的改动；不用了要交给 [`Fs::unwatch`]。
pub struct Watch {
    id: u64,
    state: Mutex<State>,
    ready: Condvar,
}

#[derive(Default)]
struct State {
    changed: HashSet<Ino>,
    closed: bool,
}

impl Watch {
    /// 填进 [`Ctx::via`]：经这个挂载做的改动不通知它自己。
    pub fn id(&self) -> u64 {
        self.id
    }

    /// 等到有改动，取走记着的全部编号；不用再等了（见 [`Fs::unwatch`]）是 `None`。
    pub fn wait(&self) -> Option<Vec<Ino>> {
        let idle = |s: &mut State| s.changed.is_empty() && !s.closed;
        let s = self.state.lock().unwrap();
        let mut s = self.ready.wait_while(s, idle).unwrap();
        (!s.closed).then(|| s.changed.drain().collect())
    }

    fn note(&self, inodes: &[Ino]) {
        let mut s = self.state.lock().unwrap();
        for ino in inodes {
            if s.changed.len() >= MAX_PENDING {
                break;
            }
            s.changed.insert(*ino);
        }
        drop(s);
        self.ready.notify_one();
    }
}

#[derive(Default)]
pub(super) struct Watches {
    next: u64,
    all: Vec<Arc<Watch>>,
}

impl Fs {
    /// 从现在起记下在别处改了属性的 inode。
    pub fn watch(&self) -> Arc<Watch> {
        let mut w = self.watches.lock().unwrap();
        w.next += 1;
        let watch = Arc::new(Watch {
            id: w.next,
            state: Mutex::default(),
            ready: Condvar::new(),
        });
        w.all.push(watch.clone());
        watch
    }

    /// 不再需要：之后不再记，正在等的 [`Watch::wait`] 返回 `None`。
    pub fn unwatch(&self, watch: &Watch) {
        self.watches
            .lock()
            .unwrap()
            .all
            .retain(|w| w.id != watch.id);
        watch.state.lock().unwrap().closed = true;
        watch.ready.notify_all();
    }

    /// 这几个 inode 的属性改了（已经提交）：记给别的挂载。
    pub(super) fn changed(&self, ctx: &Ctx, inodes: &[Ino]) {
        for w in &self.watches.lock().unwrap().all {
            if ctx.via != Some(w.id) {
                w.note(inodes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_nobody_picks_up_does_not_pile_up() {
        let w = Watch {
            id: 1,
            state: Mutex::default(),
            ready: Condvar::new(),
        };
        for ino in 0..2 * MAX_PENDING as Ino {
            w.note(&[ino, ino]);
        }
        assert_eq!(w.wait().unwrap().len(), MAX_PENDING);
        w.note(&[7]);
        assert_eq!(w.wait(), Some(vec![7]));
    }
}
