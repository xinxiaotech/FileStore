//! 密钥文件：加密的存储位置的快照区里放着的锁好的密钥（见加密设计的“密钥文件”）。
//!
//! 两行：第一行是 JSON，第二行是用主密钥对第一行做的认证。每次改动写一个序号更大的新文件，读回核对
//! 之后才删旧的。

use rusqlite::params;
use serde_json::{Value, json};

use super::cipher::{KeyId, Secret};
use super::{
    Holds, KeyError, LockedKey, current_master, data_keys, fs_bytes, old_masters,
    put_current_master, put_data_key, put_old_master, write_key,
};
use crate::data::DataError;
use crate::meta::Meta;
use crate::storage::{LocationId, ObjectStore, StorageError};
use crate::util::{hex, now_ms, parse_hex16};

const FORMAT: u64 = 1;
const CONTEXT: &[u8] = b"filestore key file 1\0";
/// 密钥文件最多这么大：不是我们写的东西不读进内存。
const MAX_SIZE: usize = 4 << 20;

/// 一个密钥文件的内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyFile {
    pub fs: [u8; 16],
    pub location: LocationId,
    pub seq: u64,
    /// 认证它的主密钥，写它的时候的当前主密钥。
    pub master: KeyId,
    /// 现在写入用的数据密钥；全 0 是不加密。
    pub write_key: KeyId,
    pub data_keys: Vec<LockedKey>,
    pub old_masters: Vec<LockedKey>,
}

fn keys_json(keys: &[LockedKey]) -> Value {
    keys.iter()
        .map(|k| {
            json!({
                "id": k.id.to_string(),
                "algorithm": k.algorithm,
                "created_at_ms": k.created_at_ms,
                "locked_by": k.locked_by.to_string(),
                "locked": hex(&k.sealed),
            })
        })
        .collect()
}

