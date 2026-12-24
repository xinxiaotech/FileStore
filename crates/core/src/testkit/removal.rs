//! 存储位置的记录移除了（或者还没有启用）、数据层还拿着它时，新的副本不记在那里：记录和数据层放开它
//! 之间有一小段时间，视图又缓存着旧的记录。

use rusqlite::params;

use super::multi_location::{Multi, copies, lid};
use crate::data::{BlobId, DataError};
use crate::location_preview::{LocationChange, LocationPreview};
use crate::locations::Removed;
use crate::placement::MinCopies;
use crate::storage::ObjectId;
use crate::storage::memory::Op;

/// 记录移除了，数据层和视图都还没有放开它。
fn remove_record(m: &Multi, i: usize) {
    crate::locations::remove(&m.meta, &format!("loc{i}"), true).unwrap();
}

/// 记录里改成待启用，视图还没有看到。
fn unused_again(m: &Multi, i: usize) {
    m.meta
        .with(|c| {
            Ok(c.execute(
                "UPDATE location SET desired='pending' WHERE location_id=?1",
                params![lid(i).0.as_slice()],
            )?)
        })
        .unwrap();
}

/// 这个存储位置在 `table`（副本表或待删除表）里有几行。
fn rows(m: &Multi, table: &str, i: usize) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table} WHERE location_id=?1");
    m.meta
        .with(|c| Ok(c.query_row(&sql, params![lid(i).0.as_slice()], |r| r.get(0))?))
        .unwrap()
}

fn write(m: &Multi) -> (BlobId, Result<(), DataError>) {
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    (id, m.flush(id))
}

/// 写入选中的存储位置刚移除：换别的写。只有它时失败，数据还在缓冲里，之后照样能写下。
#[test]
fn a_write_goes_elsewhere_when_its_location_was_just_removed() {
    let m = Multi::new(2, copies(1));
    m.edit_location(1, |l| l.free = Some(1 << 20));
    remove_record(&m, 0);
    let (id, r) = write(&m);
    r.unwrap();
    m.layer.detach(lid(0));
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!((rows(&m, "replica", 0), rows(&m, "replica", 1)), (0, 1));
    assert_eq!(rows(&m, "reclaim_queue", 0), 0);

    let m = Multi::new(2, copies(1));
    m.controls[1].set_read_only(true);
    remove_record(&m, 0);
    let (id, r) = write(&m);
    assert!(r.is_err());
    m.layer.detach(lid(0));
    m.controls[1].set_read_only(false);
    m.flush(id).unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(rows(&m, "reclaim_queue", 0), 0);
}

/// 写的期间移除，没有别处能写：刷出失败，数据还在缓冲里；待删除表里不留它的登记。
#[test]
fn a_flush_does_not_commit_onto_a_location_removed_while_it_wrote() {
    for pending in [false, true] {
        let m = Multi::new(1, copies(1));
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, b"abcdef").unwrap();
        let r = flush_and(&m, id, || {
            if pending {
                unused_again(&m, 0);
            } else {
                remove_record(&m, 0);
            }
        });
        assert!(matches!(r, Err(DataError::MinCopiesNotMet { .. })), "{r:?}");
        assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
        assert_eq!(rows(&m, "replica", 0), 0);
        // 待启用的还接着，登记留着，到期后回收删掉写下的文件；移除了的没有人会去删，不留。
        assert_eq!(rows(&m, "reclaim_queue", 0), i64::from(pending));
    }
}

/// 刷出，第一份写到 loc0 上、还没写完时做 `meanwhile`。
fn flush_and(m: &Multi, id: BlobId, meanwhile: impl FnOnce()) -> Result<(), DataError> {
    m.controls[0].hold(Op::Put);
    let r = std::thread::scope(|s| {
        let flush = s.spawn(|| m.layer.flush(id));
        m.controls[0].wait_held(1);
        meanwhile();
        m.controls[0].release(Op::Put);
        flush.join().unwrap()
    });
    m.layer.wait_background_writes();
    r
}

