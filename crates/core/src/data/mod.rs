//! 数据层：保存和维护 blob。
//!
//! 当前是最小版本：写缓冲、`Flush` 切分成 object 写入存储位置并在一个事务里切换元数据、
//! 读时解析 slice 遮蔽、截断、删除，以及最小的回收。没有整理、副本调和、缓存，
//! 写入固定选第一个可用的存储位置。

mod backlog;
mod cache;
mod check;
mod checksum;
mod codec;
mod compact;
mod confirm;
mod copies;
mod error;
mod extents;
pub(crate) mod forecast;
mod inspect;
mod memory;
mod pending;
mod quarantine;
mod reconcile;
mod refind;
mod repair;
pub(crate) mod replica_stream;
mod resolve;
pub(crate) mod rewrite;
mod scratch;
mod survey;
mod undecodable;
mod unreadable;
mod verify;
mod waits;
mod writers;
mod writes;

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::clock::{Clock, Timestamp};
use crate::confirm_window::Recent;
use crate::keys::{KeyId, key_at};
use crate::meta::Meta;
use crate::placement::{
    CopyGroup, DesiredState, FallbackProvider, FixedFallback, FixedPolicy, LocationInfo, Locations,
    MinCopies, ObservedState, Policy, PolicyProvider, Selector, fallback_targets,
    needed_write_targets, needing_room, plan_beside, write_targets,
};
use crate::storage::{LocationId, ObjectId, ObjectStore, StorageError};
use crate::util::random16;

pub use cache::EvictReport;
pub use check::{CheckReport, HoldOutcome, LastCheck, PeriodicDue};
pub(crate) use checksum::Checksum;
pub use codec::Codec;
pub use compact::{CompactOutcome, CompactReport};
use copies::CopyError;
pub use error::DataError;
use extents::{Bytes, Extents};
pub use inspect::{
    BlobStructure, ClauseStatus, FallbackReason, MinCopiesStatus, ObjectDetail, PlacementStatus,
    QuarantinedReplica, Readable, ReplicaInfo, ReplicaLocation, SliceInfo, TileDetail, TileSummary,
};
pub use pending::{NOTHING_DELETED_WHILE_HELD, PendingDeletes};
pub use quarantine::{
    QuarantineDeleted, QuarantineList, QuarantineReason, QuarantineSelection, QuarantineTotals,
    QuarantinedAt, QuarantinedCopy, Refill,
};
pub use reconcile::ReconcileReport;
pub use reconcile::{full_reconcile_requested, request_full_reconcile};
pub use repair::{PAUSE_MIN_MISSING, PAUSE_MIN_PERCENT, RepairPause, ResumeReport, mass_loss};
use resolve::{SliceSpan, resolve};
pub use rewrite::RewriteReport;
pub use survey::{DrainBlockers, DrainWaits, Survey};
pub(crate) use survey::{occupancies, overview};
pub use undecodable::{Undecodable, undecodable_count};
pub use unreadable::Unconfirmed;
pub use verify::{
    ReplicaCheck, TileCheck, VerifyPhase, VerifyProblem, VerifyReport, VerifyRun, VerifyRuns,
};
pub use waits::{Batch, CHANGED, DropWaiting, DroppedReport, WaitKind, WaitingAt, Waits};
pub(crate) use writes::Written;
use writes::{Background, Committing, ObjectWrites, WriteJob};

/// blob 的 id：128 位随机数，由 [`DataLayer::create`] 生成。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlobId(pub [u8; 16]);

impl BlobId {
    /// 解析 32 个十六进制字符。
    pub fn parse(s: &str) -> Option<BlobId> {
        crate::util::parse_hex16(s).map(BlobId)
    }
}

impl fmt::Display for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in &self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BlobId({self})")
    }
}

/// 数据层的运行参数。创建文件系统时定死的 `tile_size` 不在这里，它存在元数据库里。
#[derive(Clone, Debug)]
pub struct Options {
    /// 写入时 object 的大小上限。
    pub max_object_size: u64,
    /// 待删除表里的登记，从登记起多久后才允许被回收（写入的租约）。
    pub lease: Duration,
    /// 不再被引用的 object，多久后才物理删除（给正在读的人留的宽限期）。
    pub gc_grace: Duration,
    /// 一个 tile 内的 slice 数达到这个值就值得整理。
    pub compact_slice_threshold: usize,
    /// 一个 tile 内被遮蔽或截掉的字节占比达到这个值就值得整理。
    pub compact_garbage_ratio: f64,
    /// 一个 blob 的脏缓冲达到这个字节数，写入的线程就把它刷出去；达到两倍而刷出又失败时拒绝写入。
    pub max_dirty_per_blob: u64,
    /// 所有 blob 的未提交数据总和超过这个字节数，写入的线程先刷出最大的缓冲、必要时等待。
    pub max_dirty_total: u64,
    /// 写入回报完成之后还在写的副本，数据留在内存里直到写完；这些数据的总量上限。
    /// 占满时新的写入只写达到保底份数必须的那几份，别的副本留给调和器。
    pub max_background_write_bytes: u64,
    /// 内存缓存（最近读过的 object 的内容）的总大小上限；0 是不留。
    pub memory_cache_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        // 初值，未实测。
        Self {
            max_object_size: 8 * 1024 * 1024,
            lease: Duration::from_secs(10 * 60),
            gc_grace: Duration::from_secs(5 * 60),
            compact_slice_threshold: 16,
            compact_garbage_ratio: 0.5,
            max_dirty_per_blob: 32 << 20,
            max_dirty_total: 256 << 20,
            max_background_write_bytes: 64 << 20,
            memory_cache_bytes: memory::default_limit(),
        }
    }
}

/// 刷出全部时一开始同时刷出几个 blob，最多加到几个，多久没有进展就加一个。初值，未实测。一个没有
/// 回应的存储位置里至多卡住它的并发上限那么多，再往后的排着队，判定离线之后马上失败、换地方写。
const FLUSH_THREADS: usize = 4;
const FLUSH_THREADS_MAX: usize = 64;
const FLUSH_STALL: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 2000 });
/// 刷出全部时两次看进展之间最多算过了这么久，见 [`DataLayer::flush_all`]。
const FLUSH_LOOK_MAX: Duration = Duration::from_millis(20);

/// 这么大的几段才同时压：小的起线程不值得。
const PACK_TOGETHER_FROM: usize = 1 << 20;

/// 测试挂钩的类型。
#[cfg(test)]
pub(crate) type TestHook = Box<dyn Fn(&DataLayer) + Send>;

struct BlobState {
    /// 包含尚未提交的写入的长度。
    length: u64,
    /// 接收新的写入。
    dirty: Extents,
    /// 正在刷出、尚未提交的数据。
    flushing: Option<Arc<Extents>>,
    /// 已被 `delete` 删除。持有旧句柄、刚拿到锁的调用据此返回“不存在”。
    deleted: bool,
    /// 已经计入全局未提交总量的字节数（脏缓冲加刷出中缓冲）。
    accounted: u64,
}

/// 一个 blob 在内存里的全部状态。
///
/// 加锁顺序：`gate`，然后 `state`，然后刚写好的 object 的写状态（见 `writes`），然后元数据库；
/// 不能反过来。
struct Blob {
    state: Mutex<BlobState>,
    /// 串行化同一个 blob 的刷出和截断：后一个要等前一个提交完成。
    /// 刷出的物理写入在持有 `gate`、不持有 `state` 时进行，所以不会挡住新的写入。
    gate: Mutex<()>,
}

pub struct DataLayer {
    meta: Arc<Meta>,
    stores: std::sync::RwLock<Vec<(LocationId, Arc<dyn ObjectStore>)>>,
    policy: Arc<dyn PolicyProvider>,
    /// 备用存储位置的设置（文件系统级，不属于策略）。
    fallback: Arc<dyn FallbackProvider>,
    view: Arc<dyn Locations>,
    clock: Arc<dyn Clock>,
    /// 这个实例是什么时候建的：之前核对过的，盘可能已经换过。
    started: Timestamp,
    tile_size: u64,
    options: Options,
    blobs: Mutex<HashMap<BlobId, Arc<Blob>>>,
    /// 见 [`DataLayer::flush_progress`]。
    flush_progress: AtomicU64,
    /// 刷出全部时多久没有进展就加一个线程，平时是 [`FLUSH_STALL`]。
    pub(crate) flush_stall: Duration,
    /// 正在帮忙压缩的线程数（见 [`DataLayer::pack`]）。
    packing: Mutex<usize>,
    /// 所有 blob 里未提交的数据总字节数；减少时通知等待的写入者。
    dirty_total: Mutex<u64>,
    dirty_drained: std::sync::Condvar,
    /// 最近从缓存副本读取的时间，批量写进元数据库续期。
    touches: Mutex<HashMap<(ObjectId, LocationId), crate::clock::Timestamp>>,
    /// 副本最后一次从设备上读出来、通过核对的时间，批量写进元数据库（`replica.verified_at`）；之后读出
    /// 来有问题的马上清空。
    pub(crate) verified: confirm::Verified,
    /// 为确认读过、没有读出好的内容的副本，一段时间里不再为确认去读（见 `unreadable` 模块）。
    pub(crate) unreadable: Mutex<unreadable::Unreadable>,
    /// 发现的解不开的 object（见 `undecodable` 模块）。
    undecodable: Mutex<undecodable::Noted>,
    /// 已经看过、现在淘汰不了的缓存副本（见 `backlog` 模块）。
    backlog: Arc<Mutex<backlog::Backlog>>,
    /// 最近读过的 object 的内容，只给用户的读取用。
    memory: memory::MemoryCache,
    /// 等待建读缓存的 object（有上限，去重）。
    cache_jobs: Mutex<cache::Jobs>,
    /// 读取时读到损坏的副本的 object，等常驻进程的维护循环核对（有上限，去重，只在内存里）。
    pub(crate) suspects: Mutex<BTreeSet<ObjectId>>,
    /// 修复（核对之后下结论、照常修复）一次只做一个：它们都按暂停的状态决定隔离还是暂缓，
    /// 又会改暂停的状态。检查、照常修复和读到损坏之后的核对在任务登记处里已经互斥，检查
    /// 单个文件不在那里，靠这把锁和它们错开。
    repair_lock: Mutex<()>,
    /// 写入回报之后还在后台写的副本。
    background: Arc<Background>,
    /// 策略变了、要重新规划的 blob（[`DataLayer::invalidate`]），等常驻进程的维护循环调和。
    /// 只在内存里；进程退出前没调和的用 [`DataLayer::persist_invalidated`] 改记成全量调和的请求。
    invalidated: Mutex<reconcile::Invalidated>,
    /// 测试挂钩：整理写完新 object、提交之前调用，用来制造并发的改动。
    #[cfg(test)]
    pub(crate) after_compact_upload: Mutex<Option<TestHook>>,
    /// 测试挂钩：确认剩下的副本完好之后、删记录之前调用。
    #[cfg(test)]
    pub(crate) after_confirm: Mutex<Option<TestHook>>,
    /// 测试挂钩：重写一份副本的各步之后调用（见 `rewrite`）。
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub(crate) after_rewrite_step: Mutex<Option<Box<dyn Fn(&DataLayer, u8) + Send>>>,
}

