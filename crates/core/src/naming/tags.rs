//! 文件标签：打在 inode 上的 `键=值`，每个键一个值，带来源。硬链接的各条路径看到的是同一组
//! 标签，标签随 inode 删除。普通文件的标签变了，通知数据层重新规划它的 blob。

use rusqlite::{Connection, OptionalExtension, params};

use super::rules::RuleId;
use super::{Ctx, Fs, FsError, Ino, Kind, READ_MASK, WRITE_MASK, XattrFlag, allowed, require};
use crate::clock::Timestamp;
use crate::policy_store::{check_tag_key, check_tag_value};

/// 标签是从哪里写入的。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// 经挂载（扩展属性）。
    Mount,
    /// 网页界面。
    Web,
    /// 命令行。
    Cli,
    /// 别的程序调用网页接口。
    Api,
}

impl Entry {
    /// 元数据库和接口里的代码名。
    pub fn code(self) -> &'static str {
        match self {
            Entry::Mount => "mount",
            Entry::Web => "web",
            Entry::Cli => "cli",
            Entry::Api => "api",
        }
    }

    pub fn parse(s: &str) -> Option<Entry> {
        [Entry::Mount, Entry::Web, Entry::Cli, Entry::Api]
            .into_iter()
            .find(|e| e.code() == s)
    }

    /// 给人看的叫法。
    pub fn label(self) -> &'static str {
        match self {
            Entry::Mount => "挂载",
            Entry::Web => "网页",
            Entry::Cli => "命令行",
            Entry::Api => "接口",
        }
    }
}

/// 写入的一方：从哪个入口来，自报的名字（可以为空，系统不核对）和一句说明（可以为空）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagOrigin {
    pub entry: Entry,
    pub name: String,
    pub note: String,
}

impl TagOrigin {
    pub fn new(entry: Entry) -> Self {
        Self {
            entry,
            name: String::new(),
            note: String::new(),
        }
    }
}

/// 一条标签的来源：谁、什么时候、从哪里打上的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagSource {
    /// 写入的入口；规则打的标签不看它。
    pub entry: Entry,
    /// 非规则的：写入的一方自报的名字。规则打的：规则设在的目录（失效的规则是目录最后的路径，
    /// 已删除的规则是删除时的路径）。
    pub name: String,
    pub note: String,
    /// 打上或最后一次改动的时间。
    pub at: Timestamp,
    /// 类别：规则打的有它，非规则的是 `None`。
    pub rule: Option<RuleTag>,
}

/// 规则打的标签记着的那条规则现在怎样。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleTag {
    /// 规则还设在目录上。
    Live(RuleId),
    /// 目录已删除，规则失效了，还没有被删除。
    Orphaned(RuleId),
    /// 规则已被用户删除：标签保留，仍算规则打的。
    Deleted,
}

