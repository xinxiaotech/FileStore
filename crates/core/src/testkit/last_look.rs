//! 回收删一个文件之前的最后一次核对：代替它的那份离线了、没有了、读不出来的时候。

use std::time::Duration;

use super::encryption::World;
use super::kept_keys::{move_away, put_back, readable};
use super::multi_location::{Multi, lid};
use super::recovered_keys::Files;
use crate::data::{BlobId, DeleteWaiting};
use crate::placement::{DesiredState, Policy, ReplicaRequirementClause, Selector};
use crate::storage::{ObjectId, StorageError};

const DAY: Duration = Duration::from_secs(24 * 3600);

fn count(w: &World, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    let one = |c: &mut rusqlite::Connection| Ok(c.query_row(&sql, [], |r| r.get(0))?);
    w.r().meta.with(one).unwrap()
}

/// 没有加密的 a 上三个文件都搬到了 b，a 上原来的还等着删。
fn drained() -> (World, Files) {
    let mut w = World::new(1);
    w.add("a", false);
    let all: Files = (0..3).map(|i| w.write(i, 3000)).collect();
    w.add("b", false);
    crate::locations::set_desired(&w.r().meta, "a", DesiredState::Drained).unwrap();
    w.start();
    w.r().layer.reconcile().unwrap();
    w.r().layer.wait_background_writes();
    w.r().layer.reconcile().unwrap();
    w.r().layer.flush_verified();
    assert_eq!((count(&w, "replica"), count(&w, "reclaim_queue")), (3, 3));
    (w, all)
}

/// 搬走之后 a 马上拔了，后来 b 坏了：再插上 a，它上面的是最后一份好的，不能删。
#[test]
fn files_moved_away_stay_when_the_other_location_is_offline_later() {
    let (mut w, all) = drained();
    move_away(&mut w, "a");
    w.start();
    w.clock.advance(DAY * 3);
    put_back(&mut w, "a");
    move_away(&mut w, "b");
    w.start();
    for _ in 0..3 {
        assert_eq!(w.reclaim(), 0);
    }
    assert_eq!(w.object_files("a").len(), 3);
    // b 好了：照常删。
    put_back(&mut w, "b");
    w.start();
    assert_eq!(w.reclaim(), 3);
    assert_eq!(readable(&w, &all), 3);
}

/// 同样的，b 坏了、强制移除了：哪里都没有别的副本，a 上的又算副本。
#[test]
fn files_moved_away_become_replicas_again_when_the_other_location_is_removed() {
    let (mut w, all) = drained();
    move_away(&mut w, "a");
    w.start();
    w.clock.advance(DAY * 3);
    move_away(&mut w, "b");
    w.start();
    crate::locations::remove(&w.r().meta, "b", true).unwrap();
    put_back(&mut w, "a");
    w.start();
    assert_eq!(readable(&w, &all), 0);
    assert_eq!(w.reclaim(), 0);
    assert_eq!(readable(&w, &all), 3);
    assert_eq!((count(&w, "replica"), count(&w, "reclaim_queue")), (3, 0));
    w.assert_check_is_clean();
}

/// 坏了的、不用了的，没有别的副本也照样删。
#[test]
fn a_bad_or_unused_file_goes_even_when_no_other_copy_is_recorded() {
    let (mut w, all) = drained();
    let files = w.object_files("a");
    std::fs::write(&files[0], b"bad").unwrap();
    move_away(&mut w, "b");
    w.start();
    crate::locations::remove(&w.r().meta, "b", true).unwrap();
    w.r().layer.delete(all[1].0).unwrap();
    assert!(w.reclaim() >= 1);
    let left = readable(&w, &[all[0].clone(), all[2].clone()].to_vec());
    assert!((1..=2).contains(&left), "坏的那个可能就是删掉的文件的");
    assert_eq!(w.object_files("a").len(), left);
    assert_eq!(
        (count(&w, "replica"), count(&w, "reclaim_queue")),
        (left as i64, 0)
    );
}

/// 不久前核对过才离线的，和撤销副本的时候一样照样算数：平常拔盘不多留。
#[test]
fn a_file_goes_when_the_other_copy_was_confirmed_lately() {
    let (mut w, all) = drained();
    move_away(&mut w, "b");
    w.start();
    assert_eq!(w.reclaim(), 3);
    put_back(&mut w, "b");
    w.start();
    assert_eq!(readable(&w, &all), 3);
}

// ---- 不等了，直接删 ----

fn named(ids: &[usize]) -> Policy {
    let at = Selector::named(ids.iter().map(|i| lid(*i)));
    Policy::new(vec![ReplicaRequirementClause::all_of(at)])
}

