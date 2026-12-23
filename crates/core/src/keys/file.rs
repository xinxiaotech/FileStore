//! 密钥文件：加密的存储位置的快照区里放着的锁好的密钥（见加密设计的“密钥文件”）。
//!
//! 两行：第一行是 JSON，第二行是用主密钥对第一行做的认证。每次改动写一个序号更大的新文件，读回核对
//! 之后才删旧的。

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::cipher::{KeyId, Secret};
use super::{
    Holds, KeyError, LockedKey, current_master, data_keys, fs_bytes, old_masters,
    put_current_master, put_data_key, put_old_master, write_key,
};
use crate::data::DataError;
use crate::meta::Meta;
use crate::storage::{LocationId, ObjectStore, StorageError};
use crate::unchecked::{self, Older};
use crate::util::{hex, now_ms, parse_hex16};

const FORMAT: u64 = 1;
const CONTEXT: &[u8] = b"filestore key file 1\0";
/// 密钥文件最多这么大：不是我们写的东西不读进内存。
const MAX_SIZE: usize = 4 << 20;
/// 序号最大到这里：每次改动加一，用不完。
const MAX_SEQ: u64 = 1 << 53;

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
    /// 已经销毁的主密钥，只有编号：靠它认出还停在那一把上的旧元数据库。
    pub destroyed: Vec<KeyId>,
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
    // 名字谁都能起：大得离谱的序号不是我们写的。
    let seq = seq.parse().ok().filter(|s| *s <= MAX_SEQ)?;
    Some((fs, loc, seq))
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
            "destroyed_master_keys": self.destroyed.iter().map(KeyId::to_string).collect::<Vec<_>>(),
        })
        .to_string();
        let proof = master.seal(&[CONTEXT, body.as_bytes()].concat(), b"");
        format!("{body}\n{}\n", hex(&proof)).into_bytes()
    }

    /// 读出内容，还没有认证；读不懂的说明原因。
    pub fn decode(bytes: &[u8]) -> Result<(Self, Proof), String> {
        let bad = || "坏了，读不懂".to_string();
        let text = std::str::from_utf8(bytes).map_err(|_| bad())?;
        let mut lines = text.lines();
        let (body, proof) = lines.next().zip(lines.next()).ok_or_else(bad)?;
        let v: Value = serde_json::from_str(body).map_err(|_| bad())?;
        if v["format"].as_u64().is_some_and(|f| f > FORMAT) {
            return Err("是更新的版本的程序写的，请升级程序".into());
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
                destroyed: match &v["destroyed_master_keys"] {
                    Value::Null => Vec::new(),
                    v => v
                        .as_array()?
                        .iter()
                        .map(|k| KeyId::parse(k.as_str()?))
                        .collect::<Option<_>>()?,
                },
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

/// 一个存储位置现在的密钥文件的序号（元数据库记着的），0 是没有写过。
fn seen(c: &Connection, loc: LocationId) -> Result<u64, DataError> {
    let seq: Option<i64> = c
        .query_row(
            "SELECT key_file_seq FROM location WHERE location_id=?1",
            [loc.0.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    // 刚移除了的没有。
    Ok(seq.unwrap_or(0) as u64)
}

/// 接入时核对密钥：先把存储位置上的密钥文件里元数据库不知道的补进元数据库，再确认这个存储位置要用的
/// 每一把都打得开。打不开时不能接入：那里的副本读不懂，不是坏了。
///
/// 序号先记进元数据库再写文件，所以存储位置上有比记着的更大的序号，就是元数据库比它旧（不管是怎么换成
/// 旧的）。元数据库可能是旧的时，最新的密钥文件读不出、读不懂也不接入：里面可能有元数据库没有的密钥，
/// 不能当作没有这个文件。元数据库肯定不旧时它有全部密钥，一个坏了的文件不妨碍用，另写一个新的。
///
/// `writes` 是接入之后会往里写：写入用的密钥要先放到它上面。
pub(crate) fn check_in(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
    writes: bool,
) -> Result<(), KeyError> {
    let (encrypted, seen, mut older) = meta.with(|c| {
        Ok((
            !data_keys(c, loc)?.is_empty(),
            seen(c, loc)?,
            unchecked::database_may_be_older(c, loc)?,
        ))
    })?;
    // 读存储位置时不拿着锁：一个没有回应的不耽误别的。
    let mut found = None;
    match store.list_snapshots() {
        Ok(names) => {
            let files = ours(&names, fs_bytes(meta)?, loc);
            older |= files.first().is_some_and(|(seq, _)| *seq > seen);
            for (_, name) in &files {
                match read(meta, loc, store, name) {
                    Ok(f) => {
                        found = Some(f);
                        break;
                    }
                    Err(_) if !older => {}
                    Err(Unreadable::Master(id)) => return Err(KeyError::NoMaster(id)),
                    Err(Unreadable::Other(why)) => {
                        return Err(KeyError::Other(format!(
                            "它的密钥文件 {name} {why}。元数据库可能比这个存储位置旧，不知道这个文件里有没有元数据库没有的密钥，所以没有接入。文件没有动；能修好就修好它再上线，确定不要它了就把它挪到别处"
                        )));
                    }
                }
            }
        }
        Err(StorageError::Unsupported) => {}
        Err(e) if older => {
            return Err(KeyError::Other(format!(
                "读不出它的快照区，不知道里面有没有元数据库没有的密钥：{e}"
            )));
        }
        Err(_) => {}
    }
    if let Some(f) = &found {
        let _one = meta.keys.change.lock().unwrap();
        merge(meta, f, older)?;
    }
    let (keys, write) = meta.with(|c| Ok((data_keys(c, loc)?, write_key(c, loc)?)))?;
    for k in &keys {
        meta.unlock(loc, k)?;
    }
    let on_it = |id: KeyId| {
        let f = found.as_ref();
        f.is_some_and(|f| f.data_keys.iter().any(|k| k.id == id))
    };
    if keys.iter().all(|k| on_it(k.id)) && found.as_ref().is_none_or(|f| f.seq >= seen) {
        return Ok(());
    }
    // 上面的密钥文件不全（没有、坏了，或者整个换成了以前的拷贝）：补上，才往这里写。
    if (encrypted || found.is_some()) && !keys.is_empty() {
        meta.with(|c| crate::encryption::file_is_stale(c, Some(loc)))?;
    }
    if writes && !write.is_plain() && !on_it(write) {
        // 占不到的，占着它的正在写。
        let Ok(_turn) = meta.keys.turn(loc) else {
            return Ok(());
        };
        bring_up_to_date(meta, loc, store, None).map_err(|e| {
            KeyError::Other(format!(
                "写入用的密钥还不在它上面，也写不上去，所以没有接入：{e}。只想读的话，先把它设为只读再上线"
            ))
        })?;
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

/// 一个密钥文件用不了的原因。
enum Unreadable {
    /// 没有认证它的主密钥。
    Master(KeyId),
    /// 接在“这个文件”后面的说明。
    Other(String),
}

/// 读一个密钥文件，认证通过才算数。
fn read(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
    name: &str,
) -> Result<KeyFile, Unreadable> {
    let other = |e: &dyn std::fmt::Display| Unreadable::Other(e.to_string());
    let bytes = read_small(store, name).map_err(|e| other(&format!("读不出来（{e}）")))?;
    let (file, proof) = KeyFile::decode(&bytes).map_err(|e| other(&e))?;
    let fs = fs_bytes(meta).map_err(|e| other(&e))?;
    if Some((file.fs, file.location, file.seq)) != parse_name(name)
        || (file.fs, file.location) != (fs, loc)
    {
        return Err(other(&"里面写的和名字对不上"));
    }
    match meta.master(file.master) {
        Ok(m) if proof.holds(&m) => Ok(file),
        Ok(_) => Err(other(&"认证不对，改过或者坏了")),
        Err(KeyError::NoMaster(id)) => Err(Unreadable::Master(id)),
        Err(e) => Err(other(&e)),
    }
}

/// 把密钥文件里元数据库不知道的补进去；`older` 是元数据库可能比它旧。
fn merge(meta: &Meta, file: &KeyFile, older: bool) -> Result<(), KeyError> {
    let fs = fs_bytes(meta)?;
    let loc = file.location;
    // 文件里的旧主密钥先打开：下面可能要用它们打开别的。
    let master = meta.master(file.master)?;
    let mut chain = std::collections::HashMap::from([(file.master, master.clone())]);
    super::open_chain(fs, &mut chain, &file.old_masters);
    let (current, masters, have, seen) = meta.with(|c| {
        Ok((
            current_master(c)?,
            old_masters(c)?,
            data_keys(c, loc)?,
            seen(c, loc)?,
        ))
    })?;
    let mut destroyed = crate::encryption::destroyed_masters(meta)?;
    destroyed.extend(&file.destroyed);
    // 文件是后来的主密钥写的（元数据库是从换之前的恢复的）：跟着换过来。它说已经销毁的那把不在这台机器
    // 上也一样：文件里的密钥都由后来的锁着。
    let newer = current.is_none_or(|c| {
        c != file.master
            && (file.old_masters.iter().any(|k| k.id == c) || file.destroyed.contains(&c))
    });
    let known = |id: KeyId| masters.iter().any(|k| k.id == id);
    // 两边都不认识对方的当前主密钥：把文件的那把锁进元数据库，两把都留着用。
    let foreign = match current {
        Some(c) if !newer && c != file.master => {
            if known(file.master) || destroyed.contains(&file.master) {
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
    let opens = |k: &LockedKey| meta.master(k.locked_by).is_ok();
    // 元数据库里有、但锁着它的主密钥已经没有了的：文件里有同一把时用文件的；文件比元数据库新、也没有
    // 它，就是早就换掉销毁了，说用着它的副本其实用着后来的。
    let locked_out: Vec<KeyId> = have.iter().filter(|k| !opens(k)).map(|k| k.id).collect();
    let in_file = |id: &KeyId| file.data_keys.iter().any(|k| k.id == *id);
    let gone: Vec<KeyId> = match file.seq > seen {
        true => locked_out.iter().filter(|k| !in_file(k)).copied().collect(),
        false => Vec::new(),
    };
    let new: Vec<&LockedKey> = file
        .data_keys
        .iter()
        .filter(|k| !have.iter().any(|h| h.id == k.id))
        // 文件就是元数据库记着的那个、元数据库又不旧：是它刚销毁、还没来得及从文件里去掉的。
        .filter(|_| older || file.seq != seen)
        .collect();
    let locked_out_masters: Vec<KeyId> =
        masters.iter().filter(|k| !opens(k)).map(|k| k.id).collect();
    meta.with(|c| {
        let tx = c.transaction()?;
        for k in &file.old_masters {
            if (!known(k.id) || locked_out_masters.contains(&k.id))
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
        for id in &destroyed {
            if *id != file.master {
                tx.execute("DELETE FROM master_key WHERE key_id=?1", [id.0.as_slice()])?;
            }
        }
        crate::encryption::put_destroyed_masters(&tx, &destroyed)?;
        if let Some(k) = &foreign {
            put_old_master(&tx, k)?;
        }
        for k in file.data_keys.iter().filter(|k| locked_out.contains(&k.id)) {
            put_data_key(&tx, loc, k)?;
        }
        for k in &new {
            put_data_key(&tx, loc, k)?;
        }
        // 比元数据库记着的新：那时写入用的就是它说的那把。说“不加密”的不跟：不能因为一个文件就把后面
        // 的内容写成不加密的，要停用由用户说。
        if file.seq > seen {
            let to = if file.write_key.is_plain() {
                write_key(&tx, loc)?
            } else {
                file.write_key
            };
            tx.execute(
                "UPDATE location SET key_id=?2, key_file_seq=?3, key_file_master=?4, settled_key=NULL
                 WHERE location_id=?1",
                params![
                    loc.0.as_slice(),
                    to.0.as_slice(),
                    file.seq as i64,
                    file.master.0.as_slice()
                ],
            )?;
            for k in &gone {
                tx.execute(
                    "UPDATE replica SET key_id=?3 WHERE location_id=?1 AND key_id=?2",
                    params![loc.0.as_slice(), k.0.as_slice(), to.0.as_slice()],
                )?;
                tx.execute(
                    "DELETE FROM gc_queue WHERE location_id=?1 AND key_id=?2",
                    params![loc.0.as_slice(), k.0.as_slice()],
                )?;
                tx.execute("DELETE FROM data_key WHERE key_id=?1", [k.0.as_slice()])?;
            }
        }
        // 副本记录说不准了：读过一遍之前，这里的密钥、文件都不销毁。
        let doubt = match file.seq {
            s if s > seen => Some(Older::Database),
            s if s < seen && !new.is_empty() => Some(Older::Location),
            _ if !new.is_empty() => Some(Older::Database),
            _ => None,
        };
        if let Some(older) = doubt
            && !unchecked::unread(&tx, loc)?
        {
            unchecked::mark(&tx, loc, older)?;
        }
        tx.commit()?;
        Ok(())
    })?;
    relock(meta)
}

/// 用当前的主密钥重新锁一遍元数据库里还是旧主密钥锁着的（数据密钥和旧主密钥）。锁着它的主密钥现在没有
/// 的先不动：那个存储位置接入时从它的密钥文件换过来，或者等用户导入。
pub(crate) fn relock(meta: &Meta) -> Result<(), KeyError> {
    match meta.with(|c| current_master(c))? {
        Some(current) => relock_what(meta, current, None, |k| meta.master(k.locked_by).is_ok()),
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
    relock_what(meta, to, note, |_| true)
}

fn relock_what(
    meta: &Meta,
    to: KeyId,
    note: Option<(&str, String)>,
    only: impl Fn(&LockedKey) -> bool,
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
    let (mut data, mut old) = (data, old);
    data.retain(|(_, k)| only(k));
    old.retain(|k| only(k));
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
            destroyed: Vec::new(),
        })
    })?;
    let destroyed = crate::encryption::destroyed_masters(meta)?;
    wanted.destroyed = destroyed.iter().copied().collect();
    // 还没有查过这个存储位置时一个也不删。读不懂、认证不了的从来不删，留在新的旁边；由已经销毁的主密钥
    // 认证的除外：里面的都是那一把锁着的，谁也打不开了。返回要删的都删掉了没有。
    let held =
        meta.with(|c| Ok(unchecked::of(c, loc)?.is_some() || crate::recovery::on_hold(c)?))?;
    let drop_older = |keep: Option<&str>| -> bool {
        if held {
            return true;
        }
        let mut clean = true;
        for (_, n) in files.iter().filter(|(_, n)| Some(n.as_str()) != keep) {
            let ours = match read(meta, loc, store, n) {
                Ok(_) => true,
                Err(Unreadable::Master(id)) => destroyed.contains(&id),
                Err(Unreadable::Other(_)) => false,
            };
            clean &= !ours || store.delete_snapshot(n).is_ok();
        }
        clean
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
        // 序号留着：以后再启用时接着往下排。没有删干净的，下次还会来删。
        if drop_older(None) {
            record(meta.with(|c| seen(c, loc))?, None)?;
        }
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
        let clean = drop_older(Some(n));
        record(*seq, Some(if clean { master_id } else { KeyId::PLAIN }))?;
        return Ok(*seq);
    }
    let last = meta.with(|c| seen(c, loc))?;
    let seq = files.first().map_or(0, |(s, _)| *s).max(last) + 1;
    // 序号先记下再写：之后看到更大的序号，就知道是元数据库换成了旧的，不是上次写到一半。
    record(seq, Some(KeyId::PLAIN))?;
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
    let clean = drop_older(Some(&n));
    record(seq, Some(if clean { master_id } else { KeyId::PLAIN }))?;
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
