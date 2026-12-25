//! 每次接入时，随便哪几个段文件读不出来、哪几个不见了，之后又都回来：小的情形一种一种全部试过。
//!
//! 和 [`super::crash_tests`] 分开的另一个小的参照：只围着一个 object，每做一件事就照盘上的字节核对，不问驱动
//! 它觉得哪一条在用。要守住的只有一句话：答应过在的，任何时候都还有一条没有删除记录说到它的（连同读不出来、
//! 不见了的段文件一起算）。

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use super::super::{MergeUrgency, Residue, StorageError};
use super::crash_tests::{LOCATION, OnDisk, content, in_parallel, oid, on_disk, small};
use super::simulated::{Fault, Sim, Unsynced};
use super::{Engine, Tuning};

/// 围着它。
const IT: u64 = 5;

/// 一开始的一步，各自写在一个段文件里。
#[derive(Clone, Copy, Debug)]
enum First {
    Put,
    Delete,
    /// 报了错，其实写成了。
    FailedPut,
}

const FIRSTS: [First; 3] = [First::Put, First::Delete, First::FailedPut];

/// 接入之后做什么。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Do {
    Put,
    Delete,
    Merge,
}

const DOS: [&[Do]; 8] = [
    &[],
    &[Do::Put],
    &[Do::Delete],
    &[Do::Merge],
    &[Do::Put, Do::Merge],
    &[Do::Merge, Do::Put],
    &[Do::Delete, Do::Merge],
    &[Do::Put, Do::Delete, Do::Merge],
];

/// 这次接入时一个段文件怎样。
#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Fine,
    Unreadable,
    Absent,
}

/// 一位一位地取出来：每个数是一种情形。
struct Code(u64);

impl Code {
    fn below(&mut self, n: usize) -> usize {
        let n = n as u64;
        let out = self.0 % n;
        self.0 /= n;
        out as usize
    }
}

fn tuning() -> Tuning {
    Tuning {
        // 每个文件都小得可以合并。
        segment: 3000,
        ..small()
    }
}

struct Case {
    sim: Sim,
    /// 答应过在的：写成了，之后没有删。
    promised: BTreeSet<u64>,
    /// 说到它的删除记录在不见了的段文件里的时候接入过：驱动看不出来，不保证它（见设计）。再写成时重新算。
    waived: bool,
    log: String,
}

fn valid(all: &[OnDisk], n: u64) -> usize {
    all.iter()
        .filter(|o| !o.delete && o.valid && o.n == n)
        .count()
}

impl Case {
    fn open(&self, faulty: bool) -> Result<Engine, String> {
        if faulty {
            self.sim.fault_after(1, Fault::Io);
        }
        let open = || Engine::open(self.sim.files(), LOCATION, tuning(), true);
        let e = open();
        self.sim.no_fault();
        e.or_else(|_| open()).map_err(|e| format!("接入：{e}"))
    }

    /// 照盘上的字节：答应过的都还有算数的一条。
    fn holds(&self) -> Result<(), String> {
        let all = on_disk(&self.sim);
        for n in &self.promised {
            if valid(&all, *n) == 0 && !(*n == IT && self.waived) {
                return Err(format!("{n} 没有算数的记录了"));
            }
        }
        Ok(())
    }

    /// 停下：正常停下，或者断电。
    fn stop(&mut self, e: Engine, clean: bool) {
        if clean {
            e.close(true);
        }
        drop(e);
        self.sim = self.sim.power_cut(Unsynced::Lost, 1);
    }

    fn first(&mut self, step: First, i: u64) -> Result<(), String> {
        let e = self.open(false)?;
        // 每个文件里另有一个一直在用的。
        e.put(oid(10 + i), &content(10 + i)).unwrap();
        self.promised.insert(10 + i);
        match step {
            First::Put => {
                if e.put(oid(IT), &content(IT)).is_ok() {
                    self.promised.insert(IT);
                }
            }
            First::Delete => {
                let _ = e.delete(oid(IT));
                self.promised.remove(&IT);
                e.flush().unwrap();
            }
            First::FailedPut => {
                self.sim.fault_after(2, Fault::Done);
                let _ = e.put(oid(IT), &content(IT));
                self.sim.no_fault();
            }
        }
        let (s, mut w) = e.take_writer(e.lock());
        drop(s);
        e.seal(&mut w);
        e.return_writer(&mut e.lock(), w);
        self.stop(e, false);
        Ok(())
    }

