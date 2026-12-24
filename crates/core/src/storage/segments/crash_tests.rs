//! 在每一步断电、出错、写满：接入之后确认了的都在，读到的从来不是错的。
//!
//! 每个 object 的内容由 id 定，参照模型记着每个 id 现在应当怎样（[`Fate`]）。

use std::collections::{BTreeMap, BTreeSet};

use super::super::{LocationId, MergeUrgency, ObjectId, StorageError};
use super::format::{Kind, RecordHead, SegmentId};
use super::simulated::{Fault, Random, Sim, Unsynced};
use super::{Engine, Tuning};

pub const LOCATION: LocationId = LocationId([7; 16]);

pub fn small() -> Tuning {
    Tuning {
        segment: 6000,
        records: 40,
        batch: 2500,
        spare: 1024,
        margin: 64,
        ..Tuning::default()
    }
}

pub fn oid(n: u64) -> ObjectId {
    let mut b = [0xee; 16];
    b[..8].copy_from_slice(&n.to_le_bytes());
    ObjectId(b)
}

/// 一个 id 的内容总是一样。
pub fn content(n: u64) -> Vec<u8> {
    let mut r = Random(n);
    let len = match n % 7 {
        0 => 0,
        1 => 64,
        2 => 2000 + r.below(1500),
        _ => r.below(700),
    };
    (0..len).map(|_| r.next() as u8).collect()
}

/// 一个 id 应当怎样。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fate {
    /// 写成功了：一定在。
    There,
    /// 删了、还没有落盘：断电之后在不在都行，在的话内容要对。
    Either,
    /// 写的时候报了错（或者混进了别的拷贝、坏了一处，说不准）：现在读不到，重新接入之后在不在都行。再删一次之后
    /// 和别的删掉了的一样。
    Unknown,
    /// 删了，也落盘了：一定不在。
    Gone,
}

#[derive(Clone, Default)]
struct Model {
    fates: BTreeMap<u64, Fate>,
    /// 盘上有一处坏了：可以有段文件留着不合并。
    damaged: bool,
    /// 坏了的那一处伤到的，不再管它们。
    hit: BTreeSet<u64>,
    /// 坏的是没有在用的一份（合并抄走之后还没有删掉的）：在用的那一份照样要对。删了、删除记录没有落盘时，断电
    /// 之后又读到的可能就是坏了的这一份，从那以后归 `hit`。
    spoiled: BTreeSet<u64>,
}

impl Model {
    fn set(&mut self, n: u64, f: Fate) {
        self.fates.insert(n, f);
    }

    /// 核对每一个。`reopened`：刚重新接入，说不准的从此看到的是什么就是什么。
    fn check(&mut self, e: &Engine, reopened: bool) -> Result<(), String> {
        let settled = {
            let s = e.lock();
            // 盘没有坏过：没有哪个段文件该被说成坏了。
            let kept = s.index.segments.values().filter_map(|s| s.kept.as_ref());
            let kept: Vec<_> = kept
                .chain(s.index.unreadable.iter().map(|u| &u.why))
                .collect();
            if !kept.is_empty() && !self.damaged {
                return Err(format!("说有坏了的：{kept:?}"));
            }
            s.index.deleted.is_empty()
        };
        for (n, fate) in &mut self.fates {
            let unsure = e.lock().index.unsure.contains(&oid(*n));
            let got = e.get(oid(*n), false);
            if got.is_ok() && *fate != Fate::There && self.spoiled.contains(n) {
                self.hit.insert(*n);
                continue;
            }
            match (&got, *fate) {
                (Ok(d), Fate::There | Fate::Either | Fate::Unknown) if *d == content(*n) => {}
                (Err(StorageError::NotFound), Fate::Gone | Fate::Either | Fate::Unknown) => {}
                _ => {
                    let got = got.map(|d| (d.len(), d == content(*n)));
                    return Err(format!("{n} 应当 {fate:?}，读到（长度，对不对）{got:?}"));
                }
            }
            if got.is_ok() && !unsure {
                // 原来说不准在不在盘上的，合并抄过去之后就在了。
                *fate = Fate::There;
            }
            if reopened {
                *fate = match got {
                    // 接入时落盘出了错：读得出来，也说了不一定在盘上。
                    Ok(_) if unsure => *fate,
                    Ok(_) => Fate::There,
                    Err(_) if *fate == Fate::Unknown => Fate::Unknown,
                    // 接入时落盘出了错，删除记录还等着再写一遍。
                    Err(_) if !settled && *fate == Fate::Either => Fate::Either,
                    Err(_) => Fate::Gone,
                };
            }
        }
        self.fates.retain(|n, _| !self.hit.contains(n));
        Ok(())
    }

