//! 删副本前的核对：剩下的副本确认完好、够保底份数，才移除多余的副本、淘汰缓存副本。

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use proptest::prelude::*;

use super::multi_location::{
    Multi, POLICY_VARIANTS, blob_of_objects, cached, copies, lid, policy_variant, spare_selector,
};
use crate::check_valid_for;
use crate::clock::Clock;
use crate::data::{BlobId, QuarantineReason, QuarantineSelection};
use crate::meta::Meta;
use crate::placement::{DesiredState, MinCopies, Policy, ReplicaRequirementClause, Selector};
use crate::storage::memory::Op;
use crate::storage::{LocationId, ObjectId, StorageError};

const DAY: Duration = Duration::from_secs(24 * 3600);

/// 写一个只有一个 object 的 blob。
fn one_object(m: &Multi) -> (BlobId, ObjectId) {
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let blobs = blob_of_objects(m);
    let of = blobs.iter().find(|(_, b)| **b == id).unwrap();
    (id, *of.0)
}

fn at(m: &Multi, object: ObjectId) -> BTreeSet<usize> {
    let on = m.replicas().remove(&object).unwrap_or_default();
    on.into_iter().map(Multi::index_of).collect()
}

fn gets(m: &Multi) -> usize {
    m.controls.iter().map(|c| c.gets()).sum()
}

/// 点名几个存储位置，每个一份。
fn named(ids: &[usize]) -> Policy {
    Policy::new(vec![ReplicaRequirementClause::all_of(Selector::named(
        ids.iter().map(|i| lid(*i)),
    ))])
}

/// 要删 1 上那份（策略只要 0 上的）、0 上的那份有问题时的样子。
fn lowered(spoil: impl Fn(&Multi, ObjectId)) -> (Multi, BlobId, ObjectId) {
    let m = Multi::new(2, named(&[0, 1]));
    let (id, o) = one_object(&m);
    m.set_policy(named(&[0]));
    spoil(&m, o);
    (m, id, o)
}

#[test]
fn a_surplus_copy_stays_when_the_one_to_keep_is_missing_or_corrupt() {
    let spoils: [fn(&Multi, ObjectId); 2] = [
        |m, o| assert!(m.controls[0].remove_directly(o)),
        |m, o| m.controls[0].overwrite_directly(o, b"garbage".to_vec()),
    ];
    for (spoil, reason) in spoils
        .into_iter()
        .zip([QuarantineReason::Missing, QuarantineReason::Corrupt])
    {
        let (m, id, o) = lowered(spoil);
        let r = m.layer.reconcile().unwrap();
        assert_eq!((r.removed, r.unsatisfied, r.failed), (0, 1, 0), "{r:?}");
        assert_eq!(at(&m, o), BTreeSet::from([0, 1]));
        // 记下来交给读到损坏之后的核对：隔离有问题的那份，好的留着，数据一直读得到。
        assert!(m.layer.has_suspects());
        m.layer.recheck_suspects_with(&mut |_, _| true).unwrap();
        assert_eq!(m.quarantined(), BTreeMap::from([((o, lid(0)), reason)]));
        for _ in 0..3 {
            m.layer.reconcile().unwrap();
            m.reclaim_everything();
        }
        assert_eq!(at(&m, o), BTreeSet::from([1]));
        assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    }
}

#[test]
fn a_good_copy_is_read_once_and_then_the_surplus_one_goes() {
    let (m, _, o) = lowered(|_, _| {});
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.removed, r.waiting), (1, 0));
    assert_eq!(at(&m, o), BTreeSet::from([0]));
    assert_eq!((m.controls[0].gets(), m.controls[1].gets()), (1, 0));
    // 确认的那一次也是最后核对时间。
    m.layer.flush_verified();
    assert!(m.verified_times()[&(o, lid(0))].is_some());
}

#[test]
fn a_copy_confirmed_within_the_window_is_not_read_again() {
    for (window, wait, reads) in [
        (None, DAY, 0),
        (None, DAY + Duration::from_millis(1), 1),
        (Some(3600 * 1000), Duration::from_secs(3601), 1),
        (Some(0), Duration::from_millis(1), 1),
    ] {
        let (m, _, o) = lowered(|_, _| {});
        check_valid_for::set(&m.meta, window).unwrap();
        m.layer.check().unwrap();
        let before = gets(&m);
        m.clock.advance(wait);
        assert_eq!(m.layer.reconcile().unwrap().removed, 1);
        assert_eq!(gets(&m) - before, reads, "{window:?} {wait:?}");
        assert_eq!(at(&m, o), BTreeSet::from([0]));
    }
}

/// 核对途中系统时钟往回走：刚读的照样算，不一遍遍重读。
#[test]
fn a_clock_that_steps_back_does_not_cause_endless_reading() {
    let (m, _, o) = lowered(|_, _| {});
    check_valid_for::set(&m.meta, Some(0)).unwrap();
    // 真的一遍遍重读时，读到第三次就出错，测试不会停不下来。
    m.controls[0].hold(Op::Get);
    let removed = std::thread::scope(|s| {
        let work = s.spawn(|| m.layer.reconcile().unwrap().removed);
        m.controls[0].wait_held(1);
        m.clock.set(crate::clock::Timestamp(1000));
        m.clock.tick(1);
        m.controls[0].release(Op::Get);
        while !work.is_finished() {
            if m.controls[0].gets() >= 3 {
                m.controls[0].set_offline(true);
            }
            std::thread::yield_now();
        }
        work.join().unwrap()
    });
    assert_eq!((removed, m.controls[0].gets()), (1, 1));
    assert_eq!(at(&m, o), BTreeSet::from([0]));
}

/// 核对通过之后又发现坏了：之前的核对时间不算数，不能凭它删掉好的那份。
#[test]
fn a_later_failure_cancels_an_earlier_confirmation() {
    let m = Multi::new(2, named(&[0, 1]));
    let (id, o) = one_object(&m);
    m.layer.check().unwrap();
    m.clock.advance(Duration::from_secs(60));
    // 好的那份正好离线，这次检查修复不了坏的那份。
    m.controls[0].overwrite_directly(o, b"garbage".to_vec());
    m.set_offline(1, true);
    m.layer.check().unwrap();
    assert!(m.quarantined().is_empty());
    assert_eq!(m.verified_times()[&(o, lid(0))], None);
    m.set_offline(1, false);
    m.controls[0].fail_next(Op::Get, StorageError::Transient("x".into()), 1);
    m.set_policy(named(&[0]));
    for _ in 0..2 {
        assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    }
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

/// 盘上一块坏了：存储位置在线，只有这一份读不出来。之前的核对时间不能再算数，不管是哪里读到的。
#[test]
fn a_copy_that_can_no_longer_be_read_is_not_confirmed_any_more() {
    type Read = fn(&Multi, BlobId, ObjectId);
    let reads: [(&str, Read); 3] = [
        ("检查", |m, _, _| _ = m.layer.check().unwrap()),
        ("用户的读取", |m, id, _| {
            assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef")
        }),
        ("复制", |m, _, _| {
            m.set_policy(named(&[0, 1, 2]));
            assert_eq!(m.layer.reconcile().unwrap().copied, 1);
        }),
    ];
    let errors = [
        StorageError::Transient("I/O error".into()),
        StorageError::NeedsAttention("没有权限".into()),
    ];
    for (what, read) in reads {
        for error in &errors {
            let m = Multi::new(3, named(&[0, 1]));
            let (id, o) = one_object(&m);
            m.layer.check().unwrap();
            m.clock.advance(Duration::from_secs(60));
            m.controls[0].fail_object(o, Some(error.clone()));
            read(&m, id, o);
            m.layer.flush_verified();
            assert_eq!(m.verified_times()[&(o, lid(0))], None, "{what} {error}");
            m.set_policy(named(&[0]));
            for _ in 0..3 {
                m.layer.reconcile().unwrap();
            }
            // 读得出来的留着一份（复制过的那次有两份，去掉一份是对的）。
            assert!(at(&m, o).len() == 2, "{what} {error}");
            assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef", "{what}");
        }
    }
}

/// 读出问题时马上清空元数据库里的核对时间，不等写回：进程这时没了，重新启动之后也不能还当核对过。
/// 清不了（元数据库这时写不进去）的先记着，判断照样按没有核对过，之后再清。
#[test]
fn a_failure_clears_the_time_in_the_database_at_once() {
    let checked = || {
        let m = Multi::new(2, named(&[0, 1]));
        let (id, o) = one_object(&m);
        m.layer.check().unwrap();
        m.clock.advance(Duration::from_secs(60));
        m.controls[0].overwrite_directly(o, b"garbage".to_vec());
        // 还没写回的“通过”更早，不能晚到把清空的盖掉。
        m.layer.note_verified(o, lid(0));
        (m, id, o)
    };
    let (m, id, o) = checked();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.verified_times()[&(o, lid(0))], None);
    m.layer.flush_verified();
    assert_eq!(m.verified_times()[&(o, lid(0))], None);

    let (m, id, o) = checked();
    let sql = |s: &str| m.meta.with(|c| Ok(c.execute_batch(s)?)).unwrap();
    sql("CREATE TRIGGER no BEFORE UPDATE ON replica BEGIN SELECT RAISE(ABORT, 'full'); END;");
    m.layer.read_at(id, 0, 6).unwrap();
    assert!(m.verified_times()[&(o, lid(0))].is_some());
    m.set_policy(named(&[0]));
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    m.layer.flush_verified();
    sql("DROP TRIGGER no;");
    m.layer.flush_verified();
    assert_eq!(m.verified_times()[&(o, lid(0))], None);
}

