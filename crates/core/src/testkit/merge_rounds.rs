//! 合并一轮一轮地做下去：没有事做时一个字节也不写，几个存储位置之间谁先做。
//!
//! 用的是真的段文件驱动，外面包一层：每一步做多少、可用空间多少、写到一半没有空间了，由测试定；抄了多少都数着。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::encryption::{World, files};
use super::merging::{SEGMENTS, small};
use crate::clock::Clock as _;
use crate::data::{BlobId, Keeper, MergeAsk, MergeCase, MergeReport};
use crate::encryption;
use crate::locations;
use crate::placement::Locations as _;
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
pub struct Shim {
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
    fn put_snapshot(
        &self,
        name: &str,
        src: &mut dyn std::io::Read,
        len: u64,
    ) -> Result<(), StorageError> {
        self.inner.put_snapshot(name, src, len)
    }
    fn get_snapshot(&self, name: &str, to: &mut dyn std::io::Write) -> Result<u64, StorageError> {
        self.inner.get_snapshot(name, to)
    }
    fn list_snapshots(&self) -> Result<Vec<String>, StorageError> {
        self.inner.list_snapshots()
    }
    fn delete_snapshot(&self, name: &str) -> Result<(), StorageError> {
        self.inner.delete_snapshot(name)
    }
    fn get_from_device(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.inner.get_from_device(id)
    }
    fn identity_from_device(&self) -> Result<Option<LocationId>, StorageError> {
        self.inner.identity_from_device()
    }
}

struct Rig {
    w: World,
    shim: Arc<Shim>,
}

type File = (BlobId, Vec<u8>);

/// 让 `w` 用外面包了一层的驱动。
pub fn shimmed(w: &mut World) -> Arc<Shim> {
    let shim = Arc::new(Shim::default());
    let mut drivers = builtin_drivers();
    drivers.retain(|d| d.info().name != SEGMENTS);
    drivers.push(Arc::new(ShimDriver(TunedDriver(small()), shim.clone())));
    w.drivers = drivers;
    shim
}

fn rig(names: &[&str]) -> Rig {
    let mut w = World::new(names.len());
    let shim = shimmed(&mut w);
    for name in names {
        w.add_with(name, SEGMENTS, false);
        w.reserve(name, 0);
    }
    Rig { w, shim }
}

impl Shim {
    /// 每一步最多抄这么多。
    pub fn step(&self, name: &str, most: u64) {
        self.of(name).step.store(most, Ordering::Relaxed);
    }

    /// 一共抄过多少。
    pub fn copied(&self, name: &str) -> u64 {
        self.of(name).copied.load(Ordering::Relaxed)
    }

    /// 一共这么大；`None` 照实说。
    pub fn capacity(&self, name: &str, all: Option<u64>) {
        *self.of(name).capacity.lock().unwrap() = all;
    }
}