    /// 删除记录都落盘了。还读得到的不是删掉的：没有写成，接入时又从缓存里读了出来，说不准在不在盘上。
    fn flushed(&mut self, e: &Engine) {
        let s = e.lock();
        for (n, f) in self.fates.iter_mut().filter(|(_, f)| **f == Fate::Either) {
            if !s.index.objects.contains_key(&oid(*n)) {
                *f = Fate::Gone;
            } else {
                assert!(s.index.unsure.contains(&oid(*n)), "{n} 删了，还在");
            }
        }
    }
}

struct Play {
    sim: Sim,
    engine: Option<Engine>,
    model: Model,
    random: Random,
    ids: u64,
    /// 从同一处分开、另外接着用的一份拷贝。
    twin: Option<Twin>,
}

struct Twin {
    sim: Sim,
    /// 分开之后那边删过的。
    deleted: BTreeSet<u64>,
    /// 分开之后这边写成的。
    fresh: BTreeSet<u64>,
}

impl Play {
    fn new(sim: Sim, seed: u64) -> Self {
        Self {
            sim,
            engine: None,
            model: Model::default(),
            random: Random(seed),
            ids: 24,
            twin: None,
        }
    }

    fn open(&mut self) -> Result<(), StorageError> {
        self.engine = None;
        let e = Engine::open(self.sim.files(), LOCATION, small(), true)?;
        self.engine = Some(e);
        Ok(())
    }

    fn engine(&self) -> &Engine {
        self.engine.as_ref().unwrap()
    }

    fn unsure(&self, n: u64) -> bool {
        self.engine().lock().index.unsure.contains(&oid(n))
    }

    /// 一起写几个，落在同一批里。
    fn write(&mut self, ids: &[u64]) -> Result<(), String> {
        let mut waiting = Vec::new();
        for &n in ids {
            let there = self.model.fates.get(&n) == Some(&Fate::There) && !self.unsure(n);
            let again = waiting.iter().any(|(m, _)| *m == n);
            match self.engine().enqueue(oid(n), &content(n)) {
                Ok(t) if !there && !again => waiting.push((n, t)),
                Err(StorageError::AlreadyExists) if there || again => {}
                r => return Err(format!("写 {n}（在：{there}）：{r:?}")),
            }
        }
        for (n, ticket) in waiting {
            let r = self.engine().wait(ticket);
            match r {
                Ok(()) => {
                    self.model.set(n, Fate::There);
                    if let Some(t) = &mut self.twin {
                        t.fresh.insert(n);
                    }
                }
                // 原来的那一份还在。
                Err(_) if self.unsure(n) => {}
                Err(_) => self.model.set(n, Fate::Unknown),
            }
            if r.is_err() && !self.sim.is_off() {
                // 没有断电：说没写成就读不到。
                let got = self.engine().get(oid(n), false);
                if got != Err(StorageError::NotFound) && !self.unsure(n) {
                    return Err(format!("{n} 说没有写成，却读得到"));
                }
            }
        }
        Ok(())
    }

    fn erase(&mut self, n: u64) -> Result<(), String> {
        let fate = self.model.fates.get(&n).copied();
        let there = fate == Some(Fate::There) || self.unsure(n);
        let known = there || fate == Some(Fate::Unknown);
        match self.engine().delete(oid(n)) {
            Ok(_) if there => self.model.set(n, Fate::Either),
            // 报了错的那一条也删掉。
            Err(StorageError::NotFound) if !there => {
                if known {
                    self.model.set(n, Fate::Either);
                }
            }
            // 上一次删除记录没有写下去：没有删。
            Err(StorageError::Transient(_)) if known && self.engine().lock().stuck.is_some() => {}
            r => return Err(format!("删 {n}（在：{there}）：{r:?}")),
        }
        Ok(())
    }