/// 写的期间移除：换别的存储位置写，只重写写在那里的那一部分。
#[test]
fn a_flush_rewrites_elsewhere_what_it_wrote_to_a_location_removed_meanwhile() {
    let m = Multi::new(2, copies(1));
    m.edit_location(1, |l| l.free = Some(1 << 20));
    let id = m.layer.create().unwrap();
    // 三个 object：第一个写往 loc0，写的时候它移除了；之后的都写往 loc1。
    m.layer.write_at(id, 0, b"abcdefghijklmnop").unwrap();
    flush_and(&m, id, || {
        remove_record(&m, 0);
        m.edit_location(0, |l| l.free = Some(1 << 10));
    })
    .unwrap();
    m.layer.detach(lid(0));
    assert_eq!(m.layer.read_at(id, 0, 16).unwrap(), b"abcdefghijklmnop");
    assert_eq!((rows(&m, "replica", 0), rows(&m, "replica", 1)), (0, 3));
    assert_eq!(
        (rows(&m, "reclaim_queue", 0), rows(&m, "reclaim_queue", 1)),
        (0, 0)
    );
    // 后两个没有重写。
    assert_eq!(m.controls[1].object_count(), 3);
}

/// 写的期间移除，剩下的副本够保底份数：照样提交，不重写。
#[test]
fn a_flush_goes_on_without_the_copy_on_a_removed_location_when_the_rest_is_enough() {
    let m = Multi::new(3, copies(3));
    let mut policy = copies(3);
    policy.min_copies = MinCopies::of(3);
    m.set_policy(policy.clone());
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    // 要三份，移除之后只剩两处：达不到，失败。
    assert!(flush_and(&m, id, || remove_record(&m, 0)).is_err());

    // 同时写三份、保底两份：移除时别处的两份都写完了，提交时少一份也够，不重写。先凑够保底的
    // 两份里有被移除的那份、第三份还没写完时，不够保底，重写是对的；哪种情况由线程的先后决定，
    // 所以多试几次，只要求出现过不重写的。每次的数据和副本都要对。
    policy.min_copies = MinCopies::of(2);
    let kept = (0..50).any(|_| {
        let m = Multi::new(3, copies(3));
        m.set_policy(policy.clone());
        flush_with_loc0_removed(&m) == (2, 2)
    });
    assert!(kept, "够保底份数时也重写了");
}

/// 刷出两个 object，写的期间移除 loc0，核对数据和副本。返回 loc1、loc2 上写过几个 object。
fn flush_with_loc0_removed(m: &Multi) -> (usize, usize) {
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdefghijkl").unwrap();
    // 第一个 object 在 loc1、loc2 上停住，凑不够保底，刷出还等着。
    let writes = |i: usize| m.controls[i].object_count();
    std::thread::scope(|s| {
        for i in [1, 2] {
            m.controls[i].hold(Op::Put);
        }
        let flush = s.spawn(|| m.layer.flush(id));
        for i in [1, 2] {
            m.controls[i].wait_held(1);
        }
        while writes(0) < 1 {
            std::thread::yield_now();
        }
        remove_record(m, 0);
        for i in [1, 2] {
            m.controls[i].release(Op::Put);
        }
        flush.join().unwrap().unwrap();
    });
    m.layer.wait_background_writes();
    m.layer.detach(lid(0));
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"abcdefghijkl");
    let copies = [0, 1, 2].map(|i| rows(m, "replica", i));
    assert_eq!(copies, [0, 2, 2]);
    (writes(1), writes(2))
}

/// 回报之后才写完的那一份：不记成副本，也不留登记。
#[test]
fn a_late_copy_is_not_recorded_on_a_removed_location() {
    for pending in [false, true] {
        let m = Multi::new(2, copies(2));
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, b"abcdef").unwrap();
        m.controls[0].hold(Op::Put);
        m.layer.flush(id).unwrap();
        if pending {
            unused_again(&m, 0);
        } else {
            remove_record(&m, 0);
        }
        m.controls[0].release(Op::Put);
        m.layer.wait_background_writes();
        assert_eq!((rows(&m, "replica", 0), rows(&m, "replica", 1)), (0, 1));
        assert_eq!(rows(&m, "reclaim_queue", 0), i64::from(pending));
    }
}

