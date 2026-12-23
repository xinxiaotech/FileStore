//! 密钥文件：加密的存储位置的快照区里放着的锁好的密钥（见加密设计的“密钥文件”）。
//!
//! 两行：第一行是 JSON，第二行是用主密钥对第一行做的认证。每次改动写一个序号更大的新文件，读回核对
//! 之后才删旧的，而且旧的里面每一把密钥都要在新的里面。打不开、认证不了的从来不删。

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::cipher::{KeyId, Secret};
use super::{
    Holds, KeyError, LockedKey, current_master, data_keys, fs_bytes, old_masters,
    put_current_master, put_data_key, put_old_master, write_key,
};
use crate::data::DataError;
use crate::data::rewrite::settled;
use crate::meta::Meta;
use crate::storage::{LocationId, ObjectStore, StorageError};
use crate::unchecked;
use crate::util::{hex, now_ms, parse_hex16};

const FORMAT: u64 = 1;
const CONTEXT: &[u8] = b"filestore key file 1\0";
/// 密钥文件最多这么大：不是我们写的东西不读进内存，也不写。
pub(crate) const MAX_SIZE: usize = 4 << 20;
/// 一个存储位置的数据密钥、一个文件系统的主密钥各最多这么多把：都留着，合起来要放得进一个密钥文件。
pub(crate) const MAX_KEYS: usize = 4000;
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
    /// 上面的副本都换成写入用的那把了。写进来是为了让序号变一次：盘换成换完之前的拷贝时看得出来，那时没有
    /// 加密的好副本才认。
    pub settled: bool,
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
                "leaked": k.leaked,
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
                leaked: k["leaked"].as_bool().unwrap_or(false),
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
            "settled": self.settled,
            "data_keys": keys_json(&self.data_keys),
            "old_master_keys": keys_json(&self.old_masters),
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
                settled: v["settled"].as_bool().unwrap_or(false),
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

/// 一个存储位置上的密钥文件看过一遍的结果。
#[derive(Default)]
struct Found {
    /// 上面有的最大的序号，没有时是 0。
    top: u64,
    /// 打开、认证了的（名字、内容），新的在前；里面的密钥元数据库都有了。
    good: Vec<(String, KeyFile)>,
}

impl Found {
    /// 序号最大的那个；它打不开时没有。
    fn newest(&self) -> Option<&KeyFile> {
        let (_, f) = self.good.first()?;
        (f.seq == self.top).then_some(f)
    }
}

