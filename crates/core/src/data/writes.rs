//! 写入一个新 object 的各份副本：同时发起，够了就回报，其余在后台继续。
//!
//! 刷出同时发起写策略挑出的那几份副本，写成的副本按计数键算达到保底份数时就继续往下走
//! （回报完成），其余已经发起的写在各自的线程里继续，数据留在内存里直到它们结束。
//! 一份写结束时，看它所属的那次刷出走到了哪一步：
//!
//! - 还没有提交：记在这个 object 名下，提交时一起写进副本表；
//! - 已经提交：自己在一个事务里撤销待删除登记、写进副本表，和调和器复制副本的提交一样，
//!   object 已经不在或登记已经失效时什么都不记；
//! - 失败或放弃了：什么都不记，待删除表里的登记到期后由回收删掉文件。
//!
//! 进程在后台的写结束之前退出，等同于最后一种：副本表里没有它，文件由登记兜底回收，
//! 缺的副本由调和器补。往一个已经离线的存储位置的写卡着不返回时，刷出也不等它，换别的存储位置写。
//! 所以副本表里的每一行都对应一份完整写下的文件。
//!
//! 写得比登记的租约还久时，登记可能已经被回收用掉，而文件这时才写下。所以写成了却没有
//! 记成副本的，都确认待删除表里有它的登记，没有就补一条，不留下没有记录的文件。
//!
//! 提交到一半崩溃（panic）时，object 的写状态的锁是坏的，里面却是完整的：[`Committing`] 收尾时照样标成
//! 放弃了、清空了写成的副本。所以提交、放弃和写结束时照样拿它：在收尾里再崩溃一次，进程就直接中止了，
//! 别的数据也没有机会写下。
//!
//! 加锁顺序：blob 的 `gate`、`state`，然后 object 的写状态（[`ObjectWrites`]），然后元数据库。
//! 写线程只用 object 的写状态、元数据库和淘汰记着的判断（`backlog`），并且不同时持有两样。[`Background`] 的锁在最里层，
//! 持有它时不再拿别的锁。

use std::collections::BTreeSet;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{OptionalExtension, params};

use super::DataError;
use super::backlog::Backlog;
use super::copies::Copies;
use super::extents::Bytes;
use super::writers::Writers;
use crate::keys::{KeyId, key_at};
use crate::meta::Meta;
use crate::storage::{LocationId, ObjectId, StorageError};
use crate::util::{caught, even_if_poisoned};

/// 要写或写成的一份副本：所在的存储位置、缓存副本的到期时间（持久副本是 `None`），
/// 以及它是不是放在备用存储位置上的备用副本。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Written {
    pub loc: LocationId,
    pub expire_at: Option<i64>,
    pub fallback: bool,
    /// 用哪把数据密钥加密：登记写入时按存储位置那时的设置定下来。
    pub key: KeyId,
}

impl Written {
    pub(crate) fn durable(loc: LocationId) -> Self {
        Self {
            loc,
            expire_at: None,
            fallback: false,
            key: KeyId::PLAIN,
        }
    }

    pub(crate) fn cache(loc: LocationId, expire_at: Option<i64>) -> Self {
        Self {
            loc,
            expire_at,
            fallback: false,
            key: KeyId::PLAIN,
        }
    }

    /// 备用副本：缓存副本，有效期是放下的时间 `now`（一放下就已过期，只靠保底份数留着）。
    pub(crate) fn fallback(loc: LocationId, now: i64) -> Self {
        Self {
            loc,
            expire_at: Some(now),
            fallback: true,
            key: KeyId::PLAIN,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// 所属的刷出还没有提交。
    Open,
    Committed,
    /// 所属的刷出失败或放弃了。
    Abandoned,
}

pub(crate) struct WritesState {
    phase: Phase,
    /// 已经发起、还没结束的写各写往哪里。一个 object 往一个存储位置只写一次。
    in_flight: Vec<LocationId>,
    /// 写成了、等提交时写进副本表的副本。
    done: Vec<Written>,
    failed: Vec<(LocationId, StorageError)>,
}

/// 等写入时隔多久看一次写往的存储位置是不是离线了。
const LOST_POLL: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 500 });

