//! 恢复：只用存储位置的实例和用户给的主密钥，不需要元数据库。

use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use rusqlite::OptionalExtension;

use crate::keys::store::{MasterStore, StoredMaster};
use crate::keys::stream::{Head, OpenError};
use crate::keys::{KeyId, LockedKey, Secret};
use crate::meta::Meta;
use crate::recovery::{self, TempFile};
use crate::snapshot::name::{Form, SnapshotName, format_time, readable_time};
use crate::snapshot::state::SEQ_KEY;
use crate::snapshot::{TAKEN_KEY, sum_file};
use crate::storage::{ObjectStore, StorageError};

/// 用户给出的一个存储位置：给人看的说法（本地目录就是路径）和打开的实例。
pub struct Source {
    pub label: String,
    pub store: Arc<dyn ObjectStore>,
}

/// 在给出的存储位置里找到的快照。
#[derive(Clone, Debug)]
pub struct Found {
    pub name: SnapshotName,
    /// 在哪些存储位置上（[`Source::label`]）。
    pub sources: Vec<String>,
}

/// 扫一遍给出的存储位置的快照区：按文件系统分组，各组新的在前。读不出的存储位置和原因另外列出。
#[allow(clippy::type_complexity)]
pub fn scan(
    sources: &[Source],
) -> (
    std::collections::BTreeMap<String, Vec<Found>>,
    Vec<(String, String)>,
) {
    let mut by_fs: std::collections::BTreeMap<String, Vec<Found>> = Default::default();
    let mut problems = Vec::new();
    for s in sources {
        let names = match s.store.list_snapshots() {
            Ok(n) => n,
            Err(StorageError::Unsupported) => {
                problems.push((s.label.clone(), "驱动没有快照区".into()));
                continue;
            }
            Err(e) => {
                problems.push((s.label.clone(), e.to_string()));
                continue;
            }
        };
        for n in names {
            let Some(parsed) = SnapshotName::parse(&n) else {
                continue;
            };
            let group = by_fs.entry(parsed.fs_id.clone()).or_default();
            match group.iter_mut().find(|f| f.name == parsed) {
                Some(f) => f.sources.push(s.label.clone()),
                None => group.push(Found {
                    name: parsed,
                    sources: vec![s.label.clone()],
                }),
            }
        }
    }
    for group in by_fs.values_mut() {
        group.sort_by_key(|a| std::cmp::Reverse(a.name.order()));
    }
    (by_fs, problems)
}

/// 恢复时打开加密的快照和备份用的主密钥。
#[derive(Default)]
pub struct Unlock {
    /// 这台机器上放主密钥的目录：里面有这个文件系统的就直接用；恢复成功时把用得上的存进去。
    pub dir: Option<std::path::PathBuf>,
    /// 用户给出的。
    pub given: Vec<Secret>,
}

/// 没有恢复成。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoverError {
    /// 它是加密的，要用这个编号的主密钥，手上没有。
    NeedsMaster(KeyId, String),
    Other(String),
}

impl std::fmt::Display for RecoverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecoverError::NeedsMaster(_, m) | RecoverError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl From<String> for RecoverError {
    fn from(m: String) -> Self {
        RecoverError::Other(m)
    }
}

impl From<RecoverError> for String {
    fn from(e: RecoverError) -> Self {
        e.to_string()
    }
}

/// 打开一个文件系统的快照用得上的主密钥，恢复时一路攒。
struct Opened {
    fs: [u8; 16],
    masters: HashMap<KeyId, Secret>,
    /// 见过的、和这个文件系统有关的主密钥：用户给的在里面才存到这台机器上。
    related: BTreeSet<KeyId>,
}

impl Opened {
    fn new(fs_id: &str, unlock: &Unlock) -> Result<Self, String> {
        let fs = crate::util::parse_hex16(fs_id).ok_or("文件系统 id 读不懂")?;
        let mut masters: HashMap<KeyId, Secret> = unlock
            .given
            .iter()
            .map(|s| (s.master_id(), s.clone()))
            .collect();
        if let Some(dir) = &unlock.dir {
            for m in MasterStore::new(dir, fs_id).load()? {
                masters.insert(m.id, m.secret);
            }
        }
        Ok(Self {
            fs,
            masters,
            related: BTreeSet::new(),
        })
    }

