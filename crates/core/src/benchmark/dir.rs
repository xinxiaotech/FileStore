//! 目录测速：在一个目录里新建临时子目录，经过整个文件系统写、读、删文件，再和直接测存储位置比。
//! 也可以测这台机器上的普通目录（例如挂载点里的），走操作系统的文件接口。

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use super::measure::{MIB, Stop, Target, measure};
use super::{BenchmarkReport, Limits, Options, Range, Speeds, plan, test_location};
use crate::data::DataError;
use crate::locations::{LiveLocations, LocationRecord, list};
use crate::meta::Meta;
use crate::naming::path::resolve;
use crate::naming::{Ctx, Fs, FsError, Ino, Kind};
use crate::reserve::size_text;
use crate::storage::LocationId;

/// 临时子目录名字的开头。
const PREFIX: &str = ".filestore-benchmark-";
/// 正在用的（或崩溃后留下的）临时子目录：上级目录的 inode 编号和名字。
const LEFT_KEY: &str = "benchmark_dir";
const COMMIT_KEY: &str = "benchmark_commit";

/// 一次目录测速只能有一个在做：留下的子目录只记得住一个。
static ONE: Mutex<()> = Mutex::new(());

fn new_name() -> String {
    format!(
        "{PREFIX}{}",
        crate::util::hex(&crate::util::random16()[..8])
    )
}

/// 一次写（读）多大一段。
const CHUNK: usize = MIB as usize;

fn limits(network: bool) -> Limits {
    let l = if network {
        Limits::network()
    } else {
        Limits::default()
    };
    // 删掉的文件占的空间要等回收才放出来，几轮的加在一起。
    Limits {
        large_bytes: l.large_bytes.min(64 * MIB),
        ..l
    }
}

// ---- 经过文件系统 ----

struct FsTarget<'a> {
    fs: &'a Fs,
    ctx: Ctx,
    dir: Ino,
    files: Vec<Option<Ino>>,
    /// 副本放到过的存储位置。
    used: BTreeSet<LocationId>,
}

impl FsTarget<'_> {
    fn write_all(&self, ino: Ino, data: &[u8]) -> Result<(), FsError> {
        for (n, part) in data.chunks(CHUNK).enumerate() {
            self.fs.write(&self.ctx, ino, (n * CHUNK) as u64, part)?;
        }
        self.fs.flush(ino)
    }
}

impl Target for FsTarget<'_> {
    fn sizes(&self) -> (u64, u64) {
        (1, 32 * MIB)
    }

    fn begin(&mut self, n: usize) -> Result<(), Stop> {
        self.files = vec![None; n];
        Ok(())
    }

    fn check(&mut self, _: u64) -> Result<(), Stop> {
        Ok(())
    }

    fn write(&mut self, i: usize, data: &[u8]) -> Result<(), Stop> {
        let name = format!("t{i}");
        let ino = self
            .fs
            .create(&self.ctx, self.dir, &name, 0o600, 0o022)?
            .ino;
        self.files[i] = Some(ino);
        self.fs.open(&self.ctx, ino, false, true)?;
        let written = self.write_all(ino, data);
        self.fs.close(ino)?;
        Ok(written?)
    }

    fn drop_cache(&mut self, i: usize) -> bool {
        let blob = self.files[i].and_then(|ino| self.fs.blob_of(ino).ok().flatten());
        let Some(blob) = blob else { return false };
        if let Ok(at) = self.fs.data.blob_locations(blob) {
            self.used.extend(at);
        }
        self.fs.data.drop_blob_cache(blob).unwrap_or(false)
    }

    fn read(&mut self, i: usize) -> Result<Vec<u8>, Stop> {
        let ino = self.files[i].ok_or(FsError::NotFound)?;
        self.fs.open(&self.ctx, ino, true, false)?;
        let mut out = Vec::new();
        let r = loop {
            match self.fs.read(ino, out.len() as u64, CHUNK as u64) {
                Ok(part) if part.is_empty() => break Ok(()),
                Ok(part) => out.extend_from_slice(&part),
                Err(e) => break Err(e),
            }
        };
        self.fs.close(ino)?;
        r?;
        Ok(out)
    }

    fn end(&mut self) {
        // 没删掉的，最后删子目录时再试一次。
        let _ = clear(self.fs, &self.ctx, self.dir);
    }
}

