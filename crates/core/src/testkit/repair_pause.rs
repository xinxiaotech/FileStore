//! 一个存储位置一次出现大量丢失时暂停对它的自动修复，以及暂停之后怎样恢复。

use std::time::Duration;

use super::multi_location::{Multi, copies, lid};
use crate::clock::Clock;
use crate::data::{BlobId, PAUSE_MIN_MISSING, QuarantineReason, mass_loss};
use crate::storage::{LocationId, ObjectId};

/// 写 `n` 个各只有一个 object 的 blob（内容是 `abcdef`），返回第一个 blob 和所有 object。
fn objects(m: &Multi, n: usize) -> (BlobId, Vec<u8>, Vec<ObjectId>) {
    let ids: Vec<BlobId> = (0..n)
        .map(|_| {
            let id = m.layer.create().unwrap();
            m.layer.write_at(id, 0, b"abcdef").unwrap();
            m.flush(id).unwrap();
            id
        })
        .collect();
    let objects: Vec<ObjectId> = m.replicas().into_keys().collect();
    assert_eq!(objects.len(), n);
    (ids[0], b"abcdef".to_vec(), objects)
}

/// 删掉 `loc` 上这些 object 的文件，返回删掉的内容，放回时用。
fn remove_files(m: &Multi, loc: LocationId, objects: &[ObjectId]) -> Vec<(ObjectId, Vec<u8>)> {
    let c = &m.controls[Multi::index_of(loc)];
    objects
        .iter()
        .map(|o| {
            let data = c.read_directly(*o).unwrap();
            assert!(c.remove_directly(*o));
            (*o, data)
        })
        .collect()
}

fn put_back(m: &Multi, loc: LocationId, files: Vec<(ObjectId, Vec<u8>)>) {
    for (o, data) in files {
        m.controls[Multi::index_of(loc)].overwrite_directly(o, data);
    }
}

#[test]
fn mass_loss_needs_both_the_count_and_the_share() {
    assert!(!mass_loss(PAUSE_MIN_MISSING - 1, PAUSE_MIN_MISSING - 1));
    assert!(mass_loss(10, 10));
    assert!(mass_loss(10, 200), "正好 5%");
    assert!(!mass_loss(10, 201), "不到 5%");
    assert!(mass_loss(1000, 20_000));
}

#[test]
fn many_missing_on_one_location_pause_its_repair_and_nothing_there_is_quarantined() {
    let m = Multi::new(2, copies(2));
    let (id, data, objs) = objects(&m, 12);
    let (a, b) = (lid(0), lid(1));
    // A 上 11 份丢失、1 份损坏；B 上都好。
    remove_files(&m, a, &objs[..11]);
    m.controls[0].overwrite_directly(objs[11], b"garbage".to_vec());
    m.clock.advance(Duration::from_secs(5));
    let at = m.clock.now().0;
    let r = m.layer.check().unwrap();
    assert_eq!((r.missing.len(), r.corrupt.len()), (11, 1));
    assert_eq!(r.quarantined_count, 0, "暂停期间损坏的副本也不隔离");
    assert_eq!((r.held, r.paused.clone()), (12, vec![a]));
    assert!(m.quarantined().is_empty());
    assert_eq!(m.replicas().values().filter(|l| l.contains(&a)).count(), 12);
    // 暂停的状态记在元数据库里：常驻进程重启之后还在。
    let p = m.layer.repair_pauses().unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(
        (p[0].location, p[0].missing, p[0].corrupt, p[0].found_at),
        (a, 11, 1, at)
    );
    // 数据照样读得出（读 B 上的）。
    assert_eq!(m.layer.read_at(id, 0, data.len() as u64).unwrap(), data);
    let _ = b;
}

#[test]
fn objects_missing_on_a_paused_location_are_not_called_lost() {
    let m = Multi::new(2, copies(2));
    let (_, _, objs) = objects(&m, 10);
    let a = lid(0);
    remove_files(&m, a, &objs);
    // 第一个 object 在 B 上那份也坏了：按理没有好副本，但 A 上那份只是暂停了、不下结论。
    m.controls[1].overwrite_directly(objs[0], b"garbage".to_vec());
    let r = m.layer.check().unwrap();
    assert_eq!(r.paused, vec![a]);
    assert!(r.lost.is_empty());
    // B 上那份坏的照常修复不了（没有当下通过的另一份），也不被隔离。
    assert_eq!(r.quarantined_count, 0);
}

