//! 后台任务：在常驻进程里执行的维护（调和、回收、淘汰缓存、完整性检查）的登记处。
//!
//! 进行中的任务带着进度和取消的请求；结束的任务留最近若干条。同一组的任务同时只有一个。
//! 手动开始的任务用 [`Tasks::submit`] 交给登记处：同组的任务在跑时排在后面，和排着的一模一样的
//! 那次合并，等前面的结束由登记处在新线程里开始。常驻进程的维护循环用 [`Tasks::begin`]，同组的
//! 任务在跑（或者有手动开始的排着）时被拒绝，它自己过一会儿再试。网页、命令行和常驻进程的维护循环共用一个登记处；维护循环还在这里登记它定期做的
//! 任务多久做一次、下次什么时候做。
//! 用 [`Tasks::open`] 打开的登记处把任务记在元数据库里（开始时记下，结束时补上结果），只留最近
//! 结束的 [`KEEP`] 条；常驻进程停止时被要求停下的、排着没开始的记成“被中断”，没来得及记下结果
//! 就退出了的，下次打开时记成“被中断”。被中断的任务不自动重做。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::params;

use crate::data::{
    CheckReport, CompactReport, DataError, DataLayer, DeleteWaiting, DroppedReport, EvictReport,
    HoldOutcome, MergeAsk, ReclaimReport, ReconcileReport, ResumeReport,
};
use crate::events::Events;
use crate::locations::{self, ControlError};
use crate::meta::Meta;
use crate::storage::LocationId;
use crate::util::now_ms;

/// 留多少条已经结束的任务。
pub const KEEP: usize = 500;

/// 任务的种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Reconcile,
    Reclaim,
    Evict,
    Check,
    /// 继续修复一个暂停了自动修复的存储位置。要指定存储位置，不经 [`execute`] 执行。
    ResumeRepair,
    /// 读到损坏之后的核对：常驻进程核对读取时读到损坏的副本的那些 object，按检查的规则修复。
    Recheck,
    /// 一轮定期检查：常驻进程核对到期的副本，按检查的规则修复。
    PeriodicCheck,
    /// 手动整理：整理整个文件系统里达到触发条件的 tile。
    Compact,
    /// 对已有文件应用新文件规则：按用户确认过的改动给一个目录下的文件改标签。只由用户开始，
    /// 不经 [`execute`] 执行。
    ApplyRules,
    /// 元数据库快照：取一份快照放到各存储位置（见 [`crate::snapshot`]）。
    Snapshot,
    /// 不等了，直接删：把等一个存储位置上线、好确认完好的副本不等就删。只由用户开始，要带上看过的是
    /// 哪一批，不经 [`execute`] 执行。
    DeleteWaiting,
    /// 存储位置测速（见 [`crate::benchmark`]）。只由用户开始，要指定存储位置，不经 [`execute`] 执行。
    Benchmark,
    /// 重写副本：启用、停用加密或换了密钥之后，把已有的副本换成现在的方式。
    Rewrite,
    /// 合并：腾出删掉了、还占着的空间（见 `data/merge`）。进度的单位是 KiB。
    Merge,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "reconcile" => Kind::Reconcile,
            "reclaim" => Kind::Reclaim,
            "evict" => Kind::Evict,
            "check" => Kind::Check,
            "resume-repair" => Kind::ResumeRepair,
            "recheck" => Kind::Recheck,
            "periodic-check" => Kind::PeriodicCheck,
            "compact" => Kind::Compact,
            "apply-rules" => Kind::ApplyRules,
            "snapshot" => Kind::Snapshot,
            "delete-waiting" => Kind::DeleteWaiting,
            "benchmark" => Kind::Benchmark,
            "rewrite" => Kind::Rewrite,
            "merge" => Kind::Merge,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Reconcile => "reconcile",
            Kind::Reclaim => "reclaim",
            Kind::Evict => "evict",
            Kind::Check => "check",
            Kind::ResumeRepair => "resume-repair",
            Kind::Recheck => "recheck",
            Kind::PeriodicCheck => "periodic-check",
            Kind::Compact => "compact",
            Kind::ApplyRules => "apply-rules",
            Kind::Snapshot => "snapshot",
            Kind::DeleteWaiting => "delete-waiting",
            Kind::Benchmark => "benchmark",
            Kind::Rewrite => "rewrite",
            Kind::Merge => "merge",
        }
    }

    /// 给人看的名字。
    pub fn label(self) -> &'static str {
        match self {
            Kind::Reconcile => "调和",
            Kind::Reclaim => "回收",
            Kind::Evict => "淘汰缓存",
            Kind::Check => "完整性检查",
            Kind::ResumeRepair => "继续修复",
            Kind::Recheck => "读到损坏之后的核对",
            Kind::PeriodicCheck => "定期检查",
            Kind::Compact => "整理",
            Kind::ApplyRules => "对已有文件应用新文件规则",
            Kind::Snapshot => "元数据库快照",
            Kind::DeleteWaiting => "不等了，直接删",
            Kind::Benchmark => "测速",
            Kind::Rewrite => "重写副本",
            Kind::Merge => "合并",
        }
    }

    /// 能限速的任务：读写数据的（调和复制副本，检查类的读出副本，调和和淘汰缓存在删之前读出剩下的
    /// 副本核对）。回收只删东西，不限速；测速限了速就测不出来。
    pub fn limitable(self) -> bool {
        !matches!(self, Kind::Reclaim | Kind::ApplyRules | Kind::Benchmark)
    }

    /// 不能限速的说明。
    fn not_limitable(self) -> DataError {
        let label = self.label();
        DataError::Invalid(if self == Kind::Benchmark {
            format!("{label}要量出能有多快，不能限速")
        } else {
            format!("{label}只删除东西，不读写数据，不能限速")
        })
    }

    /// 排着的同一种任务能不能并成一次：对已有文件应用新文件规则每次带着用户挑选的改动，不等了直接删
    /// 带着看过的那一批，不能并。
    fn mergeable(self) -> bool {
        !matches!(self, Kind::ApplyRules | Kind::DeleteWaiting)
    }

    /// 同一组的任务不同时跑：检查、定期检查、继续修复和读到损坏之后的核对都会隔离副本、改暂停
    /// 的状态，算一组。
    fn group(self) -> u8 {
        match self {
            Kind::Reconcile => 0,
            Kind::Reclaim => 1,
            Kind::Evict => 2,
            Kind::Check | Kind::ResumeRepair | Kind::Recheck | Kind::PeriodicCheck => 3,
            Kind::Compact => 4,
            Kind::ApplyRules => 5,
            Kind::Snapshot => 6,
            Kind::DeleteWaiting => 7,
            // 同时只测一个：两个一起测会互相影响。
            Kind::Benchmark => 8,
            Kind::Rewrite => 9,
            // 一个存储位置上同时只合并一次。
            Kind::Merge => 10,
        }
    }
}

/// 谁发起的任务。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// 用户手动开始的（网页、接口）。
    Manual,
    /// 常驻进程的维护循环自己发起的。
    Auto,
}

impl Origin {
    pub fn name(self) -> &'static str {
        match self {
            Origin::Manual => "manual",
            Origin::Auto => "auto",
        }
    }
}

/// 常驻进程定期做的一种任务：多久做一次，下次什么时候做。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    pub kind: Kind,
    pub every_ms: u64,
    /// 下次做的时间（毫秒）。已经过了的表示到期了，在等同一组的任务结束。
    pub next_at_ms: u64,
}

/// 一个进行中的任务。
#[derive(Debug)]
pub struct Task {
    pub id: u64,
    pub kind: Kind,
    pub origin: Origin,
    /// 同种任务里它针对什么（继续修复、不等了直接删的存储位置名）；没有是 `None`。
    pub target: Option<String>,
    /// 开始的时间（毫秒）。
    pub started_at_ms: u64,
    /// 进度：已经处理的份数和总数；总数为 0 表示这种任务不报进度。
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
    /// 暂停着：在下一个取消点等，直到继续或取消。
    paused: AtomicBool,
    /// 暂停已经生效：停在了两份之间（要求暂停之后，手上那一份做完之前是假）。
    pause_reached: AtomicBool,
    /// 限速：每秒最多读写多少字节，0 是不限。
    limit: AtomicU64,
    /// 已经读写的字节数（经存储管理器，在执行它的线程里）。
    moved: AtomicU64,
    /// 限速用的额度：还能读写多少字节、上次补额度的时间；`None` 是还没开始计。
    bucket: Mutex<Option<(f64, std::time::Instant)>>,
}

