//! 段文件驱动：不管大小，object 全部接着写进少数几个大文件（设计见 `docs/design/segment-files.md`）。
//!
//! [`Engine`] 是一个存储位置的全部状态，按写、合并分在几个文件里；[`SegmentStore`] 把它接到驱动接口上，
//! 加上根目录共有的那些（身份标记、锁、快照区）和一个把删除记录落盘的线程。

mod driver;
mod files;
mod format;
mod index;
mod merge;
mod recover;
mod writer;

#[cfg(test)]
mod crash_tests;
#[cfg(test)]
mod outage_tests;
#[cfg(test)]
mod simulated;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[cfg(test)]
pub use driver::TunedDriver;
pub use driver::{SegmentDriver, SegmentStore};

use super::root::classify;
use super::{LocationId, ObjectId, StorageError};
use files::{Files, Gate, Gated, INCOMING, SEGMENT, SegmentFile, read_up_to, write_all};
use format::UNIT;
use index::Index;
use merge::Merging;
use writer::{Queue, Writer};

pub(super) use format::MAX_OBJECT;

/// 各种大小和时间。都是初值，没有调优；测试里改小。
#[derive(Clone, Debug)]
pub struct Tuning {
    /// 段文件写到这么大就换下一个。
    pub segment: u64,
    /// 一个段文件里最多几条记录：目录要一次读进内存。
    pub records: usize,
    /// 一批最多写多少。
    pub batch: u64,
    /// 盘满时让出来写删除记录的那个文件多大。
    pub spare: u64,
    /// 写之前至少要剩这么多，合并另外也留这么多。
    pub margin: u64,
    /// 新写的 object 再留下这么多，给合并用：合并要先抄一份才能删旧的，没有地方抄的话，删掉多少都腾不
    /// 出来。
    pub keep_free: u64,
    /// 没有新的写入时，删除记录最多等多久落盘。
    pub delete_delay: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        const MIB: u64 = 1 << 20;
        Self {
            segment: 1024 * MIB,
            records: 1 << 20,
            batch: 16 * MIB,
            spare: 8 * MIB,
            margin: MIB,
            keep_free: 0,
            delete_delay: Duration::from_secs(5),
        }
    }
}

impl Tuning {
    /// 总空间是 `total` 的盘：段文件不超过它的六十四分之一，留给合并的地方因此也不多。
    pub fn for_disk(total: u64) -> Self {
        let base = Self::default();
        let segment = (total / 64).clamp(1 << 20, base.segment);
        // 快没有空间时用不着的占到一成才合并，所以最多抄九成，另加一条目录。最小的记录连内容约 128 字节。
        let records = (segment / 128).min(base.records as u64) as usize;
        Self {
            segment,
            batch: base.batch.min(segment),
            spare: base.spare.min(segment / 4),
            keep_free: segment / 10 * 9 + format::Directory::len_of(records) + base.margin,
            ..base
        }
    }
}

/// 字节数，给人看。
fn size(n: u64) -> String {
    crate::reserve::size_text(n)
}

struct State {
    index: Index,
    queue: Queue,
    /// 写的人拿走，写完放回来：同一时刻只有一个在写。
    writer: Option<Writer>,
    closed: bool,
    /// 上一次删除记录写不下去的原因：写成一次之前，再删的都这样拒绝，不然说删掉了、以后又出现。
    stuck: Option<StorageError>,
}

impl State {
    /// 索引里没有的一个 object，怎样回答。
    fn missing(&self) -> StorageError {
        match self.index.doubt() {
            Some(why) => {
                StorageError::Transient(format!("没有找到这个 object，可能在读不出来的地方：{why}"))
            }
            None => StorageError::NotFound,
        }
    }
}

struct Dropped {
    slot: u32,
    from: u64,
    to: u64,
    at: Instant,
}

struct Engine {
    files: Arc<dyn Files>,
    /// [`Self::files`] 里要动盘的每一步都过它。
    gate: Arc<Gate>,
    location: LocationId,
    tuning: Tuning,
    /// 只是看一眼：什么也不写。
    read_only: bool,
    state: Mutex<State>,
    /// 写的人把 [`State::writer`] 放回来时叫醒等着的。
    changed: Condvar,
    /// 合并一次只有一个，可以分许多步；锁着的时候才读写段文件、删段文件。
    merging: Mutex<Option<Merging>>,
    /// 要关了：合并的这一步尽快停下。
    stopping: AtomicBool,
    /// 从设备上读时，已经从系统缓存里去掉、还没有读过的一段。
    dropped: Mutex<Option<Dropped>>,
    /// 一次只有一处在删用不着的段文件：两处删同一个，后来的那处在 Windows 上得到的是“拒绝访问”，不是“不存在”。
    tidying: Mutex<()>,
    /// `spare` 不在，有空间了再建。
    spare_missing: AtomicBool,
    /// 正在做的合并已经写了多少：做完、旧的删掉之后还回来。
    copied: AtomicU64,
}

