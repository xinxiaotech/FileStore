//! 压缩：开关只管以后写的，各份副本一样，占的空间按存下的算，解不开的不当成副本坏了。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::multi_location::{Multi, copies, lid};
use super::{STRETCHED as KIB, stretch};
use crate::compression;
use crate::data::{Codec, CompactReport, DataError, TileCheck, VerifyRuns, undecodable_count};
use crate::meta::Setting;
use crate::storage::ObjectId;

/// tile 是 16 KiB，object 最大 6 KiB。
fn setup(n: usize, replicas: usize) -> Multi {
    Multi::stretched(n, copies(replicas), KIB)
}

/// 6 KiB 的内容：0 是压不动的，别的压得动。
fn content(byte: u8) -> Vec<u8> {
    match byte {
        0 => stretch(&[0, 4, 8, 12, 16, 20], KIB),
        b => stretch(&[b; 6], KIB),
    }
}

/// 每个 object 的（内容的大小，存下的大小，编码）。
fn objects(m: &Multi) -> BTreeMap<ObjectId, (u64, u64, Codec)> {
    m.meta
        .with(|c| {
            let mut stmt = c.prepare("SELECT object_id, size, stored_size, codec FROM object")?;
            let rows = stmt.query_map([], |r| {
                let id: Vec<u8> = r.get(0)?;
                let (size, stored): (i64, i64) = (r.get(1)?, r.get(2)?);
                let what = (size as u64, stored as u64, r.get(3)?);
                Ok((ObjectId(id.try_into().unwrap()), what))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

fn codecs(m: &Multi) -> Vec<Codec> {
    objects(m).into_values().map(|o| o.2).collect()
}

fn update(m: &Multi, sql: &str) {
    let n = m.meta.with(|c| Ok(c.execute(sql, [])?)).unwrap();
    assert!(n > 0, "{sql}");
}

#[test]
fn the_switch_is_for_what_is_written_from_now_on() {
    let m = setup(2, 2);
    assert_eq!(compression::get(&m.meta).unwrap(), Setting::new(None, true));
    let write = |file, byte: u8| {
        let data = content(byte);
        m.layer.write_at(file, 0, &data).unwrap();
        m.flush(file).unwrap();
        data
    };
    let files: Vec<_> = (0..4).map(|_| m.layer.create().unwrap()).collect();
    let mut want = vec![write(files[0], 1)];
    // 每份副本存下的字节都一样，就是记录里的大小。
    let (o, (size, stored, codec)) = objects(&m).into_iter().next().unwrap();
    assert_eq!((size, codec), (6 * KIB, Codec::Zstd));
    let on_disk = m.controls[0].read_directly(o).unwrap();
    assert!(on_disk.len() as u64 == stored && stored < 100, "{stored}");
    assert_eq!(m.controls[1].read_directly(o).unwrap(), on_disk);
    // 压不动的原样存。
    want.push(write(files[1], 0));
    compression::set(&m.meta, Some(false)).unwrap();
    want.push(write(files[2], 2));
    compression::set(&m.meta, None).unwrap();
    want.push(write(files[3], 3));
    let of = |c: Codec| codecs(&m).into_iter().filter(|x| *x == c).count();
    assert_eq!((of(Codec::Zstd), of(Codec::None)), (2, 2));
    for (file, data) in files.iter().zip(&want) {
        assert_eq!(&m.layer.read_at(*file, 0, 9 * KIB).unwrap(), data);
        assert_eq!(m.layer.read_at(*file, 1000, 1).unwrap(), data[1000..1001]);
        let s = m.layer.blob_structure(*file).unwrap();
        assert_eq!((s.length, s.object_bytes), (6 * KIB, 6 * KIB));
        assert_eq!(s.stored_bytes < 100, data[0] == 1 || data[0] == 3);
    }
    let check = m.layer.check().unwrap();
    assert_eq!((check.checked, check.corrupt.len()), (8, 0));
}

/// 整理按现在的设置重写：关着写的，开了之后整理就压缩了，反过来也一样。
#[test]
fn compaction_rewrites_with_the_present_setting() {
    for on in [true, false] {
        let m = setup(1, 1);
        let id = m.layer.create().unwrap();
        compression::set(&m.meta, Some(!on)).unwrap();
        // 大的那个被小的盖住几块：小的不够大，不试着压。
        for (at, bytes) in [(0, &[1u8; 6][..]), (1, &[2]), (3, &[3]), (5, &[5])] {
            m.layer
                .write_at(id, at * KIB, &stretch(bytes, KIB))
                .unwrap();
            m.flush(id).unwrap();
        }
        let before = m.layer.read_at(id, 0, 6 * KIB).unwrap();
        let compressed = |m: &Multi| codecs(m).contains(&Codec::Zstd);
        assert_eq!((codecs(&m).len(), compressed(&m)), (4, !on));
        compression::set(&m.meta, Some(on)).unwrap();
        m.layer.compact_blob(id, true).unwrap();
        assert_eq!((codecs(&m).len(), compressed(&m)), (1, on));
        assert_eq!(m.layer.read_at(id, 0, 6 * KIB).unwrap(), before);
    }
}

/// 坏了的副本照平常的规则：读别的那份，检查隔离它，补上的和原来的一样。
#[test]
fn a_damaged_compressed_copy_is_found_and_replaced_without_decompressing() {
    let m = setup(3, 2);
    let id = m.layer.create().unwrap();
    let data = stretch(&[5; 6], KIB);
    m.layer.write_at(id, 0, &data).unwrap();
    m.flush(id).unwrap();
    let (o, at) = m.replicas().into_iter().next().unwrap();
    let bad = Multi::index_of(*at.first().unwrap());
    let good = Multi::index_of(*at.last().unwrap());
    let stored = m.controls[good].read_directly(o).unwrap();
    // 写到一半断掉的，和翻了一位的。
    for broken in [stored[..stored.len() - 1].to_vec(), {
        let mut b = stored.clone();
        b[20] ^= 4;
        b
    }] {
        m.controls[bad].overwrite_directly(o, broken);
        assert_eq!(m.layer.read_at(id, 0, 6 * KIB).unwrap(), data);
    }
    let r = m.layer.check().unwrap();
    assert_eq!((r.corrupt, r.quarantined_count), (vec![(o, lid(bad))], 1));
    m.layer.reconcile().unwrap();
    let now = m.replicas().remove(&o).unwrap();
    assert!(now.len() == 2 && !now.contains(&lid(bad)));
    for l in now {
        let copy = m.controls[Multi::index_of(l)].read_directly(o).unwrap();
        assert_eq!(copy, stored);
    }
}

/// 存下的字节对，却解不开：不是哪份副本坏了。报告单独的错误，什么都不隔离、不记成损坏；整理放弃、
/// 不动原来的；记录改对了就又读得到。
#[test]
fn bytes_that_are_intact_but_do_not_decode_are_not_a_damaged_copy() {
    for wrong in ["size=size+1", "codec='lz9'", "codec='none'"] {
        let m = setup(2, 2);
        let id = m.layer.create().unwrap();
        let data = stretch(&[6; 6], KIB);
        m.layer.write_at(id, 0, &data).unwrap();
        m.flush(id).unwrap();
        update(&m, &format!("UPDATE object SET {wrong}"));
        let e = m.layer.read_at(id, 0, 10).unwrap_err();
        assert!(matches!(e, DataError::Undecodable(..)), "{wrong}：{e}");
        assert!(e.to_string().contains("没有损坏"), "{e}");
        assert!(m.layer.suspects.lock().unwrap().is_empty());
        // 读到就记下，每个只说一次；检查单独报告它，两份只解一遍。
        let o = *m.replicas().keys().next().unwrap();
        m.layer.read_at(id, 0, 10).unwrap_err();
        let news = m.layer.take_undecodable_news();
        assert!(news.len() == 1 && news[0].0 == Some(id) && news[0].1.0 == o);
        let bad = |m: &Multi| {
            let n = m
                .layer
                .placement_status(id)
                .unwrap()
                .undecodable_object_count;
            assert_eq!(undecodable_count(&m.meta).unwrap(), n as u64);
            n
        };
        assert_eq!(bad(&m), 1);
        let r = m.layer.check().unwrap();
        assert_eq!((r.checked, r.corrupt.len(), r.lost.len()), (2, 0, 0));
        assert!(r.undecodable.len() == 1 && r.undecodable[0].0 == o);
        assert!(m.quarantined().is_empty());
        let runs = VerifyRuns::default();
        let run = runs.begin(&m.layer, id).unwrap().unwrap();
        while run.step(&m.layer) {}
        let v = runs.report(&m.layer, id).unwrap();
        assert_eq!((v.ok, v.problems.len(), v.undecodable.len()), (2, 0, 1));
        assert_eq!(v.tiles, vec![(0, TileCheck::Problem)]);
        let tile = m.layer.tile_detail(id, 0).unwrap();
        assert!(tile.objects[0].undecodable.is_some());
        assert!(m.layer.take_undecodable_news().is_empty());
        // 写在它中间，整理要读它：做不成，写的和它都留着。
        m.layer.write_at(id, KIB, &[1; 10]).unwrap();
        m.flush(id).unwrap();
        assert!(m.layer.compact_blob(id, true).is_err());
        assert_eq!(m.layer.read_at(id, KIB, 10).unwrap(), [1; 10]);
        update(
            &m,
            "UPDATE object SET size=6144, codec='zstd' WHERE stored_size<>10",
        );
        let mut want = data;
        want[KIB as usize..KIB as usize + 10].fill(1);
        assert_eq!(m.layer.read_at(id, 0, 6 * KIB).unwrap(), want);
        // 检查解得开了，记录去掉。
        assert_eq!(bad(&m), 1);
        assert!(m.layer.check().unwrap().undecodable.is_empty());
        assert_eq!(bad(&m), 0);
    }
}

/// 不去读也查得出来：检查每份副本时解一遍，定期检查也一样。
#[test]
fn a_periodic_check_finds_what_does_not_decode_before_anyone_reads_it() {
    let m = setup(2, 2);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, &content(1)).unwrap();
    m.flush(id).unwrap();
    update(&m, "UPDATE object SET size=size+1");
    m.clock.advance(DAY);
    let r = m.layer.periodic_check_with(&mut |_, _| true).unwrap();
    assert_eq!((r.checked, r.good, r.undecodable.len()), (2, 2, 1));
    assert_eq!(m.layer.take_undecodable_news().len(), 1);
}

/// 放不放得下看存下的大小。
#[test]
fn what_shrinks_fits_where_the_content_would_not() {
    let m = setup(1, 1);
    m.edit_location(0, |l| l.free = Some(1000));
    let write = |byte: u8| {
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, &stretch(&[byte; 6], KIB)).unwrap();
        m.flush(id)
    };
    write(1).unwrap();
    assert!(matches!(
        write(0),
        Err(DataError::MinCopiesNotMet { no_space: true, .. })
    ));
    compression::set(&m.meta, Some(false)).unwrap();
    assert!(write(1).is_err());
}

/// 一边写、读、整理，一边来回切换开关：读到的始终是自己写的。
#[test]
fn switching_while_writing_changes_nothing_that_is_read() {
    let m = setup(2, 1);
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let writers: Vec<_> = (0..3u8)
            .map(|t| {
                let m = &m;
                s.spawn(move || {
                    let id = m.layer.create().unwrap();
                    for round in 0..40u8 {
                        let bytes: Vec<u8> = (0..12).map(|i| round ^ (i * t)).collect();
                        let data = stretch(&bytes, KIB);
                        let at = u64::from(round % 3) * KIB;
                        m.layer.write_at(id, at, &data).unwrap();
                        m.layer.flush(id).unwrap();
                        if round % 5 == 0 {
                            m.layer.compact_blob(id, true).unwrap();
                        }
                        assert_eq!(m.layer.read_at(id, at, 12 * KIB).unwrap(), data);
                    }
                })
            })
            .collect();
        let switch = s.spawn(|| {
            let mut on = false;
            while !done.load(Ordering::SeqCst) {
                compression::set(&m.meta, Some(on)).unwrap();
                on = !on;
                std::thread::yield_now();
            }
        });
        let results: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
        done.store(true, Ordering::SeqCst);
        switch.join().unwrap();
        for r in results {
            r.unwrap();
        }
    });
    m.layer.wait_background_writes();
    let r = m.layer.check().unwrap();
    assert_eq!((r.missing.len(), r.corrupt.len()), (0, 0));
    let all = codecs(&m);
    assert!(all.contains(&Codec::Zstd) && all.contains(&Codec::None));
}

/// 大文件的几个 object 同时压：顺序、内容都不乱；压不动的夹在中间照原样存。
#[test]
fn large_objects_are_compressed_together_and_stay_in_order() {
    let m = Multi::stretched(1, copies(1), 512 * KIB);
    let id = m.layer.create().unwrap();
    // 每个 object 3 MiB，压得动和压不动的交替。
    let bytes: Vec<u8> = (0..40u8)
        .map(|i| if i / 6 % 2 == 0 { 1 + i } else { 4 * i })
        .collect();
    let data = stretch(&bytes, 512 * KIB);
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                let other = m.layer.create().unwrap();
                m.layer.write_at(other, 0, &data).unwrap();
                m.layer.flush(other).unwrap();
                assert!(m.layer.read_at(other, 0, u64::MAX).unwrap() == data);
            });
        }
        m.layer.write_at(id, 0, &data).unwrap();
        m.layer.flush(id).unwrap();
    });
    assert!(m.layer.read_at(id, 0, u64::MAX).unwrap() == data);
    let all = codecs(&m);
    assert!(all.contains(&Codec::Zstd) && all.contains(&Codec::None));
    assert_eq!(m.layer.check().unwrap().corrupt.len(), 0);
}