fn keys_from(v: &Value) -> Option<Vec<LockedKey>> {
    v.as_array()?
        .iter()
        .map(|k| {
            Some(LockedKey {
                id: KeyId::parse(k["id"].as_str()?)?,
                algorithm: k["algorithm"].as_str()?.to_string(),
                created_at_ms: k["created_at_ms"].as_u64()?,
                locked_by: KeyId::parse(k["locked_by"].as_str()?)?,
                sealed: unhex(k["locked"].as_str()?)?,
            })
        })
        .collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// 密钥文件的名字：`key-<文件系统 id>-<存储位置 id>-<序号>.json`。
pub(crate) fn name(fs: [u8; 16], loc: LocationId, seq: u64) -> String {
    format!("key-{}-{loc}-{seq:08}.json", hex(&fs))
}

/// 从名字读回文件系统、存储位置和序号；不是密钥文件的返回 `None`。
pub(crate) fn parse_name(n: &str) -> Option<([u8; 16], LocationId, u64)> {
    let mut parts = n.strip_prefix("key-")?.strip_suffix(".json")?.split('-');
    let fs = parse_hex16(parts.next()?)?;
    let loc = LocationId::parse(parts.next()?)?;
    let seq = parts.next()?;
    if parts.next().is_some() || seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((fs, loc, seq.parse().ok()?))
}

impl KeyFile {
    pub fn encode(&self, master: &Secret) -> Vec<u8> {
        let body = json!({
            "about": "FileStore 用来打开这个存储位置的密钥，都用主密钥锁着。不要删",
            "format": FORMAT,
            "filesystem": hex(&self.fs),
            "location": self.location.to_string(),
            "seq": self.seq,
            "master_key": self.master.to_string(),
            "write_key": self.write_key.to_string(),
            "data_keys": keys_json(&self.data_keys),
            "old_master_keys": keys_json(&self.old_masters),
        })
        .to_string();
        let proof = master.seal(&[CONTEXT, body.as_bytes()].concat(), b"");
        format!("{body}\n{}\n", hex(&proof)).into_bytes()
    }

    /// 读出内容，还没有认证；读不懂的说明原因。
    pub fn decode(bytes: &[u8]) -> Result<(Self, Proof), String> {
        let bad = || "密钥文件坏了，读不懂".to_string();
        let text = std::str::from_utf8(bytes).map_err(|_| bad())?;
        let mut lines = text.lines();
        let (body, proof) = lines.next().zip(lines.next()).ok_or_else(bad)?;
        let v: Value = serde_json::from_str(body).map_err(|_| bad())?;
        if v["format"].as_u64().is_some_and(|f| f > FORMAT) {
            return Err("密钥文件是更新的版本的程序写的，请升级程序".into());
        }
        let file = (|| {
            Some(KeyFile {
                fs: parse_hex16(v["filesystem"].as_str()?)?,
                location: LocationId::parse(v["location"].as_str()?)?,
                seq: v["seq"].as_u64()?,
                master: KeyId::parse(v["master_key"].as_str()?)?,
                write_key: KeyId::parse(v["write_key"].as_str()?)?,
                data_keys: keys_from(&v["data_keys"])?,
                old_masters: keys_from(&v["old_master_keys"])?,
            })
        })()
        .ok_or_else(bad)?;
        let proof = Proof {
            body: body.as_bytes().to_vec(),
            proof: unhex(proof).ok_or_else(bad)?,
        };
        Ok((file, proof))
    }

    /// 除了序号都一样。
    fn same_keys(&self, other: &KeyFile) -> bool {
        let a = KeyFile {
            seq: 0,
            ..self.clone()
        };
        a == KeyFile {
            seq: 0,
            ..other.clone()
        }
    }
}

/// 密钥文件的认证，打开主密钥之后才核对。
pub(crate) struct Proof {
    body: Vec<u8>,
    proof: Vec<u8>,
}

impl Proof {
    pub fn holds(&self, master: &Secret) -> bool {
        master
            .open(&[CONTEXT, &self.body].concat(), &self.proof)
            .is_ok()
    }
}

/// 读快照区里的一个小文件；太大的不读。
fn read_small(store: &dyn ObjectStore, name: &str) -> Result<Vec<u8>, StorageError> {
    struct Small(Vec<u8>);
    impl std::io::Write for Small {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.0.len() + buf.len() > MAX_SIZE {
                return Err(std::io::Error::other("太大了，不是密钥文件"));
            }
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut out = Small(Vec::new());
    store.get_snapshot(name, &mut out)?;
    Ok(out.0)
}

/// `names` 里属于这个存储位置的密钥文件：序号和名字，新的在前。
fn ours(names: &[String], fs: [u8; 16], loc: LocationId) -> Vec<(u64, String)> {
    let mut v: Vec<(u64, String)> = names
        .iter()
        .filter_map(|n| {
            let (f, l, seq) = parse_name(n)?;
            (f == fs && l == loc).then(|| (seq, n.clone()))
        })
        .collect();
    v.sort_by(|a, b| b.cmp(a));
    v
}

/// 快照区里的全部密钥文件（任何文件系统、任何存储位置的），读得懂的：恢复元数据库时用，还没有认证。
pub(crate) fn all_in(store: &dyn ObjectStore) -> Vec<KeyFile> {
    let names = store.list_snapshots().unwrap_or_default();
    names
        .iter()
        .filter(|n| parse_name(n).is_some())
        .filter_map(|n| KeyFile::decode(&read_small(store, n).ok()?).ok())
        .map(|(f, _)| f)
        .collect()
}

/// 接入时核对密钥：先把存储位置上的密钥文件里元数据库不知道的补进元数据库，再确认这个存储位置要用的
/// 每一把都打得开。打不开时不能接入：那里的副本读不懂，不是坏了。
pub(crate) fn check_in(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
) -> Result<(), KeyError> {
    let encrypted = meta.with(|c| Ok(!data_keys(c, loc)?.is_empty()))?;
    match newest(meta, loc, store) {
        // 读存储位置时不拿着锁：一个没有回应的不耽误别的。
        Ok(Some(found)) => {
            let _one = meta.keys.change.lock().unwrap();
            merge(meta, &found)?;
        }
        // 元数据库有这里的密钥，存储位置上却没有好的密钥文件：之后重新写一个。
        Ok(None) if encrypted => {
            meta.with(|c| crate::encryption::file_is_stale(c, Some(loc)))?;
        }
        Ok(None) => {}
        // 读不到它、元数据库也说这里没有加密的内容时，照常接入：恢复过的元数据库才可能不知道。
        Err(ReadError::Storage(e)) => {
            if encrypted || crate::recovery::hold(meta)?.is_some() {
                return Err(KeyError::Other(format!("读不出里面的密钥文件：{e}")));
            }
        }
        Err(ReadError::Key(e)) => return Err(e),
    }
    for k in meta.with(|c| data_keys(c, loc))? {
        meta.unlock(loc, &k)?;
    }
    Ok(())
}

/// 删掉这个存储位置的全部密钥文件：添加没有成功时撤掉。
pub(crate) fn remove_all(meta: &Meta, loc: LocationId, store: &dyn ObjectStore) {
    let (Ok(fs), Ok(names)) = (fs_bytes(meta), store.list_snapshots()) else {
        return;
    };
    for (_, n) in ours(&names, fs, loc) {
        let _ = store.delete_snapshot(&n);
    }
}

enum ReadError {
    Storage(StorageError),
    Key(KeyError),
}

/// 存储位置上最新的、认证通过的密钥文件。坏了的跳过；没有密钥文件时是 `None`。
fn newest(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
) -> Result<Option<KeyFile>, ReadError> {
    let names = match store.list_snapshots() {
        Ok(n) => n,
        Err(StorageError::Unsupported) => return Ok(None),
        Err(e) => return Err(ReadError::Storage(e)),
    };
    let key = |e: KeyError| ReadError::Key(e);
    let fs = fs_bytes(meta).map_err(|e| key(e.into()))?;
    let files = ours(&names, fs, loc);
    let mut missing = None;
    let mut damaged = None;
    for (seq, name) in &files {
        let (file, proof) = match KeyFile::decode(&match read_small(store, name) {
            Ok(b) => b,
            Err(StorageError::NotFound) => continue,
            Err(e) => return Err(ReadError::Storage(e)),
        }) {
            Ok(v) => v,
            Err(why) => {
                damaged.get_or_insert(why);
                continue;
            }
        };
        if (file.fs, file.location, file.seq) != (fs, loc, *seq) {
            damaged.get_or_insert("密钥文件不是这个存储位置的".to_string());
            continue;
        }
        match meta.master(file.master) {
            Ok(m) if proof.holds(&m) => return Ok(Some(file)),
            Ok(_) => {
                damaged.get_or_insert("密钥文件的认证不对，改过或者坏了".to_string());
            }
            Err(e @ KeyError::NoMaster(_)) => {
                missing.get_or_insert(e);
            }
            Err(e) => return Err(key(e)),
        }
    }
    match (missing, damaged) {
        (Some(e), _) => Err(key(e)),
        (None, Some(why)) => {
            // 一个好的都没有。元数据库有全部密钥时照常用，之后重新写一个；没有时不能当作不加密。
            let known = meta
                .with(|c| Ok(!data_keys(c, loc)?.is_empty()))
                .map_err(|e| key(e.into()))?;
            if known {
                Ok(None)
            } else {
                Err(key(KeyError::Damaged(why)))
            }
        }
        (None, None) => Ok(None),
    }
}

/// 把密钥文件里元数据库不知道的补进去。
fn merge(meta: &Meta, file: &KeyFile) -> Result<(), KeyError> {
    let fs = fs_bytes(meta)?;
    let loc = file.location;
    // 文件里的旧主密钥先打开：下面可能要用它们打开别的。
    let master = meta.master(file.master)?;
    let mut chain = std::collections::HashMap::from([(file.master, master.clone())]);
    super::open_chain(fs, &mut chain, &file.old_masters);
    let current = meta.with(|c| current_master(c))?;
    let destroyed = crate::encryption::destroyed_masters(meta)?;
    // 文件是后来的主密钥写的：元数据库是从换之前的快照恢复的，跟着换过来。
    let newer = match current {
        None => true,
        Some(c) => c != file.master && file.old_masters.iter().any(|k| k.id == c),
    };
    // 两边都不认识对方的当前主密钥：把文件的那把锁进元数据库，两把都留着用。
    let foreign = match current {
        Some(c) if !newer && c != file.master => {
            let known = meta.with(|c| Ok(old_masters(c)?.iter().any(|k| k.id == file.master)))?;
            if known {
                None
            } else {
                let holder = meta.master(c)?;
                Some(LockedKey::lock(
                    fs,
                    Holds::Master,
                    (file.master, &master, now_ms()),
                    (c, &holder),
                ))
            }
        }
        _ => None,
    };
    meta.with(|c| {
        let tx = c.transaction()?;
        let known: Vec<KeyId> = old_masters(&tx)?.iter().map(|k| k.id).collect();
        for k in &file.old_masters {
            if !known.contains(&k.id)
                && !destroyed.contains(&k.id)
                && (newer || Some(k.id) != current)
                && chain.contains_key(&k.id)
            {
                put_old_master(&tx, k)?;
            }
        }
        if newer {
            put_current_master(&tx, file.master, now_ms())?;
        }
        if let Some(k) = &foreign {
            put_old_master(&tx, k)?;
        }
        let have: Vec<KeyId> = data_keys(&tx, loc)?.iter().map(|k| k.id).collect();
        for k in file.data_keys.iter().filter(|k| !have.contains(&k.id)) {
            put_data_key(&tx, loc, k)?;
        }
        let seen: i64 = tx.query_row(
            "SELECT key_file_seq FROM location WHERE location_id=?1",
            [loc.0.as_slice()],
            |r| r.get(0),
        )?;
        // 比元数据库记着的新：那时写入用的就是它说的那把。说“不加密”的不跟：不能因为一个文件就把后面
        // 的内容写成不加密的，要停用由用户说。
        if file.seq > seen as u64 {
            let to = if file.write_key.is_plain() {
                write_key(&tx, loc)?
            } else {
                file.write_key
            };
            tx.execute(
                "UPDATE location SET key_id=?2, key_file_seq=?3, key_file_master=?4
                 WHERE location_id=?1",
                params![
                    loc.0.as_slice(),
                    to.0.as_slice(),
                    file.seq as i64,
                    file.master.0.as_slice()
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    })?;
    relock(meta)
}

/// 用当前的主密钥重新锁一遍元数据库里还是旧主密钥锁着的（数据密钥和旧主密钥）。
pub(crate) fn relock(meta: &Meta) -> Result<(), KeyError> {
    match meta.with(|c| current_master(c))? {
        Some(current) => relock_to(meta, current, None),
        None => Ok(()),
    }
}

/// 让 `to` 成为当前的主密钥：全部数据密钥和旧的主密钥（包括原来当前的那把）改用它锁着。先全部打得开、
/// 重新锁好，再在一个事务里换过去，`note`（`param` 的一项）也在这个事务里记下。调用方拿着 [`super::Keys::change`]。
pub(crate) fn relock_to(
    meta: &Meta,
    to: KeyId,
    note: Option<(&str, String)>,
) -> Result<(), KeyError> {
    let fs = fs_bytes(meta)?;
    #[allow(clippy::type_complexity)]
    let (current, data, old): (_, Vec<(LocationId, LockedKey)>, Vec<LockedKey>) =
        meta.with(|c| {
            let mut st =
                c.prepare("SELECT DISTINCT location_id FROM data_key WHERE locked_by<>?1")?;
            let mut stale = Vec::new();
            let rows = st.query_map([to.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
            for loc in rows {
                let loc = LocationId(crate::data::to16(loc?)?);
                let keys = data_keys(c, loc)?.into_iter();
                stale.extend(keys.filter(|k| k.locked_by != to).map(|k| (loc, k)));
            }
            let mut old = old_masters(c)?;
            old.retain(|k| k.locked_by != to);
            Ok((super::current(c)?, stale, old))
        })?;
    let changed = current.is_none_or(|(id, _)| id != to);
    if !changed && data.is_empty() && old.is_empty() {
        return Ok(());
    }
    let holder = meta.master(to)?;
    let lock = |holds, id, secret: &Secret, at| {
        LockedKey::lock(fs, holds, (id, secret, at), (to, &holder))
    };
    let again = |holds, k: &LockedKey| -> Result<LockedKey, KeyError> {
        let secret = k
            .open(fs, holds, &meta.master(k.locked_by)?)
            .map_err(|_| KeyError::Damaged(format!("锁着的密钥（编号 {}）坏了", k.id.short())))?;
        Ok(lock(holds, k.id, &secret, k.created_at_ms))
    };
    let mut new_data = Vec::new();
    for (loc, k) in &data {
        new_data.push((*loc, again(Holds::Data(*loc), k)?));
    }
    let mut new_old = Vec::new();
    for k in old.iter().filter(|k| k.id != to) {
        new_old.push(again(Holds::Master, k)?);
    }
    if let Some((id, at)) = current.filter(|_| changed) {
        new_old.push(lock(Holds::Master, id, &meta.master(id)?, at));
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        for (loc, k) in &new_data {
            put_data_key(&tx, *loc, k)?;
        }
        for k in &new_old {
            put_old_master(&tx, k)?;
        }
        if changed {
            put_current_master(&tx, to, now_ms())?;
        }
        if let Some((key, value)) = &note {
            tx.execute(
                "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(())
    })?;
    Ok(())
}

/// 让存储位置上的密钥文件和元数据库一致（调用方占着这个存储位置的密钥，见 [`super::Turn`]）：不一样就写一个新的，读回来认证通过、每把都打得开，再删旧的。
/// `write_key` 是文件里要写的“现在写入用的”，`None` 是照元数据库的。返回新的序号；已经一致时不写，
/// 返回现在的。不需要密钥文件了（不加密，也没有旧密钥）时删掉它，返回 0。
pub(crate) fn bring_up_to_date(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
    write_key_to_be: Option<KeyId>,
) -> Result<u64, KeyError> {
    let fs = fs_bytes(meta)?;
    let storage = |what: &str, e: StorageError| match e {
        StorageError::Unsupported => {
            KeyError::Other("它的驱动没有快照区，没有地方放打开它要用的密钥，不能加密".into())
        }
        e => KeyError::Other(format!("{what}：{e}")),
    };
    let names = store
        .list_snapshots()
        .map_err(|e| storage("读不出它的快照区", e))?;
    let files = ours(&names, fs, loc);
    let Some(master_id) = meta.with(|c| current_master(c))? else {
        return Ok(0);
    };
    let master = meta.master(master_id)?;
    let mut wanted = meta.with(|c| {
        Ok(KeyFile {
            fs,
            location: loc,
            seq: 0,
            master: master_id,
            write_key: match write_key_to_be {
                Some(k) => k,
                None => write_key(c, loc)?,
            },
            data_keys: data_keys(c, loc)?,
            old_masters: old_masters(c)?,
        })
    })?;
    let drop_older = |keep: Option<&str>| {
        for (_, n) in &files {
            if Some(n.as_str()) != keep {
                let _ = store.delete_snapshot(n);
            }
        }
    };
    let record = |seq: u64, master: Option<KeyId>| {
        meta.with(|c| {
            c.execute(
                "UPDATE location SET key_file_seq=?2, key_file_master=?3 WHERE location_id=?1",
                params![loc.0.as_slice(), seq as i64, master.map(|m| m.0.to_vec())],
            )?;
            Ok(())
        })
    };
    if wanted.data_keys.is_empty() && wanted.write_key.is_plain() {
        // 先记再删：删到一半停下，下次还会来删。
        drop_older(None);
        let seen: i64 = meta.with(|c| {
            Ok(c.query_row(
                "SELECT key_file_seq FROM location WHERE location_id=?1",
                [loc.0.as_slice()],
                |r| r.get(0),
            )?)
        })?;
        // 序号留着：以后再启用时接着往下排。
        record(seen as u64, None)?;
        return Ok(0);
    }
    let good = |name: &str, file: &KeyFile| -> bool {
        let Ok((back, proof)) = read_small(store, name)
            .map_err(|e| e.to_string())
            .and_then(|b| KeyFile::decode(&b))
        else {
            return false;
        };
        back.same_keys(file)
            && proof.holds(&master)
            && back
                .data_keys
                .iter()
                .all(|k| k.open(fs, Holds::Data(loc), &master).is_ok())
    };
    if let Some((seq, n)) = files.first()
        && good(n, &wanted)
    {
        drop_older(Some(n));
        record(*seq, Some(master_id))?;
        return Ok(*seq);
    }
    let seen: i64 = meta.with(|c| {
        Ok(c.query_row(
            "SELECT key_file_seq FROM location WHERE location_id=?1",
            [loc.0.as_slice()],
            |r| r.get(0),
        )?)
    })?;
    let seq = files.first().map_or(0, |(s, _)| *s).max(seen as u64) + 1;
    wanted.seq = seq;
    let n = name(fs, loc, seq);
    let bytes = wanted.encode(&master);
    store
        .put_snapshot(&n, &mut bytes.as_slice(), bytes.len() as u64)
        .map_err(|e| storage("密钥文件写不进去", e))?;
    if !good(&n, &wanted) {
        let _ = store.delete_snapshot(&n);
        return Err(KeyError::Other(
            "密钥文件写进去之后读回来不对，没有用它".into(),
        ));
    }
    drop_older(Some(&n));
    record(seq, Some(master_id))?;
    Ok(seq)
}

/// 各把主密钥还被哪些存储位置的密钥文件用着（[`bring_up_to_date`] 记下的）。
pub(crate) fn locations_behind(
    c: &rusqlite::Connection,
    current: KeyId,
) -> Result<Vec<LocationId>, DataError> {
    let mut st = c.prepare(
        "SELECT location_id FROM location l
         WHERE EXISTS (SELECT 1 FROM data_key d WHERE d.location_id = l.location_id)
           AND key_file_master IS NOT ?1
         ORDER BY created_at, name",
    )?;
    let rows = st.query_map([current.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(LocationId(crate::data::to16(r?)?));
    }
    Ok(out)
}
