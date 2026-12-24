//! 这台机器上放主密钥的文件：每个文件系统一个，在本机配置目录的 `keys` 里，只有本人能读写。
//!
//! 内容是 JSON。每把主密钥带着编号、算法、用什么锁着（`locked_by`，现在总是 `null`：没有锁，以后可以
//! 加本机密码）、有没有确认过备份。改动都是读出来、改、写进临时文件、落盘、改名，再读回来核对；读不懂的
//! 文件只报告，不覆盖。

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::cipher::{ALGORITHM, KeyId, Secret};
use crate::util::{hex, random16};

const FORMAT: u64 = 1;

/// 文件里的一把主密钥。
#[derive(Clone, Debug)]
pub(crate) struct StoredMaster {
    pub id: KeyId,
    pub secret: Secret,
    pub created_at_ms: u64,
    /// 用户确认过备份存好了（或者就是从备份输入的）。
    pub confirmed: bool,
}

/// 一个文件系统的主密钥文件。
#[derive(Clone, Debug)]
pub(crate) struct MasterStore {
    path: PathBuf,
    fs_id: String,
}

/// 拿着它的时候别的进程不能改这个文件。
struct Locked(#[allow(dead_code)] std::fs::File);

impl MasterStore {
    pub fn new(dir: &Path, fs_id: &str) -> Self {
        Self {
            path: dir.join(format!("{fs_id}.json")),
            fs_id: fs_id.to_string(),
        }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn at(&self, e: impl std::fmt::Display) -> String {
        format!("放主密钥的文件 {}：{e}", self.path.display())
    }

    /// 读出全部；还没有文件时是空的。
    pub fn load(&self) -> Result<Vec<StoredMaster>, String> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => Zeroizing::new(t),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(self.at(format!("读不了：{e}"))),
        };
        self.parse(&text)
            .map_err(|e| self.at(format!("看不懂（{e}）；没有改动它")))
    }

    fn parse(&self, text: &str) -> Result<Vec<StoredMaster>, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| {
            // serde_json 的说明只有位置，没有内容。
            format!("第 {} 行不是有效的 JSON", e.line())
        })?;
        if v["format"].as_u64() != Some(FORMAT) {
            return Err("格式版本不认识，可能是更新的版本写的".into());
        }
        if v["filesystem"].as_str() != Some(&self.fs_id) {
            return Err("它是别的文件系统的".into());
        }
        let keys = v["keys"].as_array().ok_or("没有 keys")?;
        keys.iter()
            .map(|k| {
                if k["algorithm"].as_str() != Some(ALGORITHM) {
                    return Err("有不认识的算法".to_string());
                }
                if !k["locked_by"].is_null() {
                    return Err("有锁着的主密钥，这个版本的程序打不开".into());
                }
                let secret = k["secret"]
                    .as_str()
                    .and_then(unhex32)
                    .ok_or("有一把主密钥的写法不对")?;
                let id = k["id"].as_str().and_then(KeyId::parse);
                if id != Some(secret.master_id()) {
                    return Err("有一把主密钥和它的编号对不上，文件可能坏了".into());
                }
                let (created_at_ms, confirmed) = k["created_at_ms"]
                    .as_u64()
                    .zip(k["confirmed"].as_bool())
                    .ok_or("有一把主密钥没有写什么时候做的、备份过没有")?;
                Ok(StoredMaster {
                    id: secret.master_id(),
                    secret,
                    created_at_ms,
                    confirmed,
                })
            })
            .collect()
    }

    fn format(&self, keys: &[StoredMaster]) -> Zeroizing<String> {
        // 密钥那一栏自己拼进去，免得在 JSON 的中间结果里多留几份。
        let lines: Vec<Zeroizing<String>> = keys
            .iter()
            .map(|k| {
                Zeroizing::new(format!(
                    "    {{\"id\": \"{}\", \"algorithm\": \"{ALGORITHM}\", \"created_at_ms\": {}, \
                     \"confirmed\": {}, \"locked_by\": null, \"secret\": \"{}\"}}",
                    k.id,
                    k.created_at_ms,
                    k.confirmed,
                    Zeroizing::new(hex(&k.secret.0)).as_str()
                ))
            })
            .collect();
        let mut out = Zeroizing::new(format!(
            "{{\n  \"about\": {},\n  \"format\": {FORMAT},\n  \"filesystem\": {},\n  \"keys\": [\n",
            json!(
                "FileStore 的主密钥。拿到它就能打开加密的存储位置；丢了它又没有备份，加密的数据谁也打不开。不要删"
            ),
            json!(self.fs_id)
        ));
        for (i, l) in lines.iter().enumerate() {
            out.push_str(l);
            out.push_str(if i + 1 < lines.len() { ",\n" } else { "\n" });
        }
        out.push_str("  ]\n}\n");
        out
    }

    fn lock(&self) -> Result<Locked, String> {
        let dir = self.path.parent().expect("路径里有目录");
        create_private_dir(dir).map_err(|e| self.at(format!("建不了目录：{e}")))?;
        let f = private(self.path.with_extension("lock"), false)
            .map_err(|e| self.at(format!("上不了锁：{e}")))?;
        match f.lock() {
            // 不支持锁的文件系统上照样能用：同时改它的只会是用户自己开的两个程序。
            Err(e) if e.kind() != io::ErrorKind::Unsupported => {
                return Err(self.at(format!("上不了锁：{e}")));
            }
            _ => {}
        }
        Ok(Locked(f))
    }

    /// 读出来、改、写回去；返回时已经落盘，并且读回来一样。
    pub fn update<T>(
        &self,
        change: impl FnOnce(&mut Vec<StoredMaster>) -> T,
    ) -> Result<(T, Vec<StoredMaster>), String> {
        let _lock = self.lock()?;
        let mut keys = self.load()?;
        let out = change(&mut keys);
        let text = self.format(&keys);
        let dir = self.path.parent().expect("路径里有目录");
        let tmp = dir.join(format!("{}.tmp-{}", self.fs_id, hex(&random16())));
        let written = (|| {
            let mut f = private(tmp.clone(), true)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &self.path)?;
            crate::storage::local::sync_dir(dir)?;
            // 目录是刚建的时，它自己的名字也要落盘。
            match dir.parent() {
                Some(up) => crate::storage::local::sync_dir(up),
                None => Ok(()),
            }
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(self.at(format!("写不进去：{e}")));
        }
        let back = self.load()?;
        let same = back.len() == keys.len()
            && back
                .iter()
                .zip(&keys)
                .all(|(a, b)| a.id == b.id && a.confirmed == b.confirmed);
        if !same {
            return Err(self.at("写进去之后读回来不一样"));
        }
        Ok((out, back))
    }
}