/// 整个存储位置读不到、换了盘、本进程的资源不够，都说明不了这一份的好坏：核对时间留着。
#[test]
fn an_error_that_is_not_about_the_copy_keeps_its_time() {
    for error in [
        StorageError::Unavailable,
        StorageError::IdentityMismatch,
        StorageError::ProcessLimit("too many open files".into()),
    ] {
        let m = Multi::new(2, named(&[0, 1]));
        let (id, o) = one_object(&m);
        m.layer.check().unwrap();
        let before = m.verified_times()[&(o, lid(0))];
        m.controls[0].fail_object(o, Some(error.clone()));
        m.layer.read_at(id, 0, 6).unwrap();
        m.layer.check().unwrap();
        assert_eq!(m.verified_times()[&(o, lid(0))], before, "{error}");
    }
}

/// 从旧的元数据库恢复：里面的核对时间说的是那时候，之后文件可能没了、搬走了，一份都不能再算。
/// 恢复之后的检查记下的照常算，检查完接着调和不用再读。
#[test]
fn confirmations_from_before_a_recovery_do_not_count_after_it() {
    use crate::recovery::Origin;
    for origin in [Origin::Snapshot, Origin::Backup] {
        let m = Multi::new(2, named(&[0, 1]));
        let (id, o) = one_object(&m);
        m.layer.check().unwrap();
        m.controls[0].remove_directly(o);
        crate::recovery::begin(&m.meta, origin, None).unwrap();
        assert!(m.verified_times().values().all(|at| at.is_none()));
        // 用户不等检查查完，解除了保护。
        super::multi_location::hold_recovery(&m, false);
        m.set_policy(named(&[0]));
        assert_eq!(m.layer.reconcile().unwrap().removed, 0);
        assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    }
}

