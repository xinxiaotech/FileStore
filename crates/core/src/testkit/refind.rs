//! 副本表说在的地方没有好副本时，在别的存储位置上按 id 找回。

use super::multi_location::{Multi, copies, lid};
use crate::data::{BlobId, VerifyRuns};
use crate::placement::DesiredState;
use crate::storage::{LocationId, ObjectId};

/// 写一个只有一个 object 的 blob。
fn one(m: &Multi) -> (BlobId, ObjectId, LocationId) {
    let before = m.replicas();
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (o, l) = m
        .replicas()
        .into_iter()
        .find(|(o, _)| !before.contains_key(o))
        .unwrap();
    (id, o, *l.iter().next().unwrap())
}

/// 文件搬到另一个存储位置，副本表不知道（就像元数据库回到了搬走之前）。
fn move_file(m: &Multi, object: ObjectId, from: LocationId, to: LocationId) {
    let c = &m.controls[Multi::index_of(from)];
    let data = c.read_directly(object).unwrap();
    assert!(c.remove_directly(object));
    m.controls[Multi::index_of(to)].overwrite_directly(object, data);
}

fn other(m: &Multi, loc: LocationId) -> LocationId {
    lid((Multi::index_of(loc) + 1) % m.controls.len())
}

#[test]
fn a_moved_object_is_found_and_recorded_before_it_is_called_lost() {
    let m = Multi::new(3, copies(1));
    let (id, object, from) = one(&m);
    let to = other(&m, from);
    move_file(&m, object, from, to);
    assert!(m.layer.read_at(id, 0, 6).is_err());
    let r = m.layer.check().unwrap();
    assert_eq!(r.refound, vec![(object, to)]);
    assert!(r.lost.is_empty());
    assert_eq!(
        (r.missing.len(), r.quarantined_count),
        (1, 1),
        "原来那份照常隔离"
    );
    assert!(r.changed_replicas());
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    // 再检查一遍：没有要找的了。
    assert!(m.layer.check().unwrap().refound.is_empty());
}

/// 待启用的存储位置上的文件不收：启用之前什么都不用它。启用之后再检查才找到。
#[test]
fn a_file_on_a_location_not_yet_enabled_is_not_taken() {
    let m = Multi::new(2, copies(1));
    let (id, object, from) = one(&m);
    let to = other(&m, from);
    let desired = |d| m.edit_location(Multi::index_of(to), |l| l.desired = d);
    desired(DesiredState::Pending);
    move_file(&m, object, from, to);
    let r = m.layer.check().unwrap();
    assert!(r.refound.is_empty());
    assert_eq!(r.lost, vec![object]);
    // 恢复后保护期间不说丢失，也不结束保护：那里没有找过。
    m.meta
        .put_param("recovery_hold", Some("1 snapshot -"))
        .unwrap();
    let r = m.layer.check().unwrap();
    assert!(r.lost.is_empty() && r.unsure == vec![object], "{r:?}");
    assert_eq!(
        m.layer
            .recovery_hold()
            .unwrap()
            .unwrap()
            .checked
            .unwrap()
            .missing,
        [to]
    );
    desired(DesiredState::Enabled);
    assert_eq!(m.layer.check().unwrap().refound, vec![(object, to)]);
    assert_eq!(m.layer.recovery_hold().unwrap(), None);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn a_file_that_does_not_match_the_checksum_is_not_taken() {
    let m = Multi::new(2, copies(1));
    let (_, object, from) = one(&m);
    let to = other(&m, from);
    move_file(&m, object, from, to);
    m.controls[Multi::index_of(to)].overwrite_directly(object, b"other!".to_vec());
    let r = m.layer.check().unwrap();
    assert!(r.refound.is_empty());
    assert_eq!(r.lost, vec![object]);
}

/// 有意造出来的、大小和 CRC32 都一样的文件：是坏了的副本，读和检查都不接受。
#[test]
fn a_file_made_to_have_the_same_size_and_crc32_is_a_damaged_copy() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.flush(id).unwrap();
    let (object, on) = m.replicas().into_iter().next().unwrap();
    assert_eq!(on.len(), 2);
    // 加上 CRC32 的生成多项式的倍数，CRC32 不变。
    let mut forged = b"abcdef".to_vec();
    for (b, x) in forged.iter_mut().zip([0x41, 0x06, 0x71, 0xdb, 0x01]) {
        *b ^= x;
    }
    assert_eq!(crc32fast::hash(&forged), crc32fast::hash(b"abcdef"));
    for c in &m.controls {
        c.overwrite_directly(object, forged.clone());
    }
    assert!(m.layer.read_at(id, 0, 6).is_err());
    m.controls[0].overwrite_directly(object, b"abcdef".to_vec());
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    let r = m.layer.check().unwrap();
    assert_eq!((r.corrupt.len(), r.quarantined_count), (1, 1), "{r:?}");
}