fn spare() -> String {
    format!("{SEGMENT}/spare")
}

impl Engine {
    /// 从段文件建起索引。`write` 时先把上次留下的收拾好。
    fn open(
        files: Arc<dyn Files>,
        location: LocationId,
        tuning: Tuning,
        write: bool,
    ) -> Result<Self, StorageError> {
        let gate = Arc::new(Gate::default());
        let files: Arc<dyn Files> = Arc::new(Gated {
            files,
            gate: gate.clone(),
        });
        let loaded = recover::load(&*files, location, &tuning, write)?;
        let has_spare = files.open(&spare(), false).and_then(|f| f.len());
        let engine = Self {
            location,
            read_only: !write,
            state: Mutex::new(State {
                index: loaded.index,
                queue: Queue::default(),
                writer: Some(Writer {
                    active: loaded.active,
                }),
                closed: false,
                stuck: None,
            }),
            changed: Condvar::new(),
            merging: Mutex::new(None),
            tidying: Mutex::new(()),
            dropped: Mutex::new(None),
            copied: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            spare_missing: AtomicBool::new(has_spare.ok() != Some(tuning.spare)),
            files,
            gate,
            tuning,
        };
        if write {
            // 上次合并到一半留下的旧的。删不掉的以后再试。
            let _ = engine.tidy();
            engine.make_spare();
        }
        Ok(engine)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// 读出一个 object 的内容。不核对内容的校验和，记录的开头坏了也照样给出内容：上层本来就要核对，对得上
    /// 就能用，对不上就当作这份副本坏了，从别处补回来。只有设备真的读不出来才报错。
    fn get(&self, id: ObjectId, from_device: bool) -> Result<Vec<u8>, StorageError> {
        let mut last = None;
        // 查到之后、打开之前，合并可能把它搬走了：再查一次。旧的正在删时，Windows 上是拒绝打开。
        for _ in 0..5 {
            let (place, name, synced) = {
                let s = self.lock();
                let Some(p) = s.index.objects.get(&id) else {
                    return Err(s.missing());
                };
                let segment = &s.index.segments[&p.slot];
                (*p, segment.path(), segment.len)
            };
            let file = match self.files.open(&name, false) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound || self.files.is_passing(&e) => {
                    last = Some((name, e));
                    continue;
                }
                Err(e) => return Err(classify(&e)),
            };
            let at = u64::from(place.at) * UNIT;
            let mut data = vec![0; UNIT as usize + place.len as usize];
            if from_device {
                self.skip_cache(&*file, place.slot, at, at + data.len() as u64, synced);
            }
            let bad = |why: String| StorageError::Transient(format!("{name} 第 {at} 字节处{why}"));
            let read = read_up_to(&*file, &mut data, at).map_err(|e| match classify(&e) {
                StorageError::Transient(_) => bad(format!("读不出来：{e}")),
                e => e,
            })?;
            data.truncate(read);
            data.drain(..read.min(UNIT as usize));
            return Ok(data);
        }
        let (name, e) = last.expect("没有打开过");
        Err(match e.kind() {
            std::io::ErrorKind::NotFound => StorageError::Transient(format!("{name} 不见了")),
            _ => classify(&e),
        })
    }

    /// 之后读 `from` 到 `to` 来自设备。一次多去掉一段：接着读后面的时候不再去掉，不然预读进来的都白读，
    /// 机械硬盘每读一个都要等一圈。同一处再读一次时重新去掉。
    ///
    /// `synced`：文件里到这里为止都落过盘。之后的不能算去掉了：正要写进去的还在缓存里。
    fn skip_cache(&self, file: &dyn SegmentFile, slot: u32, from: u64, to: u64, synced: u64) {
        const AHEAD: u64 = 8 << 20;
        const LASTS: Duration = Duration::from_secs(30);
        let mut dropped = self.dropped.lock().unwrap();
        match &mut *dropped {
            Some(d)
                if d.slot == slot
                    && (d.from..=d.to).contains(&from)
                    && to <= d.to
                    && d.at.elapsed() < LASTS =>
            {
                d.from = to;
            }
            other => {
                let end = to.max((from + AHEAD).min(synced));
                // 有的系统上只管这一次打开的，下次要重新来。
                let all = file.skip_cache(from, end - from);
                *other = all.then(|| Dropped {
                    slot,
                    from: to,
                    to: end,
                    at: Instant::now(),
                });
            }
        }
    }