/// 时钟快过一阵子：那时记下的核对时间比现在还晚，不算数，之后核对过就换成真的；没有再核对的，等时钟
/// 走到那个时间也不能算刚核对过。
#[test]
fn a_time_from_a_clock_that_was_ahead_neither_sticks_nor_comes_true_later() {
    let ahead = |m: &Multi| {
        let real = m.clock.now();
        m.clock.advance(DAY * 10);
        m.layer.check().unwrap();
        m.clock.set(real);
        real
    };
    let m = Multi::new(2, named(&[0, 1]));
    let (_, o) = one_object(&m);
    let real = ahead(&m);
    m.layer.check().unwrap();
    assert_eq!(m.verified_times()[&(o, lid(0))], Some(real.0 as i64));

    let m = Multi::new(2, named(&[0, 1]));
    let (id, o) = one_object(&m);
    ahead(&m);
    m.layer.flush_verified();
    m.controls[0].remove_directly(o);
    m.clock.advance(DAY * 10);
    m.set_policy(named(&[0]));
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

/// 在等的看过一次就记着：情况不变不再一份份判断；变了马上重看。
#[test]
fn what_is_known_to_wait_is_judged_again_only_when_something_changed() {
    let judged = |m: &Multi| {
        let mut n = 0;
        let r = m.layer.evict_with(&mut |_, _| {
            n += 1;
            true
        });
        let r = r.unwrap();
        (r.evicted, r.waiting, n)
    };
    type Change = fn(&Multi, ObjectId, usize);
    // (变了什么，怎么变，之后淘汰几份、几份在等)
    let changes: [(&str, Change, (usize, usize)); 7] = [
        ("上线", |m, _, at| m.set_offline(at, false), (3, 0)),
        (
            "核对有效期",
            |m, _, _| check_valid_for::set(&m.meta, Some(2 * 24 * 3600 * 1000)).unwrap(),
            (0, 3),
        ),
        (
            "标签",
            |m, _, at| m.edit_location(at, |l| _ = l.tags.insert("x".into(), "y".into())),
            (0, 3),
        ),
        (
            "文件的策略",
            |m, _, _| m.layer.invalidate(&[BlobId([9; 16])]),
            (0, 3),
        ),
        (
            "过了一小时",
            |m, _, _| m.clock.advance(Duration::from_secs(3600)),
            (0, 3),
        ),
        (
            // 另一个存储位置上补了一份：只重看这一个 object，别的照旧。
            "一个 object 多了一份副本",
            |m, o, at| {
                let info = m.layer.object_info(o).unwrap().unwrap();
                let from = m.meta.with(|c| crate::data::replicas_of(c, o)).unwrap();
                let to = crate::data::Written::durable(lid(5 - at));
                let (size, sum) = (info.stored_size, info.checksum);
                assert!(
                    m.layer
                        .copy_replica(o, size, sum, &from.counted, to)
                        .unwrap()
                );
            },
            (1, 2),
        ),
        (
            "暂缓修复的变了",
            |m, _, _| _ = m.layer.check().unwrap(),
            (0, 3),
        ),
    ];
    for (what, change, want) in changes {
        let m = Multi::new(4, cached(false, true));
        // 都只有一份持久副本在同一个存储位置上。
        m.edit_location(3, |l| l.desired = DesiredState::ReadOnly);
        let objects: Vec<_> = (0..3).map(|_| one_object(&m).1).collect();
        m.layer.reconcile().unwrap();
        m.layer.flush_verified();
        m.edit_location(3, |l| l.desired = DesiredState::Enabled);
        m.clock.advance(Duration::from_secs(1000));
        m.set_offline(2, true);
        assert_eq!(judged(&m), (0, 3, 3), "{what}");
        for _ in 0..3 {
            m.clock.advance(Duration::from_secs(60));
            assert_eq!(judged(&m), (0, 3, 0), "{what}");
        }
        // 新到期的只看它自己。
        change(&m, objects[0], 2);
        let (evicted, waiting, n) = judged(&m);
        assert_eq!((evicted, waiting), want, "{what}");
        let again = if what.contains("一个 object") { 1 } else { 3 };
        assert_eq!(n, again, "{what}");
    }
}

/// 受保底份数保护的也一样；腾空间时也一样。
#[test]
fn protected_copies_and_eviction_for_space_are_not_judged_every_round_either() {
    let judged = |m: &Multi| {
        let mut n = 0;
        let r = m.layer.evict_with(&mut |_, _| {
            n += 1;
            true
        });
        (r.unwrap().waiting, n)
    };
    let (m, _, o) = expired_cache();
    let (durable, cache) = (durable_at(&m, o), *at(&m, o).iter().next().unwrap());
    m.set_offline(durable, true);
    m.edit_location(cache, |l| (l.free, l.reserve) = (Some(1), 40));
    // 到期的已经看过，腾空间时不再看。
    assert_eq!(judged(&m), (2, 1));
    assert_eq!(judged(&m), (2, 0));
    m.set_offline(durable, false);
    assert_eq!(judged(&m), (0, 1));

    // 只有缓存副本：受保护。
    let m = Multi::new(2, cached(false, true));
    one_object(&m);
    m.clock.advance(Duration::from_secs(1000));
    assert_eq!(judged(&m), (0, 1));
    assert_eq!(judged(&m), (0, 0));
}

/// 回报之后还在后台写的那份终于写成了：缓存副本不再受保护，下一轮就淘汰，不用等到忘掉以前的判断。
#[test]
fn a_copy_that_arrives_late_makes_eviction_look_again() {
    let mut p = cached(false, true);
    p.write.concurrent_copies = crate::placement::Count::N(1);
    let m = Multi::new(4, p);
    let slow = [2, 3].map(|i| m.controls[i].hold_until_dropped(Op::Put));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.layer.flush(id).unwrap();
    m.clock.advance(Duration::from_secs(1000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    drop(slow);
    m.layer.wait_background_writes();
    let o = *m.replicas().keys().next().unwrap();
    assert_eq!(at(&m, o).len(), 2);
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    assert_eq!(at(&m, o).len(), 1);
}

// ---- 别的副本读不出来：不一遍遍重读，要看得到 ----

fn evict(m: &Multi) -> (usize, usize, usize) {
    let before = gets(m);
    let r = m.layer.evict_with(&mut |_, _| true).unwrap();
    (r.evicted, r.waiting, gets(m) - before)
}

/// 确认不了的，读过一次就不再每一轮重读。
#[test]
fn what_cannot_be_confirmed_is_read_once_and_not_every_round() {
    // 两份都坏了。
    let (m, _, o) = expired_cache();
    check_valid_for::set(&m.meta, Some(0)).unwrap();
    for i in at(&m, o) {
        m.controls[i].overwrite_directly(o, b"garbage".to_vec());
    }
    assert_eq!(evict(&m), (0, 1, 2));
    // 只有一份读不出来。
    let (m2, _, o2) = expired_cache();
    let durable = durable_at(&m2, o2);
    let io = || Some(StorageError::Transient("I/O error".into()));
    m2.controls[durable].fail_object(o2, io());
    assert_eq!(evict(&m2), (0, 1, 1));
    // 每次都重读、要两份：好的那份也不再读。
    let two = |ids: &[usize]| {
        let mut p = named(ids);
        p.min_copies = MinCopies::of(2);
        p
    };
    let m3 = Multi::new(3, two(&[0, 1, 2]));
    let (_, o3) = one_object(&m3);
    check_valid_for::set(&m3.meta, Some(0)).unwrap();
    m3.controls[1].fail_object(o3, io());
    m3.set_policy(two(&[0, 1]));
    assert_eq!(m3.layer.reconcile().unwrap().waiting, 1);
    assert_eq!(gets(&m3), 2);
    for _ in 0..20 {
        for m in [&m, &m2] {
            m.clock.advance(Duration::from_secs(60));
            assert_eq!(evict(m), (0, 1, 0));
        }
        m3.clock.advance(Duration::from_secs(60));
        assert_eq!(m3.layer.reconcile().unwrap().waiting, 1);
        assert_eq!(gets(&m3), 2);
    }
    for (m, o, at) in [(&m2, o2, durable), (&m3, o3, 1)] {
        let shown = m.layer.unconfirmed().unwrap();
        assert_eq!((shown.objects, shown.bytes), (1, 6));
        assert_eq!(shown.at, BTreeMap::from([(lid(at), 1)]), "{o:?}");
        assert_eq!(m.layer.waits().unwrap(), Waits::default());
    }
    assert_eq!(m.layer.unconfirmed().unwrap().at.len(), 2);
}

/// 依据变了、过了一小时、用户自己检查过，就再试。
#[test]
fn an_unreadable_copy_is_tried_again_when_something_changed() {
    type Change = fn(&Multi, ObjectId, usize);
    let changes: [(&str, Change); 5] = [
        ("过了一小时", |m, _, _| {
            m.clock.advance(Duration::from_secs(3600))
        }),
        ("重新上线", |m, _, at| {
            m.set_offline(at, true);
            assert_eq!(evict(m).2, 0);
            m.set_offline(at, false);
        }),
        ("副本要求变了", |m, _, _| {
            let mut p = cached(false, true);
            p.min_copies = MinCopies::of(1).counted_by("disk");
            m.set_policy(p);
        }),
        ("用户检查过，读出来是好的", |m, _, _| {
            m.layer.check().unwrap();
        }),
        ("副本记录变了", |m, o, _| {
            exec(
                &m.meta,
                "UPDATE replica SET fallback=1 WHERE object_id=?1 AND ?2 NOT NULL AND expire_at NOT NULL",
                o,
            );
            m.layer.replicas_changed(o);
        }),
    ];
    for (what, change) in changes {
        let (m, _, o) = expired_cache();
        let durable = durable_at(&m, o);
        let io = StorageError::Transient("I/O error".into());
        m.controls[durable].fail_object(o, Some(io));
        assert_eq!(evict(&m), (0, 1, 1));
        assert_eq!(evict(&m), (0, 1, 0));
        // 好了，但是没有人告诉我们：先不读。
        m.controls[durable].fail_object(o, None);
        assert_eq!(evict(&m), (0, 1, 0));
        change(&m, o, durable);
        assert_eq!(evict(&m).0, 1, "{what}");
        assert_eq!(m.layer.unconfirmed().unwrap(), Default::default(), "{what}");
    }
}

/// 每分钟淘汰一次，说出第几分钟淘汰掉了，和这期间读了几次。
fn minutes_until_evicted(m: &Multi, most: u64) -> (u64, usize) {
    let mut reads = 0;
    for minute in 1..=most {
        m.clock.advance(Duration::from_secs(60));
        let (evicted, waiting, read) = evict(m);
        reads += read;
        if evicted == 1 {
            return (minute, reads);
        }
        assert_eq!(waiting, 1);
        assert_eq!(m.layer.unconfirmed().unwrap().objects, 1, "{minute}");
    }
    panic!("一直没有淘汰，读了 {reads} 次");
}

/// 一时读不出来的一小时后再试，不会因为记着“在等”又多等；丢了、坏了的不会自己好，一天后再试。
#[test]
fn an_error_is_tried_again_after_an_hour_a_broken_copy_after_a_day() {
    let hour = 60;
    let io = || Some(StorageError::Transient("I/O error".into()));
    let (m, _, o) = expired_cache();
    let durable = durable_at(&m, o);
    m.controls[durable].fail_object(o, io());
    assert_eq!(evict(&m), (0, 1, 1));
    // 过了一小时还是读不出来，再等一小时。
    for minute in 1..=hour + 10 {
        m.clock.advance(Duration::from_secs(60));
        assert_eq!(evict(&m), (0, 1, usize::from(minute == hour)), "{minute}");
        assert_eq!(m.layer.unconfirmed().unwrap().objects, 1);
    }
    m.controls[durable].fail_object(o, None);
    assert_eq!(minutes_until_evicted(&m, 3 * hour), (hour - 10, 1));

    type Spoil = fn(&Multi, usize, ObjectId);
    let spoils: [Spoil; 2] = [
        |m, i, o| assert!(m.controls[i].remove_directly(o)),
        |m, i, o| m.controls[i].overwrite_directly(o, b"garbage".to_vec()),
    ];
    for spoil in spoils {
        let (m, _, o) = expired_cache();
        let durable = durable_at(&m, o);
        spoil(&m, durable, o);
        assert_eq!(evict(&m).1, 1);
        // 没有人修，文件自己回来了（例如用户放回去的）。
        m.controls[durable].overwrite_directly(o, b"abcdef".to_vec());
        let (minutes, reads) = minutes_until_evicted(&m, 26 * hour);
        assert!((24 * hour..=25 * hour).contains(&minutes), "{minutes}");
        assert_eq!(reads, 1);
    }
}

/// 几份读不出来的各记各的时间：一份出错、一份坏了，一小时后只再读出错的那份。
#[test]
fn each_unreadable_copy_has_its_own_time_to_be_tried_again() {
    let m = Multi::new(3, named(&[0, 1, 2]));
    let (_, o) = one_object(&m);
    m.set_policy(named(&[0, 1]));
    m.controls[0].overwrite_directly(o, b"garbage".to_vec());
    m.controls[1].fail_object(o, Some(StorageError::Transient("I/O error".into())));
    let reads = || [0, 1].map(|i| m.controls[i].gets());
    for _ in 0..3 {
        assert_eq!(m.layer.reconcile().unwrap().removed, 0);
        assert_eq!(reads(), [1, 1]);
    }
    for hour in 1..=24 {
        m.clock.advance(Duration::from_secs(3600));
        assert_eq!(m.layer.reconcile().unwrap().removed, 0);
        // 满一天：先读坏了的那份，还是坏的，这一轮就到此为止。
        let want = if hour < 24 { [1, 1 + hour] } else { [2, 24] };
        assert_eq!(reads(), want);
    }
    assert_eq!(at(&m, o).len(), 3);
}

/// 从设备上读不出来的，用户从系统缓存里读到了也不算确认过。
#[test]
fn a_read_by_the_user_does_not_confirm_what_the_device_could_not_give() {
    let (m, id, o) = expired_cache();
    let durable = durable_at(&m, o);
    let io = StorageError::Transient("I/O error".into());
    m.controls[durable].fail_object(o, Some(io));
    assert_eq!(evict(&m), (0, 1, 1));
    m.layer.note_verified(o, lid(durable));
    assert_eq!(evict(&m), (0, 1, 0));
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

/// 记的个数有上限：记满之后又读出问题的存储位置，腾出地方之前不为确认去读它；别的照常。
#[test]
fn a_disk_with_too_many_unreadable_copies_is_left_alone() {
    let m = Multi::new(3, named(&[0, 1]));
    let objects: Vec<_> = (0..30).map(|_| one_object(&m).1).collect();
    m.set_policy(named(&[0]));
    for o in &objects {
        m.controls[0].fail_object(*o, Some(StorageError::Transient("x".into())));
    }
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    let first = gets(&m);
    assert_eq!(first, 21);
    for _ in 0..3 {
        assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    }
    assert_eq!(gets(&m), first);
    let shown = m.layer.unconfirmed().unwrap();
    assert_eq!((shown.objects, shown.at[&lid(0)]), (20, 20));
    assert_eq!(shown.too_many, BTreeSet::from([lid(0)]));
    // 换了好盘，重新上线。
    for o in &objects {
        m.controls[0].fail_object(*o, None);
    }
    m.set_offline(0, true);
    m.layer.reconcile().unwrap();
    m.set_offline(0, false);
    assert_eq!(m.layer.reconcile().unwrap().removed, 30);
    assert_eq!(m.layer.unconfirmed().unwrap(), Default::default());
}

/// 复制时的来源可能还在系统缓存里，盘上的其实坏了：不能凭它算确认过，删掉别的好的。
#[test]
fn what_was_copied_from_the_system_cache_does_not_count_as_confirmed() {
    let spoiled = |m: &Multi, o, i: usize| {
        m.controls[i].keep_cached(o);
        m.controls[i].overwrite_directly(o, b"garbage".to_vec());
    };
    // 调和的复制：从 0 复制到 2，1 上的多余。
    let two = |ids: &[usize]| {
        let mut p = named(ids);
        p.min_copies = MinCopies::of(2);
        p
    };
    let m = Multi::new(3, two(&[0, 1]));
    let (_, o) = one_object(&m);
    spoiled(&m, o, 0);
    m.set_policy(two(&[0, 2]));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed), (1, 0), "{r:?}");
    assert!(at(&m, o).contains(&1));
    // 建读缓存：数据多半刚被用户读过，照常从缓存里读，只是不算确认过。
    let m = Multi::new(4, cached(true, false));
    let (id, o) = one_object(&m);
    let durable = durable_at(&m, o);
    spoiled(&m, o, durable);
    m.layer.read_at(id, 0, 6).unwrap();
    assert_eq!(m.layer.run_cache_jobs(10), 1);
    m.layer.flush_verified();
    assert_eq!(m.verified_times()[&(o, lid(durable))], None);
}

/// 用户的读取从系统缓存里拿到了原来的内容，盘上的早就坏了：不能凭它删掉另一份好的，恢复之后的检查也
/// 不能凭它不读这一份。盘上真的好着的，用户读过也不算：分不出内容是从哪里来的。
#[test]
fn what_the_user_read_does_not_count_as_confirmed() {
    let (m, id, o) = lowered(|m, o| {
        m.controls[0].keep_cached(o);
        m.controls[0].overwrite_directly(o, b"garbage".to_vec());
    });
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.controls[0].gets(), 1);
    m.layer.flush_verified();
    assert_eq!(m.verified_times()[&(o, lid(0))], None);
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    assert_eq!(at(&m, o), BTreeSet::from([0, 1]));
    m.layer.recheck_suspects_with(&mut |_, _| true).unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");

    let m = Multi::new(2, named(&[0, 1]));
    let (id, o) = one_object(&m);
    crate::recovery::begin(&m.meta, crate::recovery::Origin::Snapshot, None).unwrap();
    m.controls[0].keep_cached(o);
    m.controls[0].overwrite_directly(o, b"garbage".to_vec());
    m.clock.advance(Duration::from_secs(1));
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    m.clock.advance(Duration::from_secs(1));
    let r = m.layer.check_after_recovery_with(&mut |_, _| true).unwrap();
    assert_eq!((r.earlier, r.good, r.corrupt.len()), (0, 1, 1), "{r:?}");
}

/// 内容留在内存缓存里，盘上的坏了：用户还读得到，但删别的副本之前要从设备上读，好的那份不删。取的时候
/// 读出坏的照样清空核对时间；从内存里读到、放进内存都不算核对过。
#[test]
fn what_is_kept_in_memory_neither_confirms_nor_hides_a_broken_copy() {
    let mut m = Multi::new(2, named(&[0, 1]));
    m.layer.set_memory_cache(1 << 20);
    let (id, o) = one_object(&m);
    let read = |m: &Multi| m.layer.read_at(id, 0, 6).unwrap();
    assert_eq!(read(&m), b"abcdef");
    m.controls[0].overwrite_directly(o, b"garbage".to_vec());
    let before = gets(&m);
    assert_eq!(read(&m), b"abcdef");
    assert_eq!(gets(&m), before, "从内存里读到的");
    m.layer.flush_verified();
    assert!(m.verified_times().values().all(|at| at.is_none()));

    m.set_policy(named(&[0]));
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    assert_eq!(at(&m, o), BTreeSet::from([0, 1]));
    assert!(m.layer.has_suspects());
    m.layer.recheck_suspects_with(&mut |_, _| true).unwrap();
    m.reclaim_everything();
    m.layer.reconcile().unwrap();
    m.clock.advance(Duration::from_secs(60));
    m.layer.release_idle_memory();
    assert_eq!(read(&m), b"abcdef");

    // 隔着缓存取的时候读出坏的：照样记下。
    let mut m = Multi::new(2, named(&[0, 1]));
    m.layer.set_memory_cache(1 << 20);
    let (id, o) = one_object(&m);
    m.layer.check().unwrap();
    m.controls[0].overwrite_directly(o, b"garbage".to_vec());
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.verified_times()[&(o, lid(0))], None);
    assert!(m.verified_times()[&(o, lid(1))].is_some());
}