/// 一个新 object 的各份写入的进展，刷出和写线程共用。
pub(crate) struct ObjectWrites {
    object: ObjectId,
    state: Mutex<WritesState>,
    changed: Condvar,
}

/// 等待之后看到的进展。
pub(crate) struct Progress {
    pub done: Vec<Written>,
    pub failed: Vec<(LocationId, StorageError)>,
}

impl ObjectWrites {
    pub(crate) fn new(object: ObjectId) -> Self {
        Self {
            object,
            state: Mutex::new(WritesState {
                phase: Phase::Open,
                in_flight: Vec::new(),
                done: Vec::new(),
                failed: Vec::new(),
            }),
            changed: Condvar::new(),
        }
    }

    /// 一份写结束了。按所属刷出的进展决定怎么记（见模块说明）。返回是不是自己记进了副本表。
    fn finished(&self, meta: &Meta, w: Written, result: Result<(), StorageError>) -> bool {
        let late = {
            let mut st = even_if_poisoned(&self.state);
            st.in_flight.retain(|l| *l != w.loc);
            match (st.phase, result) {
                (Phase::Open, Ok(())) => {
                    st.done.push(w);
                    None
                }
                (Phase::Open, Err(e)) => {
                    st.failed.push((w.loc, e));
                    None
                }
                (Phase::Committed, Ok(())) => Some(true),
                (Phase::Abandoned, Ok(())) => Some(false),
                // 写失败的：登记留在待删除表里，到期后回收。
                (Phase::Committed | Phase::Abandoned, Err(_)) => None,
            }
        };
        self.changed.notify_all();
        // 元数据库出错时什么都没记：文件由登记兜底回收，缺的副本由调和器补。
        late.is_some_and(|committed| {
            record_late_write(meta, self.object, w, committed).unwrap_or(false)
        })
    }

    /// 等到写成的副本让 `enough` 满意，或者发起的写都结束了。`lost` 说一个存储位置是不是已经离线、
    /// 往它的写不知道还会不会结束：剩下的都是这样的时，不再等，按写失败算。它们以后真的写完了，
    /// 和别的在后台写完的一样处理。
    pub(crate) fn wait(
        &self,
        enough: impl Fn(&[Written]) -> bool,
        lost: impl Fn(LocationId) -> bool,
    ) -> Progress {
        let mut st = self.state.lock().unwrap();
        loop {
            let mut failed = st.failed.clone();
            if !st.in_flight.is_empty() && !enough(&st.done) {
                // 问的时候不拿着锁：写完的要用它报告。
                let left = st.in_flight.clone();
                drop(st);
                let all_lost = left.iter().all(|l| lost(*l));
                st = self.state.lock().unwrap();
                if st.in_flight != left {
                    continue;
                }
                if !all_lost {
                    st = self.changed.wait_timeout(st, LOST_POLL).unwrap().0;
                    continue;
                }
                failed.extend(left.iter().map(|l| (*l, StorageError::Unavailable)));
            }
            return Progress {
                done: st.done.clone(),
                failed,
            };
        }
    }

    /// 所属的刷出不会提交了。已经提交的不受影响。
    pub(crate) fn abandon(&self) {
        let mut st = even_if_poisoned(&self.state);
        if st.phase == Phase::Open {
            st.phase = Phase::Abandoned;
        }
    }
}

/// 提交一批刚写好的 object 期间持有它们的写状态：这期间结束的写要等提交有了结果，
/// 才知道是记进这次提交、自己补记，还是不记。
pub(crate) struct Committing<'a> {
    guards: Vec<MutexGuard<'a, WritesState>>,
    outcome: Phase,
}

impl<'a> Committing<'a> {
    pub(crate) fn begin(writes: impl Iterator<Item = &'a ObjectWrites>) -> Self {
        Self {
            guards: writes.map(|w| even_if_poisoned(&w.state)).collect(),
            outcome: Phase::Abandoned,
        }
    }