#[test]
fn checking_one_file_finds_it_too() {
    let m = Multi::new(2, copies(1));
    let (id, object, from) = one(&m);
    let to = other(&m, from);
    move_file(&m, object, from, to);
    let runs = VerifyRuns::default();
    let run = runs.begin(&m.layer, id).unwrap().unwrap();
    while run.step(&m.layer) {}
    assert!(run.changed_replicas());
    let rep = runs.report(&m.layer, id).unwrap();
    assert_eq!((rep.ok, rep.missing), (1, 1));
    assert!(rep.problems[0].has_good && !rep.problems[0].waiting);
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn many_moved_objects_do_not_pause_the_location_they_left() {
    let m = Multi::new(2, copies(1));
    let all: Vec<_> = (0..24).map(|_| one(&m)).collect();
    let a = lid(0);
    let gone: Vec<_> = all.iter().filter(|(_, _, l)| *l == a).collect();
    // 一半以上在 A 上的都搬走了：够得上大量丢失，但都在别处找到。
    assert!(
        gone.len() >= crate::data::PAUSE_MIN_MISSING,
        "{}",
        gone.len()
    );
    for (_, o, _) in &gone {
        move_file(&m, *o, a, lid(1));
    }
    let r = m.layer.check().unwrap();
    assert_eq!(r.refound.len(), gone.len());
    assert!(r.paused.is_empty() && r.lost.is_empty());
    // 真的没了的照样算：暂停着也继续找。
    let left: Vec<_> = m.controls[1].object_ids();
    let b = lid(1);
    for o in &left {
        m.controls[1].remove_directly(*o);
    }
    assert_eq!(m.layer.check().unwrap().paused, vec![b]);
    m.controls[0].overwrite_directly(left[0], b"abcdef".to_vec());
    // A 上那份之前被隔离了的不归这里管；没被隔离的能找回。
    let r = m.layer.check().unwrap();
    assert!(r.restored + r.refound.len() == 1, "{r:?}");
    assert!(m.layer.repair_paused_at(b).unwrap());
}

#[test]
fn a_surplus_copy_waiting_for_reclaim_is_taken_back_when_it_is_the_last_one() {
    let m = Multi::new(2, copies(2));
    let (id, object, _) = one(&m);
    m.set_policy(copies(1));
    m.layer.reconcile().unwrap();
    let left = *m.replicas()[&object].iter().next().unwrap();
    assert_eq!(m.layer.pending_delete_count().unwrap(), 1);
    m.controls[Multi::index_of(left)].remove_directly(object);
    let r = m.layer.check().unwrap();
    assert_eq!(r.refound, vec![(object, other(&m, left))]);
    assert_eq!(m.layer.pending_delete_count().unwrap(), 0);
    m.clock.advance(std::time::Duration::from_secs(3600));
    m.layer.reclaim().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

/// 只在“可以靠它移除别处副本”的存储位置上找：在线、没有下线、现在读得到自己的身份标记。别的算没
/// 找过，恢复后保护不解除。
#[test]
fn a_location_that_cannot_be_relied_on_is_not_searched() {
    use crate::placement::{DesiredState, ObservedState};
    use crate::storage::StorageError;
    use crate::storage::memory::Op;
    type Break = fn(&Multi);
    let cases: [(&str, Break); 3] = [
        ("下线、还没放开", |m| {
            m.edit_location(1, |l| l.desired = DesiredState::Offline)
        }),
        ("正在确认或离线", |m| {
            m.edit_location(1, |l| l.observed = ObservedState::Offline)
        }),
        ("读不到身份标记", |m| {
            m.controls[1].fail_next(Op::Identity, StorageError::Unavailable, 100)
        }),
    ];
    for (what, broken) in cases {
        let m = Multi::new(2, copies(1));
        // 写在第一个上的一份，搬到第二个。
        let (object, _) = loop {
            let (_, o, l) = one(&m);
            if l == lid(0) {
                break (o, l);
            }
        };
        move_file(&m, object, lid(0), lid(1));
        crate::recovery::begin(&m.meta, crate::recovery::Origin::Snapshot, None).unwrap();
        broken(&m);
        let r = m.layer.check().unwrap();
        assert!(r.refound.is_empty(), "{what}");
        assert!(!m.replicas()[&object].contains(&lid(1)), "{what}");
        let h = crate::recovery::hold(&m.meta).unwrap().expect(what);
        assert!(h.checked.unwrap().missing.contains(&lid(1)), "{what}");
    }
}

/// 找到一半才上线的存储位置，前面的 object 没有在它上面找过：不判为丢失，恢复后保护不解除。
#[test]
fn a_location_brought_online_halfway_through_the_check_still_counts_as_not_searched() {
    let m = Multi::new(2, copies(1));
    let mut moved = Vec::new();
    while moved.len() < 2 {
        let (_, o, l) = one(&m);
        if l == lid(0) {
            move_file(&m, o, lid(0), lid(1));
            moved.push(o);
        }
    }
    crate::recovery::begin(&m.meta, crate::recovery::Origin::Snapshot, None).unwrap();
    let store = m.layer.store_of(lid(1)).unwrap();
    m.layer.detach(lid(1));
    // 读完有记录的之后，总数加上要找的两个：找第二个之前接上。
    let recorded: usize = m.replicas().values().map(|l| l.len()).sum();
    let r = m
        .layer
        .check_with(&mut |done, total| {
            if total == recorded + 2 && done == recorded + 1 {
                m.layer.attach(lid(1), store.clone());
            }
            true
        })
        .unwrap();
    assert_eq!(r.refound.len(), 1, "{r:?}");
    assert!(r.lost.is_empty(), "{r:?}");
    let h = crate::recovery::hold(&m.meta).unwrap().expect("保护还在");
    assert_eq!(h.checked.unwrap().missing, vec![lid(1)]);
    // 再查一次就找全了。
    assert_eq!(m.layer.check().unwrap().refound.len(), 1);
    assert!(crate::recovery::hold(&m.meta).unwrap().is_none());
}