fn unhex32(s: &str) -> Option<Secret> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = Secret([0; 32]);
    for (i, b) in out.0.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// 打开（没有就新建）一个只有本人能读写的文件；`new` 时一定是新建的。
fn private(path: PathBuf, new: bool) -> io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true);
    if new {
        o.create_new(true);
    } else {
        o.create(true).truncate(false);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

/// 建目录（连同上面缺的），新建的每一个的名字也落盘。
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let missing: Vec<&Path> = dir
        .ancestors()
        .take_while(|p| !p.as_os_str().is_empty() && !p.exists())
        .collect();
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)?;
    for d in missing {
        let up = d.parent().filter(|p| !p.as_os_str().is_empty());
        crate::storage::local::sync_dir(up.unwrap_or(Path::new(".")))?;
    }
    Ok(())
}

/// 把要给用户存起来的内容写成一个新文件，只有本人能读写；已经有的不覆盖。
pub fn write_private_file(path: &Path, text: &str) -> Result<(), String> {
    let at = |e: io::Error| match e.kind() {
        io::ErrorKind::AlreadyExists => format!("{} 已存在，不覆盖", path.display()),
        _ => format!("{}：{e}", path.display()),
    };
    let mut f = private(path.to_path_buf(), true).map_err(at)?;
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(at)?;
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    crate::storage::local::sync_dir(dir.unwrap_or(Path::new("."))).map_err(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn master() -> StoredMaster {
        let secret = Secret::random();
        StoredMaster {
            id: secret.master_id(),
            secret,
            created_at_ms: 5,
            confirmed: false,
        }
    }

    #[test]
    fn keys_survive_and_only_the_owner_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = MasterStore::new(&dir.path().join("config/keys"), "ab");
        assert!(store.load().unwrap().is_empty());
        let (a, b) = (master(), master());
        store.update(|k| k.push(a.clone())).unwrap();
        store
            .update(|k| {
                k[0].confirmed = true;
                k.push(b.clone());
            })
            .unwrap();
        let back = store.load().unwrap();
        assert_eq!((back[0].id, back[1].id), (a.id, b.id));
        assert_eq!(back[0].secret.0, a.secret.0);
        assert!(back[0].confirmed && !back[1].confirmed);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(store.path()), 0o600);
            assert_eq!(mode(store.path().parent().unwrap()), 0o700);
        }
        // 只留下它自己和锁文件。
        let left = std::fs::read_dir(store.path().parent().unwrap()).unwrap();
        assert_eq!(left.count(), 2);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_reported_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let store = MasterStore::new(dir.path(), "ab");
        let good = {
            store.update(|k| k.push(master())).unwrap();
            std::fs::read_to_string(store.path()).unwrap()
        };
        let secret = store.load().unwrap()[0].secret.clone();
        let hex = hex(&secret.0);
        let flipped = if hex.starts_with('0') { "1" } else { "0" };
        for bad in [
            "not json".to_string(),
            good.replace("\"format\": 1", "\"format\": 2"),
            good.replace("\"ab\"", "\"cd\""),
            good.replace(ALGORITHM, "rot13"),
            good.replace("\"locked_by\": null", "\"locked_by\": \"password\""),
            good.replace(&hex, &format!("{flipped}{}", &hex[1..])),
            good[..good.len() / 2].to_string(),
        ] {
            std::fs::write(store.path(), &bad).unwrap();
            let e = store.load().unwrap_err();
            assert!(!e.contains(&hex[1..]), "说明里不能有密钥：{e}");
            assert!(store.update(|k| k.push(master())).is_err());
            assert_eq!(std::fs::read_to_string(store.path()).unwrap(), bad);
        }
    }

    #[test]
    fn a_backup_file_is_private_and_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("key.txt");
        write_private_file(&p, "one").unwrap();
        assert!(
            write_private_file(&p, "two")
                .unwrap_err()
                .contains("已存在")
        );
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "one");
    }
}
