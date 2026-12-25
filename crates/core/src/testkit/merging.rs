//! 合并：真的目录、真的元数据库文件，段文件和本地目录混着用。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use proptest::prelude::*;

use super::encryption::{PLAINTEXT, World, confirm, content, files};
use super::merge_rounds::{Shim, shimmed};
use crate::benchmark;
use crate::data::{BlobId, MergeAsk, MergeReport};
use crate::encryption;
use crate::keys;
use crate::locations;
use crate::placement::{
    CacheRequirement, DesiredState, LocationInfo, Locations as _, MinCopies, Policy,
    ReplicaRequirementClause, Selector,
};
use crate::storage::{
    Config, Driver as _, LocationId, MergeUrgency, ObjectId, ObjectStore, TunedDriver, Tuning,
    builtin_drivers,
};

pub const SEGMENTS: &str = "local-segments";

/// 几十 KiB 的段文件：几个小文件就能写满几个。
pub fn small() -> Tuning {
    Tuning {
        segment: 48 << 10,
        batch: 16 << 10,
        spare: 4096,
        margin: 4096,
        records: 4000,
        ..Tuning::default()
    }
}

pub fn world(copies: usize) -> World {
    let mut w = World::new(copies);
    let mut drivers = builtin_drivers();
    drivers.retain(|d| d.info().name != SEGMENTS);
    drivers.push(Arc::new(TunedDriver(small())));
    w.drivers = drivers;
    w
}

impl World {
    /// 常驻进程自己做的那样：到时候该合并的都合并掉，直到没有了。
    fn merge_due(&self) -> MergeReport {
        let l = &self.r().layer;
        let mut out = MergeReport::default();
        for _ in 0..20 {
            self.look();
            if !l.wants_merge() {
                break;
            }
            let r = l.merge_with(MergeAsk::Due, &mut |_, _| true).unwrap();
            out.at.extend(r.at);
        }
        out
    }

    /// 重新查一次空间，和常驻进程的巡视一样。
    pub fn look(&self) {
        for l in self.r().layer.location_view() {
            if let Some(s) = self.r().layer.store_of(l.id) {
                let _ = s.stat();
            }
        }
    }

    pub fn held(&self, name: &str) -> Option<u64> {
        self.look();
        let mut all = self.r().live.locations().into_iter();
        all.find(|l| l.name == name).unwrap().reclaimable
    }

    pub fn remove(&self, id: BlobId) {
        self.r().layer.delete(id).unwrap();
    }

    /// 这个存储位置上的文件里（不算元数据库快照）找得到没有加密的内容。
    pub fn shows_plaintext(&self, name: &str) -> bool {
        let dir = self.location_dir(name);
        ["segment", "incoming", "object"]
            .iter()
            .flat_map(|d| files(&dir.join(d)))
            .any(|f| {
                let bytes = std::fs::read(f).unwrap();
                bytes.windows(PLAINTEXT.len()).any(|w| w == PLAINTEXT)
            })
    }

    /// 拔下来又插上：旧的实例没来得及落盘的都没有了。
    pub fn replug(&self, name: &str) {
        self.replug_after(name, |_| {});
    }

    /// 同上，拔下来的时候对目录做些什么。
    pub fn replug_after(&self, name: &str, change: impl FnOnce(&std::path::Path)) {
        let (dir, away) = (self.location_dir(name), self.location_dir("away"));
        let online = || {
            self.r()
                .live
                .bring_online(&self.r().layer, &self.drivers, name)
        };
        std::fs::rename(&dir, &away).unwrap();
        assert!(online().is_err());
        change(&away);
        std::fs::rename(&away, &dir).unwrap();
        online().unwrap();
    }

    /// 进程这时被强行结束的话盘上是什么样：没有写下去的都没有了。
    fn as_if_killed(&self, name: &str, loc: LocationId) -> Box<dyn ObjectStore> {
        let dir = self.location_dir(name);
        let copy = self.location_dir("copy");
        std::fs::create_dir_all(copy.join("segment")).unwrap();
        std::fs::copy(dir.join(".location"), copy.join(".location")).unwrap();
        for f in files(&dir.join("segment")) {
            std::fs::copy(&f, copy.join("segment").join(f.file_name().unwrap())).unwrap();
        }
        let config = Config::new().with("path", copy.to_str().unwrap());
        let store = TunedDriver(small()).open(&config).unwrap();
        store.claim(loc).unwrap();
        store
    }

    pub fn bytes_on(&self, name: &str) -> u64 {
        let all = files(&self.location_dir(name).join("segment"));
        all.iter().map(|f| f.metadata().unwrap().len()).sum()
    }
}