impl Task {
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// 已经要求取消，等它停下。
    pub fn cancelling(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// 要求它停下：它在下一个取消点停下。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// 暂停已经生效：停在了两份之间。暂停之后、手上那一份做完之前是假。
    pub fn pause_reached(&self) -> bool {
        self.pause_reached.load(Ordering::Relaxed)
    }

    /// 暂停或继续：暂停的任务在下一个取消点（两份之间）等着。
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// 限速（每秒字节数），`None` 是不限。
    pub fn limit(&self) -> Option<u64> {
        Some(self.limit.load(Ordering::Relaxed)).filter(|&l| l > 0)
    }

    fn set_limit(&self, limit: Option<u64>) {
        self.limit.store(limit.unwrap_or(0), Ordering::Relaxed);
    }

    /// 已经读写的字节数。
    pub fn moved(&self) -> u64 {
        self.moved.load(Ordering::Relaxed)
    }

    /// 交给数据层的进度回调：记下进度，返回假表示要求取消。只能在执行这个任务的线程里调用：
    /// 它按这个线程读写的字节数限速（超出额度就在这里等），暂停时也在这里等。
    pub fn progress(&self, done: usize, total: usize) -> bool {
        self.done.store(done as u64, Ordering::Relaxed);
        self.total.store(total as u64, Ordering::Relaxed);
        self.throttle();
        let mut was_paused = false;
        while self.paused() && !self.cancelling() {
            was_paused = true;
            self.pause_reached.store(true, Ordering::Relaxed);
            std::thread::sleep(PAUSE_POLL);
        }
        self.pause_reached.store(false, Ordering::Relaxed);
        // 暂停期间不攒额度：继续之后不会一下子超出限速。
        if was_paused
            && let Some((_, at)) = &mut *self.bucket.lock().unwrap_or_else(|e| e.into_inner())
        {
            *at = std::time::Instant::now();
        }
        !self.cancelling()
    }

    /// 按限速等：额度按每秒 `limit` 字节补，最多攒一秒的；读写超出额度就等到补回来。等的时候
    /// 每隔一会儿重新看一次限速：限速去掉了马上不等，改了按新的限速补额度。
    fn throttle(&self) {
        let bytes = crate::storage::meter::take();
        let mut owed = bytes as f64;
        {
            let mut bucket = self.bucket.lock().unwrap_or_else(|e| e.into_inner());
            if bucket.is_none() {
                // 第一次：之前这个线程读写的不算这个任务的。
                *bucket = Some((0.0, std::time::Instant::now()));
                return;
            }
        }
        self.moved.fetch_add(bytes, Ordering::Relaxed);
        while !self.cancelling() {
            let mut bucket = self.bucket.lock().unwrap_or_else(|e| e.into_inner());
            let Some((credit, at)) = &mut *bucket else {
                return;
            };
            let now = std::time::Instant::now();
            let Some(limit) = self.limit() else {
                *credit = 0.0;
                *at = now;
                return;
            };
            let limit = limit as f64;
            *credit = (*credit + now.duration_since(*at).as_secs_f64() * limit)
                .min(limit * BURST.as_secs_f64())
                - owed;
            owed = 0.0;
            *at = now;
            if *credit >= 0.0 {
                return;
            }
            let wait = Duration::from_secs_f64(-*credit / limit);
            drop(bucket);
            std::thread::sleep(wait.min(PAUSE_POLL));
        }
    }
}

/// 暂停或等限速时多久看一次要不要继续、有没有被取消。
const PAUSE_POLL: Duration = Duration::from_millis(100);

/// 限速时最多攒多少时间的额度。
const BURST: Duration = Duration::from_secs(1);

/// 记在文件系统设置里的一种任务的限速的键。
fn limit_key(kind: Kind) -> String {
    format!("task_limit.{}", kind.name())
}

/// 每种任务的限速（每秒字节数），没有设的不在里面。
pub fn limits(meta: &Meta) -> Result<Vec<(Kind, u64)>, DataError> {
    meta.with(|c| {
        let mut stmt = c.prepare("SELECT key, value FROM param WHERE key LIKE 'task_limit.%'")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut v = Vec::new();
        for row in rows {
            let (k, value) = row?;
            if let (Some(kind), Ok(n)) = (
                k.strip_prefix("task_limit.").and_then(Kind::parse),
                value.parse::<u64>(),
            ) && n > 0
            {
                v.push((kind, n));
            }
        }
        v.sort();
        Ok(v)
    })
}

/// 设置一种任务的限速，`None` 是不限。
pub fn set_limit(meta: &Meta, kind: Kind, limit: Option<u64>) -> Result<(), DataError> {
    if !kind.limitable() {
        return Err(kind.not_limitable());
    }
    let limit = limit.filter(|&l| l > 0).map(|l| l.to_string());
    meta.put_param(&limit_key(kind), limit.as_deref())
}

/// 一个结束了的任务。
#[derive(Clone, Debug)]
pub struct Finished {
    pub id: u64,
    pub kind: Kind,
    pub origin: Origin,
    pub target: Option<String>,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    pub ok: bool,
    pub cancelled: bool,
    /// 常驻进程停止（或者意外退出）时被中断：进行中的停在两份之间，排着的没有开始。不自动重做。
    pub interrupted: bool,
    /// 结果的一句话；失败时是原因。
    pub message: String,
    /// 检查类的任务发现的没有好副本的 object 数。只在这次运行里记着：从元数据库读出来的记录
    /// 是 0（结果的那句话里有）。并进这个任务的那一方靠它判断失败。
    pub lost: usize,
}

impl Finished {
    /// 记进元数据库的结果：ok、failed、cancelled、interrupted。
    fn outcome(&self) -> &'static str {
        if self.interrupted {
            "interrupted"
        } else if !self.ok {
            "failed"
        } else if self.cancelled {
            "cancelled"
        } else {
            "ok"
        }
    }
}

/// 手动开始的任务要做的事：在登记处给它开的线程里执行，拿着登记处里的任务（报进度、看取消）。
pub type Job = Box<dyn FnOnce(&Task) -> Result<Report, DataError> + Send>;

/// 一个排着的任务：同组的任务在跑，等它结束再开始。
pub struct Queued {
    pub id: u64,
    pub kind: Kind,
    pub origin: Origin,
    pub target: Option<String>,
    /// 交给登记处的时间（毫秒）。
    pub queued_at_ms: u64,
    job: Job,
}

/// 排着的任务给人看的样子（不带要做的事）。
#[derive(Clone, Debug)]
pub struct QueuedInfo {
    pub id: u64,
    pub kind: Kind,
    pub origin: Origin,
    pub target: Option<String>,
    pub queued_at_ms: u64,
}

/// [`Tasks::submit`] 的结果：任务的编号，是马上开始了还是排着，排着的是不是并进了原来排着的那一次。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Submitted {
    pub id: u64,
    pub queued: bool,
    pub merged: bool,
}

/// 一个任务现在怎样。
#[derive(Clone, Debug)]
pub enum Status {
    Queued(QueuedInfo),
    Running(Arc<Task>),
    Finished(Finished),
    /// 没有这个任务，或者它结束得早、记录已经不在了。
    Unknown,
}

/// 同一组的任务已经在进行：是哪一种、谁发起的。
#[derive(Debug)]
pub struct Busy {
    pub kind: Kind,
    pub origin: Origin,
}

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}正在进行，等它结束", self.kind.label())
    }
}

/// 没有这个进行中的任务（可能已经结束）。
#[derive(Debug, PartialEq, Eq)]
pub struct NotRunning;

/// 一个任务做完的结果。
#[derive(Clone, Debug)]
pub enum Report {
    Reconcile(ReconcileReport),
    Reclaim(ReclaimReport),
    Evict(EvictReport),
    /// 检查，做完时已经修复。
    Check(CheckReport),
    ResumeRepair(ResumeReport),
    /// 读到损坏之后的核对，做完时已经修复。
    Recheck(CheckReport),
    /// 一轮定期检查，做完时已经修复。
    PeriodicCheck(CheckReport),
    Compact(CompactReport),
    ApplyRules(crate::naming::ApplyReport),
    Snapshot(crate::snapshot::SnapshotReport),
    DeleteWaiting(DroppedReport),
    Benchmark(crate::benchmark::BenchmarkReport),
    Rewrite(crate::data::RewriteReport),
    Merge(crate::data::MergeReport),
}

impl Report {
    /// 中途被取消，只做了一部分。
    pub fn cancelled(&self) -> bool {
        match self {
            Report::Reconcile(r) => r.cancelled,
            Report::Reclaim(r) => r.cancelled,
            Report::Evict(r) => r.cancelled,
            Report::Check(r) | Report::Recheck(r) | Report::PeriodicCheck(r) => r.cancelled,
            Report::ResumeRepair(r) => r.cancelled,
            Report::Compact(r) => r.cancelled,
            Report::ApplyRules(r) => r.cancelled,
            Report::Snapshot(r) => r.cancelled,
            Report::DeleteWaiting(r) => r.cancelled,
            Report::Benchmark(r) => r.result.is_none(),
            Report::Rewrite(r) => r.cancelled,
            Report::Merge(r) => r.cancelled,
        }
    }

    /// 检查类的任务发现的没有好副本的 object 数；别的任务是 0。
    pub fn lost_objects(&self) -> usize {
        match self {
            Report::Check(r) | Report::Recheck(r) | Report::PeriodicCheck(r) => r.lost.len(),
            _ => 0,
        }
    }

    /// 改动了什么：复制、移除、删除、淘汰了东西，或者调和时有 object 出错。检查总算改动了
    /// （它记下了“上次检查”）。读到损坏之后的核对只在隔离或恢复了副本、暂缓修复了副本或者
    /// 发现了丢失的 object 时算：只是核对了一遍、结论和原来一样的不算。
    pub fn changed_anything(&self) -> bool {
        match self {
            Report::Reconcile(r) => r.copied + r.removed + r.protected + r.failed > 0,
            Report::Reclaim(r) => r.removed > 0,
            Report::Evict(r) => r.evicted > 0,
            Report::Check(_) => true,
            // 只在有到期的副本时才做，核对了就留着（一天最多一轮）。
            Report::PeriodicCheck(r) => r.checked + r.unreachable > 0,
            Report::ResumeRepair(r) => r.checked > 0,
            Report::Recheck(r) => {
                r.changed_replicas()
                    || r.held > 0
                    || r.lost.len() + r.unopened.len() > 0
                    || !r.undecodable.is_empty()
            }
            Report::Compact(r) => r.compacted + r.compressed + r.failed > 0,
            Report::ApplyRules(r) => r.applied > 0,
            // 每一次都留着：设置页和任务页要看得到快照做没做、放到了哪里。
            Report::Snapshot(_) | Report::DeleteWaiting(_) | Report::Benchmark(_) => true,
            Report::Rewrite(r) => r.rewritten + r.damaged + r.failed > 0,
            // 只是又试了一次、还是合并不了的不留：原因在存储位置的状态里一直看得到。
            Report::Merge(r) => r.at.iter().any(|a| a.freed + a.copied > 0),
        }
    }

