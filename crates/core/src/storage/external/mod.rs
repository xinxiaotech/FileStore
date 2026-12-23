//! 外部驱动：用户自己装的驱动，一个程序加一份说明文件。
//!
//! 放在本机配置目录的 `drivers/<id>/` 里，用户在这台机器上启用之后才运行；启用记在本机配置目录的
//! [`ENABLED_FILE`] 里，连同驱动目录的指纹。协议、说明文件和各处的理由见外部驱动设计。

mod fingerprint;
mod manifest;
mod process;
mod store;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use manifest::{FILE as MANIFEST_FILE, Kind, Manifest, PROTOCOL, Setting, id_ok};
pub use process::{Timing, kill_all, stop_all};
pub use store::ExternalStore;

use super::{
    Capabilities, Config, Driver, DriverInfo, DriverSource, Limits, ObjectStore, StorageError,
    builtin_drivers,
};

const ENABLED_FILE: &str = "enabled-drivers.txt";
const HEADER: &str = "filestore-drivers 1";
/// 启用时每个文件的指纹，一个驱动一个文件；只用来说明后来变的是哪个。
const FILES_DIR: &str = "enabled-driver-files";

/// 驱动最近一次出错：说明和时间（自 UNIX 纪元起的毫秒数）。按驱动目录记在内存里。
static LAST_ERROR: Mutex<BTreeMap<PathBuf, (String, u64)>> = Mutex::new(BTreeMap::new());

/// 一个启用了的外部驱动。
pub struct ExternalDriver {
    pub manifest: Manifest,
    pub dir: PathBuf,
    base: PathBuf,
    /// 启用时的指纹。
    fingerprint: String,
    timing: Timing,
    me: std::sync::Weak<Self>,
}

impl ExternalDriver {
    /// 现在能不能启动：还启用着，程序也还是启用时的那个。
    fn cleared(&self) -> Result<(), String> {
        let id = &self.manifest.id;
        if enabled(&self.base)?.get(id) != Some(&self.fingerprint) {
            return Err(not_enabled(id));
        }
        let now = fingerprint::of(&self.dir)?;
        if now.hash != self.fingerprint {
            return Err(changed(id, &what_changed(&self.base, id, &now)));
        }
        Ok(())
    }

    /// 给驱动放临时文件和小的状态的目录，也是它的当前目录。
    fn state_dir(&self) -> Result<PathBuf, String> {
        let dir = self.base.join("driver-state").join(&self.manifest.id);
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&dir)
            .map_err(|e| format!("建不了驱动的工作目录 {}：{e}", dir.display()))?;
        Ok(dir)
    }

    fn note(&self, error: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        LAST_ERROR
            .lock()
            .unwrap()
            .insert(self.dir.clone(), (error.to_string(), now));
    }

    /// 打开实例，给出具体的类型（测试命令要用协议里只供测试的部分）。
    pub fn open_store(&self, config: &Config) -> Result<ExternalStore, StorageError> {
        let me = self.me.upgrade().ok_or(StorageError::Unavailable)?;
        ExternalStore::open(me, config.clone())
    }
}

fn not_enabled(id: &str) -> String {
    format!(
        "驱动 {id} 在这台机器上没有启用；确认信得过它之后，用 filestore driver enable {id} 启用"
    )
}

fn changed(id: &str, what: &str) -> String {
    format!(
        "驱动 {id} 的程序和启用时不一样了{what}，没有运行它；是你更新的就用 filestore driver enable {id} 重新启用"
    )
}

/// 启用之后变了什么，写在括号里；启用时没有记下的说不出来，是空的。
fn what_changed(base: &Path, id: &str, now: &fingerprint::Print) -> String {
    let text = std::fs::read_to_string(base.join(FILES_DIR).join(id)).unwrap_or_default();
    let then: BTreeMap<String, String> = text
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(print, path)| (path.to_string(), print.to_string()))
        .collect();
    if then.is_empty() {
        return String::new();
    }
    match fingerprint::difference(&then, &now.files) {
        d if d.is_empty() => d,
        d => format!("（{d}）"),
    }
}