/// 刷出之后顺带整理：一直在各处改的大文件，重写的原样存；一点点追加的照样压；手动整理都压。
#[test]
fn a_large_file_under_constant_small_changes_is_rewritten_as_it_is() {
    let small = |m: &Multi, id, at: u64, byte| {
        m.layer.write_at(id, at, &[byte; 100]).unwrap();
        m.flush(id).unwrap();
    };
    let mut m = setup(1, 1);
    m.layer.set_compact_slice_threshold(8);
    let id = m.layer.create().unwrap();
    let data = stretch(&[1; 12], KIB);
    m.layer.write_at(id, 0, &data).unwrap();
    m.flush(id).unwrap();
    assert_eq!(codecs(&m), vec![Codec::Zstd; 2]);
    // 两个 object 各被改碎，第 8 个 slice 时整理。
    let mut want = data;
    for i in 0..6 {
        let at = 500 + i * 2 * KIB;
        small(&m, id, at, 9);
        want[at as usize..at as usize + 100].fill(9);
    }
    assert_eq!(codecs(&m), vec![Codec::None; 2]);
    assert_eq!(m.layer.read_at(id, 0, 12 * KIB).unwrap(), want);
    // 手动整理按总开关来。
    small(&m, id, 0, 9);
    small(&m, id, 7000, 9);
    m.layer.compact_blob(id, true).unwrap();
    assert_eq!(codecs(&m), vec![Codec::Zstd; 2]);

    let log = m.layer.create().unwrap();
    let before = codecs(&m).len();
    for i in 0..8 {
        m.layer.write_at(log, i * 800, &stretch(&[3], 800)).unwrap();
        m.flush(log).unwrap();
    }
    assert_eq!(codecs(&m).len(), before + 2);
    assert_eq!(codecs(&m).iter().filter(|c| **c == Codec::Zstd).count(), 3);
}

