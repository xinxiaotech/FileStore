//! 没有命名层时的策略：存在元数据库里的一个全局策略——预期位置（几份、可选的分散键）、
//! 保底份数（可选的计数键）、写入时同时写几份持久副本、读写缓存；以及文件系统级的备用存储位置
//! （不属于策略，和它们一起设置）。

use std::sync::Arc;

use rusqlite::{OptionalExtension, params};

use crate::data::{BlobId, DataError};
use crate::meta::Meta;
use crate::placement::{
    CacheRequirement, Count, FallbackProvider, LocationInfo, MinCopies, Policy, PolicyProvider,
    ReplicaRequirementClause, Selector, WritePolicy, by_configuration, fallback_targets,
    write_targets,
};

pub struct StoredPolicy(pub Arc<Meta>);

/// 存在元数据库里的备用存储位置设置。
pub struct StoredFallback(pub Arc<Meta>);

const DEFAULT_CACHE_TTL: u64 = 7 * 24 * 3600;

/// 全局策略的各项设置，和元数据库里存的一一对应。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// 预期位置：任意存储位置上存几份。
    pub copies: usize,
    /// 预期位置的分散键。
    pub spread_by: Option<String>,
    /// 保底份数。
    pub min_copies: usize,
    /// 保底份数的计数键；没有就是按存储位置计。
    pub count_by: Option<String>,
    /// 写入时同时写几份持久副本；零只在配了写缓存时允许。
    pub concurrent_copies: Count,
    /// 读缓存放在哪些存储位置，写成 `标签=值`。
    pub read_cache: Option<String>,
    /// 写缓存放在哪些存储位置，写成 `标签=值`。
    pub write_cache: Option<String>,
    /// 缓存副本的有效期（秒），读缓存和写缓存共用。
    pub cache_ttl: u64,
    /// 备用存储位置，写成 `键=值[,键=值]`；`None` 表示不用。不属于策略。
    pub fallback: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            copies: 1,
            spread_by: None,
            min_copies: 1,
            count_by: None,
            concurrent_copies: Count::All,
            read_cache: None,
            write_cache: None,
            cache_ttl: DEFAULT_CACHE_TTL,
            fallback: None,
        }
    }
}

/// 一次修改：`None` 的项不改。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub copies: Option<usize>,
    /// 分散键跟着份数一起设置：只在给了 `copies` 时起作用，不给或给空串表示不分散。
    pub spread_by: Option<String>,
    pub min_copies: Option<usize>,
    /// 空串表示按存储位置计。
    pub count_by: Option<String>,
    pub concurrent_copies: Option<Count>,
    /// 空串表示不用读缓存。
    pub read_cache: Option<String>,
    /// 空串表示不用写缓存。
    pub write_cache: Option<String>,
    pub cache_ttl: Option<u64>,
    /// 空串表示不用备用存储位置。
    pub fallback: Option<String>,
}

impl Change {
    pub fn is_empty(&self) -> bool {
        *self == Change::default()
    }
}

/// 保存策略时指出的问题：不妨碍保存，但用户多半不是这个意思，或者需要知道后果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Warning {
    /// 固定的代号，给界面区分用。
    pub code: &'static str,
    /// 给用户看的说明。
    pub text: String,
}

fn invalid(text: &str) -> DataError {
    DataError::Invalid(text.into())
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.is_empty())
}

fn cache_tag(s: &str) -> Option<(&str, &str)> {
    s.split_once('=').filter(|(k, _)| !k.is_empty())
}

/// 备用存储位置的写法：`键=值`，几个条件用逗号分隔，全部符合才算；至少一个条件。
/// 条件前后的空白去掉；键不能为空。
pub fn parse_selector(s: &str) -> Result<Selector, DataError> {
    let mut out = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            return Err(invalid(
                "备用存储位置要写成 键=值，几个条件用逗号分隔，例如 media=hdd,place=home",
            ));
        };
        let (k, v) = (k.trim(), v.trim());
        if k.is_empty() {
            return Err(invalid("备用存储位置的条件里，等号前的键不能为空"));
        }
        out.push((k.to_string(), v.to_string()));
    }
    Ok(Selector(out))
}