    /// 把等着的删除记录写下去。有删不掉的段文件时也出错，删除记录照样要写下去。
    fn flush(&mut self) {
        let _ = self.engine().flush();
        if !self.sim.is_off() && self.engine().lock().index.deleted.is_empty() {
            self.model.flushed(self.engine.as_ref().unwrap());
        }
    }

    /// 随机做一件事。盘断电了、出错了都照实记进模型。
    fn act(&mut self) -> Result<(), String> {
        let what = self.random.below(100);
        match what {
            // 几个一起写，落在同一批里。
            0..45 => {
                let mut ids = Vec::new();
                for _ in 0..1 + self.random.below(4) {
                    let mut n = self.random.below(self.ids);
                    // 说不准在不在盘上的，多写几次。
                    if self.random.chance(20) {
                        let s = self.engine().lock();
                        let unsure = (0..self.ids).find(|n| s.index.unsure.contains(&oid(*n)));
                        n = unsure.unwrap_or(n);
                    }
                    ids.push(n);
                }
                ids.retain(|n| !self.model.hit.contains(n));
                self.write(&ids)?;
            }
            45..70 => {
                let n = self.random.below(self.ids);
                if !self.model.hit.contains(&n) {
                    self.erase(n)?;
                }
            }
            70..78 => self.flush(),
            78..96 => {
                let how = [
                    MergeUrgency::Routine,
                    MergeUrgency::LowSpace,
                    MergeUrgency::All,
                ][self.random.below(3) as usize];
                let most = self.random.below(4000);
                let _ = self.engine().merge_step(most, how);
            }
            _ => {
                self.engine().close(true);
                if self.sim.is_off() {
                    return Ok(());
                }
                // 出错的那一次正好在接入时：不接入，再试一次就行。
                let opened = self.open().or_else(|_| self.open());
                if self.sim.is_off() {
                    return Ok(());
                }
                opened.map_err(|e| format!("重新接入：{e}"))?;
                let e = self.engine.take().unwrap();
                self.model.check(&e, true)?;
                self.engine = Some(e);
            }
        }
        Ok(())
    }

    /// 做 `count` 件事，断电就停。
    fn run(&mut self, count: usize) -> Result<(), String> {
        for step in 0..count {
            if self.sim.is_off() {
                break;
            }
            self.act().map_err(|e| format!("第 {step} 件事：{e}"))?;
            if self.sim.is_off() {
                break;
            }
            let e = self.engine.take().unwrap();
            self.model
                .check(&e, false)
                .map_err(|e| format!("第 {step} 件事之后：{e}"))?;
            self.engine = Some(e);
        }
        Ok(())
    }

    /// 断过电了：重新接入（接入的时候可能再断一次），核对；再用一阵、全部合并、正常停下，都还对。
    fn recover(&mut self, how: Unsynced, seed: u64) -> Result<(), String> {
        let mut r = Random(seed);
        self.engine = None;
        self.sim = self.sim.power_cut(how, r.next());
        if r.chance(50) {
            self.sim.cut_after(1 + r.below(8));
            if self.open().is_ok() {
                // 接入时没有用到那么多步：接着做到断电。
                let _ = self.engine().flush();
                let _ = self.engine().merge_step(5000, MergeUrgency::All);
                self.engine = None;
            }
            self.sim = self.sim.power_cut(Unsynced::Mixed, r.next());
        }
        self.open().map_err(|e| format!("断电后接入：{e}"))?;
        let e = self.engine.take().unwrap();
        self.model
            .check(&e, true)
            .map_err(|e| format!("断电后：{e}"))?;
        self.engine = Some(e);
        self.random = r;
        self.run(6)?;
        self.finish()
    }

