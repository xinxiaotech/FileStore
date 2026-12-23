//! 几件事同时做时的随机攻击：调和、淘汰、修复、不等了直接删、回收、读写、上下线真的同时进行，每一轮
//! 之间文件消失、损坏、只有一份读不出来，时钟乱跳，元数据库从旧的快照恢复。
//!
//! 裁判不看数据层自己记的核对时间，只看存储位置那边的读取记录：一份副本要么现在真的是好的，要么在确认
//! 有效期之内读出来是好的、之后没有读出过问题、也没有恢复过元数据库，才算有依据。我们删掉了一份，剩下
//! 的里有依据的就要够保底份数。
//!
//! 平常只跑一小会儿。跑久一点：
//! `FILESTORE_ATTACK=5000 cargo test --release -p filestore-core parallel_attack -- --nocapture`。

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::multi_location::{
    Multi, POLICY_VARIANTS, blob_of_objects, copies, hold_recovery, lid, policy_variant,
    spare_selector,
};
use crate::clock::{Clock, Timestamp};
use crate::confirm_window;
use crate::data::{BlobId, CHANGED, DataError, DropWaiting};
use crate::placement::{DesiredState, Policy};
use crate::recovery::Origin;
use crate::storage::{LocationId, ObjectId, StorageError};

const N: usize = 4;
const FILES: usize = 3;
const ROUNDS: usize = 25;
const DAY: u64 = 24 * 3600 * 1000;

/// splitmix64：失败时说出种子，就能从同样的开头再来（同时做的几件事谁先谁后仍然不定）。
struct Dice(u64);

impl Dice {
    fn roll(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.roll(n) == 0
    }
}

type Rows = BTreeMap<ObjectId, BTreeSet<LocationId>>;

struct Attack {
    m: Multi,
    dice: Dice,
    files: Vec<BlobId>,
    policies: Vec<Policy>,
    /// 每个 object 写下时的内容。
    contents: BTreeMap<ObjectId, Vec<u8>>,
    /// 每份副本读出来是好的、之后没有读出过问题的各次时间。
    good_reads: BTreeMap<(ObjectId, LocationId), Vec<u64>>,
    window: u64,
    snapshot: bool,
    unit: u64,
}

impl Attack {
    fn new(seed: u64) -> Self {
        // 一半的时候文件大得够压缩，存下的是压缩过的。
        let unit = if seed % 4 < 2 { super::STRETCHED } else { 1 };
        let mut m = Multi::stretched(N, copies(2), unit);
        // 一半的时候，用户读过的留在内存里：盘上坏了也读得到。
        if seed.is_multiple_of(2) {
            m.layer.set_memory_cache(1 << 20);
        }
        m.mark_spare(3);
        // 每问一次时间就过去一点：同一毫秒里先后做的事分得清。
        m.clock.tick(1);
        let mut dice = Dice(seed);
        let window = [DAY, DAY, 3600 * 1000, 0][dice.roll(4)];
        confirm_window::set(&m.meta, Some(window)).unwrap();
        let files: Vec<_> = (0..FILES).map(|_| m.layer.create().unwrap()).collect();
        for c in &m.controls {
            c.log_reads();
        }
        Self {
            policies: vec![copies(2); FILES],
            m,
            dice,
            files,
            contents: BTreeMap::new(),
            good_reads: BTreeMap::new(),
            window,
            snapshot: false,
            unit,
        }
    }

    fn write(&self, file: usize, byte: u8) {
        let _ = self
            .m
            .layer
            .write_at(self.files[file], 0, &super::stretch(&[byte; 10], self.unit));
        let _ = self.m.flush(self.files[file]);
    }

    /// 新写的 object 记下它的内容。
    fn learn(&mut self) {
        for (o, at) in self.m.replicas() {
            let read = |l: &LocationId| self.m.controls[Multi::index_of(*l)].read_directly(o);
            if let Some(data) = at.iter().find_map(read) {
                self.contents.entry(o).or_insert(data);
            }
        }
    }