impl Settings {
    fn apply(&mut self, change: &Change) {
        if let Some(copies) = change.copies {
            self.copies = copies;
            self.spread_by = non_empty(change.spread_by.clone());
        }
        if let Some(n) = change.min_copies {
            self.min_copies = n;
        }
        if let Some(key) = &change.count_by {
            self.count_by = non_empty(Some(key.clone()));
        }
        if let Some(c) = change.concurrent_copies {
            self.concurrent_copies = c;
        }
        if let Some(v) = &change.read_cache {
            self.read_cache = non_empty(Some(v.clone()));
        }
        if let Some(v) = &change.write_cache {
            self.write_cache = non_empty(Some(v.clone()));
        }
        if let Some(t) = change.cache_ttl {
            self.cache_ttl = t;
        }
        if let Some(v) = &change.fallback {
            // 写法不对的原样留着，由 `validate` 报错；写对了的统一成同一种写法。
            let v = v.trim();
            self.fallback = (!v.is_empty())
                .then(|| parse_selector(v).map_or_else(|_| v.to_string(), |sel| sel.to_string()));
        }
    }

    /// 备用存储位置的选择器；没有设置时 `None`。
    pub fn fallback_selector(&self) -> Option<Selector> {
        parse_selector(self.fallback.as_deref()?).ok()
    }

    /// 这样的设置能不能保存。
    pub fn validate(&self) -> Result<(), DataError> {
        if self.copies == 0 {
            return Err(invalid("份数必须大于零"));
        }
        if self.min_copies == 0 {
            return Err(invalid("保底份数必须是正整数"));
        }
        if self.count_by.as_ref().is_some_and(|k| k.contains('=')) {
            return Err(invalid("计数键是存储位置标签的键，不带等号和取值"));
        }
        for v in [&self.read_cache, &self.write_cache].into_iter().flatten() {
            if cache_tag(v).is_none() {
                return Err(invalid("读缓存、写缓存要写成 标签=值"));
            }
        }
        if let Some(v) = &self.fallback {
            parse_selector(v)?;
        }
        if self.concurrent_copies == Count::N(0) && self.write_cache.is_none() {
            return Err(invalid(
                "没有写缓存时，同时写的持久副本不能是 0 份：那样写入时什么都没有写下。先设置写缓存，或把份数改成正整数或 all",
            ));
        }
        Ok(())
    }

    /// 这些设置对应的策略。
    pub fn policy(&self) -> Policy {
        let mut clause = ReplicaRequirementClause::n_of(self.copies, Selector::any());
        clause.spread_by = self.spread_by.clone();
        let ttl = std::time::Duration::from_secs(self.cache_ttl);
        let cache = |v: &Option<String>| {
            let (k, v) = cache_tag(v.as_deref()?)?;
            Some(CacheRequirement {
                clauses: vec![ReplicaRequirementClause::n_of(1, Selector::tag(k, v))],
                ttl,
            })
        };
        Policy {
            expected_placement: vec![clause],
            min_copies: MinCopies {
                copies: self.min_copies,
                count_by: self.count_by.clone(),
            },
            read_cache: cache(&self.read_cache),
            write: WritePolicy {
                concurrent_copies: self.concurrent_copies,
                cache: cache(&self.write_cache),
            },
        }
    }

    /// 一行说明，给命令行显示。
    pub fn describe(&self) -> String {
        let or_none = |v: &Option<String>| v.clone().unwrap_or_else(|| "无".into());
        format!(
            "副本 {}；分散 {}；保底 {} 份，{}；同时写持久副本 {}；读缓存 {}；写缓存 {}；缓存有效期 {} 秒；备用存储位置 {}",
            self.copies,
            or_none(&self.spread_by),
            self.min_copies,
            match &self.count_by {
                Some(key) => format!("按 {key} 计"),
                None => "按存储位置计".into(),
            },
            show_concurrent_copies(self.concurrent_copies),
            or_none(&self.read_cache),
            or_none(&self.write_cache),
            self.cache_ttl,
            self.fallback.as_deref().unwrap_or("不用"),
        )
    }
}

/// 同时写几份持久副本的写法：非负整数，或 `all`（预期位置规划出的全部）。
pub fn parse_concurrent_copies(s: &str) -> Option<Count> {
    match s {
        "all" => Some(Count::All),
        _ => s.parse().ok().map(Count::N),
    }
}

/// 给人看的份数：“2 份”，或“全部”。
pub fn show_concurrent_copies(c: Count) -> String {
    match c {
        Count::All => "全部".into(),
        Count::N(n) => format!("{n} 份"),
    }
}