/// 看一遍存储位置上的密钥文件（`names` 是快照区里的名字）：元数据库不知道的密钥不管在哪个文件里都收下；
/// 看出元数据库和这个存储位置不是同一个时候的，记下“还没有查过”。
///
/// 序号先记进元数据库再写文件，所以存储位置上最大的比记着的大，就是元数据库旧；比记着的小、没有了，就是
/// 盘旧（或者那次没有写成，多查一遍）；一样大、里面却有不认识的密钥，是另一段历史写的。
///
/// 打不开的文件一个也不动。比它新的有打得开的，写那个的时候它里面的密钥就都收下了；否则它可能有元数据库
/// 没有的密钥时返回错误：元数据库可能比它旧，或者锁着它的主密钥元数据库不认识。别的只记下来给用户看。
fn look(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
    names: &[String],
) -> Result<Found, KeyError> {
    let files = ours(names, fs_bytes(meta)?, loc);
    let (seen, unsure, known, have, gone) = meta.with(|c| {
        let mut known: Vec<KeyId> = old_masters(c)?.iter().map(|k| k.id).collect();
        known.extend(current_master(c)?);
        Ok((
            seen(c, loc)?,
            unchecked::may_differ(c, loc)?,
            known,
            data_keys(c, loc)?,
            super::gone(c)?,
        ))
    })?;
    if files.is_empty() && seen == 0 && have.is_empty() {
        return Ok(Found::default());
    }
    let mut found = Found {
        top: files.first().map_or(0, |(seq, _)| *seq),
        good: Vec::new(),
    };
    let mut unopened = Vec::new();
    for (seq, name) in &files {
        let why = match read(meta, loc, store, name) {
            Ok(f) => {
                found.good.push((name.clone(), f));
                continue;
            }
            Err(why) => why,
        };
        let stranger = matches!(&why, Unreadable::Master(id) if !known.contains(id));
        // 用户说过找不回来了：不再为它等着。
        let gone = matches!(&why, Unreadable::Master(id) if gone.contains(id));
        if found.good.is_empty() && !gone && (unsure || *seq > seen || stranger) {
            return Err(KeyError::Other(match why {
                Unreadable::Master(id) => format!(
                    "它的密钥文件 {name} 是主密钥（编号 {}）锁着的，这台机器上没有这一把，不知道里面有没有元数据库没有的密钥：先导入它的备份（key import，或者网页的“加密”页），再上线。文件没有动；确定不要它了就把它挪到别处",
                    id.short()
                ),
                Unreadable::Other(why) => format!(
                    "它的密钥文件 {name} {why}。元数据库可能比这个存储位置旧，不知道这个文件里有没有元数据库没有的密钥，所以没有接入。文件没有动；能修好就修好它再上线，确定不要它了就把它挪到别处"
                ),
            }));
        }
        unopened.push(match why {
            Unreadable::Master(id) => format!("{name} 要主密钥（编号 {}）才能打开", id.short()),
            Unreadable::Other(why) => format!("{name} {why}"),
        });
    }
    let all: Vec<&KeyFile> = found.good.iter().map(|(_, f)| f).collect();
    let stranger = |k: &LockedKey| !have.iter().any(|h| h.id == k.id);
    let doubt = found.top != seen || all.iter().any(|f| f.data_keys.iter().any(stranger));
    // 先记下再收：停在中间的话，下次看不出有过不认识的密钥。
    if doubt {
        meta.with(|c| unchecked::mark(c, loc))?;
    }
    if !all.is_empty() {
        let _one = meta.keys.change.lock().unwrap();
        for f in &all {
            merge(meta, f)?;
        }
        relock(meta)?;
    }
    let told = self::unopened(meta, loc)? == unopened;
    meta.with(|c| {
        let tx = c.transaction()?;
        let write = write_key(&tx, loc)?;
        let leaked: Vec<KeyId> = old_masters(&tx)?
            .into_iter()
            .filter(|k| k.leaked)
            .map(|k| k.id)
            .collect();
        // 泄露了的主密钥认证的，别人也写得出来：里面的密钥收下，但不照它说的写入。
        let ours = |f: &&KeyFile| !leaked.contains(&f.master);
        // 元数据库旧：现在写入用的是文件说的那把。说“不加密”的不跟：不能因为一个文件就把后面的内容写成
        // 不加密的，要停用由用户说。
        let says = |f: Option<&KeyFile>| {
            f.filter(|f| f.seq > seen && !f.write_key.is_plain())
                .map(|f| f.write_key)
        };
        let to = says(all.iter().copied().find(ours)).unwrap_or(write);
        // 泄露了的认证的说要加密，不因此就写成不加密的：先用它那把，它算泄露过的，写入之前就换掉。
        let to = match to.is_plain() {
            true => says(all.first().copied()).unwrap_or(to),
            false => to,
        };
        let keys = data_keys(&tx, loc)?;
        let done = settled(&tx, loc)?;
        let whole = found.newest().filter(ours).is_some_and(|f| {
            f.write_key == to && (f.settled || !done) && f.data_keys.len() == keys.len() && !doubt
        });
        if !whole && (doubt || !keys.is_empty()) {
            tx.execute(
                "UPDATE location SET key_id=?2, key_file_seq=?3, key_file_master=?5,
                        key_file_stale=1,
                        settled_key=CASE WHEN ?4 THEN NULL ELSE settled_key END
                 WHERE location_id=?1",
                params![
                    loc.0.as_slice(),
                    to.0.as_slice(),
                    found.top as i64,
                    doubt,
                    found.good.first().map(|(_, f)| f.master.0.to_vec())
                ],
            )?;
        }
        if !told {
            note_unopened(&tx, loc, &unopened)?;
        }
        tx.commit()?;
        Ok(())
    })?;
    Ok(found)
}

fn unopened_key(loc: LocationId) -> String {
    format!("unopened_key_files.{loc}")
}

