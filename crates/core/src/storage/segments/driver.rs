//! 接到驱动接口上：配置、身份标记和锁、快照区，和把删除记录落盘的线程。

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::super::root::{Layout, LinkMode, Root, SEGMENT_TEMP, probe_writable};
use super::super::{
    Capabilities, Config, Driver, DriverInfo, Limits, LocationId, MergeStep, MergeUrgency,
    ObjectId, ObjectStore, Residue, SegmentInfo, Stat, StorageError, sys,
};
use super::files::{Disk, Files, SEGMENT};
use super::format::SegmentId;
use super::{Engine, MAX_OBJECT, Tuning};

const MIB: u64 = 1 << 20;

fn default_limits() -> Limits {
    Limits {
        min: 0,
        max: 1024 * MIB,
        preferred: 8 * MIB,
    }
}

/// 段文件驱动。配置项：
/// - `path`（必填）：根目录，必须已经存在；
/// - `max_object_size`（可选）：object 大小的硬上限，字节；
/// - `allow_fuse`（可选）：`yes` 时目录经 FUSE 挂载也可以用。
#[derive(Default)]
pub struct SegmentDriver;

/// 测试用：同一个驱动，段文件多大之类的由测试定。
#[cfg(test)]
pub struct TunedDriver(pub Tuning);

#[cfg(test)]
impl Driver for TunedDriver {
    fn info(&self) -> DriverInfo {
        SegmentDriver.info()
    }
    fn settings(&self) -> &'static [(&'static str, &'static str)] {
        SegmentDriver.settings()
    }
    fn check(&self, config: &Config) -> Result<(), String> {
        SegmentDriver.check(config)
    }
    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError> {
        let p = parse(config).map_err(StorageError::NeedsAttention)?;
        let store = SegmentStore::open(p.path, p.limits, self.0.clone())?;
        Ok(Box::new(store))
    }
}

struct Parsed {
    path: PathBuf,
    limits: Limits,
    allow_fuse: bool,
}

fn parse(config: &Config) -> Result<Parsed, String> {
    let path = config
        .get("path")
        .filter(|p| !p.is_empty())
        .ok_or("缺少配置项 path")?;
    let mut limits = default_limits();
    if let Some(v) = config.get("max_object_size") {
        limits.max = v
            .parse()
            .map_err(|_| format!("max_object_size 不是整数：{v}"))?;
        if limits.max > MAX_OBJECT {
            return Err(format!("max_object_size 不能超过 {MAX_OBJECT}"));
        }
        limits.preferred = limits.preferred.min(limits.max);
    }
    let allow_fuse = match config.get("allow_fuse") {
        None | Some("no") => false,
        Some("yes") => true,
        Some(other) => return Err(format!("allow_fuse 只能是 yes 或 no：{other}")),
    };
    Ok(Parsed {
        path: path.into(),
        limits,
        allow_fuse,
    })
}

/// 经 FUSE 挂载的目录不能用的原因。
fn refuse_fuse(fuse: bool, allow: bool) -> Result<(), String> {
    if !fuse || allow {
        return Ok(());
    }
    Err(
        "目录是经 FUSE 挂载的，可能是网盘：那里每次接着写都可能把整个段文件（约 1 GiB）重新上传，\
         不能用这个驱动；请用 local-dir。确定它是这台机器上的盘（例如 ntfs-3g 挂载的 NTFS），\
         加上配置项 allow_fuse=yes"
            .into(),
    )
}

impl Driver for SegmentDriver {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: Layout::Segments.driver().into(),
            description:
                "把 object 都接着写进本地目录下的少数几个大文件（段文件）：适合机械硬盘上的\
                 大量小文件和 exFAT 盘。坏一个文件丢得更多；删掉的内容要等后台合并之后才腾出空间。\
                 试验性：还没有在真的机械硬盘、exFAT 盘上长期用过，重要的数据另放一份在别的存储位置上"
                    .into(),
            default_limits: default_limits(),
            capabilities: Capabilities::default(),
        }
    }

    fn settings(&self) -> &'static [(&'static str, &'static str)] {
        &[
            ("path", "目录，要已经存在（必填）"),
            (
                "max_object_size",
                "object 大小的上限，字节（可选，默认 1 GiB）",
            ),
            (
                "allow_fuse",
                "写 yes：目录经 FUSE 挂载也用。只在确定它是这台机器上的盘时用，不能是网盘（可选，默认 no）",
            ),
        ]
    }

    fn check(&self, config: &Config) -> Result<(), String> {
        let p = parse(config)?;
        let meta =
            fs::metadata(&p.path).map_err(|e| format!("无法访问 {}：{e}", p.path.display()))?;
        if !meta.is_dir() {
            return Err(format!("{} 不是目录", p.path.display()));
        }
        refuse_fuse(sys::on_fuse(&p.path), p.allow_fuse)?;
        fs::read_dir(&p.path).map_err(|e| format!("目录不可读：{e}"))?;
        if p.path.join(".location").exists() {
            return Ok(());
        }
        probe_writable(&p.path, LinkMode::Rename)
            .map_err(|e| format!("目录不可写，或文件系统缺少需要的操作：{e}"))
    }

    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError> {
        let p = parse(config).map_err(StorageError::NeedsAttention)?;
        // 查不到时按大盘。
        let tuning =
            sys::space(&p.path).map_or_else(|_| Tuning::default(), |s| Tuning::for_disk(s.0));
        let store = SegmentStore::open(p.path, p.limits, tuning)?;
        Ok(Box::new(store))
    }
}

