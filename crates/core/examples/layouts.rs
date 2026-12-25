//! 比较本地盘上存 object 的两种办法：一个 object 一个文件（现在的本地目录驱动），和全部追加进一个大文件
//! （还没有做的驱动，这里只有量速度要用的那几步，不能拿来存数据）。用法：
//! `cargo run --release -p filestore-core --example layouts -- <目录> [选项]`，选项见 [`USAGE`]。
//! `cargo run --release -p filestore-core --example layouts -- index <个数>...` 不碰盘，只量大文件的索引
//! 重新建起来要多久、占多少内存。
//!
//! 只在给的目录里新建一个自己的子目录，结束、出错、按 Ctrl-C 时都删掉它；开始前说明要写多少。

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Instant;

use filestore_core::clock::SystemClock;
use filestore_core::data::{DataLayer, Options};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::naming::{Ctx, Fs, ROOT, TagPolicy};
use filestore_core::placement::DesiredState;
use filestore_core::storage::memory::MemoryDriver;
use filestore_core::storage::{
    Capabilities, Config, Driver, DriverInfo, Limits, LocationId, ObjectId, ObjectStore, Stat,
    StorageError, builtin_drivers,
};

const USAGE: &str = "\
用法：layouts <目录> [选项]
  --small N        每一步写多少个小 object（默认 1000）
  --small-size N   小 object 多少字节（默认 4096）
  --big N          写多少个 8 MiB 的 object（默认 24）
  --files N        经过整个系统写多少个小文件，每一步（默认 200）
  --rounds N       做几轮，取中间的一轮（默认 3）
  --meta 目录      元数据库放在哪里（默认和 object 在同一块盘上）
  --drop-caches    每次读之前清掉整个系统的缓存，包括目录和 inode（只在 Linux 上，要管理员权限；
                   不丢数据，别的程序会慢一会儿）
  --yes            不问，直接开始
或者：layouts index <个数>...";

const MIB: usize = 1 << 20;
const BIG: usize = 8 * MIB;
/// 每写一个大 object，夹着写几个小的：读的时候小 object 之间隔得开，像用久了的盘。
const BETWEEN: usize = 8;

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T, E = Error> = std::result::Result<T, E>;

static STOP: AtomicBool = AtomicBool::new(false);

/// 按过 Ctrl-C 就不再往下做。
fn go_on() -> Result<()> {
    if STOP.load(Ordering::Relaxed) {
        return Err("按 Ctrl-C 停下了".into());
    }
    Ok(())
}

// ---- 全部追加进一个大文件 ----

/// 每条记录的开头：id、长度、内容的校验和，和开头自己的校验和。
const HEADER: usize = 64;

struct Appended {
    dir: PathBuf,
    file: RwLock<Arc<File>>,
    state: Mutex<Log>,
    changed: Condvar,
    marker: Mutex<Option<LocationId>>,
}

#[derive(Default)]
struct Log {
    /// 每个 object 的记录从哪里开始、内容多长。
    index: HashMap<ObjectId, (u64, usize)>,
    end: u64,
    /// 等着和下一批一起写的。
    waiting: Vec<u8>,
    added: Vec<(ObjectId, u64, usize)>,
    /// 正在攒的是第几批，已经落盘到第几批（不含）。
    batch: u64,
    done: u64,
    writing: bool,
    failed: bool,
    /// 落盘了几次。
    syncs: usize,
}

fn header(id: ObjectId, data: Option<&[u8]>) -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    h[..16].copy_from_slice(&id.0);
    h[16..24].copy_from_slice(&data.map_or(u64::MAX, |d| d.len() as u64).to_le_bytes());
    if let Some(d) = data {
        h[24..40].copy_from_slice(&blake3::hash(d).as_bytes()[..16]);
    }
    let own = blake3::hash(&h[..40]);
    h[40..56].copy_from_slice(&own.as_bytes()[..16]);
    h
}

impl Appended {
    fn create(dir: &Path) -> Result<Self> {
        fs::create_dir(dir)?;
        let file = Self::new_file(&dir.join("0.seg"))?;
        sync_dir(dir)?;
        Ok(Self {
            dir: dir.into(),
            file: RwLock::new(Arc::new(file)),
            state: Mutex::default(),
            changed: Condvar::new(),
            marker: Mutex::default(),
        })
    }