    /// 第 `i` 个 object 到现在为止写成的副本：提交要把它们写进副本表。
    pub(crate) fn written(&self, i: usize) -> &[Written] {
        &self.guards[i].done
    }

    /// 提交有了结果。没有调用它就丢弃（中途出错返回）时按没有提交算。
    pub(crate) fn finish(mut self, committed: bool) {
        self.outcome = if committed {
            Phase::Committed
        } else {
            Phase::Abandoned
        };
    }

    /// 这次没有提交，之后还要再提交：写成的副本照旧等着。
    pub(crate) fn undecided(mut self) {
        self.outcome = Phase::Open;
    }
}

impl Drop for Committing<'_> {
    fn drop(&mut self) {
        if self.outcome == Phase::Open {
            return;
        }
        for st in &mut self.guards {
            st.phase = self.outcome;
            st.done.clear();
        }
    }
}

/// 所属的刷出有了结果之后才写完的一份：记成副本，或者留给回收。返回是否记成了副本。
///
/// 所属的刷出提交了（`committed`）、object 还在、它的登记还在并且没有被回收认领时，撤销登记、
/// 写进副本表。否则不记成副本（刷出放弃了，object 已被整理或删除，登记被回收认领或者过了
/// 租约已经被回收用掉，存储位置移除了）；这时副本表里没有它的话，确认待删除表里有它的登记，让回收
/// 删掉文件。
fn record_late_write(
    meta: &Meta,
    object: ObjectId,
    w: Written,
    committed: bool,
) -> Result<bool, DataError> {
    let loc = w.loc;
    meta.with(|c| {
        let tx = c.transaction()?;
        let key = params![object.0.as_slice(), loc.0.as_slice()];
        let file = params![object.0.as_slice(), loc.0.as_slice(), w.key.0.as_slice()];
        // 这里已经有它的副本了吗，用的哪把密钥：密钥不同的是另一个文件。
        let replica: Option<KeyId> = tx
            .query_row(
                "SELECT key_id FROM replica WHERE object_id=?1 AND location_id=?2",
                key,
                |r| key_at(r, 0),
            )
            .optional()?;
        let alive: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM object WHERE object_id=?1",
                params![object.0.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        let known = super::takes_replicas(&tx, loc)?;
        let recorded = committed
            && known
            && alive.is_some()
            && replica.is_none_or(|k| k == w.key)
            && tx.execute(
                "DELETE FROM reclaim_queue
                 WHERE object_id=?1 AND location_id=?2 AND key_id=?3 AND claimed=0",
                file,
            )? > 0;
        if recorded {
            tx.execute(
                "INSERT OR IGNORE INTO replica(object_id, location_id, expire_at, fallback, key_id)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![
                    object.0.as_slice(),
                    loc.0.as_slice(),
                    w.expire_at,
                    w.fallback,
                    w.key.0.as_slice()
                ],
            )?;
        } else {
            // 调和器可能已经把同一份文件记成了副本：那就不是要删的文件。
            // 存储位置已经移除的不补登记：那里的文件不归这个文件系统管了。
            let exists: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM location WHERE location_id=?1)",
                params![loc.0.as_slice()],
                |r| r.get(0),
            )?;
            if replica != Some(w.key) && exists {
                // 写已经结束，登记不再是进行中的写入：成了要删的文件。
                tx.execute(
                    "INSERT INTO reclaim_queue(object_id, location_id, key_id, due_at, claimed, file_size)
                     VALUES(?1, ?2, ?3, 0, 0, ?4)
                     ON CONFLICT(object_id, location_id, key_id) DO UPDATE SET lease=0",
                    params![
                        object.0.as_slice(),
                        loc.0.as_slice(),
                        w.key.0.as_slice(),
                        super::file_size(&tx, object, w.key)?
                    ],
                )?;
            }
        }
        tx.commit()?;
        Ok(recorded)
    })
}

