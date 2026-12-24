//! 合并一轮一轮地做下去：没有事做时一个字节也不写，几个存储位置之间谁先做。
//!
//! 用的是真的段文件驱动，外面包一层：每一步做多少、可用空间多少、写到一半没有空间了，由测试定；抄了多少都数着。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::encryption::{World, files};
use super::merging::{SEGMENTS, small};
use crate::data::{BlobId, MergeAsk, MergeReport};
use crate::locations;
use crate::reserve::Reserve;
use crate::storage::{
    Capabilities, Config, Driver, DriverInfo, Limits, LocationId, MergeBlocked, MergeStep,
    MergeUrgency, ObjectId, ObjectStore, Residue, Stat, StorageError, TunedDriver, builtin_drivers,
};

/// 抄到这么多就出这样的错。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fails {
    NoSpace,
    Error,
}

/// 一个存储位置由测试定的。
#[derive(Default)]
struct Ctl {
    /// 一共这么大；没有时照实说。
    capacity: Mutex<Option<u64>>,
    /// 每一步最多抄多少，0 是不管。
    step: AtomicU64,
    fails: Mutex<Option<(u64, Fails)>>,
    /// 这一次合并抄了多少，一共抄了多少。
    now: AtomicU64,
    copied: AtomicU64,
}

#[derive(Default)]
struct Shim {
    ctl: Mutex<BTreeMap<String, Arc<Ctl>>>,
}

impl Shim {
    fn of(&self, name: &str) -> Arc<Ctl> {
        let mut all = self.ctl.lock().unwrap();
        all.entry(name.into()).or_default().clone()
    }
}

struct ShimDriver(TunedDriver, Arc<Shim>);

impl Driver for ShimDriver {
    fn info(&self) -> DriverInfo {
        self.0.info()
    }
    fn settings(&self) -> &'static [(&'static str, &'static str)] {
        self.0.settings()
    }
    fn check(&self, config: &Config) -> Result<(), String> {
        self.0.check(config)
    }
    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError> {
        let path = std::path::PathBuf::from(config.get("path").unwrap());
        let name = path.file_name().unwrap().to_str().unwrap();
        Ok(Box::new(Shimmed {
            ctl: self.1.of(name),
            inner: self.0.open(config)?,
            path,
        }))
    }
}

struct Shimmed {
    inner: Box<dyn ObjectStore>,
    ctl: Arc<Ctl>,
    path: std::path::PathBuf,
}

impl Shimmed {
    fn used(&self) -> u64 {
        let all = ["segment", "incoming"].map(|d| files(&self.path.join(d)));
        let len = |f: &std::path::PathBuf| f.metadata().map_or(0, |m| m.len());
        all.iter().flatten().map(len).sum()
    }
}

impl ObjectStore for Shimmed {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.inner.get(id)
    }
    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.inner.delete(id)
    }
    fn stat(&self) -> Result<Stat, StorageError> {
        let mut st = self.inner.stat()?;
        if let Some(all) = *self.ctl.capacity.lock().unwrap() {
            st.total = Some(all);
            st.free = Some(all.saturating_sub(self.used()));
        }
        Ok(st)
    }
    fn merge_step(&self, max: u64, how: MergeUrgency) -> Result<MergeStep, StorageError> {
        let most = match self.ctl.step.load(Ordering::Relaxed) {
            0 => max,
            n => n.min(max),
        };
        let mut s = self.inner.merge_step(most, how)?;
        self.ctl.copied.fetch_add(s.copied, Ordering::Relaxed);
        let now = self.ctl.now.fetch_add(s.copied, Ordering::Relaxed) + s.copied;
        if let Some((most, how)) = *self.ctl.fails.lock().unwrap()
            && s.freed == 0
            && now > most
        {
            self.abandon_merge();
            match how {
                Fails::NoSpace => {
                    (s.done, s.blocked) = (false, Some(MergeBlocked::NoSpace { need: None }));
                }
                Fails::Error => return Err(StorageError::Transient("写到一半出错".into())),
            }
        }
        if s.freed > 0 || s.done {
            self.ctl.now.store(0, Ordering::Relaxed);
        }
        Ok(s)
    }
    fn merges(&self) -> bool {
        true
    }
    fn merge_point(&self) -> Result<u64, StorageError> {
        self.inner.merge_point()
    }
    fn residue(&self, before: u64) -> Residue {
        self.inner.residue(before)
    }
    fn abandon_merge(&self) {
        self.ctl.now.store(0, Ordering::Relaxed);
        self.inner.abandon_merge();
    }
    fn settle_deletes(&self) -> Result<(), StorageError> {
        self.inner.settle_deletes()
    }
    fn limits(&self) -> Limits {
        self.inner.limits()
    }
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.inner.identity()
    }
    fn claim(&self, expected: LocationId) -> Result<(), StorageError> {
        self.inner.claim(expected)
    }
    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.inner.init(id)
    }
    fn uninit(&self, id: LocationId) -> Result<(), StorageError> {
        self.inner.uninit(id)
    }
    fn close(&self) -> Result<(), StorageError> {
        self.inner.close()
    }
}

struct Rig {
    w: World,
    shim: Arc<Shim>,
}

type File = (BlobId, Vec<u8>);

fn rig(names: &[&str]) -> Rig {
    let shim = Arc::new(Shim::default());
    let mut w = World::new(names.len());
    let mut drivers = builtin_drivers();
    drivers.retain(|d| d.info().name != SEGMENTS);
    drivers.push(Arc::new(ShimDriver(TunedDriver(small()), shim.clone())));
    w.drivers = drivers;
    for name in names {
        w.add_with(name, SEGMENTS, false);
        w.reserve(name, 0);
    }
    Rig { w, shim }
}