fn ts(t: crate::clock::Timestamp) -> i64 {
    t.0 as i64
}

impl DataLayer {
    /// `meta` 里必须已经写入 `tile_size`。`stores` 是可用的存储位置，写入按顺序选第一个可写的。
    pub fn new(
        meta: Arc<Meta>,
        stores: Vec<(LocationId, Arc<dyn ObjectStore>)>,
        clock: Arc<dyn Clock>,
        options: Options,
    ) -> Result<Self, DataError> {
        let tile_size = meta
            .tile_size()?
            .ok_or_else(|| DataError::Meta("元数据库还没有初始化 tile_size".into()))?;
        if tile_size == 0 || options.max_object_size == 0 {
            return Err(DataError::Meta(
                "tile_size 和 max_object_size 必须大于零".into(),
            ));
        }
        let view: Arc<dyn Locations> =
            Arc::new(AllOnline(stores.iter().map(|(id, _)| *id).collect()));
        Ok(Self {
            meta,
            stores: std::sync::RwLock::new(stores),
            policy: Arc::new(FixedPolicy(Policy::single_copy_anywhere())),
            fallback: Arc::new(FixedFallback(None)),
            view,
            started: clock.now(),
            clock,
            tile_size,
            memory: memory::MemoryCache::new(options.memory_cache_bytes),
            options,
            blobs: Mutex::default(),
            flush_progress: AtomicU64::new(0),
            flush_stall: FLUSH_STALL,
            packing: Mutex::new(0),
            dirty_total: Mutex::new(0),
            dirty_drained: std::sync::Condvar::new(),
            touches: Mutex::default(),
            verified: confirm::Verified::default(),
            unreadable: Mutex::default(),
            undecodable: Mutex::default(),
            backlog: Arc::default(),
            cache_jobs: Mutex::default(),
            suspects: Mutex::default(),
            repair_lock: Mutex::default(),
            background: Arc::default(),
            invalidated: Mutex::default(),
            #[cfg(test)]
            after_compact_upload: Mutex::new(None),
            #[cfg(test)]
            after_confirm: Mutex::new(None),
            #[cfg(test)]
            after_rewrite_step: Mutex::new(None),
        })
    }

    /// 换掉策略提供方（默认是“一份、任意存储位置、写完才回报”）。
    pub fn with_policy(mut self, policy: Arc<dyn PolicyProvider>) -> Self {
        self.policy = policy;
        self
    }

    /// 换掉备用存储位置的设置（默认不用）。
    pub fn with_fallback(mut self, fallback: Arc<dyn FallbackProvider>) -> Self {
        self.fallback = fallback;
        self
    }

    /// 现在设置的备用存储位置；没有设置时 `None`。没有条件的选择器按没有设置算。
    pub(crate) fn fallback_selector(&self) -> Option<Selector> {
        self.fallback.fallback_locations().filter(|s| !s.is_any())
    }

    /// 换掉存储位置视图（默认是所有已接入的存储位置，全部启用、在线、没有标签）。
    /// 数据层现在看到的各存储位置（名称、标签、状态、空间）。
    pub fn location_view(&self) -> Vec<LocationInfo> {
        self.view.locations()
    }

    pub fn with_locations(mut self, view: Arc<dyn Locations>) -> Self {
        self.view = view;
        self
    }

    pub fn tile_size(&self) -> u64 {
        self.tile_size
    }

    /// 数据层的时钟现在的时间（毫秒）。
    pub(crate) fn now_ms(&self) -> u64 {
        self.clock.now().0
    }

    /// 元数据库：同一个库里别的模块（后台任务、定期检查的设置）要用。
    pub(crate) fn meta(&self) -> &Arc<Meta> {
        &self.meta
    }

    // ---- blob 的生命周期 ----