/// 回收说删掉了、去掉了记录的，进程这时被强行结束也不会又出现：不然没有人记得还要删它。
#[test]
fn what_reclaiming_has_forgotten_stays_deleted_if_the_process_dies_then() {
    let mut w = world(1);
    let loc = w.add_with("s", SEGMENTS, false);
    let all: Vec<_> = (0..20).map(|i| w.write(i, 4000)).collect();
    let objects = |w: &World| -> Vec<ObjectId> {
        let rows = |c: &mut rusqlite::Connection| {
            let mut q = c.prepare("SELECT object_id FROM replica")?;
            let ids = q.query_map([], |r| r.get::<_, [u8; 16]>(0))?;
            Ok(ids.collect::<Result<Vec<_>, _>>()?)
        };
        let ids = w.r().meta.with(rows).unwrap();
        ids.into_iter().map(ObjectId).collect()
    };
    let before = objects(&w);
    all[..5].iter().for_each(|f| w.remove(f.0));
    assert_eq!(w.reclaim(), 5);
    let store = w.as_if_killed("s", loc);
    let left = objects(&w);
    assert_eq!((before.len(), left.len()), (20, 15));
    for id in before {
        assert_eq!(store.get(id).is_ok(), left.contains(&id), "{id}");
    }
}

/// 盘在回收中间拔下来又插上：旧的实例删掉的没有落盘，新的实例说“都落盘了”不算数。
#[test]
fn a_disk_replugged_during_reclaim_forgets_no_delete() {
    let mut w = world(1);
    w.master();
    w.add_with("s", SEGMENTS, false);
    let all: Vec<_> = (0..12).map(|i| w.write(i, 9000)).collect();
    encryption::set_encrypted(&w.r().layer, "s", true).unwrap();
    w.rewrite();
    w.clock.advance(Duration::from_secs(3600));
    let l = &w.r().layer;
    let r = l.reclaim_with(&mut |done, _| {
        if done == 8 {
            w.replug("s");
        }
        true
    });
    // 换之前删掉的都留着，下次再删。
    assert_eq!(l.pending_delete_count().unwrap(), 8, "{r:?}");
    assert_eq!(w.reclaim(), 8);
    w.merge_due();
    w.assert_reads(&all);
    assert_eq!(w.status("s").old_content, None);
    assert!(!w.shows_plaintext("s"));
}

/// 做去掉旧内容的那一遍时盘拔下来又插上：没有落盘的删除又回来了，不能接着做完就说没有了。
#[test]
fn a_disk_replugged_during_the_pass_starts_it_again() {
    for at in 1.. {
        let mut w = world(1);
        w.master();
        w.add_with("s", SEGMENTS, false);
        let mut all: Vec<_> = (0..16).map(|i| w.write(i, 9000)).collect();
        encryption::set_encrypted(&w.r().layer, "s", true).unwrap();
        w.rewrite();
        for i in (0..4).rev() {
            w.remove(all.remove(i * 4).0);
        }
        w.reclaim();
        let mut n = 0;
        let r = w.r().layer.merge_with(MergeAsk::Due, &mut |_, _| {
            n += 1;
            if n == at {
                w.replug("s");
            }
            true
        });
        if n < at {
            assert!(at > 2, "一步就做完了，没有测到");
            break;
        }
        // 第一步之前换的，从头到尾都是新的。
        if at > 1 {
            assert!(r.unwrap().at[0].why.is_some());
            assert!(w.status("s").old_content.is_some());
        }
        w.merge_due();
        assert_eq!(w.status("s").old_content, None);
        assert!(!w.shows_plaintext("s"));
        w.assert_reads(&all);
    }
}

/// 测速用的临时数据也一样：去掉登记时，删除都落盘了。
#[test]
fn what_a_speed_test_wrote_stays_deleted_if_the_process_dies_then() {
    let mut w = world(1);
    let loc = w.add_with("s", SEGMENTS, false);
    // 这个段文件里有在用的，不会因为整个用不着就删掉。
    let kept = w.write(1, 2000);
    let opts = benchmark::Options {
        limits: Some(benchmark::Limits {
            probe: 4 << 10,
            large_bytes: 8 << 10,
            small_count: 2,
            rounds: 1,
            ..Default::default()
        }),
        now: {
            let n = AtomicU32::new(0);
            Arc::new(move || Duration::from_millis(200) * n.fetch_add(1, Ordering::Relaxed))
        },
    };
    let r = w.r();
    benchmark::test_location(&r.layer, &r.live, loc, &opts, &|| false, &mut |_, _| true).unwrap();
    assert_eq!(r.layer.pending_delete_count().unwrap(), 0);
    let store = w.as_if_killed("s", loc);
    let held = store.stat().unwrap().reclaimable;
    assert!(held > Some(0) && held == w.held("s"), "{held:?}");
    w.assert_reads(&[kept]);
}