#[test]
fn fewer_missing_than_the_threshold_are_repaired_as_usual() {
    let m = Multi::new(2, copies(2));
    let (_, _, objs) = objects(&m, PAUSE_MIN_MISSING - 1);
    let a = lid(0);
    remove_files(&m, a, &objs);
    let r = m.layer.check().unwrap();
    assert!(r.paused.is_empty());
    assert_eq!((r.quarantined_count, r.held), (PAUSE_MIN_MISSING - 1, 0));
    assert!(m.layer.repair_pauses().unwrap().is_empty());
}

#[test]
fn the_next_check_decides_again_and_an_offline_location_keeps_its_pause() {
    let m = Multi::new(3, copies(2));
    let (_, _, objs) = objects(&m, 12);
    let a = lid(0);
    let on_a: Vec<ObjectId> = m
        .replicas()
        .into_iter()
        .filter(|(_, l)| l.contains(&a))
        .map(|(o, _)| o)
        .collect();
    assert!(on_a.len() >= PAUSE_MIN_MISSING, "{} 份在 A 上", on_a.len());
    let files = remove_files(&m, a, &on_a);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    // A 离线时检查：一份都没核对到，暂停照旧。
    m.set_offline(0, true);
    let r = m.layer.check().unwrap();
    assert_eq!((r.paused.clone(), r.quarantined_count), (vec![a], 0));
    m.set_offline(0, false);
    // 路径修好了（文件都回来了）：重新检查按这次的结果判定，暂停解除。
    put_back(&m, a, files);
    let r = m.layer.check().unwrap();
    assert!(r.paused.is_empty() && r.missing.is_empty());
    assert!(m.layer.repair_pauses().unwrap().is_empty());
    m.check_consistent().unwrap();
    let _ = objs;
}

#[test]
fn a_check_that_finds_few_missing_lifts_the_pause_and_repairs_them() {
    let m = Multi::new(2, copies(2));
    let (_, _, objs) = objects(&m, 12);
    let a = lid(0);
    let files = remove_files(&m, a, &objs);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    // 大部分放回去了，只剩两份真丢了：不再算大量丢失，照常隔离这两份。
    put_back(&m, a, files.into_iter().skip(2).collect());
    let r = m.layer.check().unwrap();
    assert!(r.paused.is_empty());
    assert_eq!(r.quarantined_count, 2);
    assert_eq!(
        m.quarantined().into_values().collect::<Vec<_>>(),
        [QuarantineReason::Missing, QuarantineReason::Missing]
    );
}

#[test]
fn a_cancelled_check_does_not_change_the_pause() {
    let m = Multi::new(2, copies(2));
    let (_, _, objs) = objects(&m, 12);
    let a = lid(0);
    let files = remove_files(&m, a, &objs);
    let r = m.layer.check_with(&mut |done, _| done < 20).unwrap();
    assert!(r.cancelled && r.paused.is_empty());
    assert!(
        m.layer.repair_pauses().unwrap().is_empty(),
        "取消的检查不暂停"
    );
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    put_back(&m, a, files);
    let r = m.layer.check_with(&mut |done, _| done < 20).unwrap();
    assert!(r.cancelled);
    assert_eq!(m.layer.repair_pauses().unwrap().len(), 1, "也不解除");
}

#[test]
fn held_replicas_that_are_gone_no_longer_count_toward_the_pause() {
    let m = Multi::new(2, copies(2));
    let (id, _, objs) = objects(&m, 12);
    remove_files(&m, lid(0), &objs);
    m.layer.check().unwrap();
    assert_eq!(m.layer.repair_pauses().unwrap()[0].missing, 12);
    // 文件被删除：副本记录随之没有了，不再算暂缓修复的副本。
    m.layer.delete(id).unwrap();
    assert_eq!(m.layer.repair_pauses().unwrap()[0].missing, 11);
}

/// 把一次单个文件的核对跑到底，返回结果。
fn verify(m: &Multi, id: BlobId) -> crate::data::VerifyReport {
    let runs = crate::data::VerifyRuns::default();
    let run = runs.begin(&m.layer, id).unwrap().unwrap();
    while run.step(&m.layer) {}
    runs.report(&m.layer, id).unwrap()
}