    fn new_file(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .open(path)
    }

    /// 等到第 `mine` 批落盘。没有人在写时自己把攒着的全部写下去、落盘一次；有人在写时等着，这期间来的
    /// 都攒进下一批。
    fn commit(&self, mine: u64) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        while s.done <= mine {
            if s.failed {
                return Err(io::Error::other("同一批的写入失败了"));
            }
            if s.writing {
                s = self.changed.wait(s).unwrap();
                continue;
            }
            s.writing = true;
            let batch = s.batch;
            s.batch += 1;
            let bytes = std::mem::take(&mut s.waiting);
            let added = std::mem::take(&mut s.added);
            drop(s);
            let file = self.file.read().unwrap().clone();
            let written = (&*file).write_all(&bytes).and_then(|()| file.sync_data());
            s = self.state.lock().unwrap();
            s.writing = false;
            s.failed = written.is_err();
            if written.is_ok() {
                s.syncs += 1;
                s.done = batch + 1;
                s.index
                    .extend(added.into_iter().map(|(id, at, len)| (id, (at, len))));
            }
            self.changed.notify_all();
            written?;
        }
        Ok(())
    }

    /// 把等着的删除记录落盘。
    fn sync(&self) -> io::Result<()> {
        let mine = self.state.lock().unwrap().batch;
        self.commit(mine)
    }

    /// 把 `dead` 的内容占的地方还给文件系统，文件长度不变。只有 Linux 上做了。
    fn punch(&self, dead: &[(u64, usize)]) -> bool {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{FallocateFlags, fallocate};
            let file = self.file.read().unwrap();
            dead.iter().all(|&(at, len)| {
                let flags = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
                fallocate(&**file, flags, at + HEADER as u64, len as u64).is_ok()
            }) && file.sync_all().is_ok()
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = dead;
            false
        }
    }

    /// 把还在用的抄进一个新文件，落盘，删掉原来的。返回抄了多少字节。
    fn compact(&self) -> Result<u64> {
        let mut s = self.state.lock().unwrap();
        let mut live: Vec<_> = s
            .index
            .iter()
            .map(|(id, &(at, len))| (at, len, *id))
            .collect();
        live.sort_unstable_by_key(|l| l.0);
        let old = self.file.read().unwrap().clone();
        let mut new = Self::new_file(&self.dir.join("1.seg"))?;
        let mut end = 0;
        let mut buf = Vec::new();
        let mut index = HashMap::new();
        for (at, len, id) in live {
            go_on()?;
            let mut record = vec![0; HEADER + len];
            read_at(&old, &mut record, at)?;
            index.insert(id, (end + buf.len() as u64, len));
            buf.extend_from_slice(&record);
            if buf.len() >= BIG {
                new.write_all(&buf)?;
                end += buf.len() as u64;
                buf.clear();
            }
        }
        new.write_all(&buf)?;
        end += buf.len() as u64;
        new.sync_all()?;
        sync_dir(&self.dir)?;
        *self.file.write().unwrap() = Arc::new(new);
        s.index = index;
        s.end = end;
        drop(old);
        fs::remove_file(self.dir.join("0.seg"))?;
        sync_dir(&self.dir)?;
        Ok(end)
    }
}

