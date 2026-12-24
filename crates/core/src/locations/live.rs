//! 运行中的存储位置：接入着哪些、上线、下线、卡住没有回应的，和给数据层看的视图。

use std::fmt;
use std::sync::Arc;

use crate::locations::attach::{AttachError, Attached, Problem, attach_one, managed};
use crate::locations::auto_online::AutoBack;
use crate::locations::records::{LocationRecord, by_name, effective_reserve, list, names, resume};
use crate::locations::{ControlError, auto_online};
use crate::meta::Meta;
use crate::placement::{DesiredState, LocationInfo, ObservedState};
use crate::reserve::Reserve;
use crate::storage::managed::{Health, ManagedStore, WeakManaged};
use crate::storage::{DriverSource, LocationId, ObjectStore, StorageError};

/// 存储位置视图：记录里的标签和期望状态，加上这次启动的接入结果（接入成功算在线）。
pub fn view(meta: &Meta, attached: &Attached) -> Result<Vec<LocationInfo>, ControlError> {
    let global = crate::reserve::global(meta)?;
    Ok(list(meta)?
        .into_iter()
        .map(|r| {
            let online = attached.stores.iter().any(|(id, _)| *id == r.id);
            let space = attached
                .managed
                .iter()
                .find(|(id, _)| *id == r.id)
                .map_or((None, None), |(_, m)| m.health().space());
            let overhead = r.copy_overhead();
            LocationInfo {
                id: r.id,
                name: r.name,
                tags: r.tags,
                desired: r.desired,
                drain_fallback: r.drain_fallback,
                observed: if online {
                    ObservedState::Online
                } else {
                    ObservedState::Offline
                },
                free: space.1,
                reserve: effective_reserve(r.reserve, global, space.0).2,
                overhead,
            }
        })
        .collect())
}

/// 运行时的存储位置视图：记录里的标签和期望状态（短暂缓存），加上各存储位置当前的健康状态和空间。
/// 接入失败的存储位置、离线的存储位置都是离线。
pub struct LiveLocations {
    pub(super) meta: Arc<Meta>,
    managed: std::sync::RwLock<Vec<(LocationId, Arc<ManagedStore>)>>,
    /// 没能接入的存储位置和原因。
    problems: std::sync::Mutex<Vec<(LocationId, Problem)>>,
    /// 正在接入、上线或放开的存储位置：同一个存储位置不会同时被接入两次，刚上线的也不会被
    /// 放开。各记各的，接入时访问驱动不拿着任何锁：一个卡住了不耽误别的。
    busy: std::sync::Mutex<std::collections::BTreeSet<LocationId>>,
    /// 不再使用、但还有进行中的调用没结束的驱动实例：它们还拿着目录里的独占锁，重新接入之前
    /// 要先关掉。调用结束之前照样看着它们：盘可能只是慢，也可能没有回应。
    released: std::sync::Mutex<Vec<(LocationId, WeakManaged)>>,
    /// 见过的存储位置的记录：启动时就有的，和之后添加、已经试过接入一次的（见
    /// [`LiveLocations::attach_added`]）。
    known: std::sync::Mutex<std::collections::BTreeSet<LocationId>>,
    /// 记录和整个文件系统的保留空间（短暂缓存）。
    cache: std::sync::Mutex<Option<(std::time::Instant, Records)>>,
    ttl: std::time::Duration,
    /// 离线后自动上线用的状态。
    pub(super) auto: auto_online::AutoOnline,
}

/// 一个等着上线的存储位置：由用户，或者又能访问之后自动上线（见 `auto`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiting {
    pub id: LocationId,
    pub name: String,
    /// 接入过、使用中丢失的；假是没有接入（启动时或上线时没接入成功，或者没有试过）。
    pub attached: bool,
    /// 又能访问了，只等上线。
    pub reachable: bool,
    /// 会自动上线；`None` 是要用户上线。
    pub auto: Option<AutoBack>,
    /// 为什么离线、为什么没接入；没有出过错时是 `None`。
    pub reason: Option<String>,
}