    pub fn create(&self) -> Result<BlobId, DataError> {
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let id = self.create_in(&tx)?;
            tx.commit()?;
            Ok(id)
        })
    }

    /// 在调用方的事务里创建 blob，让上层把 blob 和引用它的记录放进同一次提交。
    pub fn create_in(&self, tx: &Transaction<'_>) -> Result<BlobId, DataError> {
        let id = BlobId(random16());
        tx.execute(
            "INSERT INTO blob(blob_id, length, created_at) VALUES(?1, 0, ?2)",
            params![id.0.as_slice(), ts(self.clock.now())],
        )?;
        Ok(id)
    }

    pub fn list(&self) -> Result<Vec<BlobId>, DataError> {
        self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT blob_id FROM blob WHERE delete_started_at IS NULL ORDER BY blob_id",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(BlobId(to16(row?)?));
            }
            Ok(out)
        })
    }

    /// 报告给使用方（挂载的 `df`、状态页）的总空间和可用空间，整个文件系统一种口径：
    ///
    /// - 只算现在能接收新数据的存储位置：启用、在线、已接入。只读、下线、排空中、离线的总空间
    ///   和可用空间都不算；还没有查到过、给不出数值的也不算。
    /// - 用最近一次查到的空间，不现查：一个存储位置没有回应时，看空间的人不跟着卡住。
    /// - 可用空间扣掉保留空间，不低于 0；触到保留空间的存储位置的总空间照算，可用空间是 0。
    /// - 不按份数折算：写一份要占几份的空间，由使用方自己理解。
    /// - 同一个底层文件系统上的几个存储位置（驱动给出相同的标识）只算一次：总空间和可用空间
    ///   取那个文件系统的，扣掉其中最小的保留空间（数据经保留空间最小的那个还能放进去）。
    pub fn capacity(&self) -> (u64, u64) {
        // 文件系统的标识（给不出的按存储位置算）→（总空间，可用空间，最小的保留空间）
        let mut seen: BTreeMap<Result<u64, LocationId>, (u64, u64, u64)> = BTreeMap::new();
        for l in self.view.locations() {
            if l.desired != DesiredState::Enabled || l.observed != ObservedState::Online {
                continue;
            }
            let Some(store) = self.store(l.id) else {
                continue;
            };
            let st = store.recorded_stat();
            let (Some(total), Some(free)) = (st.total, st.free) else {
                continue;
            };
            let key = st.filesystem.ok_or(l.id);
            let e = seen.entry(key).or_insert((total, free, l.reserve));
            // 各自记着的数不是同一时刻查的，取较小的。
            e.1 = e.1.min(free);
            e.2 = e.2.min(l.reserve);
        }
        seen.values()
            .fold((0u64, 0u64), |(t, f), (total, free, reserve)| {
                (
                    t.saturating_add(*total),
                    f.saturating_add(free.saturating_sub(*reserve)),
                )
            })
    }

    /// 刷出所有有未提交数据的 blob，返回失败的个数。卸载或退出之前调用。
    ///
    /// 几个 blob 同时刷出。有的卡在没有回应的存储位置里时不耽误别的：一会儿没有任何进展（没有
    /// 一份副本写完），就再加一个线程去刷还没轮到的，最多加到 [`FLUSH_THREADS_MAX`] 个。多出的线程不多占
    /// 内存：要写的数据和文件的缓冲共用，回报之后还要留着的那些有总的上限。
    pub fn flush_all(&self) -> usize {
        let queue = Mutex::new(self.unsaved().into_iter().map(|(id, _)| id));
        let failed = AtomicUsize::new(0);
        let work = || {
            loop {
                let Some(id) = queue.lock().unwrap().next() else {
                    return;
                };
                self.flush_progress.fetch_add(1, Ordering::Relaxed);
                if !matches!(self.flush(id), Ok(()) | Err(DataError::BlobNotFound)) {
                    failed.fetch_add(1, Ordering::Relaxed);
                }
                self.flush_progress.fetch_add(1, Ordering::Relaxed);
            }
        };
        let waiting = || queue.lock().unwrap().len();
        std::thread::scope(|s| {
            let start = || std::thread::Builder::new().spawn_scoped(s, work);
            let mut threads: Vec<_> = (0..waiting().min(FLUSH_THREADS))
                .map_while(|_| start().ok())
                .collect();
            if threads.is_empty() {
                // 一个线程也起不来：就在这里做。
                return work();
            }
            // 多久没有进展，按看的次数累计：机器忙得连这个线程都轮不上、或者整台机器停了一会儿时，别的
            // 线程多半也没轮上，那段时间不算存储位置没有回应。
            let mut idle = Duration::ZERO;
            let mut seen = (self.flush_progress(), Instant::now());
            while !threads.iter().all(|t| t.is_finished()) {
                std::thread::sleep(Duration::from_millis(2));
                let now = (self.flush_progress(), Instant::now());
                idle += (now.1 - seen.1).min(FLUSH_LOOK_MAX);
                if now.0 != seen.0 {
                    idle = Duration::ZERO;
                } else if idle >= self.flush_stall
                    && waiting() > 0
                    && threads.len() < FLUSH_THREADS_MAX
                {
                    threads.extend(start());
                    idle = Duration::ZERO;
                }
                seen = now;
            }
        });
        failed.into_inner()
    }

    /// 刷出全部的进展：[`flush_all`](Self::flush_all) 开始刷出和刷完了多少次，加上写完了多少份副本
    /// （大文件要写很多份才刷完一次）。在变就是还有进展，停止时靠它看出剩下的是不是都卡住了。
    pub fn flush_progress(&self) -> u64 {
        self.flush_progress.load(Ordering::Relaxed) + self.background.finished()
    }

    /// 正在刷出的 blob 有几个。
    #[cfg(test)]
    pub(crate) fn flushing(&self) -> usize {
        let blobs = self.blobs.lock().unwrap();
        let busy = |b: &&Arc<Blob>| b.state.lock().unwrap().flushing.is_some();
        blobs.values().filter(busy).count()
    }

    /// 还没写到存储位置上的 blob，和各自没写的字节数，按 id 排。
    pub fn unsaved(&self) -> Vec<(BlobId, u64)> {
        let all: Vec<(BlobId, Arc<Blob>)> = {
            let blobs = self.blobs.lock().unwrap();
            blobs.iter().map(|(id, b)| (*id, b.clone())).collect()
        };
        let mut left: Vec<(BlobId, u64)> = all
            .into_iter()
            .map(|(id, b)| (id, b.state.lock().unwrap().accounted))
            .filter(|(_, n)| *n > 0)
            .collect();
        left.sort();
        left
    }

    /// 删除 blob。之后对它的所有调用返回“不存在”；重复删除返回“不存在”。
    ///
    /// 不等进行中的刷出：丢弃缓冲、标记为已删除后立刻返回；进行中的刷出在提交时
    /// 发现 blob 已不存在而放弃，它写下的 object 由登记到期后回收。
    pub fn delete(&self, id: BlobId) -> Result<(), DataError> {
        let blob = self.blob(id)?;
        {
            let mut st = blob.state.lock().unwrap();
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            st.deleted = true;
            st.dirty.clear();
            st.flushing = None;
            self.account(&mut st);
        }
        let now = self.clock.now();
        let grace = self.options.gc_grace;
        let result = self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let candidates = object_ids(&tx, id)?;
            tx.execute(
                "DELETE FROM slice WHERE blob_id=?1",
                params![id.0.as_slice()],
            )?;
            tx.execute(
                "DELETE FROM tile_state WHERE blob_id=?1",
                params![id.0.as_slice()],
            )?;
            tx.execute(
                "DELETE FROM blob WHERE blob_id=?1",
                params![id.0.as_slice()],
            )?;
            release_unreferenced(&tx, &candidates, ts(now.plus(grace)))?;
            tx.commit()?;
            Ok(())
        });
        // 无论成败都丢掉内存状态：成功则 blob 不复存在，失败则下次访问从元数据库重新加载
        // （没刷出的写入丢失）。
        self.blobs.lock().unwrap().remove(&id);
        result
    }

    // ---- 读写 ----

    pub fn length(&self, id: BlobId) -> Result<u64, DataError> {
        let blob = self.blob(id)?;
        let st = blob.state.lock().unwrap();
        if st.deleted {
            return Err(DataError::BlobNotFound);
        }
        Ok(st.length)
    }

    pub fn write_at(&self, id: BlobId, offset: u64, data: &[u8]) -> Result<(), DataError> {
        self.admit(id)?;
        {
            let blob = self.blob(id)?;
            let mut st = blob.state.lock().unwrap();
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            // 没有内容的写什么也不改，长度也不变。
            if data.is_empty() {
                return Ok(());
            }
            st.dirty.write(offset, data);
            st.length = st.length.max(offset + data.len() as u64);
            self.account(&mut st);
        }
        self.relieve(id)
    }

    /// 当前所有 blob 里还没提交的数据总字节数。
    pub fn dirty_bytes(&self) -> u64 {
        *self.dirty_total.lock().unwrap()
    }

    /// 把这个 blob 当前的未提交字节数记进全局总量。调用时持有它的状态锁。
    fn account(&self, st: &mut BlobState) {
        let now = st.dirty.bytes() + st.flushing.as_ref().map_or(0, |f| f.bytes());
        let mut total = self.dirty_total.lock().unwrap();
        *total = *total - st.accounted + now;
        let shrank = now < st.accounted;
        st.accounted = now;
        drop(total);
        if shrank {
            self.dirty_drained.notify_all();
        }
    }

    /// 写入之前：这个 blob 的脏缓冲已经超过硬上限（软上限的两倍）说明刷出一直没成功，
    /// 再试一次，仍然超限就拒绝写入，避免内存无限增长。
    fn admit(&self, id: BlobId) -> Result<(), DataError> {
        let hard = self.options.max_dirty_per_blob.saturating_mul(2);
        let over = |b: &Blob| b.state.lock().unwrap().dirty.bytes() >= hard;
        let blob = self.blob(id)?;
        if over(&blob) {
            let _ = self.flush(id);
            if over(&blob) {
                return Err(DataError::BufferFull);
            }
        }
        Ok(())
    }

    /// 写入之后：这个 blob 的缓冲达到软上限就刷出；全局总量超限就先刷出最大的缓冲，
    /// 还不够就等其他线程的刷出完成。刷出失败不让这次写入失败（数据还在缓冲里），
    /// 由 `admit` 在缓冲继续增长到硬上限时拒绝。
    fn relieve(&self, id: BlobId) -> Result<(), DataError> {
        let blob = self.blob(id)?;
        if blob.state.lock().unwrap().dirty.bytes() >= self.options.max_dirty_per_blob {
            let _ = self.flush(id);
        }
        let limit = self.options.max_dirty_total;
        let mut flush_failed = false;
        for _ in 0..8 {
            if self.dirty_bytes() <= limit {
                return Ok(());
            }
            match self.largest_dirty() {
                Some(big) => {
                    if self.flush(big).is_err() {
                        flush_failed = true;
                        break;
                    }
                }
                None => break,
            }
        }
        let mut total = self.dirty_total.lock().unwrap();
        // 刷出失败时等也没有用，不拖慢写入；否则剩下的是别的线程正在刷出的数据，等它们提交。
        if !flush_failed {
            total = self
                .dirty_drained
                .wait_timeout_while(total, Duration::from_secs(5), |t| *t > limit)
                .unwrap()
                .0;
        }
        if *total > limit.saturating_mul(2) {
            return Err(DataError::BufferFull);
        }
        Ok(())
    }

    /// 脏缓冲（不含刷出中的）最大的 blob。
    fn largest_dirty(&self) -> Option<BlobId> {
        let all: Vec<(BlobId, Arc<Blob>)> = self
            .blobs
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        all.into_iter()
            .map(|(id, b)| (b.state.lock().unwrap().dirty.bytes(), id))
            .filter(|(n, _)| *n > 0)
            .max()
            .map(|(_, id)| id)
    }

    /// 读 `[offset, offset+len)`，超出 blob 长度的部分不返回；起点不小于长度时返回空。
    ///
    /// 先在锁内取得一个一致的视图（slice 列表和缓冲里相关部分的拷贝），再释放锁去读
    /// object，所以读不会挡住写，也不会挡住刷出。
    ///
    /// 读的途中有的 object 被整理或改写换掉、又已经删除了（正常要过了宽限期，现在就删时马上）：按现在的
    /// 切片重读一次。
    pub fn read_at(&self, id: BlobId, offset: u64, len: u64) -> Result<Vec<u8>, DataError> {
        match self.read_once(id, offset, len) {
            Err(DataError::ObjectUnavailable(o)) if !self.object_in_use(o)? => {
                self.read_once(id, offset, len)
            }
            r => r,
        }
    }

    /// 还有没有切片引用这个 object。
    fn object_in_use(&self, o: ObjectId) -> Result<bool, DataError> {
        self.meta.read(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM slice WHERE object_id=?1)",
                params![o.0.as_slice()],
                |r| r.get(0),
            )?)
        })
    }

    fn read_once(&self, id: BlobId, offset: u64, len: u64) -> Result<Vec<u8>, DataError> {
        let blob = self.blob(id)?;
        let (end, slices, flushing, dirty) = {
            let st = blob.state.lock().unwrap();
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            if offset >= st.length || len == 0 {
                return Ok(Vec::new());
            }
            let end = st.length.min(offset.saturating_add(len));
            let slices = self.load_slices(id, offset, end)?;
            let flushing = st.flushing.as_ref().map(|f| f.clip(offset, end));
            (end, slices, flushing, st.dirty.clip(offset, end))
        };
        let mut out = vec![0u8; (end - offset) as usize];
        let spans: Vec<SliceSpan> = slices.iter().map(SliceRow::span).collect();
        let mut fetched: HashMap<ObjectId, memory::Content> = HashMap::new();
        let mut all_remembered = true;
        for seg in resolve(&spans, offset, end) {
            let s = &slices[seg.slice];
            let from = seg.object_offset as usize;
            let to = from + seg.len as usize;
            let data = match fetched.entry(s.object_id) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    let (data, remembered) = self.object_content(s, to as u64)?;
                    all_remembered &= remembered;
                    e.insert(data)
                }
            };
            let dst = (seg.start - offset) as usize;
            out[dst..dst + seg.len as usize].copy_from_slice(&data[from..to]);
        }
        // 读到的 object 如果在读缓存要求的存储位置上还没有副本，排队建缓存（不阻塞这次读）。
        // 都在内存里的，取的时候已经排过了。
        if !all_remembered {
            self.queue_read_cache(id, &slices);
        }
        // 刷出中缓冲在下，脏缓冲在上。
        if let Some(f) = flushing {
            f.overlay(offset, &mut out);
        }
        dirty.overlay(offset, &mut out);
        Ok(out)
    }

    /// 缩小：丢弃超出的数据；扩大：只增加长度，新增部分读为零。
    /// 要等进行中的刷出提交之后才执行。
    pub fn truncate(&self, id: BlobId, new_len: u64) -> Result<(), DataError> {
        let blob = self.blob(id)?;
        let _gate = blob.gate.lock().unwrap();
        // 元数据库的修改和内存状态的修改在同一段持锁区间里完成，
        // 读者取视图时要么看到修改前，要么看到修改后。
        let mut st = blob.state.lock().unwrap();
        if st.deleted {
            return Err(DataError::BlobNotFound);
        }
        let now = self.clock.now();
        let grace = self.options.gc_grace;
        let tile_size = self.tile_size;
        self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let cut: Vec<(i64, ObjectId, u64, u64)> = {
                let mut stmt = tx.prepare(
                    "SELECT rowid, object_id, blob_offset, length FROM slice
                     WHERE blob_id=?1 AND blob_offset + length > ?2",
                )?;
                let rows = stmt.query_map(params![id.0.as_slice(), new_len as i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?;
                let mut v = Vec::new();
                for row in rows {
                    let (rowid, oid, off, len) = row?;
                    v.push((rowid, ObjectId(to16(oid)?), off as u64, len as u64));
                }
                v
            };
            let mut candidates = Vec::new();
            let mut touched = BTreeSet::new();
            for (rowid, oid, off, _len) in cut {
                if off >= new_len {
                    tx.execute("DELETE FROM slice WHERE rowid=?1", params![rowid])?;
                } else {
                    tx.execute(
                        "UPDATE slice SET length=?1 WHERE rowid=?2",
                        params![(new_len - off) as i64, rowid],
                    )?;
                }
                touched.insert(off / tile_size);
                bump_tile(&tx, id, off / tile_size, ts(now))?;
                candidates.push(oid);
            }
            for tile in touched {
                recompute_live_bytes(&tx, id, tile, tile_size)?;
            }
            tx.execute(
                "UPDATE blob SET length=?1 WHERE blob_id=?2",
                params![new_len as i64, id.0.as_slice()],
            )?;
            release_unreferenced(&tx, &candidates, ts(now.plus(grace)))?;
            tx.commit()?;
            Ok(())
        })?;
        st.dirty.truncate(new_len);
        st.length = new_len;
        self.account(&mut st);
        Ok(())
    }

    /// 把缓冲里的写入落到存储位置，并在一个事务里切换元数据。
    ///
    /// 返回成功时，每个 object 写成的副本都已达到保底份数；写策略同时发起的其余副本可能
    /// 还在后台写（见 [`wait_background_writes`](Self::wait_background_writes)）。
    ///
    /// 同一个 blob 的刷出串行执行。物理写入期间不持有 blob 的状态锁，新的写入进入新的
    /// 脏缓冲。失败时数据退回脏缓冲（在新写入之下），可以重试；已经写入存储位置的
    /// object 由待删除表里的登记兜底回收。
    pub fn flush(&self, id: BlobId) -> Result<(), DataError> {
        self.flush_with(id, None).map(|_| ())
    }

    /// 同 [`flush`](Self::flush)，并让 `extra` 与切换元数据在同一次提交里执行，省一次落盘。
    /// 没有要刷出的数据时 `extra` 单独在一个事务里执行。返回 `extra` 是否已执行。
    pub fn flush_with(&self, id: BlobId, extra: Option<&CommitHook>) -> Result<bool, DataError> {
        let blob = self.blob(id)?;
        let _gate = blob.gate.lock().unwrap();
        let (taken, length) = {
            let mut st = blob.state.lock().unwrap();
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            if st.dirty.is_empty() {
                drop(st);
                if let Some(f) = extra {
                    self.meta.with(|c| {
                        let tx = c.transaction()?;
                        f(&tx)?;
                        tx.commit()?;
                        Ok(())
                    })?;
                    return Ok(true);
                }
                return Ok(false);
            }
            let taken = Arc::new(std::mem::take(&mut st.dirty));
            st.flushing = Some(taken.clone());
            (taken, st.length)
        };
        match self.flush_taken(id, &taken, length, extra) {
            Ok(touched) => {
                {
                    let mut st = blob.state.lock().unwrap();
                    st.flushing = None;
                    self.account(&mut st);
                }
                // 刷出之后 slice 堆积的 tile 马上整理（这是刷出串行位置里的同步整理）；
                // 整理失败不影响这次刷出，留给之后的维护。
                for tile in touched {
                    let _ = self.compact_after_flush(id, tile);
                }
                Ok(extra.is_some())
            }
            Err(e) => {
                let mut st = blob.state.lock().unwrap();
                st.flushing = None;
                if !st.deleted {
                    // 退回：刷出的数据在下，期间新写的在上。
                    let mut merged = (*taken).clone();
                    for (start, data) in st.dirty.iter() {
                        merged.write(start, data);
                    }
                    st.dirty = merged;
                }
                self.account(&mut st);
                Err(e)
            }
        }
    }

    /// 写出 object 并提交，返回被改动的 tile。
    fn flush_taken(
        &self,
        id: BlobId,
        taken: &Extents,
        length: u64,
        extra: Option<&CommitHook>,
    ) -> Result<BTreeSet<u64>, DataError> {
        let mut chunks = Vec::new();
        for (start, data) in taken.iter_shared() {
            chunks.extend(self.split(start, &data));
        }
        let compress = self.compressing()?;
        let mut uploaded = self.upload_all(id, &chunks, compress, Purpose::Write)?;
        loop {
            let short = match self.commit_flush(id, &uploaded, length, extra)? {
                Ok(touched) => return Ok(touched),
                Err(short) => short,
            };
            // 写的期间移除了存储位置，这几个 object 剩下的副本不够保底份数：只重写它们。移除了的
            // 不会再被选中（见 `register_writes`），所以重写的次数不超过存储位置的个数。
            for i in short {
                let (start, chunk) = &chunks[i];
                let packed = self.pack(&[chunk], compress).remove(0);
                uploaded[i] = self.upload(id, *start, packed, Purpose::Write)?;
            }
        }
    }

    /// 在一个事务里把刷出写好的 object 切换成 blob 的内容，返回被改动的 tile。有 object 写到的
    /// 存储位置移除了、剩下的副本不够保底份数时什么都不提交，返回是第几个。
    fn commit_flush(
        &self,
        id: BlobId,
        uploaded: &[Uploaded],
        length: u64,
        extra: Option<&CommitHook>,
    ) -> Result<Result<BTreeSet<u64>, Vec<usize>>, DataError> {
        let now = self.clock.now();
        let tile_size = self.tile_size;
        let mut touched = BTreeSet::new();
        // 提交期间结束的后台写要等提交有了结果才知道怎么记。
        let committing = Committing::begin(uploaded.iter().map(|u| &*u.writes));
        let result = self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let mut kept = Vec::new();
            let mut short = Vec::new();
            for (i, u) in uploaded.iter().enumerate() {
                kept.push(still_recordable(&tx, committing.written(i))?);
                if !u.enough(&kept[i]) {
                    short.push(i);
                }
            }
            if !short.is_empty() {
                return Ok(Err(short));
            }
            for (u, written) in uploaded.iter().zip(&kept) {
                let size = u.len as i64;
                commit_object(&tx, u, written)?;
                let tile = u.blob_offset / tile_size;
                let seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(seq), 0) + 1 FROM slice WHERE blob_id=?1 AND tile_idx=?2",
                    params![id.0.as_slice(), tile as i64],
                    |r| r.get(0),
                )?;
                tx.execute(
                    "INSERT INTO slice(blob_id, tile_idx, blob_offset, length, object_id, object_offset, seq)
                     VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6)",
                    params![
                        id.0.as_slice(),
                        tile as i64,
                        u.blob_offset as i64,
                        size,
                        u.object_id.0.as_slice(),
                        seq
                    ],
                )?;
                bump_tile(&tx, id, tile, ts(now))?;
                touched.insert(tile);
            }
            for tile in &touched {
                recompute_live_bytes(&tx, id, *tile, tile_size)?;
            }
            tx.execute(
                "UPDATE blob SET length=?1 WHERE blob_id=?2",
                params![length as i64, id.0.as_slice()],
            )?;
            if let Some(f) = extra {
                f(&tx)?;
            }
            tx.commit()?;
            Ok(Ok(()))
        });
        if let Ok(Err(short)) = result {
            // 别的 object 之后还要提交。
            committing.undecided();
            return Ok(Err(short));
        }
        committing.finish(result.is_ok());
        result.map(|r| r.map(|()| touched))
    }

    // ---- 回收 ----

    /// 待删除表里的记录数：到期和没到期的都算。
    pub fn pending_delete_count(&self) -> Result<u64, DataError> {
        self.meta.with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM gc_queue", [], |r| r.get::<_, i64>(0))? as u64)
        })
    }

    /// 物理删除待删除表里已到期的 object，返回删除的个数，先到期的先删。
    /// 先认领再删除；删除失败则保留已认领的记录，下次继续。
    ///
    /// 认领时记录必须还在、还是到期的：列出到期记录之后，写入可能已经提交（登记被撤销，
    /// 文件成了副本），复制可能沿用了这条登记并延长了期限。这时文件有主，不能删。
    ///
    /// 认领之前还要复核副本表：这个存储位置上记着这个 object 的副本（不管什么状态）时，
    /// 文件是那条副本记录的，丢弃待删除记录，不删文件。还要看代替它的那份真的在
    /// （见 [`DataLayer::still_needed`]）。
    pub fn reclaim(&self) -> Result<usize, DataError> {
        Ok(self.reclaim_with(&mut |_, _| true)?.removed)
    }

    /// 同 [`DataLayer::reclaim`]，每处理一条到期记录之前调用 `progress(已处理的条数, 总数)`；
    /// 它返回假就取消。取消在两条记录之间生效，认领、删除文件、删除记录不会做到一半就停；
    /// 没处理的记录留在待删除表里，下次照常处理。
    pub fn reclaim_with(
        &self,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<ReclaimReport, DataError> {
        // 恢复保护期间一个文件也不删：记录留着，解除之后照常回收。
        if self.recovery_hold()?.is_some() {
            return Ok(ReclaimReport {
                held: true,
                ..Default::default()
            });
        }
        let now = ts(self.clock.now());
        let due: Vec<(ObjectId, LocationId, KeyId)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT object_id, location_id, key_id FROM gc_queue WHERE due_at <= ?1
                 ORDER BY due_at, object_id, location_id, key_id",
            )?;
            // 还没有查过的存储位置上一个文件也不删：记录说多余的那份可能是最后一份好的。
            let unread: BTreeSet<LocationId> = crate::unchecked::all_in(c)?
                .into_iter()
                .filter(|u| u.read_at_ms.is_none())
                .map(|u| u.location)
                .collect();
            let rows = stmt.query_map(params![now], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    key_at(r, 2)?,
                ))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (o, l, k) = row?;
                let l = LocationId(to16(l)?);
                if !unread.contains(&l) {
                    v.push((ObjectId(to16(o)?), l, k));
                }
            }
            Ok(v)
        })?;
        let mut report = ReclaimReport::default();
        self.notice_online();
        let total = due.len();
        for (done, (oid, loc, data_key)) in due.into_iter().enumerate() {
            if !progress(done, total) {
                report.cancelled = true;
                break;
            }
            let Some(store) = self.store(loc) else {
                continue;
            };
            if self.still_needed(oid, loc, data_key)? {
                continue;
            }
            let claimed = self.meta.with(|c| {
                let tx = c.transaction()?;
                let file = params![oid.0.as_slice(), loc.0.as_slice(), data_key.0.as_slice()];
                let key = params![
                    oid.0.as_slice(),
                    loc.0.as_slice(),
                    now,
                    data_key.0.as_slice()
                ];
                let recorded: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM replica WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                        file,
                        |r| r.get(0),
                    )
                    .optional()?;
                let n = if recorded.is_some() {
                    tx.execute(
                        "DELETE FROM gc_queue
                         WHERE object_id=?1 AND location_id=?2 AND due_at <= ?3 AND key_id=?4",
                        key,
                    )?;
                    0
                } else {
                    tx.execute(
                        "UPDATE gc_queue SET claimed=1
                         WHERE object_id=?1 AND location_id=?2 AND due_at <= ?3 AND key_id=?4",
                        key,
                    )?
                };
                tx.commit()?;
                Ok(n)
            })?;
            if claimed == 0 {
                continue;
            }
            match copies::delete_copy(store.as_ref(), oid, data_key) {
                Ok(()) | Err(StorageError::NotFound) => {}
                Err(_) => continue,
            }
            self.meta.with(|c| {
                c.execute(
                    "DELETE FROM gc_queue WHERE object_id=?1 AND location_id=?2 AND key_id=?3",
                    params![oid.0.as_slice(), loc.0.as_slice(), data_key.0.as_slice()],
                )?;
                Ok(())
            })?;
            report.removed += 1;
        }
        Ok(report)
    }

    /// 元数据库是恢复出来的、恢复之后还没有查完全部存储位置时的恢复保护（见 [`crate::recovery`]）。
    pub fn recovery_hold(&self) -> Result<Option<crate::recovery::RecoveryHold>, DataError> {
        crate::recovery::hold(&self.meta)
    }

    /// 现在没有接入或者离线的存储位置：那里有什么不知道。
    pub fn absent_locations(&self) -> BTreeSet<LocationId> {
        self.view
            .locations()
            .into_iter()
            .filter(|l| !l.available() || self.store(l.id).is_none())
            .map(|l| l.id)
            .collect()
    }

    /// 已接入的存储位置各在哪个底层文件系统上：同一个上的几个共用可用空间。驱动给不出的不在里面。
    /// 用记着的，不去问存储位置：一个没有回应的盘不能卡住预览。
    pub fn filesystems(&self) -> Vec<(LocationId, u64)> {
        let stores = self.stores.read().unwrap().clone();
        stores
            .iter()
            .filter_map(|(id, s)| Some((*id, s.recorded_stat().filesystem?)))
            .collect()
    }

    /// 现在能不能靠这个存储位置上的文件：视图里可用、已经接入，并且读得到自己的身份标记。
    /// 视图里的在线可能是旧的，盘刚坏了、被换掉、还没有别的调用发现时，那里其实没有副本；所以标记
    /// 从设备上读，不用系统的缓存。移除别处的副本
    /// 之前、把找回的文件记成副本之前都按它判断。
    pub(crate) fn can_rely_on(&self, l: &LocationInfo) -> bool {
        l.available()
            && self
                .store(l.id)
                .is_some_and(|s| s.identity_from_device().is_ok())
    }

    // ---- 内部 ----

    /// 一个已接入的存储位置的实例（元数据库快照要用）。
    pub(crate) fn store_of(&self, loc: LocationId) -> Option<Arc<dyn ObjectStore>> {
        self.store(loc)
    }

    fn store(&self, loc: LocationId) -> Option<Arc<dyn ObjectStore>> {
        self.stores
            .read()
            .unwrap()
            .iter()
            .find(|(id, _)| *id == loc)
            .map(|(_, s)| s.clone())
    }

    /// 这个存储位置现在交给数据层使用了没有。
    #[cfg(test)]
    pub(crate) fn has_store(&self, id: LocationId) -> bool {
        self.store(id).is_some()
    }

    /// 不再使用一个存储位置。进行中的读写已经拿到的句柄不受影响。
    pub fn detach(&self, id: LocationId) {
        self.stores.write().unwrap().retain(|(i, _)| *i != id);
    }

    /// 运行中接入一个新的存储位置。已经接入的存储位置不能重复接入。
    pub fn attach(&self, id: LocationId, store: Arc<dyn ObjectStore>) -> bool {
        let mut stores = self.stores.write().unwrap();
        if stores.iter().any(|(i, _)| *i == id) {
            return false;
        }
        stores.push((id, store));
        drop(stores);
        let now = self.clock.now();
        self.unreadable.lock().unwrap().came_online(id, now);
        true
    }

    /// 取得 blob 的内存状态，没有则从元数据库加载。
    fn blob(&self, id: BlobId) -> Result<Arc<Blob>, DataError> {
        let mut map = self.blobs.lock().unwrap();
        if let Some(b) = map.get(&id) {
            return Ok(b.clone());
        }
        let length: Option<i64> = self.meta.with(|c| {
            Ok(c.query_row(
                "SELECT length FROM blob WHERE blob_id=?1 AND delete_started_at IS NULL",
                params![id.0.as_slice()],
                |r| r.get(0),
            )
            .optional()?)
        })?;
        let length = length.ok_or(DataError::BlobNotFound)? as u64;
        let b = Arc::new(Blob {
            state: Mutex::new(BlobState {
                length,
                dirty: Extents::default(),
                flushing: None,
                deleted: false,
                accounted: 0,
            }),
            gate: Mutex::new(()),
        });
        map.insert(id, b.clone());
        Ok(b)
    }

    /// 按 tile 边界和 `max_object_size` 切分一段连续的写入。
    fn split(&self, start: u64, data: &Bytes) -> Vec<(u64, Bytes)> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            let abs = start + pos as u64;
            let to_tile_end = self.tile_size - abs % self.tile_size;
            let n = to_tile_end
                .min(self.options.max_object_size)
                .min((data.len() - pos) as u64);
            out.push((abs, data.slice(pos..pos + n as usize)));
            pos += n as usize;
        }
        out
    }

    /// 当前存储位置视图；没有接入（没有 store）的算离线：那里的副本仍算数、只是暂时读不到，
    /// 也不往那里放新副本。
    pub(crate) fn view(&self) -> Vec<LocationInfo> {
        self.view
            .locations()
            .into_iter()
            .map(|mut l| {
                if self.store(l.id).is_none() {
                    l.observed = ObservedState::Offline;
                }
                l
            })
            .collect()
    }

    /// 要往存储位置放 `size` 字节的新数据时用的视图（见 [`needing_room`]）：放下之后可用空间
    /// 会低于保留空间的存储位置算没有空间。整理可以占用保留空间的一小部分。
    fn room_for(&self, view: &[LocationInfo], size: u64, purpose: Purpose) -> Vec<LocationInfo> {
        let tile_size = self.tile_size;
        needing_room(view, size, |reserve| match purpose {
            Purpose::Write => 0,
            Purpose::Compact => crate::reserve::Reserve::compaction_allowance(reserve, tile_size),
        })
    }

    /// 压缩的总开关现在开着没有。
    fn compressing(&self) -> Result<bool, DataError> {
        Ok(crate::compression::get(&self.meta)?.0)
    }

    /// 把几段内容（和各自在 blob 里的起点）编码、写成 object。
    fn upload_all(
        &self,
        id: BlobId,
        chunks: &[(u64, Bytes)],
        compress: bool,
        purpose: Purpose,
    ) -> Result<Vec<Uploaded>, DataError> {
        let mut uploaded = Vec::new();
        while let rest @ [_, ..] = &chunks[uploaded.len()..] {
            // 一起压好的几个，一个一个写。
            let next: Vec<&Bytes> = rest.iter().map(|(_, chunk)| chunk).collect();
            for (packed, (start, _)) in self.pack(&next, compress).into_iter().zip(rest) {
                uploaded.push(self.upload(id, *start, packed, purpose)?);
            }
        }
        Ok(uploaded)
    }

    /// 把开头的几段编码成要存的样子（`compress`：先试着压），至少一段，返回做好的。大的几段用空着的核同时压：一个写者
    /// 写压得动的大文件时，压缩比盘慢。
    ///
    /// 做好了、还没写下的占着内存，所以一次只做一起压的那几段，帮忙的线程所有刷出共用、不多于核数。
    fn pack(&self, chunks: &[&Bytes], compress: bool) -> Vec<Packed> {
        let pack = |chunk: &Bytes| match compress.then(|| codec::compress(chunk)).flatten() {
            Some(packed) => Packed {
                size: chunk.len() as u64,
                data: packed.into(),
                codec: Codec::Zstd,
                incompressible: false,
            },
            None => Packed {
                size: chunk.len() as u64,
                data: chunk.clone(),
                codec: Codec::None,
                incompressible: compress,
            },
        };
        let (first, rest) = chunks.split_first().expect("至少一段");
        let large = |c: &&&Bytes| c.len() >= PACK_TOGETHER_FROM;
        let more = match compress && first.len() >= PACK_TOGETHER_FROM {
            true => rest.iter().take_while(large).count(),
            false => 0,
        };
        let helpers = Helpers::take(&self.packing, more);
        std::thread::scope(|s| {
            let start = |c| std::thread::Builder::new().spawn_scoped(s, move || pack(c));
            let others: Vec<_> = rest[..helpers.count]
                .iter()
                .map_while(|c| start(*c).ok())
                .collect();
            let mut out = vec![pack(first)];
            out.extend(others.into_iter().map(|h| h.join().expect("压缩中途崩溃")));
            out
        })
    }

    /// 生成 object id，按策略挑出要写的副本，对每个目标先登记、再写入。
    ///
    /// 同时发起写缓存要求的全部副本和写策略给出份数的持久副本，写成的副本按计数键算达到
    /// 保底份数就返回，其余已经发起的在后台继续写（见 `writes`），没发起的持久副本由调和器补齐。
    /// 发起的都结束了还达不到保底份数时，换规划里别的可写存储位置补写，补到够为止；
    /// 规划里的不够时再用备用存储位置。确定达不到则失败，已经写下的文件由登记兜底回收。
    ///
    /// 规划时就知道预期位置和写缓存凑不够时，缺的那几份和规划里的同时写到备用存储位置：
    /// 它们反正都要写，等规划里的写完再写只会更慢。
    fn upload(
        &self,
        blob: BlobId,
        blob_offset: u64,
        Packed {
            data,
            codec,
            size,
            incompressible,
        }: Packed,
        purpose: Purpose,
    ) -> Result<Uploaded, DataError> {
        let data = &data;
        let policy = self.policy.policy_of(blob)?;
        let fallback = self.fallback_selector();
        // 放不放得下看存下的大小。
        let view = self.room_for(&self.view(), data.len() as u64, purpose);
        let min = &policy.min_copies;
        let need = min.required();
        if view.is_empty() {
            // 有存储位置、只是都没有接入（下线、启动时没接入）的不在这里：下面说明缺在哪里。
            return Err(DataError::NoLocation);
        }
        let now = ts(self.clock.now());
        let mut targets = write_targets(&policy, &view);
        // 回报之后还在写的副本要把数据留在内存里。同时写的比达到保底必须的多时，先为这份数据
        // 占额度；占不到（留在内存里的已经到上限）就只写必须的那几份，其余留给调和器，
        // 不让这次和之后的写入等那些慢的存储位置。
        let mut reservation = None;
        if targets.at_once.len() > 1 {
            let needed = needed_write_targets(&policy, &view, &self.background.busy());
            if needed.at_once.len() < targets.at_once.len() {
                // 加密的各份写的时候另有一份加密之后的。
                let encrypted = targets.at_once.iter().filter(|t| {
                    let l = view.iter().find(|l| l.id == t.location);
                    l.is_some_and(|l| l.overhead > 0)
                });
                let held = data.len() * (1 + encrypted.count());
                reservation = self
                    .background
                    .reserve(held as u64, self.options.max_background_write_bytes);
                if reservation.is_none() {
                    targets = needed;
                }
            }
        }
        // 预期位置和写缓存凑不够：缺的同时写到备用存储位置，加上它们也不够就一份都不写。
        let mut spare: Vec<LocationId> = Vec::new();
        if targets.reachable < need {
            let planned: Vec<LocationId> = targets
                .at_once
                .iter()
                .map(|t| t.location)
                .chain(targets.deferred.iter().copied())
                .collect();
            if let Some(selector) = &fallback {
                spare = fallback_targets(selector, min, &view, &planned, &BTreeSet::new(), need);
            }
            let reached = min.count(&view, planned.iter().chain(&spare).copied());
            if reached < need {
                return Err(self.min_copies_not_met(&policy, &view, need, reached, &[]));
            }
        }
        // 写缓存写下的缓存副本的有效期从写入时起算。
        let cache_expire = policy
            .write
            .cache
            .as_ref()
            .map(|spec| ts(self.clock.now().plus(spec.ttl)));
        let object_id = ObjectId(random16());
        // 中途出错返回时它被丢弃，这个 object 的写随之作废（见 `Uploaded` 的 `Drop`）。
        let uploaded = Uploaded {
            blob_offset,
            len: size,
            stored_size: data.len() as u64,
            codec,
            incompressible,
            object_id,
            checksum: Checksum::of(data),
            min: min.clone(),
            view: view.clone(),
            writes: Arc::new(ObjectWrites::new(object_id)),
        };
        let mut batch: Vec<Written> = targets
            .at_once
            .iter()
            .map(|t| {
                if t.cache {
                    Written::cache(t.location, cache_expire)
                } else {
                    Written::durable(t.location)
                }
            })
            .chain(spare.iter().map(|loc| Written::fallback(*loc, now)))
            .collect();
        let mut tried: BTreeSet<LocationId> = BTreeSet::new();
        let mut shared = None;
        loop {
            tried.extend(batch.iter().map(|w| w.loc));
            let refused = self.register_writes(object_id, data.len() as u64, &mut batch)?;
            let jobs = batch
                .iter()
                .map(|&replica| WriteJob {
                    replica,
                    copies: if refused.contains(&replica.loc) {
                        Err(StorageError::Unavailable)
                    } else {
                        self.copy_at(replica.loc, replica.key)
                    },
                })
                .collect();
            writes::start(
                &uploaded.writes,
                &self.background,
                (&self.meta, &self.backlog),
                jobs,
                data,
                &mut shared,
                reservation.take(),
            );
            let count = |done: &[Written]| min.count(&view, done.iter().map(|w| w.loc));
            let progress = uploaded
                .writes
                .wait(|done| count(done) >= need, |loc| self.view.lost(loc));
            let have = count(&progress.done);
            if have >= need {
                return Ok(uploaded);
            }
            // 发起的都结束了还不够：换规划里别的可写存储位置补写。
            batch = replacement_writes(
                &policy,
                fallback.as_ref(),
                &view,
                &progress.done,
                &tried,
                now,
            );
            if batch.is_empty() {
                return Err(self.min_copies_not_met(&policy, &view, need, have, &progress.failed));
            }
        }
    }

    /// 写入之前在待删除表里登记：写到一半崩溃、或者这次刷出没能提交时，文件由回收删掉。
    /// 登记标为进行中的写入（`lease`）：写成之后它是副本，不会腾出空间。各份用哪把密钥也在这里定下
    /// 来：之后换了密钥也还是用它。
    ///
    /// 返回不能登记的：规划之后刚移除的存储位置（见 [`takes_replicas`]），那里不写，按写失败算。
    fn register_writes(
        &self,
        object_id: ObjectId,
        size: u64,
        targets: &mut [Written],
    ) -> Result<Vec<LocationId>, DataError> {
        let due = ts(self.clock.now().plus(self.options.lease));
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let mut refused = Vec::new();
            for w in targets {
                if !takes_replicas(&tx, w.loc)? {
                    refused.push(w.loc);
                    continue;
                }
                w.key = crate::keys::write_key(&tx, w.loc)?;
                tx.execute(
                    "INSERT INTO gc_queue(object_id, location_id, due_at, claimed, lease, key_id, file_size)
                     VALUES(?1, ?2, ?3, 0, 1, ?4, ?5)",
                    params![
                        object_id.0.as_slice(),
                        w.loc.0.as_slice(),
                        due,
                        w.key.0.as_slice(),
                        (size + w.key.copy_overhead()) as i64
                    ],
                )?;
            }
            tx.commit()?;
            Ok(refused)
        })
    }

    /// 凑不够保底份数的错误：要几份、凑出了几份、缺在哪里。
    ///
    /// `failed` 是这次写失败的存储位置。另外列出预期位置、写缓存和备用存储位置本来会用到、
    /// 现在不能写的存储位置（没有接入、下线、离线、只读、没有空间、触到保留空间），并说明
    /// 备用存储位置的情况：没有设置，或者没有存储位置符合。`sized` 是这次写入用的视图
    /// （见 [`DataLayer::room_for`]），按它判断有没有空间。
    fn min_copies_not_met(
        &self,
        policy: &Policy,
        sized: &[LocationInfo],
        need: usize,
        reached: usize,
        failed: &[(LocationId, StorageError)],
    ) -> DataError {
        let all = self.view.locations();
        let short_of_space = |l: &LocationInfo| {
            sized
                .iter()
                .find(|s| s.id == l.id)
                .is_some_and(|s| !s.has_room())
        };
        let name = |id: LocationId| {
            all.iter()
                .find(|l| l.id == id)
                .map_or_else(|| id.to_string(), |l| l.name.clone())
        };
        let mut reasons: Vec<String> = Vec::new();
        let (mut space, mut other) = (0, 0);
        for (loc, e) in failed {
            reasons.push(format!("存储位置 {} 写入失败（{e}）", name(*loc)));
            if *e == StorageError::NoSpace {
                space += 1;
            } else {
                other += 1;
            }
        }
        let cache: &[_] = policy
            .write
            .cache
            .as_ref()
            .map_or(&[], |spec| &spec.clauses);
        let fallback = self.fallback_selector();
        for l in &all {
            let wanted = policy
                .expected_placement
                .iter()
                .chain(cache)
                .any(|clause| clause.selector.matches(l))
                || fallback.as_ref().is_some_and(|s| s.matches(l));
            // 排空中的存储位置本来就不在规划里。待启用的也不在，但要说：多半是忘了启用。
            if !wanted
                || l.desired == DesiredState::Drained
                || failed.iter().any(|(id, _)| *id == l.id)
            {
                continue;
            }
            let state = if l.desired == DesiredState::Pending {
                "还没有启用"
            } else if l.desired == DesiredState::Offline {
                "已下线"
            } else if self.store(l.id).is_none() {
                "没有接入"
            } else if l.observed == ObservedState::Offline {
                "离线"
            } else if l.desired == DesiredState::ReadOnly {
                "只读"
            } else if short_of_space(l) {
                "空间"
            } else {
                continue;
            };
            if state == "空间" {
                space += 1;
                let free = l.free.unwrap_or(0);
                // 保留空间说清楚：盘没有写满，是触到了保留空间，或者还没触到、放下之后会低于它。
                reasons.push(if l.reserve > 0 && free > 0 {
                    format!(
                        "存储位置 {} {}（可用 {}，保留 {}）",
                        l.name,
                        if free > l.reserve {
                            "放下之后会低于保留空间"
                        } else {
                            "触到保留空间"
                        },
                        crate::reserve::size_text(free),
                        crate::reserve::size_text(l.reserve)
                    )
                } else if l.reserve > 0 || free == 0 {
                    format!("存储位置 {} 没有空间", l.name)
                } else {
                    format!(
                        "存储位置 {} 空间不够（可用 {}）",
                        l.name,
                        crate::reserve::size_text(free)
                    )
                });
                continue;
            }
            other += 1;
            reasons.push(format!("存储位置 {} {state}", l.name));
        }
        if reasons.is_empty() {
            reasons.push(format!(
                "预期位置{}{}选得出的存储位置按计数键算只有这么多份",
                if policy.write.cache.is_some() {
                    "和写缓存"
                } else {
                    ""
                },
                if fallback.is_some() {
                    "加上备用存储位置"
                } else {
                    ""
                }
            ));
        }
        match &fallback {
            None => reasons.push("没有设置备用存储位置".into()),
            Some(s) if !all.iter().any(|l| s.matches(l)) => reasons.push(format!(
                "没有存储位置符合备用存储位置 {}",
                s.text(&all.as_slice().into())
            )),
            Some(_) => {}
        }
        DataError::MinCopiesNotMet {
            need,
            reached,
            no_space: space > 0 && other == 0,
            reason: reasons.join("；"),
        }
    }

    /// 等回报之后还在后台写的副本都写完（或失败），并且写成的都记进了副本表。
    ///
    /// 平时不需要调用：没写完的由调和器补齐。一次性的命令在退出之前、测试在核对副本之前用它。
    pub fn wait_background_writes(&self) {
        self.background.wait_idle();
    }

    /// 同 [`Self::wait_background_writes`]，但剩下的都写往已经离线的存储位置时不再等，返回它们各写往
    /// 哪里，一份一个。常驻进程停止时用；离线要靠定期的核对看出来，等的时候那些核对要照常做。
    pub fn wait_background_writes_or_lost(&self) -> Vec<LocationId> {
        self.background.wait_idle_or_lost(|loc| self.view.lost(loc))
    }

    /// 只记在内存里、本来由后台维护写进元数据库的都写进去：核对时间、缓存副本的读取时间、等着重新
    /// 规划的 blob（记成全量调和的请求）。退出之前调用；写不进去的丢掉也不要紧，之后会多做一次。
    pub fn persist_notes(&self) {
        self.flush_verified();
        self.flush_touches();
        let _ = self.persist_invalidated();
    }

    /// 为回报之后还在写的副本留在内存里的数据的字节数。
    pub fn background_write_bytes(&self) -> u64 {
        self.background.bytes()
    }

    fn load_slices(&self, id: BlobId, start: u64, end: u64) -> Result<Vec<SliceRow>, DataError> {
        let first_tile = start / self.tile_size;
        let last_tile = (end - 1) / self.tile_size;
        self.meta.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT s.blob_offset, s.length, s.object_offset, s.seq, s.object_id, o.checksum, o.stored_size, o.size, o.codec
                 FROM slice s JOIN object o ON o.object_id = s.object_id
                 WHERE s.blob_id=?1 AND s.tile_idx BETWEEN ?2 AND ?3
                   AND s.blob_offset < ?5 AND s.blob_offset + s.length > ?4",
            )?;
            let rows = stmt.query_map(
                params![
                    id.0.as_slice(),
                    first_tile as i64,
                    last_tile as i64,
                    start as i64,
                    end as i64
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Vec<u8>>(4)?,
                        r.get::<_, Checksum>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, Codec>(8)?,
                    ))
                },
            )?;
            let mut out = Vec::new();
            for row in rows {
                let (bo, len, oo, seq, oid, checksum, stored, size, codec) = row?;
                out.push(SliceRow {
                    blob_offset: bo as u64,
                    length: len as u64,
                    object_offset: oo as u64,
                    seq: seq as u64,
                    object_id: ObjectId(to16(oid)?),
                    checksum,
                    stored_size: stored as u64,
size: size as u64,
codec,
                    locations: Vec::new(),
                    quarantined: BTreeSet::new(),
                });
            }
            for row in &mut out {
                row.set_replicas(replicas_of(c, row.object_id)?);
            }
            Ok(out)
        })
    }

    /// 从某个副本取整个 object，校验并解开，不经过内存缓存（读 blob 用 [`Self::object_content`]）。
    ///
    /// 先试读者取视图时记下的副本；都读不到时重新查一次副本表再试：期间调和器可能把
    /// object 搬到了别处并删掉了旧副本。在线的存储位置排在前面。
    fn fetch_object(&self, s: &SliceRow) -> Result<Vec<u8>, DataError> {
        let stored = self.fetch_replica(
            s.object_id,
            s.stored_size,
            s.checksum,
            s.locations.clone(),
            ReadFor::Content,
        )?;
        // 存下的字节核对过了，解不开的话换一份副本也一样，不算哪份副本坏了。
        codec::decode(stored, &s.codec, s.size).map_err(|why| {
            self.note_decoding(s.object_id, Some(&why));
            DataError::Undecodable(s.object_id, why)
        })
    }

    /// 取一份通过核对的副本存下的字节，不解开。
    fn fetch_replica(
        &self,
        object_id: ObjectId,
        stored_size: u64,
        checksum: Checksum,
        mut candidates: Vec<Replica>,
        what_for: ReadFor,
    ) -> Result<Vec<u8>, DataError> {
        let mut tried: BTreeSet<LocationId> = BTreeSet::new();
        // 读到损坏的副本所在的存储位置。
        let mut corrupt: Vec<LocationId> = Vec::new();
        for round in 0..2 {
            let online: BTreeSet<LocationId> = self
                .view
                .locations()
                .into_iter()
                .filter(|l| l.available())
                .map(|l| l.id)
                .collect();
            // 在线的优先；其次不经过网络的，网盘上是流量；再其次缓存副本（读它比读持久副本便宜）。
            candidates
                .sort_by_key(|r| (!online.contains(&r.loc), self.over_network(r.loc), !r.cache));
            for r in &candidates {
                if !tried.insert(r.loc) {
                    continue;
                }
                if self.store(r.loc).is_none() {
                    continue;
                }
                let copies = self.copy_at(r.loc, r.key).map_err(CopyError::from);
                let mut got = copies.and_then(|c| match what_for {
                    ReadFor::Copy => c.get_from_device(object_id),
                    ReadFor::Content => c.get(object_id),
                });
                let intact = matches!(&got, Ok(d) if is_intact(d, stored_size, checksum));
                let elsewhere = match &got {
                    Ok(_) => !intact,
                    Err(CopyError::Damaged) => true,
                    Err(CopyError::Storage(e)) => {
                        matches!(e, StorageError::NotFound | StorageError::NoKey(_))
                    }
                };
                if elsewhere {
                    let known = (stored_size, checksum);
                    match self.find_copy(object_id, r.loc, Some(r.key), known) {
                        // 记录不对，也许还该重写：记下来核对。
                        Ok(Some((data, _))) => {
                            self.note_suspect(object_id, &[r.loc]);
                            return Ok(data);
                        }
                        Ok(None) => {}
                        // 记着的那份坏了的，还是说它坏了。
                        Err(e) if matches!(got, Err(CopyError::Storage(_))) => got = Err(e.into()),
                        Err(_) => {}
                    }
                }
                let data = match got {
                    Ok(data) => data,
                    // 解不开的和校验和不对的一样，是坏了的副本。
                    Err(CopyError::Damaged) => {
                        corrupt.push(r.loc);
                        self.note_failed(object_id, r.loc);
                        continue;
                    }
                    Err(CopyError::Storage(e)) => {
                        self.note_read_error(object_id, r.loc, &e);
                        continue;
                    }
                };
                if intact {
                    if what_for == ReadFor::Copy {
                        self.note_verified(object_id, r.loc);
                    }
                    if r.cache {
                        self.touches
                            .lock()
                            .unwrap()
                            .insert((object_id, r.loc), self.clock.now());
                    }
                    if !corrupt.is_empty() {
                        self.note_suspect(object_id, &corrupt);
                    }
                    return Ok(data);
                }
                corrupt.push(r.loc);
                self.note_failed(object_id, r.loc);
            }
            if round == 0 {
                candidates = self.meta.with(|c| replica_locations(c, object_id))?;
            }
        }
        if !corrupt.is_empty() {
            Err(DataError::Corrupt(object_id))
        } else {
            Err(DataError::ObjectUnavailable(object_id))
        }
    }
}

