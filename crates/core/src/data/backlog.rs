//! 已经看过、现在淘汰不了的缓存副本：受保底份数保护的，和剩下的副本要等存储位置上线、或者读不出来，
//! 确认不了的。
//!
//! 淘汰每分钟来一次。盘长期不接时这样的副本可能有几十万份，每次都从头判断一遍要几秒、几十秒，结果
//! 都一样。所以记下来，结果取决于的东西没变就跳过：存储位置的状态、确认有效期、放置设置变了全部
//! 重来，某个 object 的副本记录变了只重看它。时间过去只会让最近核对过的变成不算，不会让淘汰不了的变得
//! 能淘汰，不用管。
//!
//! 只影响判断多久做一次，不影响判断本身：没有记着的照平常的规则走一遍。漏掉了某种变化时，最多晚
//! [`FORGET_AFTER`] 再看。

use std::collections::{BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use super::{DataError, DataLayer};
use crate::clock::Timestamp;
use crate::storage::{LocationId, ObjectId};
use crate::{check_valid_for, policy_store};

/// 最多记这么多份（每份约 20 字节），再多的每次照常判断。
const MAX: usize = 2_000_000;
const FORGET_AFTER: Duration = Duration::from_secs(3600);

#[derive(Default)]
pub(crate) struct Backlog {
    /// 记下时的情况（见 [`DataLayer::situation`]），和从什么时候开始记的。
    situation: u64,
    since: Timestamp,
    /// 哪一份 → 是不是在等确认（否则是受保护的）。
    known: HashMap<u64, bool>,
    /// 其中各份在哪些存储位置上。
    at: BTreeSet<LocationId>,
    /// 副本记录变过几次：判断的途中变了的不记。
    changes: u64,
    /// 全部重来过几次，算进情况里。
    resets: u64,
}

/// 只存 64 位：object id 是随机的，两份碰巧相同时，后果只是其中一份晚一些再看。
fn key(object: ObjectId, loc: LocationId) -> u64 {
    let half = |b: &[u8; 16]| u64::from_le_bytes(b[..8].try_into().unwrap());
    half(&object.0) ^ half(&loc.0).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

impl Backlog {
    /// 记着的结果：是不是在等确认；没有记着的是 `None`。
    pub(super) fn get(&self, object: ObjectId, loc: LocationId) -> Option<bool> {
        self.known.get(&key(object, loc)).copied()
    }

    pub(super) fn changes(&self) -> u64 {
        self.changes
    }

    /// 记下 `waiting`；`changes` 是开始判断时的 [`Self::changes`]。
    pub(super) fn note(&mut self, object: ObjectId, loc: LocationId, waiting: bool, changes: u64) {
        if self.changes == changes && self.known.len() < MAX {
            self.known.insert(key(object, loc), waiting);
            self.at.insert(loc);
        }
    }

    /// 这个 object 的副本记录变了：重看它。
    pub(super) fn changed(&mut self, object: ObjectId) {
        self.changes += 1;
        for l in &self.at {
            self.known.remove(&key(object, *l));
        }
    }

    /// 全部重看。
    pub(super) fn reset(&mut self) {
        self.changes += 1;
        self.resets += 1;
        self.known.clear();
        self.at.clear();
    }
}

impl DataLayer {
    /// 判断的结果取决于的、不属于某个 object 的东西。
    fn situation(&self) -> Result<u64, DataError> {
        let mut h = DefaultHasher::new();
        for l in self.view() {
            let state = (l.id, l.available(), l.drain_fallback);
            state.hash(&mut h);
            format!("{:?} {:?}", l.desired, l.tags).hash(&mut h);
        }
        let policy = self
            .meta
            .with(|c| Ok((policy_store::version(c)?, check_valid_for::load(c)?.value)))?;
        policy.hash(&mut h);
        self.invalidated.lock().unwrap().last().hash(&mut h);
        self.unreadable
            .lock()
            .unwrap()
            .times_all_online()
            .hash(&mut h);
        self.backlog.lock().unwrap().resets.hash(&mut h);
        Ok(h.finish())
    }

    /// 测试直接换掉了策略：真的用时，改设置会让它的版本变，改文件的标签会请求重新规划。
    #[cfg(test)]
    pub(crate) fn policy_replaced(&self) {
        self.backlog.lock().unwrap().reset();
    }

    /// 一轮淘汰开始时：情况变了，或者记了很久了，就全部忘掉。
    pub(super) fn refresh_backlog(&self) -> Result<(), DataError> {
        self.notice_online();
        let situation = self.situation()?;
        let now = self.clock.now();
        let mut b = self.backlog.lock().unwrap();
        let old = b.since > now || b.since.plus(FORGET_AFTER) <= now;
        if b.situation != situation || old {
            b.known = HashMap::new();
            b.at.clear();
            (b.situation, b.since) = (situation, now);
        }
        Ok(())
    }

    /// 这个 object 的副本记录（或者哪几份有问题）变了：重看它。
    pub(crate) fn replicas_changed(&self, object: ObjectId) {
        self.backlog.lock().unwrap().changed(object);
    }
}