#[test]
fn checking_one_file_obeys_the_pause_and_does_not_lift_it() {
    let m = Multi::new(2, copies(2));
    let (first, _, objs) = objects(&m, 12);
    let a = lid(0);
    let first_object = m.layer.tile_detail(first, 0).unwrap().objects[0].id;
    let files = remove_files(&m, a, &objs);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    // 只放回别的文件：第一个文件在 A 上那份还是丢的。
    put_back(
        &m,
        a,
        files
            .into_iter()
            .filter(|(o, _)| *o != first_object)
            .collect(),
    );
    let r = verify(&m, first);
    assert_eq!((r.missing, r.quarantined), (1, 0));
    let p = &r.problems[0];
    assert!(p.held && !p.quarantined && p.has_good);
    assert!(m.quarantined().is_empty(), "暂停期间不隔离");
    // 只看了一个文件，不解除暂停。
    assert_eq!(m.layer.repair_pauses().unwrap()[0].location, a);
}

#[test]
fn checking_one_file_with_many_missing_pauses_the_location() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    // 一个文件分成好几个 tile、十几个 object。
    let data: Vec<u8> = (0..200).map(|i| i as u8).collect();
    m.layer.write_at(id, 0, &data).unwrap();
    m.flush(id).unwrap();
    let objs: Vec<ObjectId> = m.replicas().into_keys().collect();
    assert!(objs.len() >= PAUSE_MIN_MISSING);
    remove_files(&m, lid(1), &objs);
    let r = verify(&m, id);
    assert_eq!(r.quarantined, 0);
    assert!(r.problems.iter().all(|p| p.held && p.has_good));
    let p = m.layer.repair_pauses().unwrap();
    assert_eq!((p[0].location, p[0].missing), (lid(1), objs.len()));
    assert_eq!(m.layer.read_at(id, 0, 200).unwrap(), data);
}

#[test]
fn a_cancelled_file_check_repairs_nothing() {
    let m = Multi::new(2, copies(2));
    let (id, _, objs) = objects(&m, 1);
    remove_files(&m, lid(0), &objs);
    let runs = crate::data::VerifyRuns::default();
    let run = runs.begin(&m.layer, id).unwrap().unwrap();
    assert!(run.step(&m.layer));
    assert!(run.step(&m.layer));
    // 两份都核对了，还没修复时取消。
    runs.cancel(id);
    assert!(!run.step(&m.layer));
    let r = runs.report(&m.layer, id).unwrap();
    assert_eq!(r.phase, crate::data::VerifyPhase::Cancelled);
    assert_eq!((r.missing, r.quarantined), (1, 0));
    assert!(m.quarantined().is_empty());
}

#[test]
fn resuming_repair_quarantines_the_held_replicas_and_lifts_the_pause() {
    let m = Multi::new(2, copies(2));
    let (_, _, objs) = objects(&m, 12);
    let a = lid(0);
    let files = remove_files(&m, a, &objs);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    // 用户照常修复之前，有两份又回来了：重新读通过的不隔离。
    put_back(&m, a, files.into_iter().take(2).collect());
    let r = m.layer.resume_repair_with(a, &mut |_, _| true).unwrap();
    assert_eq!((r.checked, r.quarantined_count, r.fine), (12, 10, 2));
    assert_eq!((r.unrepairable, r.unreachable, r.cancelled), (0, 0, false));
    assert!(r.changed_replicas());
    assert_eq!(m.quarantined().len(), 10);
    assert!(m.layer.repair_pauses().unwrap().is_empty());
    // 上次检查发现的那些里隔离了几份，记进上次检查的结果：界面据此算还有几份没有隔离。
    let last = m.layer.last_check().unwrap().unwrap();
    assert_eq!((last.missing, last.quarantined_count), (12, 10));
    // 调和从 B 补齐；之后的检查不再暂停。
    m.layer.reconcile().unwrap();
    let r = m.layer.check().unwrap();
    assert!(r.paused.is_empty() && r.missing.is_empty() && r.lost.is_empty());
    m.check_consistent().unwrap();
}