    /// 又见到一些锁着的旧主密钥（和锁着它们的）：打得开的打开。
    fn learn(&mut self, master: KeyId, old: &[LockedKey]) {
        self.related.insert(master);
        self.related
            .extend(old.iter().flat_map(|k| [k.id, k.locked_by]));
        crate::keys::open_chain(self.fs, &mut self.masters, old);
    }

    /// 存到这台机器上：用户给出的里和这个文件系统有关的，和恢复出来的元数据库当前的那一把（`current`，可能是
    /// 一路打开的，用户手里没有它的备份）。返回之后已经落盘。
    fn keep(&self, fs_id: &str, unlock: &Unlock, current: Option<KeyId>) -> Result<(), String> {
        let Some(dir) = &unlock.dir else {
            return Ok(());
        };
        let given = unlock.given.iter().map(|s| (s.master_id(), s));
        let mut useful: Vec<(KeyId, &Secret)> =
            given.filter(|(id, _)| self.related.contains(id)).collect();
        let backed_up = useful.len();
        if let Some(id) = current.filter(|id| !useful.iter().any(|(u, _)| u == id)) {
            useful.extend(self.masters.get(&id).map(|s| (id, s)));
        }
        if useful.is_empty() {
            return Ok(());
        }
        MasterStore::new(dir, fs_id)
            .update(|keys| {
                for (i, (id, s)) in useful.into_iter().enumerate() {
                    if keys.iter().any(|k| k.id == id) {
                        continue;
                    }
                    let it = StoredMaster {
                        id,
                        secret: s.clone(),
                        created_at_ms: crate::util::now_ms(),
                        confirmed: i < backed_up,
                    };
                    match i < backed_up {
                        // 放在最前：给出来的不是等着换上的。
                        true => keys.insert(0, it),
                        // 当前的放在最后：排在它后面的才是等着换上的，那些是以前的。
                        false => keys.push(it),
                    }
                }
            })
            .map(drop)
    }

    /// 要 `id` 那把而没有时的说法。
    fn missing(&self, id: KeyId, unlock: &Unlock) -> RecoverError {
        let need = format!("它是加密的，要用编号 {} 的主密钥打开", id.short());
        let m = match unlock.given.first() {
            None => format!("{need}：给出主密钥的备份再试"),
            Some(s) => format!(
                "{need}；给出的主密钥（编号 {}）输入得没有错，但不是这一把，找一下是不是还有别的备份",
                s.master_id().short()
            ),
        };
        RecoverError::NeedsMaster(id, m)
    }
}

/// 解开一份存下的快照或备份，写成 `dest`（不能已存在，只有本人能读写）。
fn unpack(src: &Path, form: Form, dest: &Path, opened: &mut Opened) -> Result<(), OpenError> {
    let mut from = std::io::BufReader::with_capacity(
        1 << 18,
        std::fs::File::open(src).map_err(OpenError::Io)?,
    );
    let to = crate::meta::new_private_file(dest).map_err(OpenError::Write)?;
    // 没有加密的快照谁都能造：解开之后大得离谱的不要，免得把盘写满。元数据库压得到原来的几分之一。
    let limit = match form {
        Form::Encrypted => u64::MAX,
        _ => from
            .get_ref()
            .metadata()
            .map_err(OpenError::Io)?
            .len()
            .saturating_mul(256)
            .saturating_add(1 << 30),
    };
    let mut out = Output {
        file: to,
        error: None,
        left: limit,
    };
    let result = (|| {
        let mut z = zstd::stream::write::Decoder::new(&mut out).map_err(OpenError::Io)?;
        let damaged = |_| OpenError::Damaged("解压不了，内容坏了".into());
        match form {
            Form::Encrypted => {
                let head = Head::read(&mut from).map_err(|e| OpenError::Damaged(e.to_string()))?;
                if head.fs != opened.fs {
                    return Err(OpenError::Damaged("它是别的文件系统的".into()));
                }
                opened.learn(head.master, &head.old_masters);
                head.open(&mut opened.masters, &mut from, &mut z)
                    .map_err(|e| match e {
                        OpenError::Write(e) => damaged(e),
                        e => e,
                    })?;
            }
            Form::Compressed => {
                std::io::copy(&mut from, &mut z).map_err(damaged)?;
            }
        }
        z.flush().map_err(damaged)
    })();
    // 写不进去的是这一侧的问题，不是快照坏了。
    if let Some(e) = out.error {
        return Err(OpenError::Write(std::io::Error::other(e)));
    }
    result?;
    out.file.sync_all().map_err(OpenError::Write)
}