    /// 合并到没有可做的，停下，再接入：都对，没有多占空间。
    fn finish(&mut self) -> Result<(), String> {
        self.sim.cannot_remove([]);
        if self.model.damaged {
            return self.finish_damaged();
        }
        for n in 0.. {
            let s = (self.engine()).merge_step(1500, MergeUrgency::All);
            let s = s.map_err(|e| format!("合并：{e}"))?;
            if s.done {
                break;
            }
            if s.blocked.is_some() || n > 1000 {
                return Err(format!("合并停不下来：{s:?}"));
            }
        }
        let e = self.engine.take().unwrap();
        self.model
            .check(&e, false)
            .map_err(|e| format!("合并后：{e}"))?;
        e.close(true);
        self.open().map_err(|e| format!("停下后接入：{e}"))?;
        self.model.flushed(self.engine.as_ref().unwrap());
        let e = self.engine.take().unwrap();
        self.model
            .check(&e, true)
            .map_err(|e| format!("停下再接入：{e}"))?;
        let state = e.lock();
        let index = &state.index;
        let live: u64 = index.segments.values().map(|s| s.live).sum();
        let there = self.model.fates.iter().filter(|(_, f)| **f == Fate::There);
        let want: u64 = { there }
            .map(|(n, _)| 64 + (content(*n).len() as u64).next_multiple_of(64))
            .sum();
        let dead: u64 = index.segments.values().map(|s| index.dead_content(s)).sum();
        if live != want || dead != 0 || index.objects.len() as u64 > self.ids {
            return Err(format!("在用 {live}，应当 {want}；用不着的 {dead}"));
        }
        // 删除记录没有要它的了，只有它们的段文件也就没有了。
        if let Some(s) = (index.segments.values()).find(|s| s.live == 0 && !s.active) {
            return Err(format!("里面没有在用的，还留着：{s:?}"));
        }
        drop(state);
        self.engine = Some(e);
        Ok(())
    }
}

/// 随机历史里另外的那些事，见 [`ordeal`]。
impl Play {
    /// 有坏了的段文件留着：合并一阵，停下再接入几次，都对。
    fn finish_damaged(&mut self) -> Result<(), String> {
        for _ in 0..3 {
            for _ in 0..20 {
                let _ = self.engine().merge_step(1500, MergeUrgency::All);
            }
            self.engine().close(true);
            self.open().map_err(|e| format!("停下后接入：{e}"))?;
            let e = self.engine.take().unwrap();
            self.model
                .check(&e, true)
                .map_err(|e| format!("坏了一处，停下再接入：{e}"))?;
            self.engine = Some(e);
        }
        Ok(())
    }

    /// 从现在起随便哪几个段文件删不掉，或者又都删得掉。
    fn hold_files(&mut self) {
        let r = &mut self.random;
        let mut names = self.sim.segments();
        let some = [0, 30, 60][r.below(3) as usize];
        names.retain(|_| r.chance(some));
        self.sim.cannot_remove(names);
    }

    /// 改坏随便一处的几个字节。只在刚断过电、没有接入的时候：都已经落盘。
    fn damage(&mut self) {
        let names = self.sim.segments();
        if names.is_empty() || self.model.damaged {
            return;
        }
        let r = &mut self.random;
        let name = &names[r.below(names.len() as u64) as usize];
        let len = self.sim.read(name).len() as u64;
        if len == 0 {
            return;
        }
        let at = r.below(len);
        let hit = at..(at + 1 + r.below(8)).min(len);
        // 看坏之前哪些在用的压在上面。
        let Ok(e) = Engine::open(self.sim.copy().files(), LOCATION, small(), false) else {
            return;
        };
        for n in 0..self.ids {
            let s = e.lock();
            if let Some(p) = s.index.objects.get(&oid(n)) {
                let from = u64::from(p.at) * 64;
                let to = from + 64 + u64::from(p.len).next_multiple_of(64);
                if s.index.segments[&p.slot].path() == *name && from < hit.end && hit.start < to {
                    self.model.hit.insert(n);
                }
            }
        }
        drop(e);
        let segment = name.rsplit('/').next().and_then(SegmentId::parse).unwrap();
        for (i, b) in self.sim.read(name).as_chunks().0.iter().enumerate() {
            let at = i as u64 * 64;
            let head = RecordHead::decode(&segment, at, b);
            if let Some(h) = head.filter(|h| h.kind == Kind::Object)
                && at < hit.end
                && hit.start < at + h.size()
            {
                let n = u64::from_le_bytes(h.id[..8].try_into().unwrap());
                self.model.spoiled.insert(n);
            }
        }
        self.sim.damage(name, hit);
        self.model.damaged = true;
        self.model.fates.retain(|n, _| !self.model.hit.contains(n));
        // 坏的可能是一条删除记录。
        for f in self.model.fates.values_mut().filter(|f| **f != Fate::There) {
            *f = Fate::Unknown;
        }
    }

