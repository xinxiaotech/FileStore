//! 在每一步断电、出错、写满：接入之后确认了的都在，读到的从来不是错的。
//!
//! 每个 object 的内容由 id 定，参照模型记着每个 id 现在应当怎样（[`Fate`]）。

use std::collections::BTreeMap;

use super::super::{LocationId, MergeUrgency, ObjectId, StorageError};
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
    /// 写的时候报了错：现在读不到，重新接入之后在不在都行。再删一次之后和别的删掉了的一样。
    Unknown,
    /// 删了，也落盘了：一定不在。
    Gone,
}

#[derive(Clone, Default)]
struct Model(BTreeMap<u64, Fate>);

impl Model {
    fn set(&mut self, n: u64, f: Fate) {
        self.0.insert(n, f);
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
            if !kept.is_empty() {
                return Err(format!("说有坏了的：{kept:?}"));
            }
            s.index.deleted.is_empty()
        };
        for (n, fate) in &mut self.0 {
            let unsure = e.lock().index.unsure.contains(&oid(*n));
            let got = e.get(oid(*n), false);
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
        Ok(())
    }

    /// 删除记录都落盘了。还读得到的不是删掉的：没有写成，接入时又从缓存里读了出来，说不准在不在盘上。
    fn flushed(&mut self, e: &Engine) {
        let s = e.lock();
        for (n, f) in self.0.iter_mut().filter(|(_, f)| **f == Fate::Either) {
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
}

impl Play {
    fn new(sim: Sim, seed: u64) -> Self {
        Self {
            sim,
            engine: None,
            model: Model::default(),
            random: Random(seed),
            ids: 24,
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

    /// 随机做一件事。盘断电了、出错了都照实记进模型。
    fn act(&mut self) -> Result<(), String> {
        let what = self.random.below(100);
        match what {
            // 几个一起写，落在同一批里。
            0..45 => {
                let count = 1 + self.random.below(4);
                let mut waiting = Vec::new();
                for _ in 0..count {
                    let n = self.random.below(self.ids);
                    let there = self.model.0.get(&n) == Some(&Fate::There) && !self.unsure(n);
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
                        Ok(()) => self.model.set(n, Fate::There),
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
            }
            45..70 => {
                let n = self.random.below(self.ids);
                let fate = self.model.0.get(&n).copied();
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
                    Err(StorageError::Transient(_))
                        if known && self.engine().lock().stuck.is_some() => {}
                    r => return Err(format!("删 {n}（在：{there}）：{r:?}")),
                }
            }
            70..78 => {
                if self.engine().flush().is_ok() {
                    self.model.flushed(self.engine.as_ref().unwrap());
                }
            }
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
        let there = self.model.0.iter().filter(|(_, f)| **f == Fate::There);
        let want: u64 = { there }
            .map(|(n, _)| 64 + (content(*n).len() as u64).next_multiple_of(64))
            .sum();
        let dead: u64 = index.segments.values().map(|s| index.dead_content(s)).sum();
        if live != want || dead != 0 || index.objects.len() as u64 > self.ids {
            return Err(format!("在用 {live}，应当 {want}；用不着的 {dead}"));
        }
        drop(state);
        self.engine = Some(e);
        Ok(())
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

/// 随机的一段经历：出错、断电、进程被杀、正常停下随便接在一起，接入的时候也会出错和断电，之后接着用。
fn ordeal(seed: u64) -> Result<(), String> {
    let mut r = Random(seed ^ 0x5eed);
    let sim = Sim::new(seed);
    if r.chance(20) {
        sim.short();
    }
    let mut p = Play::new(sim, seed);
    for _ in 0..2 + r.below(8) {
        p.sim.no_fault();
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
            }
        }
    }
    p.sim.no_fault();
    p.engine = None;
    p.recover(Unsynced::Mixed, r.next())
}

fn ordeals(seeds: std::ops::Range<u64>) {
    let next = std::sync::atomic::AtomicU64::new(seeds.start);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if seed >= seeds.end {
                        return;
                    }
                    ordeal(seed).unwrap_or_else(|e| panic!("种子 {seed}：{e}"));
                }
            });
        }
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
            refused += p.model.0.values().filter(|f| **f == Fate::Unknown).count();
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
