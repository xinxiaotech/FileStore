//! 没有命名层时的策略：存在元数据库里的一个全局策略——几份、可选的分散键、
//! 写入时先写几份和至少几份、读写缓存。

use std::sync::Arc;

use rusqlite::{OptionalExtension, params};

use crate::data::{BlobId, DataError};
use crate::meta::Meta;
use crate::placement::{
    CacheRequirement, Count, Policy, PolicyProvider, ReplicaRequirementClause, Selector, WriteAck,
};

pub struct StoredPolicy(pub Arc<Meta>);

fn get_param(meta: &Meta, key: &str) -> Result<Option<String>, DataError> {
    meta.with(|c| {
        Ok(
            c.query_row("SELECT value FROM param WHERE key=?1", params![key], |r| {
                r.get(0)
            })
            .optional()?,
        )
    })
}

/// 当前策略的一行说明，给命令行显示。
pub fn describe(meta: &Meta) -> Result<String, DataError> {
    let p = |key: &str| get_param(meta, key);
    let or_none = |v: Option<String>| v.filter(|s| !s.is_empty()).unwrap_or_else(|| "无".into());
    let (first, at_least) = write_counts(meta)?;
    Ok(format!(
        "副本 {}；分散 {}；写入时先写 {}，至少写成 {}；读缓存 {}；写缓存 {}；缓存有效期 {} 秒",
        p("policy.copies")?.unwrap_or_else(|| "1".into()),
        or_none(p("policy.spread")?),
        show_count(first),
        show_count(at_least),
        or_none(p("policy.read_cache")?),
        or_none(p("policy.write_cache")?),
        p("policy.cache_ttl")?.unwrap_or_else(|| (7 * 24 * 3600).to_string()),
    ))
}

/// 份数的写法：正整数，或 `all`（预期位置要求的全部）。
pub fn parse_count(s: &str) -> Option<Count> {
    match s {
        "all" => Some(Count::All),
        _ => s.parse().ok().filter(|n| *n > 0).map(Count::N),
    }
}

/// 给人看的份数：“2 份”，或“全部”。
pub fn show_count(c: Count) -> String {
    match c {
        Count::All => "全部".into(),
        Count::N(n) => format!("{n} 份"),
    }
}

/// 与 [`parse_count`] 对应的写法。
pub fn count_text(c: Count) -> String {
    match c {
        Count::All => "all".into(),
        Count::N(n) => n.to_string(),
    }
}

/// 写入时先同步写几份、写成的少于几份算失败。没有设置过时是先写全部、至少一份。
pub fn write_counts(meta: &Meta) -> Result<(Count, Count), DataError> {
    let WriteAck::Durable { first, at_least } = WriteAck::default() else {
        unreachable!("默认的写策略不是写缓存");
    };
    let read = |key: &str, default: Count| -> Result<Count, DataError> {
        Ok(get_param(meta, key)?
            .and_then(|s| parse_count(&s))
            .unwrap_or(default))
    };
    Ok((
        read("policy.write_first", first)?,
        read("policy.write_at_least", at_least)?,
    ))
}