/// 处理同一个 object 的途中，刚读过是好的那份又被别处读出了问题：不再算数。
#[test]
fn a_failure_noted_while_an_object_is_handled_counts_at_once() {
    let m = Multi::new(3, named(&[0, 1, 2]));
    let (_, o) = one_object(&m);
    m.set_policy(named(&[0]));
    *m.layer.after_confirm.lock().unwrap() = Some(Box::new(move |layer| {
        layer.note_failed(o, lid(0));
    }));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.removed, r.waiting), (1, 1), "{r:?}");
    assert_eq!(at(&m, o).len(), 2);
}

/// 以前在这里的那份核对过，删掉之后又复制回来的是另一份，没有核对过。
#[test]
fn a_new_copy_does_not_inherit_what_was_noted_about_the_old_one() {
    let (m, _, o) = lowered(|_, _| {});
    m.layer.note_verified(o, lid(1));
    m.layer.reconcile().unwrap();
    m.reclaim_everything();
    m.layer.note_verified(o, lid(1));
    m.set_policy(named(&[0, 1]));
    assert_eq!(m.layer.reconcile().unwrap().copied, 1);
    m.layer.flush_verified();
    assert_eq!(m.verified_times()[&(o, lid(1))], None);
}

/// 缓存副本在 0，持久副本在 2（写回缓存），缓存副本已经过期。
fn expired_cache() -> (Multi, BlobId, ObjectId) {
    let m = Multi::new(4, cached(false, true));
    let (id, o) = one_object(&m);
    m.layer.reconcile().unwrap();
    m.layer.flush_verified();
    assert_eq!(at(&m, o).len(), 2);
    m.clock.advance(Duration::from_secs(1000));
    (m, id, o)
}

/// `o` 的持久副本在哪里（disk=b 的 2 或 3）。
fn durable_at(m: &Multi, o: ObjectId) -> usize {
    at(m, o).into_iter().find(|i| *i >= 2).unwrap()
}

#[test]
fn an_expired_cache_copy_stays_when_the_durable_one_is_gone() {
    let (m, id, o) = expired_cache();
    let durable = durable_at(&m, o);
    assert!(m.controls[durable].remove_directly(o));
    let r = m.layer.evict_with(&mut |_, _| true).unwrap();
    assert_eq!((r.evicted, r.waiting), (0, 1));
    m.layer.recheck_suspects_with(&mut |_, _| true).unwrap();
    assert_eq!(m.quarantined().len(), 1);
    // 隔离之后它受保护；调和在另一个存储位置补上之后才淘汰。
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    assert_eq!(m.layer.reconcile().unwrap().copied, 1);
    assert_eq!(m.layer.evict_expired().unwrap(), 1);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn an_offline_copy_counts_only_when_confirmed_within_the_window() {
    // 从来没有核对过：等它上线，期间一份也不读。
    let (m, _, o) = expired_cache();
    let durable = durable_at(&m, o);
    m.set_offline(durable, true);
    let before = gets(&m);
    for _ in 0..5 {
        let r = m.layer.evict_with(&mut |_, _| true).unwrap();
        assert_eq!((r.evicted, r.waiting), (0, 1));
        assert!(r.message().contains("1 份先不淘汰"), "{}", r.message());
        assert!(!r.message().contains("腾出空间"));
    }
    assert_eq!(gets(&m), before);
    // 上线之后自己接着做。
    m.set_offline(durable, false);
    assert_eq!(m.layer.evict_expired().unwrap(), 1);

    // 一小时前核对过，之后离线：算。
    let (m, _, o) = expired_cache();
    let durable = durable_at(&m, o);
    m.layer.check().unwrap();
    m.clock.advance(Duration::from_secs(3600));
    m.set_offline(durable, true);
    assert_eq!(m.layer.evict_expired().unwrap(), 1);

    // 核对有效期是 0：读不到的不算。
    let (m, _, o) = expired_cache();
    let durable = durable_at(&m, o);
    check_valid_for::set(&m.meta, Some(0)).unwrap();
    m.layer.check().unwrap();
    m.clock.advance(Duration::from_secs(1));
    m.set_offline(durable, true);
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
}

#[test]
fn a_surplus_copy_waits_for_the_offline_ones_it_depends_on_without_reading() {
    // 0 要留着，但保底两份：1 上的多余的那份去掉之后要靠 0 和离线的 2。
    let mut p = named(&[0]);
    p.min_copies = MinCopies::of(2);
    let m = Multi::new(3, named(&[0, 1, 2]));
    let (_, o) = one_object(&m);
    m.set_policy(p);
    m.set_offline(2, true);
    let before = gets(&m);
    for _ in 0..3 {
        let r = m.layer.reconcile().unwrap();
        // 2 上的那份多余，去掉它只要确认在线的两份。
        assert!(r.removed <= 1);
    }
    let after_first = at(&m, o);
    assert!(after_first.contains(&0) && after_first.contains(&1));
    assert!(gets(&m) - before <= 2);
}

#[test]
fn min_copies_of_two_reads_two_and_gives_up_when_one_is_bad() {
    let min2 = |ids: &[usize]| {
        let mut p = named(ids);
        p.min_copies = MinCopies::of(2);
        p
    };
    let m = Multi::new(3, min2(&[0, 1, 2]));
    let (_, o) = one_object(&m);
    m.set_policy(min2(&[0, 1]));
    assert_eq!(m.layer.reconcile().unwrap().removed, 1);
    assert_eq!(at(&m, o), BTreeSet::from([0, 1]));
    assert_eq!(gets(&m), 2);

    let m = Multi::new(3, min2(&[0, 1, 2]));
    let (_, o) = one_object(&m);
    m.set_policy(min2(&[0, 1]));
    m.controls[1].remove_directly(o);
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    assert_eq!(at(&m, o), BTreeSet::from([0, 1, 2]));
}

/// 同一个计数组里的读一份就够：再读也不多算一份。
#[test]
fn only_copies_that_add_to_the_count_are_read() {
    let mut p = copies(4);
    p.min_copies = MinCopies::of(2).counted_by("disk");
    let m = Multi::new(4, p);
    let (_, o) = one_object(&m);
    let mut p = named(&[1, 2, 3]);
    p.min_copies = MinCopies::of(2).counted_by("disk");
    m.set_policy(p);
    assert_eq!(m.layer.reconcile().unwrap().removed, 1);
    assert_eq!(at(&m, o), BTreeSet::from([1, 2, 3]));
    assert_eq!(gets(&m), 2);
}

#[test]
fn local_copies_are_read_before_those_over_the_network() {
    let m = Multi::new(3, named(&[0, 1, 2]));
    one_object(&m);
    m.controls[0].set_network(true);
    m.set_policy(named(&[0, 1]));
    assert_eq!(m.layer.reconcile().unwrap().removed, 1);
    assert_eq!((m.controls[0].gets(), m.controls[1].gets()), (0, 1));
}

/// 用户读也先读不在网络上的，网络上的是缓存副本也一样；只剩网络上的在线时照样读它。
#[test]
fn the_user_reads_local_copies_before_those_over_the_network() {
    let m = Multi::new(4, cached(false, true));
    let (id, o) = one_object(&m);
    m.layer.reconcile().unwrap();
    let durable = durable_at(&m, o);
    let cache = at(&m, o).into_iter().find(|i| *i != durable).unwrap();
    m.controls[cache].set_network(true);
    let reads = || [durable, cache].map(|i| m.controls[i].gets());
    let before = reads();
    m.layer.read_at(id, 0, 6).unwrap();
    assert_eq!(reads(), [before[0] + 1, before[1]]);
    m.set_offline(durable, true);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(reads(), [before[0] + 1, before[1] + 1]);
}

/// 只是先后：复制的来源、有坏的时找另一份好的，都先读本地的；只剩网络上的能确认时照样读它。
#[test]
fn the_network_is_read_last_but_read_when_nothing_else_will_do() {
    let networked = |ids: &[usize]| {
        let m = Multi::new(4, named(ids));
        let (_, o) = one_object(&m);
        m.controls[0].set_network(true);
        (m, o)
    };
    let (m, _) = networked(&[0, 1]);
    m.set_policy(named(&[0, 1, 2]));
    assert_eq!(m.layer.reconcile().unwrap().copied, 1);
    assert_eq!((m.controls[0].gets(), m.controls[1].gets()), (0, 1));

    // 1 上的坏了，另外找一份好的：2 上的就够，不读网络上的。
    let (m, o) = networked(&[0, 1, 2, 3]);
    m.controls[1].overwrite_directly(o, b"garbage".to_vec());
    m.set_policy(named(&[0, 1, 2]));
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    assert!(m.layer.has_suspects());
    assert_eq!(
        m.controls.iter().map(|c| c.gets()).collect::<Vec<_>>(),
        [0, 1, 1, 0]
    );

    let (m, o) = networked(&[0, 1]);
    m.set_policy(named(&[0]));
    assert_eq!(m.layer.reconcile().unwrap().removed, 1);
    assert_eq!(at(&m, o), BTreeSet::from([0]));
    assert_eq!(m.controls[0].gets(), 1);
}

/// 搬走一份：来源为复制读一次，写下的那份读回来确认一次；核对有效期是 0 也不多读。
#[test]
fn moving_a_copy_reads_the_source_and_the_new_copy_once_each() {
    let m = Multi::new(2, named(&[0]));
    let (_, o) = one_object(&m);
    check_valid_for::set(&m.meta, Some(0)).unwrap();
    m.set_policy(named(&[1]));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed), (1, 1));
    assert_eq!(at(&m, o), BTreeSet::from([1]));
    assert_eq!((m.controls[0].gets(), m.controls[1].gets()), (1, 1));
}