impl Drop for DataLayer {
    /// 关闭数据层之前等后台的写结束：正常退出的进程不留下写到一半的副本。
    /// 进程被强行结束时没写完的由登记兜底回收、调和器补齐，同样安全。
    fn drop(&mut self) {
        self.background.wait_idle();
    }
}

/// 和刷出同一次提交里执行的附加操作。
pub type CommitHook = dyn Fn(&Transaction<'_>) -> Result<(), DataError>;

/// 默认的存储位置视图：给定的存储位置全部启用、在线、没有标签。
struct AllOnline(Vec<LocationId>);

impl Locations for AllOnline {
    fn locations(&self) -> Vec<LocationInfo> {
        self.0
            .iter()
            .map(|id| LocationInfo::new(*id, &crate::util::hex(&id.0)))
            .collect()
    }
}

/// 取一份副本的内容是为了什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadFor {
    /// 用户读、整理、建读缓存：照常读，可能来自系统的缓存。读到好的说明不了盘上的好坏，不算核对过；
    /// 读到坏的、读不出来的照样记下。
    Content,
    /// 调和的复制：来源多半留着，删别的副本时要靠它，所以从设备上读，算核对过，之后不用再读一遍。
    Copy,
}

/// 往存储位置写新 object 是为了什么：整理可以占用保留空间的一小部分，别的写入不行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    /// 刷出用户写的数据。
    Write,
    /// 整理重写 tile。
    Compact,
}