    /// 拷一份，另外用一阵。
    fn split(&mut self) {
        let sim = self.sim.copy();
        sim.cannot_remove([]);
        let Ok(e) = Engine::open(sim.files(), LOCATION, small(), true) else {
            return;
        };
        // 分开之前删了、这边还没有落盘的，那份拷贝里可能已经有删除记录：断电之后这边又有，也算删过。
        let there = |n: &u64| self.model.fates.get(n) == Some(&Fate::There);
        let mut deleted: BTreeSet<u64> = (0..self.ids).filter(|n| !there(n)).collect();
        let r = &mut self.random;
        for _ in 0..r.below(30) {
            let n = r.below(self.ids);
            match r.below(10) {
                0..5 => drop(e.put(oid(n), &content(n))),
                5..8 => {
                    let _ = e.delete(oid(n));
                    deleted.insert(n);
                }
                8 => drop(e.flush()),
                _ => drop(e.merge_step(r.below(6000), MergeUrgency::All)),
            }
        }
        e.close(true);
        self.twin = Some(Twin {
            sim,
            deleted,
            fresh: BTreeSet::new(),
        });
    }

    /// 把那一份的一些段文件拿过来。同名的用这边的。
    fn mix(&mut self) {
        let Some(t) = self.twin.take() else { return };
        let names = self.sim.segments();
        for name in t.sim.segments() {
            if !names.contains(&name) && self.random.chance(70) {
                self.sim.write(&name, t.sim.read(&name));
            }
        }
        for n in (0..self.ids).filter(|n| !self.model.hit.contains(n)) {
            let f = self.model.fates.entry(n).or_insert(Fate::Unknown);
            // 分开之后这边写成的，和分开之前写的、那边没有删过的，都在。
            if *f != Fate::There || t.deleted.contains(&n) && !t.fresh.contains(&n) {
                *f = Fate::Unknown;
            }
        }
    }

    /// 接入到一半断电或者被杀掉，一连几次。
    fn open_and_die(&mut self) {
        for _ in 0..1 + self.random.below(4) {
            self.sim.cut_after(1 + self.random.below(8));
            if self.open().is_ok() && self.random.chance(50) {
                let _ = self.engine().merge_step(5000, MergeUrgency::All);
            }
            self.engine = None;
            self.sim = match self.random.chance(40) {
                true => self.sim.restarted(),
                false => (self.sim).power_cut(Unsynced::Mixed, self.random.next()),
            };
        }
    }
}

/// 从头做一遍，不断电，一共几步。
fn steps_of(seed: u64, count: usize) -> u64 {
    let mut p = Play::new(Sim::new(seed), seed);
    p.open().unwrap();
    p.run(count).unwrap_or_else(|e| panic!("种子 {seed}：{e}"));
    p.finish().unwrap_or_else(|e| panic!("种子 {seed}：{e}"));
    p.sim.steps()
}

#[test]
fn random_operations_match_the_model_with_reopening() {
    for seed in 0..60 {
        steps_of(seed, 120);
    }
}

/// 在每一步断电，三种办法，接入时可能再断一次。
#[test]
fn a_power_cut_at_every_step_loses_nothing_confirmed() {
    let mut cuts = 0;
    for seed in 0..12 {
        let steps = steps_of(seed, 40);
        for cut in 1..=steps {
            for (i, how) in [
                Unsynced::Lost,
                Unsynced::Kept,
                Unsynced::Mixed,
                Unsynced::Mixed,
            ]
            .into_iter()
            .enumerate()
            {
                let sim = Sim::new(seed);
                sim.cut_after(cut);
                let mut p = Play::new(sim, seed);
                let r = match p.open() {
                    Ok(()) => p.run(40),
                    Err(_) => Ok(()),
                };
                let again = seed << 32 | cut << 8 | i as u64;
                r.and_then(|()| p.recover(how, again))
                    .unwrap_or_else(|e| panic!("种子 {seed}，第 {cut} 步断电，{how:?} {i}：{e}"));
                cuts += 1;
            }
        }
    }
    println!("断电 {cuts} 次");
    assert!(cuts > 4000);
}