impl RuleTag {
    /// 还在的规则（设在目录上的或失效的）的编号。
    pub fn id(self) -> Option<RuleId> {
        match self {
            RuleTag::Live(id) | RuleTag::Orphaned(id) => Some(id),
            RuleTag::Deleted => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTag {
    pub key: String,
    pub value: String,
    pub source: TagSource,
}

/// 文件标签经扩展属性读写时的名字前缀：`user.filestore.tag.<键>`。用 `user` 命名空间，
/// 普通用户按文件权限就能读写；普通的扩展属性表里不会有带这个前缀的名字。
pub const TAG_XATTR_PREFIX: &str = "user.filestore.tag.";

/// 自报的名字和说明最长多少字节。
const MAX_SOURCE_TEXT: usize = 1024;

fn invalid(text: impl Into<String>) -> FsError {
    FsError::Rejected(text.into())
}

fn check_origin(origin: &TagOrigin) -> Result<(), FsError> {
    for (s, what) in [(&origin.name, "名字"), (&origin.note, "说明")] {
        if s.len() > MAX_SOURCE_TEXT {
            return Err(invalid(format!("来源的{what}至多 {MAX_SOURCE_TEXT} 字节")));
        }
        if s.chars().any(char::is_control) {
            return Err(invalid(format!("来源的{what}里不能有换行等控制字符")));
        }
    }
    Ok(())
}

fn check_tag(key: &str, value: &str) -> Result<(), FsError> {
    check_tag_key(key).map_err(FsError::rejected)?;
    check_tag_value(value).map_err(FsError::rejected)?;
    Ok(())
}

pub(crate) fn tags_of(c: &Connection, ino: Ino) -> Result<Vec<FileTag>, FsError> {
    let mut st = c.prepare_cached(
        "SELECT t.key, t.value, t.entry, t.source_name, t.note, t.at, t.by_rule, t.rule_id,
                r.dir_ino, r.last_path
         FROM file_tag t LEFT JOIN file_rule r ON r.rule_id = t.rule_id
         WHERE t.ino=?1 ORDER BY t.key",
    )?;
    let rows = st
        .query_map(params![ino as i64], |r| {
            Ok((
                (
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ),
                (
                    r.get::<_, bool>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                ),
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for ((key, value, entry, mut name, note, at), (by_rule, rule_id, dir, last_path)) in rows {
        let rule = match (by_rule, rule_id, dir) {
            (false, _, _) => None,
            (true, Some(id), Some(dir)) => {
                name = super::rules::dir_path(c, dir as Ino)?.unwrap_or_default();
                Some(RuleTag::Live(id))
            }
            // 规则记录还在、目录没了：失效的规则。
            (true, Some(id), None) if last_path.is_some() => {
                name = last_path.unwrap_or_default();
                Some(RuleTag::Orphaned(id))
            }
            (true, _, _) => Some(RuleTag::Deleted),
        };
        out.push(FileTag {
            key,
            value,
            source: TagSource {
                // 不认识的入口（更新的程序写的）按接口算。
                entry: Entry::parse(&entry).unwrap_or(Entry::Api),
                name,
                note,
                at: Timestamp(at as u64),
                rule,
            },
        });
    }
    Ok(out)
}

fn write_tag(
    c: &Connection,
    ino: Ino,
    key: &str,
    value: &str,
    origin: &TagOrigin,
    now: Timestamp,
) -> Result<(), FsError> {
    c.execute(
        "INSERT OR REPLACE INTO file_tag(ino, key, value, source_name, entry, note, at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            ino as i64,
            key,
            value,
            origin.name,
            origin.entry.code(),
            origin.note,
            now.0 as i64
        ],
    )?;
    Ok(())
}

impl Fs {
    /// 一个 inode 的文件标签，按键排序。要有读权限。
    pub fn tags(&self, ctx: &Ctx, ino: Ino) -> Result<Vec<FileTag>, FsError> {
        self.read_conn(|c| {
            let node = require(c, ino)?;
            if !allowed(ctx, &node, READ_MASK) {
                return Err(FsError::Access);
            }
            tags_of(c, ino)
        })
    }

    /// 一条文件标签；没有这个键时是 [`FsError::NoAttr`]。要有读权限。
    pub fn tag(&self, ctx: &Ctx, ino: Ino, key: &str) -> Result<FileTag, FsError> {
        self.tags(ctx, ino)?
            .into_iter()
            .find(|t| t.key == key)
            .ok_or(FsError::NoAttr)
    }

    /// 打一条标签：同一个键后写的生效，来源换成这次写入的一方（值没变也换）。`flag` 要求这个键
    /// 必须是新的或必须已有，和扩展属性一样。要有写权限。
    pub fn set_tag(
        &self,
        ctx: &Ctx,
        ino: Ino,
        key: &str,
        value: &str,
        flag: XattrFlag,
        origin: &TagOrigin,
    ) -> Result<(), FsError> {
        check_tag(key, value)?;
        check_origin(origin)?;
        let now = self.now();
        let blob = self.txn(|tx| {
            let node = require(tx, ino)?;
            if !allowed(ctx, &node, WRITE_MASK) {
                return Err(FsError::Access);
            }
            let old: Option<String> = tx
                .query_row(
                    "SELECT value FROM file_tag WHERE ino=?1 AND key=?2",
                    params![ino as i64, key],
                    |r| r.get(0),
                )
                .optional()?;
            match flag {
                XattrFlag::Create if old.is_some() => return Err(FsError::Exists),
                XattrFlag::Replace if old.is_none() => return Err(FsError::NoAttr),
                _ => {}
            }
            write_tag(tx, ino, key, value, origin, now)?;
            touch(tx, ino, now)?;
            Ok((old.as_deref() != Some(value))
                .then_some(node)
                .and_then(placed))
        })?;
        self.changed(ctx, &[ino]);
        self.invalidate(blob);
        Ok(())
    }

    /// 去掉一条标签，不留记录；没有这个键时是 [`FsError::NoAttr`]。要有写权限。
    pub fn remove_tag(&self, ctx: &Ctx, ino: Ino, key: &str) -> Result<(), FsError> {
        let now = self.now();
        let blob = self.txn(|tx| {
            let node = require(tx, ino)?;
            if !allowed(ctx, &node, WRITE_MASK) {
                return Err(FsError::Access);
            }
            let n = tx.execute(
                "DELETE FROM file_tag WHERE ino=?1 AND key=?2",
                params![ino as i64, key],
            )?;
            if n == 0 {
                return Err(FsError::NoAttr);
            }
            touch(tx, ino, now)?;
            Ok(placed(node))
        })?;
        self.changed(ctx, &[ino]);
        self.invalidate(blob);
        Ok(())
    }

    /// 把一个 inode 的标签整组换成 `tags`：没列出的键去掉，新的和值变了的按这次写入的一方记
    /// 来源，值没变的保持原来的来源。在一个事务里做，有一条不合理就什么都不改。要有写权限。
    /// 返回有没有改动。
    pub fn replace_tags(
        &self,
        ctx: &Ctx,
        ino: Ino,
        tags: &[(String, String)],
        origin: &TagOrigin,
    ) -> Result<bool, FsError> {
        for (i, (k, v)) in tags.iter().enumerate() {
            check_tag(k, v)?;
            if tags[..i].iter().any(|(x, _)| x == k) {
                return Err(invalid(format!("标签的键 {k} 写了两次：一个键只有一个值")));
            }
        }
        check_origin(origin)?;
        let now = self.now();
        let (changed, blob) = self.txn(|tx| {
            let node = require(tx, ino)?;
            if !allowed(ctx, &node, WRITE_MASK) {
                return Err(FsError::Access);
            }
            let old = tags_of(tx, ino)?;
            let mut changed = false;
            for t in &old {
                if !tags.iter().any(|(k, _)| *k == t.key) {
                    tx.execute(
                        "DELETE FROM file_tag WHERE ino=?1 AND key=?2",
                        params![ino as i64, t.key],
                    )?;
                    changed = true;
                }
            }
            for (k, v) in tags {
                if old.iter().any(|t| t.key == *k && t.value == *v) {
                    continue;
                }
                write_tag(tx, ino, k, v, origin, now)?;
                changed = true;
            }
            if changed {
                touch(tx, ino, now)?;
            }
            Ok((changed, if changed { placed(node) } else { None }))
        })?;
        if changed {
            self.changed(ctx, &[ino]);
        }
        self.invalidate(blob);
        Ok(changed)
    }

    /// 带着 `键=值` 这条标签的 inode，按编号排序。
    pub fn inodes_with_tag(&self, key: &str, value: &str) -> Result<Vec<Ino>, FsError> {
        self.read_conn(|c| {
            let mut st =
                c.prepare("SELECT ino FROM file_tag WHERE key=?1 AND value=?2 ORDER BY ino")?;
            let rows = st.query_map(params![key, value], |r| r.get::<_, i64>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row? as Ino);
            }
            Ok(out)
        })
    }

    /// 普通文件的标签变了：它的策略可能变了，让数据层重新规划。
    fn invalidate(&self, blob: Option<crate::data::BlobId>) {
        if let Some(b) = blob {
            self.data.invalidate(&[b]);
        }
    }
}

/// 只有普通文件的标签影响放置：返回它的 blob。
fn placed(node: super::Inode) -> Option<crate::data::BlobId> {
    (node.kind == Kind::File).then_some(node.blob).flatten()
}

/// 标签和扩展属性一样算 inode 的属性：改了更新 ctime。
fn touch(c: &Connection, ino: Ino, now: Timestamp) -> Result<(), FsError> {
    c.execute(
        "UPDATE inode SET ctime=?1 WHERE ino=?2",
        params![now.0 as i64, ino as i64],
    )?;
    Ok(())
}