/// 一次要删几份：先读过的后面接着用。
#[test]
fn what_was_read_for_one_removal_serves_the_next() {
    let m = Multi::new(4, copies(4));
    let (_, o) = one_object(&m);
    check_valid_for::set(&m.meta, Some(0)).unwrap();
    m.set_policy(named(&[3]));
    assert_eq!(m.layer.reconcile().unwrap().removed, 3);
    assert_eq!(at(&m, o), BTreeSet::from([3]));
    // 先读过的那几份后来也被删了，所以可能读不止一份，但每份最多一次。
    assert!(m.controls.iter().all(|c| c.gets() <= 1));
}

/// 确认之后、删之前变了：确认过的那份被隔离、被别处删掉、所在的存储位置离线或下线，都不删。
#[test]
fn a_change_between_confirming_and_deleting_stops_the_deletion() {
    let changes: [fn(&Multi, ObjectId); 5] = [
        |m, o| m.quarantine(o, lid(0), QuarantineReason::Corrupt),
        |m, o| {
            exec(
                &m.meta,
                "DELETE FROM replica WHERE object_id=?1 AND location_id=?2",
                o,
            )
        },
        |m, o| {
            exec(
                &m.meta,
                "INSERT INTO repair_held VALUES(?1, ?2, 'corrupt', 0)",
                o,
            )
        },
        |m, _| m.set_offline(0, true),
        |m, o| {
            exec(
                &m.meta,
                "UPDATE location SET desired='offline' WHERE location_id=?2 AND ?1 NOT NULL",
                o,
            )
        },
    ];
    for (n, change) in changes.into_iter().enumerate() {
        let (m, _, o) = lowered(|_, _| {});
        let m = std::sync::Arc::new(m);
        let weak = std::sync::Arc::downgrade(&m);
        let once = std::sync::atomic::AtomicBool::new(false);
        *m.layer.after_confirm.lock().unwrap() = Some(Box::new(move |_| {
            if !once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                change(&weak.upgrade().unwrap(), o);
            }
        }));
        let r = m.layer.reconcile().unwrap();
        assert_eq!(r.removed, 0, "第 {n} 种");
        assert!(at(&m, o).contains(&1), "第 {n} 种");
        *m.layer.after_confirm.lock().unwrap() = None;
    }
}

/// 确认之后、删记录之前，别处（用户的读取、检查）读出靠着的那份坏了：不能再删。不管这个结果是还记在
/// 内存里，还是已经写回去了。
#[test]
fn a_failure_noted_between_confirming_and_deleting_stops_the_deletion() {
    for written_back in [false, true] {
        let spoil = |m: Multi, id: BlobId, o: ObjectId, relied: usize| {
            let m = std::sync::Arc::new(m);
            let weak = std::sync::Arc::downgrade(&m);
            *m.layer.after_confirm.lock().unwrap() = Some(Box::new(move |layer| {
                let m = weak.upgrade().unwrap();
                m.controls[relied].overwrite_directly(o, b"garbage".to_vec());
                let _ = layer.read_at(id, 0, 6);
                if written_back {
                    layer.flush_verified();
                }
            }));
            m
        };
        let (m, id, o) = lowered(|_, _| {});
        let m = spoil(m, id, o, 0);
        let r = m.layer.reconcile().unwrap();
        assert_eq!((r.removed, r.waiting), (0, 1), "{written_back}");
        assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
        *m.layer.after_confirm.lock().unwrap() = None;

        // 淘汰也一样。缓存副本读起来在先：让它这一次读不出来，用户才读到持久的那份。
        let (m, id, o) = expired_cache();
        let durable = durable_at(&m, o);
        let cache = at(&m, o).into_iter().find(|i| *i != durable).unwrap();
        // 确认读的是持久的那份，不碰缓存副本。
        let busy = StorageError::Transient("x".into());
        m.controls[cache].fail_next(Op::Get, busy, 1);
        let m = spoil(m, id, o, durable);
        let r = m.layer.evict_with(&mut |_, _| true).unwrap();
        assert_eq!((r.evicted, r.waiting), (0, 1), "{written_back}");
        assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
        *m.layer.after_confirm.lock().unwrap() = None;
    }
}

/// 用户说了不等的那个存储位置上的，本来就不经核对：读出过问题也算数。
#[test]
fn a_failure_noted_about_the_location_not_waited_for_changes_nothing() {
    let (m, _, o) = expired_cache();
    let durable = durable_at(&m, o);
    m.set_offline(durable, true);
    let what = delete_waiting(&m.layer.waits().unwrap(), durable, true, true);
    let l = lid(durable);
    *m.layer.after_confirm.lock().unwrap() = Some(Box::new(move |x| x.note_failed(o, l)));
    let r = m
        .layer
        .delete_waiting_with(&what, &mut |_, _| true)
        .unwrap();
    assert_eq!((r.cache.0, r.kept), (1, 0));
}