#[test]
fn what_is_half_unused_is_merged_by_itself_and_the_rest_on_request() {
    let mut w = world(1);
    w.add_with("s", SEGMENTS, false);
    let all: Vec<_> = (0..40).map(|i| w.write(i, 4000)).collect();
    assert_eq!(w.held("s"), Some(0));
    assert_eq!(w.merge_due().at, []);
    // 每个段文件里都删掉一点：平时不动它。
    let (gone, kept): (Vec<_>, Vec<_>) =
        all.iter().cloned().enumerate().partition(|x| x.0 % 5 == 0);
    gone.iter().for_each(|(_, f)| w.remove(f.0));
    assert_eq!(w.reclaim(), 8);
    let held = w.held("s").unwrap();
    assert!(held > 8 * 3500, "{held}");
    assert_eq!(w.merge_due().at, []);
    assert_eq!(w.held("s"), Some(held));
    // 要求了就都腾出来。
    let before = w.bytes_on("s");
    let s = locations::by_name(&w.r().meta, "s").unwrap().id;
    let now = |w: &World| {
        let ask = MergeAsk::Now(Some(s));
        w.r().layer.merge_with(ask, &mut |_, _| true).unwrap()
    };
    let r = now(&w);
    assert!(r.freed() >= held && r.at[0].why.is_none(), "{r:?}");
    assert!(w.bytes_on("s") < before - held / 2);
    assert_eq!(w.held("s"), Some(0));
    let kept: Vec<_> = kept.into_iter().map(|(_, f)| f).collect();
    w.assert_reads(&kept);
    // 删掉一大半：自己就合并。
    let (gone, kept) = kept.split_at(24);
    gone.iter().for_each(|f| w.remove(f.0));
    w.reclaim();
    let held = w.held("s").unwrap();
    let r = w.merge_due();
    assert!(r.freed() > 0, "{held} {r:?}");
    assert!(w.held("s").unwrap() < 24 << 10);
    w.assert_reads(kept);
    w.assert_check_is_clean();
    // 没有事做时一步也不做。
    let store = w.r().layer.store_of(s).unwrap();
    let calls = store.activity().0;
    assert_eq!(w.merge_due().at, []);
    assert_eq!(store.activity().0, calls);
}

#[test]
fn a_driver_that_frees_at_once_shows_and_does_nothing() {
    let mut w = world(1);
    let d = w.add("d", false);
    let (id, _) = w.write(1, 9000);
    w.remove(id);
    w.reclaim();
    assert_eq!((w.held("d"), w.r().layer.merge_state(d)), (None, None));
    assert!(!w.r().layer.wants_merge());
    let all = w
        .r()
        .layer
        .merge_with(MergeAsk::Now(None), &mut |_, _| true);
    assert_eq!(all.unwrap().message(), "合并：没有要合并的");
    let one = w
        .r()
        .layer
        .merge_with(MergeAsk::Now(Some(d)), &mut |_, _| true);
    assert!(one.unwrap_err().to_string().contains("不用合并"));
}

/// 启用加密，直到真的没有没加密的内容了：每一步之后都重新启动，状态一直如实说。
#[test]
fn encryption_is_not_called_done_before_the_old_content_is_merged_away() {
    let mut w = world(1);
    w.master();
    w.add_with("s", SEGMENTS, false);
    let all: Vec<_> = (0..12).map(|i| w.write(i, 9000)).collect();
    // 启用之前就删掉了的也算。
    w.remove(all[0].0);
    w.reclaim();
    let kept = &all[1..];
    encryption::set_encrypted(&w.r().layer, "s", true).unwrap();
    let told = |w: &World| w.status("s").old_content;
    assert!(told(&w).is_some());
    w.start();
    assert_eq!(w.rewrite().failed, 0);
    // 副本都换过来了，旧的还没有删：不能合并完就说没有了。
    assert_eq!(w.status("s").left_count, 0);
    w.merge_due();
    assert!(told(&w).is_some() && w.shows_plaintext("s"));
    w.start();
    assert!(w.reclaim() > 20);
    w.start();
    // 删掉了，内容还在。
    let old = told(&w).unwrap();
    assert!(w.shows_plaintext("s"), "测试没有测到要测的");
    assert_eq!(old.problem, None);
    // 做到一半取消，再重新启动。
    let mut steps = 0;
    let r = w.r().layer.merge_with(MergeAsk::Due, &mut |_, _| {
        steps += 1;
        steps < 1
    });
    assert!(r.unwrap().cancelled);
    assert!(told(&w).is_some());
    // 用户取消了的，过一阵才再试。
    assert!(!w.r().layer.wants_merge());
    w.start();
    assert!(told(&w).is_some());
    w.merge_due();
    assert_eq!(told(&w), None);
    assert!(!w.shows_plaintext("s"));
    w.assert_reads(kept);
    w.assert_check_is_clean();
    w.start();
    w.assert_reads(kept);
    assert_eq!(told(&w), None);
    // 之后删掉的都是加密的，不再说。
    w.remove(kept[0].0);
    w.reclaim();
    assert_eq!(told(&w), None);
    // 本地目录不说这些。
    w.add("d", false);
    encryption::set_encrypted(&w.r().layer, "d", true).unwrap();
    assert_eq!(told(&w), None);
    assert_eq!(w.status("d").old_content, None);
}