impl ObjectStore for Appended {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        let h = header(id, Some(data));
        let mine = {
            let mut s = self.state.lock().unwrap();
            if s.index.contains_key(&id) {
                return Err(StorageError::AlreadyExists);
            }
            let at = s.end;
            s.end += (HEADER + data.len()) as u64;
            s.waiting.extend_from_slice(&h);
            s.waiting.extend_from_slice(data);
            s.added.push((id, at, data.len()));
            s.batch
        };
        self.commit(mine)
            .map_err(|e| StorageError::Transient(e.to_string()))
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        let found = self.state.lock().unwrap().index.get(&id).copied();
        let (at, len) = found.ok_or(StorageError::NotFound)?;
        let file = self.file.read().unwrap().clone();
        let mut record = vec![0; HEADER + len];
        read_at(&file, &mut record, at).map_err(|e| StorageError::Transient(e.to_string()))?;
        if record[..16] != id.0 {
            return Err(StorageError::Transient("那里不是这个 object".into()));
        }
        record.drain(..HEADER);
        Ok(record)
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        let mut s = self.state.lock().unwrap();
        s.index.remove(&id).ok_or(StorageError::NotFound)?;
        s.waiting.extend_from_slice(&header(id, None));
        s.end += HEADER as u64;
        Ok(())
    }

    fn position(&self, id: ObjectId) -> Option<u64> {
        Some(self.state.lock().unwrap().index.get(&id)?.0)
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        Ok(Stat::default())
    }
    fn limits(&self) -> Limits {
        limits()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        Ok(*self.marker.lock().unwrap())
    }
    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        *self.marker.lock().unwrap() = Some(id);
        Ok(())
    }
    fn close(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

fn limits() -> Limits {
    Limits {
        min: 0,
        max: 64 * MIB as u64,
        preferred: BIG as u64,
    }
}

/// 让整个系统能用上 [`Appended`]：每次打开的都是同一个。
struct AppendedDriver(Arc<Appended>);

impl Driver for AppendedDriver {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: "appended".into(),
            description: String::new(),
            default_limits: limits(),
            capabilities: Capabilities::default(),
        }
    }
    fn check(&self, _: &Config) -> Result<(), String> {
        Ok(())
    }
    fn open(&self, _: &Config) -> Result<Box<dyn ObjectStore>, StorageError> {
        Ok(Box::new(Same(self.0.clone())))
    }
}

struct Same(Arc<Appended>);

impl ObjectStore for Same {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        self.0.put(id, data)
    }
    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.0.get(id)
    }
    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.0.delete(id)
    }
    fn stat(&self) -> Result<Stat, StorageError> {
        self.0.stat()
    }
    fn limits(&self) -> Limits {
        self.0.limits()
    }
    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.0.identity()
    }
    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.0.init(id)
    }
    fn close(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

// ---- 和系统有关的 ----

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, at)
}
#[cfg(windows)]
fn read_at(file: &File, mut buf: &mut [u8], mut at: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_read(file, buf, at)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        at += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}
#[cfg(not(unix))]
fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

/// 把这个文件系统上还没有落盘的都落盘：删文件之后用。
fn sync_all(dir: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    rustix::fs::syncfs(File::open(dir)?)?;
    let _ = dir;
    Ok(())
}

/// 目录里的文件占了多少、几个文件。Unix 上按分到的块算（连目录自己），别处只有文件的长度。
fn used(dir: &Path) -> io::Result<(u64, usize)> {
    #[cfg(unix)]
    let size = |m: &fs::Metadata| std::os::unix::fs::MetadataExt::blocks(m) * 512;
    #[cfg(not(unix))]
    let size = |m: &fs::Metadata| m.len();
    let mut sum = (size(&fs::metadata(dir)?), 0);
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        let (bytes, files) = if meta.is_dir() {
            used(&entry.path())?
        } else {
            (size(&meta), 1)
        };
        sum.0 += bytes;
        sum.1 += files;
    }
    Ok(sum)
}

/// 进程现在占的内存，字节；只在 Linux 上量得到。
fn memory() -> Option<u64> {
    let s = fs::read_to_string("/proc/self/status").ok()?;
    let line = s.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    Some(line.trim().trim_end_matches(" kB").parse::<u64>().ok()? * 1024)
}

// ---- 量 ----

/// 不用真的随机，压不动、各不相同就行。
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut v: Vec<u8> = (0..len.div_ceil(8))
            .flat_map(|_| self.next().to_le_bytes())
            .collect();
        v.truncate(len);
        v
    }
    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, (self.next() % (i as u64 + 1)) as usize);
        }
    }
}

fn new_id() -> ObjectId {
    let mut id = [0; 16];
    getrandom::fill(&mut id).expect("系统给不出随机数");
    ObjectId(id)
}

struct Args {
    dir: PathBuf,
    meta: Option<PathBuf>,
    small: usize,
    small_size: usize,
    big: usize,
    files: usize,
    rounds: usize,
    drop_caches: bool,
    yes: bool,
}