/// 淘汰很久才做完：开始时该删的理由，轮到这一份时可能已经没有了。
#[test]
fn a_reason_that_goes_away_during_a_long_eviction_saves_the_rest() {
    type Edit = fn(&Multi);
    // 缓存副本在 0（没有到期），持久副本在 2；轮到第二个 object 之前、和第二个核对完要删之前改。
    let by_disk = {
        let mut p = cached(false, true);
        p.min_copies = MinCopies::of(2).counted_by("disk");
        p.durable_requirement[0].count = crate::placement::Count::All;
        p
    };
    let drain: Edit = |m| m.edit_location(0, |l| l.desired = DesiredState::Drained);
    let expire: Edit = |m| m.clock.advance(Duration::from_secs(1000));
    let fill: Edit = |m| m.edit_location(0, |l| (l.free, l.reserve) = (Some(1), 40));
    let cases: [(&str, Policy, Edit, Edit); 4] = [
        ("取消排空", cached(false, true), drain, |m| {
            m.edit_location(0, |l| l.desired = DesiredState::Enabled)
        }),
        ("有空间了", cached(false, true), fill, |m| {
            m.edit_location(0, |l| l.free = Some(1000))
        }),
        ("策略要的多了", cached(false, true), expire, |m| {
            let mut p = cached(false, true);
            p.min_copies = MinCopies::of(2);
            m.set_policy(p);
        }),
        // 2 和 3 原来算两份，改了标签就只算一份了。
        ("改了标签", by_disk, expire, |m| {
            m.edit_location(3, |l| _ = l.tags.insert("disk".into(), "b".into()))
        }),
    ];
    for (what, policy, start, change) in cases {
        for in_the_middle in [false, true] {
            let m = std::sync::Arc::new(Multi::new(4, policy.clone()));
            m.edit_location(1, |l| l.desired = DesiredState::ReadOnly);
            if what == "改了标签" {
                m.edit_location(3, |l| _ = l.tags.remove("disk"));
                let mut p = policy.clone();
                p.durable_requirement = named(&[2, 3]).durable_requirement;
                m.set_policy(p);
            }
            for _ in 0..3 {
                one_object(&m);
            }
            m.layer.reconcile().unwrap();
            m.layer.flush_verified();
            start(&m);
            let weak = std::sync::Arc::downgrade(&m);
            let seen = std::sync::atomic::AtomicUsize::new(0);
            *m.layer.after_confirm.lock().unwrap() = Some(Box::new(move |_| {
                let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if in_the_middle && n == 1 {
                    change(&weak.upgrade().unwrap());
                }
            }));
            let mut step = 0;
            let r = m.layer.evict_with(&mut |_, _| {
                if !in_the_middle && step == 1 {
                    change(&m);
                }
                step += 1;
                true
            });
            let r = r.unwrap();
            assert_eq!(r.evicted, 1, "{what} {in_the_middle} {r:?}");
            *m.layer.after_confirm.lock().unwrap() = None;
        }
    }
}

/// 调和核对的时候策略、存储位置变了：按原来的规划要删的不删，下一轮按新的来。
#[test]
fn a_surplus_copy_stays_when_the_policy_or_a_location_changes_meanwhile() {
    let changes: [fn(&Multi); 3] = [
        |m| m.set_policy(named(&[0, 1])),
        |m| m.edit_location(0, |l| l.desired = DesiredState::Drained),
        |m| m.edit_location(0, |l| _ = l.tags.insert("disk".into(), "b".into())),
    ];
    for (n, change) in changes.into_iter().enumerate() {
        let (m, _, o) = lowered(|_, _| {});
        let m = std::sync::Arc::new(m);
        let weak = std::sync::Arc::downgrade(&m);
        *m.layer.after_confirm.lock().unwrap() =
            Some(Box::new(move |_| change(&weak.upgrade().unwrap())));
        assert_eq!(m.layer.reconcile().unwrap().removed, 0, "第 {n} 种");
        assert_eq!(at(&m, o).len(), 2, "第 {n} 种");
        *m.layer.after_confirm.lock().unwrap() = None;
    }
}

fn exec(meta: &Meta, sql: &str, o: ObjectId) {
    meta.with(|c| {
        c.execute(sql, rusqlite::params![o.0.as_slice(), lid(0).0.as_slice()])?;
        Ok(())
    })
    .unwrap();
}

/// 盘被换掉了、还没有发现：最近核对过的也不算。
#[test]
fn a_recent_confirmation_does_not_vouch_for_a_swapped_disk() {
    let (m, _, o) = lowered(|_, _| {});
    m.controls[0].swap_identity(Some(lid(0)));
    m.layer.store_of(lid(0)).unwrap().identity().unwrap();
    m.layer.check().unwrap();
    m.controls[0].swap_identity(Some(lid(7)));
    m.layer.reconcile().unwrap();
    assert_eq!(at(&m, o), BTreeSet::from([0, 1]));
    m.controls[0].swap_identity(Some(lid(0)));
}

#[test]
fn eviction_for_space_obeys_the_same_rule() {
    let hit = |m: &Multi| {
        m.edit_location(0, |l| (l.free, l.reserve) = (Some(1), 40));
        m.edit_location(1, |l| (l.free, l.reserve) = (Some(1), 40));
    };
    // 没过期，持久副本好好的：腾得出来。
    let m = Multi::new(4, cached(false, true));
    let (_, o) = one_object(&m);
    m.layer.reconcile().unwrap();
    hit(&m);
    let r = m.layer.evict_with(&mut |_, _| true).unwrap();
    assert_eq!((r.evicted, r.for_space, r.waiting), (1, 1, 0));
    assert_eq!(at(&m, o), BTreeSet::from([durable_at(&m, o)]));

    // 持久副本离线：不腾，也不读。
    let m = Multi::new(4, cached(false, true));
    let (id, o) = one_object(&m);
    m.layer.reconcile().unwrap();
    hit(&m);
    let durable = durable_at(&m, o);
    m.set_offline(durable, true);
    let before = gets(&m);
    let r = m.layer.evict_with(&mut |_, _| true).unwrap();
    assert_eq!((r.evicted, r.waiting), (0, 1));
    assert_eq!(gets(&m), before);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");

    // 持久副本没了：不腾。
    let m = Multi::new(4, cached(false, true));
    let (_, o) = one_object(&m);
    m.layer.reconcile().unwrap();
    hit(&m);
    m.controls[durable_at(&m, o)].remove_directly(o);
    let r = m.layer.evict_with(&mut |_, _| true).unwrap();
    assert_eq!((r.evicted, r.waiting), (0, 1));
}

#[test]
fn draining_confirms_what_it_leaves_behind() {
    let m = Multi::new(2, copies(1));
    m.edit_location(1, |l| l.desired = DesiredState::ReadOnly);
    let (id, o) = one_object(&m);
    assert_eq!(at(&m, o), BTreeSet::from([0]));
    m.edit_location(1, |l| l.desired = DesiredState::Enabled);
    m.edit_location(0, |l| l.desired = DesiredState::Drained);
    // 复制过去的那份读不回来：不删原来的。
    m.controls[1].fail_next(Op::Get, StorageError::Transient("x".into()), 1);
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.removed, r.waiting), (1, 0, 1));
    assert_eq!(at(&m, o), BTreeSet::from([0, 1]));
    // 一天之后再试。
    assert_eq!(m.layer.reconcile().unwrap().removed, 0);
    m.clock.advance(DAY);
    assert_eq!(m.layer.reconcile().unwrap().removed, 1);
    assert_eq!(at(&m, o), BTreeSet::from([1]));
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn cancelling_stops_between_objects_and_the_rest_is_done_next_time() {
    let m = Multi::new(2, named(&[0, 1]));
    for _ in 0..4 {
        one_object(&m);
    }
    m.set_policy(named(&[0]));
    let r = m.layer.reconcile_with(&mut |done, _| done < 2).unwrap();
    assert!(r.cancelled);
    assert_eq!((r.removed, gets(&m)), (2, 2));
    assert_eq!(m.layer.reconcile().unwrap().removed, 2);
    assert_eq!(gets(&m), 4);
}

/// 用户删除被隔离的副本：另外一份好的记录都没有时，那份是最后的指望，不删。
#[test]
fn a_quarantined_copy_that_is_the_last_hope_is_not_deleted() {
    let m = Multi::new(2, copies(2));
    let (_, o) = one_object(&m);
    m.controls[0].overwrite_directly(o, b"garbage".to_vec());
    m.layer.check().unwrap();
    assert_eq!(m.quarantined().len(), 1);
    // 好的那份之后也被确认丢失。
    m.controls[1].remove_directly(o);
    m.meta
        .with(|c| {
            c.execute(
                "INSERT INTO repair_held VALUES(?1, ?2, 'confirmed', 0)",
                rusqlite::params![o.0.as_slice(), lid(1).0.as_slice()],
            )?;
            Ok(())
        })
        .unwrap();
    let all = QuarantineSelection::All {
        location: None,
        until: None,
    };
    let done = m.layer.delete_quarantined(&all).unwrap();
    assert_eq!((done.count, done.kept), (0, 1));
    assert_eq!(m.quarantined().len(), 1);
}

// ---- 等待确认的副本：汇总，不等了直接删 ----

use crate::data::{DeleteWaiting, Waits};

fn delete_waiting(w: &Waits, at: usize, cache: bool, surplus: bool) -> DeleteWaiting {
    DeleteWaiting {
        location: lid(at),
        cache,
        surplus,
        confirm: w.at[&lid(at)].batch.confirm(cache, surplus),
    }
}

#[test]
fn nothing_waits_while_every_location_is_online() {
    let (m, _, _) = expired_cache();
    assert_eq!(m.layer.waits().unwrap(), Waits::default());
}