/// 读一份加密的快照的开头：里面锁着的旧主密钥可能打得开别的快照。
fn read_head(store: &dyn ObjectStore, name: &str) -> Option<Head> {
    /// 收到能读懂的开头就停下，不把整份取回来。
    struct Start(Vec<u8>, Option<Head>);
    impl Write for Start {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(buf);
            self.1 = Head::read(&mut self.0.as_slice()).ok();
            match self.1.is_some() || self.0.len() > 4 << 20 {
                true => Err(std::io::Error::other("够了")),
                false => Ok(buf.len()),
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut start = Start(Vec::new(), None);
    let _ = store.get_snapshot(name, &mut start);
    start.1
}

/// 这个文件是不是加密的备份。
pub fn is_encrypted_backup(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut start = Vec::new();
    std::fs::File::open(path)?
        .take(16)
        .read_to_end(&mut start)?;
    Ok(Head::looks_encrypted(&start))
}

/// `db` 是这个文件系统现在的元数据库时，里面锁着的旧主密钥。不改动它；别的版本的不用。
fn old_masters_in(db: &Path, fs_id: &str) -> Option<Vec<LockedKey>> {
    if !db.is_file() {
        return None;
    }
    let c = recovery::open_untouched(db).ok()?;
    crate::meta::usable_version(&c).ok()?;
    let id: String = c
        .query_row("SELECT value FROM param WHERE key='fs_id'", [], |r| {
            r.get(0)
        })
        .ok()?;
    match id == fs_id {
        true => crate::keys::old_masters(&c).ok(),
        false => None,
    }
}

/// 把加密的备份 `source` 解开成 `beside` 旁边的临时文件，核对它是一个完整的元数据库。
fn open_backup(
    source: &Path,
    beside: &Path,
    unlock: &Unlock,
) -> Result<(TempFile, Opened, String), RecoverError> {
    let at = |e: &dyn std::fmt::Display| format!("{}：{e}", source.display());
    let head = std::fs::File::open(source)
        .and_then(|f| Head::read(&mut std::io::BufReader::new(f)))
        .map_err(|e| at(&e))?;
    let fs_id = crate::util::hex(&head.fs);
    let mut opened = Opened::new(&fs_id, unlock)?;
    // 换过主密钥的：现在的元数据库里有锁着的旧的。
    if let Some(old) = old_masters_in(beside, &fs_id) {
        crate::keys::open_chain(opened.fs, &mut opened.masters, &old);
    }
    let tmp = TempFile::beside(beside, recovery::RECOVER);
    unpack(source, Form::Encrypted, &tmp.0, &mut opened).map_err(|e| match e {
        OpenError::NoMaster(id) => opened.missing(id, unlock),
        OpenError::Write(e) => RecoverError::Other(format!("{}：{e}", tmp.0.display())),
        e => RecoverError::Other(at(&e)),
    })?;
    Meta::check(&tmp.0).map_err(|e| at(&e))?;
    Ok((tmp, opened, fs_id))
}

/// 从备份恢复成 `target`：加密的先用主密钥解开，再和没有加密的一样恢复（[`recovery::restore`]）。
pub fn restore_backup(source: &Path, target: &Path, unlock: &Unlock) -> Result<(), RecoverError> {
    if !is_encrypted_backup(source).map_err(|e| format!("{}：{e}", source.display()))? {
        return Ok(recovery::restore(source, target)?);
    }
    if target.exists() {
        return Err(format!("{} 已存在，不覆盖", target.display()).into());
    }
    recovery::refuse_leftovers(target)?;
    let (tmp, opened, fs_id) = open_backup(source, target, unlock)?;
    // 备份是它自己当前的主密钥锁着的，不会是一路打开的。
    opened.keep(&fs_id, unlock, None)?;
    Ok(recovery::restore(&tmp.0, target)?)
}

/// 核对一份备份能不能用；加密的要主密钥，解开的临时文件放在 `beside` 旁边，用完就删。
pub fn check_backup(source: &Path, beside: &Path, unlock: &Unlock) -> Result<(), RecoverError> {
    if !is_encrypted_backup(source).map_err(|e| format!("{}：{e}", source.display()))? {
        return Meta::check(source).map_err(|e| format!("{}：{e}", source.display()).into());
    }
    open_backup(source, beside, unlock).map(drop)
}

/// 恢复的结果。
#[derive(Clone, Debug)]
pub struct Recovered {
    pub name: SnapshotName,
    /// 从哪个存储位置取回的。
    pub source: String,
    /// 更新的、没通过核对而跳过的：（名字，存储位置，原因）。
    pub skipped: Vec<(String, String, String)>,
}

/// `found`（一个文件系统的，新的在前）里序号没有 `chosen` 大、时间却比它晚的快照。有的话，这些快照不是
/// 前后一致的一段：多半是从更早的快照或备份恢复过，`chosen` 取自恢复之前，它们取自恢复之后，用户要的
/// 多半是它们；也可能是时钟走错过。不看现在几点：恢复用的这台机器的时钟也可能不准。
pub fn later_than<'a>(found: &'a [Found], chosen: &SnapshotName) -> Vec<&'a Found> {
    found
        .iter()
        .filter(|f| f.name.order() < chosen.order() && f.name.at_ms > chosen.at_ms)
        .collect()
}