pub struct SegmentStore {
    shared: Arc<Shared>,
    limits: Limits,
    /// 接入、新建、关掉一次一个。
    opening: Mutex<()>,
}

struct Shared {
    root: Arc<Root>,
    tuning: Tuning,
    /// 接入之后才有。
    engine: Mutex<Option<Arc<Engine>>>,
    /// 关了：新来的调用都拒绝。锁要等写着的停下才放开。
    closing: AtomicBool,
    signal: Mutex<Signal>,
    changed: Condvar,
}

#[derive(Default)]
struct Signal {
    /// 有整个用不着的段文件，马上收拾。
    soon: bool,
    stop: bool,
    /// 线程还在。
    running: bool,
}

/// 关掉时最多等多久。盘卡住时等不到：不再等，也不再写，只剩卡住的那一步，锁由那个线程停下时放开。
const CLOSE_WAIT: Duration = Duration::from_secs(10);

impl SegmentStore {
    pub(super) fn open(
        path: PathBuf,
        limits: Limits,
        tuning: Tuning,
    ) -> Result<Self, StorageError> {
        Ok(Self::new(
            Root::open(path, LinkMode::Rename, Layout::Segments)?,
            limits,
            tuning,
        ))
    }

    /// 只读地打开：什么也不建、不删、不上锁。第一次读 object 时才建索引。
    pub fn read_only(path: &Path) -> Result<Self, StorageError> {
        let root = Root::read_only(path.to_path_buf(), Layout::Segments)?;
        Ok(Self::new(root, default_limits(), Tuning::default()))
    }

    /// 目录是不是正被另一个实例独占着。
    pub fn in_use(&self) -> bool {
        self.shared.root.in_use()
    }

    fn new(root: Root, limits: Limits, tuning: Tuning) -> Self {
        Self {
            shared: Arc::new(Shared {
                root: Arc::new(root),
                tuning,
                engine: Mutex::new(None),
                closing: AtomicBool::new(false),
                signal: Mutex::default(),
                changed: Condvar::new(),
            }),
            limits,
            opening: Mutex::new(()),
        }
    }

    fn files(&self) -> Arc<dyn Files> {
        Arc::new(Disk(self.shared.root.clone()))
    }

    /// 刚拿到独占锁：建索引，开始收拾。不成时放开锁。
    fn start(&self, id: LocationId) -> Result<(), StorageError> {
        let begun = (|| {
            let engine = Engine::open(self.files(), id, self.shared.tuning.clone(), true)?;
            *self.shared.engine.lock().unwrap() = Some(Arc::new(engine));
            *self.shared.signal.lock().unwrap() = Signal {
                soon: true,
                stop: false,
                running: true,
            };
            let shared = self.shared.clone();
            let thread = std::thread::Builder::new().name("segments".into());
            let started = thread.spawn(move || shared.tend());
            started
                .map(drop)
                .map_err(|e| StorageError::ProcessLimit(e.to_string()))
        })();
        if begun.is_err() {
            *self.shared.signal.lock().unwrap() = Signal::default();
            *self.shared.engine.lock().unwrap() = None;
            self.shared.root.release();
        }
        begun
    }

    fn engine(&self) -> Result<Arc<Engine>, StorageError> {
        self.shared.engine(&self.files())
    }

    fn reading(&self) -> Result<Arc<Engine>, StorageError> {
        self.shared.open()?;
        self.shared.root.guard()?;
        self.engine()
    }

    fn writing(&self) -> Result<Arc<Engine>, StorageError> {
        self.shared.open()?;
        self.shared.root.guard_write()?;
        self.engine()
    }
}

impl Shared {
    fn open(&self) -> Result<(), StorageError> {
        match self.closing.load(Ordering::Relaxed) {
            true => Err(StorageError::Unavailable),
            false => Ok(()),
        }
    }

