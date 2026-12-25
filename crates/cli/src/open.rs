//! 打开元数据库和存储位置：命令按需要接入，以及默认的元数据库位置。

use std::path::PathBuf;
use std::sync::Arc;

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::data::{DataLayer, Options};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::naming::TagPolicy;
use filestore_core::placement::Locations as _;
use filestore_core::policy_store::StoredFallback;
use filestore_core::storage::DriverSource;

use crate::cli::Failure;

/// 新建元数据库并定下 tile 大小。根目录属于 `owner`；不指定时是当前用户（刚建出的元数据库文件的属主）。
/// `name` 是文件系统名称，只用来显示，可以不起。
pub(crate) fn create_fs(
    db: &std::path::Path,
    tile_size: u64,
    owner: Option<(u32, u32)>,
    name: Option<&str>,
) -> Result<(), Failure> {
    if db.exists() {
        return Err(format!("{} 已经存在", db.display()));
    }
    if crate::daemon_lock::held(db) {
        return Err(crate::daemon_lock::still_held(db));
    }
    // 旁边留着 WAL：这里原来有一个元数据库，新建的会把它冲掉。
    filestore_core::recovery::refuse_leftovers(db)?;
    if let Some(parent) = db.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}：{e}", parent.display()))?;
    }
    let meta = Meta::open(db).map_err(|e| e.to_string())?;
    meta.init(tile_size, SystemClock.now().0)
        .map_err(|e| e.to_string())?;
    if let Some(name) = name {
        meta.set_fs_name(name).map_err(|e| e.to_string())?;
    }
    let file = std::fs::metadata(db).map_err(|e| e.to_string())?;
    let owner_override = owner;
    #[cfg(unix)]
    let (uid, gid) = owner_override.unwrap_or_else(|| {
        use std::os::unix::fs::MetadataExt;
        (file.uid(), file.gid())
    });
    #[cfg(not(unix))]
    let (uid, gid) = {
        let _ = &file;
        owner_override.unwrap_or((0, 0))
    };
    filestore_core::naming::init_root(&meta, uid, gid, SystemClock.now()).map_err(|e| e.to_string())
}

pub(crate) fn open_meta(db: &Option<PathBuf>, must_exist: bool) -> Result<Arc<Meta>, Failure> {
    let path = db
        .as_ref()
        .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?;
    if must_exist && !path.exists() {
        if crate::daemon_lock::held(path) {
            return Err(crate::daemon_lock::still_held(path));
        }
        return Err(format!("{} 不存在，先用 fs create 创建", path.display()));
    }
    let meta = Meta::open(path).map_err(|e| e.to_string())?;
    // 找不到本机配置目录时照样能用，只是用不了加密。
    if let Ok(dir) = crate::key_cmd::dir() {
        meta.keep_master_keys_in(dir);
    }
    Ok(Arc::new(meta))
}

pub(crate) struct Opened {
    /// 元数据库文件的路径。
    pub(crate) db_path: PathBuf,
    pub(crate) meta: Arc<Meta>,
    pub(crate) layer: Arc<DataLayer>,
    pub(crate) live: Arc<locations::LiveLocations>,
    pub(crate) drivers: Arc<dyn DriverSource>,
}

/// 一个命令对存储位置的需求。存储位置同一时刻只能被一个实例（运行中的 serve 或 mount，
/// 或一次命令）独占，所以只在需要时才去接入。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Need {
    /// 只读写元数据：不接入存储位置，和运行中的 serve、mount 互不影响。
    Nothing,
    /// 要读写文件内容：存储位置被别的实例占用时报错，不带着残缺的视图继续。
    Data,
    /// 只报告状态：被占用的存储位置如实显示，不算错误。
    Report,
    /// 常驻进程：和 `Data` 一样，没接入的由它自己说明（那时要上线才恢复）。
    Daemon,
}

pub(crate) fn open_layer(db: &Option<PathBuf>, need: Need) -> Result<DataLayer, Failure> {
    let o = open_all(db, need)?;
    drop(o.live);
    Arc::try_unwrap(o.layer).map_err(|_| "内部错误：数据层仍被引用".to_string())
}

