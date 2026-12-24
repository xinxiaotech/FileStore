//! 加密用的密钥：主密钥在这台机器的本机配置里（[`store`]），数据密钥用它锁好记在元数据库里，加密的
//! 存储位置上另放一份（[`file`]，密钥文件）。
//!
//! 每个文件系统当前有一把主密钥，换过的旧的用新的锁着留在元数据库里，所以有新的就打得开旧的。数据
//! 密钥一个存储位置当前一把（`location.key_id`，全 0 是不加密），换过的旧的留到没有副本再用它。
//!
//! 先存好再用：主密钥在本机配置里落盘、用户确认过备份，数据密钥在元数据库和密钥文件里都有、读回来打得
//! 开，才用它加密第一个字节（见 [`crate::encryption`]）。
//!
//! 打开了的密钥只在内存里（[`Keys`]，每个打开的元数据库一份），丢弃时抹掉。

mod cipher;
pub(crate) mod copy;
pub(crate) mod file;
pub(crate) mod relock;
pub(crate) mod store;
pub(crate) mod stream;
mod written;

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use rusqlite::{Connection, OptionalExtension, params};
use zeroize::Zeroizing;

pub(crate) use cipher::ALGORITHM;
pub use cipher::{KeyId, NotAuthentic, Secret};
pub use copy::{COPY_OVERHEAD, DataKey};
pub use store::write_private_file;
pub use written::{
    GROUP_LEN, GROUPS, KEY_GROUPS, Mistyped, file_text, group_matches, groups, parse, text,
};

use crate::data::DataError;
use crate::locations::ControlError;
use crate::meta::Meta;
use crate::storage::LocationId;
use crate::util::now_ms;
use store::{MasterStore, StoredMaster};

/// 密钥打不开的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// 这台机器上没有要用的主密钥。
    NoMaster(KeyId),
    /// 有主密钥，锁着的数据密钥却打不开：记录坏了。
    Damaged(String),
    /// 没有这个存储位置，或者元数据库出错。
    Control(ControlError),
    Other(String),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::NoMaster(id) => write!(
                f,
                "里面的内容是加密的，这台机器上没有它的主密钥（编号 {}）：先导入主密钥的备份（key import，或者网页的“加密”页），再上线",
                id.short()
            ),
            KeyError::Damaged(m) | KeyError::Other(m) => write!(f, "{m}"),
            KeyError::Control(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for KeyError {}

impl From<DataError> for KeyError {
    fn from(e: DataError) -> Self {
        KeyError::Control(e.into())
    }
}

impl From<ControlError> for KeyError {
    fn from(e: ControlError) -> Self {
        KeyError::Control(e)
    }
}

/// 一个打开的元数据库在内存里的密钥。
#[derive(Default)]
pub struct Keys {
    /// 放主密钥的目录；没有设置时用不了加密。
    dir: RwLock<Option<PathBuf>>,
    masters: RwLock<HashMap<KeyId, Secret>>,
    data: RwLock<HashMap<KeyId, Arc<DataKey>>>,
    /// 想用、这台机器上没有的主密钥：导入时靠它知道要的是哪一把。
    wanted: Mutex<BTreeSet<KeyId>>,
    /// 改主密钥、把密钥补进元数据库一次只做一件；拿着它时不访问存储位置。
    pub(crate) change: Mutex<()>,
    /// 正在改数据密钥、密钥文件的存储位置。
    turns: Mutex<BTreeSet<LocationId>>,
}

/// 占着一个存储位置的密钥：启用、停用、换它的数据密钥，写它的密钥文件，同时只做一件。
pub(crate) struct Turn<'a>(&'a Keys, LocationId);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.turns.lock().unwrap().remove(&self.1);
    }
}

