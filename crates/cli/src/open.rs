//! 打开元数据库和存储位置：命令按需要接入，以及默认的元数据库位置。

use std::path::PathBuf;
use std::sync::Arc;

use crate::cli::Failure;

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::data::{DataLayer, Options};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::naming::TagPolicy;
use filestore_core::policy_store::StoredFallback;
use filestore_core::storage::DriverSource;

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
    if crate::daemon::held(db) {
        return Err(crate::daemon::still_held(db));
    }
    // 旁边留着 WAL：这里原来有一个元数据库，新建的会把它冲掉。
    filestore_core::recovery::refuse_leftovers(db)?;
    if let Some(parent) = db.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}：{e}", parent.display()))?;
    }
    let meta = Meta::open(db).map_err(|e| e.to_string())?;
    meta.init_tile_size(tile_size).map_err(|e| e.to_string())?;
    meta.init_created_at(SystemClock.now().0)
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
        if crate::daemon::held(path) {
            return Err(crate::daemon::still_held(path));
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
        if let Some((name, _)) = attached
            .problems
            .iter()
            .find(|(_, r)| r.contains(filestore_core::storage::BUSY))
        {
            return Err(format!(
                "存储位置 {name} 正被另一个 filestore 实例使用（可能是运行中的 serve 或 mount）。\n\
                 请通过它的网页界面或 WebDAV 操作，或先停止它；只查看目录和属性的命令不受影响。"
            ));
        }
        for (name, reason) in attached.problems.iter().filter(|_| need == Need::Data) {
            eprintln!("警告：存储位置 {name} 没有接入：{reason}");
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
    live: &locations::LiveLocations,
    daemon: bool,
) -> Result<(), Failure> {
    use filestore_core::placement::{Locations, ObservedState};
    use filestore_core::reserve::{resolve, size_text};
    use filestore_core::storage::BUSY;
    let w = |out: &mut dyn std::io::Write, line: String| {
        writeln!(out, "{line}").map_err(|e| e.to_string())
    };
    let waiting = live.waiting();
    let records = locations::list(meta).unwrap_or_default();
    let global = filestore_core::reserve::global(meta).ok().flatten();
    let check_global = filestore_core::periodic::global(meta).ok().flatten();
    for note in filestore_core::reserve::unreadable(meta).unwrap_or_default() {
        w(out, format!("注意：{note}"))?;
    }
    for l in live.locations() {
        let own = records
            .iter()
            .find(|r| r.id == l.id)
            .and_then(|r| r.reserve);
        let (setting, layer) = resolve(own, global);
        let h = live.health_of(l.id);
        let space = h.as_ref().map(|h| h.space()).unwrap_or((None, None));
        // 设置里有比例而总空间不知道：比例这部分暂按 0 算，要说出来，不能写成“不保留”。
        let share_unknown = setting.percent.is_some_and(|p| p > 0.0) && space.0.is_none();
        let reserve = format!(
            "  保留 {}（{}{}）{}",
            match (l.reserve, share_unknown) {
                (0, true) => "总空间不知道，暂按 0 算".to_string(),
                (0, false) => "不保留".to_string(),
                (b, true) => format!("{}，总空间不知道，比例暂不算", size_text(b)),
                (b, false) => size_text(b),
            },
            layer.label(),
            if setting.percent.is_some() {
                format!("：{}", setting.describe())
            } else {
                String::new()
            },
            if l.reserve_hit() {
                "，触到保留空间：暂不接收新数据；有可淘汰的缓存副本时会淘汰它们，没有的话要腾出空间，或者用 location set 名字 --reserve 调低保留空间"
            } else {
                ""
            }
        );
        let record = records.iter().find(|r| r.id == l.id);
        let own_check = record.and_then(|r| r.check_every);
        let auto_online = record.is_none_or(|r| r.auto_online);
        let (every, every_layer) = filestore_core::periodic::resolve(own_check, check_global);
        let reserve = format!(
            "{reserve}  定期检查 {}（{}）  意外离线后自动恢复 {}",
            every.describe(),
            every_layer.label(),
            if auto_online { "开" } else { "关" }
        );
        let waiting = waiting.iter().find(|w| w.id == l.id);
        let state = if h.as_ref().is_some_and(|h| h.confirming()) {
            "正在确认是不是离线了"
        } else if l.observed == ObservedState::Online {
            "在线"
        } else if !daemon && live.problem_of(l.id).is_some_and(|p| p.contains(BUSY)) {
            "正被另一个实例使用，这里看不到它的状态"
        } else if waiting.is_some_and(|w| !w.attached) {
            "离线（没有接入）"
        } else {
            "离线"
        };
        let error = h
            .and_then(|h| h.last_error())
            .map(|e| e.message)
            .or_else(|| live.problem_of(l.id))
            .map(|e| format!("  最近错误：{e}"))
            .unwrap_or_default();
        w(
            out,
            format!(
                "{}  {state}  {}  总 {}  可用 {}{reserve}{error}",
                l.name,
                locations::desired_name(l.desired),
                space.0.map_or("未知".into(), |v| v.to_string()),
                space.1.map_or("未知".into(), |v| v.to_string()),
            ),
        )?;
        if let Some(d) = waiting.filter(|_| daemon) {
            w(out, format!("  {}", d.describe()))?;
        }
    }
    Ok(())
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