/// 都干净了之后，又删掉以前就隔离着的没有加密的副本：又有旧内容了，要再合并一遍。
#[test]
fn deleting_a_quarantined_plain_copy_later_counts_as_old_content_again() {
    let mut w = world(2);
    w.master();
    w.add("d", false);
    w.add_with("s", SEGMENTS, false);
    let all: Vec<_> = (0..6).map(|i| w.write(i, 9000)).collect();
    w.stop();
    let segment = files(&w.location_dir("s").join("segment"));
    let segment = segment.iter().find(|f| f.extension().is_some()).unwrap();
    let mut bytes = std::fs::read(segment).unwrap();
    let mut at = bytes.windows(PLAINTEXT.len());
    let at = at.position(|x| x == PLAINTEXT).unwrap();
    bytes[at + PLAINTEXT.len() + 5] ^= 1;
    std::fs::write(segment, bytes).unwrap();
    w.start();
    assert_eq!(w.r().layer.check().unwrap().quarantined_count, 1);
    encryption::set_encrypted(&w.r().layer, "s", true).unwrap();
    w.rewrite();
    w.reclaim();
    w.merge_due();
    let s = w.status("s");
    assert_eq!((s.old_content, s.plain_quarantined), (None, 1));
    assert!(w.shows_plaintext("s"));
    let every = crate::data::QuarantineSelection::All {
        location: None,
        until: None,
    };
    w.r().layer.delete_quarantined(&every).unwrap();
    w.reclaim();
    assert!(w.status("s").old_content.is_some());
    w.merge_due();
    assert_eq!(w.status("s").old_content, None);
    assert!(!w.shows_plaintext("s"));
    w.assert_reads(&all);
}

/// 一开始就加密的没有旧内容。
#[test]
fn a_location_encrypted_from_the_start_has_no_old_content() {
    let mut w = world(1);
    w.master();
    w.add_with("s", SEGMENTS, true);
    assert_eq!(w.status("s").old_content, None);
    let (id, _) = w.write(1, 9000);
    w.remove(id);
    w.reclaim();
    assert_eq!(w.status("s").old_content, None);
    assert!(!w.shows_plaintext("s"));
}

#[test]
fn a_suspected_leak_lasts_until_what_the_old_key_opens_is_merged_away() {
    let mut w = world(1);
    w.master();
    w.add_with("s", SEGMENTS, true);
    let all: Vec<_> = (0..6).map(|i| w.write(i, 9000)).collect();
    // 说泄露之前就用旧密钥加密、删掉了的，也打得开。
    w.remove(all[0].0);
    w.reclaim();
    let old: Vec<u8> = {
        let f = files(&w.location_dir("s").join("segment"));
        // 正在写的那个：重写出来的新的也接在里面，不会因为整个用不着就删掉。
        let f = f.iter().rfind(|f| f.extension().is_some()).unwrap();
        let bytes = std::fs::read(f).unwrap();
        bytes[bytes.len() / 2..bytes.len() / 2 + 64].to_vec()
    };
    let next = keys::prepare_master(&w.r().meta, true).unwrap();
    confirm(&w.r().meta, next);
    encryption::change_master(&w.r().layer, true).unwrap();
    assert!(w.status("s").old_content.is_some());
    w.rewrite();
    w.reclaim();
    let leak = |w: &World| {
        crate::snapshot::take(&w.r().layer, &mut |_, _| true).unwrap();
        encryption::upkeep(&w.r().layer);
        encryption::upkeep(&w.r().layer);
        encryption::status(&w.r().meta).unwrap().leak
    };
    let has_old = |w: &World| {
        let mut all = files(&w.location_dir("s").join("segment")).into_iter();
        all.any(|f| {
            let bytes = std::fs::read(f).unwrap();
            bytes.windows(old.len()).any(|x| x == old)
        })
    };
    assert!(leak(&w).is_some() && w.status("s").leaked && has_old(&w));
    w.start();
    assert!(leak(&w).is_some());
    w.merge_due();
    assert_eq!(w.status("s").old_content, None);
    assert_eq!((leak(&w), has_old(&w)), (None, false));
    w.assert_reads(&all[1..]);
}

/// 有段文件读不懂、留着没有动时，一直说还有旧内容和原因，重新启动之后也说。
#[test]
fn a_segment_that_cannot_be_merged_keeps_the_warning() {
    let mut w = world(1);
    w.master();
    w.add_with("s", SEGMENTS, false);
    let all: Vec<_> = (0..12).map(|i| w.write(i, 9000)).collect();
    w.stop();
    // 最后一个段文件的末尾接上一大段认不出的。
    let last = files(&w.location_dir("s").join("segment"));
    let last = last.iter().rfind(|f| f.extension().is_some()).unwrap();
    let mut bytes = std::fs::read(last).unwrap();
    bytes.extend(std::iter::repeat_n(7u8, 60 << 20));
    std::fs::write(last, bytes).unwrap();
    w.start();
    w.assert_reads(&all);
    encryption::set_encrypted(&w.r().layer, "s", true).unwrap();
    w.rewrite();
    w.reclaim();
    let r = w.merge_due();
    assert!(r.at.iter().any(|a| a.why.is_some()), "{r:?}");
    let name = last.file_name().unwrap().to_str().unwrap();
    let told = |w: &World| w.status("s").old_content.unwrap().problem.unwrap();
    assert!(told(&w).contains(name), "{}", told(&w));
    assert!(w.shows_plaintext("s"));
    let state = |w: &World| {
        let id = locations::by_name(&w.r().meta, "s").unwrap().id;
        w.r().layer.merge_state(id).unwrap().problem
    };
    assert_eq!(state(&w), Some(told(&w)));
    // 不会一直反复试。
    w.look();
    assert!(!w.r().layer.wants_merge());
    w.start();
    assert_eq!(state(&w), Some(told(&w)));
    w.merge_due();
    assert_eq!(state(&w), Some(told(&w)));
    w.assert_reads(&all);
}