/// 在每一步进程被杀掉、系统还在：接入时从缓存里读得到没有落盘的，这时再断电，它们可能不在。
#[test]
fn a_killed_process_and_then_a_power_cut_while_opening_lose_nothing_confirmed() {
    for seed in 300..308 {
        let steps = steps_of(seed, 40);
        for kill in 1..=steps {
            for cut in 1..=5 {
                let sim = Sim::new(seed);
                sim.cut_after(kill);
                let mut p = Play::new(sim, seed);
                let r = match p.open() {
                    Ok(()) => p.run(40),
                    Err(_) => Ok(()),
                };
                p.engine = None;
                p.sim = p.sim.restarted();
                p.sim.cut_after(cut);
                let _ = p.open();
                r.and_then(|()| p.recover(Unsynced::Mixed, kill << 8 | cut))
                    .unwrap_or_else(|e| {
                        panic!("种子 {seed}，第 {kill} 步被杀，再过 {cut} 步断电：{e}")
                    });
            }
        }
    }
}

/// 在每一步出一次错（设备错误、写满）：说没写成的读不到，以前的都在，之后照常能用；然后断电、只是进程没了、
/// 正常停下，都对。
#[test]
fn an_error_at_every_step_loses_nothing_confirmed() {
    for seed in 100..108 {
        let steps = steps_of(seed, 40);
        for at in 1..=steps {
            for fault in [Fault::Io, Fault::Full] {
                for after in 0..3 {
                    let sim = Sim::new(seed);
                    let mut p = Play::new(sim, seed);
                    p.open().unwrap();
                    p.sim.fault_after(at.saturating_sub(p.sim.steps()), fault);
                    let r = p.run(40).inspect(|()| p.sim.no_fault());
                    let r = r.and_then(|()| match after {
                        0 => p.recover(Unsynced::Mixed, at),
                        1 => {
                            // 缓存里的还在，落盘失败的看着像在。
                            p.engine = None;
                            p.sim = p.sim.restarted();
                            p.open().map_err(|e| e.to_string())?;
                            let e = p.engine.take().unwrap();
                            p.model.check(&e, true)?;
                            p.engine = Some(e);
                            p.recover(Unsynced::Lost, at)
                        }
                        _ => p.finish(),
                    });
                    r.unwrap_or_else(|e| {
                        panic!("种子 {seed}，第 {at} 步 {fault:?}，之后 {after}：{e}")
                    });
                }
            }
        }
    }
}