pub(crate) fn open_all(db: &Option<PathBuf>, need: Need) -> Result<Opened, Failure> {
    open_with(db, need, crate::drivers_cmd::drivers())
}

/// 同 [`open_all`]，用给出的驱动（测试用内存里的存储位置）。
pub(crate) fn open_with(
    db: &Option<PathBuf>,
    need: Need,
    drivers: Arc<dyn DriverSource>,
) -> Result<Opened, Failure> {
    let meta = open_meta(db, true)?;
    let mut attached = if need == Need::Nothing {
        locations::Attached {
            stores: Vec::new(),
            managed: Vec::new(),
            problems: Vec::new(),
        }
    } else {
        locations::attach_all(&meta, drivers.as_ref()).map_err(|e| e.to_string())?
    };
    if matches!(need, Need::Data | Need::Daemon) {
        if let Some((name, _)) = attached.problems.iter().find(|(_, p)| p.busy) {
            return Err(format!(
                "存储位置 {name} 正被另一个 filestore 实例使用（可能是运行中的 serve 或 mount）。\n\
                 请通过它的网页界面或 WebDAV 操作，或先停止它；只查看目录和属性的命令不受影响。"
            ));
        }
        for (name, p) in attached.problems.iter().filter(|_| need == Need::Data) {
            eprintln!("警告：存储位置 {name} 没有接入：{}", p.text);
        }
    }
    let live = Arc::new(locations::LiveLocations::new(meta.clone(), &attached));
    // 数据层拿走存储位置，管理句柄在 `live` 里供状态和后台探测用。
    let stores = std::mem::take(&mut attached.stores);
    let layer = DataLayer::new(
        meta.clone(),
        stores,
        Arc::new(SystemClock),
        Options::default(),
    )
    .map_err(|e| e.to_string())?
    .with_policy(Arc::new(TagPolicy::new(meta.clone())))
    .with_fallback(Arc::new(StoredFallback(meta.clone())))
    .with_locations(live.clone());
    Ok(Opened {
        db_path: db.clone().unwrap_or_default(),
        meta,
        layer: Arc::new(layer),
        live,
        drivers,
    })
}

/// 各存储位置现在的状态，一个一行。`daemon`：在常驻进程里回答（离线的要上线才恢复）；
/// 假是一次性的命令（每条命令启动时各接入一次，接不上的说明原因）。
pub(crate) fn write_locations(
    out: &mut dyn std::io::Write,
    meta: &Meta,
    layer: &DataLayer,
    live: &locations::LiveLocations,
    daemon: bool,
) -> Result<(), Failure> {
    let w = |out: &mut dyn std::io::Write, line: String| {
        writeln!(out, "{line}").map_err(|e| e.to_string())
    };
    for note in filestore_core::reserve::unreadable(meta).unwrap_or_default() {
        w(out, format!("注意：{note}"))?;
    }
    let facts = Facts::read(meta, layer, live, daemon)?;
    for l in live.locations() {
        let f = facts.of(&l);
        w(
            out,
            format!(
                "{}  {}  {}  {}  {}  {}  {}{}",
                l.name,
                f.observed,
                f.desired,
                f.space,
                f.reserve,
                f.check_every,
                f.auto_online,
                f.error
                    .map_or(String::new(), |e| format!("  最近错误：{e}")),
            ),
        )?;
        for more in [f.merge, f.waiting].into_iter().flatten() {
            w(out, format!("  {more}"))?;
        }
    }
    Ok(())
}