#[test]
fn resuming_repair_on_an_unreachable_location_keeps_the_pause() {
    let m = Multi::new(2, copies(2));
    let (_, _, objs) = objects(&m, 12);
    let a = lid(0);
    remove_files(&m, a, &objs);
    m.layer.check().unwrap();
    m.set_offline(0, true);
    let r = m.layer.resume_repair_with(a, &mut |_, _| true).unwrap();
    assert_eq!((r.unreachable, r.quarantined_count), (12, 0));
    assert!(!r.changed_replicas());
    assert_eq!(m.layer.repair_pauses().unwrap()[0].missing, 12);
    assert!(m.quarantined().is_empty());
}

#[test]
fn a_cancelled_resume_keeps_the_rest_held() {
    let m = Multi::new(2, copies(2));
    let (_, _, objs) = objects(&m, 12);
    let a = lid(0);
    remove_files(&m, a, &objs);
    m.layer.check().unwrap();
    let r = m
        .layer
        .resume_repair_with(a, &mut |done, _| done < 3)
        .unwrap();
    assert!(r.cancelled);
    assert_eq!((r.checked, r.quarantined_count), (3, 3));
    assert_eq!(m.layer.repair_pauses().unwrap()[0].missing, 9);
}

#[test]
fn replicas_with_no_other_copy_are_called_lost_after_resuming_and_do_not_pause_again() {
    // 每个 object 只有一份：一个存储位置丢了一大片，暂停；用户确认之后照常修复。
    let m = Multi::new(1, copies(1));
    let (_, _, objs) = objects(&m, 12);
    let a = lid(0);
    let files = remove_files(&m, a, &objs);
    let r = m.layer.check().unwrap();
    assert_eq!(r.paused, vec![a]);
    assert!(r.lost.is_empty(), "暂停时不判为丢失");
    let r = m.layer.resume_repair_with(a, &mut |_, _| true).unwrap();
    assert_eq!(
        (r.quarantined_count, r.unrepairable),
        (0, 12),
        "最后一份不隔离"
    );
    assert!(!r.changed_replicas());
    assert!(m.layer.repair_pauses().unwrap().is_empty());
    assert!(m.quarantined().is_empty());
    // 已确认丢失的不再计入大量丢失：下一次检查按平常的规则判为丢失。
    let r = m.layer.check().unwrap();
    assert!(r.paused.is_empty());
    assert_eq!(r.lost.len(), 12);
    // 后来文件又找回来了：通过核对，不再是确认丢失的。再丢一次又会暂停。
    let again = files.clone();
    put_back(&m, a, files);
    let r = m.layer.check().unwrap();
    assert!(r.lost.is_empty() && r.missing.is_empty());
    remove_files(&m, a, &again.iter().map(|(o, _)| *o).collect::<Vec<_>>());
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
}

#[test]
fn a_corrupt_replica_met_while_reading_is_rechecked_under_the_pause_rule() {
    let m = Multi::new(2, copies(2));
    let (_, _, objs) = objects(&m, 12);
    let (a, b) = (lid(0), lid(1));
    // A 已经因为大量丢失暂停了。
    let files = remove_files(&m, a, &objs[1..]);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    put_back(&m, a, files);
    let last = m.layer.last_check().unwrap();
    // 读到 A 上第一个 object 损坏的那份（B 上的好）：记下，等核对。
    m.controls[0].overwrite_directly(objs[0], b"garbage".to_vec());
    m.layer.note_suspect(objs[0], &[a]);
    assert!(m.layer.has_suspects());
    // 取消的核对什么都不改，记下的留着下次再核对。
    let r = m.layer.recheck_suspects_with(&mut |_, _| false).unwrap();
    assert!(r.cancelled && r.quarantined_count == 0);
    assert!(m.layer.has_suspects());
    let r = m.layer.recheck_suspects_with(&mut |_, _| true).unwrap();
    assert!(!m.layer.has_suspects());
    assert_eq!((r.checked, r.corrupt.len()), (2, 1));
    // A 暂停着：不隔离，记成暂缓修复；只看了一个 object，也不解除暂停。
    assert_eq!((r.quarantined_count, r.held), (0, 1));
    assert!(m.quarantined().is_empty());
    assert_eq!(m.layer.repair_pauses().unwrap()[0].location, a);
    assert_eq!(m.layer.last_check().unwrap(), last, "不算上次检查");
    // 没有暂停的存储位置上读到损坏：照常隔离。
    m.controls[1].overwrite_directly(objs[1], b"garbage".to_vec());
    m.layer.note_suspect(objs[1], &[b]);
    let r = m.layer.recheck_suspects_with(&mut |_, _| true).unwrap();
    assert_eq!(r.quarantined_count, 1);
    assert_eq!(
        m.quarantined().into_iter().collect::<Vec<_>>(),
        [((objs[1], b), QuarantineReason::Corrupt)]
    );
}