/// 0 上那份多余，要等离线的 1 上线才能确认；用户说不等了。
fn not_waited() -> (Multi, BlobId, ObjectId) {
    let m = Multi::new(2, named(&[0, 1]));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let object = *m.replicas().keys().next().unwrap();
    m.clock.advance(DAY * 3);
    m.set_offline(1, true);
    m.set_policy(named(&[1]));
    let w = m.layer.waits().unwrap();
    let what = DeleteWaiting {
        location: lid(1),
        cache: false,
        surplus: true,
        confirm: w.at[&lid(1)].batch.confirm(false, true),
    };
    let r = m
        .layer
        .delete_waiting_with(&what, &mut |_, _| true)
        .unwrap();
    assert_eq!((r.surplus.0, r.kept), (1, 0));
    m.clock.advance(Duration::from_secs(3600));
    (m, id, object)
}

/// 用户的选择一直算数：那个存储位置还离线，过了宽限期也照删。
#[test]
fn not_waiting_holds_until_the_file_is_deleted() {
    let (m, id, object) = not_waited();
    assert_eq!(m.layer.reclaim().unwrap(), 1);
    assert!(!m.controls[0].contains(object));
    m.set_offline(1, false);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

/// 说了不等，真的删之前别处却一份记录也没有了：不删，又算副本。
#[test]
fn not_waiting_never_deletes_what_is_recorded_nowhere_else() {
    let (m, id, object) = not_waited();
    let gone = "DELETE FROM replica";
    m.meta.with(|c| Ok(c.execute(gone, [])?)).unwrap();
    assert_eq!(m.layer.reclaim().unwrap(), 0);
    assert!(m.controls[0].contains(object));
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

/// 说了不等之后它上线过，那份其实不在：不等的话不再算数，再离线也不删。
#[test]
fn not_waiting_ends_when_the_copy_turns_out_to_be_missing() {
    let (m, id, object) = not_waited();
    m.set_offline(1, false);
    assert!(m.controls[1].remove_directly(object));
    assert_eq!(m.layer.reclaim().unwrap(), 0);
    m.set_offline(1, true);
    for _ in 0..3 {
        m.clock.advance(DAY);
        assert_eq!(m.layer.reclaim().unwrap(), 0);
    }
    assert!(m.controls[0].contains(object));
    m.set_offline(1, false);
    m.layer.check().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

// ---- 读不出来 ----

/// 代替它的那份读不出来：文件留着，两份都不每分钟重读，用户看得到为什么；过一小时再试，好了就删。
#[test]
fn an_unreadable_copy_does_not_make_the_file_be_read_every_minute() {
    let (m, id, object) = not_waited();
    m.set_offline(1, false);
    let error = StorageError::Transient("I/O error".into());
    m.controls[1].fail_object(object, Some(error));
    let gets = || m.controls.iter().map(|c| c.gets()).sum::<usize>();
    assert_eq!(m.layer.reclaim().unwrap(), 0);
    let before = gets();
    for _ in 0..30 {
        m.clock.advance(Duration::from_secs(60));
        assert_eq!(m.layer.reclaim().unwrap(), 0);
    }
    assert_eq!(gets(), before, "一小时之内不再读");
    let shown = m.layer.unconfirmed().unwrap();
    assert_eq!((shown.objects, shown.at.get(&lid(1))), (1, Some(&1)));
    m.controls[1].fail_object(object, None);
    m.clock.advance(Duration::from_secs(3600));
    assert_eq!(m.layer.reclaim().unwrap(), 1);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    assert_eq!(m.layer.unconfirmed().unwrap().objects, 0);
}

/// 要删的文件自己读不出来、别处又没有记录：也留着，也不每分钟重读。
#[test]
fn an_unreadable_last_file_is_kept_and_not_read_every_minute() {
    let (m, id, object) = not_waited();
    let gone = "DELETE FROM replica";
    m.meta.with(|c| Ok(c.execute(gone, [])?)).unwrap();
    let error = StorageError::Transient("I/O error".into());
    m.controls[0].fail_object(object, Some(error));
    assert_eq!(m.layer.reclaim().unwrap(), 0);
    let before = m.controls[0].gets();
    for _ in 0..30 {
        m.clock.advance(Duration::from_secs(60));
        assert_eq!(m.layer.reclaim().unwrap(), 0);
    }
    assert_eq!(m.controls[0].gets(), before);
    m.controls[0].fail_object(object, None);
    m.clock.advance(Duration::from_secs(3600));
    assert_eq!(m.layer.reclaim().unwrap(), 0);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}