#[derive(Default)]
struct BackgroundState {
    /// 在自己的线程里、还没结束的写。
    writing: BTreeSet<(LocationId, ObjectId)>,
    /// 结束了多少份写，成败都算：在变就是还有进展。
    finished: u64,
    /// 为回报之后可能还在写的副本留在内存里的数据的字节数。
    bytes: u64,
}

/// 回报之后还在写的份数到这么多时，新的写入不再留副本在后台写（和内存占满时一样处理）：
/// object 很小、某个存储位置很慢时，内存上限拦不住线程越积越多。
const MAX_BACKGROUND_WRITES: usize = 64;

/// 所有还没结束的写线程，以及为它们留在内存里的数据量。
#[derive(Default)]
pub(crate) struct Background {
    state: Mutex<BackgroundState>,
    idle: Condvar,
    writers: Writers,
}

impl Background {
    /// 还有写入没结束的存储位置。
    pub(crate) fn busy(&self) -> BTreeSet<LocationId> {
        let st = self.state.lock().unwrap();
        st.writing.iter().map(|(loc, _)| *loc).collect()
    }

    /// 这个 object 往这个存储位置的写是不是还没结束。
    pub(crate) fn is_writing(&self, object: ObjectId, loc: LocationId) -> bool {
        self.state.lock().unwrap().writing.contains(&(loc, object))
    }

    /// 到现在为止结束了多少份写，成败都算。
    pub(crate) fn finished(&self) -> u64 {
        self.state.lock().unwrap().finished
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.state.lock().unwrap().bytes
    }

    /// 为一个 object 的数据占 `len` 字节的额度；加上它会超过 `cap`、或者还没结束的写
    /// 已经太多时不占，返回 `None`。
    pub(crate) fn reserve(self: &Arc<Self>, len: u64, cap: u64) -> Option<Reservation> {
        let mut st = self.state.lock().unwrap();
        if st.bytes.saturating_add(len) > cap || st.writing.len() >= MAX_BACKGROUND_WRITES {
            return None;
        }
        st.bytes += len;
        Some(Reservation {
            background: self.clone(),
            bytes: len,
        })
    }

    /// 等所有写线程结束（包括它们补记副本）。
    pub(crate) fn wait_idle(&self) {
        let mut st = self.state.lock().unwrap();
        while !st.writing.is_empty() {
            st = self.idle.wait(st).unwrap();
        }
    }

    /// 同 [`Self::wait_idle`]，但剩下的都在写往 `lost` 的存储位置（离线了，不知道还会不会结束）时
    /// 不再等，返回它们各写往哪里，一份一个。
    pub(crate) fn wait_idle_or_lost(&self, lost: impl Fn(LocationId) -> bool) -> Vec<LocationId> {
        loop {
            // 问的时候不拿着锁：写完的要用它报告。
            let left: Vec<LocationId> = {
                let st = self.state.lock().unwrap();
                st.writing.iter().map(|(loc, _)| *loc).collect()
            };
            if left.iter().all(|l| lost(*l)) {
                return left;
            }
            let st = self.state.lock().unwrap();
            if !st.writing.is_empty() {
                drop(self.idle.wait_timeout(st, LOST_POLL).unwrap());
            }
        }
    }
}

/// 占着的额度，丢弃时归还。和数据放在一起，数据释放时额度一起还。
pub(crate) struct Reservation {
    background: Arc<Background>,
    bytes: u64,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.background.state.lock().unwrap().bytes -= self.bytes;
    }
}

/// 写线程共用的一份数据。最后一个用它的写结束时释放，占着的额度随之归还。
pub(crate) struct Payload {
    data: Bytes,
    _reservation: Option<Reservation>,
}

/// 要发起的一份写。
pub(crate) struct WriteJob {
    pub replica: Written,
    /// 错误：这个存储位置刚被卸下，或者没有它的密钥，按写失败算。
    pub copies: Result<Copies, StorageError>,
}