#[test]
fn reading_a_corrupt_replica_notes_its_object() {
    let m = Multi::new(2, copies(2));
    let (id, data, objs) = objects(&m, 1);
    // 两份里改坏一份：读照样成功（换一份读），读到了损坏的那份时记下。
    let mut noted = None;
    for (i, c) in m.controls.iter().enumerate() {
        let good = c.read_directly(objs[0]).unwrap();
        c.overwrite_directly(objs[0], b"garbage".to_vec());
        assert_eq!(m.layer.read_at(id, 0, data.len() as u64).unwrap(), data);
        if m.layer.has_suspects() {
            noted = Some(lid(i));
            break;
        }
        c.overwrite_directly(objs[0], good);
    }
    let bad = noted.expect("读取没有碰到损坏的副本");
    let r = m.layer.recheck_suspects_with(&mut |_, _| true).unwrap();
    assert_eq!(
        (r.corrupt.clone(), r.quarantined_count),
        (vec![(objs[0], bad)], 1)
    );
}

/// 读得出的 blob 个数。
fn readable(m: &Multi, ids: &[BlobId]) -> usize {
    ids.iter()
        .filter(|id| m.layer.read_at(**id, 0, 6).is_ok())
        .count()
}

/// 写 `n` 个 blob，返回它们和各自唯一的 object。
fn blobs(m: &Multi, n: usize) -> (Vec<BlobId>, Vec<ObjectId>) {
    let ids: Vec<BlobId> = (0..n)
        .map(|_| {
            let id = m.layer.create().unwrap();
            m.layer.write_at(id, 0, b"abcdef").unwrap();
            m.flush(id).unwrap();
            id
        })
        .collect();
    let objs = ids
        .iter()
        .map(|id| m.layer.tile_detail(*id, 0).unwrap().objects[0].id)
        .collect();
    (ids, objs)
}

#[test]
fn lowering_the_copies_while_paused_keeps_the_good_replicas() {
    let m = Multi::new(3, copies(3));
    let (ids, objs) = blobs(&m, 12);
    let a = lid(0);
    remove_files(&m, a, &objs);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    // 暂停期间把份数调低：A 上暂缓修复的那份不能让好副本被当成多余的移除。
    m.set_policy(copies(1));
    m.layer.reconcile().unwrap();
    m.reclaim_everything();
    assert_eq!(readable(&m, &ids), 12, "暂停期间丢了数据");
}

#[test]
fn eviction_while_paused_does_not_count_the_held_replica() {
    let m = Multi::new(2, copies(2));
    let (ids, objs) = blobs(&m, 12);
    let (a, b) = (lid(0), lid(1));
    remove_files(&m, a, &objs);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    // B 上的好副本成了过期的缓存副本（比如移除多余副本时为保底留下的）：A 上暂缓修复的
    // 那份丢失的副本不能算保底，B 上的不能淘汰。
    m.set_policy(copies(1));
    m.meta
        .with(|c| {
            Ok(c.execute(
                "UPDATE replica SET expire_at=0 WHERE location_id=?1",
                [b.0.as_slice()],
            )?)
        })
        .unwrap();
    m.layer.evict_expired().unwrap();
    m.reclaim_everything();
    assert_eq!(readable(&m, &ids), 12, "暂停期间淘汰掉了唯一的好副本");
}

#[test]
fn replicas_deleted_during_a_check_do_not_count_as_missing() {
    let m = Multi::new(2, copies(2));
    let (ids, objs) = blobs(&m, 30);
    let a = lid(0);
    // A 上真丢了一份，属于留着的文件。
    remove_files(&m, a, &objs[29..]);
    // 检查开始之后删掉 12 个文件并回收：它们的副本记录和文件都没了。
    let mut once = false;
    let r = m
        .layer
        .check_with(&mut |_, _| {
            if !once {
                once = true;
                for id in &ids[..12] {
                    m.layer.delete(*id).unwrap();
                }
                m.reclaim_everything();
            }
            true
        })
        .unwrap();
    assert!(r.paused.is_empty(), "检查期间删掉的副本让 A 暂停了");
    assert_eq!(r.missing, vec![(objs[29], a)]);
    assert!(r.lost.is_empty(), "检查期间删掉的文件被判为丢失");
    assert_eq!(r.quarantined_count, 1);
    assert_eq!(m.layer.last_check().unwrap().unwrap().missing, 1);
}