    fn engine(&self, files: &Arc<dyn Files>) -> Result<Arc<Engine>, StorageError> {
        let mut engine = self.engine.lock().unwrap();
        if let Some(e) = &*engine {
            return Ok(e.clone());
        }
        if !self.root.is_read_only() {
            return Err(StorageError::Unavailable);
        }
        let id = (self.root.check_identity(false)?).ok_or(StorageError::IdentityMismatch)?;
        let new = Arc::new(Engine::open(files.clone(), id, self.tuning.clone(), false)?);
        *engine = Some(new.clone());
        Ok(new)
    }

    /// 后台线程：隔一会儿把删除记录落盘，删掉整个用不着的段文件；停下时收尾，放开锁。
    fn tend(&self) {
        let engine = self.engine.lock().unwrap().clone();
        let mut s = self.signal.lock().unwrap();
        while !s.stop {
            if !std::mem::take(&mut s.soon) {
                let idle = |s: &mut Signal| !s.stop && !s.soon;
                let delay = self.tuning.delete_delay;
                s = self.changed.wait_timeout_while(s, delay, idle).unwrap().0;
                s.soon = !s.stop;
                continue;
            }
            drop(s);
            // 目录里现在是别的盘时什么也不写。出错的下次再试。
            if let Some(e) = engine.as_ref().filter(|e| e.has_chores())
                && self.root.guard_write().is_ok()
            {
                let _ = e.flush();
                e.make_spare();
            }
            s = self.signal.lock().unwrap();
        }
        drop(s);
        if let Some(e) = &engine {
            e.close(self.root.guard_write().is_ok());
        }
        let _ = self.root.close();
        self.signal.lock().unwrap().running = false;
        self.changed.notify_all();
    }
}

impl ObjectStore for SegmentStore {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        self.writing()?.put(id, data)
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.reading()?.get(id, false)
    }

    fn get_from_device(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.reading()?.get(id, true)
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        if self.writing()?.delete(id)? {
            self.shared.signal.lock().unwrap().soon = true;
            self.shared.changed.notify_all();
        }
        Ok(())
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        self.shared.open()?;
        let engine = self.shared.engine.lock().unwrap().clone();
        // 先看驱动的再看盘上的：期间刚合并完时，说的可用空间下次查询之前偏多。反过来会偏少，像是忽然没有
        // 空间了；真的放不放得下，写的时候还要看。
        let (reclaimable, merge) = match engine {
            Some(e) => (Some(e.reclaimable()), Some(e.merge_space())),
            None => (None, None),
        };
        Ok(Stat {
            reclaimable,
            merge,
            ..self.shared.root.stat()?
        })
    }

    fn merge_step(&self, most: u64, how: MergeUrgency) -> Result<MergeStep, StorageError> {
        self.writing()?.merge_step(most, how)
    }

    fn merges(&self) -> bool {
        true
    }

    fn segments(&self) -> Result<Vec<SegmentInfo>, StorageError> {
        self.shared.open()?;
        Ok(self.engine()?.segments())
    }

    fn merge_point(&self) -> Result<u64, StorageError> {
        Ok(self.engine()?.merge_point())
    }

    fn residue(&self, before: u64) -> Residue {
        let clean = || self.shared.root.clean_temp(SEGMENT_TEMP);
        match self.writing() {
            Ok(e) => e.residue(before, clean),
            Err(_) => Residue::Possible,
        }
    }

    fn abandon_merge(&self) {
        // 目录里现在是别的盘时什么也不动，重新接入时再清理。
        if let Ok(e) = self.writing() {
            e.stop_merging();
        }
    }

    fn settle_deletes(&self) -> Result<(), StorageError> {
        self.writing()?.flush().map(drop)
    }

    fn limits(&self) -> Limits {
        self.limits
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn drop_cache(&self, id: ObjectId) -> bool {
        self.reading().is_ok_and(|e| e.drop_cache(id))
    }

    fn position(&self, id: ObjectId) -> Option<u64> {
        self.reading().ok()?.position(id)
    }

    fn network(&self) -> bool {
        self.shared.root.network()
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.shared.open()?;
        self.shared.root.check_identity(false)
    }

    fn identity_from_device(&self) -> Result<Option<LocationId>, StorageError> {
        self.shared.open()?;
        self.shared.root.check_identity(true)
    }

    fn claim(&self, expected: LocationId) -> Result<(), StorageError> {
        let _one = self.opening.lock().unwrap();
        self.shared.open()?;
        match self.shared.root.claim(expected)? {
            true => self.start(expected),
            false => Ok(()),
        }
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        let _one = self.opening.lock().unwrap();
        self.shared.open()?;
        // 标记没有了的旧存储位置：新的不能和旧的段文件混在一起。
        let names = self.files().list().unwrap_or_default();
        if self.shared.root.check_identity(false)?.is_none()
            && names.iter().any(|n| SegmentId::parse(n).is_some())
        {
            return Err(StorageError::NeedsAttention(format!(
                "目录 {} 里已经有段文件，是以前的存储位置留下的；换一个目录，或者先把它们移走",
                self.shared.root.path().join(SEGMENT).display()
            )));
        }
        self.shared.root.init(id)?;
        self.start(id)
    }

    /// 等着写的写完、删除记录和目录落盘，再放开锁。等了 [`CLOSE_WAIT`] 还没有好，就停在那里，等着写的都报
    /// “不可用”。
    fn close(&self) -> Result<(), StorageError> {
        let _one = self.opening.lock().unwrap();
        self.shared.closing.store(true, Ordering::Relaxed);
        let mut s = self.shared.signal.lock().unwrap();
        if !s.running {
            drop(s);
            return self.shared.root.close();
        }
        if std::mem::replace(&mut s.stop, true) {
            // 上次等过了，不再等一遍（放开实例时还会来一次）。
            return Ok(());
        }
        self.shared.changed.notify_all();
        let wait = self
            .shared
            .changed
            .wait_timeout_while(s, CLOSE_WAIT, |s| s.running);
        let running = wait.unwrap().0.running;
        let engine = self.shared.engine.lock().unwrap().clone();
        if let Some(e) = engine.filter(|_| running) {
            e.cut_off();
        }
        Ok(())
    }

    fn put_snapshot(&self, name: &str, src: &mut dyn Read, _len: u64) -> Result<(), StorageError> {
        self.shared.open()?;
        self.shared.root.put_snapshot(name, src)
    }

    fn get_snapshot(&self, name: &str, dst: &mut dyn Write) -> Result<u64, StorageError> {
        self.shared.open()?;
        self.shared.root.get_snapshot(name, dst)
    }

    fn list_snapshots(&self) -> Result<Vec<String>, StorageError> {
        self.shared.open()?;
        self.shared.root.list_snapshots()
    }

    fn delete_snapshot(&self, name: &str) -> Result<(), StorageError> {
        self.shared.open()?;
        self.shared.root.delete_snapshot(name)
    }
}