impl Driver for ExternalDriver {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: self.manifest.id.clone(),
            description: self.manifest.description.clone(),
            default_limits: Limits {
                min: 0,
                max: 64 << 20,
                preferred: 8 << 20,
            },
            capabilities: Capabilities::default(),
        }
    }

    fn check(&self, config: &Config) -> Result<(), String> {
        self.manifest.check(config)
    }

    fn complete(&self, config: Config) -> Config {
        self.manifest.complete(&config)
    }

    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError> {
        Ok(Box::new(self.open_store(config)?))
    }

    fn keep_open(&self) -> bool {
        true
    }

    fn network(&self) -> bool {
        self.manifest.network
    }
}

/// 一个装着的外部驱动现在怎样。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverState {
    /// 启用着，程序也没有变。
    Enabled,
    /// 没有启用过，或者停用了。
    Disabled,
    /// 启用之后程序变了，要重新启用；带着变的是哪些文件，说不出来时是空的。
    Changed(String),
    /// 用不了：说明文件不对、不支持这个平台、目录里有不能有的东西。
    Broken(String),
}

impl DriverState {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Changed(_) => "changed",
            Self::Broken(_) => "broken",
        }
    }
}

/// 驱动目录里的一个驱动。
#[derive(Clone, Debug)]
pub struct Installed {
    pub id: String,
    pub dir: PathBuf,
    /// 说明文件读不懂时是 `None`。
    pub manifest: Option<Manifest>,
    pub state: DriverState,
    /// 现在的指纹；算不出时是 `None`。
    pub fingerprint: Option<String>,
    /// 这个进程里最近一次出错和时间（毫秒）。
    pub last_error: Option<(String, u64)>,
}

type Scanned = (Vec<fingerprint::Entry>, fingerprint::Print);

/// 驱动管理：内置的和这台机器上装着的驱动。
pub struct Registry {
    /// 本机配置目录；找不到时是原因，这时只有内置的驱动。
    base: Result<PathBuf, String>,
    pub timing: Timing,
    /// 算过的指纹：列出驱动时文件看上去没有变就不再读一遍。启动之前总是重新算。
    known: Mutex<BTreeMap<String, Scanned>>,
    /// 给出去的驱动：没有变时每次给同一个。
    given: Mutex<BTreeMap<String, Arc<ExternalDriver>>>,
}

impl Registry {
    /// `base` 是本机配置目录，可以还不存在。
    pub fn new(base: Result<PathBuf, String>) -> Self {
        Self {
            base,
            timing: Timing::default(),
            known: Mutex::default(),
            given: Mutex::default(),
        }
    }

    /// 放驱动的目录。
    pub fn dir(&self) -> Result<PathBuf, String> {
        Ok(self.base.clone()?.join("drivers"))
    }