const DAY: Duration = Duration::from_secs(24 * 3600);

fn compact(m: &Multi) -> CompactReport {
    m.layer.compact_all_with(&mut |_, _| true).unwrap()
}

/// 一年里改了二十来次的大文本文件：顺带的整理让它变成原样存的，手动整理把它压回去。
#[test]
fn compacting_by_hand_compresses_again_what_small_edits_undid() {
    let mut m = setup(2, 2);
    m.layer.set_compact_slice_threshold(8);
    let id = m.layer.create().unwrap();
    let mut want = stretch(&[1; 12], KIB);
    m.layer.write_at(id, 0, &want).unwrap();
    m.flush(id).unwrap();
    let small = objects(&m).values().map(|o| o.1).sum::<u64>();
    for i in 0..20u64 {
        m.clock.advance(DAY * 18);
        let at = i * 541;
        m.layer.write_at(id, at, &[9; 20]).unwrap();
        m.flush(id).unwrap();
        want[at as usize..at as usize + 20].fill(9);
    }
    assert!(codecs(&m).contains(&Codec::None));
    let raw = |m: &Multi| {
        let of = objects(m);
        of.values()
            .filter(|o| o.2 == Codec::None && o.0 > 4096)
            .count()
    };
    let large = raw(&m);
    assert!(large > 0);

    // 刚改过的先不动。
    let r = compact(&m);
    assert_eq!((r.compressed, r.too_recent), (0, large), "{r:?}");
    m.clock.advance(DAY * 2);
    let before = objects(&m).values().map(|o| o.1).sum::<u64>();
    let r = compact(&m);
    m.layer.wait_background_writes();
    assert_eq!((r.compressed, r.failed, r.too_recent), (large, 0, 0));
    let after = objects(&m).values().map(|o| o.1).sum::<u64>();
    assert_eq!(r.saved_bytes, before - after);
    assert!(raw(&m) == 0 && after < small * 20, "{after}");
    assert_eq!(m.layer.read_at(id, 0, 12 * KIB).unwrap(), want);
    // 两份副本都换了，旧的过了宽限期回收，之后没有可做的。
    assert!(m.replicas().values().all(|l| l.len() == 2));
    m.clock.advance(DAY);
    m.layer.reclaim().unwrap();
    m.check_consistent().unwrap();
    assert_eq!(m.controls[0].object_count(), objects(&m).len());
    assert_eq!(compact(&m).compressed, 0);
}