    /// 两轮之间：盘上出的事、用户改的设置、时间。
    fn between(&mut self, round: usize) {
        let m = &self.m;
        let d = &mut self.dice;
        for _ in 0..d.roll(4) {
            let i = d.roll(N);
            let ids = m.controls[i].object_ids();
            if ids.is_empty() {
                continue;
            }
            let o = ids[d.roll(ids.len())];
            match d.roll(5) {
                0 => _ = m.controls[i].remove_directly(o),
                1 => m.controls[i].overwrite_directly(o, b"garbage".to_vec()),
                2 | 3 => {
                    let error = StorageError::Transient("I/O error".into());
                    m.controls[i].fail_object(o, Some(error));
                }
                // 修好了。
                _ => {
                    m.controls[i].fail_object(o, None);
                    if let Some(data) = self.contents.get(&o) {
                        m.controls[i].overwrite_directly(o, data.clone());
                    }
                }
            }
        }
        if d.one_in(3) {
            // 盘上的坏了，系统缓存里还是好的：用户读得到，接着用户少要几份。
            let (rows, blobs) = (m.replicas(), blob_of_objects(m));
            if let Some((o, at)) = rows.iter().nth(d.roll(rows.len().max(1)))
                && let Some(blob) = blobs.get(o)
            {
                let l = *at.iter().nth(d.roll(at.len())).unwrap();
                let c = &m.controls[Multi::index_of(l)];
                if !c.object_fails(*o) && c.read_directly(*o).as_ref() == self.contents.get(o) {
                    c.keep_cached(*o);
                    if d.one_in(2) {
                        c.overwrite_directly(*o, b"garbage".to_vec());
                    } else {
                        c.fail_object(*o, Some(StorageError::Transient("I/O error".into())));
                    }
                    let _ = m.layer.read_at(*blob, 0, 10);
                    let k = self.files.iter().position(|f| f == blob).unwrap();
                    self.policies[k] = copies(1);
                    m.set_blob_policy(*blob, Some(copies(1)));
                }
            }
        } else if d.one_in(3) && !self.good_reads.is_empty() {
            // 盯着最近读出来是好的一份：它坏了，检查或者用户读到了，接着用户少要几份。
            let (o, l) = *self
                .good_reads
                .keys()
                .nth(d.roll(self.good_reads.len()))
                .unwrap();
            let error = StorageError::Transient("I/O error".into());
            m.controls[Multi::index_of(l)].fail_object(o, Some(error));
            if let Some(blob) = blob_of_objects(m).get(&o) {
                if d.one_in(2) {
                    m.layer.check().unwrap();
                } else {
                    let _ = m.layer.read_at(*blob, 0, 10);
                }
                let k = self.files.iter().position(|f| f == blob).unwrap();
                self.policies[k] = copies(1);
                m.set_blob_policy(*blob, Some(copies(1)));
            }
        } else if d.one_in(2) {
            let k = d.roll(FILES);
            self.policies[k] = policy_variant(d.roll(POLICY_VARIANTS));
            m.set_blob_policy(self.files[k], Some(self.policies[k].clone()));
        }
        if d.one_in(3) {
            let (desired, fallback) = [
                (DesiredState::Enabled, true),
                (DesiredState::Enabled, true),
                (DesiredState::ReadOnly, true),
                (DesiredState::Drained, true),
                (DesiredState::Drained, false),
            ][d.roll(5)];
            m.edit_location(d.roll(N), |l| {
                (l.desired, l.drain_fallback) = (desired, fallback)
            });
        }
        if d.one_in(4) {
            let full = d.one_in(2);
            m.edit_location(d.roll(N), |l| {
                (l.free, l.reserve) = if full { (Some(1), 40) } else { (None, 0) }
            });
        }
        if d.one_in(6) {
            m.set_fallback(d.one_in(2).then(spare_selector));
        }
        for i in 0..N {
            if d.one_in(4) {
                m.set_offline(i, d.one_in(2));
            }
        }
        // 先记下刚才读了什么：时间要对得上。
        self.note_reads();
        self.pass_time();
        let m = &self.m;
        let d = &mut self.dice;
        if d.one_in(6) {
            m.meta
                .with(|c| {
                    c.execute_batch(
                        "DROP TABLE IF EXISTS old_replica;
                         CREATE TABLE old_replica AS SELECT * FROM replica;",
                    )?;
                    Ok(())
                })
                .unwrap();
            self.snapshot = true;
        } else if self.snapshot && d.one_in(4) {
            // 恢复成那时的副本表（之后才写的文件留着现在的），用户没有等检查查完就解除保护。
            m.meta
                .with(|c| {
                    c.execute_batch(
                        "DELETE FROM replica WHERE object_id IN (SELECT object_id FROM old_replica);
                         INSERT INTO replica SELECT * FROM old_replica
                           WHERE object_id IN (SELECT object_id FROM object);
                         DELETE FROM repair_held;",
                    )?;
                    Ok(())
                })
                .unwrap();
            crate::recovery::begin(&m.meta, Origin::Snapshot, None).unwrap();
            hold_recovery(m, false);
            self.good_reads.clear();
            // 那之后有一份的文件早就没了，用户又少要几份。
            let rows = m.replicas();
            if let Some((o, at)) = rows.iter().nth(d.roll(rows.len().max(1))) {
                let l = *at.iter().nth(d.roll(at.len())).unwrap();
                m.controls[Multi::index_of(l)].remove_directly(*o);
                if let Some(blob) = blob_of_objects(m).get(o) {
                    let k = self.files.iter().position(|f| f == blob).unwrap();
                    self.policies[k] = copies(1);
                    m.set_blob_policy(*blob, Some(copies(1)));
                }
            }
        }
        if round == 0 || d.one_in(3) {
            let k = d.roll(FILES);
            self.write(k, round as u8);
        }
    }