impl World {
    fn reserve(&self, name: &str, bytes: u64) {
        let r = Some(Reserve {
            bytes: Some(bytes),
            percent: None,
        });
        locations::set_reserve(&self.r().meta, name, r).unwrap();
        self.r().live.invalidate();
    }
}

impl Rig {
    fn fill(&self, n: u8) -> Vec<File> {
        (0..n).map(|i| self.w.write(i, 4000)).collect()
    }

    /// 每 `every` 个删掉一个，回收掉；返回剩下的。
    fn thin(&self, all: Vec<File>, every: usize, keep: bool) -> Vec<File> {
        let (gone, kept): (Vec<_>, Vec<_>) = all
            .into_iter()
            .enumerate()
            .partition(|(i, _)| (i % every == 0) != keep);
        gone.iter().for_each(|(_, f)| self.w.remove(f.0));
        self.w.reclaim();
        kept.into_iter().map(|(_, f)| f).collect()
    }

    fn copied(&self, name: &str) -> u64 {
        self.shim.of(name).copied.load(Ordering::Relaxed)
    }

    /// 后台的一轮：过了 `later`，看一次空间，该合并就合并。
    fn round(&self, later: Duration) -> Option<MergeReport> {
        let l = &self.w.r().layer;
        l.advance_merges(later);
        self.w.look();
        self.w.r().live.invalidate();
        l.wants_merge()
            .then(|| l.merge_with(MergeAsk::Due, &mut |_, _| true).unwrap())
    }
}

/// 歇够了也不再做：状况没有变，再抄一遍还是一样。
#[test]
fn a_merge_that_gained_nothing_is_not_repeated_while_nothing_changes() {
    for fails in [Fails::NoSpace, Fails::Error] {
        let r = rig(&["s"]);
        let left = r.thin(r.fill(40), 3, true);
        let ctl = r.shim.of("s");
        ctl.step.store(1000, Ordering::Relaxed);
        *ctl.fails.lock().unwrap() = Some((3000, fails));
        for _ in 0..200 {
            r.round(Duration::from_secs(7200));
        }
        let once = r.copied("s");
        assert!((3000..8000).contains(&once), "{fails:?} {once}");
        // 有变化了再试一次，仍然只一次。
        r.w.remove(left[0].0);
        r.w.reclaim();
        for _ in 0..200 {
            r.round(Duration::from_secs(7200));
        }
        let twice = r.copied("s");
        assert!((once + 1..2 * 8000).contains(&twice), "{fails:?} {twice}");
        // 修好了，用户要求时照做。
        *ctl.fails.lock().unwrap() = None;
        let ask = MergeAsk::Now(None);
        let done = r.w.r().layer.merge_with(ask, &mut |_, _| true).unwrap();
        assert!(done.freed() > 0, "{done:?}");
        r.w.assert_reads(&left[1..]);
    }
}

/// 盘上别的程序一会儿占满一会儿让出来：每次都像是有变化，也不能一直抄。
#[test]
fn a_disk_whose_free_space_swings_does_not_make_it_copy_all_day() {
    let r = rig(&["s"]);
    let left = r.thin(r.fill(40), 3, true);
    let ctl = r.shim.of("s");
    ctl.step.store(1000, Ordering::Relaxed);
    *ctl.fails.lock().unwrap() = Some((3000, Fails::NoSpace));
    // 一天，每 5 秒看一次。
    for n in 0..24 * 720_u64 {
        *ctl.capacity.lock().unwrap() = Some((1 << 30) + (n / 6 % 2) * (512 << 20));
        r.round(Duration::from_secs(5));
    }
    let copied = r.copied("s");
    assert!((3000..12 * 8000).contains(&copied), "{copied}");
    r.w.assert_reads(&left);
}

/// 读不出来、留着的一个，几个没写满的小的，每一步只做一点：合完就停，之后一个字节也不写。
#[test]
fn small_segments_beside_a_damaged_one_are_merged_once() {
    let r = rig(&["s"]);
    let mut all = r.fill(8);
    // 没有正常停下，一处认不出的：再接入时从头读，这个段文件之后不合并。
    r.w.replug_after("s", |dir| {
        let first = files(&dir.join("segment"));
        let first = first.iter().filter(|f| f.extension().is_some()).min();
        let first = first.unwrap();
        let mut bytes = std::fs::read(first).unwrap();
        let at = 64 + 5 * 4096;
        bytes[at..at + 64].fill(9);
        std::fs::write(first, bytes).unwrap();
    });
    for _ in 0..6 {
        all.push(r.w.write(100, 1500));
        r.w.replug("s");
    }
    r.w.remove(all.remove(0).0);
    r.w.remove(all.remove(1).0);
    r.w.reclaim();
    let ctl = r.shim.of("s");
    ctl.step.store(500, Ordering::Relaxed);
    let mut why = Vec::new();
    for _ in 0..5 {
        let got = r.round(Duration::from_secs(7200));
        why.extend(got.into_iter().flat_map(|m| m.at).filter_map(|a| a.why));
    }
    let done = r.copied("s");
    assert!(done > 0 && !why.is_empty(), "没有测到要测的 {done} {why:?}");
    for _ in 0..500 {
        r.round(Duration::from_secs(7200));
    }
    assert_eq!(r.copied("s"), done);
}
