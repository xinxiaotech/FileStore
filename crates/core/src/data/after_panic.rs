//! 有操作中途崩溃（panic）、留下坏掉的锁之后：没写下的数据照样尽量写下，写不下的照实报告；别的照旧
//! 不能用。

use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};

use super::{Blob, BlobId, CommitHook, DataError, DataLayer};
use crate::placement::{Policy, PolicyProvider};
use crate::storage::memory::Op;
use crate::testkit::multi_location::{Multi, copies};

/// 问到这几个 blob 的策略时崩溃：刷出它们总是崩溃。
struct Crashing(Mutex<BTreeSet<BlobId>>);

impl PolicyProvider for Crashing {
    fn policy_of(&self, blob: BlobId) -> Result<Policy, DataError> {
        let crash = self.0.lock().unwrap().contains(&blob);
        assert!(!crash, "测试：崩溃");
        Ok(copies(1))
    }
}

fn written(layer: &DataLayer, data: &[u8]) -> BlobId {
    let id = layer.create().unwrap();
    layer.write_at(id, 0, data).unwrap();
    id
}

fn crash(f: impl FnOnce()) {
    assert!(catch_unwind(AssertUnwindSafe(f)).is_err());
}

fn in_memory(layer: &DataLayer, id: BlobId) -> Arc<Blob> {
    layer.blobs.lock().unwrap()[&id].clone()
}

/// 拿着这个 blob 的状态锁时崩溃（截断改元数据库时就拿着）。
fn crash_holding_state(layer: &DataLayer, id: BlobId) {
    let blob = in_memory(layer, id);
    crash(|| {
        let _state = blob.state.lock().unwrap();
        panic!("测试：崩溃");
    });
    assert!(blob.state.is_poisoned());
}

/// 存下来的内容：换一个数据层读，不靠内存里的。
fn stored(m: &Multi, id: BlobId) -> Vec<u8> {
    let blob = in_memory(&m.layer, id);
    m.layer.blobs.lock().unwrap().remove(&id);
    let data = m.layer.read_at(id, 0, 100).unwrap();
    m.layer.blobs.lock().unwrap().insert(id, blob);
    data
}

#[test]
fn a_crash_in_one_blob_does_not_cost_the_data_of_any() {
    let m = Multi::new(1, copies(1));
    let (a, b) = (written(&m.layer, b"aaaa"), written(&m.layer, b"bbbb"));
    crash_holding_state(&m.layer, a);
    assert_eq!(m.layer.unsaved(), {
        let mut all = vec![(a, 4), (b, 4)];
        all.sort();
        all
    });
    assert_eq!(m.layer.flush_all(), 0);
    assert!(m.layer.unsaved().is_empty());
    assert_eq!(stored(&m, a), b"aaaa");
    assert_eq!(stored(&m, b), b"bbbb");
    // 只为写下数据放行：读、写、截断、删除照旧不行。
    crash(|| drop(m.layer.write_at(a, 0, b"x")));
    crash(|| drop(m.layer.truncate(a, 0)));
    crash(|| drop(m.layer.delete(a)));
    assert_eq!(stored(&m, a), b"aaaa");
}

/// 刷出时每次都崩溃的写不下来：别的照样写下，它算失败、报告出来。
#[test]
fn a_blob_whose_flush_always_crashes_is_reported_and_the_others_are_saved() {
    let mut m = Multi::new(1, copies(1));
    let ids: Vec<BlobId> = (0..9).map(|_| written(&m.layer, b"data")).collect();
    let crashing = Arc::new(Crashing(Mutex::new(BTreeSet::from([ids[4]]))));
    m.layer.policy = crashing.clone();
    for _ in 0..2 {
        assert_eq!(m.layer.flush_all(), 1);
        assert_eq!(m.layer.unsaved(), [(ids[4], 4)]);
    }
    // 崩溃之后又写进来的盖在上面；不再崩溃时一起写下。
    m.layer.write_at(ids[4], 2, b"TA!").unwrap();
    assert_eq!(m.layer.unsaved(), [(ids[4], 7)]);
    crashing.0.lock().unwrap().clear();
    assert_eq!(m.layer.flush_all(), 0);
    assert!(m.layer.unsaved().is_empty());
    assert_eq!(m.layer.dirty_bytes(), 0);
    assert_eq!(stored(&m, ids[4]), b"daTA!");
}

/// 刷出别的 blob 时崩溃，不算在正在写的这个头上。
#[test]
fn a_crash_while_making_room_does_not_fail_the_write_of_another_blob() {
    let mut m = Multi::new(1, copies(1));
    let big = written(&m.layer, b"0123456789");
    m.layer.policy = Arc::new(Crashing(Mutex::new(BTreeSet::from([big]))));
    m.layer.options.max_dirty_total = 11;
    let small = written(&m.layer, b"abcd");
    assert_eq!(m.layer.read_at(small, 0, 9).unwrap(), b"abcd");
}

/// 提交到一半崩溃：进程不能因此中止，还在写的那份副本写完了不记成副本，数据之后照样写得下。
#[test]
fn a_crash_inside_a_commit_leaves_the_data_to_be_saved() {
    let m = Multi::new(2, copies(2));
    let id = written(&m.layer, b"data");
    let held = m.controls[1].hold_until_dropped(Op::Put);
    let hook: &CommitHook = &|_| panic!("测试：崩溃");
    crash(|| drop(m.layer.flush_with(id, Some(hook))));
    assert_eq!(m.layer.unsaved(), [(id, 4)]);
    drop(held);
    // 晚写完的那份也看到了坏掉的锁：不能让等它的人一直等下去。
    m.layer.wait_background_writes();
    let replicas = |m: &Multi| -> i64 {
        m.meta
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM replica", [], |r| r.get(0))?))
            .unwrap()
    };
    assert_eq!(replicas(&m), 0);
    assert_eq!(m.layer.flush_all(), 0);
    m.layer.wait_background_writes();
    assert_eq!(stored(&m, id), b"data");
    assert_eq!(replicas(&m), 2);
}
