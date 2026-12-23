//! 外部驱动的实例：一个存储位置一个驱动进程，把驱动接口的调用变成请求，进程没了就重新启动。

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Map, Value, json};

use super::ExternalDriver;
use super::manifest::PROTOCOL;
use super::process::{CallError, Process, Reply, Wait};
use crate::storage::{
    Capabilities, Config, Limits, LocationId, ObjectId, ObjectStore, Stat, StorageError,
};
use crate::util::{hex, random16};

const MIB: u64 = 1024 * 1024;

/// 驱动没有说时，object 最大多少。
const DEFAULT_MAX: u64 = 64 * MIB;
/// 再大也不行：object 整个放在内存里。
const HARD_MAX: u64 = 1024 * MIB;

/// 在网络上的存储位置，空闲时的核对和查空间多久之内用上次的结果。
const REUSE: Duration = Duration::from_secs(60);

/// 驱动说没有某个 object 时，这么久之内核对过身份标记的就相信它。
const BELIEVE: Duration = Duration::from_secs(5);

/// 活过这么久的进程退出，算偶然：重新从最短的间隔算起。
const LONG_ENOUGH: Duration = Duration::from_secs(60);

const SNAPSHOT_FILE: &str = "filestore-snapshot.";

enum Phase {
    Live(Arc<Process>),
    /// 有一个调用正在重新启动它，别的等着（启动有时限）。
    Starting,
    /// 没有在运行；`until` 之后的第一次调用再启动。
    Down {
        until: Instant,
        error: StorageError,
    },
    Closed,
}

struct State {
    phase: Phase,
    /// 接连几次没有活多久。
    failures: u32,
    /// 接入过的存储位置：重新启动之后要重新接入。
    claimed: Option<LocationId>,
    limits: Limits,
    snapshots: bool,
}

#[derive(Default)]
struct Recent {
    identity: Option<(Instant, LocationId)>,
    stat: Option<(Instant, Stat)>,
}

pub struct ExternalStore {
    driver: Arc<ExternalDriver>,
    config: Config,
    state: Mutex<State>,
    changed: Condvar,
    recent: Mutex<Recent>,
    /// 上一次为了“没有这个 object”核对身份标记、确认还是它，是什么时候。
    in_place: Mutex<Option<Instant>>,
}

struct Opened {
    process: Arc<Process>,
    limits: Limits,
    snapshots: bool,
}

impl ExternalStore {
    pub fn open(driver: Arc<ExternalDriver>, config: Config) -> Result<Self, StorageError> {
        let o = start(&driver, &config).inspect_err(|e| driver.note(&e.to_string()))?;
        Ok(Self {
            driver,
            config,
            state: Mutex::new(State {
                phase: Phase::Live(o.process),
                failures: 0,
                claimed: None,
                limits: o.limits,
                snapshots: o.snapshots,
            }),
            changed: Condvar::new(),
            recent: Mutex::default(),
            in_place: Mutex::default(),
        })
    }