/// 启用加密之前就都删掉了的，也可能在合并不了的段文件里：显示的“还占着多少”是 0，不说明没有。
#[test]
fn what_was_deleted_from_a_damaged_segment_before_encrypting_is_told() {
    for whole in [false, true] {
        let mut w = world(1);
        w.master();
        w.add_with("s", SEGMENTS, false);
        let gone: Vec<_> = (0..3).map(|i| w.write(i, 9000)).collect();
        w.stop();
        let last = files(&w.location_dir("s").join("segment"));
        let last = last.iter().rfind(|f| f.extension().is_some()).unwrap();
        let mut bytes = std::fs::read(last).unwrap();
        bytes.extend(std::iter::repeat_n(7u8, 60 << 20));
        if whole {
            // 里面的 object 一个也认不出，只剩内容。
            for at in (0..64 << 10).step_by(64) {
                if bytes[at..at + 64]
                    .windows(PLAINTEXT.len())
                    .all(|x| x != PLAINTEXT)
                {
                    bytes[at] ^= 0x55;
                }
            }
        }
        std::fs::write(last, bytes).unwrap();
        w.start();
        gone.iter().for_each(|f| w.remove(f.0));
        w.reclaim();
        assert_eq!(w.r().layer.pending_delete_count().unwrap(), 0);
        encryption::set_encrypted(&w.r().layer, "s", true).unwrap();
        w.rewrite();
        w.merge_due();
        w.look();
        assert!(w.shows_plaintext("s"), "测试没有测到要测的");
        assert!(w.status("s").old_content.is_some(), "{whole}");
    }
}

/// 说“没有旧内容了”只凭驱动明说的，不凭完成了一遍合并、也不凭显示用的数：做到一半的临时文件删不掉时也算有。
#[test]
fn a_half_merged_file_that_cannot_be_removed_keeps_the_warning() {
    let mut w = world(1);
    w.master();
    let loc = w.add_with("s", SEGMENTS, false);
    let mut all: Vec<_> = (0..40).map(|i| w.write(i, 4000)).collect();
    for i in (0..10).rev() {
        w.remove(all.remove(i * 4).0);
    }
    w.reclaim();
    // 做到一半：`incoming/` 里有抄过去的，这时没有加密。
    let store = w.r().layer.store_of(loc).unwrap();
    store.merge_step(1, MergeUrgency::All).unwrap();
    let incoming = w.location_dir("s").join("incoming");
    let half = files(&incoming).pop().unwrap();
    std::fs::remove_file(&half).unwrap();
    std::fs::create_dir(&half).unwrap();
    std::fs::write(half.join("x"), PLAINTEXT).unwrap();
    store.abandon_merge();
    encryption::set_encrypted(&w.r().layer, "s", true).unwrap();
    w.rewrite();
    w.reclaim();
    w.merge_due();
    let old = w.status("s").old_content.unwrap();
    assert!(old.problem.unwrap().contains("删不掉"));
    // 能删掉了，就没有了。
    std::fs::remove_dir_all(&half).unwrap();
    w.r().layer.forget_merge_rests();
    w.merge_due();
    assert_eq!(w.status("s").old_content, None);
    assert!(!w.shows_plaintext("s"));
    w.assert_reads(&all);
}

/// 元数据库换回启用加密、合并完之前的，或者合并完之前拷走的盘换了回来：重新说还有，直到再合并一遍。
#[test]
fn an_older_database_does_not_make_old_content_forgotten() {
    let mut w = world(1);
    w.master();
    w.add_with("s", SEGMENTS, false);
    let all: Vec<_> = (0..6).map(|i| w.write(i, 9000)).collect();
    w.stop();
    let old_db = std::fs::read(w.db()).unwrap();
    w.start();
    encryption::set_encrypted(&w.r().layer, "s", true).unwrap();
    w.rewrite();
    w.reclaim();
    assert!(w.shows_plaintext("s"));
    w.stop();
    for f in files(w.dir.path()) {
        let name = f.file_name().unwrap().to_str().unwrap().to_string();
        if name.starts_with("fs.db") {
            std::fs::remove_file(f).unwrap();
        }
    }
    std::fs::write(w.db(), old_db).unwrap();
    w.start();
    let s = w.status("s");
    assert!(
        s.encrypted && s.unchecked && s.old_content.is_some(),
        "{s:?}"
    );
    // 没有查过之前不算合并干净了。
    w.merge_due();
    w.r()
        .layer
        .merge_with(MergeAsk::Now(None), &mut |_, _| true)
        .unwrap();
    assert!(w.status("s").old_content.is_some());
    w.r().layer.check().unwrap();
    w.rewrite();
    w.reclaim();
    w.start();
    w.merge_due();
    assert_eq!(w.status("s").old_content, None);
    w.assert_reads(&all);
}

