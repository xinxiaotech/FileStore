//! 几件事同时做时的随机攻击：调和、淘汰、修复、不等了直接删、回收、读写、上下线真的同时进行，每一轮
//! 之间文件消失、损坏、只有一份读不出来，时钟乱跳，元数据库从旧的快照恢复。一半的时候存储位置还在
//! 启用、停用加密、换数据密钥，同时重写副本、销毁旧密钥。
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
use crate::keys::{DataKey, KeyId};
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

/// 同 [`Attack::key_of`]，不借着整个 `Attack`。
fn key_in(m: &Multi, o: ObjectId, l: LocationId) -> KeyId {
    let replicas = m.meta.with(|c| crate::data::replicas_of(c, o)).unwrap();
    let key = replicas.counted.iter().find(|r| r.loc == l).map(|r| r.key);
    key.unwrap_or(KeyId::PLAIN)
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
    /// 用加密的：放主密钥的目录。
    keys: Option<tempfile::TempDir>,
    /// 见过的数据密钥，销毁了的也留着：认得出盘上每个文件是哪个 object 的。
    known_keys: BTreeMap<(usize, KeyId), std::sync::Arc<DataKey>>,
    /// 各存储位置上见过的每个完好的文件存下的字节：（第几个，文件名）→ 各种写法（重写一次就不同）。
    good_files: BTreeMap<(usize, ObjectId), BTreeSet<Vec<u8>>>,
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
        let keys = (seed % 8 < 4).then(|| tempfile::tempdir().unwrap());
        if let Some(dir) = &keys {
            m.meta.keep_master_keys_in(dir.path().into());
            let id = crate::keys::prepare_master(&m.meta, false).unwrap();
            super::encryption::confirm(&m.meta, id);
        }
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
            keys,
            known_keys: BTreeMap::new(),
            good_files: BTreeMap::new(),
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
        for (i, k) in self.all_keys() {
            self.known_keys.entry((i, k.id)).or_insert(k);
        }
        for (o, at) in self.m.replicas() {
            let read = |l: &LocationId| {
                let i = Multi::index_of(*l);
                let key = self.key_of(o, *l);
                let raw = self.m.controls[i].read_directly(key.stored_name(o))?;
                match key.is_plain() {
                    true => Some(raw),
                    false => self.known_keys.get(&(i, key))?.open(o, raw).ok(),
                }
            };
            if !self.contents.contains_key(&o)
                && let Some(data) = at.iter().find_map(read)
            {
                self.contents.insert(o, data);
            }
        }
        // 盘上每个完好的文件（包括已经不是副本、等着回收的）存下的字节。
        for (i, c) in self.m.controls.iter().enumerate() {
            let there: BTreeSet<ObjectId> = c.object_ids().into_iter().collect();
            for (o, data) in &self.contents {
                let keys = self
                    .known_keys
                    .range((i, KeyId([0; 16]))..=(i, KeyId([255; 16])));
                let opened = keys.filter_map(|((_, id), k)| {
                    let name = id.stored_name(*o);
                    let raw = c.read_directly(name).filter(|_| there.contains(&name))?;
                    (k.open(*o, raw.clone()).ok().as_ref() == Some(data)).then_some((name, raw))
                });
                let plain = c
                    .read_directly(*o)
                    .filter(|raw| raw == data)
                    .map(|r| (*o, r));
                for (name, raw) in opened.chain(plain).collect::<Vec<_>>() {
                    self.good_files.entry((i, name)).or_default().insert(raw);
                }
            }
        }
    }

    fn all_keys(&self) -> Vec<(usize, std::sync::Arc<DataKey>)> {
        let ids: Vec<(usize, KeyId)> = (0..N)
            .flat_map(|i| {
                let keys = self
                    .m
                    .meta
                    .with(|c| crate::keys::data_keys(c, lid(i)))
                    .unwrap();
                keys.into_iter().map(move |k| (i, k.id))
            })
            .collect();
        ids.into_iter()
            .filter_map(|(i, k)| Some((i, self.m.meta.data_key(lid(i), k).ok()?)))
            .collect()
    }

    /// 副本记录说这份用的是哪把密钥。
    fn key_of(&self, o: ObjectId, l: LocationId) -> KeyId {
        self.m
            .meta
            .with(|c| {
                Ok(c.query_row(
                    "SELECT key_id FROM replica WHERE object_id=?1 AND location_id=?2",
                    rusqlite::params![o.0.as_slice(), l.0.as_slice()],
                    |r| crate::keys::key_at(r, 0),
                )
                .unwrap_or(KeyId::PLAIN))
            })
            .unwrap()
    }

    /// 这份副本在盘上的文件名。
    fn file_of(&self, o: ObjectId, l: LocationId) -> ObjectId {
        self.key_of(o, l).stored_name(o)
    }

    /// 一个名字下现在存着的是不是好的。
    fn good_file(&self, i: usize, name: ObjectId) -> bool {
        self.m.controls[i].read_directly(name).is_some_and(|raw| {
            self.good_files
                .get(&(i, name))
                .is_some_and(|g| g.contains(&raw))
        })
    }

    /// 启用、停用一个存储位置的加密，或者换它的数据密钥。和别的事同时做，做不成（离线等）不要紧。
    fn change_encryption(&self, i: usize, what: usize) {
        let (m, name) = (&self.m, format!("loc{i}"));
        let _ = match what {
            0 => crate::encryption::set_encrypted(&m.layer, &name, true).map(drop),
            1 => crate::encryption::set_encrypted(&m.layer, &name, false).map(drop),
            _ => crate::encryption::change_data_key(&m.layer, &name),
        };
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
                    if let Some(raw) = self.good_files.get(&(i, o)).and_then(|g| g.last()) {
                        m.controls[i].overwrite_directly(o, raw.clone());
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
                let name = key_in(m, *o, l).stored_name(*o);
                let good = c.read_directly(name).is_some_and(|raw| {
                    let known = self.good_files.get(&(Multi::index_of(l), name));
                    known.is_some_and(|g| g.contains(&raw))
                });
                if !c.object_fails(name) && good {
                    c.keep_cached(name);
                    if d.one_in(2) {
                        c.overwrite_directly(name, b"garbage".to_vec());
                    } else {
                        c.fail_object(name, Some(StorageError::Transient("I/O error".into())));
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
            let name = key_in(m, o, l).stored_name(o);
            m.controls[Multi::index_of(l)].fail_object(name, Some(error));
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
                         CREATE TABLE old_replica AS SELECT * FROM replica;
                         DROP TABLE IF EXISTS old_data_key;
                         CREATE TABLE old_data_key AS SELECT * FROM data_key;",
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
                         INSERT OR IGNORE INTO data_key SELECT * FROM old_data_key;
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
                let name = key_in(m, *o, l).stored_name(*o);
                m.controls[Multi::index_of(l)].remove_directly(name);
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
        let encrypt = self
            .keys
            .is_some()
            .then(|| (d.roll(N), d.roll(3), d.one_in(3)));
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
            if let Some((at, what, change)) = encrypt {
                s.spawn(move || {
                    if change {
                        this.change_encryption(at, what);
                    }
                    let _ = m.layer.rewrite_copies_with(&mut |_, _| true);
                    crate::encryption::upkeep(&m.layer);
                });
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
        // 盘上的文件名 → object：没有加密的就是它自己。
        let mut names = BTreeMap::new();
        for o in self.contents.keys() {
            for (i, k) in self.known_keys.keys() {
                names.insert((*i, k.stored_name(*o)), *o);
            }
        }
        for (i, c) in self.m.controls.iter().enumerate() {
            for (name, found) in c.take_reads() {
                let o = names.get(&(i, name)).copied().unwrap_or(name);
                let good = found.is_some_and(|f| {
                    let known = self.good_files.get(&(i, name));
                    known.is_some_and(|g| g.iter().any(|raw| crc32fast::hash(raw) == f))
                });
                // 找别的名字时没有，说明不了记着的那份怎样。
                if !good && found.is_none() && name != self.file_of(o, lid(i)) {
                    continue;
                }
                if good {
                    self.good_reads.entry((o, lid(i))).or_default().push(now);
                } else {
                    self.good_reads.remove(&(o, lid(i)));
                }
            }
        }
    }

    /// 现在真的读得出好的内容（不管所在的存储位置在不在线）。
    fn really_good(&self, o: ObjectId, l: LocationId) -> bool {
        let i = Multi::index_of(l);
        let name = self.file_of(o, l);
        !self.m.controls[i].object_fails(name) && self.good_file(i, name)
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

    /// 有密钥的好副本都读得出来，读出来的就是写下时的内容：密钥没有销毁早了，记录没有指错文件。
    fn every_known_good_copy_reads(&self) -> Result<(), String> {
        for (o, at) in self.m.replicas() {
            for l in at {
                let key = self.key_of(o, l);
                if !key.is_plain() {
                    self.m
                        .meta
                        .data_key(l, key)
                        .map_err(|e| format!("{o:?} 在 {l:?} 上的副本用的密钥没有了：{e}"))?;
                }
            }
        }
        Ok(())
    }

    /// 返回删了几份、见过几把数据密钥。
    fn run(seed: u64) -> Result<(usize, usize), String> {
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
        a.every_known_good_copy_reads()
            .map_err(|e| format!("种子 {seed}，最后：{e}"))?;
        Ok((deleted, a.known_keys.len()))
    }
}

#[test]
fn a_parallel_attack_never_deletes_a_copy_without_grounds() {
    let asked = std::env::var("FILESTORE_ATTACK").ok();
    let seeds = asked.and_then(|v| v.parse().ok()).unwrap_or(40u64);
    let first = std::env::var("FILESTORE_ATTACK_SEED").ok();
    let first = first.and_then(|v| v.parse().ok()).unwrap_or(1u64);
    let (mut deleted, mut keys) = (0, 0);
    for seed in first..first + seeds {
        let (gone, used) = Attack::run(seed).unwrap();
        deleted += gone;
        keys += used;
    }
    println!("{seeds} 次，每次 {ROUNDS} 轮，共删了 {deleted} 份，用过 {keys} 把数据密钥");
    assert!(keys * 3 > seeds as usize, "几乎没有加密过");
    assert!(deleted > seeds as usize, "几乎没有删过，什么也没有试到");
}
