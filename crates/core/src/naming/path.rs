//! 按路径字符串查找：命令行和网页界面共用。

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, params};

use super::{Ctx, Fs, FsError, Ino, Kind, ROOT};
use crate::data::BlobId;
use crate::meta::Meta;

/// 路径用不了：哪条路径，为什么。
#[derive(Debug, PartialEq, Eq)]
pub struct PathError {
    pub path: String,
    pub why: FsError,
}

impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}：{}", self.path, self.why)
    }
}

impl From<PathError> for String {
    fn from(e: PathError) -> Self {
        e.to_string()
    }
}

fn at(path: &str) -> impl Fn(FsError) -> PathError {
    move |why| PathError {
        path: path.into(),
        why,
    }
}

fn wrong(path: &str, why: &str) -> PathError {
    at(path)(FsError::Rejected(why.into()))
}

pub fn split(path: &str) -> Result<(&str, &str), PathError> {
    let trimmed = path.trim_end_matches('/');
    let (dir, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
    if name.is_empty() {
        return Err(wrong(path, "路径没有名字"));
    }
    Ok((if dir.is_empty() { "/" } else { dir }, name))
}

/// 解析路径（必须以 / 开头），最后一级不跟随符号链接。
pub fn resolve(fs: &Fs, ctx: &Ctx, path: &str) -> Result<Ino, PathError> {
    if !path.starts_with('/') {
        return Err(wrong(path, "路径要以 / 开头"));
    }
    let mut cur = ROOT;
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        let mut attr = fs.lookup(ctx, cur, part).map_err(at(path))?;
        // 中间各级的符号链接：只处理指向绝对路径的，最多跟随 8 次。
        let mut hops = 0;
        while attr.kind == Kind::Symlink && i + 1 < parts.len() {
            hops += 1;
            if hops > 8 {
                return Err(wrong(path, "符号链接层数过多"));
            }
            let target = fs.readlink(attr.ino).map_err(at(path))?;
            let ino = resolve(fs, ctx, &target)?;
            attr = fs.getattr(ino).map_err(at(path))?;
        }
        cur = attr.ino;
    }
    Ok(cur)
}

pub fn parent_of(fs: &Fs, ctx: &Ctx, path: &str) -> Result<(Ino, String), PathError> {
    let (dir, name) = split(path)?;
    Ok((resolve(fs, ctx, dir)?, name.to_string()))
}

/// 引用一个 blob 的文件：其中一条路径，以及一共有几条路径指向它（有硬链接时多于一条）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobFiles {
    pub path: String,
    pub count: usize,
}

/// 一批 blob 各自是哪个文件的内容。只读。没有路径指向的 blob（文件已经删除、只是还开着）
/// 不在结果里。
///
/// inode 表没有按 blob 的索引（有了会拖慢每一次建文件），这里每 500 个 blob 扫一遍 inode 表：
/// 给列表里有限的几项用，不要拿它查大批的 blob。
///
/// 只要元数据库，不要打开文件系统：常驻进程在运行时，别的进程也可以拿它来查。
pub fn files_of_blobs(
    meta: &Meta,
    blobs: &[BlobId],
) -> Result<HashMap<BlobId, BlobFiles>, FsError> {
    let wanted: Vec<BlobId> = blobs
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let found = |c: &Connection| -> Result<HashMap<BlobId, BlobFiles>, FsError> {
        let mut out: HashMap<BlobId, BlobFiles> = HashMap::new();
        for chunk in wanted.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(",");
            let mut stmt = c.prepare(&format!(
                "SELECT ino, blob_id FROM inode WHERE blob_id IN ({marks}) ORDER BY ino"
            ))?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(chunk.iter().map(|b| b.0.to_vec())),
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )?;
            for row in rows {
                let (ino, blob) = row?;
                let blob = BlobId(
                    blob.try_into()
                        .map_err(|_| FsError::Meta("blob id 长度不对".into()))?,
                );
                let mut links = c.prepare_cached(
                    "SELECT parent, name FROM dentry WHERE ino=?1 ORDER BY parent, name",
                )?;
                let links = links
                    .query_map(params![ino], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let Some((parent, name)) = links.first() else {
                    continue;
                };
                let Some(path) = path_to(c, *parent as Ino, name)? else {
                    continue;
                };
                let entry = out.entry(blob).or_insert(BlobFiles { path, count: 0 });
                entry.count += links.len();
            }
        }
        Ok(out)
    };
    meta.with(|c| Ok(found(c))).map_err(FsError::from)?
}

/// 目录 `parent` 里名为 `name` 的那一项的完整路径；往上走不到根目录时没有。
pub(crate) fn path_to(c: &Connection, parent: Ino, name: &str) -> Result<Option<String>, FsError> {
    let mut parts = vec![name.to_string()];
    let mut cur = parent;
    while cur != ROOT {
        // 目录只有一个名字。层数设上限，元数据里万一成了环也不会一直转。
        let up: Option<(i64, String)> = c
            .prepare_cached("SELECT parent, name FROM dentry WHERE ino=?1 LIMIT 1")?
            .query_row(params![cur as i64], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((up, name)) = up else {
            return Ok(None);
        };
        if parts.len() >= 4096 {
            return Ok(None);
        }
        parts.push(name);
        cur = up as Ino;
    }
    parts.reverse();
    Ok(Some(format!("/{}", parts.join("/"))))
}