impl Args {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut a = Self {
            dir: PathBuf::new(),
            meta: None,
            small: 1000,
            small_size: 4096,
            big: 24,
            files: 200,
            rounds: 3,
            drop_caches: false,
            yes: false,
        };
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            let mut value = || rest.next().ok_or(format!("{arg} 后面要有值"));
            let number = |v: &String| {
                v.parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or(format!("{arg} 要是大于 0 的整数：{v}"))
            };
            match arg.as_str() {
                "--small" => a.small = number(value()?)?,
                "--small-size" => a.small_size = number(value()?)?,
                "--big" => a.big = number(value()?)?,
                "--files" => a.files = number(value()?)?,
                "--rounds" => a.rounds = number(value()?)?,
                "--meta" => a.meta = Some(value()?.into()),
                "--drop-caches" => a.drop_caches = true,
                "--yes" => a.yes = true,
                dir if !dir.starts_with('-') && a.dir.as_os_str().is_empty() => a.dir = dir.into(),
                other => return Err(format!("不认识 {other}")),
            }
        }
        if a.dir.as_os_str().is_empty() {
            return Err("要给一个目录".into());
        }
        Ok(a)
    }

    /// 一共大约写多少、同一时刻最多占多少。小 object 按每个多写 48 KiB 算（目录、文件系统
    /// 的日志），经过整个系统的小文件按多写 208 KiB 算（再加元数据库的三次提交和写回）。
    fn sizes(&self) -> (u64, u64) {
        let small = (self.small_size + 48 * 1024) as u64;
        let object = (self.big * BIG) as u64 + (2 * self.small + self.big * BETWEEN) as u64 * small;
        // 两种各写一遍，抄出来还在用的一半；经过整个系统的三种，各一个写者和八个写者。
        let round = object * 5 / 2 + 6 * self.files as u64 * (small + 160 * 1024);
        (round * self.rounds as u64, object * 3 / 2)
    }
}

/// 自己的子目录，用完删掉。
struct Scratch(PathBuf);

impl Scratch {
    fn new(under: &Path) -> Result<Self> {
        let id = new_id().to_string();
        let path = under.join(format!(".filestore-layouts-{}", &id[..8]));
        fs::create_dir(&path).map_err(|e| format!("建不了 {}：{e}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            println!("没有删干净 {}：{e}。请手动删掉它。", self.0.display());
        }
    }
}

/// 每一项各轮的数，按第一次出现的先后。
#[derive(Default)]
struct Table(Vec<(String, [Vec<f64>; 3])>);

impl Table {
    fn add(&mut self, what: &str, column: usize, value: f64) {
        let at = match self.0.iter().position(|(w, _)| w == what) {
            Some(at) => at,
            None => {
                self.0.push((what.into(), Default::default()));
                self.0.len() - 1
            }
        };
        self.0[at].1[column].push(value);
    }

    fn print(&mut self, title: &str, columns: &[&str]) {
        println!("\n| {title} | {} |", columns.join(" | "));
        println!("|---|{}", "---|".repeat(columns.len()));
        for (what, values) in &mut self.0 {
            let cells = values[..columns.len()].iter_mut().map(|v| {
                v.sort_by(f64::total_cmp);
                let digits = match v.last() {
                    Some(x) if *x < 1.0 => 2,
                    Some(x) if *x < 10.0 => 1,
                    _ => 0,
                };
                match v.len() {
                    0 => "—".into(),
                    1 => format!("{:.digits$}", v[0]),
                    n => format!(
                        "{:.digits$}（{:.digits$}–{:.digits$}）",
                        v[n / 2],
                        v[0],
                        v[n - 1]
                    ),
                }
            });
            println!("| {what} | {} |", cells.collect::<Vec<_>>().join(" | "));
        }
    }
}

/// 分给几个写者，一起做完；返回花了几秒。
fn with_writers(
    writers: usize,
    count: usize,
    each: impl Fn(usize) -> Result<()> + Sync,
) -> Result<f64> {
    let next = AtomicUsize::new(0);
    let t = Instant::now();
    std::thread::scope(|s| {
        let threads: Vec<_> = (0..writers)
            .map(|_| {
                s.spawn(|| -> Result<()> {
                    loop {
                        go_on()?;
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= count {
                            return Ok(());
                        }
                        each(i)?;
                    }
                })
            })
            .collect();
        threads.into_iter().try_for_each(|t| t.join().unwrap())
    })?;
    Ok(t.elapsed().as_secs_f64())
}

/// 正在量的一种办法。
enum Layout {
    Files(Box<dyn ObjectStore>, PathBuf),
    Appended(Box<Appended>),
}

impl Layout {
    fn store(&self) -> &dyn ObjectStore {
        match self {
            Self::Files(s, _) => &**s,
            Self::Appended(a) => &**a,
        }
    }