/// 开关打开之前写的，从来没有整理过，也压得上；压不动的只读一遍，以后不再读。
#[test]
fn compacting_by_hand_compresses_what_was_written_before_the_switch() {
    let m = setup(1, 1);
    compression::set(&m.meta, Some(false)).unwrap();
    let write = |byte| {
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, &content(byte)).unwrap();
        m.flush(id).unwrap();
        id
    };
    let (text, photo) = (write(1), write(0));
    m.clock.advance(DAY * 2);
    assert_eq!(compact(&m).compressed, 0, "关着的时候不压");
    compression::set(&m.meta, Some(true)).unwrap();
    // 写的时候就知道压不动的，一次也不读。
    write(0);
    m.clock.advance(DAY * 2);
    let gets = m.controls[0].gets();
    let r = compact(&m);
    assert_eq!((r.compressed, r.failed), (1, 0), "{r:?}");
    assert_eq!(m.controls[0].gets() - gets, 2);
    assert_eq!(compact(&m).compressed, 0);
    assert_eq!(m.controls[0].gets() - gets, 2, "压不动的又读了一遍");
    assert_eq!(m.layer.read_at(text, 0, 6 * KIB).unwrap(), content(1));
    assert_eq!(m.layer.read_at(photo, 0, 6 * KIB).unwrap(), content(0));
}

