//! “还没有查过”的存储位置：元数据库和它可能不是同一个时候的，还没有整个读过一遍来弄清楚。
//!
//! 元数据库从快照或备份恢复之后，它说的副本、密钥可能都是旧的；反过来，一块盘被换成以前的拷贝之后，
//! 旧的是盘。这两种情况下程序不知道那里的文件实际用着什么，所以在一次整体检查读过它之前：不删它的
//! 副本，不重写它的副本；记着的那份读不出来时，别的密钥的、没有加密的好副本也认。解除恢复保护（用户决定不等它）不去掉这个记号。
//!
//! 每个存储位置一条，记在 `param` 里：`unchecked.<存储位置 id>` = `<原因> <从什么时候起> <读过没有>`。

use rusqlite::{Connection, OptionalExtension, params};

use crate::data::DataError;
use crate::meta::Meta;
use crate::storage::LocationId;

const PREFIX: &str = "unchecked.";

/// 哪一边是旧的。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Older {
    /// 元数据库（从快照或备份恢复的，或者被换成了以前的拷贝）。
    Database,
    /// 存储位置（换成了以前的拷贝）。
    Location,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unchecked {
    pub location: LocationId,
    pub older: Older,
    pub since_ms: u64,
    /// 整体检查读过它，但有副本读不出来，所以还不能算查完：别的密钥的副本仍然认，回收、重写照常。
    pub read_at_ms: Option<u64>,
}

impl Unchecked {
    fn encode(&self) -> String {
        format!(
            "{} {} {}",
            match self.older {
                Older::Database => "database",
                Older::Location => "location",
            },
            self.since_ms,
            self.read_at_ms.map_or("-".into(), |t| t.to_string())
        )
    }

    /// 读不懂的按“元数据库是旧的、没有读过”算：宁可多查一次。
    fn decode(location: LocationId, s: &str) -> Self {
        let f: Vec<&str> = s.split(' ').collect();
        Unchecked {
            location,
            older: match f.first() {
                Some(&"location") => Older::Location,
                _ => Older::Database,
            },
            since_ms: f.get(1).and_then(|v| v.parse().ok()).unwrap_or(0),
            read_at_ms: f.get(2).and_then(|v| v.parse().ok()),
        }
    }
}

fn key(loc: LocationId) -> String {
    format!("{PREFIX}{loc}")
}

pub(crate) fn all_in(c: &Connection) -> Result<Vec<Unchecked>, DataError> {
    // '/' 是 '.' 的下一个字符：只看这个前缀的。
    let mut st = c.prepare_cached(
        "SELECT key, value FROM param WHERE key >= 'unchecked.' AND key < 'unchecked/'",
    )?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = Vec::new();
    for r in rows {
        let (k, v) = r?;
        if let Some(loc) = k.strip_prefix(PREFIX).and_then(LocationId::parse) {
            out.push(Unchecked::decode(loc, &v));
        }
    }
    Ok(out)
}

pub fn all(meta: &Meta) -> Result<Vec<Unchecked>, DataError> {
    meta.with(|c| all_in(c))
}

pub(crate) fn of(c: &Connection, loc: LocationId) -> Result<Option<Unchecked>, DataError> {
    let v: Option<String> = c
        .prepare_cached("SELECT value FROM param WHERE key=?1")?
        .query_row([key(loc)], |r| r.get(0))
        .optional()?;
    Ok(v.map(|v| Unchecked::decode(loc, &v)))
}

/// 元数据库可能比这个存储位置旧：恢复保护着，或者恢复之后还没有查过它。
pub(crate) fn database_may_be_older(c: &Connection, loc: LocationId) -> Result<bool, DataError> {
    Ok(crate::recovery::on_hold(c)? || of(c, loc)?.is_some_and(|u| u.older == Older::Database))
}

/// 元数据库和这个存储位置可能不是同一个时候的（不管哪一边旧），所以记着的那份之外也找找。
pub(crate) fn may_differ(c: &Connection, loc: LocationId) -> Result<bool, DataError> {
    Ok(crate::recovery::on_hold(c)? || of(c, loc)?.is_some())
}

/// 这里的文件现在不能删、不能重写：还没有读过一遍。
pub(crate) fn unread(c: &Connection, loc: LocationId) -> Result<bool, DataError> {
    Ok(of(c, loc)?.is_some_and(|u| u.read_at_ms.is_none()))
}

/// 记下从现在起不知道这个存储位置上实际是什么。已经记着的、元数据库是旧的那种更要紧，不改成另一种。
pub(crate) fn mark(c: &Connection, loc: LocationId, older: Older) -> Result<(), DataError> {
    let older = match of(c, loc)? {
        Some(u) if u.older == Older::Database => Older::Database,
        _ => older,
    };
    let u = Unchecked {
        location: loc,
        older,
        since_ms: crate::util::now_ms(),
        read_at_ms: None,
    };
    c.execute(
        "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
        params![key(loc), u.encode()],
    )?;
    Ok(())
}

pub(crate) fn forget(c: &Connection, loc: LocationId) -> Result<(), DataError> {
    c.execute("DELETE FROM param WHERE key=?1", [key(loc)])?;
    Ok(())
}

/// 一次整体检查从头到尾读到了 `u` 的存储位置；`whole` 是每份都读出了结论。检查期间又记了一次的不动。
pub(crate) fn note_read(
    meta: &Meta,
    u: &Unchecked,
    whole: bool,
    at_ms: u64,
) -> Result<(), DataError> {
    meta.with(|c| {
        let tx = c.transaction()?;
        if of(&tx, u.location)?.as_ref() != Some(u) {
            return Ok(());
        }
        if whole {
            forget(&tx, u.location)?;
        } else {
            let read = Unchecked {
                read_at_ms: Some(at_ms),
                ..*u
            };
            tx.execute(
                "UPDATE param SET value=?2 WHERE key=?1",
                params![key(u.location), read.encode()],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}