/// 每段历史最多列出几份。
const LISTED: usize = 8;

/// 有两段历史、要用户指定用哪一份时的说法：两段各有哪些快照。
fn two_histories(found: &[Found], later: &[&Found]) -> String {
    let list = |v: Vec<&Found>| {
        let now = crate::util::now_ms();
        let mut out = String::new();
        for f in v.iter().take(LISTED) {
            out += &format!(
                "\n  第 {} 份，取于 {}{}，在 {}\n    {}",
                f.name.seq,
                readable_time(f.name.at_ms),
                if f.name.at_ms > now {
                    "（比现在晚：取它时或者现在的时钟不准）"
                } else {
                    ""
                },
                f.sources.join("、"),
                f.name.format()
            );
        }
        if v.len() > LISTED {
            out += &format!("\n  还有 {} 份，用 --list 看", v.len() - LISTED);
        }
        out
    };
    let is_later = |f: &&Found| later.iter().any(|l| l.name == f.name);
    format!(
        "找到的快照里，有的序号更小、时间却更晚，像是两段历史：以前从旧的快照或备份恢复过，之后又取了新的快照（也可能只是时钟走错过）。\
         分不出要用哪一段，所以什么也没有写。请用 --snapshot 名字 指定一份；如果确实恢复过、时钟也没有错，要的多半是时间更晚的那一段里最新的一份。\n\
         序号更大的（恢复之前取的，或者两段共有的）：{}\n\
         时间更晚的（恢复之后取的）：{}",
        list(found.iter().filter(|f| !is_later(f)).collect()),
        list(later.to_vec())
    )
}