/// 调和的复制：开始之前、写的期间移除的都不记。
#[test]
fn a_copy_is_not_recorded_on_a_removed_location() {
    for while_writing in [false, true] {
        let m = Multi::new(2, copies(1));
        m.edit_location(0, |l| l.free = Some(1 << 20));
        let (id, r) = write(&m);
        r.unwrap();
        assert_eq!(rows(&m, "replica", 1), 1);
        m.set_policy(copies(2));
        if while_writing {
            m.controls[0].hold(Op::Put);
            std::thread::scope(|s| {
                let run = s.spawn(|| m.layer.reconcile().unwrap());
                m.controls[0].wait_held(1);
                remove_record(&m, 0);
                m.controls[0].release(Op::Put);
                assert_eq!(run.join().unwrap().copied, 0);
            });
        } else {
            remove_record(&m, 0);
            assert_eq!(m.layer.reconcile().unwrap().copied, 0);
            assert_eq!(m.controls[0].object_count(), 0, "没有往那里写");
        }
        assert_eq!(
            (rows(&m, "replica", 0), rows(&m, "reclaim_queue", 0)),
            (0, 0)
        );
        assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    }
}

/// 检查按 id 找回：移除了的存储位置上的文件不收。
#[test]
fn a_file_found_on_a_removed_location_is_not_recorded() {
    for pending in [false, true] {
        let m = Multi::new(2, copies(1));
        m.edit_location(0, |l| l.free = Some(1 << 20));
        write(&m).1.unwrap();
        let object = m.controls[1].object_ids()[0];
        let data = m.controls[1].read_directly(object).unwrap();
        m.controls[1].remove_directly(object);
        m.controls[0].overwrite_directly(object, data);
        if pending {
            unused_again(&m, 0);
        } else {
            remove_record(&m, 0);
        }
        let r = m.layer.check().unwrap();
        assert!(r.refound.is_empty(), "{r:?}");
        assert_eq!(rows(&m, "replica", 0), 0);
    }
}

/// 不强制的移除：核对“这里空了”和删记录之间记下的副本也挡得住，不会不声不响地丢掉。
#[test]
fn a_replica_recorded_while_removing_is_never_dropped() {
    // 每轮晚一点点开始，落在移除的各个步骤之间。
    for round in 0..300u64 {
        let m = Multi::new(1, copies(1));
        crate::locations::drain(&m.meta, "loc0", true).unwrap();
        let start = std::sync::Barrier::new(2);
        let removed = std::thread::scope(|s| {
            // 先发起、后写完的一份：记下它的事务和真的一样先核对存储位置还在。
            s.spawn(|| {
                start.wait();
                let at = std::time::Instant::now();
                while at.elapsed() < std::time::Duration::from_micros(round * 3) {
                    std::hint::spin_loop();
                }
                m.meta
                    .with(|c| {
                        let tx = c.transaction()?;
                        if crate::data::takes_replicas(&tx, lid(0))? {
                            tx.execute_batch(
                                "INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes) VALUES(x'01', 1, 1, zeroblob(32), 'none', 1);
                                 INSERT INTO slice VALUES(x'02', 0, 0, 1, x'01', 0, 1);",
                            )?;
                            tx.execute(
                                "INSERT INTO replica(object_id, location_id) VALUES(x'01', ?1)",
                                params![lid(0).0.as_slice()],
                            )?;
                        }
                        Ok(tx.commit()?)
                    })
                    .unwrap();
            });
            start.wait();
            crate::locations::remove(&m.meta, "loc0", false)
        });
        if let Ok(r) = removed {
            assert_eq!(r.lost, 0);
        }
    }
}

/// 看过预览之后强制移除 loc0：`between` 是确认之前又发生的事。
fn remove_after(m: &Multi, between: impl FnOnce()) -> Result<Removed, String> {
    let shown = preview(m);
    between();
    remove_confirmed(m, &shown)
}

fn preview(m: &Multi) -> LocationPreview {
    crate::location_preview::preview(&m.layer, "loc0", &[LocationChange::Remove], &mut |_| true)
        .unwrap()
        .unwrap()
}

fn remove_confirmed(m: &Multi, shown: &LocationPreview) -> Result<Removed, String> {
    let view = m.layer.location_view();
    let shown = Some(shown.loss_digest);
    crate::locations::remove_confirmed(&m.meta, "loc0", true, &view, shown)
        .map_err(|e| e.to_string())
}

/// 写一个 object，返回它的 id。
fn write_object(m: &Multi) -> ObjectId {
    let had = object_ids(m);
    write(m).1.unwrap();
    m.layer.wait_background_writes();
    let mut new = object_ids(m);
    new.retain(|o| !had.contains(o));
    assert_eq!(new.len(), 1);
    new[0]
}