/// 写线程结束时（正常返回、驱动崩溃、线程没能启动）都要报告结果，否则刷出会一直等。
struct Finish {
    writes: Arc<ObjectWrites>,
    background: Arc<Background>,
    meta: Arc<Meta>,
    backlog: Arc<Mutex<Backlog>>,
    replica: Written,
    result: Option<Result<(), StorageError>>,
}

impl Drop for Finish {
    fn drop(&mut self) {
        let result = self
            .result
            .take()
            .unwrap_or_else(|| Err(StorageError::Transient("写入没有正常结束".into())));
        // 这里崩溃也要走到下面，不然等写线程结束的（停止时）会一直等。
        let _ = caught(|| {
            if self.writes.finished(&self.meta, self.replica, result) {
                // 多了一份副本：以前因为不够而不能淘汰的，现在可能能了。
                self.backlog.lock().unwrap().changed(self.writes.object);
            }
        });
        let mut st = even_if_poisoned(&self.background.state);
        st.writing.remove(&(self.replica.loc, self.writes.object));
        st.finished += 1;
        drop(st);
        self.background.idle.notify_all();
    }
}

/// 写一个存储位置；没有接入的按不可用算。
fn put(
    copies: &Result<Copies, StorageError>,
    object: ObjectId,
    data: &[u8],
) -> Result<(), StorageError> {
    match copies {
        Ok(s) => s.put(object, data),
        Err(e) => Err(e.clone()),
    }
}