impl Waiting {
    /// 命令行和日志里的说明：现在怎样，要用户做什么。
    pub fn describe(&self) -> String {
        let name = &self.name;
        let reason = self
            .reason
            .as_ref()
            .map_or(String::new(), |r| format!("（{r}）"));
        if let Some(auto) = &self.auto {
            let now = format!("用 location online {name} 上线，或者在网页上点“上线”");
            let wait = auto_online::duration_text(auto.wait);
            if auto.stuck {
                return format!(
                    "存储位置 {name} 正在自动接入，还没有回应：可能是盘或网络卡住了，检查一下它的连接；这次接入有结果之前不能上线"
                );
            }
            // 试过、失败的：说为什么、什么时候再试，不能说成等着就行。
            if let Some(why) = &auto.failed {
                let failed = format!("上次自动上线失败（{why}）");
                return match auto.back_in {
                    Some(d) => format!(
                        "存储位置 {name} 又能访问了，但{failed}：{}再试；修好之后不想等就{now}",
                        if d.is_zero() {
                            "马上".to_string()
                        } else {
                            format!("约 {}后", auto_online::duration_text(d))
                        }
                    ),
                    None => format!(
                        "存储位置 {name} {}{}，{failed}：能访问之后，连着约 {wait}都能访问就再试；修好之后不想等就{now}",
                        if self.attached {
                            "离线了"
                        } else {
                            "没有接入"
                        },
                        if self.reason.as_ref() == Some(why) {
                            ""
                        } else {
                            &reason
                        },
                    ),
                };
            }
            return match auto.back_in {
                Some(d) if d.is_zero() => format!("存储位置 {name} 又能访问了，马上自动上线"),
                Some(d) => format!(
                    "存储位置 {name} 又能访问了，约 {}后自动上线；不想等就{now}",
                    auto_online::duration_text(d)
                ),
                None => format!(
                    "存储位置 {name} {}{reason}：接回原来的之后，连着约 {wait}都能访问就自动上线；不想等就{now}",
                    if self.attached {
                        "离线了"
                    } else {
                        "没有接入"
                    },
                ),
            };
        }
        if self.reachable {
            format!(
                "存储位置 {name} 又能访问了，但不会自动上线：用 location online {name} 上线，或者在网页上点“上线”"
            )
        } else if self.attached {
            format!(
                "存储位置 {name} 离线了{reason}，不会自动上线：接回后用 location online {name} 上线，或者在网页上点“上线”"
            )
        } else if self.reason.is_some() {
            format!(
                "存储位置 {name} 没有接入{reason}，不会自动再试：接回或修好之后用 location online {name} 上线，或者在网页上点“上线”"
            )
        } else {
            format!(
                "存储位置 {name} 还没有接入，改期望状态不会接入它：用 location online {name} 上线，或者在网页上点“上线”"
            )
        }
    }
}

/// 占着一个存储位置：放开之前别人不能接入、上线或放开它。
pub(super) struct Claim<'a> {
    live: &'a LiveLocations,
    id: LocationId,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.live.busy.lock().unwrap().remove(&self.id);
    }
}

impl LiveLocations {
    pub fn new(meta: Arc<Meta>, attached: &Attached) -> Self {
        let records = list(&meta).unwrap_or_default();
        let problems = attached
            .problems
            .iter()
            .filter_map(|(name, p)| {
                let r = records.iter().find(|r| &r.name == name)?;
                Some((r.id, p.clone()))
            })
            .collect();
        Self {
            meta,
            managed: std::sync::RwLock::new(attached.managed.clone()),
            problems: std::sync::Mutex::new(problems),
            busy: std::sync::Mutex::default(),
            released: std::sync::Mutex::default(),
            known: std::sync::Mutex::new(records.iter().map(|r| r.id).collect()),
            cache: std::sync::Mutex::new(None),
            ttl: std::time::Duration::from_secs(1),
            auto: Default::default(),
        }
    }