/// 各项设置在 `param` 表里的键。备用存储位置不属于策略，不在 `policy.` 下面。
const KEYS: [&str; 9] = [
    "policy.copies",
    "policy.spread",
    "policy.min_copies",
    "policy.count_by",
    "policy.concurrent_copies",
    "policy.read_cache",
    "policy.write_cache",
    "policy.cache_ttl",
    "fallback_locations",
];

/// 读取当前的设置；没有设置过的项取默认值。
pub fn load(meta: &Meta) -> Result<Settings, DataError> {
    let mut stored = Vec::new();
    meta.with(|c| {
        for key in KEYS {
            let v: Option<String> = c
                .query_row("SELECT value FROM param WHERE key=?1", params![key], |r| {
                    r.get(0)
                })
                .optional()?;
            stored.push(v);
        }
        Ok(())
    })?;
    let mut it = stored.into_iter();
    let mut next = || it.next().flatten();
    let d = Settings::default();
    Ok(Settings {
        copies: next().and_then(|s| s.parse().ok()).unwrap_or(d.copies),
        spread_by: non_empty(next()),
        min_copies: next().and_then(|s| s.parse().ok()).unwrap_or(d.min_copies),
        count_by: non_empty(next()),
        concurrent_copies: next()
            .and_then(|s| parse_concurrent_copies(&s))
            .unwrap_or(d.concurrent_copies),
        read_cache: non_empty(next()).filter(|s| cache_tag(s).is_some()),
        write_cache: non_empty(next()).filter(|s| cache_tag(s).is_some()),
        cache_ttl: next().and_then(|s| s.parse().ok()).unwrap_or(d.cache_ttl),
        fallback: non_empty(next()).filter(|s| parse_selector(s).is_ok()),
    })
}

/// 读取当前策略；没有设置过时是一份、任意存储位置、保底一份、同时写全部。
pub fn get(meta: &Meta) -> Result<Policy, DataError> {
    Ok(load(meta)?.policy())
}

/// 当前策略的一行说明，给命令行显示。
pub fn describe(meta: &Meta) -> Result<String, DataError> {
    Ok(load(meta)?.describe())
}

/// 试着修改：把 `change` 叠到当前设置上，核对整体是否合理，返回改完会是什么样，不写下。
/// 界面在保存之前用它给出提示。
pub fn preview(meta: &Meta, change: &Change) -> Result<Settings, DataError> {
    let mut s = load(meta)?;
    s.apply(change);
    s.validate()?;
    Ok(s)
}