/// 随机的一段经历：出错、断电、进程被杀、正常停下随便接在一起，接入的时候也会出错和断电，之后接着用。有的
/// 另外还有：几个段文件删不掉，混进一份拷贝里接着用过的段文件，盘上坏了一处，接入时一连断几次。
fn ordeal(seed: u64) -> Result<(), String> {
    let mut r = Random(seed ^ 0x5eed);
    let sim = Sim::new(seed);
    if r.chance(20) {
        sim.short();
    }
    let mut p = Play::new(sim, seed);
    let (holds, mixes, damages, dies) = (r.chance(40), r.chance(30), r.chance(20), r.chance(30));
    for _ in 0..2 + r.below(8) {
        p.sim.no_fault();
        if holds && r.chance(50) {
            p.hold_files();
        }
        match r.below(4) {
            0 => p.sim.cut_after(1 + r.below(40)),
            1 => p.sim.fault_after(1 + r.below(30), Fault::Io),
            2 => p.sim.fault_after(1 + r.below(30), Fault::Full),
            _ => {}
        }
        if p.engine.is_none() {
            // 出错时不接入，再试；断电了就不试了。
            while !p.sim.is_off() && p.open().is_err() {}
            if !p.sim.is_off() {
                let e = p.engine.take().unwrap();
                p.model.check(&e, true).map_err(|e| format!("接入：{e}"))?;
                p.engine = Some(e);
            }
        }
        if !p.sim.is_off() {
            p.run(r.below(25) as usize)?;
        }
        match r.below(5) {
            0 if !p.sim.is_off() => {}
            1 if !p.sim.is_off() => {
                // 停下的中间断电、出错，或者被杀掉。
                p.engine().close(true);
                p.engine = None;
                if r.chance(50) {
                    p.sim = p.sim.restarted();
                }
            }
            2 | 3 => {
                p.engine = None;
                p.sim = p.sim.restarted();
            }
            _ => {
                p.engine = None;
                let how = [
                    Unsynced::Lost,
                    Unsynced::Kept,
                    Unsynced::Mixed,
                    Unsynced::Mixed,
                ];
                p.sim = p.sim.power_cut(how[r.below(4) as usize], r.next());
                if damages && r.chance(40) {
                    p.damage();
                }
            }
        }
        if p.engine.is_none() {
            if mixes && r.chance(60) {
                match p.twin.is_some() {
                    true => p.mix(),
                    false => p.split(),
                }
            }
            if dies && r.chance(50) {
                p.open_and_die();
            }
        }
    }
    p.sim.no_fault();
    p.engine = None;
    p.recover(Unsynced::Mixed, r.next())
}

pub fn in_parallel(cases: std::ops::Range<u64>, run: impl Fn(u64) -> Result<(), String> + Sync) {
    let next = std::sync::atomic::AtomicU64::new(cases.start);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if n >= cases.end {
                        return;
                    }
                    run(n).unwrap_or_else(|e| panic!("第 {n} 种：{e}"));
                    if (n - cases.start + 1).is_multiple_of(100_000) {
                        println!("试过约 {} 种", n - cases.start + 1);
                    }
                }
            });
        }
    });
}

fn ordeals(seeds: std::ops::Range<u64>) {
    in_parallel(seeds, ordeal);
}

/// 围着一个 object 做的一件事。
#[derive(Clone, Copy, Debug)]
enum Act {
    Put,
    /// 写下去了，落盘出错。
    FailedPut,
    Delete,
    Flush,
    /// 合并只抄一条。
    MergeOne,
    MergeAll,
    /// 现有的段文件从此都删不掉；已经这样时，又都删得掉。
    Hold,
    /// 写下去了、没有落盘时进程被杀掉，接入时落盘又出错：说不准在不在盘上。
    KillUnsure,
    /// 断电，没有落盘的都没有了；或者都在。
    Cut(Unsynced),
}

const ACTS: [Act; 10] = [
    Act::Put,
    Act::FailedPut,
    Act::Delete,
    Act::Flush,
    Act::MergeOne,
    Act::MergeAll,
    Act::Hold,
    Act::KillUnsure,
    Act::Cut(Unsynced::Lost),
    Act::Cut(Unsynced::Kept),
];

/// 第 `code` 种先后（按十进制的各位取），做完之后都核对。
fn short_history(mut code: u64, len: u32) -> Result<(), String> {
    let mut p = Play::new(Sim::new(1), 1);
    let opened = |p: &mut Play| {
        p.open().map_err(|e| format!("接入：{e}"))?;
        p.sim.no_fault();
        let e = p.engine.take().unwrap();
        p.model.check(&e, true)?;
        p.engine = Some(e);
        Ok::<_, String>(())
    };
    opened(&mut p)?;
    // 一开始就有可以合并的，里面有别的还在用。
    p.write(&[3, 5])?;
    p.write(&[4])?;
    p.erase(3)?;
    p.flush();
    let mut held = false;
    for _ in 0..len {
        let act = ACTS[code as usize % ACTS.len()];
        code /= ACTS.len() as u64;
        match act {
            Act::Put => p.write(&[5])?,
            Act::FailedPut => {
                p.sim.fault_after(2, Fault::Io);
                p.write(&[5])?;
                p.sim.no_fault();
            }
            Act::Delete => p.erase(5)?,
            Act::Flush => p.flush(),
            Act::MergeOne => drop(p.engine().merge_step(1, MergeUrgency::All)),
            Act::MergeAll => drop(p.engine().merge_step(1 << 20, MergeUrgency::All)),
            Act::Hold => {
                held = !held;
                let names = if held { p.sim.segments() } else { Vec::new() };
                p.sim.cannot_remove(names);
            }
            Act::KillUnsure => {
                p.sim.cut_after(2);
                p.write(&[5])?;
                p.engine = None;
                p.sim = p.sim.restarted();
                p.sim.fault_after(1, Fault::Io);
                opened(&mut p)?;
            }
            Act::Cut(how) => {
                p.engine = None;
                p.sim = p.sim.power_cut(how, 1);
                opened(&mut p)?;
            }
        }
        let e = p.engine.take().unwrap();
        p.model.check(&e, false)?;
        p.engine = Some(e);
    }
    p.engine = None;
    p.sim = p.sim.power_cut(Unsynced::Lost, 1);
    opened(&mut p)?;
    p.finish()
}