/// 在每一步取消、暂停：读到的都对，做到一半的扔掉了，之后照样做得完。
#[test]
fn a_merge_can_stop_at_every_step() {
    let mut w = world(1);
    w.add_with("s", SEGMENTS, false);
    let all: Vec<_> = (0..40).map(|i| w.write(i, 4000)).collect();
    let (gone, kept): (Vec<_>, Vec<_>) =
        all.iter().cloned().enumerate().partition(|x| x.0 % 4 == 0);
    gone.iter().for_each(|(_, f)| w.remove(f.0));
    w.reclaim();
    let kept: Vec<_> = kept.into_iter().map(|(_, f)| f).collect();
    for stop in 1.. {
        let mut n = 0;
        let ask = MergeAsk::Now(None);
        let r = w.r().layer.merge_with(ask, &mut |_, _| {
            n += 1;
            // 停着的时候别处照样读写。
            w.assert_reads(&kept[..2]);
            n < stop
        });
        let r = r.unwrap();
        assert_eq!(files(&w.location_dir("s").join("incoming")).len(), 0);
        w.assert_reads(&kept);
        if !r.cancelled {
            assert!(stop > 3, "一步就做完了，没有测到");
            break;
        }
    }
    assert_eq!(w.held("s"), Some(0));
    w.assert_check_is_clean();
    w.start();
    w.assert_reads(&kept);
}

/// 中途下线、排空、改成只读。
#[test]
fn a_merge_stops_when_its_location_is_taken_away() {
    for (to, goes_on) in [
        (DesiredState::Offline, false),
        (DesiredState::Drained, false),
        (DesiredState::ReadOnly, true),
    ] {
        let mut w = world(1);
        w.add_with("s", SEGMENTS, false);
        let all: Vec<_> = (0..40).map(|i| w.write(i, 4000)).collect();
        all[..32].iter().for_each(|f| w.remove(f.0));
        w.reclaim();
        w.look();
        assert!(w.r().layer.wants_merge());
        let done = AtomicBool::new(false);
        let mut calls = 0;
        let r = w.r().layer.merge_with(MergeAsk::Due, &mut |_, _| {
            calls += 1;
            if !done.swap(true, Ordering::Relaxed) {
                locations::set_desired(&w.r().meta, "s", to).unwrap();
                w.r().live.invalidate();
            }
            true
        });
        let r = r.unwrap();
        assert_eq!(
            r.at.iter().all(|a| a.why.is_none()),
            goes_on,
            "{to:?} {r:?}"
        );
        assert!(goes_on || calls == 1, "{to:?} {calls}");
        w.start();
        if to != DesiredState::Offline {
            w.assert_reads(&all[32..]);
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Write(u8, u8),
    Remove(u8),
    Reconcile,
    Reclaim,
    Evict,
    /// 到时候的，或者全部；这么多步之后取消。
    Merge(bool, u8),
    /// 同上，做到这一步时有一个存储位置出了这样的事。
    MergeWith(bool, u8, u8, Event),
    Now(u8, Event),
    /// 回收到这一条时。
    ReclaimWith(u8, u8, Event),
    Read(u8),
    Desired(u8, u8),
    Encrypt(u8, bool),
    Rewrite,
    Leak,
    Restart,
    Later(u8),
}

/// 一个存储位置上发生的，什么时候都可能。
#[derive(Clone, Copy, Debug)]
enum Event {
    /// 拔下来又插上。
    Replug,
    /// 拔下来的时候，最后一个段文件的末尾多了一大段认不出的：里面的都读得到，但不能合并。
    Damage,
    /// 忽然快没有空间了，或者又有了。
    Short(bool),
}

fn arb_event() -> impl Strategy<Value = Event> {
    prop_oneof![
        3 => Just(Event::Replug),
        1 => Just(Event::Damage),
        3 => any::<bool>().prop_map(Event::Short),
    ]
}

fn arb_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => (0u8..12, 1u8..6).prop_map(|(f, n)| Op::Write(f, n)),
        3 => (0u8..12).prop_map(Op::Remove),
        2 => Just(Op::Reconcile),
        3 => Just(Op::Reclaim),
        1 => Just(Op::Evict),
        5 => (any::<bool>(), prop_oneof![1u8..12, Just(u8::MAX)]).prop_map(|(d, n)| Op::Merge(d, n)),
        4 => (any::<bool>(), 1u8..8, 1u8..3, arb_event())
            .prop_map(|(d, n, l, e)| Op::MergeWith(d, n, l, e)),
        2 => (1u8..3, arb_event()).prop_map(|(l, e)| Op::Now(l, e)),
        2 => (0u8..20, 1u8..3, arb_event()).prop_map(|(n, l, e)| Op::ReclaimWith(n, l, e)),
        2 => (0u8..12).prop_map(Op::Read),
        2 => (0u8..3, 0u8..4).prop_map(|(l, d)| Op::Desired(l, d)),
        1 => (0u8..3, any::<bool>()).prop_map(|(l, on)| Op::Encrypt(l, on)),
        2 => Just(Op::Rewrite),
        1 => Just(Op::Leak),
        1 => Just(Op::Restart),
        1 => (0u8..100).prop_map(Op::Later),
    ]
}