/// 设置写入时先同步写几份、写成的少于几份算失败；`None` 表示不改。
///
/// “至少”不能大于“先写”，否则永远达不到。两个数大于预期位置的份数时等同于全部，
/// 不算错误：份数以后可以调大，符合条件的存储位置也会增减。
pub fn set_write(
    meta: &Meta,
    first: Option<Count>,
    at_least: Option<Count>,
) -> Result<(), DataError> {
    if first.is_none() && at_least.is_none() {
        return Ok(());
    }
    let (old_first, old_at_least) = write_counts(meta)?;
    let (first, at_least) = (first.unwrap_or(old_first), at_least.unwrap_or(old_at_least));
    let too_many = match (first, at_least) {
        (Count::N(f), Count::N(a)) => a > f,
        (Count::N(_), Count::All) => true,
        (Count::All, _) => false,
    };
    if too_many {
        return Err(DataError::Invalid(
            "“至少几份”不能大于“先写几份”：没有同步写的那几份不算在内".into(),
        ));
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        for (k, v) in [
            ("policy.write_first", first),
            ("policy.write_at_least", at_least),
        ] {
            tx.execute(
                "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
                params![k, count_text(v)],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

/// 读取当前策略；没有设置过时是一份、任意存储位置。
pub fn get(meta: &Meta) -> Result<Policy, DataError> {
    let copies = get_param(meta, "policy.copies")?
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let spread = get_param(meta, "policy.spread")?.filter(|s| !s.is_empty());
    let mut req = ReplicaRequirementClause::n_of(copies, Selector::any());
    req.spread_by = spread;
    let ttl = std::time::Duration::from_secs(
        get_param(meta, "policy.cache_ttl")?
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(7 * 24 * 3600),
    );
    let cache = |key: &str| -> Result<Option<CacheRequirement>, DataError> {
        Ok(get_param(meta, key)?
            .and_then(|s| {
                s.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .map(|(k, v)| CacheRequirement {
                clause: ReplicaRequirementClause::n_of(1, Selector::tag(&k, &v)),
                ttl,
            }))
    };
    let write_cache = cache("policy.write_cache")?;
    let (first, at_least) = write_counts(meta)?;
    Ok(Policy {
        expected_placement: vec![req],
        write_ack: if write_cache.is_some() {
            WriteAck::CacheDone
        } else {
            WriteAck::Durable { first, at_least }
        },
        read_cache: cache("policy.read_cache")?,
        write_cache,
    })
}

/// 设置缓存：`read` / `write` 是 `标签=值`，选出读缓存、写缓存放在哪些存储位置（空串表示不用）；`ttl_secs` 是缓存副本的有效期。
pub fn set_cache(
    meta: &Meta,
    read: Option<&str>,
    write: Option<&str>,
    ttl_secs: Option<u64>,
) -> Result<(), DataError> {
    for v in [read, write].into_iter().flatten() {
        if !v.is_empty() && !v.contains('=') {
            return Err(DataError::Invalid("读缓存、写缓存要写成 标签=值".into()));
        }
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        for (k, v) in [("policy.read_cache", read), ("policy.write_cache", write)] {
            if let Some(v) = v {
                tx.execute(
                    "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
                    params![k, v],
                )?;
            }
        }
        if let Some(t) = ttl_secs {
            tx.execute(
                "INSERT OR REPLACE INTO param(key, value) VALUES('policy.cache_ttl', ?1)",
                params![t.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

pub fn set(meta: &Meta, copies: usize, spread: Option<&str>) -> Result<(), DataError> {
    if copies == 0 {
        return Err(DataError::Invalid("份数必须大于零".into()));
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO param(key, value) VALUES('policy.copies', ?1)",
            params![copies.to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO param(key, value) VALUES('policy.spread', ?1)",
            params![spread.unwrap_or("")],
        )?;
        tx.commit()?;
        Ok(())
    })
}

impl PolicyProvider for StoredPolicy {
    fn policy_of(&self, _: BlobId) -> Policy {
        // 读不出来时退回最保守的一份，不让读写路径因此失败。
        get(&self.0).unwrap_or_else(|_| Policy::single_copy_anywhere())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_round_trip() {
        let meta = Meta::open_memory().unwrap();
        assert_eq!(get(&meta).unwrap(), Policy::single_copy_anywhere());
        set(&meta, 3, Some("disk")).unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.expected_placement[0].count, crate::placement::Count::N(3));
        assert_eq!(p.expected_placement[0].spread_by.as_deref(), Some("disk"));
        set(&meta, 2, None).unwrap();
        assert_eq!(get(&meta).unwrap().expected_placement[0].spread_by, None);
        assert!(set(&meta, 0, None).is_err());
        set_cache(&meta, Some("tier=ssd"), Some("tier=ssd"), Some(60)).unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.write_ack, WriteAck::CacheDone);
        assert_eq!(p.read_cache.unwrap().ttl.as_secs(), 60);
        set_cache(&meta, Some(""), Some(""), None).unwrap();
        let p = get(&meta).unwrap();
        assert!(p.read_cache.is_none() && p.write_cache.is_none());
        assert_eq!(p.write_ack, WriteAck::BEST_EFFORT);
        assert!(set_cache(&meta, Some("bad"), None, None).is_err());
    }

    #[test]
    fn write_counts_default_to_all_and_one_and_reject_at_least_above_first() {
        let meta = Meta::open_memory().unwrap();
        assert_eq!(write_counts(&meta).unwrap(), (Count::All, Count::N(1)));
        set_write(&meta, Some(Count::N(3)), Some(Count::N(2))).unwrap();
        assert_eq!(get(&meta).unwrap().write_ack, WriteAck::first(3, 2));
        // 只改一个，另一个保持。
        set_write(&meta, None, Some(Count::N(3))).unwrap();
        assert_eq!(get(&meta).unwrap().write_ack, WriteAck::first(3, 3));
        assert!(set_write(&meta, None, Some(Count::N(4))).is_err());
        assert!(set_write(&meta, None, Some(Count::All)).is_err());
        assert_eq!(get(&meta).unwrap().write_ack, WriteAck::first(3, 3));
        set_write(&meta, Some(Count::All), Some(Count::All)).unwrap();
        assert_eq!(get(&meta).unwrap().write_ack, WriteAck::STRICT);
        assert!(
            describe(&meta)
                .unwrap()
                .contains("先写 全部，至少写成 全部")
        );
        assert_eq!(parse_count("all"), Some(Count::All));
        assert_eq!(parse_count("2"), Some(Count::N(2)));
        assert_eq!(parse_count("0"), None);
        assert_eq!(parse_count("x"), None);
    }
}