/// 围着一个 object 的每一种这么长的历史，一种也不漏。`cargo test` 做四步的（一万种）；环境变量 `HISTORY` 可以
/// 定得更长。
#[test]
fn every_short_history_of_one_object_ends_right() {
    let len = std::env::var("HISTORY").map_or(4, |v| v.parse().unwrap());
    in_parallel(0..(ACTS.len() as u64).pow(len), |code| {
        short_history(code, len).map_err(|e| {
            let acts = (0..len).map(|i| ACTS[(code / 10_u64.pow(i) % 10) as usize]);
            format!("{:?}：{e}", acts.collect::<Vec<_>>())
        })
    });
}

#[test]
fn errors_kills_and_power_cuts_in_any_order_lose_nothing_confirmed() {
    ordeals(0..3000);
}

/// 跑多久由环境变量 `ORDEALS` 定（多少段经历，默认二十万），从 `ORDEALS_FROM` 起：
/// `cargo test --release -p filestore-core --lib -- --ignored a_long_random_run`
#[test]
#[ignore]
fn a_long_random_run() {
    let number = |name: &str, or| std::env::var(name).map_or(or, |v| v.parse().unwrap());
    let from = number("ORDEALS_FROM", 1 << 32);
    ordeals(from..from + number("ORDEALS", 200_000));
}

/// 盘只有这么大，每次读写都可能只做一部分：写不下的说写不下，别的都在；删掉一些、合并之后又写得下。
#[test]
fn a_full_disk_refuses_and_recovers() {
    let (mut refused, mut stuck) = (0, 0);
    for seed in 200..260 {
        let sim = Sim::new(seed);
        sim.short();
        let capacity = 9000 + seed % 7 * 3000;
        sim.capacity(Some(capacity));
        let mut p = Play::new(sim, seed);
        p.open().unwrap();
        for _ in 0..6 {
            p.run(20).unwrap_or_else(|e| panic!("种子 {seed}：{e}"));
            refused += p
                .model
                .fates
                .values()
                .filter(|f| **f == Fate::Unknown)
                .count();
        }
        // 全部删掉：再满也删得掉、腾得出来。
        for n in 0..p.ids {
            if p.engine().delete(oid(n)).is_ok() {
                p.model.set(n, Fate::Either);
            }
        }
        if p.engine().flush().is_err() {
            // 几个段文件互相留着对方的删除记录，占着的空间又都用完了：还读不到它们，腾出一点就行。
            stuck += 1;
            p.model
                .check(p.engine.as_ref().unwrap(), false)
                .unwrap_or_else(|e| panic!("种子 {seed}：{e}"));
            p.sim.capacity(Some(capacity + 3000));
            (p.engine().flush()).unwrap_or_else(|e| panic!("种子 {seed}：盘满时删不掉：{e}"));
        }
        p.model.flushed(p.engine.as_ref().unwrap());
        p.finish().unwrap_or_else(|e| panic!("种子 {seed}：{e}"));
        p.engine().put(oid(1), &content(1)).unwrap();
    }
    println!("说写不下 {refused} 次，盘满时删除记录写不下 {stuck} 次");
    assert!(refused > 100 && stuck < 6, "{refused} {stuck}");
}