    fn pass_time(&mut self) {
        let m = &self.m;
        let d = &mut self.dice;
        let step = [1, 60_000, 60_000, 200_000, DAY / 2, DAY * 3 / 2][d.roll(6)];
        m.clock.advance(Duration::from_millis(step));
        if d.one_in(8) {
            // 时钟走错了：往回，或者往前。往回之后，比现在还晚的核对时间不再算数。
            let now = m.clock.now().0;
            let jump = DAY * (1 + d.roll(10) as u64);
            let to = if d.one_in(2) {
                now.saturating_sub(jump).max(1000)
            } else {
                now + jump
            };
            m.clock.set(Timestamp(to));
            self.good_reads.retain(|_, at| {
                at.retain(|t| *t <= to);
                !at.is_empty()
            });
        }
        m.layer.flush_verified();
    }

    /// 一轮：几件事同时做。返回这期间用户说了不等的存储位置。
    fn together(&mut self, round: usize) -> BTreeSet<LocationId> {
        let d = &mut self.dice;
        let on = |d: &mut Dice, n| !d.one_in(n);
        let (reconcile, evict, recheck, reclaim) = (on(d, 4), on(d, 4), on(d, 3), on(d, 2));
        let (check, drop, write) = (d.one_in(5), d.one_in(4), d.one_in(4));
        let (read, flip, late) = (d.roll(FILES), d.roll(N), d.roll(N));
        let flips = d.one_in(3);
        let (m, this) = (&self.m, &*self);
        std::thread::scope(|s| {
            if reconcile {
                s.spawn(|| m.layer.reconcile().unwrap());
            }
            if evict {
                s.spawn(|| m.layer.evict_with(&mut |_, _| true).unwrap());
            }
            if recheck || check {
                s.spawn(move || {
                    if check {
                        m.layer.check().unwrap();
                    }
                    m.layer.recheck_suspects_with(&mut |_, _| true).unwrap();
                });
            }
            if reclaim {
                s.spawn(|| m.layer.reclaim().unwrap());
            }
            if write {
                s.spawn(move || this.write((read + 1) % FILES, round as u8));
            }
            if flips {
                s.spawn(move || {
                    for offline in [true, false] {
                        m.set_offline(flip, offline);
                        std::thread::yield_now();
                    }
                });
            }
            s.spawn(move || {
                let _ = m.layer.read_at(this.files[read], 0, 10);
                m.layer.run_cache_jobs(10);
                m.layer.flush_verified();
            });
            let dropping = s.spawn(move || {
                let shown = drop.then(|| m.layer.waits().unwrap())?;
                let (loc, w) = shown.at.iter().nth(late % shown.at.len().max(1))?;
                let what = DropWaiting {
                    location: *loc,
                    cache: true,
                    surplus: true,
                    confirm: w.batch.confirm(true, true),
                };
                match m.layer.drop_waiting_with(&what, &mut |_, _| true) {
                    Ok(_) => Some(*loc),
                    // 这期间变了，什么都没有做。别的错误可能已经删了一些，不能当作没有做过。
                    Err(DataError::Invalid(e)) if e == CHANGED => None,
                    Err(e) => panic!("不等 {loc:?} 上线，删的时候出错：{e}"),
                }
            });
            dropping.join().unwrap().into_iter().collect()
        })
    }

    /// 这一轮里读了哪些、读出来怎样，记进依据。
    fn note_reads(&mut self) {
        let now = self.m.clock.now().0;
        for (i, c) in self.m.controls.iter().enumerate() {
            for (o, found) in c.take_reads() {
                let good = self.contents.get(&o).map(|d| crc32fast::hash(d));
                if found.is_some() && found == good {
                    self.good_reads.entry((o, lid(i))).or_default().push(now);
                } else {
                    self.good_reads.remove(&(o, lid(i)));
                }
            }
        }
    }