/// 删掉目录里的文件（里面只有文件）。
fn clear(fs: &Fs, ctx: &Ctx, dir: Ino) -> Result<(), FsError> {
    loop {
        let page = fs.readdir(ctx, dir, None, 1000)?;
        let mut names = page.iter().filter(|e| e.name != "." && e.name != "..");
        let mut any = false;
        names.try_for_each(|e| {
            any = true;
            fs.unlink(ctx, dir, &e.name)
        })?;
        if !any {
            return Ok(());
        }
    }
}

fn remove_dir(fs: &Fs, ctx: &Ctx, parent: Ino, name: &str) -> Result<(), FsError> {
    let dir = match fs.lookup(ctx, parent, name) {
        Ok(a) if a.kind == Kind::Dir => a.ino,
        Ok(_) | Err(FsError::NotFound) => return Ok(()),
        Err(e) => return Err(e),
    };
    clear(fs, ctx, dir)?;
    fs.rmdir(ctx, parent, name)
}

/// 删掉崩溃时留下的临时子目录：启动常驻进程时，和再做一次目录测速之前。
pub fn clean_leftover(fs: &Fs) -> Result<(), String> {
    let meta = &fs.meta;
    let left = meta.get_param(LEFT_KEY).map_err(|e| e.to_string())?;
    let Some(left) = left else { return Ok(()) };
    if let Some((parent, name)) = left.split_once('\t')
        && let Ok(parent) = parent.parse()
        && name.starts_with(PREFIX)
    {
        remove_dir(fs, &fs.admin_ctx(), parent, name).map_err(|e| e.to_string())?;
    }
    meta.put_param(LEFT_KEY, None).map_err(|e| e.to_string())
}

/// 元数据库落盘一次要几毫秒：反复改一条没有用处的设置。写文件时每次改的更多，只会更慢。
fn commit_ms(meta: &Meta, opts: &Options) -> Result<Range, DataError> {
    let mut took = Vec::new();
    let from = (opts.now)();
    while took.len() < 30 && (took.len() < 3 || (opts.now)() - from < Duration::from_secs(2)) {
        let t = (opts.now)();
        meta.put_param(COMMIT_KEY, Some(&took.len().to_string()))?;
        took.push(((opts.now)() - t).as_secs_f64() * 1000.0);
    }
    meta.put_param(COMMIT_KEY, None)?;
    Ok(Range::of(took.into_iter()).expect("至少量了三次"))
}

/// 目录测速的结果。
#[derive(Clone, Debug)]
pub struct DirReport {
    pub dir: String,
    pub speeds: Speeds,
    pub rounds: usize,
    pub cached: bool,
    pub stopped: Option<String>,
    /// 放了副本的各个存储位置：名字，直接测的结果或没测成的原因。
    pub locations: Vec<(String, Result<BenchmarkReport, String>)>,
    /// 元数据库落盘一次几毫秒（取中间值）。
    pub commit_ms: Range,
}

impl DirReport {
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!("经过整个文件系统（目录 {}）：", self.dir)];
        let indent = |s: &String| format!("  {s}");
        out.extend(self.speeds.lines().iter().map(indent));
        if self.cached {
            out.push("  读的速度可能来自系统缓存，比盘实际的快".into());
        }
        if let Some(why) = &self.stopped {
            out.push(format!("  只测完 {} 轮就停下了：{why}", self.rounds));
        }
        for (name, r) in &self.locations {
            out.push(format!("直接在存储位置 {name} 上："));
            match r {
                Ok(BenchmarkReport {
                    result: Some(r), ..
                }) => {
                    out.extend(r.speeds.lines().iter().map(indent));
                    out.extend(r.notes().iter().map(indent));
                }
                Ok(_) => out.push("  已取消".into()),
                Err(e) => out.push(format!("  {e}")),
            }
        }
        out.push(format!(
            "元数据库落盘一次至少约 {:.1} 毫秒，写一个小文件要 3 次",
            self.commit_ms.mid
        ));
        out.extend(self.where_time_goes());
        out
    }

    /// 慢在哪里，大文件和小文件各一句；一个存储位置也没直接测成时没有。
    fn where_time_goes(&self) -> Vec<String> {
        let direct: Vec<&Speeds> = self
            .locations
            .iter()
            .filter_map(|(_, r)| Some(&r.as_ref().ok()?.result.as_ref()?.speeds))
            .collect();
        let slowest =
            |f: fn(&Speeds) -> f64| direct.iter().map(|s| f(s)).fold(f64::INFINITY, f64::min);
        if direct.is_empty() {
            return Vec::new();
        }
        let each = 1000.0 / self.speeds.small_write.mid;
        let store = 1000.0 / slowest(|s| s.small_write.mid);
        let own = (each - store).max(0.0);
        let small = format!(
            "写一个小文件约 {each:.1} 毫秒：存储位置约 {:.1} 毫秒，系统自己约 {own:.1} 毫秒。{}",
            store.min(each),
            if own > store {
                "慢在系统"
            } else {
                "主要慢在存储位置"
            }
        );
        // 盘的速度起伏大：范围有重叠就分不出谁慢。
        let direct_low = slowest(|s| s.write.lo);
        let large = if self.speeds.write.hi >= direct_low {
            "写大文件：和直接写存储位置看不出明显的差别，快慢主要看盘".to_string()
        } else {
            let share = self.speeds.write.mid / slowest(|s| s.write.mid) * 100.0;
            format!("写大文件：约是直接写存储位置的 {share:.0}%，其余花在系统上")
        };
        vec![small, large]
    }
}