/// 记下这个存储位置上打不开、没有动的密钥文件和原因。
pub(crate) fn note_unopened(
    c: &Connection,
    loc: LocationId,
    files: &[String],
) -> Result<(), DataError> {
    match files.is_empty() {
        true => c.execute("DELETE FROM param WHERE key=?1", [unopened_key(loc)])?,
        false => c.execute(
            "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
            [unopened_key(loc), files.join("\n")],
        )?,
    };
    Ok(())
}

/// 这个存储位置上打不开的密钥文件：每个是名字和原因。
pub(crate) fn unopened(meta: &Meta, loc: LocationId) -> Result<Vec<String>, DataError> {
    let text = meta.get_param(&unopened_key(loc))?.unwrap_or_default();
    Ok(text.lines().map(str::to_string).collect())
}

/// 接入时核对密钥：看一遍密钥文件（见 [`look`]），再确认写入用的那把打得开、已经在它上面。别的密钥打不开
/// 不妨碍接入：用着它的副本读的时候说没有密钥，不当成坏了。写入用的那把泄露过、或者跟着主密钥一起放弃了的，
/// 换一把新的。
///
/// `writes` 是接入之后会往里写。
pub(crate) fn check_in(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
    writes: bool,
) -> Result<(), KeyError> {
    let found = match store.list_snapshots() {
        Ok(names) => Some(look(meta, loc, store, &names)?),
        Err(StorageError::Unsupported) => None,
        Err(e) if meta.with(|c| unchecked::may_differ(c, loc))? => {
            return Err(KeyError::Other(format!(
                "读不出它的快照区，不知道里面有没有元数据库没有的密钥：{e}"
            )));
        }
        Err(_) => None,
    };
    let write = meta.with(|c| write_key(c, loc))?;
    if write.is_plain() {
        return Ok(());
    }
    if meta.with(|c| write_key_gone(c, loc))? {
        // 只读的不写它，读的时候也用不着；占不到的，占着它的正在换。
        let Some(_turn) = writes.then(|| meta.keys.turn(loc).ok()).flatten() else {
            return Ok(());
        };
        return crate::encryption::use_new_key(meta, loc, store).map(drop);
    }
    // 泄露过的不拿来写新的。现在换不成的（主密钥还不在）照旧接入，后台接着换。
    if writes
        && meta.with(|c| write_key_leaked(c, loc))?
        && let Ok(_turn) = meta.keys.turn(loc)
        && crate::encryption::use_new_key(meta, loc, store).is_ok()
    {
        return Ok(());
    }
    meta.data_key(loc, write).map_err(|e| match e {
        KeyError::NoMaster(_) => KeyError::Other(format!(
            "{e}。备份也找不回来了的话，用它加密的就读不出来了，可以换一把新的主密钥重新开始（key backup --new，再 key change --lost，或者网页的“加密”页）；也可以停用这个存储位置的加密再上线。没有加密的副本照样用"
        )),
        e => e,
    })?;
    let on_it = found
        .as_ref()
        .and_then(Found::newest)
        .is_some_and(|f| f.data_keys.iter().any(|k| k.id == write));
    if writes && !on_it {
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

/// 写入用的那把数据密钥是放弃了的主密钥锁着的，再也打不开。
pub(crate) fn write_key_gone(c: &Connection, loc: LocationId) -> Result<bool, DataError> {
    let sql = format!(
        "{} SELECT EXISTS (SELECT 1 FROM location l JOIN data_key d ON d.key_id=l.key_id
                           JOIN gone ON gone.id=d.locked_by WHERE l.location_id=?1)",
        super::GONE
    );
    Ok(c.query_row(&sql, [loc.0.as_slice()], |r| r.get(0))?)
}

/// 写入用的那把数据密钥泄露过。
fn write_key_leaked(c: &Connection, loc: LocationId) -> Result<bool, DataError> {
    Ok(c.query_row(
        "SELECT EXISTS (SELECT 1 FROM location l JOIN data_key d ON d.key_id=l.key_id
                        WHERE l.location_id=?1 AND d.leaked)",
        [loc.0.as_slice()],
        |r| r.get(0),
    )?)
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

/// 做新的数据密钥之前看一遍，返回快照区里现在的名字：看不了、不该写的时候说明原因。
pub(crate) fn before_new_key(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
) -> Result<Vec<String>, KeyError> {
    let names = list(store)?;
    look(meta, loc, store, &names)?;
    Ok(names)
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

/// 把密钥文件里元数据库不知道的密钥补进去。调用方拿着 [`super::Keys::change`]。
fn merge(meta: &Meta, file: &KeyFile) -> Result<(), KeyError> {
    let fs = fs_bytes(meta)?;
    let loc = file.location;
    let master = meta.master(file.master)?;
    let mut chain = std::collections::HashMap::from([(file.master, master.clone())]);
    super::open_chain(fs, &mut chain, &file.old_masters);
    let (current, masters, have) =
        meta.with(|c| Ok((current_master(c)?, old_masters(c)?, data_keys(c, loc)?)))?;
    let known = masters.iter().any(|k| k.id == file.master);
    // 文件是后来的主密钥写的（元数据库是从换之前的恢复的）：跟着换过来。已经退役的不会又成为当前的。
    let newer = !known
        && current.is_none_or(|c| c != file.master && file.old_masters.iter().any(|k| k.id == c));
    // 两边都不认识对方的当前主密钥：把文件的那把锁进元数据库，两把都留着用。
    let foreign = match current {
        Some(c) if !newer && !known && c != file.master => Some(LockedKey::lock(
            fs,
            Holds::Master,
            (file.master, &master, now_ms()),
            (c, &meta.master(c)?),
        )),
        _ => None,
    };
    // 没有的收下；有、但锁着它的主密钥没有了的，用文件里打得开的换掉。
    let dead = |k: &LockedKey| meta.master(k.locked_by).is_err();
    let dead: Vec<KeyId> = masters
        .iter()
        .chain(&have)
        .filter(|k| dead(k))
        .map(|k| k.id)
        .collect();
    // 认证它的主密钥泄露了：里面元数据库没有的密钥可能是别人做的，按泄露了的收下，接着换掉。
    let tainted = masters.iter().any(|k| k.id == file.master && k.leaked);
    let taken = |k: &LockedKey| LockedKey {
        leaked: k.leaked || tainted,
        ..k.clone()
    };
    let take = |mine: &[LockedKey], k: &LockedKey| {
        !mine.iter().any(|m| m.id == k.id)
            || dead.contains(&k.id) && chain.contains_key(&k.locked_by)
    };
    meta.with(|c| {
        let tx = c.transaction()?;
        for k in &file.old_masters {
            if take(&masters, k) && (newer || Some(k.id) != current) {
                put_old_master(&tx, &taken(k))?;
            }
        }
        if let Some(k) = &foreign {
            put_old_master(&tx, k)?;
        }
        if newer {
            put_current_master(&tx, file.master, now_ms())?;
        }
        for k in file.data_keys.iter().filter(|k| take(&have, k)) {
            put_data_key(&tx, loc, &taken(k))?;
        }
        // 泄露了的：元数据库不知道的话，接着换完。
        let mut any = tainted && file.data_keys.iter().any(|k| take(&have, k));
        let leaked = |mine: &[LockedKey], k: &&LockedKey| {
            k.leaked && !mine.iter().any(|m| m.id == k.id && m.leaked)
        };
        for k in file.old_masters.iter().filter(|k| leaked(&masters, k)) {
            tx.execute(
                "UPDATE master_key SET leaked=1 WHERE key_id=?1",
                [k.id.0.as_slice()],
            )?;
            // 元数据库那时还不知道，已经有的数据密钥就都可能是它锁过的，不管是哪个存储位置的（那时不在的，它的
            // 密钥文件说不出来）。这个文件说没有泄露的，是之后做的。
            let since: Vec<KeyId> = file
                .data_keys
                .iter()
                .filter(|k| !k.leaked)
                .map(|k| k.id)
                .collect();
            let known: Vec<KeyId> = tx
                .prepare("SELECT key_id FROM data_key")?
                .query_map([], |r| super::key_at(r, 0))?
                .collect::<Result<_, _>>()?;
            for id in known.iter().filter(|id| !since.contains(id)) {
                tx.execute(
                    "UPDATE data_key SET leaked=1 WHERE key_id=?1",
                    [id.0.as_slice()],
                )?;
            }
            any = true;
        }
        for k in file.data_keys.iter().filter(|k| leaked(&have, k)) {
            tx.execute(
                "UPDATE data_key SET leaked=1 WHERE key_id=?1",
                [k.id.0.as_slice()],
            )?;
            any = true;
        }
        if any {
            crate::encryption::begin_leak(&tx)?;
        }
        tx.commit()?;
        Ok(())
    })?;
    Ok(())
}

/// 用当前的主密钥重新锁一遍元数据库里还是旧主密钥锁着的（数据密钥和旧主密钥）。锁着它的主密钥现在没有
/// 的先不动：那个存储位置接入时从它的密钥文件换过来，或者等用户导入。
pub(crate) fn relock(meta: &Meta) -> Result<(), KeyError> {
    match meta.with(|c| current_master(c))? {
        Some(current) => relock_what(meta, current, false, |k| meta.master(k.locked_by).is_ok()),
        None => Ok(()),
    }
}

/// 让 `to` 成为当前的主密钥：全部数据密钥和旧的主密钥（包括原来当前的那把）改用它锁着。先全部打得开、
/// 重新锁好，再在一个事务里换过去。`leaked` 时现在的全部密钥也在这个事务里标成泄露了的。调用方拿着
/// [`super::Keys::change`]。
pub(crate) fn relock_to(meta: &Meta, to: KeyId, leaked: bool) -> Result<(), KeyError> {
    relock_what(meta, to, leaked, |k| meta.master(k.locked_by).is_ok())
}

fn relock_what(
    meta: &Meta,
    to: KeyId,
    leaked: bool,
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
        let master = meta.master(k.locked_by)?;
        let secret = match k.is_given_up() {
            // 找回来了。
            true => master,
            false => k.open(fs, holds, &master).map_err(|_| {
                KeyError::Damaged(format!("锁着的密钥（编号 {}）坏了", k.id.short()))
            })?,
        };
        Ok(LockedKey {
            leaked: k.leaked,
            ..lock(holds, k.id, &secret, k.created_at_ms)
        })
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
            // 它的密钥文件里还是以前锁的，写了新的才算换好。
            tx.execute(
                "UPDATE location SET key_file_master=NULL WHERE location_id=?1",
                [loc.0.as_slice()],
            )?;
        }
        for k in &new_old {
            put_old_master(&tx, k)?;
        }
        if changed {
            put_current_master(&tx, to, now_ms())?;
        }
        if leaked {
            // 没有能重新锁的，泄露了的那把也打不开。
            for table in ["data_key", "master_key"] {
                let sql = format!("UPDATE {table} SET leaked=1 WHERE locked_by=?1");
                tx.execute(&sql, [to.0.as_slice()])?;
            }
            crate::encryption::begin_leak(&tx)?;
        }
        tx.commit()?;
        Ok(())
    })?;
    Ok(())
}