impl Drop for SegmentStore {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::super::crash_tests::{LOCATION, content, oid, small};
    use super::super::simulated::Sim;
    use super::*;
    use std::time::Instant;

    /// 盘卡住时，关掉只等那么久；之后等着写的马上有结果，锁留到卡住的那一步结束，那一步之后什么也不再写。
    #[test]
    fn closing_while_a_write_hangs_ends_what_waits_and_keeps_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let limits = default_limits();
        let store = SegmentStore::open(dir.path().into(), limits, small()).unwrap();
        store.shared.root.init(LOCATION).unwrap();
        let sim = Sim::new(1);
        let engine = Engine::open(sim.files(), LOCATION, small(), true).unwrap();
        let engine = Arc::new(engine);
        engine.put(oid(1), &content(1)).unwrap();
        *store.shared.engine.lock().unwrap() = Some(engine.clone());
        store.shared.signal.lock().unwrap().running = true;
        let shared = store.shared.clone();
        let tending = std::thread::spawn(move || shared.tend());

        sim.hang(true);
        let put = |n| {
            let e = engine.clone();
            std::thread::spawn(move || e.put(oid(n), &content(n)))
        };
        let writing = put(3);
        while !sim.is_hanging() {
            std::thread::yield_now();
        }
        let waiting = put(4);
        while !engine.has_waiting() {
            std::thread::yield_now();
        }
        let begun = Instant::now();
        store.close().unwrap();
        assert_eq!(waiting.join().unwrap(), Err(StorageError::Unavailable));
        assert!(begun.elapsed() < CLOSE_WAIT + Duration::from_secs(5));
        assert!(!writing.is_finished() && store.in_use());
        let begun = Instant::now();
        store.close().unwrap();
        assert!(begun.elapsed() < Duration::from_secs(5), "又等了一遍");
        let steps = sim.steps();
        sim.hang(false);
        // 卡住的那一步是这一批的最后一步，做成了。
        assert_eq!(writing.join().unwrap(), Ok(()));
        tending.join().unwrap();
        assert_eq!(sim.steps(), steps);
        assert!(!store.in_use());
    }

    #[test]
    fn a_fuse_mount_is_refused_unless_forced() {
        let why = refuse_fuse(true, false).unwrap_err();
        assert!(
            why.contains("allow_fuse=yes") && why.contains("local-dir"),
            "{why}"
        );
        assert!(refuse_fuse(true, true).is_ok() && refuse_fuse(false, false).is_ok());
        let config = |v| Config::new().with("path", "/x").with("allow_fuse", v);
        assert!(parse(&config("yes")).unwrap().allow_fuse);
        assert!(parse(&config("1")).is_err());
    }
}
