//! 数据层：保存和维护 blob。
//!
//! 这个文件里是写缓冲、`flush`（切分成 object，在一个事务里切换元数据）、截断和删除；写成 object 在
//! `upload`，读取在 `read`，元数据库里 slice 和副本的行在 `rows`；整理、调和、回收、检查、缓存等各在
//! 自己的模块里。

#[cfg(test)]
mod after_panic;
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
pub(crate) mod merge;
mod pending;
mod quarantine;
mod read;
mod reclaim;
mod reconcile;
mod refind;
mod repair;
pub(crate) mod replica_stream;
mod resolve;
pub(crate) mod rewrite;
mod rows;
mod scratch;
mod survey;
mod undecodable;
mod unreadable;
mod upload;
mod verify;
mod waits;
mod writers;
mod writes;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{OptionalExtension, Transaction, params};

use crate::clock::{Clock, Timestamp};
use crate::meta::Meta;
use crate::placement::{
    DesiredState, FallbackProvider, FixedFallback, FixedPolicy, LocationInfo, Locations,
    ObservedState, Policy, PolicyProvider, Selector,
};
use crate::storage::{LocationId, ObjectId, ObjectStore, SegmentInfo, StorageError};
use crate::util::{caught, even_if_poisoned, random16};

pub use cache::EvictReport;
#[cfg(test)]
pub(crate) use check::BY_POSITION;
pub use check::{CheckReport, HoldOutcome, LastCheck, PeriodicDue};
pub(crate) use checksum::Checksum;
pub use codec::Codec;
pub use compact::{CompactOutcome, CompactReport};
pub use error::DataError;
use extents::{Bytes, Extents};
pub use inspect::{
    BlobStructure, ClauseStatus, FallbackReason, MinCopiesStatus, ObjectDetail, PlacementStatus,
    QuarantinedReplica, Readable, ReplicaInfo, ReplicaLocation, SliceInfo, TileDetail, TileSummary,
};
pub use merge::{Keeper, MergeAsk, MergeCase, MergeReport, MergeState, MergedAt, OldContent};
pub(crate) use pending::delete_problem;
pub use pending::{DeleteProblem, NOTHING_DELETED_WHILE_HELD, PendingDeletes};
pub use quarantine::{
    QuarantineDeleted, QuarantineList, QuarantineReason, QuarantineSelection, QuarantineTotals,
    QuarantinedAt, QuarantinedCopy, Refill,
};
use read::ReadFor;
pub(crate) use read::is_intact;
pub use reclaim::{NotDeleted, ReclaimReport};
pub use reconcile::ReconcileReport;
pub use reconcile::{full_reconcile_requested, request_full_reconcile};
pub use repair::{PAUSE_MIN_MISSING, PAUSE_MIN_PERCENT, RepairPause, ResumeReport, mass_loss};
pub use rewrite::RewriteReport;
pub(crate) use rows::{
    ObjectReplicas, Replica, SliceRow, replicas_judged, replicas_of, takes_replicas, to16,
};
use rows::{
    bump_tile, file_size, object_ids, queue_delete, recompute_live_bytes, release_unreferenced,
    replica_locations, require_blob, tile_rows,
};
pub use survey::{DrainBlockers, DrainWaits, Short, Survey};
pub(crate) use survey::{occupancies, unconfirmed};
pub use undecodable::{Undecodable, undecodable_count};
pub use unreadable::Unconfirmed;
pub(crate) use upload::Purpose;
use upload::{Uploaded, commit_object, still_recordable};
pub use verify::{
    ReplicaCheck, TileCheck, VerifyPhase, VerifyProblem, VerifyReport, VerifyRun, VerifyRuns,
};
pub use waits::{Batch, CHANGED, DeleteWaiting, DroppedReport, WaitKind, WaitingAt, Waits};
#[cfg(test)]
pub(crate) use writes::Written;
use writes::{Background, Committing};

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
    pub reclaim_grace: Duration,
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
            reclaim_grace: Duration::from_secs(5 * 60),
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

impl BlobState {
    /// 还没提交的字节数：脏缓冲加刷出中的。
    fn unsaved(&self) -> u64 {
        self.dirty.bytes() + self.flushing.as_ref().map_or(0, |f| f.bytes())
    }

