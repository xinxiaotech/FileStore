//! 核对单个 blob：从它当前读得到的 object 出发，逐份算数的副本读出来核对大小和校验和；
//! 做完（没有被取消）时按整体检查的规则修复，同样受“大量丢失时暂停”约束（见 `repair` 模块）。
//!
//! 一次核对的状态只在内存里，保留到被关闭或再次核对；进程重启后没有了，重新核对即可，
//! 已经记下的最后核对时间、做过的修复不受影响。核对的过程只读存储位置，所以随时可以取消，
//! 取消的不修复。核对期间被改写或整理换掉的 object 不再属于这个 blob，汇总时不算它们。

use std::collections::{BTreeSet, HashMap};

use super::repair::{Found, Scope};
use super::undecodable::{Decoded, Undecodable};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::params;

use super::{BlobId, Checksum, DataError, DataLayer};
use crate::storage::{LocationId, ObjectId};

/// 一份副本在一次核对里的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplicaCheck {
    /// 这次核对还没轮到，或者取消了没核对到。
    Pending,
    Checking,
    Ok,
    /// 存储位置上没有这个对象。
    Missing,
    /// 大小或校验和不符。
    Corrupt,
    /// 所在的存储位置没有接入，或者读它时出了“不存在”以外的错误：不能说无误，也不能说有问题。
    Unreachable,
    /// 核对之后修复时被隔离了，等调和器补齐。
    Quarantined,
}

/// 一个 tile 的核对状态，取其中最差的：有问题、等待补齐、接入不上、还没完成、全部无误。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileCheck {
    Problem,
    /// 有问题的副本已经隔离，等调和器补齐。
    Refill,
    Unreachable,
    Checking,
    Pending,
    Ok,
}