impl Keys {
    /// 正有人占着时说明，不等。
    pub(crate) fn turn(&self, loc: LocationId) -> Result<Turn<'_>, KeyError> {
        // 占不到时不能造出 `Turn`：丢弃它会放开别人占着的。
        if self.turns.lock().unwrap().insert(loc) {
            Ok(Turn(self, loc))
        } else {
            Err(KeyError::Other(
                "它的加密设置正在改，还没有结束，过一会儿再试".into(),
            ))
        }
    }
}

/// 锁着的一把密钥：明文写着的几栏都受认证。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LockedKey {
    pub id: KeyId,
    pub algorithm: String,
    pub created_at_ms: u64,
    pub locked_by: KeyId,
    pub sealed: Vec<u8>,
    /// 怀疑主密钥泄露时已经有的：换掉了，只用来打开以前的。
    pub leaked: bool,
}

impl LockedKey {
    /// 放弃了的主密钥（见 [`crate::encryption::start_over`]）：写成锁着它的是它自己，没有内容。以后找到、导入
    /// 了，再用当前的锁好。
    pub fn given_up(id: KeyId, created_at_ms: u64) -> Self {
        LockedKey {
            id,
            algorithm: ALGORITHM.into(),
            created_at_ms,
            locked_by: id,
            sealed: vec![0; 32 + cipher::SEALED],
            leaked: false,
        }
    }

    pub fn is_given_up(&self) -> bool {
        self.id == self.locked_by
    }
}

/// 接在它后面的语句里，`gone` 是放弃了的主密钥，和只有它们打得开的旧主密钥。
pub(crate) const GONE: &str = "WITH RECURSIVE gone(id) AS (
    SELECT key_id FROM master_key WHERE locked_by=key_id
    UNION SELECT m.key_id FROM master_key m JOIN gone ON m.locked_by=gone.id) ";

/// 锁着的是什么。
#[derive(Clone, Copy, Debug)]
pub(crate) enum Holds {
    Data(LocationId),
    /// 换过的旧主密钥。
    Master,
}

/// 锁着的密钥的认证内容。
fn context(
    fs: [u8; 16],
    holds: Holds,
    id: KeyId,
    algorithm: &str,
    created_at_ms: u64,
    locked_by: KeyId,
) -> Vec<u8> {
    let mut out = b"filestore locked key 1\0".to_vec();
    let (kind, location) = match holds {
        Holds::Data(l) => (1u8, l.0),
        Holds::Master => (2, [0; 16]),
    };
    out.push(kind);
    out.extend_from_slice(&fs);
    out.extend_from_slice(&location);
    out.extend_from_slice(&id.0);
    out.extend_from_slice(&locked_by.0);
    out.extend_from_slice(&created_at_ms.to_be_bytes());
    out.extend_from_slice(algorithm.as_bytes());
    out
}

impl LockedKey {
    pub fn lock(
        fs: [u8; 16],
        holds: Holds,
        (id, secret, created_at_ms): (KeyId, &Secret, u64),
        master: (KeyId, &Secret),
    ) -> Self {
        let context = context(fs, holds, id, ALGORITHM, created_at_ms, master.0);
        LockedKey {
            id,
            algorithm: ALGORITHM.into(),
            created_at_ms,
            locked_by: master.0,
            sealed: master.1.seal(&context, &secret.0),
            leaked: false,
        }
    }

    pub fn open(
        &self,
        fs: [u8; 16],
        holds: Holds,
        master: &Secret,
    ) -> Result<Secret, NotAuthentic> {
        if self.algorithm != ALGORITHM {
            return Err(NotAuthentic);
        }
        let context = context(
            fs,
            holds,
            self.id,
            &self.algorithm,
            self.created_at_ms,
            self.locked_by,
        );
        let secret = master.open_secret(&context, &self.sealed)?;
        match holds {
            Holds::Master if secret.master_id() != self.id => Err(NotAuthentic),
            _ => Ok(secret),
        }
    }
}