const NAMES: [&str; 3] = ["d", "s1", "s2"];

/// 说“没有旧内容了”的加密的存储位置上，真的找不到没有加密的内容。
fn check_claims(w: &World) {
    let waiting = |name: &str| -> i64 {
        let sql = "SELECT (SELECT COUNT(*) FROM reclaim_queue g WHERE g.location_id=l.location_id
                             AND g.key_id<>l.key_id)
                        + (SELECT COUNT(*) FROM replica r WHERE r.location_id=l.location_id
                             AND r.key_id<>l.key_id)
                   FROM location l WHERE name=?1";
        w.r()
            .meta
            .with(|c| Ok(c.query_row(sql, [name], |r| r.get(0))?))
            .unwrap()
    };
    for name in NAMES {
        let s = w.status(name);
        assert!(name != "d" || s.old_content.is_none());
        if s.encrypted && s.left_count == 0 && s.old_content.is_none() && waiting(name) == 0 {
            assert!(!w.shows_plaintext(name), "{name} 说没有了，其实还有");
        }
    }
}

/// `damaged` 里记下不能合并的。
fn happen(w: &World, shim: &Shim, name: &str, e: Event, damaged: &mut BTreeSet<String>) {
    match e {
        Event::Replug => w.replug(name),
        Event::Damage => w.replug_after(name, |dir| {
            let all = files(&dir.join("segment"));
            let last = all.iter().filter(|f| f.extension().is_some()).max();
            if let Some(last) = last {
                let mut bytes = std::fs::read(last).unwrap();
                bytes.extend(std::iter::repeat_n(7u8, 600 << 10));
                std::fs::write(last, bytes).unwrap();
                damaged.insert(name.into());
            }
        }),
        Event::Short(on) => shim.capacity(name, on.then(|| w.bytes_on(name) + 3000)),
    }
    w.look();
    w.r().live.invalidate();
}