    /// 装着的外部驱动，按 id 排。只读说明文件和文件内容，不运行任何东西。
    pub fn list(&self) -> Result<Vec<Installed>, String> {
        let dir = self.dir()?;
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("读不了驱动目录 {}：{e}", dir.display())),
        };
        let enabled = enabled(self.base.as_deref().map_err(Clone::clone)?)?;
        let mut out: Vec<Installed> = rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .map(|id| self.look(&dir, id, &enabled))
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    pub fn get(&self, id: &str) -> Result<Installed, String> {
        self.list()?
            .into_iter()
            .find(|d| d.id == id)
            .ok_or_else(|| missing(id, self.dir()))
    }

    fn look(&self, dir: &Path, id: String, enabled: &BTreeMap<String, String>) -> Installed {
        let dir = dir.join(&id);
        let manifest = Manifest::load(&dir, &id).and_then(|m| {
            if builtin_drivers().iter().any(|d| d.info().name == id) {
                return Err(format!("{id} 是内置驱动的名字，换一个"));
            }
            Ok(m)
        });
        let print = self.fingerprint(&dir, &id);
        let state = match (&manifest, &print) {
            (Err(e), _) | (_, Err(e)) => DriverState::Broken(e.clone()),
            (Ok(m), Ok(now)) => match m.program(&dir) {
                Err(e) => DriverState::Broken(e),
                Ok(_) => match enabled.get(&id) {
                    Some(then) if *then == now.hash => DriverState::Enabled,
                    Some(_) => {
                        let base = self.base.as_deref().unwrap_or(Path::new(""));
                        DriverState::Changed(what_changed(base, &id, now))
                    }
                    None => DriverState::Disabled,
                },
            },
        };
        Installed {
            last_error: LAST_ERROR.lock().unwrap().get(&dir).cloned(),
            manifest: manifest.ok(),
            fingerprint: print.ok().map(|p| p.hash),
            state,
            id,
            dir,
        }
    }

    fn fingerprint(&self, dir: &Path, id: &str) -> Result<fingerprint::Print, String> {
        let now = fingerprint::scan(dir)?;
        if let Some((then, print)) = self.known.lock().unwrap().get(id)
            && *then == now
        {
            return Ok(print.clone());
        }
        let print = fingerprint::compute(dir, &now)?;
        self.known
            .lock()
            .unwrap()
            .insert(id.to_string(), (now, print.clone()));
        Ok(print)
    }

    /// 启用。`seen` 是给用户看的那份的指纹：看过之后程序又变了就拒绝，请用户重新看。
    pub fn enable(&self, id: &str, seen: &str) -> Result<(), String> {
        let d = self.get(id)?;
        if let DriverState::Broken(why) = d.state {
            return Err(format!("驱动 {id} 用不了：{why}"));
        }
        // 重新读一遍内容，不用记着的。
        let now = fingerprint::of(&d.dir)?;
        if now.hash != seen {
            return Err(format!("驱动 {id} 的程序刚刚又变了，没有启用；请重新查看"));
        }
        // 只用来以后说明变了什么：写不下来不妨碍启用。
        let list = self.base.as_deref().map_err(Clone::clone)?.join(FILES_DIR);
        let lines = (now.files.iter()).map(|(path, print)| format!("{print} {path}\n"));
        let _ = std::fs::create_dir_all(&list)
            .and_then(|()| std::fs::write(list.join(id), lines.collect::<String>()));
        self.update(|e| {
            e.insert(id.to_string(), seen.to_string());
        })
    }

    /// 停用：不再启动它。目录已经删掉的也能停用。调用者先确认没有存储位置在用。
    pub fn disable(&self, id: &str) -> Result<(), String> {
        let base = self.base.as_deref().map_err(Clone::clone)?;
        if !enabled(base)?.contains_key(id) {
            return Err(format!("驱动 {id} 没有启用"));
        }
        self.update(|e| {
            e.remove(id);
        })
    }

    fn update(&self, change: impl FnOnce(&mut BTreeMap<String, String>)) -> Result<(), String> {
        let base = self.base.as_deref().map_err(Clone::clone)?;
        let path = base.join(ENABLED_FILE);
        let fail = |e: std::io::Error| format!("写本机配置 {} 失败：{e}", path.display());
        std::fs::create_dir_all(base).map_err(fail)?;
        // 命令行和常驻进程可能同时改：排队，免得丢掉一边的。
        let lock = std::fs::File::create(base.join("enabled-drivers.lock")).map_err(fail)?;
        lock.lock().map_err(fail)?;
        let mut list = enabled(base)?;
        change(&mut list);
        let mut text = format!(
            "# FileStore 的本机配置：在这台机器上启用了的外部驱动，和启用时的指纹。由 filestore 写入，不要手工修改。\n{HEADER}\n"
        );
        for (id, print) in &list {
            text.push_str(&format!("{id} {print}\n"));
        }
        // 先写临时文件，落盘之后再改名：中途出错时原来的不受影响。
        let tmp = base.join(format!("{ENABLED_FILE}.tmp{}", std::process::id()));
        let written = (|| {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written.map_err(fail)
    }

    /// 一个启用了的外部驱动；用不了的说明原因和怎么解决。
    pub fn external(&self, id: &str) -> Result<Arc<ExternalDriver>, String> {
        let base = self.base.clone()?;
        let d = self.get(id)?;
        let (Some(manifest), Some(print)) = (d.manifest, d.fingerprint) else {
            return Err(match d.state {
                DriverState::Broken(why) => format!("驱动 {id} 用不了：{why}"),
                _ => not_enabled(id),
            });
        };
        match d.state {
            DriverState::Enabled => {}
            DriverState::Disabled => return Err(not_enabled(id)),
            DriverState::Changed(what) => return Err(changed(id, &what)),
            DriverState::Broken(why) => return Err(format!("驱动 {id} 用不了：{why}")),
        }
        let mut given = self.given.lock().unwrap();
        if let Some(g) = given.get(id).filter(|g| g.fingerprint == print) {
            return Ok(g.clone());
        }
        let new = Arc::new_cyclic(|me| ExternalDriver {
            manifest,
            dir: d.dir,
            base,
            fingerprint: print,
            timing: self.timing,
            me: me.clone(),
        });
        given.insert(id.to_string(), new.clone());
        Ok(new)
    }

    /// 把配置里这台机器上的路径换成绝对的：之后接入它的常驻进程，当前目录和写下它的地方不一样。
    /// 网盘里的目录之类的不动。
    pub fn absolute(&self, driver: &str, config: Config) -> Result<Config, String> {
        let manifest = self.get(driver).ok().and_then(|d| d.manifest);
        let is_path = |k: &str| match &manifest {
            Some(m) => (m.settings.iter()).any(|s| s.key == k && s.kind == Kind::Path),
            None => k == "path",
        };
        let mut out = Config::new();
        for (k, v) in &config.0 {
            if is_path(k) && !v.is_empty() {
                let full = std::path::absolute(v).map_err(|e| format!("{v}：{e}"))?;
                out = out.with(k, &full.display().to_string());
            } else {
                out = out.with(k, v);
            }
        }
        Ok(out)
    }

    /// 一个存储位置的配置，给人看的：密钥的值不给出；不认识的驱动，说不准哪些是密钥，都不给出。
    pub fn shown_config(&self, driver: &str, config: &Config) -> Vec<(String, Option<String>)> {
        let builtin = builtin_drivers().iter().any(|d| d.info().name == driver);
        let manifest = self.get(driver).ok().and_then(|d| d.manifest);
        config
            .0
            .iter()
            .map(|(k, v)| {
                let shown = builtin
                    || manifest
                        .as_ref()
                        .and_then(|m| m.settings.iter().find(|s| s.key == *k))
                        .is_some_and(|s| s.kind != Kind::Secret);
                (k.clone(), shown.then(|| v.clone()))
            })
            .collect()
    }
}

impl DriverSource for Registry {
    fn find(&self, name: &str) -> Result<Arc<dyn Driver>, String> {
        if let Ok(d) = builtin_drivers().find(name) {
            return Ok(d);
        }
        Ok(self.external(name)?)
    }
}

fn missing(id: &str, dir: Result<PathBuf, String>) -> String {
    match dir {
        Ok(d) => format!(
            "这台机器上没有名为 {id} 的驱动（外部驱动放在 {}）",
            d.join(id).display()
        ),
        Err(e) => format!("没有名为 {id} 的内置驱动；{e}"),
    }
}

/// 启用了的驱动和启用时的指纹。读不懂时谁也不算启用，说明原因。
fn enabled(base: &Path) -> Result<BTreeMap<String, String>, String> {
    let path = base.join(ENABLED_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("读不了本机配置 {}：{e}", path.display())),
    };
    let bad = |n: usize| {
        format!(
            "本机配置 {} 的第 {n} 行看不懂；没有改动它。删掉它之后重新启用各个驱动",
            path.display()
        )
    };
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l.trim_end_matches('\r')))
        .filter(|(_, l)| !l.is_empty() && !l.starts_with('#'));
    match lines.next() {
        Some((_, HEADER)) => {}
        other => return Err(bad(other.map_or(1, |(n, _)| n))),
    }
    lines
        .map(|(n, l)| match l.split_once(' ') {
            Some((id, print))
                if id_ok(id)
                    && print.len() == 64
                    && print.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                Ok((id.to_string(), print.to_string()))
            }
            _ => Err(bad(n)),
        })
        .collect()
}

#[cfg(test)]
mod tests;