/// 从给出的存储位置里找这个文件系统（`fs_id`；不给时要求只有一个文件系统）最新的好快照，
/// 写成 `target`（不能已存在）。从新到旧逐份试：取回到 `target` 旁边的临时文件，核对大小、
/// 校验和、完整性和库里记的文件系统 id；同一份在几个存储位置上时一个不行试另一个。
/// `pick` 给了时只用这个名字的那一份；没有给、又有序号更小时间却更晚的（见 [`later_than`]）时，
/// 不替用户选，什么也不写。
///
/// 加密的快照用 `unlock` 里的主密钥打开。只有后来的主密钥、快照是用旧的锁着的时，从存储位置上的密钥
/// 文件和别的快照的开头找锁着的旧主密钥。
pub fn recover(
    sources: &[Source],
    fs_id: Option<&str>,
    pick: Option<&str>,
    target: &Path,
    unlock: &Unlock,
) -> Result<Recovered, RecoverError> {
    if target.exists() {
        return Err(format!("{} 已存在，不覆盖", target.display()).into());
    }
    recovery::refuse_leftovers(target)?;
    let (by_fs, problems) = scan(sources);
    let picked = match pick.map(str::trim) {
        Some(p) => Some(
            by_fs
                .values()
                .flatten()
                .find(|f| f.name.format() == p)
                .ok_or_else(|| {
                    format!("给出的存储位置里没有名叫 {p} 的快照，用 --list 看有哪些")
                })?,
        ),
        None => None,
    };
    let fs_id = fs_id.or(picked.map(|f| f.name.fs_id.as_str()));
    let found = match fs_id {
        Some(id) => by_fs
            .get(&id.trim().to_ascii_lowercase())
            .ok_or_else(|| format!("给出的存储位置里没有文件系统 {id} 的快照"))?,
        None => match by_fs.len() {
            0 => {
                let why = if problems.is_empty() {
                    String::new()
                } else {
                    format!(
                        "（{}）",
                        problems
                            .iter()
                            .map(|(l, r)| format!("{l}：{r}"))
                            .collect::<Vec<_>>()
                            .join("；")
                    )
                };
                return Err(format!("给出的存储位置里没有找到元数据库快照{why}").into());
            }
            1 => by_fs.values().next().expect("刚看过有一个"),
            _ => {
                return Err(format!(
                    "给出的存储位置里有 {} 个文件系统的快照：{}。请用 --fs 指定一个",
                    by_fs.len(),
                    by_fs
                        .iter()
                        .map(|(id, v)| format!(
                            "{id}（最新的取于 {}）",
                            format_time(v[0].name.at_ms)
                        ))
                        .collect::<Vec<_>>()
                        .join("、")
                )
                .into());
            }
        },
    };
    let fs_id = found
        .first()
        .map(|f| f.name.fs_id.clone())
        .unwrap_or_default();
    let mut opened = Opened::new(&fs_id, unlock)?;
    // 泄露了的主密钥。没有认证过也算：最多是多问用户一次。
    let mut leaked: BTreeSet<KeyId> = BTreeSet::new();
    let mut was_encrypted = found.iter().any(|f| f.name.form == Form::Encrypted);
    for s in sources {
        for file in crate::keys::file::all_in(s.store.as_ref()) {
            if file.fs == opened.fs {
                was_encrypted = true;
                let old = file.old_masters.iter().filter(|k| k.leaked);
                leaked.extend(old.map(|k| k.id));
                opened.learn(file.master, &file.old_masters);
            }
        }
    }
    let highest = found.iter().map(|f| f.name.seq).max().unwrap_or(0);
    let mut skipped = Vec::new();
    for f in found {
        if picked.is_some_and(|p| p.name != f.name) {
            continue;
        }
        if picked.is_none() {
            let later = later_than(found, &f.name);
            if !later.is_empty() {
                let mut why = two_histories(found, &later);
                if !skipped.is_empty() {
                    why += &format!("\n没有通过核对、不能用的：{}", bad_ones(&skipped));
                }
                return Err(why.into());
            }
        }
        let name = f.name.format();
        // 名字和内容谁都能造一份没有加密的；用过加密的文件系统，要用户看过再用。
        if picked.is_none() && f.name.form != Form::Encrypted && was_encrypted {
            return Err(format!(
                "最新的一份快照没有加密（{name}，取于 {}，在 {}），这些存储位置上却有加密用的密钥文件或者加密的快照。停用加密之后、刚启用加密时会这样；也可能是别人放进去的一份假的。什么也没有写：确定是自己的，用 --snapshot {name} 指定它；用 --list 看别的",
                readable_time(f.name.at_ms),
                f.sources.join("、"),
            )
            .into());
        }
        if picked.is_none() && f.name.form == Form::Encrypted && !leaked.is_empty() {
            let head = sources
                .iter()
                .filter(|s| f.sources.contains(&s.label))
                .find_map(|s| read_head(s.store.as_ref(), &name));
            if head.is_some_and(|h| leaked.contains(&h.master)) {
                return Err(format!(
                    "最新的一份快照（{name}，取于 {}，在 {}）是怀疑泄露了的旧主密钥锁着的。换主密钥之后还没有来得及放新的快照时会这样；也可能是拿着旧主密钥的人放进去的一份假的。什么也没有写：确定是自己的，用 --snapshot {name} 指定它；用 --list 看别的",
                    readable_time(f.name.at_ms),
                    f.sources.join("、"),
                )
                .into());
            }
        }
        for label in &f.sources {
            let Some(src) = sources.iter().find(|s| &s.label == label) else {
                continue;
            };
            let mut got = fetch(
                src.store.as_ref(),
                &f.name,
                highest,
                target,
                &mut opened,
                unlock,
            );
            if let Err(Refused::NoMaster(id)) = got {
                // 别的（更新的）快照的开头可能带着它。
                for o in found.iter().filter(|o| o.name.form == Form::Encrypted) {
                    let head = sources
                        .iter()
                        .filter(|s| o.sources.contains(&s.label))
                        .find_map(|s| read_head(s.store.as_ref(), &o.name.format()));
                    if let Some(head) = head.filter(|h| h.fs == opened.fs) {
                        opened.learn(head.master, &head.old_masters);
                    }
                    if opened.masters.contains_key(&id) {
                        break;
                    }
                }
                if opened.masters.contains_key(&id) {
                    got = fetch(
                        src.store.as_ref(),
                        &f.name,
                        highest,
                        target,
                        &mut opened,
                        unlock,
                    );
                }
            }
            match got {
                // 换一份多半也一样，而且会悄悄退回更早的：要用户给出主密钥。
                Err(Refused::NoMaster(id)) => return Err(opened.missing(id, unlock)),
                Ok(()) => {
                    return Ok(Recovered {
                        name: f.name.clone(),
                        source: label.clone(),
                        skipped,
                    });
                }
                // 换一份快照也一样：只说一次，不当成快照不好。
                Err(Refused::Target(why)) => return Err(why.into()),
                Err(Refused::Version { why, newer }) => {
                    let older = found.iter().find(|o| o.name.order() < f.name.order());
                    return Err(format!(
                        "{label} 上的 {name}：{why}{}",
                        match older {
                            Some(o) if newer && picked.is_none() => format!(
                                "。更早的快照不自动用，免得悄悄丢掉这之间的改动；确定要用更早的，用 --snapshot 指定，例如 --snapshot {}",
                                o.name.format()
                            ),
                            _ => String::new(),
                        }
                    )
                    .into());
                }
                Err(Refused::Bad(why)) => skipped.push((name.clone(), label.clone(), why)),
            }
        }
    }
    Err(format!("没有一份快照通过核对：{}", bad_ones(&skipped)).into())
}

