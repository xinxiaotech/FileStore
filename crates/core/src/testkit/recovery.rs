//! 恢复后保护：元数据库恢复之后，查过全部存储位置之前不删文件、不移除副本。

use std::time::Duration;

use super::multi_location::{Multi, copies, lid};
use crate::data::{HoldOutcome, QuarantineReason, QuarantineSelection};
use crate::placement::DesiredState;
use crate::recovery::{self, Origin};
use crate::storage::ObjectId;

/// 写一个只有一个 object 的 blob。
fn one(m: &Multi) -> (crate::data::BlobId, ObjectId) {
    let before = m.replicas();
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let object = *m
        .replicas()
        .keys()
        .find(|o| !before.contains_key(o))
        .unwrap();
    (id, object)
}

fn files(m: &Multi) -> usize {
    m.controls.iter().map(|c| c.object_count()).sum()
}

#[test]
fn nothing_is_deleted_or_dropped_until_a_check_saw_every_location() {
    let m = Multi::new(3, copies(3));
    let (_, a) = one(&m);
    let (gone, _) = one(&m);
    m.quarantine(a, lid(2), QuarantineReason::Corrupt);
    recovery::begin(&m.meta, Origin::Snapshot, Some(7)).unwrap();
    // 用户删掉的文件、策略调低之后多余的副本、过期的缓存副本、确认删除的被隔离的副本：都不动。
    m.layer.delete(gone).unwrap();
    m.set_policy(copies(1));
    m.meta
        .with(|c| {
            Ok(c.execute(
                "UPDATE replica SET expire_at=1 WHERE location_id=?1",
                [lid(1).0],
            )?)
        })
        .unwrap();
    let before = files(&m);
    m.clock.advance(Duration::from_secs(24 * 3600));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.removed, r.protected), (0, 0));
    assert!(m.layer.evict_with(&mut |_, _| true).unwrap().held);
    let e = m.layer.delete_quarantined(&QuarantineSelection::All {
        location: None,
        until: None,
    });
    assert!(e.unwrap_err().to_string().contains("恢复后保护"));
    m.clock.advance(Duration::from_secs(24 * 3600));
    let r = m.layer.reclaim_with(&mut |_, _| true).unwrap();
    assert!(r.held && r.removed == 0);
    assert_eq!(files(&m), before);
    assert_eq!(m.replicas()[&a].len(), 2);
    // 复制照常做。
    m.set_policy(copies(2));
    m.layer.reconcile().unwrap();
    // 没有做完过检查时不能解除；取消的检查不解除。
    assert!(recovery::release(&m.meta).is_err());
    assert!(m.layer.check_with(&mut |n, _| n < 1).unwrap().cancelled);
    assert!(m.layer.recovery_hold().unwrap().is_some());
    // 全部查到：解除，请求一次全量调和，之后照常移除和回收。
    let r = m.layer.check().unwrap();
    assert_eq!(r.hold, Some(HoldOutcome::Released));
    assert!(m.layer.recovery_hold().unwrap().is_none());
    assert!(m.layer.full_reconcile_requested());
    m.clock.advance(Duration::from_secs(24 * 3600));
    assert!(m.layer.reclaim().unwrap() > 0);
}

#[test]
fn a_location_that_was_not_seen_keeps_the_hold_and_its_objects_are_not_called_lost() {
    let m = Multi::new(2, copies(1));
    let (id, object) = one(&m);
    let from = *m.replicas()[&object].iter().next().unwrap();
    let (f, t) = (Multi::index_of(from), 1 - Multi::index_of(from));
    // 快照之后搬到了另一个存储位置，而那个现在没接上。
    let data = m.controls[f].read_directly(object).unwrap();
    m.controls[f].remove_directly(object);
    m.controls[t].overwrite_directly(object, data);
    recovery::begin(&m.meta, Origin::Backup, None).unwrap();
    m.set_offline(t, true);
    let r = m.layer.check().unwrap();
    assert!(r.lost.is_empty() && r.refound.is_empty());
    assert_eq!(r.unsure, vec![object]);
    assert!(matches!(&r.hold, Some(HoldOutcome::Waiting(n)) if n.len() == 1));
    let h = m.layer.recovery_hold().unwrap().unwrap();
    assert_eq!(h.origin, Origin::Backup);
    assert_eq!(h.checked.as_ref().unwrap().missing, vec![lid(t)]);
    // 说明里叫得出名字；还没有启用的说要启用，不说接上。
    let mut records = crate::locations::list(&m.meta).unwrap();
    let name = format!("loc{t}（");
    let said = h.describe(&records);
    assert!(said.contains(&name) && said.contains("接上"), "{said}");
    records[t].desired = DesiredState::Pending;
    let said = h.describe(&records);
    assert!(
        said.contains(&format!("{name}还没有启用")) && !said.contains("接上"),
        "{said}"
    );
    // 接上之后再查：找回，解除。
    m.set_offline(t, false);
    let r = m.layer.check().unwrap();
    assert_eq!(r.refound, vec![(object, lid(t))]);
    assert_eq!(r.hold, Some(HoldOutcome::Released));
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn the_recorded_copy_may_be_out_of_reach_while_another_one_is_found() {
    let m = Multi::new(2, copies(1));
    let (id, object) = one(&m);
    let from = *m.replicas()[&object].iter().next().unwrap();
    let (f, t) = (Multi::index_of(from), 1 - Multi::index_of(from));
    let data = m.controls[f].read_directly(object).unwrap();
    m.controls[t].overwrite_directly(object, data);
    recovery::begin(&m.meta, Origin::Snapshot, Some(1)).unwrap();
    m.set_offline(f, true);
    assert_eq!(m.layer.check().unwrap().refound, vec![(object, lid(t))]);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    // 确定不等那个存储位置了：查过一次之后可以解除。
    recovery::release(&m.meta).unwrap();
    assert!(m.layer.recovery_hold().unwrap().is_none());
}

/// 快照取的时候 d1 上那份待删除，后来 d1 上的又成了唯一一份：恢复出的待删除记录不能删掉它。
#[test]
fn a_recovered_pending_deletion_never_deletes_the_file() {
    let m = Multi::new(2, copies(1));
    let (id, object) = one(&m);
    let from = *m.replicas()[&object].iter().next().unwrap();
    let to = lid(1 - Multi::index_of(from));
    // 元数据库说在 `to` 上、`from` 上的等着删；实际上只在 `from` 上。
    m.meta
        .with(|c| {
            c.execute("UPDATE replica SET location_id=?1", [to.0])?;
            c.execute(
                "INSERT INTO reclaim_queue(object_id, location_id, due_at) VALUES(?1, ?2, 0)",
                [object.0, from.0],
            )?;
            Ok(())
        })
        .unwrap();
    recovery::begin(&m.meta, Origin::Snapshot, Some(1)).unwrap();
    m.layer.reclaim().unwrap();
    assert_eq!(m.layer.check().unwrap().refound, vec![(object, from)]);
    m.clock.advance(Duration::from_secs(24 * 3600));
    m.layer.reclaim().unwrap();
    m.layer.reconcile().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}