fn run(ops: &[Op]) {
    let mut w = world(1);
    let shim = shimmed(&mut w);
    let mut damaged = BTreeSet::new();
    let mut policy = Policy::new(vec![ReplicaRequirementClause::n_of(2, Selector::any())]);
    policy.min_copies = MinCopies::of(1);
    policy.read_cache = Some(CacheRequirement {
        clauses: vec![ReplicaRequirementClause::n_of(3, Selector::any())],
        ttl: Duration::from_secs(1800),
    });
    w.policy = Some(policy);
    w.master();
    w.add("d", false);
    w.add_with("s1", SEGMENTS, false);
    w.add_with("s2", SEGMENTS, false);
    for name in ["s1", "s2"] {
        w.reserve(name, 5000);
        shim.step(name, 5000);
    }
    let mut model: BTreeMap<u8, (BlobId, Vec<u8>)> = BTreeMap::new();
    let mut leaks = 0;
    for (i, op) in ops.iter().enumerate() {
        match *op {
            Op::Write(f, n) => {
                let data = content(
                    f.wrapping_mul(31).wrapping_add(i as u8),
                    usize::from(n) * 3000,
                );
                let l = &w.r().layer;
                let id = model.get(&f).map_or_else(|| l.create().unwrap(), |x| x.0);
                l.write_at(id, 0, &data).unwrap();
                // 可能没有能写的存储位置：没有提交的留在内存里，这里不再管它。
                if let Err(e) = l.flush(id) {
                    // 写下去不会触到保留空间的才算能写；对象自己的开销留得宽一点。
                    let need = data.len() as u64 + 2000;
                    let takes = |l: &LocationInfo| {
                        l.writable() && l.free.is_none_or(|f| f > l.reserve + need)
                    };
                    let all = w.r().live.locations();
                    assert!(
                        !all.iter().any(takes),
                        "有能写的，却没有写成：{e:?} {all:?}"
                    );
                    l.delete(id).unwrap();
                    model.remove(&f);
                    continue;
                }
                l.wait_background_writes();
                let old = model.get(&f).map(|x| x.1.clone()).unwrap_or_default();
                let mut all = data.clone();
                all.extend(old.get(data.len()..).unwrap_or_default());
                model.insert(f, (id, all));
            }
            Op::Remove(f) => {
                if let Some((id, _)) = model.remove(&f) {
                    w.remove(id);
                }
            }
            Op::Reconcile => drop(w.r().layer.reconcile().unwrap()),
            Op::Reclaim => drop(w.reclaim()),
            Op::Evict => {
                w.clock.advance(Duration::from_secs(1200));
                w.r().layer.evict_with(&mut |_, _| true).unwrap();
            }
            Op::Merge(due, steps) => {
                w.look();
                w.r().layer.forget_merge_rests();
                let ask = if due {
                    MergeAsk::Due
                } else {
                    MergeAsk::Now(None)
                };
                let mut n = 0;
                let r = w.r().layer.merge_with(ask, &mut |_, _| {
                    n += 1;
                    steps == u8::MAX || n < steps
                });
                for a in r.unwrap().at {
                    assert!(a.why.is_none() || damaged.contains(&a.name), "{a:?}");
                }
            }
            Op::MergeWith(due, at, l, event) => {
                w.look();
                w.r().layer.forget_merge_rests();
                let ask = match due {
                    true => MergeAsk::Due,
                    false => MergeAsk::Now(None),
                };
                let mut n = 0;
                let step = |_: usize, _: usize| {
                    n += 1;
                    if n == at {
                        happen(&w, &shim, NAMES[usize::from(l)], event, &mut damaged);
                    }
                    true
                };
                let mut step = step;
                w.r().layer.merge_with(ask, &mut step).unwrap();
            }
            Op::ReclaimWith(at, l, event) => {
                w.clock.advance(Duration::from_secs(3600));
                let mut step = |done: usize, _: usize| {
                    if done == usize::from(at) {
                        happen(&w, &shim, NAMES[usize::from(l)], event, &mut damaged);
                    }
                    true
                };
                w.r().layer.reclaim_with(&mut step).unwrap();
            }
            Op::Now(l, event) => {
                happen(&w, &shim, NAMES[usize::from(l)], event, &mut damaged);
            }
            Op::Read(f) => {
                if let Some(x) = model.get(&f) {
                    if w.r().live.locations().iter().all(|l| l.available()) {
                        w.assert_reads(std::slice::from_ref(x));
                    }
                    w.r().layer.run_cache_jobs(16);
                }
            }
            Op::Desired(l, d) => {
                let to = [
                    DesiredState::Enabled,
                    DesiredState::ReadOnly,
                    DesiredState::Drained,
                    DesiredState::Enabled,
                ][usize::from(d)];
                locations::set_desired(&w.r().meta, NAMES[usize::from(l)], to).unwrap();
                w.r().live.invalidate();
            }
            Op::Encrypt(l, on) => {
                let name = NAMES[usize::from(l)];
                encryption::set_encrypted(&w.r().layer, name, on).unwrap();
                w.r().live.invalidate();
            }
            Op::Rewrite => {
                encryption::upkeep(&w.r().layer);
                assert_eq!(w.rewrite().damaged, 0);
            }
            Op::Leak => {
                let used = encryption::current_master(&w.r().meta).unwrap().is_some();
                if used && leaks < 2 {
                    leaks += 1;
                    let next = keys::prepare_master(&w.r().meta, true).unwrap();
                    confirm(&w.r().meta, next);
                    encryption::change_master(&w.r().layer, true).unwrap();
                }
            }
            Op::Restart => w.start(),
            Op::Later(m) => w.clock.advance(Duration::from_secs(u64::from(m) * 60)),
        }
        check_claims(&w);
    }
    let all: Vec<_> = model.values().cloned().collect();
    w.assert_reads(&all);
    w.assert_check_is_clean();
    for name in ["s1", "s2"] {
        shim.capacity(name, None);
    }
    // 都收拾完：加密的都干净了，没有多出来的。
    for name in NAMES {
        locations::set_desired(&w.r().meta, name, DesiredState::Enabled).unwrap();
        encryption::set_encrypted(&w.r().layer, name, true).unwrap();
    }
    w.start();
    encryption::upkeep(&w.r().layer);
    for _ in 0..3 {
        w.rewrite();
        w.r().layer.reconcile().unwrap();
        w.clock.advance(Duration::from_secs(7200));
        w.r().layer.evict_with(&mut |_, _| true).unwrap();
        w.reclaim();
        w.merge_due();
    }
    check_claims(&w);
    for name in NAMES {
        assert_eq!(w.status(name).left_count, 0, "{name}");
        let told = w.status(name).old_content.is_some();
        assert!(told || !w.shows_plaintext(name), "{name}");
        assert!(!told || damaged.contains(name), "{name} 一直说还有");
    }
    // 之后没有人动，就一个字节也不写。
    let copied = |name: &str| shim.copied(name);
    let before = ["s1", "s2"].map(copied);
    for _ in 0..30 {
        w.r().layer.advance_merges(Duration::from_secs(7200));
        w.merge_due();
    }
    assert_eq!(["s1", "s2"].map(copied), before);
    w.start();
    w.assert_reads(&all);
    w.assert_check_is_clean();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn random_merging_never_loses_or_corrupts_and_never_claims_too_much(
        ops in prop::collection::vec(arb_op(), 1..40)
    ) {
        run(&ops);
    }
}
