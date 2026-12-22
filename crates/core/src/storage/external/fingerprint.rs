//! 驱动目录的指纹：目录里全部文件的相对路径、是否可执行和内容一起算出的 SHA-256。

use std::collections::BTreeMap;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::util::hex;

/// 一个驱动目录最多多少个文件、多少字节：多半是放错了东西，不去读它。
const MAX_FILES: usize = 5000;
const MAX_BYTES: u64 = 1 << 30;

/// 目录里的一个文件，和不读内容就看得到的部分。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// 相对路径，用 `/` 分隔。
    path: String,
    executable: bool,
    len: u64,
    /// 修改的时间；Unix 上还有状态改变的时间，改了内容又把修改时间改回去也看得出来。
    changed: (Option<std::time::SystemTime>, i64, i64),
}

/// 一个驱动目录的指纹，和算它时每个文件的：变了时说得出变的是哪个。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Print {
    pub hash: String,
    /// 相对路径，和是否可执行（`x` 或 `-`）加内容的 SHA-256。
    pub files: BTreeMap<String, String>,
}

/// 从 `then` 到 `now` 变了什么，给人看的。
pub fn difference(then: &BTreeMap<String, String>, now: &BTreeMap<String, String>) -> String {
    let some = |what: &str, names: Vec<&String>| {
        let shown: Vec<_> = names.iter().take(3).map(|n| n.as_str()).collect();
        let more = if names.len() > 3 {
            format!("等 {} 个文件", names.len())
        } else {
            String::new()
        };
        (!names.is_empty()).then(|| format!("{what} {}{more}", shown.join("、")))
    };
    let without = |a: &BTreeMap<String, String>, b: &BTreeMap<String, String>| {
        a.keys().filter(|k| !b.contains_key(*k)).cloned().collect()
    };
    let (added, removed): (Vec<_>, Vec<_>) = (without(now, then), without(then, now));
    let changed = then
        .iter()
        .filter(|(k, v)| now.get(*k).is_some_and(|n| n != *v));
    let parts = [
        some("改了", changed.map(|(k, _)| k).collect()),
        some("多了", added.iter().collect()),
        some("少了", removed.iter().collect()),
    ];
    parts.into_iter().flatten().collect::<Vec<_>>().join("，")
}

/// 列出目录里的全部文件，按路径排好。不能用作驱动目录的说明原因。
pub fn scan(dir: &Path) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    let mut left = vec![(dir.to_path_buf(), String::new())];
    let mut bytes = 0u64;
    while let Some((d, prefix)) = left.pop() {
        let fail = |e: std::io::Error| format!("读不了 {}：{e}", d.display());
        writable_by_anyone(&d, &std::fs::metadata(&d).map_err(fail)?)?;
        for e in std::fs::read_dir(&d).map_err(fail)? {
            let e = e.map_err(fail)?;
            let path = e.path();
            let name = e
                .file_name()
                .into_string()
                .map_err(|_| format!("文件名不是有效的 UTF-8：{}", path.display()))?;
            let rel = format!("{prefix}{name}");
            let link = e.file_type().map_err(fail)?.is_symlink();
            let meta = std::fs::metadata(&path).map_err(fail)?;
            if meta.is_dir() {
                if link {
                    return Err(format!("{rel} 是指向目录的符号链接，驱动目录里不能有"));
                }
                left.push((path, format!("{rel}/")));
                continue;
            }
            if !meta.is_file() {
                return Err(format!("{rel} 不是普通文件，驱动目录里不能有"));
            }
            writable_by_anyone(&path, &meta)?;
            bytes = bytes.saturating_add(meta.len());
            out.push(entry(rel, &meta));
            if out.len() > MAX_FILES || bytes > MAX_BYTES {
                return Err("文件太多或太大，不像是一个驱动".into());
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

#[cfg(unix)]
fn entry(path: String, meta: &std::fs::Metadata) -> Entry {
    use std::os::unix::fs::MetadataExt;
    Entry {
        path,
        executable: meta.mode() & 0o111 != 0,
        len: meta.len(),
        changed: (meta.modified().ok(), meta.ctime(), meta.ctime_nsec()),
    }
}

#[cfg(not(unix))]
fn entry(path: String, meta: &std::fs::Metadata) -> Entry {
    Entry {
        path,
        executable: false,
        len: meta.len(),
        changed: (meta.modified().ok(), 0, 0),
    }
}

/// 任何人都能改的程序不能运行：启用的是谁写的就说不清了。
#[cfg(unix)]
fn writable_by_anyone(path: &Path, meta: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if meta.mode() & 0o002 != 0 {
        return Err(format!(
            "{} 任何人都能写，去掉这个权限（chmod o-w）再用",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn writable_by_anyone(_: &Path, _: &std::fs::Metadata) -> Result<(), String> {
    Ok(())
}

/// 读出全部内容，算出指纹。
pub fn compute(dir: &Path, entries: &[Entry]) -> Result<Print, String> {
    let mut h = Sha256::new();
    let mut files = BTreeMap::new();
    for e in entries {
        // 每一项都带长度：不同的分法拼不出同样的字节。
        h.update((e.path.len() as u64).to_le_bytes());
        h.update(e.path.as_bytes());
        h.update([u8::from(e.executable)]);
        let path = dir.join(&e.path);
        let mut f = std::fs::File::open(&path).map_err(|x| format!("{}：{x}", path.display()))?;
        let mut content = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            use std::io::Read;
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => content.update(&buf[..n]),
                Err(x) if x.kind() == std::io::ErrorKind::Interrupted => {}
                Err(x) => return Err(format!("{}：{x}", path.display())),
            }
        }
        let content = content.finalize();
        h.update(content);
        let kind = if e.executable { 'x' } else { '-' };
        files.insert(e.path.clone(), format!("{kind}{}", hex(&content)));
    }
    Ok(Print {
        hash: hex(&h.finalize()),
        files,
    })
}

/// 列出并算出指纹。
pub fn of(dir: &Path) -> Result<Print, String> {
    compute(dir, &scan(dir)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_change_to_the_files_changes_the_fingerprint() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a"), "1").unwrap();
        let hash = || of(d.path()).unwrap().hash;
        let (start, first) = (of(d.path()).unwrap().files, hash());
        assert_eq!(hash(), first);
        std::fs::write(d.path().join("a"), "2").unwrap();
        let second = hash();
        assert_ne!(second, first);
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(d.path().join("sub/b"), "").unwrap();
        let third = hash();
        assert_ne!(third, second);
        std::fs::rename(d.path().join("sub/b"), d.path().join("sub/c")).unwrap();
        assert_ne!(hash(), third);
        let now = of(d.path()).unwrap().files;
        assert_eq!(difference(&start, &now), "改了 a，多了 sub/c");
        assert_eq!(difference(&now, &start), "改了 a，少了 sub/c");
    }

    #[cfg(unix)]
    #[test]
    fn links_to_directories_and_files_anyone_can_write_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/tmp", d.path().join("x")).unwrap();
        assert!(of(d.path()).unwrap_err().contains("符号链接"));
        std::fs::remove_file(d.path().join("x")).unwrap();
        let f = d.path().join("run");
        std::fs::write(&f, "").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(of(d.path()).unwrap_err().contains("chmod o-w"));
    }
}