/// 没通过核对的快照和原因。
fn bad_ones(skipped: &[(String, String, String)]) -> String {
    skipped
        .iter()
        .map(|(n, l, r)| format!("{l} 上的 {n}：{r}"))
        .collect::<Vec<_>>()
        .join("；")
}

/// 一份快照没有恢复成的原因。
enum Refused {
    /// 这份快照取不回来或者没通过核对：换一份再试。
    Bad(String),
    /// 别的版本的程序取的，这个程序打不开。
    Version { why: String, newer: bool },
    /// 目标那一侧做不成（写不进去、盘满了等）。
    Target(String),
    /// 它是加密的，没有这把主密钥。
    NoMaster(KeyId),
}

/// 写到目标那一侧的输出：记下写的时候出的错，和读快照出的错分开。
struct Output {
    file: std::fs::File,
    error: Option<String>,
    /// 还能写多少字节。
    left: u64,
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.left = self
            .left
            .checked_sub(buf.len() as u64)
            .ok_or_else(|| std::io::Error::other("解开之后太大了，不像元数据库"))?;
        self.file
            .write(buf)
            .inspect_err(|e| self.error = Some(e.to_string()))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// 取回一份快照，核对之后放到 `target`（不覆盖），序号从 `highest`（找到的里最大的）往下排。
fn fetch(
    store: &dyn ObjectStore,
    name: &SnapshotName,
    highest: u64,
    target: &Path,
    opened: &mut Opened,
    unlock: &Unlock,
) -> Result<(), Refused> {
    use Refused::{Bad, Target, Version};
    let tmp = TempFile::beside(target, recovery::RECOVER);
    let at = |e: std::io::Error| Target(format!("{}：{e}", tmp.0.display()));
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        // 它会成为元数据库：只有属主能读写。
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let file = o.open(&tmp.0).map_err(at)?;
        let mut out = Output {
            file,
            error: None,
            left: u64::MAX,
        };
        let got = store.get_snapshot(&name.format(), &mut out);
        if let Some(e) = out.error {
            return Err(Target(format!("{}：{e}", tmp.0.display())));
        }
        got.map_err(|e| Bad(format!("取不回来：{e}")))?;
        out.file.sync_all().map_err(at)?;
    }
    let (size, crc) = sum_file(&tmp.0).map_err(at)?;
    if size != name.size || crc != name.crc {
        return Err(Bad("大小或校验和和名字里写的不一样".into()));
    }
    // 解开成另一个临时文件。
    let packed = tmp;
    let tmp = TempFile::beside(target, recovery::RECOVER);
    unpack(&packed.0, name.form, &tmp.0, opened).map_err(|e| match e {
        OpenError::NoMaster(id) => Refused::NoMaster(id),
        OpenError::Write(e) => Target(format!("{}：{e}", tmp.0.display())),
        e => Bad(e.to_string()),
    })?;
    drop(packed);
    let current = {
        let bad = |e: rusqlite::Error| Bad(e.to_string());
        let c = recovery::open_untouched(&tmp.0).map_err(bad)?;
        let version = crate::meta::version_of(&c).map_err(bad)?;
        if let Err(e) = crate::meta::usable_version(&c) {
            return Err(Version {
                why: e.to_string(),
                newer: version > crate::meta::SCHEMA_VERSION,
            });
        }
        Meta::check_connection(&c).map_err(|e| Bad(e.to_string()))?;
        let inside: String = c
            .query_row("SELECT value FROM param WHERE key='fs_id'", [], |r| {
                r.get(0)
            })
            .map_err(|e| Bad(format!("库里没有文件系统 id：{e}")))?;
        if inside != name.fs_id {
            return Err(Bad(format!(
                "库里记的文件系统 id 是 {inside}，和名字里的不一样"
            )));
        }
        // 名字没有认证：改过名字的旧快照不能当成新的。
        let recorded = |key: &str| -> Result<Option<u64>, Refused> {
            let v: Option<String> = c
                .query_row("SELECT value FROM param WHERE key=?1", [key], |r| r.get(0))
                .optional()
                .map_err(bad)?;
            Ok(v.and_then(|v| v.parse().ok()))
        };
        if (recorded(SEQ_KEY)?, recorded(TAKEN_KEY)?) != (Some(name.seq), Some(name.at_ms)) {
            return Err(Bad("里面记的序号或时间和名字里的不一样，名字改过".into()));
        }
        crate::keys::current_master(&c).map_err(|e| Bad(e.to_string()))?
    };
    // 主密钥先存好：恢复成功之后就能接着用。
    opened.keep(&name.fs_id, unlock, current).map_err(Target)?;
    recovery::prepare(
        &tmp.0,
        recovery::Origin::Snapshot,
        Some(name.at_ms),
        highest,
    )
    .map_err(|e| Target(format!("{}：{e}", tmp.0.display())))?;
    recovery::install(&tmp.0, target).map_err(Target)
}
