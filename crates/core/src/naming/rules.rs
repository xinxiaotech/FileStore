//! 新文件规则：设在目录的 inode 上（目录改名、移动后跟着它走），在这个目录及其子目录里新建
//! 普通文件时按规则给它打标签，只在新建时打一次。目录被删除后规则变成失效的规则：记下最后的
//! 路径和删除的时间，不再起作用，等用户删除或重新设到另一个目录上。

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};

use super::{Fs, FsError, Ino, Kind, ROOT, require};
use crate::clock::Timestamp;
use crate::policy_store::{check_tag_key, check_tag_value};

pub type RuleId = i64;

/// 一条规则：扩展名条件（小写、不带点；空表示任何普通文件）→ 标签。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleLine {
    pub extensions: Vec<String>,
    pub tags: Vec<(String, String)>,
}

/// 一个目录上的新文件规则。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewFileRule {
    pub id: RuleId,
    /// 规则设在哪个目录；失效的规则（目录已删除）是 `None`。
    pub dir: Option<Ino>,
    /// 目录现在的路径；失效的规则是目录最后的路径。
    pub path: String,
    /// 目录被删除的时间：有它就是失效的规则。
    pub orphaned_at: Option<Timestamp>,
    pub lines: Vec<RuleLine>,
}

/// 规则给一个文件算出的一条标签：值，和给出它的规则。
pub(crate) type RuleResult = BTreeMap<String, (String, RuleId)>;

fn invalid(text: impl Into<String>) -> FsError {
    FsError::Rejected(text.into())
}

/// 一个目录上最多几条规则、一条规则最多几个扩展名：防止误操作写出巨大的规则。
const MAX_LINES: usize = 100;
const MAX_EXTENSIONS: usize = 100;
/// 扩展名最长多少字节。
const MAX_EXTENSION: usize = 64;

/// 文件名的扩展名：最后一个点之后的部分，转成小写。以点开头、此外没有点的名字（`.bashrc`）
/// 和以点结尾的名字没有扩展名。
pub fn extension_of(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    Some(ext.to_lowercase())
}

/// 扩展名条件的写法：几个扩展名用逗号或空白隔开，可以带前面的点，不分大小写，例如
/// `.ts, .FLV`。空串表示没有条件（任何普通文件）。
pub fn parse_extensions(s: &str) -> Result<Vec<String>, FsError> {
    let mut out: Vec<String> = Vec::new();
    for part in s.split(|c: char| c == ',' || c.is_whitespace()) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let ext = part.strip_prefix('.').unwrap_or(part).to_lowercase();
        if ext.is_empty() {
            return Err(invalid("扩展名不能只有一个点"));
        }
        if ext.contains(['.', '/', '=', ':']) || ext.chars().any(char::is_control) {
            return Err(invalid(format!(
                "扩展名里不能有点、斜杠、等号、冒号和控制字符：{part}（只比较文件名最后一个点之后的部分）"
            )));
        }
        if ext.len() > MAX_EXTENSION {
            return Err(invalid(format!("扩展名至多 {MAX_EXTENSION} 字节：{part}")));
        }
        if !out.contains(&ext) {
            out.push(ext);
        }
    }
    if out.len() > MAX_EXTENSIONS {
        return Err(invalid(format!("一条规则至多 {MAX_EXTENSIONS} 个扩展名")));
    }
    Ok(out)
}