    fn dir(&self) -> &Path {
        match self {
            Self::Files(_, dir) => dir,
            Self::Appended(a) => &a.dir,
        }
    }

    /// 像检查那样读：按写下的先后，每 256 个之内按盘上的位置；说不出位置的仍按写下的先后。
    /// 问位置的时间不算在量出来的里面。
    fn as_a_check_reads(&self, written: &[ObjectId]) -> Vec<ObjectId> {
        let mut ids = written.to_vec();
        for batch in ids.chunks_mut(256) {
            batch.sort_by_cached_key(|id| self.store().position(*id).unwrap_or(u64::MAX));
        }
        ids
    }

    /// 依次读这些小 object，有百分之几的开头离前一个的结尾在 1 MiB 以上：机械硬盘的磁头多半要挪。
    /// 说不出位置时没有。
    fn far_apart(&self, ids: &[ObjectId], size: usize) -> Option<f64> {
        let at: Option<Vec<u64>> = ids.iter().map(|id| self.store().position(*id)).collect();
        let at = at.filter(|at| at.len() > 1)?;
        let far = |w: &&[u64]| w[1].abs_diff(w[0] + size as u64) > MIB as u64;
        Some(at.windows(2).filter(far).count() as f64 * 100.0 / (at.len() - 1) as f64)
    }