/// 一个存储位置现在的状态和设置，一项一行；另外说出定期检查到期了多少。`daemon` 见 [`write_locations`]。
pub(crate) fn location_facts(
    meta: &Meta,
    layer: &DataLayer,
    live: &locations::LiveLocations,
    id: filestore_core::storage::LocationId,
    daemon: bool,
) -> Result<Vec<String>, Failure> {
    use filestore_core::periodic::{self, CheckEvery};
    let err = |e: filestore_core::data::DataError| e.to_string();
    let facts = Facts::read(meta, layer, live, daemon)?;
    let l = live.locations().into_iter().find(|l| l.id == id);
    let l = l.ok_or("它刚被移除了")?;
    let f = facts.of(&l);
    let record = facts.records.iter().find(|r| r.id == id);
    let (every, _) = periodic::resolve(record.and_then(|r| r.check_every), facts.check_global);
    let due = match every {
        CheckEvery::Off => "：长期不读的数据坏了不会被发现".to_string(),
        CheckEvery::Every(ms) => {
            let now = SystemClock.now().0;
            let (count, bytes, _) = periodic::due_at(meta, id, now, ms).map_err(err)?;
            format!(
                "，现在到期 {count} 份副本，要读 {}",
                filestore_core::reserve::size_text(bytes)
            )
        }
    };
    let encryption = if record.is_some_and(|r| r.encrypted()) {
        "加密：开"
    } else {
        "加密：关"
    };
    let mut out = vec![
        format!("期望状态：{}", f.desired),
        format!("观察状态：{}", f.observed),
    ];
    out.extend(f.error.map(|e| format!("最近错误：{e}")));
    out.extend(f.waiting);
    out.extend([format!("空间：{}", f.space), f.reserve]);
    out.extend(f.merge);
    out.extend([
        format!("{}{due}", f.check_every),
        f.auto_online,
        encryption.to_string(),
    ]);
    Ok(out)
}

/// 说明存储位置的状态要用的，读一次。
struct Facts<'a> {
    meta: &'a Meta,
    layer: &'a DataLayer,
    live: &'a locations::LiveLocations,
    daemon: bool,
    records: Vec<locations::LocationRecord>,
    waiting: Vec<locations::Waiting>,
    reserve_global: Option<filestore_core::reserve::Reserve>,
    check_global: Option<filestore_core::periodic::CheckEvery>,
}

/// 一个存储位置的状态和设置，每样写成一句。
struct LocationFacts {
    observed: &'static str,
    desired: &'static str,
    space: String,
    /// 删掉了、还占着的空间，和合并得怎样；没有时不说。
    merge: Option<String>,
    reserve: String,
    check_every: String,
    auto_online: String,
    error: Option<String>,
    /// 在常驻进程里：离线着的在等什么。
    waiting: Option<String>,
}

impl<'a> Facts<'a> {
    fn read(
        meta: &'a Meta,
        layer: &'a DataLayer,
        live: &'a locations::LiveLocations,
        daemon: bool,
    ) -> Result<Self, Failure> {
        Ok(Self {
            meta,
            layer,
            live,
            daemon,
            records: locations::list(meta).map_err(|e| e.to_string())?,
            waiting: live.waiting(),
            reserve_global: filestore_core::reserve::global(meta).ok().flatten(),
            check_global: filestore_core::periodic::global(meta).ok().flatten(),
        })
    }