    /// 做完之后要马上调和：检查隔离或恢复了副本，要补齐或移除多余的副本。
    pub fn wants_reconcile(&self) -> bool {
        match self {
            Report::Check(r) | Report::Recheck(r) | Report::PeriodicCheck(r) => {
                !r.cancelled && r.changed_replicas()
            }
            // 取消之前隔离了的也要补。
            Report::ResumeRepair(r) => r.changed_replicas(),
            _ => false,
        }
    }

    /// 给人看的一句话。
    pub fn message(&self) -> String {
        let cancelled = if self.cancelled() { "已取消，" } else { "" };
        match self {
            Report::ApplyRules(r) => r.message(),
            Report::Snapshot(r) => r.message(),
            Report::DeleteWaiting(r) => format!("{cancelled}{}", r.message()),
            Report::Benchmark(r) => r.message(),
            Report::Rewrite(r) => format!("{cancelled}{}", r.message()),
            Report::Merge(r) => format!("{cancelled}{}", r.message()),
            Report::Reconcile(r) => format!(
                "{cancelled}调和：看了 {} 个 object，复制 {}，移除 {}，未达成 {}，出错 {}{}",
                r.checked,
                r.copied,
                r.removed,
                r.unsatisfied,
                r.failed,
                r.protected_note()
            ),
            Report::Reclaim(r) if r.held => format!("没有回收：{}", crate::recovery::HELD),
            Report::Reclaim(r) => format!(
                "{cancelled}回收了 {} 个 object{}",
                r.removed,
                r.failed_note()
            ),
            Report::Evict(r) => format!("{cancelled}{}", r.message()),
            Report::Check(r) => format!(
                "{cancelled}核对 {} 份副本{}：丢失 {}，损坏 {}，读不到 {}，隔离 {}{}{}{}{}",
                r.checked,
                r.earlier_note(),
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable,
                r.quarantined_count,
                if r.restored > 0 {
                    format!("，{} 份被隔离的副本又通过核对，已恢复", r.restored)
                } else {
                    String::new()
                },
                refound_note(r),
                undecodable_note(r) + &lost_note(r),
                paused_note(r)
            ),
            Report::Recheck(r) => format!(
                "{cancelled}读到损坏之后核对 {} 份副本：丢失 {}，损坏 {}，读不到 {}，隔离 {}{}{}{}",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable,
                r.quarantined_count,
                refound_note(r),
                undecodable_note(r) + &lost_note(r),
                paused_note(r)
            ),
            Report::PeriodicCheck(r) => format!(
                "{cancelled}定期检查核对 {} 份副本：丢失 {}，损坏 {}，读不到 {}，隔离 {}{}{}{}",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable,
                r.quarantined_count,
                refound_note(r),
                undecodable_note(r) + &lost_note(r),
                paused_note(r)
            ),
            Report::Compact(r) => format!(
                "{cancelled}整理：看了 {} 个 tile，整理了 {}{}{}{}",
                r.checked,
                r.compacted,
                if r.conflicts > 0 {
                    format!("，{} 个整理期间有写入、这次放弃", r.conflicts)
                } else {
                    String::new()
                },
                match &r.first_error {
                    Some(e) => format!("，{} 个没做成（{e}）", r.failed),
                    None => String::new(),
                },
                compressed_note(r)
            ),
            Report::ResumeRepair(r) => format!(
                "{cancelled}继续修复：处理 {} 份暂缓修复的副本，隔离 {}，又通过核对 {}，没有另一份好副本 {}，读不到 {}",
                r.checked, r.quarantined_count, r.fine, r.unrepairable, r.unreachable
            ),
        }
    }
}

/// 手动整理压缩了原样存着的 object 时补的一句。
fn compressed_note(r: &CompactReport) -> String {
    let mut out = String::new();
    if r.compressed > 0 {
        out += &format!(
            "；压缩了 {} 个原来没有压缩的 object，每份副本省下 {}",
            r.compressed,
            crate::reserve::size_text(r.saved_bytes)
        );
    }
    if r.too_recent > 0 {
        out += &format!("；{} 个没有压缩的一天之内改过，这次先不压", r.too_recent);
    }
    if r.stopped {
        out += "；新的写不下，后面的没有再压：旧的几分钟后回收、放出空间，之后再整理会接着压";
    }
    out
}

/// 检查在别的存储位置上找回了副本时补的一句。
fn refound_note(r: &CheckReport) -> String {
    if r.refound.is_empty() {
        String::new()
    } else {
        format!(
            "，在别的存储位置上找回 {} 份没有记录的副本",
            r.refound.len()
        )
    }
}

/// 检查发现有 object 副本完好、却解不开时补的一句。
fn undecodable_note(r: &CheckReport) -> String {
    match r.undecodable.len() {
        0 => String::new(),
        n => format!("；{n} 个 object 的副本完好，但解不开，读不出来"),
    }
}

/// 检查发现有 object 没有好副本时补的一句。
fn lost_note(r: &CheckReport) -> String {
    let mut out = String::new();
    if !r.lost.is_empty() {
        out += &format!("；{} 个 object 没有好副本，数据已丢失", r.lost.len());
    }
    if let Some((_, why)) = r.unopened.first() {
        out += &format!(
            "；{} 个 object 现在读不出来，副本坏了，旁边还有一个文件说不准好不好：{why}",
            r.unopened.len()
        );
    }
    if !r.unsure.is_empty() {
        out += &format!(
            "；{} 个 object 现在没有找到好副本，可能在没查到的存储位置上",
            r.unsure.len()
        );
    }
    match &r.hold {
        Some(HoldOutcome::Released) => out += "；恢复之后的检查查过了全部存储位置，恢复后保护解除",
        Some(HoldOutcome::Waiting(names)) => {
            out += &format!(
                "；这些存储位置没有查全：{}，恢复后保护还在",
                names.join("、")
            );
        }
        None => {}
    }
    out
}

/// 检查之后有存储位置暂停了自动修复时补的一句。
fn paused_note(r: &CheckReport) -> String {
    if r.paused.is_empty() {
        return String::new();
    }
    format!(
        "；{} 个存储位置一次丢失大量副本，暂停了对它们的自动修复，{} 份有问题的副本没有隔离",
        r.paused.len(),
        r.held
    )
}

/// 请常驻进程的维护循环尽快做一种任务。
pub type Requester = Arc<dyn Fn(Kind) + Send + Sync>;

#[derive(Default)]
struct State {
    next_id: u64,
    running: Vec<Arc<Task>>,
    /// 手动开始、在等同组的任务结束的，先交来的在前。
    queued: Vec<Queued>,
    finished: VecDeque<Finished>,
    schedules: Vec<Schedule>,
    /// 维护循环在运行时，由它登记。
    requester: Option<Requester>,
    /// 记任务的元数据库；没有时只在内存里。
    store: Option<Arc<Meta>>,
    /// 常驻进程在停止：这之后被取消的任务记成被中断。
    stopping: bool,
    /// 每种任务的限速（每秒字节数）；开始的任务按它限速。
    limits: std::collections::HashMap<Kind, u64>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// 有任务结束时通知等结果的一方。
    ended: Condvar,
}

#[derive(Default)]
pub struct Tasks {
    state: Arc<Shared>,
}

/// 任务异常退出（比如程序错误导致执行它的线程中止）时记下的原因。
pub const ABORTED: &str = "中途异常退出";

/// 不管别的线程在持锁时有没有异常退出都照样取用：登记处的每次改动都在锁里一步做完，
/// 不会留下做了一半的状态。
fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一个正在执行的任务，由 [`Tasks::begin`] 交给执行它的一方。用 [`Running::end`] 记下结果；
/// 没有记下结果就被丢掉（执行它的线程异常退出）时，记成失败，原因是 [`ABORTED`]，
/// 这样它不会一直占着“进行中”，同组的任务也能再开始。
pub struct Running {
    task: Arc<Task>,
    state: Arc<Shared>,
    ended: bool,
}

impl std::ops::Deref for Running {
    type Target = Task;
    fn deref(&self) -> &Task {
        &self.task
    }
}

impl Running {
    /// 任务结束：从进行中移到结束的列表里。
    pub fn end(mut self, result: &Result<Report, DataError>) {
        self.ended = true;
        let (ok, cancelled, lost, message) = match result {
            Ok(r) => (true, r.cancelled(), r.lost_objects(), r.message()),
            Err(e) => (false, false, 0, e.to_string()),
        };
        // 常驻进程发起、做完了却什么也没改的不留：它们每隔一两分钟就有一次，留着会把手动
        // 开始的任务的结果挤出列表。
        let idle_run = self.task.origin == Origin::Auto
            && matches!(result, Ok(r) if !r.cancelled() && !r.changed_anything());
        finish(
            &self.state,
            &self.task,
            (ok, cancelled, lost),
            message,
            idle_run,
        );
        // 修复改动了副本表：马上调和，不等下一轮。在登记处的锁外面请求，维护循环收到请求时
        // 要拿它自己的锁。
        if matches!(result, Ok(r) if r.wants_reconcile()) {
            request(&self.state, Kind::Reconcile);
        }
    }