/// 可以在两个 object 之间取消；放不下时停下，不占保留空间，不接着白读。
#[test]
fn compressing_old_data_can_be_cancelled_and_keeps_to_the_reserve() {
    let m = setup(1, 1);
    compression::set(&m.meta, Some(false)).unwrap();
    for byte in 1..=3 {
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, &content(byte)).unwrap();
        m.flush(id).unwrap();
    }
    compression::set(&m.meta, None).unwrap();
    m.clock.advance(DAY * 2);
    m.edit_location(0, |l| {
        l.free = Some(100_000);
        l.reserve = 100_000;
    });
    let gets = m.controls[0].gets();
    let r = compact(&m);
    assert!(r.stopped && r.compressed == 0 && r.failed == 1, "{r:?}");
    assert_eq!(m.controls[0].gets() - gets, 1);
    m.edit_location(0, |l| l.reserve = 0);
    let mut seen = Vec::new();
    let r = m
        .layer
        .compact_all_with(&mut |done, total| {
            seen.push((done, total));
            done < 4
        })
        .unwrap();
    assert!(r.cancelled && r.compressed == 1, "{r:?}");
    assert_eq!(seen, [(0, 3), (1, 3), (2, 3), (3, 6), (4, 6)]);
    assert_eq!(compact(&m).compressed, 2);
}