#[test]
fn a_file_check_finishing_during_a_resume_does_not_hold_again() {
    use std::sync::mpsc;
    let m = Multi::new(2, copies(2));
    let (ids, objs) = blobs(&m, 12);
    let a = lid(0);
    let mut files = remove_files(&m, a, &objs);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    // 照常修复按 object 的顺序处理：第一个处理的是 `x`。
    let (i, x) = objs.iter().enumerate().min_by_key(|(_, o)| **o).unwrap();
    let runs = crate::data::VerifyRuns::default();
    let run = runs.begin(&m.layer, ids[i]).unwrap().unwrap();
    // 单个文件的核对读完了两份（A 上丢失），还没修复。
    assert!(run.step(&m.layer));
    assert!(run.step(&m.layer));
    // 之后 `x` 在 A 上的文件被放回：照常修复读到它是好的，不再暂缓。
    files.retain(|(o, _)| o == x);
    put_back(&m, a, files);
    let (reached, wait_reached) = mpsc::channel();
    let (release, wait_release) = mpsc::channel::<()>();
    let layer = &m.layer;
    std::thread::scope(|s| {
        let resume = s.spawn(move || {
            layer
                .resume_repair_with(a, &mut |done, _| {
                    // 处理完 `x` 之后停一下。
                    if done == 1 {
                        reached.send(()).unwrap();
                        wait_release.recv().unwrap();
                    }
                    true
                })
                .unwrap()
        });
        wait_reached.recv().unwrap();
        let settle = s.spawn(|| while run.step(layer) {});
        std::thread::sleep(Duration::from_millis(100));
        release.send(()).unwrap();
        let r = resume.join().unwrap();
        assert_eq!((r.quarantined_count, r.fine), (11, 1));
        settle.join().unwrap();
    });
    // 单个文件的核对在照常修复之后才下结论：暂停已经解除，它重新读 `x` 也是好的，不再暂缓。
    assert_eq!(m.layer.repair_pauses().unwrap(), vec![]);
    assert_eq!(m.quarantined().len(), 11);
    assert!(!m.quarantined().contains_key(&(*x, a)));
}

#[test]
fn a_file_check_cancelled_while_waiting_for_a_resume_repairs_nothing() {
    use std::sync::mpsc;
    let m = Multi::new(2, copies(2));
    let (_, objs) = blobs(&m, 12);
    let (a, b) = (lid(0), lid(1));
    remove_files(&m, a, &objs);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    // 单个文件的核对：另一个文件，B 上那份坏了（B 没有暂停，本来会隔离它）。
    let (ids, other) = blobs(&m, 1);
    let (i, o) = (0, &other[0]);
    m.controls[1].overwrite_directly(*o, b"garbage".to_vec());
    let runs = crate::data::VerifyRuns::default();
    let run = runs.begin(&m.layer, ids[i]).unwrap().unwrap();
    assert!(run.step(&m.layer));
    assert!(run.step(&m.layer));
    let (reached, wait_reached) = mpsc::channel();
    let (release, wait_release) = mpsc::channel::<()>();
    let layer = &m.layer;
    std::thread::scope(|s| {
        let resume = s.spawn(move || {
            layer
                .resume_repair_with(a, &mut |done, _| {
                    if done == 1 {
                        reached.send(()).unwrap();
                        wait_release.recv().unwrap();
                    }
                    true
                })
                .unwrap()
        });
        wait_reached.recv().unwrap();
        let settle = s.spawn(|| while run.step(layer) {});
        std::thread::sleep(Duration::from_millis(100));
        // 它在等照常修复做完：这时取消，之后就不修复。
        runs.cancel(ids[i]);
        release.send(()).unwrap();
        resume.join().unwrap();
        settle.join().unwrap();
    });
    let r = runs.report(&m.layer, ids[i]).unwrap();
    assert_eq!(
        (r.phase, r.corrupt),
        (crate::data::VerifyPhase::Cancelled, 1)
    );
    assert!(!m.quarantined().contains_key(&(*o, b)));
}