    pub(super) fn store_of(&self, id: LocationId) -> Option<Arc<ManagedStore>> {
        let managed = self.managed.read().unwrap();
        managed
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, m)| m.clone())
    }

    /// 离线的（没有接入的也算）又能访问了：最近一次探测读到了它自己的身份标记。
    pub fn reachable(&self, id: LocationId) -> bool {
        self.auto.attempting(id)
            || self
                .health_of(id)
                .or_else(|| self.auto.watched_health(id))
                .is_some_and(|h| h.reachable())
    }

    /// 占住一个存储位置；正有人在接入、上线或放开它时返回 `None`，不等。
    pub(super) fn claim(&self, id: LocationId) -> Option<Claim<'_>> {
        // 占不到时不能造出 `Claim`：丢弃它会放开别人占着的。
        let free = self.busy.lock().unwrap().insert(id);
        free.then(|| Claim { live: self, id })
    }

    pub fn health_of(&self, id: LocationId) -> Option<Arc<Health>> {
        self.managed
            .read()
            .unwrap()
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, m)| m.health())
    }

    /// 当前接入的所有存储位置的管理句柄。
    pub fn managed(&self) -> Vec<Arc<ManagedStore>> {
        self.managed
            .read()
            .unwrap()
            .iter()
            .map(|(_, m)| m.clone())
            .collect()
    }

    /// 一个接入着的存储位置的管理句柄。
    pub(crate) fn managed_of(&self, id: LocationId) -> Option<Arc<ManagedStore>> {
        self.store_of(id)
    }

    /// 占住一个存储位置，正有人占着时等一会儿：只用在刚添加的，别处最多正好也在接入它。
    fn claim_soon(&self, id: LocationId) -> Option<Claim<'_>> {
        for _ in 0..100 {
            if let Some(c) = self.claim(id) {
                return Some(c);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        None
    }

    /// 接入别的进程（命令行）刚添加的存储位置，各只试一次，返回接入了哪几个的名字；没接入上的和启动时
    /// 没接入的一样记下原因，之后由用户上线，或者自动上线。
    ///
    /// 只看这个进程没有见过的记录：启动时就有的、判定离线的、下线的这里不碰。刚添加的
    /// 那个盘没有回应时在自己的线程里等，这里最多等几秒。
    pub fn attach_added(
        self: &Arc<Self>,
        layer: &Arc<crate::data::DataLayer>,
        drivers: &Arc<dyn DriverSource>,
    ) -> Vec<String> {
        let added: Vec<LocationRecord> = {
            let records = list(&self.meta).unwrap_or_default();
            let mut known = self.known.lock().unwrap();
            let new = records.into_iter().filter(|r| known.insert(r.id));
            new.filter(|r| r.desired != DesiredState::Offline).collect()
        };
        let mut attached = Vec::new();
        for rec in added {
            let (live, layer, drivers) = (self.clone(), layer.clone(), drivers.clone());
            let (done, wait) = std::sync::mpsc::channel();
            let name = rec.name.clone();
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = done.send(live.attach_once(&layer, drivers.as_ref(), &rec));
            });
            if wait.recv_timeout(std::time::Duration::from_secs(5)) == Ok(true) {
                attached.push(name);
            }
        }
        attached
    }

    /// 接入一个刚添加的存储位置，返回是不是在这里接入的。
    fn attach_once(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &dyn DriverSource,
        rec: &LocationRecord,
    ) -> bool {
        // 占不到：正由添加它的网页请求接入。
        let Some(_claim) = self.claim(rec.id) else {
            return false;
        };
        if self.health_of(rec.id).is_some() {
            return false;
        }
        let mut result = attach_one(&self.meta, rec, drivers);
        // 添加它的命令记下它之后才放开目录里的锁：等它一下。
        for _ in 0..20 {
            match &result {
                Err(AttachError::Busy(_)) => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    result = attach_one(&self.meta, rec, drivers);
                }
                _ => break,
            }
        }
        match result {
            Ok(store) => {
                self.put_attached(layer, rec.id, store, false);
                // 接入期间移除了或者改成了下线的，以用户的为准。
                let wanted = self.still_wanted(rec.id, false).is_ok();
                if !wanted {
                    self.close(layer, rec.id);
                }
                wanted
            }
            Err(e) => {
                self.set_problem(rec.id, e);
                self.invalidate();
                false
            }
        }
    }

    /// 运行中接入一个已经添加（有记录）但还没接入的存储位置。
    pub fn attach_new(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &dyn DriverSource,
        name: &str,
    ) -> Result<(), String> {
        let rec = by_name(&self.meta, name).map_err(|e| e.to_string())?;
        self.known.lock().unwrap().insert(rec.id);
        let _claim = self
            .claim_soon(rec.id)
            .ok_or_else(|| format!("存储位置 {name} 正在接入，还没有结束"))?;
        if self.health_of(rec.id).is_some() {
            return Ok(());
        }
        let store = attach_one(&self.meta, &rec, drivers).map_err(|e| e.to_string())?;
        self.put_attached(layer, rec.id, store, false);
        self.still_wanted(rec.id, false).map(drop).map_err(|e| {
            self.close(layer, rec.id);
            OnlineError::from(e).to_string()
        })
    }

    /// 接入成功的存储位置交给数据层和视图。`auto`：是自动上线，不是用户要的。
    fn put_attached(
        &self,
        layer: &crate::data::DataLayer,
        id: LocationId,
        store: Arc<dyn ObjectStore>,
        auto: bool,
    ) {
        let m = managed(id, store);
        layer.attach(id, m.clone());
        self.managed.write().unwrap().push((id, m));
        self.problems.lock().unwrap().retain(|(i, _)| *i != id);
        self.auto.attached(id, auto);
        self.invalidate();
    }

    /// 不再使用一个存储位置（它的记录已经移除，或者它下线了）。进行中的调用已经拿到的句柄
    /// 不受影响，它们结束后驱动实例随之释放。
    pub fn detach(&self, layer: &crate::data::DataLayer, id: LocationId) {
        layer.detach(id);
        let mut gone = Vec::new();
        self.managed.write().unwrap().retain(|(i, m)| {
            let keep = *i != id;
            if !keep {
                gone.push(m.clone());
            }
            keep
        });
        self.invalidate();
        {
            let mut released = self.released.lock().unwrap();
            released.retain(|(_, s)| s.upgrade().is_some());
            released.extend(gone.iter().map(|m| (id, m.downgrade())));
        }
        // 最后一个句柄放开时驱动会关掉锁文件，卡住的文件系统上这一步也可能不返回：不在这里等。
        let _ = std::thread::Builder::new().spawn(move || drop(gone));
    }

    /// 等着上线的存储位置：期望状态不是下线，却不能用（判定离线的，或者没有接入的）。
    /// 正在确认是不是离线了的不算。
    pub fn waiting(&self) -> Vec<Waiting> {
        list(&self.meta)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.desired != DesiredState::Offline)
            .filter_map(|r| {
                let health = self.health_of(r.id);
                if health
                    .as_ref()
                    .is_some_and(|h| h.online() || h.confirming())
                {
                    return None;
                }
                let reason = match &health {
                    Some(h) => h.last_error().map(|e| e.message),
                    None => self.problem_of(r.id).map(|p| p.text),
                };
                // 刚添加、正在接入的：还没有结果，不用等用户做什么。
                if health.is_none() && reason.is_none() && self.busy.lock().unwrap().contains(&r.id)
                {
                    return None;
                }
                let reachable = self.reachable(r.id);
                let failed = health.is_some() || reason.is_some();
                Some(Waiting {
                    id: r.id,
                    attached: health.is_some(),
                    reachable,
                    auto: self.auto.plan(&r, failed, reachable),
                    name: r.name,
                    reason,
                })
            })
            .collect()
    }

    /// 还有调用没结束的、放开了的实例。
    fn released(&self) -> Vec<(LocationId, ManagedStore)> {
        let released = self.released.lock().unwrap();
        released
            .iter()
            .filter_map(|(id, s)| Some((*id, s.upgrade()?)))
            .collect()
    }

    /// 接入着的，和放开了还有调用没结束的实例。
    fn instances(&self) -> Vec<(LocationId, ManagedStore)> {
        let mut all: Vec<_> = {
            let attached = self.managed.read().unwrap();
            attached
                .iter()
                .map(|(id, m)| (*id, (**m).clone()))
                .collect()
        };
        all.extend(self.released());
        all
    }

    /// 核对放开了、还有调用没结束的实例的身份标记，在后台做，不等：和接入着的一样，没有回应的
    /// 才会判定离线。由后台维护定期调用。
    pub fn check_released(&self) {
        for (_, m) in self.released() {
            if m.in_use() {
                m.check_marker_in_background();
            }
        }
    }

    /// 接入着的、和放开了的存储位置，一共做完了多少次读写删。在变就是还有进展。
    pub fn calls_done(&self) -> u64 {
        let attached: u64 = self.managed().iter().map(|m| m.calls_done()).sum();
        let released = self.released.lock().unwrap();
        attached + released.iter().map(|(_, m)| m.calls_done()).sum::<u64>()
    }

    /// 关掉在线、没有调用在进行的实例，放开它们目录里的锁。停止时最后做：不靠系统在进程退出之后
    /// 才放开（有的系统会晚一会儿，马上再启动就接入不上）。没有回应的不动，关它会卡住。
    pub fn close_idle(&self) {
        for m in self.managed() {
            if m.health().online() && !m.in_use() {
                let _ = m.close();
            }
        }
    }

    /// 有没有接入着的存储位置正在确认是不是离线了：几秒后回到在线，或者判定离线。
    pub fn confirming(&self) -> bool {
        self.managed().iter().any(|m| m.health().confirming())
    }

    /// 停止时用：剩下的调用是不是都卡在没有回应的存储位置里（见 [`ManagedStore::stuck`]，放开了的
    /// 也一样看），是就返回它们的名字。别的存储位置上还有调用在做，或者什么调用都没有时是空的。
    pub fn stuck(&self) -> Vec<String> {
        let mut ids: Vec<LocationId> = Vec::new();
        for (id, m) in self.instances() {
            if m.stuck() {
                ids.push(id);
            } else if m.in_use() {
                return Vec::new();
            }
        }
        let all = names(&self.meta).unwrap_or_default();
        let mut names: Vec<String> = ids.into_iter().map(|id| all.show(id)).collect();
        names.sort();
        names.dedup();
        names
    }

    /// 不再使用一个存储位置，并且马上关掉它的驱动实例（包括之前放开、还有调用没结束的），这样
    /// 才能重新打开它（目录里的独占锁）。还没结束的调用随之失败，它们没写完的临时文件由重新
    /// 打开时清掉。
    fn close(&self, layer: &crate::data::DataLayer, id: LocationId) {
        self.detach(layer, id);
        let open: Vec<_> = self
            .released
            .lock()
            .unwrap()
            .iter()
            .filter(|(i, _)| *i == id)
            .filter_map(|(_, s)| s.upgrade())
            .collect();
        for s in open {
            let _ = s.close();
        }
    }

    /// 没能接入的原因（启动时或上线时），之后接入成功就清掉。
    pub fn problem_of(&self, id: LocationId) -> Option<Problem> {
        self.problems
            .lock()
            .unwrap()
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, p)| p.clone())
    }

    fn set_problem(&self, id: LocationId, problem: impl Into<Problem>) {
        let mut p = self.problems.lock().unwrap();
        p.retain(|(i, _)| *i != id);
        p.push((id, problem.into()));
    }

    /// 放开期望状态是下线、却还接入着的存储位置：不再经数据层访问它，进行中的调用结束后
    /// 驱动实例释放（目录上的锁随之放开）。期望状态可能是别的进程改的，所以直接读记录，不用缓存。
    /// 不访问存储位置，不会卡住。正在上线的跳过，下一次再看。
    pub fn release_taken_offline(&self, layer: &crate::data::DataLayer) {
        let taken_offline = || {
            list(&self.meta)
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.desired == DesiredState::Offline)
                .map(|r| r.id)
                .collect::<Vec<_>>()
        };
        for id in taken_offline() {
            if self.health_of(id).is_none() {
                continue;
            }
            let Some(_claim) = self.claim(id) else {
                continue;
            };
            // 占住之后再看一次：刚才可能正好上线完，期望状态已经不是下线了。
            if taken_offline().contains(&id) {
                self.detach(layer, id);
            }
        }
    }

    /// 上线：重新接入这个存储位置并核对身份标记，一致才交给数据层使用。
    ///
    /// 已经接入、在线（重新读一次身份标记确认）、期望状态不是下线的，什么也不做。离线的（判定离线，或者启动时、上次上线
    /// 时没接入）先关掉原来的实例再重新接入；期望状态是下线的，接入成功后回到下线之前的期望状态
    /// （启用或只读）。接入期间用户改了期望状态或移除了它的，以用户的为准。接入失败时
    /// 它保持离线（没有接入），原因留给视图。
    pub fn bring_online(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &dyn DriverSource,
        name: &str,
    ) -> Result<BroughtOnline, OnlineError> {
        let id = by_name(&self.meta, name)?.id;
        let _claim = self.claim(id).ok_or_else(|| {
            OnlineError::Failed("它正在接入、上线或放开，还没有结束，过一会儿再试".into())
        })?;
        self.reattach(layer, drivers, id, false)
    }

    /// 占住之后的上线。`auto`：是自动上线，不是用户要的：只接着做还要自动上线的（见
    /// [`Self::still_wanted`]），下线的不动。
    pub(super) fn reattach(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &dyn DriverSource,
        id: LocationId,
        auto: bool,
    ) -> Result<BroughtOnline, OnlineError> {
        if auto {
            self.still_wanted(id, true)?;
        }
        let records = list(&self.meta).map_err(ControlError::from)?;
        let rec = records
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| OnlineError::Failed("它已经被移除了".into()))?;
        if auto && rec.desired == DesiredState::Offline {
            return Err(OnlineError::Unwanted("它的期望状态改成了下线"));
        }
        let current = self.store_of(rec.id);
        // 为什么不能用：不再用原来的实例之后靠它记着，没有重新接入成功也还算意外离线的。
        let mut why = None;
        // 记着在线的也重新读一次标记：盘可能刚被换掉，还没有别的调用发现。
        if rec.desired != DesiredState::Offline
            && let Some(m) = &current
        {
            match m.identity() {
                Ok(_) => return Ok(BroughtOnline::Already),
                // 是本进程的问题，说明不了它怎样：现在的实例照常用，不能关掉。
                Err(StorageError::ProcessLimit(e)) => {
                    return Err(OnlineError::Failed(format!(
                        "没能核对它的身份标记（{e}），它的状态没有变，过一会儿再试"
                    )));
                }
                Err(e) => {
                    let known = m.health().last_error().filter(|_| !m.health().online());
                    why = Some(known.map_or_else(|| e.to_string(), |e| e.message));
                }
            }
        }
        // 先记下再关：文件系统没有回应时，关掉也可能卡很久，这期间已经没有实例可看了。
        if let Some(why) = why {
            self.set_problem(rec.id, why);
        }
        self.close(layer, rec.id);
        let store = match attach_one(&self.meta, rec, drivers) {
            Ok(s) => s,
            Err(e) => {
                let err = match e {
                    AttachError::Mismatch(found) => OnlineError::Mismatch {
                        found,
                        found_name: records
                            .iter()
                            .find(|r| r.id == found)
                            .map(|r| r.name.clone()),
                        expected: rec.id,
                        path: rec.config.get("path").map(str::to_string),
                    },
                    other => OnlineError::Failed(other.to_string()),
                };
                self.set_problem(rec.id, err.to_string());
                if !auto && rec.desired != DesiredState::Offline {
                    self.auto.asked_online(rec.id);
                }
                self.invalidate();
                return Err(err);
            }
        };
        // 接入要花时间，这期间用户可能改了期望状态、或者移除了它：以用户新做的为准。
        // 交给数据层之前看一次，之后再看一次（这两步之间也可能改）。
        if rec.desired == DesiredState::Offline
            && let Err(e) = resume(&self.meta, id, DesiredState::Offline)
        {
            let _ = store.close();
            return Err(OnlineError::Failed(e.to_string()));
        }
        let loss = (self.problem_of(id), self.auto.lost_since(id));
        if let Err(e) = self.still_wanted(id, auto) {
            let _ = store.close();
            self.keep_loss(id, loss, &e);
            return Err(e.into());
        }
        self.put_attached(layer, id, store, auto);
        match self.still_wanted(id, auto) {
            Ok(desired) => Ok(BroughtOnline::Online(desired)),
            Err(e) => {
                self.close(layer, id);
                self.keep_loss(id, loss, &e);
                Err(e.into())
            }
        }
    }

    /// 原来的实例关掉了，却没有接入：还是意外离线的，记着原因和从什么时候起（`loss`），之后照样能
    /// 自动上线。用户下线了、移除了它的不算意外离线，不留。
    fn keep_loss(
        &self,
        id: LocationId,
        loss: (Option<Problem>, Option<auto_online::Lost>),
        e: &Stop,
    ) {
        let (reason, since) = match e {
            Stop::User(_) => (None, None),
            Stop::Paused | Stop::Unknown(_) => loss,
        };
        match reason {
            Some(reason) => self.set_problem(id, reason),
            None => self.problems.lock().unwrap().retain(|(i, _)| *i != id),
        }
        self.auto.set_lost(id, since);
    }

    /// 正在接入的存储位置现在的期望状态；接入期间它被移除了、或者被改成了下线，就不该再接入。
    /// 自动上线的（`auto`），用户关了这个设置、下线过它（又改了回来的也算）、或者常驻进程要停止了，
    /// 也不再接入。
    fn still_wanted(&self, id: LocationId, auto: bool) -> Result<DesiredState, Stop> {
        let now = list(&self.meta).map_err(|e| Stop::Unknown(e.to_string()))?;
        match now.iter().find(|r| r.id == id) {
            Some(r) if r.desired == DesiredState::Offline => {
                Err(Stop::User("接入期间它的期望状态改成了下线，没有接入"))
            }
            Some(r) if auto && !(self.auto.running() && auto_online::may_return(r)) => {
                Err(Stop::Paused)
            }
            Some(_) if auto && self.auto.user_offline(id) => {
                Err(Stop::User("接入期间用户下线过它，没有接入"))
            }
            Some(r) => Ok(r.desired),
            None => Err(Stop::User("接入期间它被移除了")),
        }
    }

    pub fn invalidate(&self) {
        *self.cache.lock().unwrap() = None;
    }

    fn records(&self) -> Records {
        let mut c = self.cache.lock().unwrap();
        if let Some((at, recs)) = c.as_ref()
            && at.elapsed() < self.ttl
        {
            return recs.clone();
        }
        let recs = (
            list(&self.meta).unwrap_or_default(),
            crate::reserve::global(&self.meta).unwrap_or_default(),
        );
        *c = Some((std::time::Instant::now(), recs.clone()));
        recs
    }
}