fn object_ids(m: &Multi) -> Vec<ObjectId> {
    m.meta
        .with(|c| {
            let mut st = c.prepare("SELECT object_id FROM object")?;
            let rows = st.query_map([], |r| Ok(ObjectId(r.get(0)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

/// 改这个 object 在第 `i` 个存储位置上的副本记录。
fn edit_replica(m: &Multi, o: ObjectId, i: usize, sql: &str) {
    let changed = m
        .meta
        .with(|c| Ok(c.execute(sql, params![o.0.as_slice(), lid(i).0.as_slice()])?))
        .unwrap();
    assert_eq!(changed, 1, "{sql}");
}

const DROP: &str = "DELETE FROM replica WHERE object_id=?1 AND location_id=?2";
const QUARANTINE: &str =
    "UPDATE replica SET quarantined_at=1 WHERE object_id=?1 AND location_id=?2";

/// 别处的副本所在的存储位置离线了：那些 object 移除之后读不到，没有看过的就不移除。
#[test]
fn a_removal_refuses_when_more_becomes_unreadable_than_was_shown() {
    let m = Multi::new(2, copies(2));
    write_object(&m);
    let err = remove_after(&m, || m.set_offline(1, true)).unwrap_err();
    assert!(err.contains("1 个要等别的存储位置上线"), "{err}");
    let done = remove_after(&m, || {}).unwrap();
    assert_eq!((done.lost, done.unreadable), (0, 1));
}

/// 会丢失的个数没有变，却换了一个 object：用户看过的不是它，不移除。
#[test]
fn a_removal_refuses_when_other_objects_are_lost_than_were_shown() {
    let m = Multi::new(2, copies(2));
    let (a, b) = (write_object(&m), write_object(&m));
    edit_replica(&m, a, 1, DROP);
    let shown = preview(&m);
    assert_eq!(shown.lost.objects.count, 1);
    // a 又有了别处的副本，b 的没有了。
    m.layer.reconcile().unwrap();
    edit_replica(&m, b, 1, DROP);
    assert_eq!(preview(&m).lost.objects.count, 1);
    assert!(remove_confirmed(&m, &shown).is_err());
    assert_eq!(remove_after(&m, || {}).unwrap().lost, 1);
}

/// 只剩这里被隔离的副本的，移除之后也不能再从这里恢复：预览之后才变成这样的，同样要先说。
#[test]
fn a_removal_refuses_when_more_is_left_only_in_quarantine_than_was_shown() {
    let m = Multi::new(2, copies(2));
    let a = write_object(&m);
    edit_replica(&m, a, 0, QUARANTINE);
    assert!(preview(&m).quarantined.is_none());
    let bad = remove_after(&m, || edit_replica(&m, a, 1, QUARANTINE));
    assert!(bad.is_err());
    assert_eq!(remove_after(&m, || {}).unwrap().quarantined, 1);
}

/// 预览之后没有什么要丢失的了（都搬到了别处）：不用再问一遍。
#[test]
fn a_removal_that_loses_nothing_any_more_goes_ahead() {
    let m = Multi::new(2, copies(2));
    let a = write_object(&m);
    edit_replica(&m, a, 1, DROP);
    let done = remove_after(&m, || {
        m.layer.reconcile().unwrap();
    });
    assert_eq!(done.unwrap().lost, 0);
}

/// 摘要只看是哪些 object、各怎么了，和先后无关；写出来能读回。
#[test]
fn the_digest_of_a_loss_depends_on_the_objects_and_what_happens_to_them() {
    use crate::locations::{LossDigest, LossKind::*};
    let digest = |of: &[(crate::locations::LossKind, u8)]| {
        let mut d = LossDigest::default();
        for (kind, n) in of {
            d.add(*kind, ObjectId([*n; 16]));
        }
        d
    };
    let ab = digest(&[(Lost, 1), (Unreadable, 2)]);
    assert_eq!(ab, digest(&[(Unreadable, 2), (Lost, 1)]));
    for other in [
        digest(&[(Lost, 1), (Unreadable, 3)]),
        digest(&[(Lost, 2), (Unreadable, 1)]),
        digest(&[(Lost, 1), (QuarantinedOnly, 2)]),
        digest(&[(Lost, 1)]),
        LossDigest::default(),
    ] {
        assert_ne!(ab, other);
    }
    assert_eq!(LossDigest::parse(&ab.to_string()), Some(ab));
    for bad in ["", "0", "+0000000000000000000000000000000", "zz"] {
        assert_eq!(LossDigest::parse(bad), None, "{bad}");
    }
}