/// 一段内容编码成要存的样子；`size` 是内容的大小。
struct Packed {
    data: Bytes,
    codec: Codec,
    size: u64,
    /// 试过压缩，压不动（或者太小不值得）。
    incompressible: bool,
}

/// 帮忙压缩的几个名额，丢弃时还回去。
struct Helpers<'a> {
    busy: &'a Mutex<usize>,
    count: usize,
}

impl<'a> Helpers<'a> {
    /// 最多要 `want` 个，没有空着的就少给。
    fn take(busy: &'a Mutex<usize>, want: usize) -> Self {
        static CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let cores =
            *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, usize::from));
        let mut now = busy.lock().unwrap();
        let count = want.min((cores - 1).saturating_sub(*now));
        *now += count;
        drop(now);
        Self { busy, count }
    }
}

impl Drop for Helpers<'_> {
    fn drop(&mut self) {
        *self.busy.lock().unwrap() -= self.count;
    }
}

/// 一个刚写好、等着提交的 object。
struct Uploaded {
    blob_offset: u64,
    /// 内容的大小；存下的（压缩过的）是 `stored_size`，`checksum` 是存下的字节的。
    len: u64,
    stored_size: u64,
    codec: Codec,
    incompressible: bool,
    object_id: ObjectId,
    checksum: Checksum,
    /// 写入时的保底份数和存储位置视图：看剩下的副本够不够。
    min: MinCopies,
    view: Vec<LocationInfo>,
    /// 各份副本写得怎样了。回报时已经达到保底份数，其余可能还在后台写。
    writes: Arc<ObjectWrites>,
}