/// 存储位置的记录，和整个文件系统的保留空间。
type Records = (Vec<LocationRecord>, Option<Reserve>);

impl crate::placement::Locations for LiveLocations {
    /// 有调用没结束的实例（包括放开了的）都已经判定离线。
    fn lost(&self, id: LocationId) -> bool {
        let busy: Vec<ManagedStore> = self
            .instances()
            .into_iter()
            .filter(|(i, m)| *i == id && m.in_use())
            .map(|(_, m)| m)
            .collect();
        !busy.is_empty() && busy.iter().all(|m| m.health().offline_for().is_some())
    }

    fn locations(&self) -> Vec<LocationInfo> {
        let (records, global) = self.records();
        records
            .into_iter()
            .map(|r| {
                let h = self.health_of(r.id);
                let online = h.as_ref().is_some_and(|h| h.online());
                let (total, free) = h.as_ref().map_or((None, None), |h| h.space());
                let overhead = r.copy_overhead();
                LocationInfo {
                    id: r.id,
                    name: r.name,
                    tags: r.tags,
                    desired: r.desired,
                    drain_fallback: r.drain_fallback,
                    observed: if online {
                        ObservedState::Online
                    } else {
                        ObservedState::Offline
                    },
                    free,
                    reserve: effective_reserve(r.reserve, global, total).2,
                    overhead,
                }
            })
            .collect()
    }
}