impl TileCheck {
    fn of(replicas: &[ReplicaCheck]) -> TileCheck {
        let has = |s: ReplicaCheck| replicas.contains(&s);
        if has(ReplicaCheck::Missing) || has(ReplicaCheck::Corrupt) {
            TileCheck::Problem
        } else if has(ReplicaCheck::Quarantined) {
            TileCheck::Refill
        } else if has(ReplicaCheck::Unreachable) {
            TileCheck::Unreachable
        } else if has(ReplicaCheck::Checking)
            || (has(ReplicaCheck::Pending) && has(ReplicaCheck::Ok))
        {
            // 一部分核对完、一部分没有，也算还在核对。
            TileCheck::Checking
        } else if has(ReplicaCheck::Pending) {
            TileCheck::Pending
        } else {
            TileCheck::Ok
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyPhase {
    /// 没有核对过，或者结果已经关闭。
    Idle,
    Running,
    Cancelled,
    Done,
}

/// 一份有问题的副本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyProblem {
    /// 这个 object 所在的第一个 tile。
    pub tile: u64,
    pub object: ObjectId,
    pub location: LocationId,
    /// `Missing` 或 `Corrupt`。
    pub state: ReplicaCheck,
    /// 这个 object 另有一份这次核对通过的副本：数据还在，可以修复。
    pub has_good: bool,
    /// 没有通过的副本，但还有接入不上的副本，或者在暂停了自动修复的存储位置上丢失的副本，或者
    /// 元数据库恢复之后还有存储位置没查到（副本可能搬到了那里），或者缺密钥（`unopened`）：
    /// 可能还在，恢复之后再核对。两者都不是、并且核对已经完成时，这个 object 已经丢失。
    pub waiting: bool,
    /// 在等的是打不开的密钥（见 [`super::CheckReport::unopened`]）：原因，说出要哪把主密钥。
    pub unopened: Option<String>,
    /// 核对完已经隔离（修复了）。
    pub quarantined: bool,
    /// 所在的存储位置暂停了自动修复，没有隔离。
    pub held: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyReport {
    pub phase: VerifyPhase,
    /// 要读出的副本数和总字节数。没有核对时按现在的样子算，核对开始后是开始时定下的。
    pub replica_count: usize,
    pub bytes: u64,
    /// 已经核对的副本数（含接入不上和有问题的）。
    pub done: usize,
    /// 写过的 tile 的状态，按编号排。没有核对时为空。
    pub tiles: Vec<(u64, TileCheck)>,
    /// 已核对的副本按结论计数。
    pub ok: usize,
    pub corrupt: usize,
    pub missing: usize,
    pub unreachable: usize,
    /// 接入不上的副本所在的存储位置。
    pub unreachable_at: Vec<LocationId>,
    pub problems: Vec<VerifyProblem>,
    /// 副本完好、却解不开的 object：所在的第一个 tile，和原因。不隔离。
    pub undecodable: Vec<(u64, Undecodable)>,
    /// 核对完隔离的份数。
    pub quarantined: usize,
}

struct Target {
    object: ObjectId,
    location: LocationId,
    size: u64,
    checksum: Checksum,
}

struct RunState {
    phase: VerifyPhase,
    /// 下一份要核对的副本在 `targets` 里的位置，也就是已经核对的份数。
    next: usize,
    /// 每份副本核对的结论（无误、丢失、损坏、接入不上）；修复之后也不改。
    results: HashMap<(ObjectId, LocationId), ReplicaCheck>,
    /// 解过的 object，和其中解不开的。
    decoded: Decoded,
    /// 核对完修复时隔离的副本。
    quarantined: BTreeSet<(ObjectId, LocationId)>,
    /// 所在的存储位置暂停了自动修复、没有隔离的有问题的副本。
    held: BTreeSet<(ObjectId, LocationId)>,
    /// 核对完在别的存储位置上找回、记成副本的；它们的结论也在 `results` 里（无误）。
    refound: BTreeSet<(ObjectId, LocationId)>,
    /// 没有好副本、又说不准的 object，和原因。
    unopened: HashMap<ObjectId, String>,
}

/// 对一个 blob 的一次核对。
pub struct VerifyRun {
    seq: u64,
    targets: Vec<Target>,
    bytes: u64,
    cancel: AtomicBool,
    state: Mutex<RunState>,
}

impl VerifyRun {
    /// 核对下一份副本。还有要核对的返回真；核对完（并且修复完）或被取消返回假。
    pub fn step(&self, layer: &DataLayer) -> bool {
        let index = {
            let mut st = self.state.lock().unwrap();
            if st.phase != VerifyPhase::Running {
                return false;
            }
            if self.cancel.load(Ordering::Relaxed) {
                st.phase = VerifyPhase::Cancelled;
                drop(st);
                layer.flush_verified();
                return false;
            }
            if st.next >= self.targets.len() {
                drop(st);
                self.settle(layer);
                return false;
            }
            st.next
        };
        let t = &self.targets[index];
        // 副本记录已经不在了（被整理换掉、被迁走、文件被删）：不属于这个 blob 了，不读。
        let mut decoded = std::mem::take(&mut self.state.lock().unwrap().decoded);
        let result = match layer.has_replica(t.object, t.location) {
            Ok(true) => Some(layer.check_replica_decoding(
                t.object,
                t.location,
                t.size,
                t.checksum,
                &mut decoded,
            )),
            Ok(false) => None,
            Err(_) => Some(ReplicaCheck::Unreachable),
        };
        let mut st = self.state.lock().unwrap();
        st.decoded = decoded;
        if let Some(r) = result {
            st.results.insert((t.object, t.location), r);
        }
        st.next = index + 1;
        true
    }

    /// 全部核对完：按整体检查的规则修复，然后标为做完。修复出错时只是不修复，结果照样给出。
    /// 修复期间仍算在核对，不会被再次开始。
    fn settle(&self, layer: &DataLayer) {
        layer.flush_verified();
        let mut found: Vec<Found> = {
            let st = self.state.lock().unwrap();
            self.targets
                .iter()
                .filter_map(|t| {
                    let result = *st.results.get(&(t.object, t.location))?;
                    Some(Found {
                        object: t.object,
                        loc: t.location,
                        size: t.size,
                        checksum: t.checksum,
                        result,
                        its_own: false,
                        quarantined: false,
                    })
                })
                .collect()
        };
        // 等别的修复做完的时候被取消，也不修复。
        let cancelled = || self.cancel.load(Ordering::Relaxed);
        let refound = layer
            .find_elsewhere(&mut found, &mut |_, _| !cancelled())
            .unwrap_or_default();
        let settled = if cancelled() {
            None
        } else {
            layer
                .settle(found, Scope::Part, &refound.objects(), &cancelled)
                .ok()
                .flatten()
        };
        let mut st = self.state.lock().unwrap();
        for key in refound.copies {
            st.results.insert(key, ReplicaCheck::Ok);
            st.refound.insert(key);
        }
        match settled {
            Some(s) => {
                st.quarantined = s.quarantined.into_iter().collect();
                st.held = s.held.into_iter().collect();
                st.unopened = s.unopened.into_iter().collect();
                st.phase = VerifyPhase::Done;
            }
            // 修复之前被取消（或者修复出错）：不修复，结果照样留着。
            None if self.cancel.load(Ordering::Relaxed) => st.phase = VerifyPhase::Cancelled,
            None => st.phase = VerifyPhase::Done,
        }
    }

    /// 核对完改动了副本表（隔离或找回了副本）：要调和补齐或移除多余的。
    pub fn changed_replicas(&self) -> bool {
        let st = self.state.lock().unwrap();
        !st.quarantined.is_empty() || !st.refound.is_empty()
    }

    fn finished(&self) -> bool {
        self.state.lock().unwrap().phase != VerifyPhase::Running
    }
}

/// 各个 blob 的核对：每个 blob 同时只有一次，结果留到关闭或再次核对。
#[derive(Default)]
pub struct VerifyRuns {
    runs: Mutex<HashMap<BlobId, Arc<VerifyRun>>>,
    seq: Mutex<u64>,
}

/// 保留的核对结果的个数上限；超过时丢掉最早结束的。
const KEEP_RUNS: usize = 64;

impl VerifyRuns {
    /// 开始核对，之前的结果丢弃。已经在核对的返回 `None`，不重新开始。
    /// 调用方负责反复调用 [`VerifyRun::step`] 直到它返回假；[`VerifyRuns::start`] 在后台线程里做这件事。
    pub fn begin(
        &self,
        layer: &DataLayer,
        blob: BlobId,
    ) -> Result<Option<Arc<VerifyRun>>, DataError> {
        let targets = layer.verify_targets(blob)?;
        let mut runs = self.runs.lock().unwrap();
        if runs.get(&blob).is_some_and(|r| !r.finished()) {
            return Ok(None);
        }
        if runs.len() >= KEEP_RUNS
            && let Some(oldest) = runs
                .iter()
                .filter(|(_, r)| r.finished())
                .min_by_key(|(_, r)| r.seq)
                .map(|(b, _)| *b)
        {
            runs.remove(&oldest);
        }
        let seq = {
            let mut s = self.seq.lock().unwrap();
            *s += 1;
            *s
        };
        let run = Arc::new(VerifyRun {
            seq,
            bytes: targets.iter().map(|t| t.size).sum(),
            targets,
            cancel: AtomicBool::new(false),
            state: Mutex::new(RunState {
                phase: VerifyPhase::Running,
                next: 0,
                results: HashMap::new(),
                decoded: Decoded::default(),
                quarantined: BTreeSet::new(),
                held: BTreeSet::new(),
                refound: BTreeSet::new(),
                unopened: HashMap::new(),
            }),
        });
        runs.insert(blob, run.clone());
        Ok(Some(run))
    }

    /// 开始核对，在后台线程里跑完。已经在核对的不重新开始。核对完隔离或找回了副本时调用
    /// `after_repair`（常驻进程用它马上开始调和）。
    pub fn start(
        &self,
        layer: &Arc<DataLayer>,
        blob: BlobId,
        after_repair: impl FnOnce() + Send + 'static,
    ) -> Result<(), DataError> {
        if let Some(run) = self.begin(layer, blob)? {
            let layer = layer.clone();
            std::thread::spawn(move || {
                while run.step(&layer) {}
                if run.changed_replicas() {
                    after_repair();
                }
            });
        }
        Ok(())
    }

    /// 取消：在两份副本之间生效，已经得到的结果保留。
    pub fn cancel(&self, blob: BlobId) {
        if let Some(run) = self.runs.lock().unwrap().get(&blob) {
            run.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// 关闭结果；还在核对的先取消。
    pub fn close(&self, blob: BlobId) {
        if let Some(run) = self.runs.lock().unwrap().remove(&blob) {
            run.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// 这个 blob 有核对（进行中或有结果）时，各份副本的状态；没轮到的不在里面。
    pub fn replica_checks(
        &self,
        blob: BlobId,
    ) -> Option<HashMap<(ObjectId, LocationId), ReplicaCheck>> {
        let run = self.runs.lock().unwrap().get(&blob).cloned()?;
        let st = run.state.lock().unwrap();
        let mut out = st.results.clone();
        for key in &st.quarantined {
            out.insert(*key, ReplicaCheck::Quarantined);
        }
        if st.phase == VerifyPhase::Running
            && let Some(t) = run.targets.get(st.next)
        {
            out.insert((t.object, t.location), ReplicaCheck::Checking);
        }
        Some(out)
    }

    /// 核对的进度和结果，只算现在还属于这个 blob 的副本。
    pub fn report(&self, layer: &DataLayer, blob: BlobId) -> Result<VerifyReport, DataError> {
        let (_, visible) = layer.visible_objects(blob)?;
        let replicas = layer.blob_replicas(blob, false)?;
        let run = self.runs.lock().unwrap().get(&blob).cloned();
        let Some(run) = run else {
            let targets = layer.verify_targets(blob)?;
            return Ok(VerifyReport {
                phase: VerifyPhase::Idle,
                replica_count: targets.len(),
                bytes: targets.iter().map(|t| t.size).sum(),
                done: 0,
                tiles: Vec::new(),
                ok: 0,
                corrupt: 0,
                missing: 0,
                unreachable: 0,
                unreachable_at: Vec::new(),
                problems: Vec::new(),
                undecodable: Vec::new(),
                quarantined: 0,
            });
        };
        let (phase, done, results, undecodable, quarantined, held, refound, unopened) = {
            let st = run.state.lock().unwrap();
            (
                st.phase,
                st.next,
                st.results.clone(),
                st.decoded.bad.clone(),
                st.quarantined.clone(),
                st.held.clone(),
                st.refound.clone(),
                st.unopened.clone(),
            )
        };
        // 这次核对过的 object 只看核对过的副本：之后才有的（比如修复后补齐的）不算，免得
        // 显示成“没核对”。这次没有核对的 object（核对之后才写的）照常算“本次未核对”。
        let targets: BTreeSet<(ObjectId, LocationId)> = run
            .targets
            .iter()
            .map(|t| (t.object, t.location))
            .chain(refound)
            .collect();
        let checked_objects: BTreeSet<ObjectId> = run.targets.iter().map(|t| t.object).collect();
        let checks = self.replica_checks(blob).unwrap_or_default();
        let somewhere_unseen =
            layer.recovery_hold()?.is_some() && !layer.absent_locations().is_empty();
        let state_of = |object: ObjectId, loc: LocationId| {
            checks
                .get(&(object, loc))
                .copied()
                .unwrap_or(ReplicaCheck::Pending)
        };
        let mut report = VerifyReport {
            phase,
            replica_count: run.targets.len(),
            bytes: run.bytes,
            done,
            tiles: Vec::with_capacity(visible.len()),
            ok: 0,
            corrupt: 0,
            missing: 0,
            unreachable: 0,
            unreachable_at: Vec::new(),
            problems: Vec::new(),
            undecodable: Vec::new(),
            quarantined: quarantined.len(),
        };
        let mut seen: BTreeSet<ObjectId> = BTreeSet::new();
        let mut unreachable_at: BTreeSet<LocationId> = BTreeSet::new();
        for (tile, objects) in &visible {
            let mut states = Vec::new();
            let mut broken = false;
            for o in objects {
                // 现在还算数的副本加上这次隔离的，只要这次核对过的。
                let mut list: Vec<LocationId> = replicas
                    .get(&o.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .map(|r| r.loc)
                    .chain(
                        quarantined
                            .iter()
                            .filter(|(q, _)| *q == o.id)
                            .map(|(_, l)| *l),
                    )
                    .filter(|l| !checked_objects.contains(&o.id) || targets.contains(&(o.id, *l)))
                    .collect();
                list.sort();
                list.dedup();
                let of_object: Vec<ReplicaCheck> =
                    list.iter().map(|l| state_of(o.id, *l)).collect();
                states.extend(&of_object);
                let bad = undecodable.iter().find(|(b, _)| *b == o.id);
                broken |= bad.is_some();
                if !seen.insert(o.id) {
                    continue;
                }
                report.undecodable.extend(bad.map(|b| (*tile, b.clone())));
                let verdicts: Vec<ReplicaCheck> = list
                    .iter()
                    .map(|l| {
                        results
                            .get(&(o.id, *l))
                            .copied()
                            .unwrap_or(ReplicaCheck::Pending)
                    })
                    .collect();
                let has_good = verdicts.contains(&ReplicaCheck::Ok);
                let waiting = !has_good
                    && (somewhere_unseen
                        || unopened.contains_key(&o.id)
                        || list.iter().zip(&verdicts).any(|(l, v)| {
                            *v == ReplicaCheck::Unreachable
                                || (*v == ReplicaCheck::Missing && held.contains(&(o.id, *l)))
                        }));
                for (loc, state) in list.iter().zip(&verdicts) {
                    match state {
                        ReplicaCheck::Ok => report.ok += 1,
                        ReplicaCheck::Unreachable => {
                            report.unreachable += 1;
                            unreachable_at.insert(*loc);
                        }
                        ReplicaCheck::Missing | ReplicaCheck::Corrupt => {
                            if *state == ReplicaCheck::Missing {
                                report.missing += 1;
                            } else {
                                report.corrupt += 1;
                            }
                            report.problems.push(VerifyProblem {
                                tile: *tile,
                                object: o.id,
                                location: *loc,
                                state: *state,
                                has_good,
                                waiting,
                                unopened: unopened.get(&o.id).cloned(),
                                quarantined: quarantined.contains(&(o.id, *loc)),
                                held: held.contains(&(o.id, *loc)),
                            });
                        }
                        _ => {}
                    }
                }
            }
            let check = match broken {
                true => TileCheck::Problem,
                false => TileCheck::of(&states),
            };
            report.tiles.push((*tile, check));
        }
        report.unreachable_at = unreachable_at.into_iter().collect();
        Ok(report)
    }
}

impl DataLayer {
    /// 核对一个 blob 要读的副本：按 tile 的顺序，每个读得到的 object 的每一份副本，
    /// 一个 object 只列一次。被完全遮住的 object 对内容没有贡献，不核对。
    fn verify_targets(&self, blob: BlobId) -> Result<Vec<Target>, DataError> {
        let (_, visible) = self.visible_objects(blob)?;
        let replicas = self.blob_replicas(blob, false)?;
        let mut seen: BTreeSet<ObjectId> = BTreeSet::new();
        let mut out = Vec::new();
        for o in visible.values().flatten() {
            if !seen.insert(o.id) {
                continue;
            }
            for r in replicas.get(&o.id).map(Vec::as_slice).unwrap_or_default() {
                out.push(Target {
                    object: o.id,
                    location: r.loc,
                    size: o.size,
                    checksum: o.checksum,
                });
            }
        }
        Ok(out)
    }

    fn has_replica(&self, object: ObjectId, loc: LocationId) -> Result<bool, DataError> {
        self.meta.with(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM replica
                 WHERE object_id=?1 AND location_id=?2 AND quarantined_at IS NULL",
                params![object.0.as_slice(), loc.0.as_slice()],
                |r| r.get(0),
            )?;
            Ok(n > 0)
        })
    }
}