/// 快照区里的全部名字：不能放密钥文件的说明原因。
pub(crate) fn list(store: &dyn ObjectStore) -> Result<Vec<String>, KeyError> {
    store.list_snapshots().map_err(|e| {
        KeyError::Other(match e {
            StorageError::Unsupported => {
                "它的驱动没有快照区，没有地方放打开它要用的密钥，不能加密".into()
            }
            e => format!("读不出它的快照区：{e}"),
        })
    })
}

/// 让存储位置上的密钥文件和元数据库一致（调用方占着这个存储位置的密钥，见 [`super::Turn`]）：先收下上面有、
/// 元数据库不知道的；不一样就写一个新的，读回来认证通过、每把都打得开，再删旧的。`write_key` 是文件里
/// 要写的“现在写入用的”，`None` 是照元数据库的。从来没有加密过的不写。
pub(crate) fn bring_up_to_date(
    meta: &Meta,
    loc: LocationId,
    store: &dyn ObjectStore,
    write_key_to_be: Option<KeyId>,
) -> Result<(), KeyError> {
    let fs = fs_bytes(meta)?;
    let names = list(store)?;
    let found = look(meta, loc, store, &names)?;
    let Some(master_id) = meta.with(|c| current_master(c))? else {
        return Ok(());
    };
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
            settled: settled(c, loc)?,
            data_keys: data_keys(c, loc)?,
            old_masters: old_masters(c)?,
        })
    })?;
    if wanted.data_keys.is_empty() {
        return Ok(());
    }
    // `written` 是写好了的那个：锁着它的主密钥，和旧的是不是都删掉了。没有写成的，下次收尾再写。
    let record = |seq: u64, written: Option<(KeyId, bool)>| {
        meta.with(|c| {
            c.execute(
                "UPDATE location SET key_file_seq=?2, key_file_stale=?4,
                        key_file_master=COALESCE(?3, key_file_master)
                 WHERE location_id=?1",
                params![
                    loc.0.as_slice(),
                    seq as i64,
                    written.map(|(m, _)| m.0.to_vec()),
                    written.is_none_or(|(_, clean)| !clean)
                ],
            )?;
            Ok(())
        })
    };
    wanted.seq = match found.newest().filter(|f| f.same_keys(&wanted)) {
        Some(f) => f.seq,
        None => {
            let master = meta.master(master_id)?;
            let seq = found.top.max(meta.with(|c| seen(c, loc))?) + 1;
            wanted.seq = seq;
            let n = name(fs, loc, seq);
            let bytes = wanted.encode(&master);
            if bytes.len() > MAX_SIZE || seq > MAX_SEQ {
                return Err(KeyError::Other(format!(
                    "它的密钥太多了（{} 把），一个密钥文件放不下，没有写；原来的文件没有动",
                    wanted.data_keys.len() + wanted.old_masters.len()
                )));
            }
            // 序号先记下再写：之后看到更大的序号，就知道是元数据库换成了旧的，不是上次写到一半。
            record(seq, None)?;
            let put = store.put_snapshot(&n, &mut bytes.as_slice(), bytes.len() as u64);
            if let Err(e) = put {
                // 确实没有写下的，序号改回去：不然看着像盘换成了旧的。
                if store.list_snapshots().is_ok_and(|now| !now.contains(&n)) {
                    record(found.top, None)?;
                }
                return Err(KeyError::Other(format!("密钥文件写不进去：{e}")));
            }
            // 锁着它的主密钥早就没有了的照样带着，那些本来就打不开。
            let opens = |f: &KeyFile| {
                let mut keys = f.data_keys.iter().filter(|k| k.locked_by == master_id);
                keys.all(|k| k.open(fs, Holds::Data(loc), &master).is_ok())
            };
            if !read(meta, loc, store, &n).is_ok_and(|f| f == wanted && opens(&f)) {
                let _ = store.delete_snapshot(&n);
                return Err(KeyError::Other(
                    "密钥文件写进去之后读回来不对，没有用它".into(),
                ));
            }
            seq
        }
    };
    // 旧的：里面每一把新的里都有，才删。
    let there = |mine: &[LockedKey], old: &[LockedKey]| {
        let same = |m: &LockedKey, k: &LockedKey| {
            m.id == k.id && (m.locked_by == master_id || m.locked_by == k.locked_by)
        };
        old.iter().all(|k| mine.iter().any(|m| same(m, k)))
    };
    let mut clean = true;
    for (n, f) in found.good.iter().filter(|(_, f)| f.seq != wanted.seq) {
        let mut masters = f.old_masters.clone();
        masters.retain(|k| k.id != master_id);
        let its_own = f.master == master_id || wanted.old_masters.iter().any(|k| k.id == f.master);
        if its_own && there(&wanted.data_keys, &f.data_keys) && there(&wanted.old_masters, &masters)
        {
            clean &= store.delete_snapshot(n).is_ok();
        }
    }
    record(wanted.seq, Some((master_id, clean)))?;
    Ok(())
}

/// 密钥还不是 `current` 锁着的存储位置：上面的密钥文件不是（或者没有），或者元数据库里有一把不是。放弃了的
/// 主密钥锁着的不算：等不到了。
pub(crate) fn locations_behind(
    c: &rusqlite::Connection,
    current: KeyId,
) -> Result<Vec<LocationId>, DataError> {
    let mut st = c.prepare(&format!(
        "{} SELECT location_id FROM location l
         WHERE EXISTS (SELECT 1 FROM data_key d WHERE d.location_id = l.location_id
                         AND (l.key_file_master IS NOT ?1
                              OR d.locked_by <> ?1 AND d.locked_by NOT IN (SELECT id FROM gone)))
         ORDER BY created_at, name",
        super::GONE
    ))?;
    let rows = st.query_map([current.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(LocationId(crate::data::to16(r?)?));
    }
    Ok(out)
}