    /// 要求取消的句柄，给要在别处取消它的一方（常驻进程停止时）。
    pub fn task(&self) -> &Arc<Task> {
        &self.task
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.ended {
            finish(
                &self.state,
                &self.task,
                (false, false, 0),
                ABORTED.to_string(),
                false,
            );
        }
    }
}

fn finish(
    shared: &Arc<Shared>,
    task: &Task,
    (ok, cancelled, lost): (bool, bool, usize),
    message: String,
    drop_record: bool,
) {
    let mut st = lock(shared);
    st.running.retain(|t| t.id != task.id);
    let done = (!drop_record).then(|| {
        // 常驻进程停止时要求停下的：记成被中断。
        let interrupted = st.stopping && cancelled;
        let f = Finished {
            id: task.id,
            kind: task.kind,
            origin: task.origin,
            target: task.target.clone(),
            started_at_ms: task.started_at_ms,
            finished_at_ms: now_ms(),
            ok,
            cancelled,
            interrupted,
            lost,
            message: if interrupted {
                format!("服务停止，被中断（{message}）")
            } else {
                message
            },
        };
        record(&mut st, f.clone());
        f
    });
    // 在同一把锁里开始排着的：维护循环不会在这中间抢先开始同组的任务。
    let next = start_queued(&mut st, shared);
    let store = st.store.clone();
    drop(st);
    if let Some(meta) = &store {
        match &done {
            Some(f) => save_end(meta, f),
            None => save_drop(meta, task.id),
        }
        for (run, _) in &next {
            save_start(meta, run);
        }
    }
    shared.ended.notify_all();
    for (run, job) in next {
        spawn(run, job);
    }
}

/// 记进元数据库时出错：任务照常进行，只在标准错误上说一句。
fn report_save_error(r: Result<(), DataError>) {
    if let Err(e) = r {
        eprintln!("后台任务的记录没能写进元数据库：{e}");
    }
}

/// 记下一个开始的任务，还没有结果：没来得及补上结果就退出的，下次打开时记成被中断。
fn save_start(meta: &Meta, t: &Task) {
    report_save_error(meta.with(|c| {
        c.execute(
            "INSERT OR REPLACE INTO task_record(id, kind, origin, target, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                t.id as i64,
                t.kind.name(),
                t.origin.name(),
                t.target,
                t.started_at_ms as i64
            ],
        )?;
        Ok(())
    }));
}

/// 记下一个结束的任务，只留最近结束的 [`KEEP`] 条。
fn save_end(meta: &Meta, f: &Finished) {
    report_save_error(meta.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO task_record(id, kind, origin, target, started_at, finished_at,
                                                outcome, message)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                f.id as i64,
                f.kind.name(),
                f.origin.name(),
                f.target,
                f.started_at_ms as i64,
                f.finished_at_ms as i64,
                f.outcome(),
                f.message
            ],
        )?;
        tx.execute(
            "DELETE FROM task_record WHERE outcome IS NOT NULL AND id NOT IN
               (SELECT id FROM task_record WHERE outcome IS NOT NULL
                ORDER BY finished_at DESC, id DESC LIMIT ?1)",
            params![KEEP as i64],
        )?;
        tx.commit()?;
        Ok(())
    }));
}

/// 去掉一个不留的任务（常驻进程发起、什么也没改的）。
fn save_drop(meta: &Meta, id: u64) {
    report_save_error(meta.with(|c| {
        c.execute("DELETE FROM task_record WHERE id = ?1", params![id as i64])?;
        Ok(())
    }));
}

/// 从元数据库读出留着的结束的任务，旧的在前；之前没来得及记下结果的先记成被中断。
fn load(meta: &Meta, mark: bool) -> Result<(u64, VecDeque<Finished>), DataError> {
    meta.with(|c| {
        let tx = c.transaction()?;
        if mark {
            tx.execute(
                "UPDATE task_record SET outcome = 'interrupted', finished_at = started_at,
                        message = ?1
                 WHERE outcome IS NULL",
                params![INTERRUPTED_UNCLEAN],
            )?;
        }
        let max: i64 = tx.query_row("SELECT COALESCE(MAX(id), 0) FROM task_record", [], |r| {
            r.get(0)
        })?;
        let mut list = VecDeque::new();
        {
            let mut stmt = tx.prepare(
                "SELECT id, kind, origin, target, started_at, COALESCE(finished_at, started_at),
                        COALESCE(outcome, 'interrupted'), COALESCE(message, ?2)
                 FROM task_record
                 ORDER BY COALESCE(finished_at, started_at) DESC, id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![KEEP as i64, INTERRUPTED_UNCLEAN], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })?;
            for row in rows {
                let (id, kind, origin, target, started, finished, outcome, message) = row?;
                // 读不懂的种类：跳过。
                let Some(kind) = Kind::parse(&kind) else {
                    continue;
                };
                list.push_front(Finished {
                    id: id as u64,
                    kind,
                    origin: if origin == "auto" {
                        Origin::Auto
                    } else {
                        Origin::Manual
                    },
                    target,
                    started_at_ms: started as u64,
                    finished_at_ms: finished as u64,
                    ok: outcome == "ok" || outcome == "cancelled",
                    cancelled: outcome == "cancelled",
                    interrupted: outcome == "interrupted",
                    message: message.unwrap_or_default(),
                    lost: 0,
                });
            }
        }
        tx.commit()?;
        Ok((max as u64, list))
    })
}

/// 常驻进程上次没有正常停止、任务没来得及记下结果时的说法。
pub const INTERRUPTED_UNCLEAN: &str = "服务没有正常停止，被中断";

fn record(st: &mut State, f: Finished) {
    st.finished.push_back(f);
    while st.finished.len() > KEEP {
        st.finished.pop_front();
    }
}

/// 登记一个开始的任务（调用方已经确认同组没有在跑的）。
fn start_locked(
    st: &mut State,
    shared: &Arc<Shared>,
    id: u64,
    kind: Kind,
    origin: Origin,
    target: Option<String>,
) -> Running {
    let task = Arc::new(Task {
        id,
        kind,
        origin,
        target,
        started_at_ms: now_ms(),
        done: AtomicU64::new(0),
        total: AtomicU64::new(0),
        cancel: AtomicBool::new(false),
        paused: AtomicBool::new(false),
        pause_reached: AtomicBool::new(false),
        limit: AtomicU64::new(st.limits.get(&kind).copied().unwrap_or(0)),
        moved: AtomicU64::new(0),
        bucket: Mutex::new(None),
    });
    st.running.push(task.clone());
    Running {
        task,
        state: shared.clone(),
        ended: false,
    }
}

/// 排着的任务里，同组没有在跑的，按交来的先后开始（每组一个）。返回要开线程执行的。
fn start_queued(st: &mut State, shared: &Arc<Shared>) -> Vec<(Running, Job)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < st.queued.len() {
        let group = st.queued[i].kind.group();
        if st.running.iter().any(|t| t.kind.group() == group) {
            i += 1;
            continue;
        }
        let q = st.queued.remove(i);
        let run = start_locked(st, shared, q.id, q.kind, q.origin, q.target);
        out.push((run, q.job));
    }
    out
}

/// 在新线程里执行一个已经登记为开始的任务。线程异常退出时 `run` 被丢掉，记成失败。
fn spawn(run: Running, job: Job) {
    std::thread::spawn(move || {
        let result = job(&run);
        run.end(&result);
    });
}

/// 请维护循环尽快做一次 `kind`。没有维护循环时返回假。
fn request(state: &Shared, kind: Kind) -> bool {
    let requester = lock(state).requester.clone();
    match requester {
        Some(r) => {
            r(kind);
            true
        }
        None => false,
    }
}

impl Tasks {
    /// 把任务记在元数据库里的登记处（常驻进程用）：读出留着的结束的任务，编号接着往下排；
    /// 上次没来得及记下结果的记成被中断。
    pub fn open(meta: Arc<Meta>) -> Result<Self, DataError> {
        let (max, finished) = load(&meta, true)?;
        let tasks = Self::default();
        {
            let mut st = lock(&tasks.state);
            st.next_id = max;
            st.finished = finished;
            st.limits = limits(&meta)?.into_iter().collect();
            st.store = Some(meta);
        }
        Ok(tasks)
    }

    /// 登记一个开始的任务（常驻进程的维护循环用）。同一组的任务在进行、或者有手动开始的排着
    /// 时拒绝。
    pub fn begin(&self, kind: Kind, origin: Origin) -> Result<Running, Busy> {
        let mut st = lock(&self.state);
        let busy = st
            .running
            .iter()
            .find(|t| t.kind.group() == kind.group())
            .map(|t| (t.kind, t.origin))
            .or_else(|| {
                st.queued
                    .iter()
                    .find(|q| q.kind.group() == kind.group())
                    .map(|q| (q.kind, q.origin))
            });
        if let Some((kind, origin)) = busy {
            return Err(Busy { kind, origin });
        }
        st.next_id += 1;
        let id = st.next_id;
        let run = start_locked(&mut st, &self.state, id, kind, origin, None);
        let store = st.store.clone();
        drop(st);
        if let Some(meta) = &store {
            save_start(meta, &run);
        }
        Ok(run)
    }