    fn of(&self, l: &filestore_core::placement::LocationInfo) -> LocationFacts {
        use filestore_core::placement::ObservedState;
        use filestore_core::reserve::{ReserveLayer, resolve, size_text};
        let (live, daemon) = (self.live, self.daemon);
        let record = self.records.iter().find(|r| r.id == l.id);
        let (setting, layer) = resolve(record.and_then(|r| r.reserve), self.reserve_global);
        let h = live.health_of(l.id);
        let (total, free) = (h.as_ref().and_then(|h| h.stat().total), l.free);
        // 设置里有比例而总空间不知道：比例这部分暂按 0 算，要说出来，不能写成“不保留”。
        let share_unknown = setting.percent.is_some_and(|p| p > 0.0) && total.is_none();
        let reserve = format!(
            "保留空间：{}（{}{}）{}",
            match (l.reserve, share_unknown) {
                (0, true) => "总空间不知道，暂按 0 算".to_string(),
                (0, false) => "不保留".to_string(),
                (b, true) => format!("{}，总空间不知道，比例暂不算", size_text(b)),
                (b, false) => size_text(b),
            },
            if l.reserve > setting.effective(total) {
                ReserveLayer::Merge.label()
            } else {
                layer.label()
            },
            if setting.percent.is_some() {
                format!("：{}", setting.describe())
            } else {
                String::new()
            },
            if l.reserve_hit() {
                format!(
                    "，触到保留空间：暂不接收新数据；有可淘汰的缓存副本时会淘汰它们，没有的话要腾出空间，或者用 location set {} --reserve 调低保留空间",
                    l.name
                )
            } else {
                String::new()
            }
        );
        let (every, every_layer) = filestore_core::periodic::resolve(
            record.and_then(|r| r.check_every),
            self.check_global,
        );
        let waiting = self.waiting.iter().find(|w| w.id == l.id);
        let observed = if h.as_ref().is_some_and(|h| h.confirming()) {
            "正在确认是不是离线了"
        } else if l.observed == ObservedState::Online {
            "在线"
        } else if !daemon && live.problem_of(l.id).is_some_and(|p| p.busy) {
            "正被另一个实例使用，这里看不到它的状态"
        } else if waiting.is_some_and(|w| !w.attached) {
            "离线（没有接入）"
        } else {
            "离线"
        };
        let known = |v: Option<u64>| v.map_or("未知".to_string(), size_text);
        let desired = record.map(|r| locations::desired_text(self.meta, r));
        LocationFacts {
            observed,
            desired: desired.and_then(Result::ok).unwrap_or(l.desired.label()),
            space: format!("可用 {} / 总共 {}", known(free), known(total)),
            merge: self.merge(l),
            reserve,
            check_every: format!("定期检查：{}（{}）", every.describe(), every_layer.label()),
            auto_online: format!(
                "离线后自动上线：{}",
                if record.is_none_or(|r| r.auto_online) {
                    "开"
                } else {
                    "关"
                }
            ),
            error: h
                .and_then(|h| h.last_error())
                .map(|e| e.message)
                .or_else(|| live.problem_of(l.id).map(|p| p.text)),
            waiting: waiting.filter(|_| daemon).map(|w| w.describe()),
        }
    }

    /// 删掉了、还占着多少，什么时候腾出来，腾不出来的原因。
    fn merge(&self, l: &filestore_core::placement::LocationInfo) -> Option<String> {
        use filestore_core::reserve::size_text;
        let st = self.layer.merge_state(l.id)?;
        // 没有还占着的，也可能还要为旧内容完整地合并一遍。
        let held = st.text().map(|text| {
            let how = match st.by_hand() {
                true => format!("（maintain merge {}）", l.name),
                false => String::new(),
            };
            match l.reclaimable.filter(|h| *h > 0) {
                Some(h) => format!("删掉了、还占着：{}，{text}{how}", size_text(h)),
                None => format!("可能还有删掉了的旧内容：{text}{how}"),
            }
        });
        let kept = st.problem.map(|why| format!("有合并不了的：{why}"));
        // 上面那句说的就是一个坏了的，不重复。
        let health = self.live.health_of(l.id);
        let damaged = health.and_then(|h| h.stat().merge).map_or(0, |m| m.damaged);
        let damaged = (damaged > 0 && kept.is_none()).then(|| {
            format!("有 {damaged} 个段文件有读不出来、认不出来的地方：留着没有动，里面的 object 可能丢了这一份，用 check 检查")
        });
        let all: Vec<String> = held.into_iter().chain(kept).chain(damaged).collect();
        (!all.is_empty()).then(|| all.join("；"))
    }
}

/// 没有用 `--db` 或环境变量指定时的元数据库位置：各平台放应用数据的目录。
pub(crate) fn default_db_path() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    let dir = var("APPDATA").map(|d| d.join("FileStore"));
    #[cfg(target_os = "macos")]
    let dir = var("HOME").map(|h| h.join("Library/Application Support/FileStore"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let dir = var("XDG_DATA_HOME")
        .filter(|d| d.is_absolute())
        .or_else(|| var("HOME").map(|h| h.join(".local/share")))
        .map(|d| d.join("filestore"));
    dir.map(|d| d.join("fs.db"))
}
