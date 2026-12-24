//! 把内容写成新的 object：编码、按放置挑存储位置、写到够保底份数、提交时记下。刷出和整理都用它。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use rusqlite::{Transaction, params};

use super::extents::Bytes;
use super::rows::takes_replicas;
use super::writes::{ObjectWrites, WriteJob, Written};
use super::{BlobId, Checksum, Codec, DataError, DataLayer, codec, ts, writes};
use crate::placement::{
    CopyGroup, DesiredState, LocationInfo, MinCopies, ObservedState, Policy, Selector,
    fallback_targets, needed_write_targets, needing_room, plan_beside, write_targets,
};
use crate::storage::{LocationId, ObjectId, StorageError};
use crate::util::random16;

/// 这么大的几段才同时压：小的起线程不值得。
const PACK_TOGETHER_FROM: usize = 1 << 20;

impl DataLayer {
    /// 要往存储位置放 `size` 字节的新数据时用的视图（见 [`needing_room`]）：放下之后可用空间
    /// 会低于保留空间的存储位置算没有空间。整理可以占用保留空间的一小部分。
    pub(super) fn room_for(
        &self,
        view: &[LocationInfo],
        size: u64,
        purpose: Purpose,
    ) -> Vec<LocationInfo> {
        let tile_size = self.tile_size;
        needing_room(view, size, |reserve| match purpose {
            Purpose::Write => 0,
            Purpose::Compact => crate::reserve::Reserve::compaction_allowance(reserve, tile_size),
        })
    }

    /// 压缩的总开关现在开着没有。
    pub(super) fn compressing(&self) -> Result<bool, DataError> {
        Ok(crate::compression::get(&self.meta)?.value)
    }

    /// 把几段内容（和各自在 blob 里的起点）编码、写成 object。
    pub(super) fn upload_all(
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
    pub(super) fn pack(&self, chunks: &[&Bytes], compress: bool) -> Vec<Packed> {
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
    /// 规划时就知道持久副本要求和写缓存凑不够时，缺的那几份和规划里的同时写到备用存储位置：
    /// 它们反正都要写，等规划里的写完再写只会更慢。
    pub(super) fn upload(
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
        let stored = data.len() as u64;
        let view = self.room_for(&self.view(), stored, purpose);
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
        // 持久副本要求和写缓存凑不够：缺的同时写到备用存储位置，加上它们也不够就一份都不写。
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
                return Err(self.min_copies_not_met(&policy, &view, stored, need, reached, &[]));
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
                return Err(self.min_copies_not_met(
                    &policy,
                    &view,
                    stored,
                    need,
                    have,
                    &progress.failed,
                ));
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
                    "INSERT INTO reclaim_queue(object_id, location_id, due_at, claimed, lease, key_id, file_size)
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
    /// `failed` 是这次写失败的存储位置。另外列出持久副本要求、写缓存和备用存储位置本来会用到、
    /// 现在不能写的存储位置（没有接入、下线、离线、只读、没有空间、触到保留空间），并说明
    /// 备用存储位置的情况：没有设置，或者没有存储位置符合。`sized` 是这次写入用的视图
    /// （见 [`DataLayer::room_for`]），按它判断有没有空间；`size` 是要写多少。
    fn min_copies_not_met(
        &self,
        policy: &Policy,
        sized: &[LocationInfo],
        size: u64,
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
                reasons.extend(self.short_so_merge(*loc, size));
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
                .durable_requirement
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
                reasons.extend(self.short_so_merge(l.id, size));
                continue;
            }
            other += 1;
            reasons.push(format!("存储位置 {} {state}", l.name));
        }
        if reasons.is_empty() {
            reasons.push(format!(
                "持久副本要求{}{}选得出的存储位置按计数键算只有这么多份",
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
pub(super) struct Packed {
    pub(super) data: Bytes,
    codec: Codec,
    size: u64,
    /// 试过压缩，压不动（或者太小不值得）。
    pub(super) incompressible: bool,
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
pub(super) struct Uploaded {
    pub(super) blob_offset: u64,
    /// 内容的大小；存下的（压缩过的）是 `stored_size`，`checksum` 是存下的字节的。
    pub(super) len: u64,
    stored_size: u64,
    codec: Codec,
    incompressible: bool,
    pub(super) object_id: ObjectId,
    checksum: Checksum,
    /// 写入时的保底份数和存储位置视图：看剩下的副本够不够。
    min: MinCopies,
    view: Vec<LocationInfo>,
    /// 各份副本写得怎样了。回报时已经达到保底份数，其余可能还在后台写。
    pub(super) writes: Arc<ObjectWrites>,
}

impl Uploaded {
    /// 这几份副本够不够保底份数。
    pub(super) fn enough(&self, written: &[Written]) -> bool {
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
pub(super) fn replacement_writes(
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

/// 写成的副本里，存储位置还在、能记进副本表的。
pub(super) fn still_recordable(
    tx: &Transaction<'_>,
    written: &[Written],
) -> Result<Vec<Written>, DataError> {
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
pub(super) fn commit_object(
    tx: &Transaction<'_>,
    u: &Uploaded,
    written: &[Written],
) -> Result<(), DataError> {
    for w in written {
        let n = tx.execute(
            "DELETE FROM reclaim_queue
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