    /// 在当前线程里执行一个任务并登记，做完才返回。同一组的任务已经在进行时拒绝，不排队。
    pub fn run(
        &self,
        layer: &DataLayer,
        kind: Kind,
        origin: Origin,
    ) -> Result<Result<Report, DataError>, Busy> {
        let task = self.begin(kind, origin)?;
        let result = execute(layer, kind, &mut |done, total| task.progress(done, total));
        task.end(&result);
        Ok(result)
    }

    /// 用户开始的任务都从这里交来，结果记进后台事件。`target` 是它针对什么。
    pub fn start(
        &self,
        events: &Arc<Events>,
        kind: Kind,
        target: Option<&str>,
        work: impl FnOnce(&mut dyn FnMut(usize, usize) -> bool) -> Result<Report, DataError>
        + Send
        + 'static,
    ) -> Submitted {
        let (events, about) = (events.clone(), target.map(String::from));
        let job = move |task: &Task| {
            let result = work(&mut |done, total| task.progress(done, total));
            let label = kind.label();
            events.push(match (&result, &about) {
                // 测速的结果里没有说是在测速。
                (Ok(r @ Report::Merge(_)), _) => r.message(),
                (Ok(r @ Report::Benchmark(_)), Some(t)) => format!("测速 {t}：{}", r.message()),
                (Ok(r), Some(t)) => format!("{t}：{}", r.message()),
                (Ok(r), None) => r.message(),
                (Err(e), Some(t)) => format!("{label} {t} 失败：{e}"),
                (Err(e), None) => format!("{label}失败：{e}"),
            });
            result
        };
        self.submit(
            kind,
            Origin::Manual,
            target.map(String::from),
            Box::new(job),
        )
    }

    /// 开始一次 [`execute`] 能做的任务。
    pub fn start_maintenance(
        &self,
        layer: &Arc<DataLayer>,
        events: &Arc<Events>,
        kind: Kind,
    ) -> Submitted {
        let layer = layer.clone();
        self.start(events, kind, None, move |p| execute_asked(&layer, kind, p))
    }

    /// 继续修复一个存储位置：它没有暂停自动修复时拒绝。
    pub fn start_resume_repair(
        &self,
        layer: &Arc<DataLayer>,
        events: &Arc<Events>,
        name: &str,
    ) -> Result<Submitted, ControlError> {
        let id = paused_location(layer, name)?;
        let layer = layer.clone();
        Ok(
            self.start(events, Kind::ResumeRepair, Some(name), move |p| {
                layer.resume_repair_with(id, p).map(Report::ResumeRepair)
            }),
        )
    }

    /// 合并存储位置 `name`：把删掉了、还占着的全部腾出来。没有启用、不在线、用不着合并的拒绝。
    pub fn start_merge(
        &self,
        layer: &Arc<DataLayer>,
        events: &Arc<Events>,
        name: &str,
    ) -> Result<Submitted, ControlError> {
        let id = locations::by_name(layer.meta(), name)?.id;
        layer.can_merge(id)?;
        let layer = layer.clone();
        Ok(self.start(events, Kind::Merge, Some(name), move |p| {
            layer
                .merge_with(MergeAsk::Now(Some(id)), p)
                .map(Report::Merge)
        }))
    }

    /// 不等存储位置 `name` 上线，直接删 `what` 说的那一批。
    pub fn start_delete_waiting(
        &self,
        layer: &Arc<DataLayer>,
        events: &Arc<Events>,
        name: &str,
        what: DeleteWaiting,
    ) -> Submitted {
        let layer = layer.clone();
        self.start(events, Kind::DeleteWaiting, Some(name), move |p| {
            layer
                .delete_waiting_with(&what, p)
                .map(Report::DeleteWaiting)
        })
    }

    /// 交来一个手动开始的任务：同组没有在跑（也没有排着）的，马上在新线程里开始；否则排在
    /// 后面，同种、针对同一个对象、同样由谁发起的已经排着时并进那一次，返回那一次的编号。
    fn submit(&self, kind: Kind, origin: Origin, target: Option<String>, job: Job) -> Submitted {
        let mut st = lock(&self.state);
        if let Some(q) = st
            .queued
            .iter()
            .find(|q| q.kind == kind && q.origin == origin && q.target == target)
            .filter(|_| kind.mergeable())
        {
            return Submitted {
                id: q.id,
                queued: true,
                merged: true,
            };
        }
        st.next_id += 1;
        let id = st.next_id;
        let group = kind.group();
        let busy = st.running.iter().any(|t| t.kind.group() == group)
            || st.queued.iter().any(|q| q.kind.group() == group);
        if busy {
            st.queued.push(Queued {
                id,
                kind,
                origin,
                target,
                queued_at_ms: now_ms(),
                job,
            });
            return Submitted {
                id,
                queued: true,
                merged: false,
            };
        }
        let run = start_locked(&mut st, &self.state, id, kind, origin, target);
        let store = st.store.clone();
        drop(st);
        if let Some(meta) = &store {
            save_start(meta, &run);
        }
        spawn(run, job);
        Submitted {
            id,
            queued: false,
            merged: false,
        }
    }

    /// 要求一个进行中的任务停下，或者取消一个排着的任务（它不再开始，记成已取消）。
    /// 各种任务都能取消，都在两份之间停下，停下时没有做了一半的事。
    pub fn cancel(&self, id: u64) -> Result<(), NotRunning> {
        let mut st = lock(&self.state);
        if let Some(task) = st.running.iter().find(|t| t.id == id) {
            task.request_cancel();
            return Ok(());
        }
        let i = st
            .queued
            .iter()
            .position(|q| q.id == id)
            .ok_or(NotRunning)?;
        let q = st.queued.remove(i);
        let f = Finished {
            id: q.id,
            kind: q.kind,
            origin: q.origin,
            target: q.target,
            started_at_ms: q.queued_at_ms,
            finished_at_ms: now_ms(),
            ok: true,
            cancelled: true,
            interrupted: false,
            message: "已取消，排着时就取消了，没有开始".into(),
            lost: 0,
        };
        record(&mut st, f.clone());
        let store = st.store.clone();
        drop(st);
        if let Some(meta) = &store {
            save_end(meta, &f);
        }
        self.state.ended.notify_all();
        Ok(())
    }

    /// 常驻进程停止：要求所有进行中的任务停下，排着的不再开始，都记成被中断。之后同样被取消的
    /// 也记成被中断。
    pub fn cancel_all(&self) {
        let mut st = lock(&self.state);
        st.stopping = true;
        for t in &st.running {
            t.request_cancel();
        }
        let now = now_ms();
        let mut dropped = Vec::new();
        for q in std::mem::take(&mut st.queued) {
            let f = Finished {
                id: q.id,
                kind: q.kind,
                origin: q.origin,
                target: q.target,
                started_at_ms: q.queued_at_ms,
                finished_at_ms: now,
                ok: true,
                cancelled: true,
                interrupted: true,
                message: "排着时服务停止，被中断，没有开始".into(),
                lost: 0,
            };
            record(&mut st, f.clone());
            dropped.push(f);
        }
        let store = st.store.clone();
        drop(st);
        if let Some(meta) = &store {
            for f in &dropped {
                save_end(meta, f);
            }
        }
        self.state.ended.notify_all();
    }

    /// 等进行中的任务都结束，最多等 `timeout`；返回是不是都结束了。
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut st = lock(&self.state);
        while !st.running.is_empty() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            st = self
                .state
                .ended
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    /// 没有常驻进程时，元数据库里记着的结束的任务，旧的在前（只读，不改记录）：没有记下结果的
    /// 按被中断算。
    pub fn recorded(meta: &Meta) -> Result<Vec<Finished>, DataError> {
        Ok(load(meta, false)?.1.into())
    }

    /// 暂停或继续一个进行中的任务。
    pub fn pause(&self, id: u64, paused: bool) -> Result<(), NotRunning> {
        let st = lock(&self.state);
        let task = st.running.iter().find(|t| t.id == id).ok_or(NotRunning)?;
        task.set_paused(paused);
        Ok(())
    }

    /// 暂停或继续所有进行中的任务。
    pub fn pause_all(&self, paused: bool) {
        for t in &lock(&self.state).running {
            t.set_paused(paused);
        }
    }

    /// 设置一种任务的限速（记进文件系统的设置；没有元数据库时只在这次运行里有效），进行中的
    /// 这种任务马上按它限速。
    pub fn set_limit(&self, kind: Kind, limit: Option<u64>) -> Result<(), DataError> {
        let store = lock(&self.state).store.clone();
        match &store {
            Some(meta) => set_limit(meta, kind, limit)?,
            None if !kind.limitable() => {
                return Err(kind.not_limitable());
            }
            None => {}
        }
        let mut st = lock(&self.state);
        let limit = limit.filter(|&l| l > 0);
        match limit {
            Some(l) => st.limits.insert(kind, l),
            None => st.limits.remove(&kind),
        };
        for t in st.running.iter().filter(|t| t.kind == kind) {
            t.set_limit(limit);
        }
        Ok(())
    }

    /// 每种任务现在的限速（每秒字节数），没有设的不在里面。
    pub fn limits(&self) -> Vec<(Kind, u64)> {
        let mut v: Vec<_> = lock(&self.state)
            .limits
            .iter()
            .map(|(k, l)| (*k, *l))
            .collect();
        v.sort();
        v
    }