/// 发起一批写（调用方已经为每一份在待删除表里登记）。
///
/// 各自一个线程（见 [`Writers`]；只有一份时也是：卡在没有回应的存储位置里时，刷出还能换一个写），
/// 立刻返回，之后用 [`ObjectWrites::wait`] 等。数据由这些线程共用（`shared`，同一个 object 的几批写
/// 用同一份），不拷贝。`reservation` 是回报之后还可能在写时为它占的额度：这时拷贝一份，免得这几份写完
/// 之前一直占着整个文件的缓冲，占的比额度多。
pub(crate) fn start(
    writes: &Arc<ObjectWrites>,
    background: &Arc<Background>,
    (meta, backlog): (&Arc<Meta>, &Arc<Mutex<Backlog>>),
    jobs: Vec<WriteJob>,
    data: &Bytes,
    shared: &mut Option<Arc<Payload>>,
    reservation: Option<Reservation>,
) {
    writes
        .state
        .lock()
        .unwrap()
        .in_flight
        .extend(jobs.iter().map(|j| j.replica.loc));
    // 按任务限速是数这个线程读写了多少：只写一份时算在它头上。
    if jobs.len() == 1 {
        crate::storage::meter::add(data.len() as u64);
    }
    let payload = shared
        .get_or_insert_with(|| {
            Arc::new(Payload {
                data: match &reservation {
                    Some(_) => data.detached(),
                    None => data.clone(),
                },
                _reservation: reservation,
            })
        })
        .clone();
    for job in jobs {
        background
            .state
            .lock()
            .unwrap()
            .writing
            .insert((job.replica.loc, writes.object));
        let finish = Finish {
            writes: writes.clone(),
            background: background.clone(),
            meta: meta.clone(),
            backlog: backlog.clone(),
            replica: job.replica,
            result: None,
        };
        let payload = payload.clone();
        let object = writes.object;
        // 没有线程能做时闭包被丢弃，`finish` 照样报告失败。
        background.writers.run(move || {
            let mut finish = finish;
            let copies = job.copies;
            let result = put(&copies, object, &payload.data);
            // 先放开数据和存储位置再报告：等到“没有写线程了”的人看到的是内存已经归还，存储位置也没有人用着
            // （占着的目录可以马上再打开）。
            drop(payload);
            drop(copies);
            finish.result = Some(result);
            drop(finish);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 16])
    }

    fn lid(n: u8) -> LocationId {
        LocationId([n; 16])
    }

    fn meta_with_object(object: ObjectId, registered_at: &[LocationId]) -> Arc<Meta> {
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.with(|c| {
            c.execute(
                "INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes)
                 VALUES(?1, 3, 3, zeroblob(32), 'none', 3)",
                params![object.0.as_slice()],
            )?;
            for n in 1..=5 {
                c.execute(
                    "INSERT INTO location(location_id, name, driver, config, created_at)
                     VALUES(?1, ?2, 'memory', '', 0)",
                    params![lid(n).0.as_slice(), n],
                )?;
            }
            for loc in registered_at {
                c.execute(
                    "INSERT INTO reclaim_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, 99, 0)",
                    params![object.0.as_slice(), loc.0.as_slice()],
                )?;
            }
            Ok(())
        })
        .unwrap();
        meta
    }

    fn count(meta: &Meta, table: &str) -> i64 {
        meta.with(|c| Ok(c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?))
            .unwrap()
    }

    /// 往存储位置 1 到 `n` 发起了写、还一份都没结束的 object。
    fn in_flight(object: ObjectId, n: u8) -> ObjectWrites {
        let w = ObjectWrites::new(object);
        w.state.lock().unwrap().in_flight = (1..=n).map(lid).collect();
        w
    }

    #[test]
    fn a_write_that_ends_before_the_commit_is_handed_to_the_commit() {
        let meta = meta_with_object(oid(1), &[lid(1), lid(2)]);
        let w = in_flight(oid(1), 2);
        w.finished(&meta, Written::durable(lid(1)), Ok(()));
        w.finished(
            &meta,
            Written::cache(lid(2), Some(7)),
            Err(StorageError::NoSpace),
        );
        // 它自己不动元数据库。
        assert_eq!(
            (count(&meta, "replica"), count(&meta, "reclaim_queue")),
            (0, 2)
        );
        let p = w.wait(|_| false, |_| false);
        assert_eq!(p.done, vec![Written::durable(lid(1))]);
        assert_eq!(p.failed, vec![(lid(2), StorageError::NoSpace)]);
        let committing = Committing::begin([&w].into_iter());
        assert_eq!(committing.written(0), &[Written::durable(lid(1))]);
    }

    #[test]
    fn a_write_that_ends_after_the_commit_records_its_own_replica() {
        let meta = meta_with_object(oid(1), &[lid(1), lid(2)]);
        let w = in_flight(oid(1), 2);
        Committing::begin([&w].into_iter()).finish(true);
        let fallback = Written {
            loc: lid(1),
            expire_at: Some(42),
            fallback: true,
            key: KeyId::PLAIN,
        };
        w.finished(&meta, fallback, Ok(()));
        // 记下的是这份写原样的到期时间和备用副本的标记。
        let row: (Option<i64>, bool) = meta
            .with(|c| {
                Ok(c.query_row(
                    "SELECT expire_at, fallback FROM replica WHERE location_id=?1",
                    params![lid(1).0.as_slice()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(row, (Some(42), true));
        // 它的登记撤销了；另一份写失败，登记留着等回收。
        w.finished(
            &meta,
            Written::durable(lid(2)),
            Err(StorageError::Unavailable),
        );
        assert_eq!(
            (count(&meta, "replica"), count(&meta, "reclaim_queue")),
            (1, 1)
        );
    }

    #[test]
    fn a_late_write_records_nothing_without_its_registration_or_its_object() {
        // 登记已经被回收认领：文件随时会被删，不能记成副本。
        let meta = meta_with_object(oid(1), &[lid(1)]);
        meta.with(|c| Ok(c.execute("UPDATE reclaim_queue SET claimed=1", [])?))
            .unwrap();
        let w = in_flight(oid(1), 3);
        Committing::begin([&w].into_iter()).finish(true);
        w.finished(&meta, Written::durable(lid(1)), Ok(()));
        assert_eq!(
            (count(&meta, "replica"), count(&meta, "reclaim_queue")),
            (0, 1)
        );
        // 登记已经不在（写得比租约还久，回收来过了）：文件是这之后才写下的，补一条登记。
        w.finished(&meta, Written::durable(lid(2)), Ok(()));
        assert_eq!(
            (count(&meta, "replica"), count(&meta, "reclaim_queue")),
            (0, 2)
        );
        // 登记不在是因为调和器已经把这份文件记成了副本：不能再登记删除。
        meta.with(|c| {
            Ok(c.execute(
                "INSERT INTO replica(object_id, location_id) VALUES(?1, ?2)",
                params![oid(1).0.as_slice(), lid(3).0.as_slice()],
            )?)
        })
        .unwrap();
        w.finished(&meta, Written::durable(lid(3)), Ok(()));
        assert_eq!(
            (count(&meta, "replica"), count(&meta, "reclaim_queue")),
            (1, 2)
        );

        // object 已经被整理或删除：登记留给回收。
        let meta = meta_with_object(oid(2), &[lid(1)]);
        meta.with(|c| Ok(c.execute("DELETE FROM object", [])?))
            .unwrap();
        let w = in_flight(oid(2), 1);
        Committing::begin([&w].into_iter()).finish(true);
        w.finished(&meta, Written::durable(lid(1)), Ok(()));
        assert_eq!(
            (count(&meta, "replica"), count(&meta, "reclaim_queue")),
            (0, 1)
        );
    }

    #[test]
    fn writes_of_an_abandoned_flush_record_nothing() {
        let meta = meta_with_object(oid(1), &[lid(1), lid(2), lid(3)]);
        // 提交没有成功。
        let w = in_flight(oid(1), 1);
        Committing::begin([&w].into_iter()).finish(false);
        w.finished(&meta, Written::durable(lid(1)), Ok(()));
        // 提交中途出错返回，没来得及说结果。
        let w = in_flight(oid(1), 1);
        drop(Committing::begin([&w].into_iter()));
        w.finished(&meta, Written::durable(lid(2)), Ok(()));
        // 还没走到提交就放弃了。
        let w = in_flight(oid(1), 1);
        w.abandon();
        w.finished(&meta, Written::durable(lid(3)), Ok(()));
        assert_eq!(
            (count(&meta, "replica"), count(&meta, "reclaim_queue")),
            (0, 3)
        );
        // 放弃的刷出，登记又过了租约被回收用掉：晚写下的文件补一条登记。
        let w = in_flight(oid(1), 2);
        w.abandon();
        w.finished(&meta, Written::durable(lid(4)), Ok(()));
        assert_eq!(
            (count(&meta, "replica"), count(&meta, "reclaim_queue")),
            (0, 4)
        );
        // 写失败的没有留下文件，不用登记。
        w.finished(
            &meta,
            Written::durable(lid(5)),
            Err(StorageError::Unavailable),
        );
        assert_eq!(count(&meta, "reclaim_queue"), 4);
        // 放弃不会改掉已经提交的。
        let w = in_flight(oid(1), 1);
        Committing::begin([&w].into_iter()).finish(true);
        w.abandon();
        w.finished(&meta, Written::durable(lid(1)), Ok(()));
        assert_eq!(count(&meta, "replica"), 1);
    }

    #[test]
    fn the_reservation_is_refused_past_the_cap_and_returned_when_dropped() {
        let bg = Arc::new(Background::default());
        let a = bg.reserve(6, 10).unwrap();
        assert!(bg.reserve(6, 10).is_none());
        let b = bg.reserve(4, 10).unwrap();
        assert_eq!(bg.bytes(), 10);
        drop(a);
        assert_eq!(bg.bytes(), 4);
        drop(b);
        assert_eq!(bg.bytes(), 0);
        // 上限为零：什么都不留。
        assert!(bg.reserve(1, 0).is_none());
        // 还没结束的写太多时也不占。
        {
            let mut st = bg.state.lock().unwrap();
            for n in 0..MAX_BACKGROUND_WRITES {
                st.writing.insert((lid(1), ObjectId([n as u8; 16])));
            }
        }
        assert!(bg.reserve(1, 10).is_none());
        bg.state.lock().unwrap().writing.pop_first();
        assert!(bg.reserve(1, 10).is_some());
    }
}