#[test]
fn waiting_cache_copies_are_listed_under_the_location_they_wait_for() {
    let (m, id, o) = expired_cache();
    let (durable, cache) = (durable_at(&m, o), *at(&m, o).iter().next().unwrap());
    m.set_offline(durable, true);
    let before = gets(&m);
    let w = m.layer.waits().unwrap();
    assert_eq!(gets(&m), before, "列出来不读副本");
    assert_eq!(w.at.keys().copied().collect::<Vec<_>>(), [lid(durable)]);
    let at = &w.at[&lid(durable)];
    assert_eq!((at.cache, at.surplus), ((1, 6), (0, 0)));
    assert_eq!(at.on, BTreeMap::from([(lid(cache), (1, 6))]));
    assert_eq!((at.files, &at.listed), (1, &vec![id]));
    assert_eq!((at.batch.cache, at.batch.only_there), ((1, 6), [1, 0, 1]));
    assert!(w.short.is_empty());
    // 正好和淘汰说的一样。
    assert_eq!(m.layer.evict_with(&mut |_, _| true).unwrap().waiting, 1);
    // 最近核对过就不用等。
    m.set_offline(durable, false);
    m.layer.check().unwrap();
    m.set_offline(durable, true);
    assert_eq!(m.layer.waits().unwrap(), Waits::default());
    // 那里触到保留空间：概览要说。
    m.clock.advance(DAY * 2);
    m.edit_location(cache, |l| (l.free, l.reserve) = (Some(1), 40));
    let w = m.layer.waits().unwrap();
    assert_eq!(
        w.short,
        BTreeMap::from([(lid(cache), ((1, 6), BTreeSet::from([lid(durable)])))])
    );
}

/// 没到期的缓存副本只在所在的存储位置触到保留空间时算，而且只算到腾够为止，到期早的先。
#[test]
fn only_as_many_unexpired_cache_copies_wait_as_the_space_needs() {
    let m = Multi::new(4, cached(false, true));
    let mut objects = Vec::new();
    for _ in 0..4 {
        objects.push(one_object(&m).1);
        m.clock.advance(Duration::from_secs(1));
    }
    m.layer.reconcile().unwrap();
    for i in 2..4 {
        m.set_offline(i, true);
    }
    assert_eq!(m.layer.waits().unwrap(), Waits::default());
    // 每份 6 字节，还差 10 字节：两份。
    let cache = *at(&m, objects[0]).iter().next().unwrap();
    m.edit_location(cache, |l| (l.free, l.reserve) = (Some(40), 40));
    let w = m.layer.waits().unwrap();
    let on_cache = objects.iter().filter(|o| at(&m, **o).contains(&cache));
    let want = on_cache.count().min(2);
    assert_eq!(w.short[&lid(cache)].0, (want, want as u64 * 6));
}

/// 要留着的那份读不到：多余的副本等它；要两个一起上线才够的，两边都列，不在“不等了”的那一批里。
#[test]
fn surplus_copies_wait_for_one_location_or_for_several_together() {
    let m = Multi::new(3, named(&[0, 1, 2]));
    one_object(&m);
    m.set_policy(named(&[0, 1]));
    m.set_offline(0, true);
    let w = m.layer.waits().unwrap();
    assert_eq!(w.at.len(), 1);
    let at0 = &w.at[&lid(0)];
    assert_eq!(
        (at0.surplus, at0.cache, at0.with_others),
        ((1, 6), (0, 0), (0, 0))
    );
    assert_eq!(at0.batch.only_there, [0, 0, 0], "1 上还有一份");
    m.set_offline(1, true);
    let w = m.layer.waits().unwrap();
    assert_eq!(w.at.len(), 2);
    for (here, other) in [(0, 1), (1, 0)] {
        let a = &w.at[&lid(here)];
        assert_eq!((a.surplus, a.with_others), ((1, 6), (1, 6)));
        assert_eq!(a.others, BTreeSet::from([lid(other)]));
        assert_eq!(a.batch, Default::default());
    }
    // 都上线之后调和自己删掉。
    m.set_offline(0, false);
    m.set_offline(1, false);
    assert_eq!(m.layer.reconcile().unwrap().removed, 1);
}

#[test]
fn not_waiting_deletes_just_the_batch_that_was_shown() {
    let (m, id, o) = expired_cache();
    let durable = durable_at(&m, o);
    let cache = *at(&m, o).iter().next().unwrap();
    m.set_offline(durable, true);
    let shown = m.layer.waits().unwrap();
    // 看的是只删缓存副本，不能拿去连多余的也删。
    let mut other = delete_waiting(&shown, durable, true, false);
    other.surplus = true;
    assert!(
        m.layer
            .delete_waiting_with(&other, &mut |_, _| true)
            .is_err()
    );
    // 只勾多余的副本：没有这一类，什么都不删。
    let r = m
        .layer
        .delete_waiting_with(
            &delete_waiting(&shown, durable, false, true),
            &mut |_, _| true,
        )
        .unwrap();
    assert_eq!((r.cache.0, r.surplus.0, r.kept), (0, 0, 0));
    assert_eq!(at(&m, o).len(), 2);
    // 看过之后又多了一份在等的：不删，请用户重新看。
    m.set_offline(durable, false);
    let (_, o2) = one_object(&m);
    m.layer.reconcile().unwrap();
    m.clock.advance(Duration::from_secs(1000));
    for i in 2..4 {
        m.set_offline(i, true);
    }
    let what = delete_waiting(&shown, durable, true, false);
    if durable_at(&m, o2) == durable {
        let e = m
            .layer
            .delete_waiting_with(&what, &mut |_, _| true)
            .unwrap_err();
        assert!(e.to_string().contains("重新看过"), "{e}");
        assert_eq!(at(&m, o).len(), 2);
    }
    let shown = m.layer.waits().unwrap();
    let what = delete_waiting(&shown, durable, true, false);
    let r = m
        .layer
        .delete_waiting_with(&what, &mut |_, _| true)
        .unwrap();
    assert!(r.cache.0 >= 1 && r.kept == 0, "{r:?}");
    assert_eq!(at(&m, o), BTreeSet::from([durable]));
    assert!(m.controls[cache].contains(o), "文件过了宽限期才删");
    m.set_offline(durable, false);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

/// 要删的还是那几份，但删完只剩那里有副本的文件变多了：和用户看过的不一样，不做。
#[test]
fn not_waiting_is_refused_when_more_files_would_be_left_only_there() {
    // 缓存副本在 0 或 1，持久副本在 2 和 3，都离线：等 2，删完还有 3 上的。
    let mut policy = cached(false, true);
    policy.durable_requirement[0].count = crate::placement::Count::N(2);
    let m = Multi::new(4, policy);
    let (_, o) = one_object(&m);
    m.layer.reconcile().unwrap();
    m.layer.flush_verified();
    m.clock.advance(Duration::from_secs(1000));
    m.set_offline(2, true);
    m.set_offline(3, true);
    let shown = m.layer.waits().unwrap();
    let batch = &shown.at[&lid(2)].batch;
    assert_eq!((batch.cache.0, batch.only_there), (1, [0, 0, 0]));
    m.quarantine(o, lid(3), QuarantineReason::Missing);
    let now = m.layer.waits().unwrap();
    let batch = &now.at[&lid(2)].batch;
    assert_eq!((batch.cache.0, batch.only_there), (1, [1, 0, 1]));
    let what = delete_waiting(&shown, 2, true, false);
    let e = m.layer.delete_waiting_with(&what, &mut |_, _| true);
    assert!(e.unwrap_err().to_string().contains("重新看过"));
    assert_eq!(at(&m, o).len(), 2);
    let what = delete_waiting(&now, 2, true, false);
    let done = m
        .layer
        .delete_waiting_with(&what, &mut |_, _| true)
        .unwrap();
    assert_eq!((done.cache.0, done.kept), (1, 0));
}

/// 不等了也照样先读在线的：读出有问题的不删。
#[test]
fn not_waiting_still_reads_what_is_online() {
    // 保底 2 份：去掉 2 上多余的，靠 1（在线）和 0（离线，用户说不等）。
    let with_min = |ids: &[usize]| {
        let mut p = named(ids);
        p.min_copies = MinCopies::of(2);
        p
    };
    for spoiled in [false, true] {
        let m = Multi::new(3, with_min(&[0, 1, 2]));
        let (_, o) = one_object(&m);
        m.set_policy(with_min(&[0, 1]));
        m.set_offline(0, true);
        if spoiled {
            m.controls[1].overwrite_directly(o, b"garbage".to_vec());
        }
        let shown = m.layer.waits().unwrap();
        assert_eq!(shown.at[&lid(0)].batch.surplus, (1, 6));
        let what = delete_waiting(&shown, 0, false, true);
        let r = m
            .layer
            .delete_waiting_with(&what, &mut |_, _| true)
            .unwrap();
        assert_eq!(m.controls[1].gets(), 1);
        if spoiled {
            assert_eq!((r.surplus.0, r.kept), (0, 1));
            assert_eq!(at(&m, o), BTreeSet::from([0, 1, 2]));
        } else {
            assert_eq!((r.surplus.0, r.kept), (1, 0));
            assert_eq!(at(&m, o), BTreeSet::from([0, 1]));
        }
    }
}

#[test]
fn not_waiting_can_be_cancelled_and_is_refused_after_a_recovery() {
    let m = Multi::new(2, named(&[0, 1]));
    for _ in 0..3 {
        one_object(&m);
    }
    m.set_policy(named(&[0]));
    m.set_offline(0, true);
    let shown = m.layer.waits().unwrap();
    let what = delete_waiting(&shown, 0, true, true);
    let r = m
        .layer
        .delete_waiting_with(&what, &mut |done, _| done < 1)
        .unwrap();
    assert!(r.cancelled);
    assert_eq!(r.surplus.0, 1);
    super::multi_location::hold_recovery(&m, true);
    assert_eq!(m.layer.waits().unwrap(), Waits::default());
    assert!(
        m.layer
            .delete_waiting_with(&what, &mut |_, _| true)
            .is_err()
    );
}

// ---- 随机：文件随机消失、损坏，我们的删除从不拿走最后一份好的 ----

#[derive(Clone, Debug)]
enum Step {
    Write(usize),
    Policy(usize),
    FilePolicy(usize),
    Offline(usize, bool),
    /// 期望状态：启用、只读、排空（可以、不可以用备用存储位置）、下线。
    Desired(usize, usize),
    Full(usize, bool),
    Fallback(bool),
    /// 第几个存储位置上第几个 object 的文件没了。
    Vanish(usize, usize),
    /// 同上，内容坏了。
    Spoil(usize, usize),
    /// 之后几次读这个存储位置出错。
    Flaky(usize),
    Reconcile,
    Evict(u64),
    ForSpace,
    Recheck,
    Check,
    Read(usize),
    CacheJobs,
    Reclaim,
    /// 不等第几个存储位置了，直接删。
    DeleteWaiting(usize),
}

fn arb_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => (0usize..2).prop_map(Step::Write),
        3 => (0..POLICY_VARIANTS).prop_map(Step::Policy),
        1 => (0..POLICY_VARIANTS).prop_map(Step::FilePolicy),
        3 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Offline(i, b)),
        3 => (0usize..4, 0usize..5).prop_map(|(i, d)| Step::Desired(i, d)),
        1 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Full(i, b)),
        1 => any::<bool>().prop_map(Step::Fallback),
        4 => (0usize..4, 0usize..8).prop_map(|(i, n)| Step::Vanish(i, n)),
        2 => (0usize..4, 0usize..8).prop_map(|(i, n)| Step::Spoil(i, n)),
        1 => (0usize..4).prop_map(Step::Flaky),
        6 => Just(Step::Reconcile),
        4 => (0u64..300).prop_map(Step::Evict),
        2 => Just(Step::ForSpace),
        2 => Just(Step::Recheck),
        1 => Just(Step::Check),
        1 => (0usize..2).prop_map(Step::Read),
        1 => Just(Step::CacheJobs),
        2 => Just(Step::Reclaim),
        1 => (0usize..4).prop_map(Step::DeleteWaiting),
    ]
}