    /// 接入一次，做几件事，停下。
    fn round(&mut self, code: &mut Code) -> Result<(), String> {
        let states: Vec<(String, State)> = (self.sim.segments().into_iter())
            .map(|n| {
                (
                    n,
                    [State::Fine, State::Unreadable, State::Absent][code.below(3)],
                )
            })
            .collect();
        let dos = DOS[code.below(DOS.len())];
        let (faulty, clean) = (code.below(2) == 1, code.below(2) == 1);
        self.log += &format!(
            "\n  {:?} {dos:?} 接入时落盘出错 {faulty} 正常停下 {clean}",
            states.iter().map(|(_, s)| s).collect::<Vec<_>>()
        );
        let before = on_disk(&self.sim);
        let state = |name: &str| states.iter().find(|(n, _)| n == name).map(|(_, s)| *s);
        let is = |o: &OnDisk, s| state(&o.name) == Some(s);
        let blind = states.iter().any(|(_, s)| *s == State::Unreadable);
        let lacks = states.iter().any(|(_, s)| *s == State::Absent);
        let unknown = (before.iter()).any(|o| o.delete && o.n == IT && is(o, State::Absent));
        self.waived |= unknown;
        let mut absent = Vec::new();
        for (name, s) in &states {
            match s {
                State::Fine => {}
                State::Unreadable => self.sim.make_unreadable(name, 0..1 << 20),
                State::Absent => absent.push((name.clone(), self.sim.take(name))),
            }
        }

        let e = self.open(faulty)?;
        for (i, act) in [None]
            .into_iter()
            .chain(dos.iter().copied().map(Some))
            .enumerate()
        {
            let hidden = matches!(e.get(oid(IT), false), Err(StorageError::Transient(_)));
            let there = self.promised.contains(&IT);
            match act {
                None => {}
                Some(Do::Put) => match e.put(oid(IT), &content(IT)) {
                    Ok(()) => {
                        self.promised.insert(IT);
                        self.waived = unknown;
                    }
                    // 真的有才能这样说；不见了的段文件里有说到它的删除记录时，驱动看不出来。
                    Err(StorageError::AlreadyExists) if there || unknown => {}
                    Err(StorageError::AlreadyExists) if valid(&before, IT) > 0 => {
                        // 没有答应过，但是确实有：从此算答应过。
                        self.promised.insert(IT);
                    }
                    r => return Err(format!("第 {i} 件，写：{r:?}")),
                },
                Some(Do::Delete) => {
                    let r = e.delete(oid(IT));
                    match r {
                        Ok(_) | Err(StorageError::NotFound) if !hidden => {
                            self.promised.remove(&IT);
                        }
                        Err(StorageError::Transient(_)) if hidden && blind => {}
                        r => return Err(format!("第 {i} 件，删：{r:?}")),
                    }
                    e.flush().map_err(|e| format!("删除记录：{e}"))?;
                    // 说删掉了的，看得见的里面都说到了。
                    let now = on_disk(&self.sim);
                    let left = (now.iter())
                        .filter(|o| !o.delete && o.valid && o.n == IT)
                        .any(|o| !is(o, State::Unreadable));
                    if !hidden && left {
                        return Err(format!("第 {i} 件，删了，还有一条"));
                    }
                }
                Some(Do::Merge) => {
                    for _ in 0..30 {
                        let s = e.merge_step(1 << 20, MergeUrgency::All);
                        if s.map_err(|e| format!("合并：{e}"))?.done {
                            break;
                        }
                    }
                    let clean = e.residue(u64::MAX, || true) != Residue::Possible;
                    let now = on_disk(&self.sim);
                    if clean && (blind || now.iter().any(|o| !o.delete && !o.valid)) {
                        return Err(format!("第 {i} 件，说没有旧内容了，其实有"));
                    }
                }
            }
            for n in &self.promised {
                match e.get(oid(*n), false) {
                    Ok(d) if d == content(*n) => {}
                    Err(StorageError::Transient(_)) if blind => {}
                    Err(StorageError::NotFound) if lacks => {}
                    r => {
                        let r = r.map(|d| d == content(*n));
                        return Err(format!("第 {i} 件之后，{n} 应当在：{r:?}"));
                    }
                }
            }
            if !self.promised.contains(&IT)
                && let Ok(d) = e.get(oid(IT), false)
                && d != content(IT)
            {
                return Err("读到的不对".into());
            }
        }
        self.stop(e, clean);
        self.sim.heal();
        for (name, bytes) in absent {
            self.sim.write(&name, bytes);
        }
        self.holds()
    }