/// 元数据库里的文件系统 id，写成字节。
pub(crate) fn fs_bytes(meta: &Meta) -> Result<[u8; 16], DataError> {
    crate::util::parse_hex16(&meta.fs_id()?)
        .ok_or_else(|| DataError::Meta("文件系统 id 读不懂".into()))
}

fn id_of(v: Vec<u8>) -> rusqlite::Result<KeyId> {
    v.try_into().map(KeyId).map_err(|v: Vec<u8>| {
        rusqlite::Error::FromSqlConversionFailure(
            v.len(),
            rusqlite::types::Type::Blob,
            "密钥编号不是 16 字节".into(),
        )
    })
}

/// 按列序号读出一个密钥编号。
pub(crate) fn key_at(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<KeyId> {
    id_of(r.get(at)?)
}

fn locked_at(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<LockedKey> {
    Ok(LockedKey {
        id: key_at(r, at)?,
        algorithm: r.get(at + 1)?,
        created_at_ms: r.get::<_, i64>(at + 2)? as u64,
        locked_by: key_at(r, at + 3)?,
        sealed: r.get(at + 4)?,
        leaked: r.get(at + 5)?,
    })
}

const LOCKED: &str = "key_id, algorithm, created_at, locked_by, locked, leaked";

/// 当前的主密钥的编号，和开始用它的时间；还没有用过加密时没有。
pub(crate) fn current(c: &Connection) -> Result<Option<(KeyId, u64)>, DataError> {
    Ok(c.query_row(
        "SELECT key_id, created_at FROM master_key WHERE locked_by IS NULL",
        [],
        |r| Ok((key_at(r, 0)?, r.get::<_, i64>(1)? as u64)),
    )
    .optional()?)
}

/// 当前的主密钥的编号；还没有用过加密时没有。
pub(crate) fn current_master(c: &Connection) -> Result<Option<KeyId>, DataError> {
    Ok(current(c)?.map(|(id, _)| id))
}

/// 见 [`GONE`]。
pub(crate) fn gone(c: &Connection) -> Result<BTreeSet<KeyId>, DataError> {
    let mut st = c.prepare_cached(&format!("{GONE} SELECT id FROM gone"))?;
    let ids = st.query_map([], |r| key_at(r, 0))?;
    Ok(ids.collect::<Result<_, _>>()?)
}

/// 换过的、用后来的主密钥锁着的旧主密钥，包括放弃了的。
pub(crate) fn old_masters(c: &Connection) -> Result<Vec<LockedKey>, DataError> {
    let mut st = c.prepare(&format!(
        "SELECT {LOCKED} FROM master_key WHERE locked_by IS NOT NULL ORDER BY created_at, key_id"
    ))?;
    let rows = st.query_map([], |r| locked_at(r, 0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// 一个存储位置的数据密钥，锁着的。
pub(crate) fn data_keys(c: &Connection, loc: LocationId) -> Result<Vec<LockedKey>, DataError> {
    let mut st = c.prepare(&format!(
        "SELECT {LOCKED} FROM data_key WHERE location_id=?1 ORDER BY created_at, key_id"
    ))?;
    let rows = st.query_map([loc.0.as_slice()], |r| locked_at(r, 0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn put_data_key(
    c: &Connection,
    loc: LocationId,
    k: &LockedKey,
) -> Result<(), DataError> {
    c.execute(
        "INSERT OR REPLACE INTO data_key(key_id, location_id, algorithm, created_at, locked_by, locked, leaked)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            k.id.0.as_slice(),
            loc.0.as_slice(),
            k.algorithm,
            k.created_at_ms as i64,
            k.locked_by.0.as_slice(),
            k.sealed,
            k.leaked
        ],
    )?;
    Ok(())
}

pub(crate) fn put_old_master(c: &Connection, k: &LockedKey) -> Result<(), DataError> {
    c.execute(
        "INSERT OR REPLACE INTO master_key(key_id, algorithm, created_at, locked_by, locked, leaked)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            k.id.0.as_slice(),
            k.algorithm,
            k.created_at_ms as i64,
            k.locked_by.0.as_slice(),
            k.sealed,
            k.leaked
        ],
    )?;
    Ok(())
}

pub(crate) fn put_current_master(
    c: &Connection,
    id: KeyId,
    created_at_ms: u64,
) -> Result<(), DataError> {
    c.execute(
        "INSERT OR REPLACE INTO master_key(key_id, algorithm, created_at, locked_by, locked)
         VALUES(?1, ?2, ?3, NULL, NULL)",
        params![id.0.as_slice(), ALGORITHM, created_at_ms as i64],
    )?;
    Ok(())
}

/// 存储位置现在写入用的密钥；全 0 是不加密，存储位置已经移除时也是。
pub(crate) fn write_key(c: &Connection, loc: LocationId) -> Result<KeyId, DataError> {
    Ok(
        c.prepare_cached("SELECT key_id FROM location WHERE location_id=?1")?
            .query_row([loc.0.as_slice()], |r| key_at(r, 0))
            .optional()?
            .unwrap_or(KeyId::PLAIN),
    )
}

/// 有没有哪个存储位置启用了加密：快照因此要加密。看存储位置，不看有没有密钥：停用之后密钥还留着。
pub(crate) fn in_use(c: &Connection) -> Result<bool, DataError> {
    Ok(c.query_row(
        "SELECT EXISTS (SELECT 1 FROM location WHERE key_id<>?1)",
        [KeyId::PLAIN.0.as_slice()],
        |r| r.get(0),
    )?)
}

impl Meta {
    /// 主密钥放在这个目录里（每个文件系统一个文件）。打开元数据库之后马上设置；没有设置的不能用加密。
    pub fn keep_master_keys_in(&self, dir: PathBuf) {
        *self.keys.dir.write().unwrap() = Some(dir);
        self.keys.masters.write().unwrap().clear();
    }

    pub(crate) fn master_store(&self) -> Result<MasterStore, KeyError> {
        let dir = self.keys.dir.read().unwrap().clone();
        let dir =
            dir.ok_or_else(|| KeyError::Other("没有设置放主密钥的目录，用不了加密".into()))?;
        Ok(MasterStore::new(&dir, &self.fs_id()?))
    }

    /// 这台机器上存着的主密钥。
    pub(crate) fn stored_masters(&self) -> Result<Vec<StoredMaster>, KeyError> {
        self.master_store()?.load().map_err(KeyError::Other)
    }

    /// 改这台机器上存着的主密钥，返回时已经落盘。
    pub(crate) fn change_stored_masters<T>(
        &self,
        change: impl FnOnce(&mut Vec<StoredMaster>) -> T,
    ) -> Result<T, KeyError> {
        let (out, now) = self
            .master_store()?
            .update(change)
            .map_err(KeyError::Other)?;
        let mut masters = self.keys.masters.write().unwrap();
        masters.clear();
        masters.extend(now.into_iter().map(|m| (m.id, m.secret)));
        Ok(out)
    }

    /// 取一把主密钥：内存里的、这台机器上存着的，或者用后来的主密钥打开锁在元数据库里的。
    pub(crate) fn master(&self, id: KeyId) -> Result<Secret, KeyError> {
        if let Some(s) = self.keys.masters.read().unwrap().get(&id) {
            return Ok(s.clone());
        }
        let stored = match self.master_store() {
            Ok(s) => s.load().map_err(KeyError::Other)?,
            // 没有设置目录：当作这台机器上没有。
            Err(_) => Vec::new(),
        };
        let mut found: HashMap<KeyId, Secret> =
            stored.into_iter().map(|m| (m.id, m.secret)).collect();
        let old = self.with(|c| old_masters(c))?;
        open_chain(fs_bytes(self)?, &mut found, &old);
        let mut masters = self.keys.masters.write().unwrap();
        masters.extend(found);
        if let Some(s) = masters.get(&id) {
            return Ok(s.clone());
        }
        drop(masters);
        self.keys.wanted.lock().unwrap().insert(id);
        Err(KeyError::NoMaster(id))
    }

    /// 取一把打开了的数据密钥。
    pub(crate) fn data_key(&self, loc: LocationId, id: KeyId) -> Result<Arc<DataKey>, KeyError> {
        let known = self.keys.data.read().unwrap().get(&id).cloned();
        if let Some(k) = known.filter(|k| k.location == loc) {
            return Ok(k);
        }
        let locked = self
            .with(|c| data_keys(c, loc))?
            .into_iter()
            .find(|k| k.id == id)
            .ok_or_else(|| {
                KeyError::Damaged(format!("元数据库里没有编号 {} 的密钥", id.short()))
            })?;
        self.unlock(loc, &locked)
    }

    /// 打开锁着的一把数据密钥，留在内存里。
    pub(crate) fn unlock(
        &self,
        loc: LocationId,
        locked: &LockedKey,
    ) -> Result<Arc<DataKey>, KeyError> {
        let master = self.master(locked.locked_by)?;
        let secret = locked
            .open(fs_bytes(self)?, Holds::Data(loc), &master)
            .map_err(|_| {
                KeyError::Damaged(format!(
                    "主密钥是对的，但它锁着的密钥（编号 {}）打不开：记录坏了",
                    locked.id.short()
                ))
            })?;
        let key = Arc::new(DataKey::new(locked.id, loc, &secret));
        let mut data = self.keys.data.write().unwrap();
        Ok(data.entry(locked.id).or_insert(key).clone())
    }

    /// 从内存里去掉一把数据密钥：刚做出来，没有存好。
    pub(crate) fn forget_data_key(&self, id: KeyId) {
        self.keys.data.write().unwrap().remove(&id);
    }

    /// 想用、这台机器上没有的主密钥。
    pub fn wanted_masters(&self) -> Vec<KeyId> {
        self.keys.wanted.lock().unwrap().iter().copied().collect()
    }
}

/// 用 `found` 里的主密钥一层层打开 `old`，打开的加进 `found`。
pub(crate) fn open_chain(fs: [u8; 16], found: &mut HashMap<KeyId, Secret>, old: &[LockedKey]) {
    loop {
        let before = found.len();
        for k in old {
            if !found.contains_key(&k.id)
                && let Some(m) = found.get(&k.locked_by)
                && let Ok(s) = k.open(fs, Holds::Master, m)
            {
                found.insert(k.id, s);
            }
        }
        if found.len() == before {
            return;
        }
    }
}

// ---- 主密钥的新建、备份、确认、导入 ----

/// 一把主密钥给人看的样子，不含密钥本身。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MasterInfo {
    pub id: KeyId,
    pub created_at_ms: u64,
    /// 用户确认过备份存好了。
    pub confirmed: bool,
    /// 这台机器上有它。
    pub present: bool,
}

/// 主密钥现在怎样。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MasterStatus {
    /// 当前的；还没有用过加密时没有。
    pub current: Option<MasterInfo>,
    /// 新建了、还没有开始用的（等用户确认备份，或者等着换上）。
    pub pending: Option<MasterInfo>,
    /// 想用、这台机器上没有的。
    pub wanted: Vec<KeyId>,
}

pub fn master_status(meta: &Meta) -> Result<MasterStatus, KeyError> {
    let stored = meta.stored_masters().or_else(|e| match e {
        // 没有设置目录的只有测试和看元数据库的工具。
        KeyError::Other(_) if meta.keys.dir.read().unwrap().is_none() => Ok(Vec::new()),
        e => Err(e),
    })?;
    let info = |m: &StoredMaster| MasterInfo {
        id: m.id,
        created_at_ms: m.created_at_ms,
        confirmed: m.confirmed,
        present: true,
    };
    let (current, known) = meta.with(known_masters)?;
    let current = current.map(|(id, created_at_ms)| {
        stored.iter().find(|m| m.id == id).map_or(
            MasterInfo {
                id,
                created_at_ms,
                confirmed: false,
                present: false,
            },
            info,
        )
    });
    // 新做的总放在最后、导入的放在最前：排在当前的前面的是以前用过的、另做一把时跳过去的，不会又换上。
    let after = current
        .as_ref()
        .and_then(|c| stored.iter().position(|m| m.id == c.id));
    let pending = stored[after.map_or(0, |at| at + 1)..]
        .iter()
        .rfind(|m| !known.contains(&m.id))
        .map(info);
    let have: BTreeSet<KeyId> = stored.iter().map(|m| m.id).collect();
    let mut wanted: BTreeSet<KeyId> = meta.wanted_masters().into_iter().collect();
    wanted.extend(current.iter().filter(|m| !m.present).map(|m| m.id));
    wanted.retain(|id| !have.contains(id));
    Ok(MasterStatus {
        current,
        pending,
        wanted: wanted.into_iter().collect(),
    })
}

/// 当前的主密钥（和它的时间），和元数据库里提到过的全部主密钥。
#[allow(clippy::type_complexity)]
fn known_masters(c: &mut Connection) -> Result<(Option<(KeyId, u64)>, BTreeSet<KeyId>), DataError> {
    let mut known = BTreeSet::new();
    let mut st = c.prepare(
        "SELECT key_id FROM master_key
         UNION SELECT locked_by FROM data_key
         UNION SELECT key_file_master FROM location WHERE key_file_master IS NOT NULL",
    )?;
    for id in st.query_map([], |r| key_at(r, 0))? {
        known.insert(id?);
    }
    Ok((current(c)?, known))
}

/// 准备一把新的主密钥：存进本机配置、落盘，还没有用它锁任何东西。已经有一把没有用上的，沿用那一把；
/// `fresh` 时总是另做一把（怀疑泄露了，那一把可能也被看到过）。没有用上的那把，备份没有确认过的丢掉；确认
/// 过的留在这台机器上，只是不再等着换上：元数据库是恢复出来的旧的时，它可能正锁着存储位置上的东西。
/// 返回新的编号。
///
/// 当前的不在这台机器上时，说了 `fresh` 才做：是要换掉找不回来的那一把（[`crate::encryption::start_over`]）。
pub fn prepare_master(meta: &Meta, fresh: bool) -> Result<KeyId, KeyError> {
    let _one = meta.keys.change.lock().unwrap();
    let status = master_status(meta)?;
    if let Some(c) = status.current.filter(|c| !c.present) {
        if !fresh {
            return Err(KeyError::NoMaster(c.id));
        }
        // 只是存着它的文件没有了，内存里还有：没有丢，存回去。
        if let Ok(secret) = meta.master(c.id) {
            let it = StoredMaster {
                id: c.id,
                secret,
                created_at_ms: c.created_at_ms,
                confirmed: false,
            };
            meta.change_stored_masters(|keys| keys.push(it))?;
            return Err(KeyError::Other(format!(
                "主密钥（编号 {}）没有丢：运行着的程序里还有它，已经存回这台机器。现在就备份它",
                c.id.short()
            )));
        }
    }
    if let Some(p) = &status.pending
        && !fresh
    {
        return Ok(p.id);
    }
    let secret = Secret::random();
    let id = secret.master_id();
    meta.change_stored_masters(|keys| {
        if let Some(p) = status.pending.as_ref().filter(|p| !p.confirmed) {
            keys.retain(|k| k.id != p.id);
        }
        keys.push(StoredMaster {
            id,
            secret,
            created_at_ms: now_ms(),
            confirmed: false,
        });
    })?;
    Ok(id)
}

/// 导出一把这台机器上的主密钥：只给“显示主密钥”“存成文件”用。
pub fn export_master(meta: &Meta, id: KeyId) -> Result<Secret, KeyError> {
    meta.stored_masters()?
        .into_iter()
        .find(|m| m.id == id)
        .map(|m| m.secret)
        .ok_or(KeyError::NoMaster(id))
}

/// 要用户输回来的组数：输对了才算确认过备份。
pub const CONFIRM_GROUPS: usize = 2;

/// 用户把备份里的几组（第几组，从 1 数；内容）输回来，对了就记下备份确认过。
pub fn confirm_backup(meta: &Meta, id: KeyId, typed: &[(usize, String)]) -> Result<(), KeyError> {
    let distinct: BTreeSet<usize> = typed.iter().map(|(n, _)| *n).collect();
    if distinct.len() < CONFIRM_GROUPS || distinct.len() != typed.len() {
        return Err(KeyError::Other(format!(
            "要输入主密钥里不同的 {CONFIRM_GROUPS} 组"
        )));
    }
    let _one = meta.keys.change.lock().unwrap();
    let secret = export_master(meta, id)?;
    let wrong: Vec<String> = typed
        .iter()
        .filter(|(n, t)| !group_matches(&secret, *n, t))
        .map(|(n, _)| n.to_string())
        .collect();
    if !wrong.is_empty() {
        return Err(KeyError::Other(format!(
            "第 {} 组和主密钥对不上：看一下存下的备份是不是抄错了",
            wrong.join("、")
        )));
    }
    meta.change_stored_masters(|keys| {
        for k in keys.iter_mut().filter(|k| k.id == id) {
            k.confirmed = true;
        }
    })
}

/// 导入主密钥的备份（输入的，或者存成的文件的内容）。是这个文件系统用的才收下，返回它的编号。
pub fn import_master(meta: &Meta, input: &str) -> Result<KeyId, KeyError> {
    let secret = parse(input).map_err(|e| KeyError::Other(e.to_string()))?;
    let id = secret.master_id();
    let _one = meta.keys.change.lock().unwrap();
    let (_, mut known) = meta.with(known_masters)?;
    known.extend(meta.wanted_masters());
    if !known.contains(&id) {
        let have: BTreeSet<KeyId> = meta.stored_masters()?.iter().map(|m| m.id).collect();
        let missing: Vec<String> = known
            .iter()
            .filter(|k| !have.contains(k))
            .map(|k| k.short())
            .collect();
        return Err(KeyError::Other(if known.is_empty() {
            "这个文件系统没有用过加密，不需要主密钥".into()
        } else if missing.is_empty() {
            format!(
                "主密钥输入得没有错，但它（编号 {}）不是这个文件系统的；这个文件系统的主密钥这台机器上已经有了",
                id.short()
            )
        } else {
            format!(
                "主密钥输入得没有错，但它（编号 {}）不是这个文件系统要的那一把（编号 {}）：找一下是不是还有别的备份",
                id.short(),
                missing.join("、")
            )
        }));
    }
    add_master(meta, secret)?;
    Ok(id)
}

/// 把用户给出的主密钥存进这台机器；已经有的只记下备份确认过。
pub(crate) fn add_master(meta: &Meta, secret: Secret) -> Result<(), KeyError> {
    let id = secret.master_id();
    meta.change_stored_masters(|keys| match keys.iter_mut().find(|k| k.id == id) {
        Some(k) => k.confirmed = true,
        // 放在最前：导入的不是等着换上的（见 [`master_status`]）。
        None => keys.insert(
            0,
            StoredMaster {
                id,
                secret,
                created_at_ms: now_ms(),
                confirmed: true,
            },
        ),
    })?;
    // 以前打不开的，现在也许能打开了。
    meta.keys.wanted.lock().unwrap().remove(&id);
    Ok(())
}

/// 显示给用户的各组。
pub fn show(secret: &Secret) -> Zeroizing<Vec<String>> {
    groups(secret)
}

#[cfg(test)]
mod tests;