    /// 现在能用的进程；没有就启动一个。启动有时限，别的调用等同一次启动。
    fn process(&self) -> Result<Arc<Process>, StorageError> {
        let mut s = self.state.lock().unwrap();
        loop {
            match &s.phase {
                Phase::Closed => return Err(StorageError::Unavailable),
                Phase::Starting => s = self.changed.wait(s).unwrap(),
                Phase::Live(p) if p.alive() => return Ok(p.clone()),
                Phase::Live(p) => {
                    let why = p.why().unwrap_or_else(|| "它在停止".into());
                    let died = p.died_at().unwrap_or_else(Instant::now);
                    if died.saturating_duration_since(p.started) >= LONG_ENOUGH {
                        s.failures = 0;
                    }
                    let why = StorageError::Transient(format!("驱动没有在运行：{why}"));
                    self.down(&mut s, died, why);
                }
                Phase::Down { until, error } => {
                    if Instant::now() < *until {
                        return Err(error.clone());
                    }
                    s.phase = Phase::Starting;
                    let claimed = s.claimed;
                    drop(s);
                    let started = self.restart(claimed);
                    s = self.state.lock().unwrap();
                    self.changed.notify_all();
                    // 启动的时候关掉了它。
                    if matches!(s.phase, Phase::Closed) {
                        drop(s);
                        if let Ok(o) = started {
                            o.process.stop(self.driver.timing.stop);
                        }
                        return Err(StorageError::Unavailable);
                    }
                    match started {
                        Ok(o) => {
                            s.limits = o.limits;
                            s.snapshots = o.snapshots;
                            s.phase = Phase::Live(o.process.clone());
                            return Ok(o.process);
                        }
                        Err(e) => {
                            self.driver.note(&e.to_string());
                            self.down(&mut s, Instant::now(), e.clone());
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    /// 记下它没有在运行，过一会儿才能再启动，每次加倍。
    fn down(&self, s: &mut State, since: Instant, error: StorageError) {
        let t = &self.driver.timing;
        let pause = t
            .pause
            .saturating_mul(1 << s.failures.min(16))
            .min(t.pause_max);
        s.failures = s.failures.saturating_add(1);
        s.phase = Phase::Down {
            until: since + pause,
            error,
        };
    }

    /// 重新启动，原来接入着的重新核对身份标记、接入。
    fn restart(&self, claimed: Option<LocationId>) -> Result<Opened, StorageError> {
        let o = start(&self.driver, &self.config)?;
        if let Some(id) = claimed {
            let again = identity_of(&self.driver, &o.process, true).and_then(|found| {
                if found != Some(id) {
                    return Err(StorageError::IdentityMismatch);
                }
                claim_on(&self.driver, &o.process, id)
            });
            if let Err(e) = again {
                o.process.stop(self.driver.timing.stop);
                return Err(e);
            }
        }
        Ok(o)
    }

    /// 发一个请求。`max_body` 是回答里的内容最多多少字节。
    pub(super) fn call(
        &self,
        op: &str,
        fields: Map<String, Value>,
        body: Option<Vec<u8>>,
        max_body: u64,
    ) -> Result<Reply, StorageError> {
        let r = self
            .process()
            .and_then(|p| request(&self.driver, &p, op, fields, body, max_body));
        if let Err(e) = &r
            && !matches!(e, StorageError::NotFound | StorageError::AlreadyExists)
        {
            // 出过错之后，要用真的问来的，不用记着的。
            *self.recent.lock().unwrap() = Recent::default();
        }
        r
    }

    fn really(&self, e: StorageError) -> StorageError {
        match e {
            StorageError::NotFound => self.missing(),
            e => e,
        }
    }

    /// 驱动说没有这个 object：先确认存储位置还在那里。盘拔了、没有挂载、远端的目录整个不见了，写得
    /// 不仔细的驱动也说“没有”，信了它就会把那里的副本都当成丢了。
    fn missing(&self) -> StorageError {
        let Some(own) = self.state.lock().unwrap().claimed else {
            return StorageError::NotFound;
        };
        // 拿着它去读：同时有几个没有的，只核对一次。
        let mut seen = self.in_place.lock().unwrap();
        if seen.is_some_and(|t| t.elapsed() < BELIEVE) {
            return StorageError::NotFound;
        }
        let now = Instant::now();
        *seen = None;
        match self.identity_from_device() {
            Ok(Some(id)) if id == own => {
                *seen = Some(now);
                StorageError::NotFound
            }
            Ok(_) => StorageError::IdentityMismatch,
            Err(e) => e,
        }
    }

    fn running(&self) -> bool {
        matches!(&self.state.lock().unwrap().phase, Phase::Live(p) if p.alive())
    }

    fn snapshot_call(&self, op: &str, fields: Map<String, Value>) -> Result<Reply, StorageError> {
        // 先保证启动过：有没有快照区是它启动时说的。
        self.process()?;
        if !self.state.lock().unwrap().snapshots {
            return Err(StorageError::Unsupported);
        }
        self.call(op, fields, None, 0)
    }

    /// 在工作目录里建一个交接快照用的文件。
    fn handover(&self) -> Result<(TempFile, std::fs::File), StorageError> {
        let dir = self.driver.state_dir().map_err(StorageError::Transient)?;
        clean_handover(&dir);
        let path = dir.join(format!("{SNAPSHOT_FILE}{}", hex(&random16())));
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let f = o.open(&path).map_err(|e| local(&e))?;
        Ok((TempFile(path), f))
    }

    #[cfg(test)]
    pub fn current(&self) -> Option<Arc<Process>> {
        match &self.state.lock().unwrap().phase {
            Phase::Live(p) => Some(p.clone()),
            _ => None,
        }
    }

    /// 让驱动接入 `id`，不先核对身份标记：看驱动自己核对了没有。测试命令用。
    pub fn claim_unchecked(&self, id: LocationId) -> Result<(), StorageError> {
        claim_on(&self.driver, &*self.process()?, id)
    }

    /// 强行结束驱动进程，像它自己崩溃了一样。测试命令用。
    pub fn crash(&self) {
        let p = match &self.state.lock().unwrap().phase {
            Phase::Live(p) => p.clone(),
            _ => return,
        };
        p.fail("测试里强行结束了它".into());
    }
}

/// 本机上交接文件出错：和存储位置无关。
fn local(e: &std::io::Error) -> StorageError {
    StorageError::Transient(format!("交接快照的临时文件：{e}"))
}

/// 用完就删的文件。
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 清掉系统意外退出时留下的交接文件：一天以前的，不会还有谁在用。
fn clean_handover(dir: &std::path::Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|d| d > Duration::from_secs(24 * 3600));
        if old && e.file_name().to_string_lossy().starts_with(SNAPSHOT_FILE) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn location(id: LocationId) -> Map<String, Value> {
    fields([("location", json!(id.to_string()))])
}

pub(super) fn object(id: ObjectId) -> Map<String, Value> {
    fields([("object", json!(id.to_string()))])
}

fn fields<const N: usize>(list: [(&str, Value); N]) -> Map<String, Value> {
    list.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn request(
    driver: &ExternalDriver,
    p: &Process,
    op: &str,
    fields: Map<String, Value>,
    body: Option<Vec<u8>>,
    max_body: u64,
) -> Result<Reply, StorageError> {
    let t = &driver.timing;
    let limits = match op {
        "open" => (t.open, t.open),
        "claim" => (t.silent, t.claim),
        _ => (t.silent, t.total),
    };
    request_within(driver, p, op, fields, (body, max_body), limits)
}

/// 同 [`request`]，时限由调用者给：（多久没有消息，总共多久）。
fn request_within(
    driver: &ExternalDriver,
    p: &Process,
    op: &str,
    fields: Map<String, Value>,
    (body, max_body): (Option<Vec<u8>>, u64),
    (silent, total): (Duration, Duration),
) -> Result<Reply, StorageError> {
    let wait = Wait {
        turn: None,
        silent,
        total,
    };
    p.call(op, fields, body, max_body, wait)
        .map_err(|e| match e {
            CallError::Refused { class, message } => refused(op, &class, message),
            CallError::Gone(why) => {
                let why = p.why().unwrap_or(why);
                driver.note(&why);
                StorageError::Transient(format!("驱动没有做完：{why}"))
            }
        })
}

/// 驱动回答的错误归到哪一类；对这个操作说不通的、不认识的，当作临时错误。
fn refused(op: &str, class: &str, message: String) -> StorageError {
    let reason = |otherwise: &str| {
        if message.is_empty() {
            otherwise.to_string()
        } else {
            message.clone()
        }
    };
    match class {
        "not-found" if matches!(op, "get" | "delete" | "snapshot-get" | "snapshot-delete") => {
            StorageError::NotFound
        }
        "already-exists" if matches!(op, "put" | "init" | "snapshot-put") => {
            StorageError::AlreadyExists
        }
        "unavailable" if message.is_empty() => StorageError::Unavailable,
        // 上层对“不可用”和“临时错误”一样对待；这样能把驱动说的原因带给用户。
        "unavailable" => StorageError::Transient(format!("访问不到：{message}")),
        "transient" => StorageError::Transient(reason("驱动没有说原因")),
        "no-space" => StorageError::NoSpace,
        "read-only" => StorageError::ReadOnly,
        "busy" if message.is_empty() => StorageError::NeedsAttention(crate::storage::BUSY.into()),
        "busy" => StorageError::NeedsAttention(format!("{}：{message}", crate::storage::BUSY)),
        "needs-attention" => StorageError::NeedsAttention(reason("驱动没有说原因")),
        "identity-mismatch" => StorageError::IdentityMismatch,
        "unsupported" => StorageError::Unsupported,
        _ => StorageError::Transient(format!("驱动对 {op} 回答了说不通的错误 {class}：{message}")),
    }
}

/// 启动一个进程并打开配置里的存储位置。只拿到句柄，不接入。
fn start(driver: &Arc<ExternalDriver>, config: &Config) -> Result<Opened, StorageError> {
    // 每次启动之前都核对：还启用着，程序也还是启用时的那个。
    driver.cleared().map_err(StorageError::NeedsAttention)?;
    driver
        .manifest
        .check(config)
        .map_err(StorageError::NeedsAttention)?;
    let state_dir = driver.state_dir().map_err(StorageError::NeedsAttention)?;
    let (program, args) = driver
        .manifest
        .program(&driver.dir)
        .map_err(StorageError::NeedsAttention)?;
    let process = Process::spawn(
        &driver.manifest.id,
        &program,
        &args,
        &state_dir,
        driver.manifest.secrets(config),
        driver.manifest.concurrency,
    )
    .map_err(StorageError::NeedsAttention)?;
    let settings: Map<String, Value> = config
        .0
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    let opened = request(
        driver,
        &process,
        "open",
        fields([
            ("protocol", json!(PROTOCOL)),
            ("settings", Value::Object(settings)),
            ("state_dir", json!(state_dir.to_string_lossy())),
        ]),
        None,
        0,
    )
    .and_then(|r| {
        let version = r.fields.get("protocol").and_then(Value::as_u64);
        if version != Some(PROTOCOL) {
            return Err(StorageError::NeedsAttention(format!(
                "驱动说的协议版本是 {}，应当是 {PROTOCOL}",
                version.map_or("（没有说）".into(), |v| v.to_string())
            )));
        }
        let max = r
            .fields
            .get("max_object_size")
            .map_or(Some(DEFAULT_MAX), Value::as_u64)
            .map(|m| m.min(HARD_MAX));
        let needed = crate::data::Options::default().max_object_size;
        let Some(max) = max.filter(|m| *m >= needed) else {
            return Err(StorageError::NeedsAttention(format!(
                "驱动能放的 object 太小，至少要能放 {needed} 字节的"
            )));
        };
        Ok(Opened {
            process: process.clone(),
            limits: Limits {
                min: 0,
                max,
                preferred: (8 * MIB).min(max),
            },
            snapshots: r.fields.get("snapshots") == Some(&Value::Bool(true)),
        })
    });
    if opened.is_err() {
        process.stop(driver.timing.stop);
    }
    opened
}

/// 读身份标记。`probing`：还没有接入，等得短一些。
fn identity_of(
    driver: &ExternalDriver,
    p: &Process,
    probing: bool,
) -> Result<Option<LocationId>, StorageError> {
    let t = &driver.timing;
    let total = if probing { t.probe } else { t.total };
    let limits = (t.silent.min(total), total);
    let r = request_within(driver, p, "identity", Map::new(), (None, 0), limits)?;
    match r.fields.get("location") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => LocationId::parse(s).map(Some).ok_or_else(|| {
            StorageError::Transient("驱动读出的身份标记不对，不是 32 个十六进制字符".into())
        }),
        _ => Err(StorageError::Transient(
            "驱动的回答里没有身份标记（location）".into(),
        )),
    }
}

fn claim_on(driver: &ExternalDriver, p: &Process, id: LocationId) -> Result<(), StorageError> {
    request(driver, p, "claim", location(id), None, 0).map(drop)
}

impl ObjectStore for ExternalStore {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        let max = self.limits().max;
        if data.len() as u64 > max {
            return Err(StorageError::Transient(format!(
                "object 有 {} 字节，驱动最多能放 {max}",
                data.len()
            )));
        }
        self.call("put", object(id), Some(data.to_vec()), 0)
            .map(drop)
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        let r = self
            .call("get", object(id), None, self.limits().max)
            .map_err(|e| self.really(e))?;
        // 没有写 body 的“成功”不能当成一个空的 object。
        r.body
            .ok_or_else(|| StorageError::Transient("驱动说读到了，却没有给内容（body）".into()))
    }

    fn over_network(&self) -> bool {
        self.driver.manifest.network
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.call("delete", object(id), None, 0)
            .map(drop)
            .map_err(|e| self.really(e))
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        let m = &self.driver.manifest;
        if m.unknown_space {
            return Ok(Stat::default());
        }
        if m.network
            && self.running()
            && let Some((at, s)) = self.recent.lock().unwrap().stat
            && at.elapsed() < REUSE
        {
            return Ok(s);
        }
        let r = self.call("stat", Map::new(), None, 0)?;
        let n = |k: &str| r.fields.get(k).and_then(Value::as_u64);
        let s = Stat {
            total: n("total"),
            free: n("free"),
            filesystem: None,
        };
        self.recent.lock().unwrap().stat = Some((Instant::now(), s));
        Ok(s)
    }

    fn limits(&self) -> Limits {
        self.state.lock().unwrap().limits
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        if self.driver.manifest.network
            && self.running()
            && let Some((at, id)) = self.recent.lock().unwrap().identity
            && at.elapsed() < REUSE
        {
            return Ok(Some(id));
        }
        self.identity_from_device()
    }

    fn identity_from_device(&self) -> Result<Option<LocationId>, StorageError> {
        let probing = self.state.lock().unwrap().claimed.is_none();
        let r = self
            .process()
            .and_then(|p| identity_of(&self.driver, &p, probing));
        let mut recent = self.recent.lock().unwrap();
        match &r {
            Ok(Some(id)) => recent.identity = Some((Instant::now(), *id)),
            _ => *recent = Recent::default(),
        }
        r
    }

    fn marker_queued(&self) -> bool {
        matches!(&self.state.lock().unwrap().phase, Phase::Live(p) if p.marker_queued())
    }

    fn claim(&self, expected: LocationId) -> Result<(), StorageError> {
        // 不靠驱动自己核对：先读出来看。
        if self.identity_from_device()? != Some(expected) {
            return Err(StorageError::IdentityMismatch);
        }
        let p = self.process()?;
        claim_on(&self.driver, &p, expected)?;
        self.state.lock().unwrap().claimed = Some(expected);
        Ok(())
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.call("init", location(id), None, 0)?;
        self.state.lock().unwrap().claimed = Some(id);
        // 说写好了，读回来看是不是。
        match self.identity_from_device()? {
            Some(found) if found == id => Ok(()),
            _ => Err(StorageError::Transient(
                "驱动说写好了身份标记，读回来却不是".into(),
            )),
        }
    }

    fn uninit(&self, id: LocationId) -> Result<(), StorageError> {
        self.call("uninit", location(id), None, 0)?;
        self.state.lock().unwrap().claimed = None;
        Ok(())
    }

    fn close(&self) -> Result<(), StorageError> {
        if let Some(p) = self.shut() {
            p.stop(self.driver.timing.stop);
        }
        Ok(())
    }

    fn put_snapshot(
        &self,
        name: &str,
        src: &mut dyn std::io::Read,
        _len: u64,
    ) -> Result<(), StorageError> {
        let (tmp, mut f) = self.handover()?;
        std::io::copy(src, &mut f)
            .and_then(|_| f.flush())
            .map_err(|e| local(&e))?;
        drop(f);
        self.snapshot_call("snapshot-put", handed(name, &tmp))
            .map(drop)
    }

    fn get_snapshot(&self, name: &str, dst: &mut dyn Write) -> Result<u64, StorageError> {
        let (tmp, f) = self.handover()?;
        drop(f);
        self.snapshot_call("snapshot-get", handed(name, &tmp))?;
        std::fs::File::open(&tmp.0)
            .and_then(|mut f| std::io::copy(&mut f, dst))
            .map_err(|e| local(&e))
    }

    fn list_snapshots(&self) -> Result<Vec<String>, StorageError> {
        let r = self.snapshot_call("snapshot-list", Map::new())?;
        let names = r.fields.get("names").and_then(Value::as_array);
        let names = names
            .ok_or_else(|| StorageError::Transient("驱动的回答里没有快照的名字（names）".into()))?;
        // 别处放进去的、名字不合规矩的不给上层。
        Ok(names
            .iter()
            .filter_map(Value::as_str)
            .filter(|n| crate::storage::snapshot_name_ok(n))
            .map(str::to_string)
            .collect())
    }

    fn delete_snapshot(&self, name: &str) -> Result<(), StorageError> {
        self.snapshot_call("snapshot-delete", fields([("name", json!(name))]))
            .map(drop)
    }
}

fn handed(name: &str, tmp: &TempFile) -> Map<String, Value> {
    fields([
        ("name", json!(name)),
        ("file", json!(tmp.0.to_string_lossy())),
    ])
}

impl ExternalStore {
    /// 从此不再启动它；还在运行的进程交给调用者停掉。
    fn shut(&self) -> Option<Arc<Process>> {
        let mut s = self.state.lock().unwrap();
        let old = std::mem::replace(&mut s.phase, Phase::Closed);
        self.changed.notify_all();
        match old {
            Phase::Live(p) => Some(p),
            _ => None,
        }
    }
}

impl Drop for ExternalStore {
    fn drop(&mut self) {
        // 停它要等一会儿，放开句柄的人不等；程序退出之前 [`super::stop_all`] 会等它。
        if let Some(p) = self.shut() {
            let limit = self.driver.timing.stop;
            let q = p.clone();
            let started = std::thread::Builder::new().spawn(move || q.stop(limit));
            if started.is_err() {
                p.fail("开不了线程".into());
            }
        }
    }
}