/// 每个 object：记着、算数、文件真的完好的副本在哪里；`online` 时只看读得到的。
fn good(
    m: &Multi,
    contents: &BTreeMap<ObjectId, Vec<u8>>,
    online: bool,
) -> BTreeMap<ObjectId, BTreeSet<LocationId>> {
    let view = m.layer.location_view();
    let mut out = m.replicas();
    for (o, at) in &mut out {
        at.retain(|l| {
            let i = Multi::index_of(*l);
            (!online || view[i].available())
                && m.controls[i].read_directly(*o).as_ref() == contents.get(o)
        });
    }
    out
}

fn run(steps: &[Step], window: Option<u64>) -> Result<(), String> {
    let m = Multi::new(4, copies(2));
    check_valid_for::set(&m.meta, window).unwrap();
    m.mark_spare(3);
    let ids = [m.layer.create().unwrap(), m.layer.create().unwrap()];
    let mut policies = [copies(2), copies(2)];
    // 写下时的内容：之后文件随便坏，都和它比。
    let mut contents: BTreeMap<ObjectId, Vec<u8>> = BTreeMap::new();
    for (n, step) in steps.iter().enumerate() {
        // 每步之间过一会儿：同一毫秒里核对过的也算刚才核对过。
        m.clock.advance(Duration::from_millis(1));
        let before = good(&m, &contents, false);
        let held = held(&m);
        let mut trusted = None;
        match step {
            Step::Write(file) => {
                let _ = m.layer.write_at(ids[*file], 0, &[n as u8; 10]);
                let _ = m.flush(ids[*file]);
            }
            Step::Policy(k) => {
                policies[0] = policy_variant(*k);
                m.set_policy(policies[0].clone());
            }
            Step::FilePolicy(k) => {
                policies[1] = policy_variant(*k);
                m.set_blob_policy(ids[1], Some(policies[1].clone()));
            }
            Step::Offline(i, b) => m.set_offline(*i, *b),
            Step::Desired(i, d) => m.edit_location(*i, |l| {
                l.desired = [
                    DesiredState::Enabled,
                    DesiredState::ReadOnly,
                    DesiredState::Drained,
                    DesiredState::Drained,
                    DesiredState::Offline,
                ][*d];
                l.drain_fallback = *d == 2;
            }),
            Step::Full(i, b) => m.edit_location(*i, |l| {
                (l.free, l.reserve) = if *b { (Some(1), 40) } else { (None, 0) }
            }),
            Step::Fallback(b) => m.set_fallback(b.then(spare_selector)),
            Step::Vanish(i, k) | Step::Spoil(i, k) => {
                let ids = m.controls[*i].object_ids();
                if !ids.is_empty() {
                    let o = ids[k % ids.len()];
                    if matches!(step, Step::Vanish(..)) {
                        m.controls[*i].remove_directly(o);
                    } else {
                        m.controls[*i].overwrite_directly(o, b"garbage".to_vec());
                    }
                }
            }
            Step::Flaky(i) => {
                m.controls[*i].fail_next(Op::Get, StorageError::Transient("x".into()), 2)
            }
            Step::Reconcile => _ = m.layer.reconcile().map_err(|e| format!("{n} {e}"))?,
            Step::Evict(secs) => {
                m.clock.advance(Duration::from_secs(*secs));
                m.layer.evict_expired().map_err(|e| format!("{n} {e}"))?;
            }
            Step::ForSpace => {
                m.layer
                    .evict_for_space_with(&mut |_, _| true)
                    .map_err(|e| format!("{n} {e}"))?;
            }
            Step::Recheck => {
                m.layer
                    .recheck_suspects_with(&mut |_, _| true)
                    .map_err(|e| format!("{n} {e}"))?;
            }
            Step::Check => _ = m.layer.check().map_err(|e| format!("{n} {e}"))?,
            Step::Read(file) => _ = m.layer.read_at(ids[*file], 0, 10),
            Step::CacheJobs => _ = m.layer.run_cache_jobs(10),
            Step::Reclaim => {
                m.clock.advance(Duration::from_secs(3600));
                m.layer.reclaim().map_err(|e| format!("{n} {e}"))?;
            }
            Step::DeleteWaiting(i) => {
                let shown = m.layer.waits().map_err(|e| format!("{n} {e}"))?;
                if shown.at.contains_key(&lid(*i)) {
                    let what = delete_waiting(&shown, *i, true, true);
                    let done = m
                        .layer
                        .delete_waiting_with(&what, &mut |_, _| true)
                        .map_err(|e| format!("{n} {e}"))?;
                    let batch = &shown.at[&lid(*i)].batch;
                    let all = done.cache.0 + done.surplus.0 + done.kept;
                    if all != batch.cache.0 + batch.surplus.0 {
                        return Err(format!("{n} 说有 {batch:?}，做了 {done:?}"));
                    }
                    trusted = Some(lid(*i));
                }
            }
        }
        m.layer.wait_background_writes();
        for (o, at) in m.replicas() {
            // 新写的 object：它写下时的内容。
            contents.entry(o).or_insert_with(|| {
                let mut all = at
                    .iter()
                    .map(|l| m.controls[Multi::index_of(*l)].read_directly(o));
                all.next().flatten().unwrap_or_default()
            });
        }
        // 我们删掉了一份好的，剩下的好的就一定够保底份数：不够时一份好的也不能少。
        let blobs = blob_of_objects(&m);
        let after = good(&m, &contents, false);
        let view = m.layer.location_view();
        for (o, had) in &before {
            let Some(blob) = blobs.get(o) else { continue };
            let have = after.get(o).cloned().unwrap_or_default();
            if had.is_subset(&have) || matches!(step, Step::Vanish(..) | Step::Spoil(..)) {
                continue;
            }
            let min = &policies[usize::from(*blob == ids[1])].min_copies;
            // 用户说了不等的那个存储位置上的，记着就算数。
            let recorded = m.replicas().remove(o).unwrap_or_default();
            let trusted = trusted.filter(|l| recorded.contains(l));
            let sure = have.iter().chain(&trusted);
            let sure = sure.filter(|l| !held.contains(&(*o, **l)));
            if min.count(&view, sure.copied()) < min.required() {
                return Err(format!(
                    "{n} {step:?}：{o:?} 好的副本从 {had:?} 变成 {have:?}，保底 {}",
                    min.required()
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn held(m: &Multi) -> BTreeSet<(ObjectId, LocationId)> {
    m.meta
        .with(|c| {
            let mut st = c.prepare("SELECT object_id, location_id FROM repair_held")?;
            let rows = st.query_map([], |r| {
                Ok((
                    ObjectId(r.get::<_, [u8; 16]>(0)?),
                    LocationId(r.get::<_, [u8; 16]>(1)?),
                ))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// 文件在各存储位置上随机消失、损坏，读时好时坏，策略、排空、上下线随便变：调和、淘汰、腾空间、
    /// 修复都不会让好的副本少于保底份数，本来就不够的一份好的都不删。
    #[test]
    fn no_deletion_of_ours_takes_a_good_copy_that_is_still_needed(
        steps in prop::collection::vec(arb_step(), 1..50)
    ) {
        run(&steps, Some(0)).map_err(TestCaseError::fail)?;
    }
}