#[test]
fn a_file_check_waiting_behind_a_stalled_resume_stops_when_cancelled() {
    use std::sync::mpsc;
    let m = Multi::new(2, copies(2));
    let (_, objs) = blobs(&m, 12);
    let a = lid(0);
    remove_files(&m, a, &objs);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    let (ids, _) = blobs(&m, 1);
    let runs = crate::data::VerifyRuns::default();
    let run = runs.begin(&m.layer, ids[0]).unwrap().unwrap();
    assert!(run.step(&m.layer));
    assert!(run.step(&m.layer));
    let (reached, wait_reached) = mpsc::channel();
    let (release, wait_release) = mpsc::channel::<()>();
    let layer = &m.layer;
    std::thread::scope(|s| {
        // 照常修复停在两份之间（暂停着或者等限速），不知道要停多久。
        let resume = s.spawn(move || {
            layer
                .resume_repair_with(a, &mut |done, _| {
                    if done == 1 {
                        reached.send(()).unwrap();
                        wait_release.recv().unwrap();
                    }
                    true
                })
                .unwrap()
        });
        wait_reached.recv().unwrap();
        let settle = s.spawn(|| while run.step(layer) {});
        std::thread::sleep(Duration::from_millis(100));
        assert!(!settle.is_finished(), "等照常修复做完再修复");
        // 取消之后不再等：照常修复还停着，它也停下。
        runs.cancel(ids[0]);
        let start = std::time::Instant::now();
        while !settle.is_finished() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let stopped = settle.is_finished();
        release.send(()).unwrap();
        resume.join().unwrap();
        settle.join().unwrap();
        assert!(stopped, "取消之后还在等照常修复");
    });
    let r = runs.report(&m.layer, ids[0]).unwrap();
    assert_eq!(r.phase, crate::data::VerifyPhase::Cancelled);
}

#[test]
fn a_held_or_unrepairable_corrupt_replica_is_not_noted_again_when_read() {
    let m = Multi::new(2, copies(2));
    let (ids, objs) = blobs(&m, 13);
    let a = lid(0);
    // A 暂停着：11 份丢失，objs[0] 在 A 上那份损坏、暂缓修复。
    remove_files(&m, a, &objs[1..12]);
    m.controls[0].overwrite_directly(objs[0], b"garbage".to_vec());
    let r = m.layer.check().unwrap();
    assert_eq!((r.paused.clone(), r.held), (vec![a], 12));
    // 读它（从 B 读到好的）：A 上那份已经知道有问题、暂缓修复，不再记下，免得维护循环
    // 每一轮都核对一次什么也改不了的 object。
    assert_eq!(m.layer.read_at(ids[0], 0, 6).unwrap(), b"abcdef");
    assert!(!m.layer.has_suspects());
    // 两份都坏的：没有好副本，修复不了，也不记下（之后的检查报告为丢失）。
    m.controls[0].overwrite_directly(objs[12], b"garbage".to_vec());
    m.controls[1].overwrite_directly(objs[12], b"garbage".to_vec());
    assert!(m.layer.read_at(ids[12], 0, 6).is_err());
    assert!(!m.layer.has_suspects());
}

#[test]
fn resuming_counts_only_what_the_last_check_found_into_its_record() {
    let m = Multi::new(2, copies(2));
    let (_, objs) = blobs(&m, 13);
    let a = lid(0);
    remove_files(&m, a, &objs[1..]);
    assert_eq!(m.layer.check().unwrap().paused, vec![a]);
    // 上次检查之后读到 A 上 objs[0] 损坏，核对之后暂缓修复。
    m.clock.advance(Duration::from_secs(5));
    m.controls[0].overwrite_directly(objs[0], b"garbage".to_vec());
    m.layer.note_suspect(objs[0], &[a]);
    assert_eq!(
        m.layer
            .recheck_suspects_with(&mut |_, _| true)
            .unwrap()
            .held,
        1
    );
    let r = m.layer.resume_repair_with(a, &mut |_, _| true).unwrap();
    assert_eq!(r.quarantined_count, 13);
    // 记进上次检查的只是它发现的那 12 份。
    let last = m.layer.last_check().unwrap().unwrap();
    assert_eq!(
        (last.missing, last.corrupt, last.quarantined_count),
        (12, 0, 12)
    );
}