    /// 都回来了：答应过的都读得到，合并之后也是；再删掉，就一点也不剩。
    fn finish(&mut self) -> Result<(), String> {
        let check = |e: &Engine, when: &str| {
            for n in &self.promised {
                if e.get(oid(*n), false) != Ok(content(*n)) && !(*n == IT && self.waived) {
                    return Err(format!("{when}，{n} 没有了"));
                }
            }
            Ok(())
        };
        let merge = |e: &Engine| {
            for _ in 0..30 {
                if (e.merge_step(1 << 20, MergeUrgency::All)).is_ok_and(|s| s.done) {
                    return Ok(());
                }
            }
            Err("合并停不下来".to_string())
        };
        let e = self.open(false)?;
        check(&e, "都回来了")?;
        merge(&e)?;
        check(&e, "合并之后")?;
        let _ = e.delete(oid(IT));
        e.flush().map_err(|e| e.to_string())?;
        merge(&e)?;
        let left = (on_disk(&self.sim).iter())
            .filter(|o| !o.delete && o.n == IT)
            .count();
        if left > 0 || e.residue(u64::MAX, || true) == Residue::Possible {
            return Err(format!("删掉、合并之后还有 {left} 条"));
        }
        Ok(())
    }
}

/// 一开始 `files` 个段文件，接入 `rounds` 次。返回试过没有：段文件没有那么多时，几个数是同一种，只试一次。
fn case(n: u64, files: u64, rounds: u32) -> Result<bool, String> {
    let mut code = Code(n);
    let mut c = Case {
        sim: Sim::new(1),
        promised: BTreeSet::new(),
        waived: false,
        log: String::new(),
    };
    for i in 0..files {
        let step = FIRSTS[code.below(FIRSTS.len())];
        c.log += &format!("{step:?} ");
        c.first(step, i)
            .and_then(|()| c.holds())
            .map_err(|e| format!("{}：{e}", c.log))?;
    }
    for left in (0..rounds).rev() {
        let names = c.sim.segments().len() as u32;
        if left == 0 && code.0 >= 3_u64.pow(names) * 32 {
            return Ok(false);
        }
        c.round(&mut code).map_err(|e| format!("{}\n{e}", c.log))?;
    }
    c.finish().map_err(|e| format!("{}\n{e}", c.log))?;
    Ok(true)
}

/// 返回试过几种。
fn cases(codes: std::ops::Range<u64>, step: u64, files: u64, rounds: u32) -> u64 {
    let tried = AtomicU64::new(0);
    in_parallel(codes, |n| {
        let new = case(n * step, files, rounds)?;
        tried.fetch_add(new.into(), Ordering::Relaxed);
        Ok(())
    });
    tried.into_inner()
}

/// 一开始三个段文件，接入一次：全部的情形。接入两次的隔一些取一种。
#[test]
fn whatever_is_unreadable_or_missing_at_one_open_nothing_promised_is_lost() {
    assert_eq!(cases(0..27 * 27 * 32, 1, 3, 1), 27 * 27 * 32);
    let two = cases(0..10_000, 661, 2, 2);
    assert!(two > 1000, "{two}");
}

/// 一开始两个段文件，接入两次，每次随便哪几个读不出来、不见了，做随便什么，全部的情形（第二次最多四个段
/// 文件）；三个段文件的隔一些取一种。
/// `cargo test --release -p filestore-core --lib -- --ignored every_outage`
#[test]
#[ignore]
fn every_outage_at_two_opens() {
    let all = cases(0..9 * 9 * 32 * 81 * 32, 1, 2, 2);
    let some = cases(0..2_000_000, 89, 3, 2);
    println!("两个段文件的 {all} 种，三个的 {some} 种");
}