    /// 现在真的读得出好的内容（不管所在的存储位置在不在线）。
    fn really_good(&self, o: ObjectId, l: LocationId) -> bool {
        let c = &self.m.controls[Multi::index_of(l)];
        !c.object_fails(o) && c.read_directly(o).as_ref() == self.contents.get(&o)
    }

    /// `before` 是这一轮之前算数的副本。
    fn judge(
        &self,
        before: &Rows,
        since: u64,
        held: &BTreeSet<(ObjectId, LocationId)>,
        not_waited: &BTreeSet<LocationId>,
    ) -> Result<(), String> {
        let (after, quarantined) = (self.m.replicas(), self.m.quarantined());
        let view = self.m.layer.location_view();
        for (o, blob) in blob_of_objects(&self.m) {
            let had = before.get(&o).cloned().unwrap_or_default();
            // 这一轮里才被隔离的：删别的那时它可能还算数，有没有依据照样看。
            let mut left = after.get(&o).cloned().unwrap_or_default();
            left.extend(had.iter().filter(|l| quarantined.contains_key(&(o, **l))));
            let gone: Vec<_> = had.difference(&left).collect();
            if gone.is_empty() {
                continue;
            }
            let vouched = |l: &&LocationId| {
                let recent = |t: &u64| *t >= since.saturating_sub(self.window);
                let lately = |at: &Vec<u64>| at.iter().any(recent);
                !held.contains(&(o, **l))
                    && (self.really_good(o, **l)
                        || not_waited.contains(l)
                        || self.good_reads.get(&(o, **l)).is_some_and(lately))
            };
            let file = self.files.iter().position(|f| *f == blob).unwrap();
            let min = &self.policies[file].min_copies;
            let sure: Vec<_> = left.iter().filter(vouched).copied().collect();
            if min.count(&view, sure.iter().copied()) < min.required() {
                let facts = left.iter().map(|l| {
                    let read = self.good_reads.get(&(o, *l));
                    let (held, good) = (held.contains(&(o, *l)), self.really_good(o, *l));
                    format!("{l:?} 暂缓修复 {held}，现在真的好 {good}，上次读出好的 {read:?}")
                });
                return Err(format!(
                    "{o:?} 删了 {gone:?} 上的，剩下 {:?}，这一轮从 {since} 开始，有效期 {}，保底 {}",
                    facts.collect::<Vec<_>>(),
                    self.window,
                    min.required()
                ));
            }
        }
        Ok(())
    }

    fn run(seed: u64) -> Result<usize, String> {
        let mut a = Attack::new(seed);
        let mut deleted = 0;
        for round in 0..ROUNDS {
            a.between(round);
            a.learn();
            a.note_reads();
            let (before, held) = (a.m.replicas(), super::confirm::held(&a.m));
            let since = a.m.clock.now().0;
            let known = a.good_reads.clone();
            let not_waited = a.together(round);
            a.m.layer.wait_background_writes();
            a.learn();
            // 这一轮读出了问题的，删的时候可能还不知道：原来的依据这一轮里照样算。
            a.note_reads();
            let mut now = std::mem::take(&mut a.good_reads);
            let next = now.clone();
            for (k, at) in known {
                now.entry(k).or_insert(at);
            }
            a.good_reads = now;
            a.judge(&before, since, &held, &not_waited)
                .map_err(|e| format!("种子 {seed}，第 {round} 轮：{e}"))?;
            a.good_reads = next;
            let left = a.m.replicas();
            let gone = |(o, at): (&ObjectId, &BTreeSet<LocationId>)| {
                left.get(o).map_or(0, |l| at.difference(l).count())
            };
            deleted += before.iter().map(gone).sum::<usize>();
        }
        Ok(deleted)
    }
}

#[test]
fn a_parallel_attack_never_deletes_a_copy_without_grounds() {
    let asked = std::env::var("FILESTORE_ATTACK").ok();
    let seeds = asked.and_then(|v| v.parse().ok()).unwrap_or(40u64);
    let first = std::env::var("FILESTORE_ATTACK_SEED").ok();
    let first = first.and_then(|v| v.parse().ok()).unwrap_or(1u64);
    let mut deleted = 0;
    for seed in first..first + seeds {
        deleted += Attack::run(seed).unwrap();
    }
    println!("{seeds} 次，每次 {ROUNDS} 轮，共删了 {deleted} 份");
    assert!(deleted > seeds as usize, "几乎没有删过，什么也没有试到");
}