impl Uploaded {
    /// 这几份副本够不够保底份数。
    fn enough(&self, written: &[Written]) -> bool {
        let at = written.iter().map(|w| w.loc);
        self.min.count(&self.view, at) >= self.min.required()
    }
}

impl Drop for Uploaded {
    /// 没有提交就被丢弃（刷出中途失败）：它的写作废，之后写完的也不记成副本。
    /// 已经提交的不受影响。
    fn drop(&mut self) {
        self.writes.abandon();
    }
}

/// 发起的写都结束了还达不到保底份数时，再写哪几份：重新规划（去掉试过没写成的存储位置，
/// 写成的持久副本算已有），从新增的里先挑能让保底计数多出一份的，够了为止；规划里的不够时
/// 再从备用存储位置挑（备用副本的放下时间是 `now`）。凑不够时返回空：确定达不到，不再多写。
fn replacement_writes(
    policy: &Policy,
    fallback: Option<&Selector>,
    view: &[LocationInfo],
    done: &[Written],
    tried: &BTreeSet<LocationId>,
    now: i64,
) -> Vec<Written> {
    let min = &policy.min_copies;
    let need = min.required();
    let durable: Vec<LocationId> = done
        .iter()
        .filter(|w| w.expire_at.is_none())
        .map(|w| w.loc)
        .collect();
    // 已经有缓存副本的存储位置不能再放一份；它们占着的计数组让持久副本尽量避开。
    let beside: BTreeSet<CopyGroup> = done
        .iter()
        .filter(|w| w.expire_at.is_some())
        .map(|w| min.group(view, w.loc))
        .collect();
    let usable: Vec<LocationInfo> = view
        .iter()
        .filter(|l| durable.contains(&l.id) || !tried.contains(&l.id))
        .cloned()
        .collect();
    let mut candidates = plan_beside(policy, &usable, &durable, &beside).add;
    let mut groups: BTreeSet<CopyGroup> = done.iter().map(|w| min.group(view, w.loc)).collect();
    let free: BTreeMap<LocationId, u64> = view
        .iter()
        .map(|l| (l.id, l.free.unwrap_or(u64::MAX)))
        .collect();
    candidates.sort_by_key(|id| (std::cmp::Reverse(free[id]), *id));
    let mut picked = Vec::new();
    for id in candidates {
        if groups.len() >= need {
            break;
        }
        if groups.insert(min.group(view, id)) {
            picked.push(Written::durable(id));
        }
    }
    if groups.len() < need
        && let Some(selector) = fallback
    {
        let holding: Vec<LocationId> = done.iter().chain(&picked).map(|w| w.loc).collect();
        for id in fallback_targets(selector, min, view, &holding, tried, need) {
            groups.insert(min.group(view, id));
            picked.push(Written::fallback(id, now));
        }
    }
    if groups.len() < need {
        picked.clear();
    }
    picked
}