    /// 刷出失败：刷出中的数据退回脏缓冲，它在下，期间新写的在上。删除已经把两样都丢掉了。
    fn take_back_flushing(&mut self) {
        let Some(taken) = self.flushing.take() else {
            return;
        };
        let mut merged = Arc::unwrap_or_clone(taken);
        for (start, data) in self.dirty.iter() {
            merged.write(start, data);
        }
        self.dirty = merged;
    }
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
    /// 备用存储位置的设置（整个文件系统的，不属于策略）。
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
    /// 各存储位置的合并做得怎样、什么时候再试（见 `merge` 模块）。
    merging: Mutex<merge::Notes>,
    /// 删不掉的旧数据过多久再试。
    delete_rests: Mutex<reclaim::DeleteRests>,
    /// 等待建读缓存的 object（有上限，去重）。
    cache_jobs: Mutex<cache::Jobs>,
    /// 读取时读到损坏的副本的 object，等常驻进程的维护循环核对（有上限，去重，只在内存里）。
    pub(crate) suspects: Mutex<BTreeSet<ObjectId>>,
    /// 修复（核对之后下结论、继续修复）一次只做一个：它们都按暂停的状态决定隔离还是暂缓，
    /// 又会改暂停的状态。检查、继续修复和读到损坏之后的核对在任务登记处里已经互斥，检查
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
            merging: Mutex::default(),
            delete_rests: Mutex::default(),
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
            // 正在合并的占着的，马上还回来。
            let free = free.saturating_add(st.merge.map_or(0, |m| m.copied));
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
                // 刷出它时崩溃的按失败算：别的照样要写下去。
                let done = caught(|| self.flush(id));
                if !matches!(done, Ok(Ok(()) | Err(DataError::BlobNotFound))) {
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

    /// 在内存里的 blob。
    fn in_memory(&self) -> Vec<(BlobId, Arc<Blob>)> {
        let blobs = even_if_poisoned(&self.blobs);
        blobs.iter().map(|(id, b)| (*id, b.clone())).collect()
    }

    /// 还没写到存储位置上的 blob，和各自没写的字节数，按 id 排。有操作中途崩溃过的也在里面。
    pub fn unsaved(&self) -> Vec<(BlobId, u64)> {
        let mut left: Vec<(BlobId, u64)> = self
            .in_memory()
            .into_iter()
            .map(|(id, b)| (id, even_if_poisoned(&b.state).unsaved()))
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
        let grace = self.options.reclaim_grace;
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
        let now = st.unsaved();
        let mut total = even_if_poisoned(&self.dirty_total);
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
                    // 多半是别的 blob：刷出它时崩溃，不能算在这次写入头上。
                    if !matches!(caught(|| self.flush(big)), Ok(Ok(()))) {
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
        self.in_memory()
            .into_iter()
            .map(|(id, b)| (even_if_poisoned(&b.state).dirty.bytes(), id))
            .filter(|(n, _)| *n > 0)
            .max()
            .map(|(_, id)| id)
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
        let grace = self.options.reclaim_grace;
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
    ///
    /// 有操作在这个 blob 上中途崩溃过，照样刷出：缓冲里的是已经收下的写入，刷出只增加 object 和切片，
    /// 不删副本。用到它的别的操作（读、写、截断、删除）不能这样，照旧失败。
    pub fn flush(&self, id: BlobId) -> Result<(), DataError> {
        self.flush_with(id, None).map(|_| ())
    }

    /// 同 [`flush`](Self::flush)，并让 `extra` 与切换元数据在同一次提交里执行，省一次落盘。
    /// 没有要刷出的数据时 `extra` 单独在一个事务里执行。返回 `extra` 是否已执行。
    pub fn flush_with(&self, id: BlobId, extra: Option<&CommitHook>) -> Result<bool, DataError> {
        let known = even_if_poisoned(&self.blobs).get(&id).cloned();
        let blob = known.map_or_else(|| self.blob(id), Ok)?;
        let _gate = even_if_poisoned(&blob.gate);
        let (taken, length) = {
            let mut st = even_if_poisoned(&blob.state);
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            // 拿着 `gate` 却还有刷出中的：上一次刷出中途崩溃留下的，接着刷出。
            st.take_back_flushing();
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
                    let mut st = even_if_poisoned(&blob.state);
                    st.flushing = None;
                    self.account(&mut st);
                }
                // 整理会换掉、删除 object：有操作崩溃过的 blob 不做。
                if blob.gate.is_poisoned() || blob.state.is_poisoned() {
                    return Ok(extra.is_some());
                }
                // 刷出之后 slice 堆积的 tile 马上整理（这是刷出串行位置里的同步整理）；
                // 整理失败不影响这次刷出，留给之后的维护。
                for tile in touched {
                    let _ = self.compact_after_flush(id, tile);
                }
                Ok(extra.is_some())
            }
            Err(e) => {
                let mut st = even_if_poisoned(&blob.state);
                st.take_back_flushing();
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

    /// 元数据库是恢复出来的、恢复之后还没有查完全部存储位置时的恢复后保护（见 [`crate::recovery`]）。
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

    /// 一个存储位置的全部段文件；不是段文件驱动的、没有接入的报错。
    pub fn segments_of(&self, loc: LocationId) -> Result<Vec<SegmentInfo>, StorageError> {
        self.store(loc).ok_or(StorageError::Unavailable)?.segments()
    }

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
        self.merging_detached(id);
    }

    /// 运行中接入一个新的存储位置。已经接入的存储位置不能重复接入。
    pub fn attach(&self, id: LocationId, store: Arc<dyn ObjectStore>) -> bool {
        let mut stores = self.stores.write().unwrap();
        if stores.iter().any(|(i, _)| *i == id) {
            return false;
        }
        stores.push((id, store));
        drop(stores);
        self.merging_reattached(id);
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