    /// 从系统的缓存里去掉一个 object。
    fn drop_cache(&self, id: ObjectId) -> bool {
        let (name, at, len) = {
            let s = self.lock();
            let Some(p) = s.index.objects.get(&id) else {
                return false;
            };
            let at = u64::from(p.at) * UNIT;
            (
                s.index.segments[&p.slot].path(),
                at,
                UNIT + u64::from(p.len),
            )
        };
        (self.files.open(&name, false)).is_ok_and(|f| f.skip_cache(at, len))
    }

    /// 段文件的序号和在里面的位置。
    fn position(&self, id: ObjectId) -> Option<u64> {
        let s = self.lock();
        let p = s.index.objects.get(&id)?;
        let number = s.index.segments[&p.slot].id.number;
        Some(number << 32 | u64::from(p.at))
    }

    /// 从索引里去掉，马上返回；删除记录随下一批落盘。返回要不要马上收拾：那个段文件整个用不着了。
    ///
    /// 没有它、又有设备读不出来的地方时报临时错误，和 [`Self::get`] 一样：说“不存在”的话，上层不再管它，
    /// 过后又读得出来时它就一直占着。
    fn delete(&self, id: ObjectId) -> Result<bool, StorageError> {
        let mut s = self.lock();
        if s.closed {
            return Err(StorageError::Unavailable);
        }
        if let (Some(why), true) = (&s.stuck, s.index.knows(&id)) {
            return Err(why.clone());
        }
        let Some(slot) = s.index.delete(id) else {
            return Err(s.missing());
        };
        let segment = &s.index.segments[&slot];
        let unused = segment.live == 0 && !segment.active && !segment.merging;
        Ok(unused || self.idle_active(segment))
    }

    /// 删掉了、还占着的字节数。没有删掉过什么、只有以前的目录之类的时是 0：不值得说。
    fn reclaimable(&self) -> u64 {
        let index = &self.lock().index;
        match index.holds_deleted() {
            true => index.reclaimable(),
            false => 0,
        }
    }

    /// 占好盘满时要让出来的空间。盘上不宽裕时不建，以后再试。
    fn make_spare(&self) {
        let want = self.tuning.spare;
        let roomy = |free| free >= want * 8 + self.tuning.margin;
        if !self.spare_missing.load(Ordering::Relaxed) || !self.files.free().is_ok_and(roomy) {
            return;
        }
        let name = spare();
        // 大小不对的是上次没有建完的。
        let _ = self.files.remove(&name);
        let made = self.files.create(&name).and_then(|f| {
            // 不写 0：有的文件系统会把它压没了。
            let mut noise = blake3::Hasher::new().finalize_xof();
            let mut part = vec![0; 1 << 20];
            let mut at = 0;
            while at < want {
                let n = (want - at).min(part.len() as u64) as usize;
                noise.fill(&mut part[..n]);
                write_all(&*f, &part[..n], at)?;
                at += n as u64;
            }
            f.sync()
        });
        match made {
            Ok(()) => self.spare_missing.store(false, Ordering::Relaxed),
            Err(_) => drop(self.files.remove(&name)),
        }
    }

    /// 删一次 `name`。名字还在也算出错。
    fn unlink_once(&self, name: &str) -> std::io::Result<()> {
        use std::io::ErrorKind::{NotFound, ResourceBusy};
        match self.files.remove(name) {
            Err(e) if e.kind() != NotFound => return Err(e),
            _ => {}
        }
        // 做成了，名字也可能还在；关上闸之后没有真的去删。
        match self.files.is_gone(name)? {
            true => Ok(()),
            false => Err(ResourceBusy.into()),
        }
    }

    /// 删掉 `name`；返回名字是不是真的没有了。别处还占着它时等一小会儿，还占着就返回假，以后再来。
    fn unlink(&self, name: &str) -> std::io::Result<bool> {
        let passing = |e: &std::io::Error| {
            e.kind() == std::io::ErrorKind::ResourceBusy || self.files.is_passing(e)
        };
        let pause = |d| self.files.pause(d);
        match super::sys::patiently_if(passing, pause, || self.unlink_once(name)) {
            Err(e) if passing(&e) => Ok(false),
            r => r.map(|()| true),
        }
    }

    /// 让出占着的空间；已经让出过时返回假。
    fn release_spare(&self) -> bool {
        let there = !self.spare_missing.swap(true, Ordering::Relaxed);
        there && self.unlink(&spare()).unwrap_or(false)
    }
}