pub(crate) struct SliceRow {
    blob_offset: u64,
    length: u64,
    object_offset: u64,
    seq: u64,
    object_id: ObjectId,
    checksum: Checksum,
    stored_size: u64,
    /// 解开之后的大小。
    size: u64,
    codec: Codec,
    /// 取 slice 列表的同一时刻记下的副本所在的存储位置。读者之后用它读 object，不再查询副本表：
    /// object 被整理替换之后副本记录会立刻删除，但物理文件在宽限期内仍然在。
    /// 被隔离的副本不在其中：读取不用它们。
    locations: Vec<Replica>,
    /// 同一时刻有这个 object 被隔离的副本的存储位置：那里不能再放一份。
    quarantined: BTreeSet<LocationId>,
}

impl SliceRow {
    fn set_replicas(&mut self, r: ObjectReplicas) {
        self.locations = r.counted;
        self.quarantined = r.quarantined;
    }

    fn span(&self) -> SliceSpan {
        SliceSpan {
            blob_offset: self.blob_offset,
            length: self.length,
            object_offset: self.object_offset,
            seq: self.seq,
        }
    }
}

/// `loc` 上能不能记新的副本：它的记录还在，并且启用过。
///
/// 移除一个存储位置先删掉记录，数据层之后才放开它，视图又缓存着旧的记录：这期间照旧的规划可能还往
/// 那里写。所以登记写入、记下副本的事务里都要再问一次，不行的不记，不够的换别处写。移除在自己的事务里
/// 连待删除记录一起删，之后又不再登记，那里就不会留下没有人处理的登记。
pub(crate) fn takes_replicas(c: &rusqlite::Connection, loc: LocationId) -> Result<bool, DataError> {
    let mut stmt = c.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM location WHERE location_id=?1 AND desired <> 'pending')",
    )?;
    Ok(stmt.query_row(params![loc.0.as_slice()], |r| r.get(0))?)
}

/// 写成的副本里，存储位置还在、能记进副本表的。
fn still_recordable(tx: &Transaction<'_>, written: &[Written]) -> Result<Vec<Written>, DataError> {
    let mut out = Vec::new();
    for w in written {
        if takes_replicas(tx, w.loc)? {
            out.push(*w);
        }
    }
    Ok(out)
}

/// 在提交事务里登记一个新写入的 object：撤销各副本的待删除登记，写入 object 和副本记录。
/// `written` 是到提交时为止写成、能记的副本（见 [`still_recordable`]）。
fn commit_object(tx: &Transaction<'_>, u: &Uploaded, written: &[Written]) -> Result<(), DataError> {
    for w in written {
        let n = tx.execute(
            "DELETE FROM gc_queue
             WHERE object_id=?1 AND location_id=?2 AND key_id=?3 AND claimed=0",
            params![
                u.object_id.0.as_slice(),
                w.loc.0.as_slice(),
                w.key.0.as_slice()
            ],
        )?;
        if n == 0 {
            return Err(DataError::RegistrationLost);
        }
    }
    tx.execute(
        "INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes, incompressible)
         VALUES(?1, ?2, ?3, ?4, ?5, ?2, ?6)",
        params![
            u.object_id.0.as_slice(),
            u.len as i64,
            u.stored_size as i64,
            u.checksum,
            u.codec.name(),
            u.incompressible
        ],
    )?;
    for w in written {
        tx.execute(
            "INSERT INTO replica(object_id, location_id, expire_at, fallback, key_id)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![
                u.object_id.0.as_slice(),
                w.loc.0.as_slice(),
                w.expire_at,
                w.fallback,
                w.key.0.as_slice()
            ],
        )?;
    }
    Ok(())
}

pub(crate) fn to16(v: Vec<u8>) -> Result<[u8; 16], DataError> {
    v.try_into()
        .map_err(|_| DataError::Meta("id 长度不是 16 字节".into()))
}