    /// 进行中的任务，先开始的在前。
    pub fn running(&self) -> Vec<Arc<Task>> {
        lock(&self.state).running.clone()
    }

    /// 排着的任务，先交来的在前。
    pub fn queued(&self) -> Vec<QueuedInfo> {
        lock(&self.state)
            .queued
            .iter()
            .map(|q| QueuedInfo {
                id: q.id,
                kind: q.kind,
                origin: q.origin,
                target: q.target.clone(),
                queued_at_ms: q.queued_at_ms,
            })
            .collect()
    }

    /// 一个任务现在怎样。
    pub fn status(&self, id: u64) -> Status {
        status(&lock(&self.state), id)
    }

    /// 等一个任务结束，最多等 `timeout`；返回那时它怎样（没结束就是排着或进行中）。
    pub fn wait(&self, id: u64, timeout: Duration) -> Status {
        let deadline = std::time::Instant::now() + timeout;
        let mut st = lock(&self.state);
        loop {
            let s = status(&st, id);
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if !matches!(s, Status::Queued(_) | Status::Running(_)) || left.is_zero() {
                return s;
            }
            st = self
                .state
                .ended
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// 最近结束的任务，旧的在前。
    pub fn finished(&self) -> Vec<Finished> {
        lock(&self.state).finished.iter().cloned().collect()
    }

    /// 记下常驻进程定期做的一种任务的安排，取代这种任务原来的。
    pub fn set_schedule(&self, schedule: Schedule) {
        let mut st = lock(&self.state);
        st.schedules.retain(|s| s.kind != schedule.kind);
        st.schedules.push(schedule);
        st.schedules.sort_by_key(|s| s.kind);
    }

    /// 去掉一种定期任务的安排（定期检查没有要查的副本时）。
    pub fn remove_schedule(&self, kind: Kind) {
        lock(&self.state).schedules.retain(|s| s.kind != kind);
    }

    /// 维护循环登记（或者停止时撤销）接收“尽快做一次”的请求的一方。
    pub fn set_requester(&self, requester: Option<Requester>) {
        lock(&self.state).requester = requester;
    }

    /// 请维护循环尽快做一次 `kind`（现在用于修复之后马上调和）：它登记成常驻进程发起的任务，
    /// 看得到进度；同种任务正在进行时等它结束再做，排着的几次合并成一次。没有维护循环时
    /// 返回假，什么也不做。
    pub fn request(&self, kind: Kind) -> bool {
        request(&self.state, kind)
    }

    /// 常驻进程定期做的任务的安排；没有维护循环时是空的。
    pub fn schedules(&self) -> Vec<Schedule> {
        lock(&self.state).schedules.clone()
    }
}

fn status(st: &State, id: u64) -> Status {
    if let Some(t) = st.running.iter().find(|t| t.id == id) {
        return Status::Running(t.clone());
    }
    if let Some(q) = st.queued.iter().find(|q| q.id == id) {
        return Status::Queued(QueuedInfo {
            id: q.id,
            kind: q.kind,
            origin: q.origin,
            target: q.target.clone(),
            queued_at_ms: q.queued_at_ms,
        });
    }
    match st.finished.iter().rev().find(|f| f.id == id) {
        Some(f) => Status::Finished(f.clone()),
        None => Status::Unknown,
    }
}

/// 名为 `name` 的存储位置，它要暂停着自动修复。
pub fn paused_location(layer: &DataLayer, name: &str) -> Result<LocationId, ControlError> {
    let id = locations::by_name(layer.meta(), name)?.id;
    if !layer.repair_paused_at(id)? {
        return Err(ControlError::NotNow(format!("{name} 没有暂停自动修复")));
    }
    Ok(id)
}

/// 用户要求的一次 [`execute`]：没有删成、歇着的旧数据也马上再试。
pub fn execute_asked(
    layer: &DataLayer,
    kind: Kind,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Report, DataError> {
    if kind == Kind::Reclaim {
        layer.retry_deletes();
    }
    execute(layer, kind, progress)
}

/// 执行一个任务：每处理一份之前调用 `progress(已处理的份数, 总数)`，它返回假时在下一个取消点停下。
/// 做完（没有被取消）时再调用一次 `progress(总数, 总数)`，进度停在全部做完。
pub fn execute(
    layer: &DataLayer,
    kind: Kind,
    progress: &mut dyn FnMut(usize, usize) -> bool,
) -> Result<Report, DataError> {
    let mut total = None;
    let mut track = |done, n| {
        total = Some(n);
        progress(done, n)
    };
    let report = match kind {
        Kind::Reconcile => Report::Reconcile(layer.reconcile_with(&mut track)?),
        Kind::Reclaim => Report::Reclaim(layer.reclaim_with(&mut track)?),
        Kind::Evict => Report::Evict(layer.evict_with(&mut track)?),
        Kind::Check => Report::Check(layer.check_with(&mut track)?),
        Kind::Recheck => Report::Recheck(layer.recheck_suspects_with(&mut track)?),
        Kind::PeriodicCheck => Report::PeriodicCheck(layer.periodic_check_with(&mut track)?),
        Kind::Compact => Report::Compact(layer.compact_all_with(&mut track)?),
        Kind::Snapshot => Report::Snapshot(crate::snapshot::take(layer, &mut track)?),
        Kind::Rewrite => {
            crate::encryption::upkeep(layer);
            Report::Rewrite(layer.rewrite_copies_with(&mut track)?)
        }
        Kind::Merge => Report::Merge(layer.merge_with(MergeAsk::Now(None), &mut track)?),
        Kind::ResumeRepair => {
            return Err(DataError::Invalid("继续修复要指定存储位置".into()));
        }
        Kind::DeleteWaiting => {
            return Err(DataError::Invalid(
                "不等了直接删要先给用户看过是哪一批".into(),
            ));
        }
        Kind::Benchmark => {
            return Err(DataError::Invalid("测速要指定存储位置".into()));
        }
        Kind::ApplyRules => {
            return Err(DataError::Invalid(
                "对已有文件应用新文件规则要先列出改动、由用户挑选".into(),
            ));
        }
    };
    if let (Some(n), false) = (total, report.cancelled()) {
        // 做完了，这时要求取消已经不起作用。
        progress(n, n);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_task_of_the_same_group_is_refused_until_the_first_ends() {
        let tasks = Tasks::default();
        let check = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        // 手动开始的和常驻进程发起的一样算。
        assert!(tasks.begin(Kind::Check, Origin::Auto).is_err());
        // 同组的另一种也拒绝，说的是正在进行的那一种。
        let busy = tasks
            .begin(Kind::ResumeRepair, Origin::Manual)
            .err()
            .unwrap();
        assert_eq!(busy.to_string(), "完整性检查正在进行，等它结束");
        let reconcile = tasks.begin(Kind::Reconcile, Origin::Auto).unwrap();
        assert_ne!(check.id, reconcile.id);
        assert_eq!(tasks.running().len(), 2);
        check.end(&Ok(Report::Reclaim(ReclaimReport {
            removed: 2,
            cancelled: false,
            held: false,
            failed: Vec::new(),
        })));
        assert_eq!(tasks.running().len(), 1);
        let _again = tasks.begin(Kind::Check, Origin::Auto).unwrap();
        let f = tasks.finished();
        assert_eq!(f.len(), 1);
        assert!(f[0].ok && f[0].message == "回收了 2 个 object" && f[0].kind == Kind::Check);
    }

    #[test]
    fn a_task_whose_thread_panics_ends_as_failed_and_frees_its_group() {
        let tasks = Arc::new(Tasks::default());
        let t = tasks.begin(Kind::Reconcile, Origin::Manual).unwrap();
        let id = t.id;
        let h = std::thread::spawn(move || {
            let _t = t;
            panic!("执行任务时出错");
        });
        assert!(h.join().is_err());
        assert!(tasks.running().is_empty());
        let f = tasks.finished();
        assert_eq!(f.len(), 1);
        assert!(f[0].id == id && !f[0].ok && !f[0].cancelled && f[0].message == ABORTED);
        // 同组的任务又能开始了。
        let again = tasks.begin(Kind::Reconcile, Origin::Manual).unwrap();
        again.end(&Ok(Report::Reconcile(Default::default())));
        assert_eq!(tasks.finished().len(), 2);
    }

    #[test]
    fn stopping_cancels_every_running_task() {
        let tasks = Tasks::default();
        let a = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        let b = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        tasks.cancel_all();
        assert!(a.cancelling() && b.cancelling());
    }

    #[test]
    fn the_finished_list_keeps_only_the_latest() {
        let tasks = Tasks::default();
        for _ in 0..KEEP + 5 {
            let t = tasks.begin(Kind::Reclaim, Origin::Manual).unwrap();
            t.end(&Err(DataError::NoLocation));
        }
        let f = tasks.finished();
        assert_eq!(f.len(), KEEP);
        // 旧的在前，最早的几条已经去掉。
        assert_eq!(f[0].id, 6);
        assert_eq!(f.last().unwrap().id, KEEP as u64 + 5);
        assert!(f.iter().all(|t| !t.ok));
    }

    #[test]
    fn cancelling_reaches_the_progress_callback() {
        let tasks = Tasks::default();
        let t = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        assert!(t.progress(1, 10));
        assert_eq!(tasks.cancel(t.id + 1), Err(NotRunning));
        tasks.cancel(t.id).unwrap();
        assert!(t.cancelling());
        assert!(!t.progress(2, 10));
        assert_eq!((t.done(), t.total()), (2, 10));
    }

    #[test]
    fn automatic_runs_that_changed_nothing_are_not_kept() {
        let tasks = Tasks::default();
        let nothing = Ok(Report::Reclaim(ReclaimReport::default()));
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        t.end(&nothing);
        assert!(tasks.finished().is_empty());
        assert!(tasks.running().is_empty());
        // 手动开始的照样留着；常驻进程发起、删了东西、被取消或者失败的也留着。
        let t = tasks.begin(Kind::Reclaim, Origin::Manual).unwrap();
        t.end(&nothing);
        let some = Ok(Report::Reclaim(ReclaimReport {
            removed: 1,
            cancelled: false,
            held: false,
            failed: Vec::new(),
        }));
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        t.end(&some);
        let cancelled = Ok(Report::Reclaim(ReclaimReport {
            removed: 0,
            cancelled: true,
            held: false,
            failed: Vec::new(),
        }));
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        t.end(&cancelled);
        let t = tasks.begin(Kind::Reclaim, Origin::Auto).unwrap();
        t.end(&Err(DataError::NoLocation));
        assert_eq!(tasks.finished().len(), 4);
        // 读到损坏之后的核对：核对了，但什么也没改的不留。
        let recheck = |quarantined_count, held| {
            Ok(Report::Recheck(CheckReport {
                checked: 2,
                good: 1,
                quarantined_count,
                held,
                ..Default::default()
            }))
        };
        let t = tasks.begin(Kind::Recheck, Origin::Auto).unwrap();
        t.end(&recheck(0, 0));
        assert_eq!(tasks.finished().len(), 4);
        for (quarantined_count, held) in [(1, 0), (0, 1)] {
            let t = tasks.begin(Kind::Recheck, Origin::Auto).unwrap();
            t.end(&recheck(quarantined_count, held));
        }
        assert_eq!(tasks.finished().len(), 6);
    }

    #[test]
    fn a_check_that_changed_replicas_asks_for_a_reconcile() {
        let tasks = Tasks::default();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let check = |quarantined_count, cancelled| {
            Ok(Report::Check(CheckReport {
                quarantined_count,
                cancelled,
                ..Default::default()
            }))
        };
        // 没有维护循环时什么也不做。
        assert!(!tasks.request(Kind::Reconcile));
        tasks
            .begin(Kind::Check, Origin::Manual)
            .unwrap()
            .end(&check(1, false));
        tasks.set_requester(Some(Arc::new(move |k| log.lock().unwrap().push(k))));
        tasks
            .begin(Kind::Check, Origin::Manual)
            .unwrap()
            .end(&check(0, false));
        assert!(asked.lock().unwrap().is_empty(), "没有隔离也没有恢复");
        tasks
            .begin(Kind::Check, Origin::Manual)
            .unwrap()
            .end(&check(2, true));
        assert!(asked.lock().unwrap().is_empty(), "被取消的检查不修复");
        tasks
            .begin(Kind::Check, Origin::Auto)
            .unwrap()
            .end(&check(2, false));
        assert_eq!(*asked.lock().unwrap(), [Kind::Reconcile]);
        // 继续修复隔离了副本的（取消之前隔离的也算）也要马上调和。
        let resume = |quarantined_count, cancelled| {
            Ok(Report::ResumeRepair(ResumeReport {
                checked: 3,
                quarantined_count,
                cancelled,
                ..Default::default()
            }))
        };
        tasks
            .begin(Kind::ResumeRepair, Origin::Manual)
            .unwrap()
            .end(&resume(0, false));
        assert_eq!(asked.lock().unwrap().len(), 1);
        tasks
            .begin(Kind::ResumeRepair, Origin::Manual)
            .unwrap()
            .end(&resume(1, true));
        assert_eq!(*asked.lock().unwrap(), [Kind::Reconcile, Kind::Reconcile]);
        tasks.set_requester(None);
        assert!(!tasks.request(Kind::Reconcile));
    }
    /// 一个手动开始的任务：执行时把编号记进 `ran`，报告回收了 `n` 个。
    fn job(ran: &Arc<Mutex<Vec<u64>>>, n: usize) -> Job {
        let ran = ran.clone();
        Box::new(move |t: &Task| {
            ran.lock().unwrap().push(t.id);
            Ok(Report::Reclaim(ReclaimReport {
                removed: n,
                cancelled: false,
                held: false,
                failed: Vec::new(),
            }))
        })
    }

    #[test]
    fn a_manual_task_waits_behind_its_group_and_identical_ones_merge() {
        let tasks = Tasks::default();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let auto = tasks.begin(Kind::Check, Origin::Auto).unwrap();
        let a = tasks.submit(Kind::Check, Origin::Manual, None, job(&ran, 1));
        assert!(a.queued && !a.merged);
        // 一模一样的并进排着的那一次；针对别的存储位置的继续修复不合并。
        let b = tasks.submit(Kind::Check, Origin::Manual, None, job(&ran, 2));
        assert_eq!(
            b,
            Submitted {
                id: a.id,
                queued: true,
                merged: true
            }
        );
        let c = tasks.submit(
            Kind::ResumeRepair,
            Origin::Manual,
            Some("disk-a".into()),
            job(&ran, 3),
        );
        let d = tasks.submit(
            Kind::ResumeRepair,
            Origin::Manual,
            Some("disk-b".into()),
            job(&ran, 4),
        );
        assert!(c.queued && d.queued && c.id != d.id);
        // 别的组不受影响，马上开始。
        let e = tasks.submit(Kind::Reclaim, Origin::Manual, None, job(&ran, 5));
        assert!(!e.queued);
        assert!(matches!(tasks.wait(e.id, Duration::from_secs(10)), Status::Finished(f) if f.ok));
        // 维护循环在有排着的时也不插队。
        assert!(tasks.begin(Kind::Recheck, Origin::Auto).is_err());
        assert_eq!(tasks.queued().len(), 3);
        auto.end(&Ok(Report::Check(Default::default())));
        for id in [a.id, c.id, d.id] {
            let Status::Finished(f) = tasks.wait(id, Duration::from_secs(10)) else {
                panic!("{id} 没有做完");
            };
            assert!(f.ok && !f.cancelled);
        }
        // 按交来的先后一个接一个做，合并的那次只做了一回。
        assert_eq!(*ran.lock().unwrap(), [e.id, a.id, c.id, d.id]);
        let f = tasks.finished();
        assert_eq!(
            f.iter().find(|f| f.id == c.id).unwrap().target.as_deref(),
            Some("disk-a")
        );
        assert!(tasks.queued().is_empty() && tasks.running().is_empty());
    }

    #[test]
    fn rule_applications_for_the_same_directory_queue_one_by_one_and_are_never_merged() {
        let tasks = Tasks::default();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let first = tasks.begin(Kind::ApplyRules, Origin::Manual).unwrap();
        let target = || Some("/录播".to_string());
        let a = tasks.submit(Kind::ApplyRules, Origin::Manual, target(), job(&ran, 1));
        let b = tasks.submit(Kind::ApplyRules, Origin::Manual, target(), job(&ran, 2));
        assert!(a.queued && b.queued && !b.merged && a.id != b.id);
        // 自成一组：调和照样马上开始。
        let r = tasks.submit(Kind::Reconcile, Origin::Manual, None, job(&ran, 3));
        assert!(!r.queued);
        first.end(&Ok(Report::ApplyRules(Default::default())));
        for id in [a.id, b.id] {
            assert!(matches!(tasks.wait(id, Duration::from_secs(10)), Status::Finished(f) if f.ok));
        }
        assert!(!Kind::ApplyRules.limitable());
        assert!(tasks.set_limit(Kind::ApplyRules, Some(1)).is_err());
        assert_eq!(Kind::parse("apply-rules"), Some(Kind::ApplyRules));
    }

    #[test]
    fn a_queued_task_can_be_cancelled_and_never_starts() {
        let tasks = Tasks::default();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let first = tasks.begin(Kind::Reconcile, Origin::Auto).unwrap();
        let a = tasks.submit(Kind::Reconcile, Origin::Manual, None, job(&ran, 1));
        tasks.cancel(a.id).unwrap();
        assert!(
            matches!(tasks.status(a.id), Status::Finished(f) if f.cancelled && f.message.contains("排着时就取消了"))
        );
        assert_eq!(tasks.cancel(a.id), Err(NotRunning));
        // 常驻进程停止：排着的记成已取消，不再开始。
        let b = tasks.submit(Kind::Reconcile, Origin::Manual, None, job(&ran, 2));
        assert_ne!(a.id, b.id, "取消了的不再合并");
        tasks.cancel_all();
        assert!(first.cancelling());
        assert!(matches!(tasks.status(b.id), Status::Finished(f) if f.cancelled));
        first.end(&Ok(Report::Reconcile(Default::default())));
        std::thread::sleep(Duration::from_millis(50));
        assert!(ran.lock().unwrap().is_empty());
        assert!(tasks.running().is_empty());
    }

    #[test]
    fn waiting_returns_when_the_task_ends_or_the_time_is_up() {
        let tasks = Arc::new(Tasks::default());
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let g = gate.clone();
        let s = tasks.submit(
            Kind::Check,
            Origin::Manual,
            None,
            Box::new(move |_| {
                let (m, cv) = &*g;
                let _open = cv.wait_while(m.lock().unwrap(), |open| !*open).unwrap();
                Ok(Report::Check(Default::default()))
            }),
        );
        assert!(matches!(
            tasks.wait(s.id, Duration::from_millis(50)),
            Status::Running(_)
        ));
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        assert!(matches!(tasks.wait(s.id, Duration::from_secs(10)), Status::Finished(f) if f.ok));
        assert!(matches!(tasks.status(s.id + 100), Status::Unknown));
    }

    #[test]
    fn a_job_that_panics_ends_as_failed_and_starts_the_next_one() {
        let tasks = Tasks::default();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let a = tasks.submit(
            Kind::Reclaim,
            Origin::Manual,
            None,
            Box::new(|_| panic!("执行任务时出错")),
        );
        let b = tasks.submit(
            Kind::Reclaim,
            Origin::Manual,
            Some("x".into()),
            job(&ran, 1),
        );
        assert!(
            matches!(tasks.wait(a.id, Duration::from_secs(10)), Status::Finished(f) if !f.ok && f.message == ABORTED)
        );
        assert!(matches!(tasks.wait(b.id, Duration::from_secs(10)), Status::Finished(f) if f.ok));
    }
    fn rows(meta: &Meta) -> i64 {
        meta.with(|c| Ok(c.query_row("SELECT COUNT(*) FROM task_record", [], |r| r.get(0))?))
            .unwrap()
    }

    #[test]
    fn records_survive_reopening_and_unfinished_ones_become_interrupted() {
        let meta = Arc::new(Meta::open_memory().unwrap());
        let tasks = Tasks::open(meta.clone()).unwrap();
        let ok = Ok(Report::Reclaim(ReclaimReport {
            removed: 2,
            cancelled: false,
            held: false,
            failed: Vec::new(),
        }));
        tasks.begin(Kind::Reclaim, Origin::Manual).unwrap().end(&ok);
        // 常驻进程发起、什么也没改的不留，元数据库里也不留。
        tasks
            .begin(Kind::Reclaim, Origin::Auto)
            .unwrap()
            .end(&Ok(Report::Reclaim(ReclaimReport::default())));
        assert_eq!(rows(&meta), 1);
        // 进行中的任务没来得及记下结果（进程被强杀）。
        let running = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        let lost = running.id;
        std::mem::forget(running);
        let again = Tasks::open(meta.clone()).unwrap();
        let f = again.finished();
        assert_eq!(f.len(), 2);
        assert!(f[0].ok && f[0].message == "回收了 2 个 object" && !f[0].interrupted);
        assert_eq!(f[1].id, lost);
        assert!(f[1].interrupted && !f[1].ok && f[1].message == INTERRUPTED_UNCLEAN);
        // 编号接着往下排，被中断的不重做（没有进行中的）。
        assert!(again.running().is_empty());
        let next = again.begin(Kind::Check, Origin::Manual).unwrap();
        assert!(next.id > lost);
        next.end(&Ok(Report::Check(Default::default())));
        assert_eq!(Tasks::open(meta.clone()).unwrap().finished().len(), 3);
    }

    #[test]
    fn stopping_records_running_and_queued_tasks_as_interrupted() {
        let meta = Arc::new(Meta::open_memory().unwrap());
        let tasks = Tasks::open(meta.clone()).unwrap();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let running = tasks.begin(Kind::Check, Origin::Auto).unwrap();
        let queued = tasks.submit(Kind::Check, Origin::Manual, None, job(&ran, 1));
        tasks.cancel_all();
        assert!(running.cancelling());
        running.end(&Ok(Report::Check(CheckReport {
            cancelled: true,
            ..Default::default()
        })));
        assert!(tasks.wait_idle(Duration::from_secs(1)));
        let f = Tasks::open(meta.clone()).unwrap().finished();
        assert_eq!(f.len(), 2);
        let q = f.iter().find(|f| f.id == queued.id).unwrap();
        assert!(q.interrupted && q.message.contains("没有开始"));
        let r = f.iter().find(|f| f.id != queued.id).unwrap();
        assert!(r.interrupted && r.message.starts_with("服务停止，被中断"));
        assert!(ran.lock().unwrap().is_empty());
    }

    #[test]
    fn only_the_latest_records_are_kept_in_the_database() {
        let meta = Arc::new(Meta::open_memory().unwrap());
        let tasks = Tasks::open(meta.clone()).unwrap();
        for _ in 0..KEEP + 3 {
            tasks
                .begin(Kind::Reclaim, Origin::Manual)
                .unwrap()
                .end(&Err(DataError::NoLocation));
        }
        assert_eq!(rows(&meta), KEEP as i64);
        let f = Tasks::open(meta).unwrap().finished();
        assert_eq!(f.len(), KEEP);
        assert_eq!(f[0].id, 4);
        assert!(f.iter().all(|f| !f.ok && f.outcome() == "failed"));
    }
    #[test]
    fn a_paused_task_waits_at_its_next_progress_until_resumed_or_cancelled() {
        let tasks = Arc::new(Tasks::default());
        let t = tasks.begin(Kind::Reconcile, Origin::Manual).unwrap();
        let id = t.id;
        tasks.pause(id, true).unwrap();
        // 要求了暂停，手上那一份还没做完：还没停住。
        assert!(t.paused() && !t.pause_reached());
        let passed = Arc::new(AtomicU64::new(0));
        let p = passed.clone();
        let h = std::thread::spawn(move || {
            let go = t.progress(1, 10);
            p.store(1, Ordering::SeqCst);
            let again = t.progress(2, 10);
            (t, go, again)
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(passed.load(Ordering::SeqCst), 0, "暂停着，停在两份之间");
        assert!(tasks.running()[0].paused());
        assert!(tasks.running()[0].pause_reached(), "停住了");
        tasks.pause(id, false).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(passed.load(Ordering::SeqCst), 1);
        assert!(!tasks.running()[0].pause_reached());
        // 暂停之后取消：不再等，在这里停下。
        let (t, go, again) = h.join().unwrap();
        assert!(go && again);
        tasks.pause_all(true);
        tasks.cancel(id).unwrap();
        let start = std::time::Instant::now();
        assert!(!t.progress(3, 10));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(tasks.pause(id + 1, true), Err(NotRunning));
    }

    #[test]
    fn a_rate_limit_slows_a_task_to_its_bytes_per_second() {
        let meta = Arc::new(Meta::open_memory().unwrap());
        let tasks = Tasks::open(meta.clone()).unwrap();
        // 只删东西的任务不能限速。
        assert!(tasks.set_limit(Kind::Reclaim, Some(1)).is_err());
        tasks.set_limit(Kind::Check, Some(1_000_000)).unwrap();
        assert_eq!(limits(&meta).unwrap(), [(Kind::Check, 1_000_000)]);
        let t = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        assert_eq!(t.limit(), Some(1_000_000));
        // 开始之前这个线程读写的不算。
        crate::storage::meter::add(50_000_000);
        assert!(t.progress(0, 4));
        let start = std::time::Instant::now();
        for i in 1..4 {
            // 每份 500 KB：额度从零攒起，三份要大约 1.5 秒。
            crate::storage::meter::add(500_000);
            assert!(t.progress(i, 4));
        }
        let took = start.elapsed();
        assert!(
            took >= Duration::from_millis(1200) && took < Duration::from_secs(3),
            "{took:?}"
        );
        assert_eq!(t.moved(), 1_500_000);
        // 改成不限速：进行中的马上不等了。
        tasks.set_limit(Kind::Check, None).unwrap();
        crate::storage::meter::add(50_000_000);
        let start = std::time::Instant::now();
        assert!(t.progress(4, 4));
        assert!(start.elapsed() < Duration::from_millis(200));
        t.end(&Ok(Report::Check(Default::default())));
        // 记在文件系统的设置里：重新打开还在。
        tasks.set_limit(Kind::Reconcile, Some(5)).unwrap();
        assert_eq!(Tasks::open(meta).unwrap().limits(), [(Kind::Reconcile, 5)]);
    }

    #[test]
    fn lifting_a_limit_releases_a_task_waiting_for_it() {
        let tasks = Arc::new(Tasks::default());
        tasks.set_limit(Kind::Check, Some(1_000)).unwrap();
        let t = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        assert!(t.progress(0, 2));
        let h = std::thread::spawn(move || {
            // 4 MB 按 1 KB/s 要等一个多小时。
            crate::storage::meter::add(4_000_000);
            let start = std::time::Instant::now();
            assert!(t.progress(1, 2));
            (t, start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(300));
        // 去掉限速：等着的马上不等了。
        tasks.set_limit(Kind::Check, None).unwrap();
        let start = std::time::Instant::now();
        while !h.is_finished() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(h.is_finished(), "去掉限速之后还在等");
        let (t, took) = h.join().unwrap();
        assert!(took < Duration::from_secs(1), "{took:?}");
        t.end(&Ok(Report::Check(Default::default())));

        // 调高限速：按新的限速算还要等多久。
        tasks.set_limit(Kind::Check, Some(1_000)).unwrap();
        let t = tasks.begin(Kind::Check, Origin::Manual).unwrap();
        assert!(t.progress(0, 2));
        let h = std::thread::spawn(move || {
            crate::storage::meter::add(4_000_000);
            let start = std::time::Instant::now();
            assert!(t.progress(1, 2));
            (t, start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(300));
        tasks.set_limit(Kind::Check, Some(100_000_000)).unwrap();
        let (t, took) = h.join().unwrap();
        assert!(took < Duration::from_secs(1), "{took:?}");
        t.end(&Ok(Report::Check(Default::default())));
    }
}
