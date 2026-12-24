//! 整批地读副本时的先后：按记下副本的先后，不按随机的 object id；检查再把每一小批按驱动说的位置排。
//! 机械硬盘上磁头少来回跑。

use std::time::Duration;

use rusqlite::params;

use super::encryption::World;
use super::multi_location::{Multi, copies, lid};
use crate::clock::Clock;
use crate::data::BlobId;
use crate::storage::ObjectId;

const DAY: u64 = 24 * 3600 * 1000;

/// 一个接一个写 `n` 个各只有一个 object 的 blob，按写的先后返回。
fn written(m: &Multi, n: usize) -> (Vec<BlobId>, Vec<ObjectId>) {
    (0..n)
        .map(|_| {
            let id = m.layer.create().unwrap();
            m.layer.write_at(id, 0, b"abcdef").unwrap();
            m.flush(id).unwrap();
            let object = m.meta.with(|c| {
                Ok(c.query_row(
                    "SELECT object_id FROM slice WHERE blob_id=?1",
                    [id.0.as_slice()],
                    |r| r.get::<_, [u8; 16]>(0),
                )?)
            });
            (id, ObjectId(object.unwrap()))
        })
        .unzip()
}

/// 从开始记到现在，第 `i` 个存储位置上依次读了哪些。
fn reads(m: &Multi, i: usize) -> Vec<ObjectId> {
    let log = m.controls[i].take_reads();
    log.into_iter().map(|(o, _)| o).collect()
}

#[test]
fn a_check_reads_in_the_order_the_copies_were_recorded() {
    let m = Multi::new(2, copies(2));
    let (_, objects) = written(&m, 30);
    for c in &m.controls {
        c.log_reads();
    }
    assert_eq!(m.layer.check().unwrap().good, 60);
    assert_eq!(reads(&m, 0), objects);
    assert_eq!(reads(&m, 1), objects);
}

/// 驱动说得出在盘上哪里的，每一小批按位置读；说不出的排在这一批最后。批和批之间仍是记下的先后。
#[test]
fn a_check_reads_each_batch_in_the_order_it_lies_on_the_disk() {
    let batch = crate::data::BY_POSITION;
    let m = Multi::new(2, copies(2));
    let (_, objects) = written(&m, batch);
    // 0 号上越早写的越靠后，每十个里有一个说不出；1 号都说不出。
    let known = |i: usize| i % 10 != 3;
    for (i, o) in objects.iter().enumerate().filter(|(i, _)| known(*i)) {
        m.controls[0].set_position(*o, (batch - i) as u64);
    }
    for c in &m.controls {
        c.log_reads();
    }
    assert_eq!(m.layer.check().unwrap().good, 2 * batch);
    // 两个存储位置各一份，所以一批里 0 号的占一半。
    let mut want = Vec::new();
    for half in [0..batch / 2, batch / 2..batch] {
        want.extend(half.clone().rev().filter(|i| known(*i)));
        want.extend(half.filter(|i| !known(*i)));
    }
    let want: Vec<_> = want.into_iter().map(|i| objects[i]).collect();
    assert_eq!(reads(&m, 0), want);
    assert_eq!(reads(&m, 1), objects);
}

/// 几天没核对的才分先后：同一天核对的之间差几个小时，不值得为它来回跑。
#[test]
fn a_periodic_check_goes_by_the_day_and_within_it_by_when_the_copies_were_recorded() {
    let m = Multi::new(1, copies(1));
    super::record_locations(&m.meta, [(lid(0), "loc0")]);
    let (_, objects) = written(&m, 30);
    m.clock.advance(Duration::from_millis(60 * DAY));
    let today = m.clock.now().0 / DAY * DAY;
    // 每三个里：一个 40 天前核对过，一个 50 天前，一个从来没有。同一天里越早写的核对得越晚。
    m.meta
        .with(|c| {
            for (i, o) in objects.iter().enumerate() {
                let days = [Some(40), Some(50), None][i % 3];
                let at = days.map(|d| (today - d * DAY) as i64 + 1000 - i as i64);
                c.execute(
                    "UPDATE replica SET verified_at=?2 WHERE object_id=?1",
                    params![o.0.as_slice(), at],
                )?;
            }
            Ok(())
        })
        .unwrap();
    m.controls[0].log_reads();
    let r = m.layer.periodic_check_with(&mut |_, _| true).unwrap();
    assert_eq!(r.good, 30);
    let every_third = |from: usize| objects.iter().skip(from).step_by(3).copied();
    let want: Vec<_> = [2, 1, 0].into_iter().flat_map(every_third).collect();
    assert_eq!(reads(&m, 0), want);
}

#[test]
fn reconciling_copies_in_the_order_the_objects_were_written() {
    // 只调和策略变了的那些，和全部调和。
    for some in [true, false] {
        let m = Multi::new(2, copies(1));
        m.set_offline(1, true);
        let (blobs, objects) = written(&m, 30);
        m.set_offline(1, false);
        m.set_policy(copies(2));
        m.controls[0].log_reads();
        let r = if some {
            m.layer.invalidate(&blobs);
            m.layer.reconcile_invalidated_with(&mut |_, _| true)
        } else {
            m.layer.reconcile()
        };
        assert_eq!(r.unwrap().copied, 30);
        assert_eq!(reads(&m, 0), objects, "只调和一部分：{some}");
    }
}

#[test]
fn copies_are_rewritten_in_the_order_they_were_recorded() {
    let mut w = World::new(1);
    w.add("a", false);
    for i in 0..5 {
        w.write(i, 9000);
    }
    // 按记下的先后，每份是不是已经加密了。
    let encrypted = |w: &World| -> Vec<bool> {
        let list = w.r().meta.with(|c| {
            let mut st = c.prepare("SELECT key_id <> zeroblob(16) FROM replica ORDER BY rowid")?;
            let rows = st.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        });
        list.unwrap()
    };
    w.master();
    crate::encryption::set_encrypted(&w.r().layer, "a", true).unwrap();
    w.r()
        .layer
        .rewrite_copies_with(&mut |done, total| {
            let now = encrypted(&w);
            assert_eq!(now.len(), total);
            assert!(now.iter().enumerate().all(|(i, e)| *e == (i < done)));
            true
        })
        .unwrap();
    assert!(encrypted(&w).iter().all(|e| *e));
}