fn require_blob(tx: &Transaction<'_>, id: BlobId) -> Result<(), DataError> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM blob WHERE blob_id=?1 AND delete_started_at IS NULL",
            params![id.0.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    found.map(|_| ()).ok_or(DataError::BlobNotFound)
}

fn object_ids(tx: &Transaction<'_>, id: BlobId) -> Result<Vec<ObjectId>, DataError> {
    let mut stmt = tx.prepare("SELECT DISTINCT object_id FROM slice WHERE blob_id=?1")?;
    let rows = stmt.query_map(params![id.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
    let mut v = Vec::new();
    for row in rows {
        v.push(ObjectId(to16(row?)?));
    }
    Ok(v)
}

/// 按遮蔽关系重新计算该 tile 里每个 object 仍然可见的字节数。
fn recompute_live_bytes(
    tx: &Transaction<'_>,
    id: BlobId,
    tile: u64,
    tile_size: u64,
) -> Result<(), DataError> {
    let rows = tile_rows(tx, id, tile)?;
    let spans: Vec<SliceSpan> = rows.iter().map(SliceRow::span).collect();
    let mut live: HashMap<ObjectId, u64> = rows.iter().map(|r| (r.object_id, 0)).collect();
    for seg in resolve(&spans, tile * tile_size, (tile + 1) * tile_size) {
        *live.get_mut(&rows[seg.slice].object_id).unwrap() += seg.len;
    }
    for (oid, bytes) in live {
        tx.execute(
            "UPDATE object SET live_bytes=?1 WHERE object_id=?2",
            params![bytes as i64, oid.0.as_slice()],
        )?;
    }
    Ok(())
}

/// 一个 tile 里的全部 slice，连同所属 object 的校验信息。
fn tile_rows(c: &rusqlite::Connection, id: BlobId, tile: u64) -> Result<Vec<SliceRow>, DataError> {
    let mut stmt = c.prepare(
        "SELECT s.blob_offset, s.length, s.object_offset, s.seq, s.object_id, o.checksum, o.stored_size, o.size, o.codec
         FROM slice s JOIN object o ON o.object_id = s.object_id
         WHERE s.blob_id=?1 AND s.tile_idx=?2",
    )?;
    let rows = stmt.query_map(params![id.0.as_slice(), tile as i64], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Vec<u8>>(4)?,
            r.get::<_, Checksum>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, Codec>(8)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (bo, len, oo, seq, oid, checksum, stored, size, codec) = row?;
        out.push(SliceRow {
            blob_offset: bo as u64,
            length: len as u64,
            object_offset: oo as u64,
            seq: seq as u64,
            object_id: ObjectId(to16(oid)?),
            checksum,
            stored_size: stored as u64,
            size: size as u64,
            codec,
            locations: Vec::new(),
            quarantined: BTreeSet::new(),
        });
    }
    for row in &mut out {
        row.set_replicas(replicas_of(c, row.object_id)?);
    }
    Ok(out)
}

impl DataLayer {
    /// 记下读取时读到了这个 object 在 `corrupt` 上的损坏的副本、又从别的副本读到了好的，
    /// 等常驻进程的维护循环核对它、按检查的规则修复。只在内存里；最多记这么多个，再多的不记
    /// （之后的检查照样会发现）。
    ///
    /// 损坏的副本都已经是暂缓修复的（存储位置暂停了自动修复）或确认丢失的，就不记：核对
    /// 也只会照旧暂缓，而读到它的每一次都会再记一次。调用方也只在读到了好副本时才记：
    /// 没有好副本就修复不了，同样只会一遍遍核对。
    pub(crate) fn note_suspect(&self, object: ObjectId, corrupt: &[LocationId]) {
        const MAX_SUSPECTS: usize = 10_000;
        let held = self
            .meta
            .with(|c| repair::held_locations(c, object))
            .unwrap_or_default();
        if corrupt.iter().all(|l| held.contains(l)) {
            return;
        }
        let mut s = self.suspects.lock().unwrap();
        if s.len() < MAX_SUSPECTS {
            s.insert(object);
        }
    }
}

/// 取回的 object 内容是否完好：大小和校验和都对得上。读取、检查、复制共用这一处。
pub(crate) fn is_intact(data: &[u8], stored_size: u64, checksum: Checksum) -> bool {
    data.len() as u64 == stored_size && Checksum::of(data) == checksum
}

/// 一次回收的统计。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReclaimReport {
    /// 删除了的文件数。
    pub removed: usize,
    /// 中途被取消：没处理的到期记录留在待删除表里。
    pub cancelled: bool,
    /// 恢复保护期间（见 [`crate::recovery`]），一个也没删。
    pub held: bool,
}

/// 一份副本：所在存储位置，以及它现在是不是带有效期的缓存副本。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Replica {
    pub loc: LocationId,
    pub cache: bool,
    /// 备用副本（总是缓存副本）。
    pub fallback: bool,
    /// 暂缓修复的（检查发现有问题、因为存储位置暂停了自动修复而没有隔离），或者照常修复之后
    /// 确认丢失的：多半是坏的。
    pub held: bool,
    /// 最近（确认有效期之内）核对过是好的，删别的副本之前不用再读。只在读的时候问了
    /// （见 [`replicas_judged`]）才有，平常是假。
    pub recent: bool,
    /// 用哪把数据密钥加密的。
    pub key: KeyId,
}

/// 一个 object 的副本记录，分成算数的和被隔离的。
///
/// 被隔离的副本不满足预期位置的条目、不算进保底份数、读取不用；但它的文件还占着那个存储
/// 位置上这个 object 的名字，所以那里不能再放一份，直到用户删掉它。
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct ObjectReplicas {
    /// 算数的副本（没有被隔离的）。
    pub counted: Vec<Replica>,
    /// 有这个 object 被隔离的副本的存储位置。
    pub quarantined: BTreeSet<LocationId>,
    /// 有没有哪个存储位置记着这个 object 有暂缓修复的或者确认丢失的副本。
    pub any_held: bool,
}

pub(crate) fn replicas_of(
    c: &rusqlite::Connection,
    object: ObjectId,
) -> Result<ObjectReplicas, DataError> {
    replicas_judged(c, object, None)
}

/// 同 [`replicas_of`]，给了 `recent` 时另外说出哪几份最近核对过。只看元数据库里的核对时间，还没有写回
/// 的不知道（见 [`DataLayer::replicas_with_recent`]）。
pub(crate) fn replicas_judged(
    c: &rusqlite::Connection,
    object: ObjectId,
    recent: Option<&Recent>,
) -> Result<ObjectReplicas, DataError> {
    let mut stmt = c.prepare_cached(
        "SELECT location_id, expire_at IS NOT NULL, quarantined_at IS NOT NULL, fallback, verified_at,
                key_id
         FROM replica WHERE object_id=?1 ORDER BY location_id",
    )?;
    let rows = stmt.query_map(params![object.0.as_slice()], |r| {
        Ok((
            r.get::<_, Vec<u8>>(0)?,
            r.get::<_, bool>(1)?,
            r.get::<_, bool>(2)?,
            r.get::<_, bool>(3)?,
            r.get::<_, Option<i64>>(4)?,
            key_at(r, 5)?,
        ))
    })?;
    let held = repair::held_locations(c, object)?;
    let mut out = ObjectReplicas {
        any_held: !held.is_empty(),
        ..ObjectReplicas::default()
    };
    for row in rows {
        let (loc, cache, quarantined, fallback, verified_at, key) = row?;
        let loc = LocationId(to16(loc)?);
        if quarantined {
            out.quarantined.insert(loc);
        } else {
            out.counted.push(Replica {
                loc,
                cache,
                fallback,
                held: held.contains(&loc),
                recent: recent.is_some_and(|r| r.holds(verified_at)),
                key,
            });
        }
    }
    Ok(out)
}

/// 一个 object 算数的副本（不含被隔离的）。
fn replica_locations(
    c: &rusqlite::Connection,
    object: ObjectId,
) -> Result<Vec<Replica>, DataError> {
    Ok(replicas_of(c, object)?.counted)
}

/// 记录该 tile 被改动：版本加一，更新最后写入时间。
fn bump_tile(tx: &Transaction<'_>, id: BlobId, tile: u64, now: i64) -> Result<(), DataError> {
    tx.execute(
        "INSERT INTO tile_state(blob_id, tile_idx, version, last_write) VALUES(?1, ?2, 1, ?3)
         ON CONFLICT(blob_id, tile_idx) DO UPDATE SET version = version + 1, last_write = ?3",
        params![id.0.as_slice(), tile as i64, now],
    )?;
    Ok(())
}

/// 用密钥 `key` 存着的这个 object 的文件多大；object 的记录没有了时说不出。
fn file_size(tx: &Connection, object: ObjectId, key: KeyId) -> Result<Option<i64>, DataError> {
    let stored: Option<i64> = tx
        .query_row(
            "SELECT stored_size FROM object WHERE object_id=?1",
            params![object.0.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(stored.map(|n| n + key.copy_overhead() as i64))
}

/// 一个不再是副本的文件：登记成到 `due` 就删。object 的记录可能随后就没有了，所以这时记下大小。`trusted` 是
/// 用户说了不等的存储位置：到时候它还离线，上面的那份照样算数。
fn queue_delete(
    tx: &Connection,
    object: ObjectId,
    loc: LocationId,
    key: KeyId,
    due: i64,
    trusted: Option<LocationId>,
) -> Result<(), DataError> {
    tx.execute(
        "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed, key_id, file_size,
                                         trusted)
         VALUES(?1, ?2, ?3, 0, ?4, ?5, ?6)",
        params![
            object.0.as_slice(),
            loc.0.as_slice(),
            due,
            key.0.as_slice(),
            file_size(tx, object, key)?,
            trusted.as_ref().map(|l| l.0.as_slice())
        ],
    )?;
    Ok(())
}

/// 对不再被任何 slice 引用的 object：把它的副本登记到待删除表，并删除 object 和副本记录。
/// 被隔离的副本一样处理：object 没有了，它的文件也就不用再留着。
fn release_unreferenced(
    tx: &Transaction<'_>,
    candidates: &[ObjectId],
    due_at: i64,
) -> Result<(), DataError> {
    for oid in candidates {
        let referenced: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM slice WHERE object_id=?1 LIMIT 1",
                params![oid.0.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        if referenced.is_some() {
            continue;
        }
        tx.execute(
            "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed, key_id, file_size)
             SELECT r.object_id, r.location_id, ?2, 0, r.key_id,
                    o.stored_size + CASE WHEN r.key_id=?3 THEN 0 ELSE ?4 END
             FROM replica r LEFT JOIN object o ON o.object_id = r.object_id
             WHERE r.object_id=?1",
            params![
                oid.0.as_slice(),
                due_at,
                KeyId::PLAIN.0.as_slice(),
                crate::keys::COPY_OVERHEAD as i64
            ],
        )?;
        tx.execute(
            "DELETE FROM replica WHERE object_id=?1",
            params![oid.0.as_slice()],
        )?;
        tx.execute(
            "DELETE FROM object WHERE object_id=?1",
            params![oid.0.as_slice()],
        )?;
    }
    Ok(())
}
