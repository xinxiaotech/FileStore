//! 存储位置的记录移除了（或者还没有启用）、数据层还拿着它时，新的副本不记在那里：记录和数据层放开它
//! 之间有一小段时间，视图又缓存着旧的记录。

use rusqlite::params;

use super::multi_location::{Multi, copies, lid};
use crate::data::{BlobId, DataError};
use crate::locations::Losses;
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
    assert_eq!(rows(&m, "gc_queue", 0), 0);

    let m = Multi::new(2, copies(1));
    m.controls[1].set_read_only(true);
    remove_record(&m, 0);
    let (id, r) = write(&m);
    assert!(r.is_err());
    m.layer.detach(lid(0));
    m.controls[1].set_read_only(false);
    m.flush(id).unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(rows(&m, "gc_queue", 0), 0);
}

/// 写的期间移除：提交放弃，数据还在缓冲里；待删除表里不留它的登记。
#[test]
fn a_flush_does_not_commit_onto_a_location_removed_while_it_wrote() {
    for pending in [false, true] {
        let m = Multi::new(1, copies(1));
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, b"abcdef").unwrap();
        m.controls[0].hold(Op::Put);
        let r = std::thread::scope(|s| {
            let flush = s.spawn(|| m.layer.flush(id));
            m.controls[0].wait_held(1);
            if pending {
                unused_again(&m, 0);
            } else {
                remove_record(&m, 0);
            }
            m.controls[0].release(Op::Put);
            flush.join().unwrap()
        });
        assert_eq!(r, Err(DataError::RegistrationLost));
        assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
        assert_eq!(rows(&m, "replica", 0), 0);
        // 待启用的还接着，登记留着，到期后回收删掉写下的文件；移除了的没有人会去删，不留。
        assert_eq!(rows(&m, "gc_queue", 0), i64::from(pending));
    }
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
        assert_eq!(rows(&m, "gc_queue", 0), i64::from(pending));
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
        assert_eq!((rows(&m, "replica", 0), rows(&m, "gc_queue", 0)), (0, 0));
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
                                "INSERT INTO object VALUES(x'01', 1, 1, 0, 'none', NULL, 1);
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

/// 别处的副本所在的存储位置离线了：那些 object 移除之后读不到，超过确认过的就不移除。
#[test]
fn a_removal_refuses_when_more_becomes_unreadable_than_was_confirmed() {
    let m = Multi::new(2, copies(2));
    let (_, r) = write(&m);
    r.unwrap();
    let remove = |lost, unreadable| {
        let shown = Losses { lost, unreadable };
        let view = m.layer.location_view();
        crate::locations::remove_up_to(&m.meta, "loc0", true, &view, Some(shown))
    };
    m.set_offline(1, true);
    let err = remove(0, 0).unwrap_err().0;
    assert!(err.contains("1 个要等别的存储位置上线"), "{err}");
    // 说过会丢失的，现在只是暂时读不到：比确认的好。
    let done = remove(1, 0).unwrap();
    assert_eq!((done.lost, done.unreadable), (0, 1));
}