impl World {
    pub fn reserve(&self, name: &str, bytes: u64) {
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

    fn id(&self, name: &str) -> LocationId {
        locations::by_name(&self.w.r().meta, name).unwrap().id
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
        // 真的盘上，别的测试也在写、在删。
        *ctl.capacity.lock().unwrap() = Some(1 << 30);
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

/// 做到一半，别处快没有空间了：那里先做，做完接着做这一半，不重抄。
#[test]
fn a_location_short_of_space_goes_before_the_rest_of_a_long_merge() {
    // 不打断要抄多少。
    let alone = {
        let r = rig(&["a", "b"]);
        r.thin(r.fill(60), 3, true);
        let ctl = r.shim.of("a");
        ctl.step.store(1000, Ordering::Relaxed);
        let ask = MergeAsk::Now(Some(r.id("a")));
        r.w.r().layer.merge_with(ask, &mut |_, _| true).unwrap();
        r.copied("a")
    };
    for at in [2, 5, 9] {
        let r = rig(&["a", "b"]);
        let left = r.thin(r.fill(60), 3, true);
        for name in ["a", "b"] {
            r.shim.of(name).step.store(1000, Ordering::Relaxed);
        }
        r.w.reserve("b", 1000);
        let l = &r.w.r().layer;
        r.w.look();
        let held = r.w.held("b").unwrap();
        let mut n = 0;
        let mut when_done = None;
        let ask = MergeAsk::Now(Some(r.id("a")));
        let report = l.merge_with(ask, &mut |_, _| {
            n += 1;
            if n == at {
                // b 忽然快没有空间了。
                *r.shim.of("b").capacity.lock().unwrap() = Some(r.w.bytes_on("b") + 100);
                r.w.look();
                r.w.r().live.invalidate();
            }
            if when_done.is_none() && r.w.bytes_on("b") + held / 2 < 60 * 4096 {
                when_done = Some(r.copied("a"));
            }
            true
        });
        let report = report.unwrap();
        assert!(when_done.unwrap() < alone, "{at}: b 等到 a 做完");
        assert_eq!(r.copied("a"), alone, "{at}: 重抄了");
        assert!(report.at.iter().all(|a| a.why.is_none()), "{report:?}");
        assert_eq!(r.w.held("a"), Some(0));
        r.w.assert_reads(&left);
    }
}

/// 让过别人的那一半，取消时也扔掉，也歇着。
#[test]
fn cancelling_drops_the_half_that_gave_way_too() {
    let r = rig(&["a", "b"]);
    let left = r.thin(r.fill(60), 3, true);
    for name in ["a", "b"] {
        r.shim.of(name).step.store(1000, Ordering::Relaxed);
    }
    r.w.reserve("b", 1000);
    let l = &r.w.r().layer;
    let mut n = 0;
    let ask = MergeAsk::Now(Some(r.id("a")));
    let mut halves = 0;
    let report = l.merge_with(ask, &mut |_, _| {
        n += 1;
        if n == 4 {
            *r.shim.of("b").capacity.lock().unwrap() = Some(r.w.bytes_on("b") + 100);
            r.w.look();
            r.w.r().live.invalidate();
        }
        let half = |name: &str| files(&r.w.location_dir(name).join("incoming")).len();
        if half("a") == 1 && half("b") == 1 {
            halves += 1;
            let case = l.merge_state(r.id("a")).unwrap().case;
            let to = Some("b".into());
            assert_eq!(case, MergeCase::GaveWay { to, both: false });
        }
        halves < 2
    });
    assert!(report.unwrap().cancelled && halves == 2);
    for name in ["a", "b"] {
        assert_eq!(files(&r.w.location_dir(name).join("incoming")).len(), 0);
    }
    l.set_merge_keeper(Some(Arc::new(|| Keeper::Ready)));
    assert!(!l.wants_merge());
    let case = l.merge_state(r.id("b")).unwrap().case;
    assert!(matches!(case, MergeCase::Cancelled(_)), "{case:?}");
    r.w.assert_reads(&left);
}

/// 一份长期的，`caches` 说哪些是缓存副本（哪里都还有一份长期的）。
fn mark_cached(r: &Rig, at: &str, caches: impl Fn(usize) -> bool) -> usize {
    let loc = r.id(at);
    let until = r.w.clock.now().0 as i64 + 1_000_000_000;
    let mut n = 0;
    r.w.r()
        .meta
        .with(|c| {
            let ids: Vec<[u8; 16]> = c
                .prepare("SELECT object_id FROM replica WHERE location_id=?1 ORDER BY rowid")?
                .query_map([loc.0.as_slice()], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for (i, id) in ids.iter().enumerate().filter(|(i, _)| caches(*i)) {
                let _ = i;
                n += c.execute(
                    "UPDATE replica SET expire_at=?3 WHERE location_id=?1 AND object_id=?2",
                    rusqlite::params![loc.0.as_slice(), id.as_slice(), until],
                )?;
            }
            Ok(())
        })
        .unwrap();
    n
}

/// 缓存副本零散地夹在长期的中间：淘汰够了就停，合并出来，不一轮一轮地全淘汰掉。
#[test]
fn scattered_cache_copies_are_evicted_only_as_far_as_needed() {
    let r = rig(&["s", "d"]);
    let all = r.fill(255);
    // 每 15 个里一个，每个段文件里都占不到一成。
    let cached = mark_cached(&r, "s", |i| i % 15 == 7);
    assert_eq!(cached, 17);
    let free = 40_000;
    *r.shim.of("s").capacity.lock().unwrap() = Some(r.w.bytes_on("s") + free);
    // 还差一点：八个左右。
    r.w.reserve("s", free + 20_000);
    r.w.look();
    r.w.r().live.invalidate();
    let short = (free + 20_000) * 5 / 4 - free;
    let l = &r.w.r().layer;
    let mut evicted = 0;
    for _ in 0..10 {
        r.w.look();
        evicted += l.evict_with(&mut |_, _| true).unwrap().for_space;
        r.w.reclaim();
        r.round(Duration::from_secs(60));
    }
    let needed = short.div_ceil(4000) as usize;
    assert!(
        (needed..=needed + 2).contains(&evicted),
        "要 {needed} 份，淘汰了 {evicted} 份"
    );
    let s = r.w.r().live.locations().into_iter().find(|l| l.name == "s");
    assert!(!s.unwrap().reserve_hit(), "没有合并出来");
    r.w.assert_reads(&all);
}

/// 合并暂停着、被取消了：不能指望它，照样淘汰；也不会因为合并不出来就一直淘汰。
#[test]
fn eviction_does_not_wait_for_a_merge_that_cannot_run() {
    for paused in [false, true] {
        let r = rig(&["s", "d"]);
        let all = r.fill(60);
        // 前一半里三个删掉两个，后一半都是缓存副本。
        let (thin, rest) = all.split_at(30);
        let mut left: Vec<_> = r.thin(thin.to_vec(), 3, true);
        left.extend(rest.iter().cloned());
        let cached = mark_cached(&r, "s", |i| i >= 10);
        assert_eq!(cached, 30);
        let free = 10_000;
        *r.shim.of("s").capacity.lock().unwrap() = Some(r.w.bytes_on("s") + free);
        r.w.reserve("s", 40_000);
        let l = &r.w.r().layer;
        let keeper = if paused {
            Keeper::Paused
        } else {
            Keeper::Ready
        };
        l.set_merge_keeper(Some(Arc::new(move || keeper)));
        r.w.look();
        r.w.r().live.invalidate();
        let evict = || l.evict_with(&mut |_, _| true).unwrap().for_space;
        if !paused {
            // 合并就够了。
            assert_eq!(evict(), 0);
            l.merge_with(MergeAsk::Due, &mut |_, _| false).unwrap();
        }
        let first = evict();
        assert!((10..=11).contains(&first), "{first}");
        let mut more = 0;
        for _ in 0..10 {
            r.w.reclaim();
            r.w.look();
            r.w.r().live.invalidate();
            more += evict();
        }
        // 删除记录自己也占一点。
        assert!(more <= 1, "{more}");
        r.w.assert_reads(&left);
    }
}

/// 说的是现在的哪种情形。
#[test]
fn what_is_told_about_merging_names_the_case() {
    let r = rig(&["s"]);
    let left = r.thin(r.fill(48), 12, false);
    let id = r.id("s");
    let l = &r.w.r().layer;
    let case = || {
        r.w.look();
        r.w.r().live.invalidate();
        let s = l.merge_state(id).unwrap();
        assert_eq!(s.text().is_none(), s.case == MergeCase::Nothing);
        s.case
    };
    assert_eq!(case(), MergeCase::NoDaemon);
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ask = paused.clone();
    l.set_merge_keeper(Some(Arc::new(move || match ask.load(Ordering::Relaxed) {
        true => Keeper::Paused,
        false => Keeper::Ready,
    })));
    assert_eq!(case(), MergeCase::UntilHalf);
    // 快没有空间了：每个段文件里都不到一成。
    let ctl = r.shim.of("s");
    let full = || *ctl.capacity.lock().unwrap() = Some(r.w.bytes_on("s") + 50);
    r.w.reserve("s", 100);
    full();
    assert_eq!(case(), MergeCase::Scattered);
    let text = l.merge_state(id).unwrap().text().unwrap();
    assert!(text.contains("不会自己合并"), "{text}");
    let why = l.short_so_merge(id, 4000).unwrap();
    assert!(why.contains(&text) && why.contains("maintain merge"));
    // 删得多一些：该合并了。
    let left = r.thin(left, 3, false);
    full();
    assert_eq!(case(), MergeCase::Soon);
    paused.store(true, Ordering::Relaxed);
    assert_eq!(case(), MergeCase::Paused);
    paused.store(false, Ordering::Relaxed);
    // 做不下去。
    ctl.step.store(1000, Ordering::Relaxed);
    *ctl.fails.lock().unwrap() = Some((1000, Fails::NoSpace));
    r.round(Duration::ZERO);
    assert!(matches!(case(), MergeCase::NoRoom(_)), "{:?}", case());
    l.forget_merge_rests();
    *ctl.fails.lock().unwrap() = Some((1000, Fails::Error));
    r.round(Duration::ZERO);
    let MergeCase::Failed(why, None) = case() else {
        panic!("{:?}", case());
    };
    assert!(why.contains("写到一半出错"));
    l.forget_merge_rests();
    *ctl.fails.lock().unwrap() = None;
    // 正在做，然后取消。
    let mut seen = Vec::new();
    l.merge_with(MergeAsk::Due, &mut |_, _| {
        seen.push(l.merge_state(id).unwrap().case);
        seen.len() < 3
    })
    .unwrap();
    assert_eq!(seen[1..], [MergeCase::Running, MergeCase::Running]);
    let MergeCase::Cancelled(d) = case() else {
        panic!("{:?}", case());
    };
    assert!(d > Duration::from_secs(3000), "{d:?}");
    l.advance_merges(Duration::from_secs(1800));
    let state = l.merge_state(id).unwrap();
    assert!(state.text().unwrap().contains("约 30 分钟"), "{state:?}");
    l.advance_merges(Duration::from_secs(1800));
    assert_eq!(case(), MergeCase::Soon);
    r.round(Duration::ZERO);
    r.w.assert_reads(&left);
}

/// 几个都快没有空间：轮流，各做到又写得进去为止。写入失败过的也一样，不因为失败过就一直占着。说的也对。
#[test]
fn full_locations_take_turns_until_each_is_writable_again() {
    for names in [&["a", "b"][..], &["a", "b", "c"]] {
        let r = rig(names);
        let left = r.thin(r.fill(120), 3, true);
        let l = &r.w.r().layer;
        l.set_merge_keeper(Some(Arc::new(|| Keeper::Ready)));
        for name in names {
            r.shim.step(name, 1000);
            r.w.reserve(name, 1000);
            r.shim.capacity(name, Some(r.w.bytes_on(name) + 100));
        }
        r.w.look();
        r.w.r().live.invalidate();
        for name in names {
            l.short_so_merge(r.id(name), 4000).unwrap();
        }
        // 这么多才写得进去：保留空间、它的四分之一、要写的和一点余量。
        let writable = 1000 + 250 + 4500 + 1000;
        let (mut turns, mut recovered) = (Vec::new(), Vec::new());
        l.merge_with(MergeAsk::Due, &mut |_, _| {
            r.w.look();
            r.w.r().live.invalidate();
            let view = r.w.r().live.locations();
            let at = |n: &str| view.iter().find(|l| l.name == n).unwrap();
            let free = |n: &str| at(n).free.unwrap();
            let case = |n: &str| l.merge_state(r.id(n)).unwrap().case;
            let doing: Vec<_> = (names.iter())
                .filter(|n| case(n) == MergeCase::Running)
                .collect();
            let [doing] = doing[..] else {
                panic!("正在做的是 {doing:?}");
            };
            if turns.last() != Some(doing) {
                turns.push(doing);
            }
            for n in names.iter().filter(|n| *n != doing) {
                let line = if recovered.contains(n) {
                    1251
                } else {
                    writable
                };
                let full = free(n) < line && at(n).merge_gain > 0;
                match case(n) {
                    MergeCase::GaveWay { to, both } => {
                        assert_eq!((to.as_deref(), both), (Some(*doing), full), "{n}");
                    }
                    MergeCase::Waiting { to, urgent } => {
                        assert_eq!((to.as_str(), urgent), (*doing, full), "{n}");
                    }
                    _ => assert_eq!(at(n).reclaimable, Some(0), "{n}"),
                }
            }
            for n in names {
                if free(n) >= writable && !recovered.contains(n) {
                    // 刚写得进去：这时别的没有一个已经做得多出很多。
                    recovered.push(*n);
                    let most = names.iter().map(|n| free(n)).max().unwrap();
                    assert!(most < 4 * writable, "{n} 等到别的都有 {most} 了");
                }
            }
            true
        })
        .unwrap();
        assert_eq!(recovered.len(), names.len(), "{recovered:?}");
        assert!(turns.len() > names.len(), "没有轮流：{turns:?}");
        r.w.assert_reads(&left);
        assert!(names.iter().all(|n| r.w.held(n) == Some(0)));
    }
}

/// 这个进程在 `dir` 里打开着的文件。
#[cfg(target_os = "linux")]
fn open_in(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let fds = std::fs::read_dir("/proc/self/fd").unwrap().flatten();
    let all = fds.filter_map(|e| std::fs::read_link(e.path()).ok());
    all.filter(|p| p.starts_with(dir)).collect()
}

/// 不再用 `name` 了：几秒之内它的文件都关掉了。
#[cfg(target_os = "linux")]
fn assert_released(r: &Rig, name: &str, what: &str) {
    let dir = r.w.location_dir(name).canonicalize().unwrap();
    assert!(!open_in(&dir).is_empty(), "{what}：没有测到要测的");
    locations::set_desired(&r.w.r().meta, name, crate::placement::DesiredState::Offline).unwrap();
    r.w.r().live.release_taken_offline(&r.w.r().layer);
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while !open_in(&dir).is_empty() {
        assert!(
            std::time::Instant::now() < until,
            "{what}：还开着 {:?}",
            open_in(&dir)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(files(&dir.join("incoming")).len(), 0, "{what}");
}

/// 任务停着（暂停、限速、让着别处）的时候下线：马上放开那块盘，不等任务接着做。
#[cfg(target_os = "linux")]
#[test]
fn a_location_taken_offline_is_released_while_a_task_waits() {
    use crate::benchmark;
    // 正在合并的，第几步都一样。
    for at in [2, 3, 6] {
        let r = rig(&["a"]);
        r.thin(r.fill(60), 3, true);
        r.shim.step("a", 1000);
        let mut n = 0;
        let ask = MergeAsk::Now(Some(r.id("a")));
        let l = &r.w.r().layer;
        let done = l.merge_with(ask, &mut |_, _| {
            n += 1;
            if n == at {
                assert_released(&r, "a", "合并");
            }
            true
        });
        let done = done.unwrap();
        assert!(done.at[0].why.is_some() && n == at, "{done:?}");
    }
    // 做到一半、让给了别处的。
    {
        let r = rig(&["a", "b"]);
        let left = r.thin(r.fill(60), 3, true);
        ["a", "b"].iter().for_each(|n| r.shim.step(n, 1000));
        r.w.reserve("b", 1000);
        let l = &r.w.r().layer;
        let (mut n, mut released) = (0, false);
        let ask = MergeAsk::Now(Some(r.id("a")));
        l.merge_with(ask, &mut |_, _| {
            n += 1;
            if n == 4 {
                r.shim.capacity("b", Some(r.w.bytes_on("b") + 100));
                r.w.look();
                r.w.r().live.invalidate();
            }
            let case = l.merge_state(r.id("a")).map(|s| s.case);
            if !released && matches!(case, Some(MergeCase::GaveWay { .. })) {
                released = true;
                assert_released(&r, "a", "让着别处");
            }
            true
        })
        .unwrap();
        assert!(released);
        r.w.assert_reads(&left);
    }
    // 回收。
    {
        let r = rig(&["a"]);
        let all = r.fill(20);
        all[..10].iter().for_each(|f| r.w.remove(f.0));
        r.w.clock.advance(Duration::from_secs(3600));
        let l = &r.w.r().layer;
        let waiting = l.pending_delete_count().unwrap();
        let mut n = 0;
        l.reclaim_with(&mut |_, _| {
            n += 1;
            if n == 5 {
                assert_released(&r, "a", "回收");
            }
            true
        })
        .unwrap();
        // 没有问到落盘了没有的，记录都留着。
        assert_eq!(l.pending_delete_count().unwrap(), waiting);
    }
    // 测速。
    {
        let r = rig(&["a", "b"]);
        r.fill(4);
        let opts = benchmark::Options::default();
        let (l, live) = (&r.w.r().layer, &r.w.r().live);
        let mut n = 0;
        let _ = benchmark::test_location(l, live, r.id("a"), &opts, &|| false, &mut |_, _| {
            n += 1;
            if n == 4 {
                // 只是数着它的调用的也不拿着。
                assert_released(&r, "b", "同一块盘上的别处");
                assert_released(&r, "a", "测速");
            }
            true
        });
        assert!(n >= 4);
    }
    // 检查、调和、重写：做到第几份都一样。
    for what in ["检查", "调和", "重写"] {
        let r = rig(&["a", "b"]);
        r.w.master();
        r.fill(20);
        let l = &r.w.r().layer;
        encryption::set_encrypted(l, "a", true).unwrap();
        let mut n = 0;
        let mut progress = |_: usize, _: usize| {
            n += 1;
            if n == 3 {
                assert_released(&r, "a", what);
            }
            true
        };
        match what {
            "检查" => drop(l.check_with(&mut progress).unwrap()),
            "调和" => drop(l.reconcile_with(&mut progress).unwrap()),
            _ => drop(l.rewrite_copies_with(&mut progress).unwrap()),
        }
        assert!(n >= 3, "{what}");
    }
}

/// 白抄了一遍，歇着：要的空间有了，或者自己快没有空间了，不等到时候；没有变化的仍然不做。
#[test]
fn the_rest_after_a_useless_merge_ends_when_what_it_waited_for_is_there() {
    // 别的程序占掉了空间。
    let r = rig(&["s"]);
    let left = r.thin(r.fill(40), 3, true);
    let ctl = r.shim.of("s");
    r.shim.step("s", 1000);
    r.shim.capacity("s", Some(r.w.bytes_on("s") + 100_000));
    *ctl.fails.lock().unwrap() = Some((3000, Fails::NoSpace));
    let soon = Duration::from_secs(1);
    r.round(soon);
    let once = r.copied("s");
    assert!(once > 3000);
    (0..20).for_each(|_| drop(r.round(soon)));
    assert_eq!(r.copied("s"), once);
    let said = |r: &Rig| {
        let l = &r.w.r().layer;
        l.set_merge_keeper(Some(Arc::new(|| Keeper::Ready)));
        l.merge_state(r.id("s")).unwrap().case
    };
    let MergeCase::NoRoom(need) = said(&r) else {
        panic!("{:?}", said(&r));
    };
    // 有了说的那么多，马上做。
    *ctl.fails.lock().unwrap() = None;
    let now = r.w.bytes_on("s") + 100_000;
    r.shim.capacity("s", Some(now + need - 5000));
    r.round(soon);
    assert_eq!(r.copied("s"), once);
    r.shim.capacity("s", Some(now + need + 5000));
    r.round(soon);
    assert_eq!(r.w.held("s"), Some(0));
    r.w.assert_reads(&left);

    // 出错白抄了，然后快没有空间了。
    for wants in [false, true] {
        let r = rig(&["s"]);
        let left = r.thin(r.fill(40), 3, true);
        let ctl = r.shim.of("s");
        r.shim.step("s", 1000);
        r.w.reserve("s", 1000);
        r.shim.capacity("s", Some(1 << 30));
        *ctl.fails.lock().unwrap() = Some((3000, Fails::Error));
        r.round(soon);
        let once = r.copied("s");
        assert!(once > 3000);
        r.shim.capacity("s", Some(r.w.bytes_on("s") + 100));
        if wants {
            *ctl.fails.lock().unwrap() = None;
            r.round(soon);
            assert_eq!(r.w.held("s"), Some(0));
        } else {
            // 还是不行：只多试一次。
            (0..200).for_each(|_| drop(r.round(Duration::from_secs(7200))));
            let twice = r.copied("s");
            assert!(twice > once && twice <= 2 * once + 1000, "{once} {twice}");
            // 一会儿缺一会儿不缺，一个月。
            for n in 0..30 * 24 * 12_u64 {
                let free = if n % 2 == 0 { 100 } else { 1 << 29 };
                r.shim.capacity("s", Some(r.w.bytes_on("s") + free));
                r.round(Duration::from_secs(300));
            }
            let all = r.copied("s");
            assert!(all <= 50 * (once + 1000), "{once} {all}");
        }
        r.w.assert_reads(&left);
    }
}

/// 去掉旧内容的那一遍取消了：没有还占着的，也说着、说多久再试，能要求现在就做。
#[test]
fn a_cancelled_pass_over_old_content_is_told_about_and_can_be_asked_for() {
    let r = rig(&["s"]);
    r.w.master();
    let l = &r.w.r().layer;
    l.set_merge_keeper(Some(Arc::new(|| Keeper::Ready)));
    let all = r.fill(12);
    all[1..].iter().for_each(|f| r.w.remove(f.0));
    encryption::set_encrypted(l, "s", true).unwrap();
    r.w.rewrite();
    r.w.reclaim();
    // 快没有空间时顺手都合并掉了，但不是从头到尾的一遍。
    let store = l.store_of(r.id("s")).unwrap();
    while !store.merge_step(1 << 20, MergeUrgency::All).unwrap().done {}
    drop(store);
    r.w.look();
    assert_eq!(r.w.held("s"), Some(0));
    let state = || l.merge_state(r.id("s")).unwrap();
    assert!(
        state().old && state().case == MergeCase::Soon,
        "{:?}",
        state()
    );
    assert!(l.wants_merge());
    l.merge_with(MergeAsk::Due, &mut |_, _| false).unwrap();
    let now = state();
    assert!(matches!(now.case, MergeCase::Cancelled(_)), "{now:?}");
    assert!(now.old && now.by_hand() && !now.under_way());
    let old = r.w.status("s").old_content.unwrap();
    let text = old.describe(false, Some(&now));
    assert!(text.contains("分钟后自己再做") && text.contains("maintain merge"));
    // 要求了就做完，之后什么也不说。
    let ask = MergeAsk::Now(Some(r.id("s")));
    l.merge_with(ask, &mut |_, _| true).unwrap();
    assert_eq!(r.w.status("s").old_content, None);
    assert_eq!(state().text(), None);
}