/// 上线的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroughtOnline {
    /// 已经在线，什么也没做。
    Already,
    /// 重新接入了，身份标记核对过；带着现在的期望状态（下线的回到了下线之前的期望状态）。
    Online(DesiredState),
}

/// 上线失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnlineError {
    /// 读到的身份标记不是这个存储位置的：接错了盘，或者是别的文件系统的存储位置。
    Mismatch {
        expected: LocationId,
        found: LocationId,
        /// 读到的标记属于这个文件系统里的哪个存储位置；不认识时没有。
        found_name: Option<String>,
        /// 配置里的目录（驱动有这一项时）。
        path: Option<String>,
    },
    /// 接入期间用户改了主意（下线、移除、关了自动上线），或者在停止了：不是失败。
    Unwanted(&'static str),
    /// 没有这个存储位置，或者元数据库出错。
    Control(ControlError),
    /// 读不到，或者别的原因。
    Failed(String),
}

/// 接到一半不再接入的原因。
enum Stop {
    /// 用户下线了它，或者移除了它。
    User(&'static str),
    /// 不再自动上线：用户关了这个设置，或者常驻进程要停止了。它仍是意外离线的。
    Paused,
    /// 读不出还要不要它。
    Unknown(String),
}

impl From<ControlError> for OnlineError {
    fn from(e: ControlError) -> Self {
        Self::Control(e)
    }
}

impl From<Stop> for OnlineError {
    fn from(s: Stop) -> Self {
        match s {
            Stop::User(m) => Self::Unwanted(m),
            Stop::Paused => Self::Unwanted("不再自动上线它，没有接入"),
            Stop::Unknown(m) => Self::Failed(m),
        }
    }
}

impl fmt::Display for OnlineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mismatch {
                found, found_name, ..
            } => match found_name {
                Some(n) => write!(
                    f,
                    "身份标记不符：接上的像是存储位置 {n}（{found}），不是这一个。接错盘了吗？"
                ),
                None => write!(
                    f,
                    "身份标记不符：接上的不是这个存储位置（读到的标记是 {found}，这个文件系统里没有它）。接错盘了吗？"
                ),
            },
            Self::Unwanted(m) => write!(f, "{m}"),
            Self::Control(e) => write!(f, "{e}"),
            Self::Failed(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for OnlineError {}

#[cfg(test)]
mod tests;