/// 要问用户的：现在能放新数据的存储位置里有在网络上的。
fn network_question(live: &LiveLocations, records: &[LocationRecord]) -> Option<String> {
    let at: Vec<&str> = records
        .iter()
        .filter(|r| {
            let p = plan(live, r.id);
            p.network && p.blocked.is_none()
        })
        .map(|r| r.name.as_str())
        .collect();
    (!at.is_empty()).then(|| {
        // 经过文件系统的一遍，和直接测的一遍。
        let bytes = limits(true).total_bytes() + Limits::network().total_bytes();
        format!(
            "{0} 在网络上，或者可能在：文件会放到那里的话，每个最多写入约 {1}、再读出约 {1}，占用流量，可能按次计费",
            at.join("、"),
            size_text(bytes)
        )
    })
}

/// 开始之前要问用户的；不用问时是 `None`。
pub fn question(fs: &Fs, live: &LiveLocations) -> Result<Option<String>, String> {
    let records = list(&fs.meta).map_err(|e| e.to_string())?;
    Ok(network_question(live, &records))
}

/// 测一个目录。`progress(在做什么, 做完的步数, 总步数)` 返回假时停下。
pub fn test_dir(
    fs: &Fs,
    live: &LiveLocations,
    path: &str,
    accept_traffic: bool,
    opts: &Options,
    copying: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(&str, usize, usize) -> bool,
) -> Result<DirReport, String> {
    let Ok(_one) = ONE.try_lock() else {
        return Err("已经有一次目录测速在做，等它结束".into());
    };
    let (meta, layer) = (&fs.meta, &*fs.data);
    let records = list(meta).map_err(|e| e.to_string())?;
    let ctx = fs.admin_ctx();
    let parent = resolve(fs, &ctx, path)?;
    if fs.getattr(parent).map_err(|e| e.to_string())?.kind != Kind::Dir {
        return Err(format!("{path} 不是目录"));
    }
    let question = network_question(live, &records);
    if let Some(q) = question.as_ref().filter(|_| !accept_traffic) {
        return Err(format!("没有开始：{q}。确认之后再开始"));
    }
    let limits = opts
        .limits
        .clone()
        .unwrap_or_else(|| limits(question.is_some()));
    // 没有一个给得出空间的照测，写不下时停。
    let (total, free) = layer.capacity();
    if total > 0 && free < limits.total_bytes() {
        return Err(format!(
            "空间不够：测速每份副本要约 {}，扣掉保留空间只剩 {}",
            size_text(limits.total_bytes()),
            size_text(free)
        ));
    }
    clean_leftover(fs).map_err(|e| format!("上次测速留下的临时目录没能删掉：{e}"))?;

    let name = new_name();
    let e = |e: DataError| e.to_string();
    meta.put_param(LEFT_KEY, Some(&format!("{parent}\t{name}")))
        .map_err(e)?;
    let (m, used) = {
        let dir = match fs.mkdir(&ctx, parent, &name, 0o700, 0o022) {
            Ok(a) => a.ino,
            Err(why) => {
                let _ = meta.put_param(LEFT_KEY, None);
                return Err(format!("在 {path} 里建不了临时目录：{why}"));
            }
        };
        let mut target = FsTarget {
            fs,
            ctx: fs.admin_ctx(),
            dir,
            files: Vec::new(),
            used: BTreeSet::new(),
        };
        let m = measure(&mut target, &limits, &opts.now, &mut |d, t| {
            progress("经过整个文件系统", d, t)
        });
        (m, target.used)
    };
    let cleaned = clean_leftover(fs)
        .map_err(|why| format!("临时目录 {path}/{name} 没能删掉（{why}），下次启动时再删"));
    let stopped = match &m.stopped {
        Some(Stop::Cancelled) => {
            cleaned?;
            return Err("已取消，测速用的临时目录已经删掉".into());
        }
        Some(Stop::Because(why)) => Some(why.clone()),
        None => None,
    };
    let Some(speeds) = Speeds::of(&m) else {
        cleaned?;
        return Err(format!("没有测成：{}", stopped.unwrap_or_default()));
    };
    cleaned?;

    // 取消只影响还没测的：前面量到的照样给出。
    let mut locations = Vec::new();
    for r in records.iter().filter(|r| used.contains(&r.id)) {
        let what = format!("直接在存储位置 {} 上", r.name);
        let direct = test_location(layer, live, r.id, opts, copying, &mut |d, t| {
            progress(&what, d, t)
        });
        locations.push((r.name.clone(), direct.map_err(|e| e.to_string())));
    }
    Ok(DirReport {
        dir: path.to_string(),
        speeds,
        rounds: m.rounds.len(),
        cached: m.cached,
        stopped,
        locations,
        commit_ms: commit_ms(meta, opts).map_err(e)?,
    })
}