/// 修改策略：把 `change` 叠到当前设置上，核对整体是否合理，合理才在一个事务里写下。
/// 不合理时什么都不改。返回改完的设置。
pub fn update(meta: &Meta, change: &Change) -> Result<Settings, DataError> {
    let s = preview(meta, change)?;
    let text = |v: &Option<String>| v.clone().unwrap_or_default();
    let values = [
        s.copies.to_string(),
        text(&s.spread_by),
        s.min_copies.to_string(),
        text(&s.count_by),
        match s.concurrent_copies {
            Count::All => "all".into(),
            Count::N(n) => n.to_string(),
        },
        text(&s.read_cache),
        text(&s.write_cache),
        s.cache_ttl.to_string(),
        text(&s.fallback),
    ];
    meta.with(|c| {
        let tx = c.transaction()?;
        for (key, value) in KEYS.iter().zip(&values) {
            tx.execute(
                "INSERT OR REPLACE INTO param(key, value) VALUES(?1, ?2)",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(())
    })?;
    Ok(s)
}

/// 按现有的存储位置核对一个策略和备用存储位置，指出保存时就看得出的矛盾和需要知道的后果。
///
/// 按配置算：存储位置都当作在线、可写、有空间，暂时的状态不算矛盾。
/// 一个存储位置都没有时无从判断，不提示。
pub fn warnings(
    policy: &Policy,
    fallback: Option<&Selector>,
    locations: &[LocationInfo],
) -> Vec<Warning> {
    let mut out = Vec::new();
    if locations.is_empty() {
        return out;
    }
    if let Some(sel) = fallback
        && !locations.iter().any(|l| sel.matches(&l.tags))
    {
        out.push(Warning {
            code: "fallback_no_match",
            text: format!(
                "备用存储位置 {sel} 没有匹配任何存储位置，多半是标签写错了：凑不够保底份数时写入仍会失败。"
            ),
        });
    }
    let ideal = by_configuration(locations);
    let need = policy.min_copies.required();
    let min = &policy.min_copies;
    let counted = match &min.count_by {
        Some(key) => format!("按 {key} 计"),
        None => "按存储位置计".into(),
    };
    let targets = write_targets(policy, &ideal);
    // 预期位置自己凑得出几份：不看写策略，把规划出的持久副本都算上。
    let durable = min.count(
        &ideal,
        targets
            .at_once
            .iter()
            .filter(|t| !t.cache)
            .map(|t| t.location)
            .chain(targets.deferred.iter().copied()),
    );
    let cache_only = min.count(
        &ideal,
        targets
            .at_once
            .iter()
            .filter(|t| t.cache)
            .map(|t| t.location),
    );
    // 预期位置和写缓存凑不够时，加上备用存储位置按配置凑得出几份。
    let with_fallback = match fallback {
        Some(sel) if targets.reachable < need => {
            let planned: Vec<_> = targets
                .at_once
                .iter()
                .map(|t| t.location)
                .chain(targets.deferred.iter().copied())
                .collect();
            let spare = fallback_targets(sel, min, &ideal, &planned, &Default::default(), need);
            min.count(&ideal, planned.into_iter().chain(spare))
        }
        _ => targets.reachable,
    };
    let planned_by = if policy.write.cache.is_some() {
        "预期位置和写缓存加起来"
    } else {
        "预期位置"
    };
    if with_fallback < need {
        out.push(Warning {
            code: "min_copies_unreachable",
            text: format!(
                "保底 {need} 份（{counted}），而按现在的存储位置，{planned_by}{}最多只凑得出 {with_fallback} 份：写入会失败。",
                if fallback.is_some() {
                    "再加上备用存储位置"
                } else {
                    ""
                },
            ),
        });
    } else if targets.reachable < need {
        out.push(Warning {
            code: "min_copies_needs_fallback",
            text: format!(
                "保底 {need} 份（{counted}），而按现在的存储位置，{planned_by}最多只凑得出 {} 份，缺的要靠备用存储位置补：这些副本会一直留在备用存储位置上。",
                targets.reachable
            ),
        });
    } else if durable < need {
        out.push(Warning {
            code: "min_copies_needs_cache",
            text: format!(
                "保底 {need} 份（{counted}），预期位置最多只凑得出 {durable} 份，缺的要靠写缓存的副本补：这些缓存副本会一直受保护、不淘汰，占着写缓存所在的存储位置。"
            ),
        });
    }
    if targets.raised_by > 0 && targets.reachable >= need {
        // 说用户填的份数：写缓存所在的存储位置也被预期位置选中时，那一份直接写成持久副本，
        // 同时写的持久副本比填的多，但那不是为保底加的。
        let asked = match policy.write.concurrent_copies {
            Count::N(n) => n,
            Count::All => targets.at_once.iter().filter(|t| !t.cache).count() - targets.raised_by,
        };
        out.push(Warning {
            code: "concurrent_copies_raised",
            text: format!(
                "同时写 {asked} 份持久副本{}达不到保底 {need} 份（{counted}）：写入时会多写 {} 份持久副本。",
                if policy.write.cache.is_some() {
                    "加上写缓存"
                } else {
                    ""
                },
                targets.raised_by
            ),
        });
    }
    if cache_only >= need {
        out.push(Warning {
            code: "durability_window",
            text: format!(
                "写缓存的副本独自就能达到保底 {need} 份：回报写入完成时可能还没有持久副本，这时写缓存所在的盘损坏会丢数据。"
            ),
        });
    }
    out
}

impl PolicyProvider for StoredPolicy {
    fn policy_of(&self, _: BlobId) -> Policy {
        // 读不出来时退回最保守的一份，不让读写路径因此失败。
        get(&self.0).unwrap_or_else(|_| Policy::single_copy_anywhere())
    }
}

impl FallbackProvider for StoredFallback {
    fn fallback_locations(&self) -> Option<Selector> {
        // 读不出来时按没有设置算：数据不去用户没说的地方。
        load(&self.0).ok()?.fallback_selector()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::LocationId;

    fn change(f: impl FnOnce(&mut Change)) -> Change {
        let mut c = Change::default();
        f(&mut c);
        c
    }

    #[test]
    fn defaults_and_round_trip() {
        let meta = Meta::open_memory().unwrap();
        assert_eq!(get(&meta).unwrap(), Policy::single_copy_anywhere());
        assert_eq!(load(&meta).unwrap(), Settings::default());
        update(
            &meta,
            &change(|c| {
                c.copies = Some(3);
                c.spread_by = Some("disk".into());
            }),
        )
        .unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.expected_placement[0].count, Count::N(3));
        assert_eq!(p.expected_placement[0].spread_by.as_deref(), Some("disk"));
        // 分散键跟着份数走：只给份数就是不分散。
        update(&meta, &change(|c| c.copies = Some(2))).unwrap();
        assert_eq!(get(&meta).unwrap().expected_placement[0].spread_by, None);
        assert!(update(&meta, &change(|c| c.copies = Some(0))).is_err());

        update(
            &meta,
            &change(|c| {
                c.read_cache = Some("tier=ssd".into());
                c.write_cache = Some("tier=ssd".into());
                c.cache_ttl = Some(60);
            }),
        )
        .unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.read_cache.unwrap().ttl.as_secs(), 60);
        assert_eq!(
            p.write.cache.unwrap().clauses[0].selector,
            Selector::tag("tier", "ssd")
        );
        update(
            &meta,
            &change(|c| {
                c.read_cache = Some(String::new());
                c.write_cache = Some(String::new());
            }),
        )
        .unwrap();
        let p = get(&meta).unwrap();
        assert!(p.read_cache.is_none() && p.write.cache.is_none());
        assert!(update(&meta, &change(|c| c.read_cache = Some("bad".into()))).is_err());
    }

    #[test]
    fn min_copies_and_concurrent_copies_are_stored_and_checked_as_a_whole() {
        let meta = Meta::open_memory().unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.min_copies, MinCopies::of(1));
        assert_eq!(p.write.concurrent_copies, Count::All);

        update(
            &meta,
            &change(|c| {
                c.min_copies = Some(2);
                c.count_by = Some("disk".into());
                c.concurrent_copies = Some(Count::N(3));
            }),
        )
        .unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.min_copies, MinCopies::of(2).counted_by("disk"));
        assert_eq!(p.write.concurrent_copies, Count::N(3));
        // 只改一项，其余保持。
        update(&meta, &change(|c| c.count_by = Some(String::new()))).unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.min_copies, MinCopies::of(2));
        assert_eq!(p.write.concurrent_copies, Count::N(3));

        assert!(update(&meta, &change(|c| c.min_copies = Some(0))).is_err());
        assert!(update(&meta, &change(|c| c.count_by = Some("disk=a".into()))).is_err());
        // 没有写缓存时不能是 0 份；出错时什么都不改，同一次里别的项也不生效。
        let before = load(&meta).unwrap();
        let err = update(
            &meta,
            &change(|c| {
                c.concurrent_copies = Some(Count::N(0));
                c.min_copies = Some(5);
            }),
        )
        .unwrap_err();
        assert!(err.to_string().contains("写缓存"), "{err}");
        assert_eq!(load(&meta).unwrap(), before);
        // 配了写缓存就可以；之后去掉写缓存而份数还是 0 同样不行。
        update(
            &meta,
            &change(|c| {
                c.concurrent_copies = Some(Count::N(0));
                c.write_cache = Some("tier=ssd".into());
            }),
        )
        .unwrap();
        assert_eq!(get(&meta).unwrap().write.concurrent_copies, Count::N(0));
        assert!(update(&meta, &change(|c| c.write_cache = Some(String::new()))).is_err());
        update(
            &meta,
            &change(|c| {
                c.write_cache = Some(String::new());
                c.concurrent_copies = Some(Count::All);
            }),
        )
        .unwrap();

        let text = describe(&meta).unwrap();
        assert!(
            text.contains("保底 2 份，按存储位置计；同时写持久副本 全部"),
            "{text}"
        );
        assert_eq!(parse_concurrent_copies("all"), Some(Count::All));
        assert_eq!(parse_concurrent_copies("2"), Some(Count::N(2)));
        assert_eq!(parse_concurrent_copies("0"), Some(Count::N(0)));
        assert_eq!(parse_concurrent_copies("x"), None);
        assert_eq!(parse_concurrent_copies("-1"), None);
    }

    fn loc(n: u8) -> LocationInfo {
        LocationInfo::new(LocationId([n; 16]), &format!("l{n}"))
    }

    fn settings(f: impl FnOnce(&mut Settings)) -> Policy {
        let mut s = Settings::default();
        f(&mut s);
        s.validate().unwrap();
        s.policy()
    }

    fn codes(policy: &Policy, locations: &[LocationInfo]) -> Vec<&'static str> {
        warnings(policy, None, locations)
            .into_iter()
            .map(|w| w.code)
            .collect()
    }

    #[test]
    fn saving_points_out_min_copies_that_the_configuration_cannot_reach() {
        let two = [loc(1).tag("disk", "a"), loc(2).tag("disk", "a")];
        // 默认策略没有可提示的。
        assert!(codes(&settings(|_| {}), &two).is_empty());
        // 预期位置一份、保底两份，没有写缓存：写入会失败。
        let p = settings(|s| s.min_copies = 2);
        assert_eq!(codes(&p, &two), vec!["min_copies_unreachable"]);
        assert!(warnings(&p, None, &two)[0].text.contains("凑得出 1 份"));
        // 两份都在同一块盘上、按盘计两份：同样凑不够。
        let p = settings(|s| {
            s.copies = 2;
            s.min_copies = 2;
            s.count_by = Some("disk".into());
        });
        assert_eq!(codes(&p, &two), vec!["min_copies_unreachable"]);
        // 按存储位置计就够了。
        let p = settings(|s| {
            s.copies = 2;
            s.min_copies = 2;
        });
        assert!(codes(&p, &two).is_empty());
        // 存储位置暂时离线、写满不算矛盾：按配置算。
        let mut down = two.clone();
        down[1].observed = crate::placement::ObservedState::Offline;
        down[0].free = Some(0);
        assert!(codes(&p, &down).is_empty());
        // 还没有存储位置时不提示。
        assert!(codes(&settings(|s| s.min_copies = 3), &[]).is_empty());
    }

    #[test]
    fn the_fallback_setting_is_stored_normalised_and_checked() {
        let meta = Meta::open_memory().unwrap();
        assert_eq!(load(&meta).unwrap().fallback, None);
        assert!(
            StoredFallback(Arc::new(Meta::open_memory().unwrap()))
                .fallback_locations()
                .is_none()
        );
        let s = update(
            &meta,
            &change(|c| c.fallback = Some(" media=hdd , place=home ".into())),
        )
        .unwrap();
        assert_eq!(s.fallback.as_deref(), Some("media=hdd,place=home"));
        assert_eq!(
            load(&meta).unwrap().fallback_selector(),
            Some(Selector::tag("media", "hdd").and("place", "home"))
        );
        assert!(s.describe().ends_with("备用存储位置 media=hdd,place=home"));
        // 它不属于策略。
        assert_eq!(get(&meta).unwrap(), Policy::single_copy_anywhere());
        // 写法不对：什么都不改。
        for bad in ["media", "=hdd", "media=hdd,", "media=hdd,,a=b"] {
            assert!(
                update(
                    &meta,
                    &change(|c| {
                        c.fallback = Some(bad.into());
                        c.copies = Some(2);
                    })
                )
                .is_err(),
                "{bad}"
            );
        }
        assert_eq!(load(&meta).unwrap().copies, 1);
        assert_eq!(
            load(&meta).unwrap().fallback.as_deref(),
            Some("media=hdd,place=home")
        );
        // 不给就不改，空串表示不用。
        update(&meta, &change(|c| c.copies = Some(2))).unwrap();
        assert!(load(&meta).unwrap().fallback.is_some());
        update(&meta, &change(|c| c.fallback = Some(String::new()))).unwrap();
        assert_eq!(load(&meta).unwrap().fallback, None);
        assert!(
            load(&meta)
                .unwrap()
                .describe()
                .ends_with("备用存储位置 不用")
        );
    }

    #[test]
    fn saving_points_out_what_the_fallback_locations_change() {
        let three = [
            loc(1).tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b").tag("spare", "y"),
        ];
        let spare = Selector::tag("spare", "y");
        let codes = |p: &Policy, f: Option<&Selector>| -> Vec<&'static str> {
            warnings(p, f, &three).into_iter().map(|w| w.code).collect()
        };
        // 预期位置一份（只在 a 盘上）、保底两份按盘计：没有备用存储位置时写入会失败；
        // 有了就靠它补，副本会一直留在那里。
        let mut p = settings(|s| {
            s.min_copies = 2;
            s.count_by = Some("disk".into());
        });
        p.expected_placement[0].selector = Selector::tag("disk", "a");
        assert_eq!(codes(&p, None), vec!["min_copies_unreachable"]);
        assert_eq!(codes(&p, Some(&spare)), vec!["min_copies_needs_fallback"]);
        let w = warnings(&p, Some(&spare), &three);
        assert!(
            w[0].text.contains("一直留在备用存储位置上"),
            "{}",
            w[0].text
        );
        // 备用存储位置和预期位置在同一块盘上：算不上多一份，仍会失败。
        let same_disk = Selector::tag("disk", "a");
        assert_eq!(codes(&p, Some(&same_disk)), vec!["min_copies_unreachable"]);
        assert!(
            warnings(&p, Some(&same_disk), &three)[0]
                .text
                .contains("再加上备用存储位置最多只凑得出 1 份")
        );
        // 备用存储位置离线不算矛盾：按配置算。
        let mut down = three.clone();
        down[2].observed = crate::placement::ObservedState::Offline;
        assert_eq!(
            warnings(&p, Some(&spare), &down)
                .into_iter()
                .map(|w| w.code)
                .collect::<Vec<_>>(),
            vec!["min_copies_needs_fallback"]
        );
        // 选择器没有匹配任何存储位置：多半写错了。
        let typo = Selector::tag("spare", "yes");
        assert_eq!(
            codes(&p, Some(&typo)),
            vec!["fallback_no_match", "min_copies_unreachable"]
        );
        // 预期位置自己就够：备用存储位置用不上，不提示。
        assert!(codes(&settings(|_| {}), Some(&spare)).is_empty());
    }

    #[test]
    fn saving_points_out_a_concurrent_count_below_what_min_copies_needs() {
        let three = [loc(1), loc(2), loc(3)];
        let p = settings(|s| {
            s.copies = 3;
            s.min_copies = 2;
            s.concurrent_copies = Count::N(1);
        });
        let w = warnings(&p, None, &three);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].code, "concurrent_copies_raised");
        assert!(
            w[0].text.contains("同时写 1 份") && w[0].text.contains("会多写 1 份"),
            "{}",
            w[0].text
        );
        // 份数够了就不提示。
        let p = settings(|s| {
            s.copies = 3;
            s.min_copies = 2;
            s.concurrent_copies = Count::N(2);
        });
        assert!(codes(&p, &three).is_empty());
        // 写缓存所在的存储位置也被预期位置选中：那一份直接写成持久副本，提示里说的仍是填的份数。
        let two = [loc(1).tag("tier", "ssd"), loc(2)];
        let p = settings(|s| {
            s.copies = 2;
            s.min_copies = 2;
            s.write_cache = Some("tier=ssd".into());
            s.concurrent_copies = Count::N(0);
        });
        let w = warnings(&p, None, &two);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].text.contains("同时写 0 份") && w[0].text.contains("会多写 1 份"),
            "{}",
            w[0].text
        );
    }

    #[test]
    fn saving_points_out_reliance_on_the_write_cache() {
        let locs = [loc(1), loc(2), loc(3).tag("tier", "ssd")];
        // 只写写缓存、保底一份：有持久性窗口。
        let p = settings(|s| {
            s.write_cache = Some("tier=ssd".into());
            s.concurrent_copies = Count::N(0);
        });
        assert_eq!(codes(&p, &locs), vec!["durability_window"]);
        // 保底两份：写缓存一份，还要直接写一份持久副本；不再有窗口。
        let p = settings(|s| {
            s.copies = 2;
            s.min_copies = 2;
            s.write_cache = Some("tier=ssd".into());
            s.concurrent_copies = Count::N(0);
        });
        assert_eq!(codes(&p, &locs), vec!["concurrent_copies_raised"]);
        // 预期位置只有一份、保底两份：靠写缓存的副本补足，它会一直留着。
        let p = settings(|s| {
            s.min_copies = 2;
            s.write_cache = Some("tier=ssd".into());
        });
        assert_eq!(codes(&p, &locs), vec!["min_copies_needs_cache"]);
    }
}