/// 扩展名条件写给人看：`.ts, .flv`；没有条件是空串。
pub fn extensions_text(exts: &[String]) -> String {
    exts.iter()
        .map(|e| format!(".{e}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 一条规则的标签：`键=值`，几个用逗号隔开；值可以为空，键不能重复，至少一个。
pub fn parse_rule_tags(s: &str) -> Result<Vec<(String, String)>, FsError> {
    let mut out: Vec<(String, String)> = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (k, v) = part
            .split_once('=')
            .ok_or_else(|| invalid(format!("规则的标签要写成 键=值：{part}")))?;
        let (k, v) = (k.trim(), v.trim());
        check_tag_key(k).map_err(FsError::rejected)?;
        check_tag_value(v).map_err(FsError::rejected)?;
        if out.iter().any(|(x, _)| x == k) {
            return Err(invalid(format!("一条规则里键 {k} 写了两次")));
        }
        out.push((k.to_string(), v.to_string()));
    }
    if out.is_empty() {
        return Err(invalid("一条规则至少要打一个标签"));
    }
    Ok(out)
}

fn tags_text(tags: &[(String, String)]) -> String {
    tags.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// 核对一个目录的规则：至少一条；每条至少一个标签、键不重复；不带扩展名条件的至多一条；
/// 同一个扩展名不写在两条里（只有前一条会起作用）。
pub fn check_lines(lines: &[RuleLine]) -> Result<(), FsError> {
    if lines.is_empty() {
        return Err(invalid("至少要有一条规则；要去掉这个目录的规则，删除它"));
    }
    if lines.len() > MAX_LINES {
        return Err(invalid(format!("一个目录至多 {MAX_LINES} 条规则")));
    }
    let mut any = false;
    let mut seen: Vec<&str> = Vec::new();
    for l in lines {
        if l.tags.is_empty() {
            return Err(invalid("每条规则至少要打一个标签"));
        }
        for (i, (k, v)) in l.tags.iter().enumerate() {
            check_tag_key(k).map_err(FsError::rejected)?;
            check_tag_value(v).map_err(FsError::rejected)?;
            if l.tags[..i].iter().any(|(x, _)| x == k) {
                return Err(invalid(format!("一条规则里键 {k} 写了两次")));
            }
        }
        if l.extensions.is_empty() {
            if any {
                return Err(invalid(
                    "不带扩展名条件（任何普通文件）的规则只能有一条：后面的那条不会起作用",
                ));
            }
            any = true;
        }
        for e in &l.extensions {
            let parsed = parse_extensions(e)?;
            if parsed.len() != 1 || parsed[0] != *e {
                return Err(invalid(format!("扩展名要是小写、不带点的一个：{e}")));
            }
            if seen.contains(&e.as_str()) {
                return Err(invalid(format!(
                    "扩展名 .{e} 写在了两条规则里：只有前一条会起作用"
                )));
            }
            seen.push(e);
        }
    }
    Ok(())
}

pub(crate) fn load_lines(c: &Connection, id: RuleId) -> Result<Vec<RuleLine>, FsError> {
    let mut st = c.prepare_cached(
        "SELECT extensions, tags FROM file_rule_line WHERE rule_id=?1 ORDER BY position",
    )?;
    let rows = st.query_map(params![id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (exts, tags) = row?;
        out.push(RuleLine {
            extensions: exts
                .split(',')
                .filter(|e| !e.is_empty())
                .map(str::to_string)
                .collect(),
            tags: parse_rule_tags(&tags)
                .map_err(|e| FsError::Meta(format!("元数据库里的新文件规则看不懂：{e}")))?,
        });
    }
    Ok(out)
}

fn save_lines(c: &Connection, id: RuleId, lines: &[RuleLine]) -> Result<(), FsError> {
    c.execute("DELETE FROM file_rule_line WHERE rule_id=?1", params![id])?;
    for (i, l) in lines.iter().enumerate() {
        c.execute(
            "INSERT INTO file_rule_line(rule_id, position, extensions, tags)
             VALUES(?1, ?2, ?3, ?4)",
            params![id, i as i64, l.extensions.join(","), tags_text(&l.tags)],
        )?;
    }
    Ok(())
}

/// 目录现在的路径；往上走不到根目录时没有。
pub(crate) fn dir_path(c: &Connection, ino: Ino) -> Result<Option<String>, FsError> {
    if ino == ROOT {
        return Ok(Some("/".into()));
    }
    let up: Option<(i64, String)> = c
        .prepare_cached("SELECT parent, name FROM dentry WHERE ino=?1 LIMIT 1")?
        .query_row(params![ino as i64], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    match up {
        Some((parent, name)) => super::path::path_to(c, parent as Ino, &name),
        None => Ok(None),
    }
}

/// 有没有设在目录上的（没有失效的）规则：没有时新建文件不用往上找。
fn any_live(c: &Connection) -> Result<bool, FsError> {
    Ok(
        c.prepare_cached("SELECT 1 FROM file_rule WHERE dir_ino IS NOT NULL LIMIT 1")?
            .query_row([], |_| Ok(()))
            .optional()?
            .is_some(),
    )
}

/// 从目录 `dir` 往上到根目录，设有规则的目录的规则，近的在前。
pub(crate) fn chain(c: &Connection, dir: Ino) -> Result<Vec<(RuleId, Vec<RuleLine>)>, FsError> {
    let mut out = Vec::new();
    if !any_live(c)? {
        return Ok(out);
    }
    let mut cur = dir;
    for _ in 0..4096 {
        let id: Option<RuleId> = c
            .prepare_cached("SELECT rule_id FROM file_rule WHERE dir_ino=?1")?
            .query_row(params![cur as i64], |r| r.get(0))
            .optional()?;
        if let Some(id) = id {
            out.push((id, load_lines(c, id)?));
        }
        if cur == ROOT {
            break;
        }
        let up: Option<i64> = c
            .prepare_cached("SELECT parent FROM inode WHERE ino=?1")?
            .query_row(params![cur as i64], |r| r.get(0))
            .optional()?;
        match up {
            Some(p) if p as Ino != cur => cur = p as Ino,
            _ => break,
        }
    }
    Ok(out)
}

/// 按规则给名为 `name` 的普通文件算标签：每个设有规则的目录（近的在前）取符合的那条
/// （带扩展名条件的先于不带条件的），某个键在更近的目录已经有了值，更远的不再改它。
pub(crate) fn evaluate(chain: &[(RuleId, Vec<RuleLine>)], name: &str) -> RuleResult {
    let ext = extension_of(name);
    let mut out = RuleResult::new();
    for (id, lines) in chain {
        let line = ext
            .as_ref()
            .and_then(|e| lines.iter().find(|l| l.extensions.contains(e)))
            .or_else(|| lines.iter().find(|l| l.extensions.is_empty()));
        if let Some(l) = line {
            for (k, v) in &l.tags {
                out.entry(k.clone()).or_insert_with(|| (v.clone(), *id));
            }
        }
    }
    out
}

/// 写下一条规则打的标签：类别是规则，来源是那条规则。
pub(crate) fn write_rule_tag(
    c: &Connection,
    ino: Ino,
    key: &str,
    value: &str,
    rule: RuleId,
    now: Timestamp,
) -> Result<(), FsError> {
    c.execute(
        "INSERT OR REPLACE INTO file_tag(ino, key, value, source_name, entry, note, at, by_rule, rule_id)
         VALUES(?1, ?2, ?3, '', 'rule', '', ?4, 1, ?5)",
        params![ino as i64, key, value, now.0 as i64, rule],
    )?;
    Ok(())
}

/// 新建的普通文件按所在目录的规则打标签（在建文件的事务里）。`name` 是按哪个名字算扩展名。
pub(crate) fn tag_new_file(
    c: &Connection,
    ino: Ino,
    parent: Ino,
    name: &str,
    now: Timestamp,
) -> Result<(), FsError> {
    let chain = chain(c, parent)?;
    for (k, (v, rule)) in evaluate(&chain, name) {
        write_rule_tag(c, ino, &k, &v, rule, now)?;
    }
    Ok(())
}

/// 目录要被删除（在删除它的事务里、目录项还在时调用）：它上面的规则变成失效的规则，记下
/// 最后的路径和删除的时间。
pub(crate) fn orphan(c: &Connection, dir: Ino, now: Timestamp) -> Result<(), FsError> {
    let has: bool = c
        .prepare_cached("SELECT 1 FROM file_rule WHERE dir_ino=?1")?
        .query_row(params![dir as i64], |_| Ok(()))
        .optional()?
        .is_some();
    if !has {
        return Ok(());
    }
    let path = dir_path(c, dir)?.unwrap_or_default();
    c.execute(
        "UPDATE file_rule SET dir_ino=NULL, last_path=?1, orphaned_at=?2 WHERE dir_ino=?3",
        params![path, now.0 as i64, dir as i64],
    )?;
    Ok(())
}

fn load_rule(
    c: &Connection,
    id: RuleId,
    dir: Option<i64>,
    last_path: String,
    orphaned_at: Option<i64>,
) -> Result<NewFileRule, FsError> {
    let path = match dir {
        Some(d) => dir_path(c, d as Ino)?.unwrap_or(last_path),
        None => last_path,
    };
    Ok(NewFileRule {
        id,
        dir: dir.map(|d| d as Ino),
        path,
        orphaned_at: orphaned_at.map(|t| Timestamp(t as u64)),
        lines: load_lines(c, id)?,
    })
}

/// 带着这条规则打的标签的文件数：全部，以及每条规则各自（文件带着这条规则给出的某个
/// `键=值`，并且记的是这个目录的规则打的）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleCounts {
    pub files: usize,
    pub lines: Vec<usize>,
}

impl Fs {
    /// 全部新文件规则：设在目录上的按路径排序，失效的在后、新失效的在前。
    pub fn new_file_rules(&self) -> Result<Vec<NewFileRule>, FsError> {
        self.read_conn(|c| {
            let mut st =
                c.prepare("SELECT rule_id, dir_ino, last_path, orphaned_at FROM file_rule")?;
            let rows = st
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut out = Vec::new();
            for (id, dir, last, at) in rows {
                out.push(load_rule(c, id, dir, last, at)?);
            }
            out.sort_by(|a, b| match (a.orphaned_at, b.orphaned_at) {
                (None, None) => a.path.cmp(&b.path),
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(x), Some(y)) => y.cmp(&x).then(a.id.cmp(&b.id)),
            });
            Ok(out)
        })
    }

    /// 一条规则（失效的也算）。
    pub fn new_file_rule(&self, id: RuleId) -> Result<NewFileRule, FsError> {
        self.read_conn(|c| {
            let row = c
                .query_row(
                    "SELECT dir_ino, last_path, orphaned_at FROM file_rule WHERE rule_id=?1",
                    params![id],
                    |r| {
                        Ok((
                            r.get::<_, Option<i64>>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(|| FsError::NoSuch(format!("没有编号为 {id} 的新文件规则")))?;
            load_rule(c, id, row.0, row.1, row.2)
        })
    }

    /// 设在目录 `dir` 上的规则；没有时是 `None`。
    pub fn new_file_rule_of(&self, dir: Ino) -> Result<Option<NewFileRule>, FsError> {
        let id: Option<RuleId> = self.read_conn(|c| {
            Ok(c.query_row(
                "SELECT rule_id FROM file_rule WHERE dir_ino=?1",
                params![dir as i64],
                |r| r.get(0),
            )
            .optional()?)
        })?;
        id.map(|id| self.new_file_rule(id)).transpose()
    }

    /// 设置目录 `dir` 的规则（整组替换）。已经打下的标签不动。返回规则的编号。
    pub fn set_new_file_rule(&self, dir: Ino, lines: &[RuleLine]) -> Result<RuleId, FsError> {
        check_lines(lines)?;
        self.txn(|tx| {
            let node = require(tx, dir)?;
            if node.kind != Kind::Dir {
                return Err(FsError::NotDir);
            }
            if node.nlink == 0 {
                return Err(FsError::NotFound);
            }
            let id: Option<RuleId> = tx
                .query_row(
                    "SELECT rule_id FROM file_rule WHERE dir_ino=?1",
                    params![dir as i64],
                    |r| r.get(0),
                )
                .optional()?;
            let id = match id {
                Some(id) => id,
                None => {
                    tx.execute(
                        "INSERT INTO file_rule(dir_ino) VALUES(?1)",
                        params![dir as i64],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            save_lines(tx, id, lines)?;
            Ok(id)
        })
    }

    /// 删除一条规则（失效的也可以）。它打过的标签保留，仍算规则打的，来源显示为“规则已删除”，
    /// 记下规则原来设在哪个目录。返回带着这些标签的文件数。
    pub fn delete_new_file_rule(&self, id: RuleId) -> Result<usize, FsError> {
        let rule = self.new_file_rule(id)?;
        self.txn(|tx| {
            let files: i64 = tx.query_row(
                "SELECT COUNT(DISTINCT ino) FROM file_tag WHERE rule_id=?1",
                params![id],
                |r| r.get(0),
            )?;
            tx.execute(
                "UPDATE file_tag SET rule_id=NULL, source_name=?1 WHERE rule_id=?2",
                params![rule.path, id],
            )?;
            tx.execute("DELETE FROM file_rule_line WHERE rule_id=?1", params![id])?;
            tx.execute("DELETE FROM file_rule WHERE rule_id=?1", params![id])?;
            Ok(files as usize)
        })
    }

    /// 把一条失效的规则重新设到目录 `dir` 上。那个目录已经有规则时拒绝。
    pub fn attach_new_file_rule(&self, id: RuleId, dir: Ino) -> Result<(), FsError> {
        self.txn(|tx| {
            let node = require(tx, dir)?;
            if node.kind != Kind::Dir {
                return Err(FsError::NotDir);
            }
            if node.nlink == 0 {
                return Err(FsError::NotFound);
            }
            let row: Option<Option<i64>> = tx
                .query_row(
                    "SELECT dir_ino FROM file_rule WHERE rule_id=?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            match row {
                None => {
                    return Err(FsError::NoSuch(format!("没有编号为 {id} 的新文件规则")));
                }
                Some(Some(_)) => {
                    return Err(invalid("这条规则的目录还在，不是失效的规则"));
                }
                Some(None) => {}
            }
            let taken: bool = tx
                .query_row(
                    "SELECT 1 FROM file_rule WHERE dir_ino=?1",
                    params![dir as i64],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if taken {
                return Err(invalid(
                    "那个目录已经有新文件规则：先删除或改它的规则，或者换一个目录",
                ));
            }
            tx.execute(
                "UPDATE file_rule SET dir_ino=?1, last_path='', orphaned_at=NULL WHERE rule_id=?2",
                params![dir as i64, id],
            )?;
            Ok(())
        })
    }

    /// 带着这条规则打的标签的文件数（全部，以及每条规则各自）。
    pub fn new_file_rule_counts(&self, rule: &NewFileRule) -> Result<RuleCounts, FsError> {
        self.read_conn(|c| {
            let files: i64 = c.query_row(
                "SELECT COUNT(DISTINCT ino) FROM file_tag WHERE rule_id=?1",
                params![rule.id],
                |r| r.get(0),
            )?;
            let mut lines = Vec::new();
            for l in &rule.lines {
                let cond = vec!["(key=? AND value=?)"; l.tags.len()].join(" OR ");
                let mut args: Vec<rusqlite::types::Value> = vec![rule.id.into()];
                for (k, v) in &l.tags {
                    args.push(k.clone().into());
                    args.push(v.clone().into());
                }
                let n: i64 = c.query_row(
                    &format!(
                        "SELECT COUNT(DISTINCT ino) FROM file_tag WHERE rule_id=? AND ({cond})"
                    ),
                    rusqlite::params_from_iter(args),
                    |r| r.get(0),
                )?;
                lines.push(n as usize);
            }
            Ok(RuleCounts {
                files: files as usize,
                lines,
            })
        })
    }

    /// 在目录 `parent` 里新建名为 `name` 的普通文件时，规则会打哪些标签（`键`→`值`）。
    pub fn rule_tags_for(&self, parent: Ino, name: &str) -> Result<Vec<(String, String)>, FsError> {
        self.read_conn(|c| {
            Ok(evaluate(&chain(c, parent)?, name)
                .into_iter()
                .map(|(k, (v, _))| (k, v))
                .collect())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_extension_is_what_follows_the_last_dot_in_lower_case() {
        assert_eq!(extension_of("电影.MKV").as_deref(), Some("mkv"));
        assert_eq!(extension_of("a.tar.gz").as_deref(), Some("gz"));
        assert_eq!(extension_of("电影.mkv.part").as_deref(), Some("part"));
        assert_eq!(extension_of(".bashrc"), None);
        assert_eq!(extension_of("README"), None);
        assert_eq!(extension_of("名字."), None);
        assert_eq!(extension_of("..x").as_deref(), Some("x"));
    }

    #[test]
    fn extension_conditions_are_parsed_without_dots_and_case() {
        assert_eq!(
            parse_extensions(".ts, .FLV  mp4,.ts").unwrap(),
            vec!["ts", "flv", "mp4"]
        );
        assert!(parse_extensions("").unwrap().is_empty());
        assert!(parse_extensions("tar.gz").is_err());
        assert!(parse_extensions(".").is_err());
        assert_eq!(extensions_text(&["ts".into(), "flv".into()]), ".ts, .flv");
    }

    fn line(exts: &[&str], tags: &[(&str, &str)]) -> RuleLine {
        RuleLine {
            extensions: exts.iter().map(|e| e.to_string()).collect(),
            tags: tags
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn each_directory_gives_its_first_matching_line_and_nearer_keys_win() {
        let near = vec![
            line(&[], &[("类型", "其他")]),
            line(&["ts", "flv"], &[("类型", "录像")]),
        ];
        let far = vec![
            line(&["ts"], &[("类型", "远处"), ("用途", "录制")]),
            line(&[], &[("重要度", "高")]),
        ];
        let chain = vec![(1, near), (2, far)];
        let r = evaluate(&chain, "a.TS");
        // 近处：带扩展名条件的先于不带的；远处的“类型”不改近处给的。
        assert_eq!(r["类型"], ("录像".into(), 1));
        assert_eq!(r["用途"], ("录制".into(), 2));
        assert!(!r.contains_key("重要度"));
        let r = evaluate(&chain, "b.jpg");
        assert_eq!(r["类型"], ("其他".into(), 1));
        assert_eq!(r["重要度"], ("高".into(), 2));
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn lines_are_checked() {
        assert!(check_lines(&[]).is_err());
        assert!(check_lines(&[line(&[], &[])]).is_err());
        assert!(check_lines(&[line(&[], &[("a", "1")]), line(&[], &[("b", "1")])]).is_err());
        assert!(
            check_lines(&[line(&["ts"], &[("a", "1")]), line(&["ts"], &[("b", "1")])]).is_err()
        );
        assert!(check_lines(&[line(&["TS"], &[("a", "1")])]).is_err());
        assert!(check_lines(&[line(&["ts"], &[("a", "1"), ("a", "2")])]).is_err());
        check_lines(&[line(&["ts"], &[("a", "")]), line(&[], &[("b", "1")])]).unwrap();
        assert_eq!(
            parse_rule_tags("类型=录像, 重要度=").unwrap(),
            vec![("类型".into(), "录像".into()), ("重要度".into(), "".into())]
        );
    }
}