    fn drop_caches(&self, ids: &[ObjectId], whole_system: bool) -> Result<()> {
        match self {
            Self::Files(s, _) => ids.iter().for_each(|id| {
                s.drop_cache(*id);
            }),
            #[cfg(target_os = "linux")]
            Self::Appended(a) => {
                let file = a.file.read().unwrap();
                rustix::fs::fadvise(&**file, 0, None, rustix::fs::Advice::DontNeed)?;
            }
            #[cfg(not(target_os = "linux"))]
            Self::Appended(_) => {}
        }
        if whole_system {
            fs::write("/proc/sys/vm/drop_caches", "3")
                .map_err(|e| format!("清不了整个系统的缓存（要管理员权限）：{e}"))?;
        }
        Ok(())
    }
}

/// 本地目录驱动的目录，256 个子目录先建好：它们只在存储位置刚开始用的时候建一次。
fn files_dir(dir: &Path) -> Result<()> {
    fs::create_dir(dir)?;
    fs::create_dir(dir.join("object"))?;
    for i in 0..256 {
        fs::create_dir(dir.join("object").join(format!("{i:02x}")))?;
    }
    sync_all(dir)?;
    Ok(())
}

/// 直接在存储位置上读写。
fn storage(
    args: &Args,
    layout: &Layout,
    column: usize,
    seed: u64,
    table: &mut Table,
) -> Result<()> {
    let store = layout.store();
    let mut random = Random(seed);
    let small = args.small;
    let contents: Vec<Vec<u8>> = (0..small).map(|_| random.bytes(args.small_size)).collect();

    // 挨在一起的小 object。
    let mut dense = Vec::new();
    for (writers, what) in [
        (1, "写小 object，1 个写者（个/秒）"),
        (8, "写小 object，8 个写者（个/秒）"),
    ] {
        let ids: Vec<_> = (0..small).map(|_| new_id()).collect();
        let secs = with_writers(writers, small, |i| Ok(store.put(ids[i], &contents[i])?))?;
        table.add(what, column, small as f64 / secs);
        dense.extend(ids);
    }

    // 大 object，中间夹着小的。
    let (mut big, mut spread) = (Vec::new(), Vec::new());
    let mut secs = 0.0;
    for _ in 0..args.big {
        go_on()?;
        let data = random.bytes(BIG);
        let id = new_id();
        let t = Instant::now();
        store.put(id, &data)?;
        secs += t.elapsed().as_secs_f64();
        big.push(id);
        for data in contents.iter().cycle().take(BETWEEN) {
            let id = new_id();
            store.put(id, data)?;
            spread.push(id);
        }
    }
    let mib = (args.big * BIG / MIB) as f64;
    table.add("写 8 MiB 的 object（MiB/秒）", column, mib / secs);

    let content = ((2 * small + spread.len()) * args.small_size + big.len() * BIG) as f64;
    let space = |table: &mut Table, what: &str| -> Result<u64> {
        let (bytes, files) = used(layout.dir())?;
        table.add(
            &format!("{what}，占的空间（MiB）"),
            column,
            bytes as f64 / MIB as f64,
        );
        table.add(&format!("{what}，文件数"), column, files as f64);
        Ok(bytes)
    };
    table.add("内容一共（MiB）", column, content / MIB as f64);
    space(table, "写完")?;

    // 读。
    let read = |table: &mut Table, ids: &[ObjectId], what: &str, big: bool| -> Result<()> {
        layout.drop_caches(ids, args.drop_caches)?;
        let t = Instant::now();
        for id in ids {
            go_on()?;
            std::hint::black_box(store.get(*id)?);
        }
        let secs = t.elapsed().as_secs_f64();
        let value = if big {
            (ids.len() * BIG / MIB) as f64 / secs
        } else {
            secs * 1000.0 / ids.len() as f64
        };
        table.add(what, column, value);
        Ok(())
    };
    for (ids, what) in [
        (&mut spread, "读隔开的小 object"),
        (&mut dense, "读挨着的小 object"),
    ] {
        let written = ids.clone();
        random.shuffle(ids);
        for (order, how) in [
            (ids.clone(), "随机"),
            (written.clone(), "按写下的先后"),
            (layout.as_a_check_reads(&written), "像检查那样"),
        ] {
            if let Some(far) = layout.far_apart(&order, args.small_size) {
                table.add(&format!("{what}，{how}，隔 1 MiB 以上的（%）"), column, far);
            }
            read(table, &order, &format!("{what}，{how}（毫秒/个）"), false)?;
        }
    }
    random.shuffle(&mut big);
    read(table, &big, "读 8 MiB 的 object，随机（MiB/秒）", true)?;

    // 删掉一半，看空间什么时候回来。
    for (ids, what) in [(&dense, "小 object"), (&big, "8 MiB 的 object")] {
        let gone = &ids[..ids.len() / 2];
        let places: Vec<_> = match layout {
            Layout::Appended(a) => {
                let s = a.state.lock().unwrap();
                gone.iter().map(|id| s.index[id]).collect()
            }
            Layout::Files(..) => Vec::new(),
        };
        let before = used(layout.dir())?.0;
        let t = Instant::now();
        for id in gone {
            go_on()?;
            store.delete(*id)?;
        }
        match layout {
            Layout::Appended(a) => a.sync()?,
            Layout::Files(..) => sync_all(layout.dir())?,
        }
        let secs = t.elapsed().as_secs_f64();
        let freed = |after: u64| before.saturating_sub(after) as f64 / MIB as f64;
        if what == "小 object" {
            table.add(
                "删一半小 object，连落盘（个/秒）",
                column,
                gone.len() as f64 / secs,
            );
        }
        table.add(
            &format!("删一半{what}，马上腾出（MiB）"),
            column,
            freed(used(layout.dir())?.0),
        );
        if let Layout::Appended(a) = layout {
            let t = Instant::now();
            if a.punch(&places) {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                table.add(
                    &format!("删一半{what}，打洞之后腾出（MiB）"),
                    column,
                    freed(used(layout.dir())?.0),
                );
                table.add(&format!("删一半{what}，打洞花的时间（毫秒）"), column, ms);
            }
        }
    }
    if let Layout::Appended(a) = layout {
        let t = Instant::now();
        let copied = a.compact()? as f64 / MIB as f64;
        table.add("整理：抄出还在用的（MiB）", column, copied);
        table.add(
            "整理：速度（MiB/秒）",
            column,
            copied / t.elapsed().as_secs_f64(),
        );
    }
    // 没有删的还读得出来。
    for id in &dense[small..] {
        store.get(*id)?;
    }
    space(table, "删掉一半（并整理）之后")?;
    Ok(())
}

/// 经过整个系统写小文件：每个都建出来、写、刷出，元数据库照常提交。
fn system(
    args: &Args,
    root: &Path,
    meta: &Path,
    column: usize,
    writers: usize,
    what: &str,
    table: &mut Table,
) -> Result<()> {
    let name = format!("system-{column}-{writers}");
    let dir = root.join(&name);
    let (drivers, driver, config): (Vec<Arc<dyn Driver>>, _, _) = match column {
        0 => {
            files_dir(&dir)?;
            let path = dir.to_str().ok_or("目录名不是 UTF-8")?;
            (
                builtin_drivers(),
                "local-dir",
                Config::new().with("path", path),
            )
        }
        1 => {
            let a = Arc::new(Appended::create(&dir)?);
            (vec![Arc::new(AppendedDriver(a))], "appended", Config::new())
        }
        _ => (
            vec![Arc::new(MemoryDriver::new())],
            "memory",
            Config::new().with("name", "m"),
        ),
    };
    let meta = Arc::new(Meta::open(&meta.join(format!("{name}.db")))?);
    meta.init((32 * MIB) as u64, 0)?;
    locations::add(&meta, &drivers, &SystemClock, "d", driver, config)?;
    locations::set_desired(&meta, "d", DesiredState::Enabled)?;
    let attached = locations::attach_all(&meta, &drivers)?;
    let options = Options::default();
    let layer = DataLayer::new(
        meta.clone(),
        attached.stores,
        Arc::new(SystemClock),
        options,
    )?
    .with_policy(Arc::new(TagPolicy::new(meta.clone())));
    let fs = Fs::new(meta, Arc::new(layer), Arc::new(SystemClock))?;
    let ctx = Ctx::root();
    let data = Random(7).bytes(args.small_size);
    let secs = with_writers(writers, args.files, |i| {
        let mut data = data.clone();
        data[..8.min(args.small_size)].copy_from_slice(&i.to_le_bytes()[..8.min(args.small_size)]);
        let a = fs.create(&ctx, ROOT, &format!("f{i}"), 0o644, 0o022)?;
        fs.open(&ctx, a.ino, false, true)?;
        fs.write(&ctx, a.ino, 0, &data)?;
        fs.flush(a.ino)?;
        Ok(fs.close(a.ino)?)
    })?;
    table.add(what, column, args.files as f64 / secs);
    Ok(())
}

/// 做完一轮就在 `finished` 里加一；中途停下时已经量到的仍在表里。
fn measure(
    args: &Args,
    root: &Path,
    meta: &Path,
    tables: &mut [Table; 2],
    finished: &mut usize,
) -> Result<()> {
    for round in 0..args.rounds {
        println!("第 {} 轮，共 {} 轮……", round + 1, args.rounds);
        // 先后换着来，盘越用越慢或者别的程序忙起来时不总是偏向一种。
        for column in [round % 2, 1 - round % 2] {
            let dir = root.join(format!("storage-{column}"));
            let layout = if column == 0 {
                files_dir(&dir)?;
                let config = Config::new().with("path", dir.to_str().ok_or("目录名不是 UTF-8")?);
                let store = builtin_drivers()[0].open(&config)?;
                store.init(LocationId(new_id().0))?;
                Layout::Files(store, dir.clone())
            } else {
                Layout::Appended(Box::new(Appended::create(&dir)?))
            };
            storage(args, &layout, column, round as u64 + 1, &mut tables[0])?;
            drop(layout);
            fs::remove_dir_all(&dir)?;
            sync_all(root)?;
        }
        for (writers, what) in [
            (1, "写小文件，1 个写者（个/秒）"),
            (8, "写小文件，8 个写者（个/秒）"),
        ] {
            for turn in 0..3 {
                let column = (turn + round) % 3;
                system(args, root, meta, column, writers, what, &mut tables[1])?;
                for entry in fs::read_dir(root)?.chain(fs::read_dir(meta)?) {
                    let path = entry?.path();
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    if name.starts_with("system-") {
                        if path.is_dir() {
                            fs::remove_dir_all(&path)?;
                        } else {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
                sync_all(root)?;
            }
        }
        *finished += 1;
    }
    Ok(())
}

/// 索引：从每个大文件末尾的目录（每条 48 字节：id、位置、长度、先后）读进内存。
fn index(counts: &[String]) -> Result<()> {
    const ENTRY: usize = 48;
    println!(
        "| object 个数 | 目录（MiB） | 读进内存（秒，不含读盘） | 索引占的内存（MiB） | 查一个（微秒） |"
    );
    println!("|---|---|---|---|---|");
    for count in counts {
        let count: usize = count.parse().map_err(|_| format!("不是个数：{count}"))?;
        let mut random = Random(count as u64);
        let before = memory();
        let mut map: HashMap<[u8; 16], (u32, u32, u32)> = HashMap::new();
        let mut secs = 0.0;
        let mut kept = Vec::new();
        // 每个大文件一份目录，一份份读，不一次都放进内存。
        for file in 0..count.div_ceil(100_000) {
            let n = 100_000.min(count - file * 100_000);
            let mut listing = random.bytes(n * ENTRY);
            for e in listing.as_chunks_mut::<ENTRY>().0 {
                e[20..24].fill(0);
            }
            let t = Instant::now();
            for e in listing.as_chunks::<ENTRY>().0 {
                let id: [u8; 16] = e[..16].try_into()?;
                let word = |at: usize| u32::from_le_bytes(e[at..at + 4].try_into().unwrap());
                map.insert(id, (file as u32, word(16), word(24)));
            }
            secs += t.elapsed().as_secs_f64();
            kept.push(<[u8; 16]>::try_from(&listing[..16])?);
        }
        let used = memory().zip(before).map_or("量不到".into(), |(a, b)| {
            format!("{:.0}", a.saturating_sub(b) as f64 / MIB as f64)
        });
        let t = Instant::now();
        let looked = 1_000_000;
        for i in 0..looked {
            std::hint::black_box(map.get(&kept[i % kept.len()]));
        }
        println!(
            "| {count} | {:.0} | {secs:.2} | {used} | {:.2} |",
            (count * ENTRY) as f64 / MIB as f64,
            t.elapsed().as_secs_f64() * 1e6 / looked as f64
        );
    }
    Ok(())
}

fn run(args: &[String]) -> Result<()> {
    if args.first().is_some_and(|a| a == "index") {
        return index(&args[1..]);
    }
    let args = Args::parse(args).map_err(|e| format!("{e}\n{USAGE}"))?;
    if args.drop_caches && !cfg!(target_os = "linux") {
        return Err("--drop-caches 只在 Linux 上能用".into());
    }
    let (writes, needs) = args.sizes();
    let mib = |b: u64| b / MIB as u64;
    println!(
        "在 {} 里新建一个临时目录，一共写入最多约 {} MiB，同一时刻最多占约 {} MiB，结束时删掉。",
        args.dir.display(),
        mib(writes),
        mib(needs)
    );
    if !args.yes {
        print!("开始吗？输入 y 开始：");
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if answer.trim() != "y" {
            return Err("没有开始，什么也没有写".into());
        }
    }
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))?;
    let scratch = Scratch::new(&args.dir)?;
    println!(
        "临时目录：{}（被强行中止时请手动删掉）",
        scratch.0.display()
    );
    let elsewhere = args.meta.as_deref().map(Scratch::new).transpose()?;
    let meta = elsewhere.as_ref().map_or(&*scratch.0, |s| &*s.0);

    let probe = scratch.0.join("probe");
    fs::create_dir(&probe)?;
    let config = Config::new().with("path", probe.to_str().ok_or("目录名不是 UTF-8")?);
    let store = builtin_drivers()[0].open(&config)?;
    store.init(LocationId(new_id().0))?;
    let free = store.stat()?.free.unwrap_or(u64::MAX);
    drop(store);
    // 留 1 GiB 不碰：和存储位置默认的保留空间一样，用整个系统写的那几步也要它。
    if free < needs + (1 << 30) {
        return Err(format!("空间不够：还剩 {} MiB，要多留 1 GiB", mib(free)).into());
    }

    let mut tables = <[Table; 2]>::default();
    let mut finished = 0;
    let done = measure(&args, &scratch.0, meta, &mut tables, &mut finished);
    let [objects, files] = &mut tables;
    objects.print(
        "直接在存储位置上",
        &["一个 object 一个文件", "追加进大文件"],
    );
    files.print(
        "经过整个系统（建文件、写、刷出）",
        &["一个 object 一个文件", "追加进大文件", "只有元数据库"],
    );
    println!(
        "\n小 object {} 字节；{}。中间值（最小–最大），做完了 {finished} 轮，计划 {} 轮。",
        args.small_size,
        if args.drop_caches {
            "每次读之前清掉了整个系统的缓存"
        } else {
            "读之前只清掉了内容的缓存，目录和 inode 还在内存里，“一个文件一个”的读会显得比实际快"
        },
        args.rounds
    );
    done
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