// ---- 普通目录 ----

struct OsTarget {
    dir: PathBuf,
}

impl OsTarget {
    fn file(&self, i: usize) -> PathBuf {
        self.dir.join(format!("t{i}"))
    }
}

impl Target for OsTarget {
    fn sizes(&self) -> (u64, u64) {
        (1, 32 * MIB)
    }

    fn begin(&mut self, _: usize) -> Result<(), Stop> {
        Ok(())
    }

    fn check(&mut self, _: u64) -> Result<(), Stop> {
        Ok(())
    }

    fn write(&mut self, i: usize, data: &[u8]) -> Result<(), Stop> {
        let mut f = std::fs::File::create_new(self.file(i))?;
        for part in data.chunks(CHUNK) {
            f.write_all(part)?;
        }
        Ok(f.sync_all()?)
    }

    fn drop_cache(&mut self, i: usize) -> bool {
        crate::storage::local::drop_file_cache(&self.file(i))
    }

    fn read(&mut self, i: usize) -> Result<Vec<u8>, Stop> {
        let mut f = std::fs::File::open(self.file(i))?;
        let mut out = Vec::new();
        f.read_to_end(&mut out)?;
        Ok(out)
    }

    fn end(&mut self) {
        clear_os(&self.dir);
    }
}

/// 删掉 [`OsTarget`] 写的文件；别的不动。
fn clear_os(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let ours = name
            .to_str()
            .and_then(|n| n.strip_prefix('t'))
            .is_some_and(|n| n.parse::<usize>().is_ok());
        if ours {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 测这台机器上的一个普通目录。返回给人看的几行。`progress` 返回假时停下。
pub fn test_os_dir(
    path: &Path,
    opts: &Options,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Vec<String>, String> {
    let dir = path.join(new_name());
    std::fs::create_dir(&dir)
        .map_err(|e| format!("在 {} 里建不了临时目录：{e}", path.display()))?;
    let mut target = OsTarget { dir };
    let limits = opts.limits.clone().unwrap_or_else(|| limits(false));
    let m = measure(&mut target, &limits, &opts.now, progress);
    std::fs::remove_dir(&target.dir)
        .map_err(|e| format!("临时目录 {} 没能删掉：{e}", target.dir.display()))?;
    let stopped = match &m.stopped {
        Some(Stop::Cancelled) => return Err("已取消，测速用的临时目录已经删掉".into()),
        Some(Stop::Because(why)) => Some(why.clone()),
        None => None,
    };
    let Some(speeds) = Speeds::of(&m) else {
        return Err(format!("没有测成：{}", stopped.unwrap_or_default()));
    };
    let mut out = vec![format!("经过操作系统（目录 {}）：", path.display())];
    out.extend(speeds.lines().iter().map(|l| format!("  {l}")));
    if m.cached {
        out.push("  读的速度可能来自系统缓存，比盘实际的快".into());
    } else {
        out.push("  挂载点里的目录，读的数据可能还在常驻进程那一边的系统缓存里".into());
    }
    if let Some(why) = stopped {
        out.push(format!("  只测完 {} 轮就停下了：{why}", m.rounds.len()));
    }
    Ok(out)
}
