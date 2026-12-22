//! 放置设置的接口：起了名字的副本要求、绑定、文件系统级设置、备用存储位置。
//!
//! `GET /api/policy` 给出整套设置和版本号。`POST /api/policy/change?op=…&action=preview|save`
//! 预览或保存一次改动：要改的那一组（副本要求的名字和全部条目、一条绑定的条件和各部分、文件
//! 系统级设置）放在表单编码的请求体里，`op`、`id`、`version` 在查询串里。保存时 `version` 必须
//! 是读出设置时的版本号，设置在这期间被别处改过就拒绝（409），保存的总是预览过的那一份改动。

use filestore_core::placement::{
    Count, DesiredState, LocationInfo, LocationNames, Locations, MinCopies,
    ReplicaRequirementClause, Selector,
};
use filestore_core::policy_preview::{self, Fewer, Later, Preview};
use filestore_core::policy_store::{
    self, ConfigChange, PolicyConfig, PolicyParts, ReadPart, RequirementId, WritePart,
};
use filestore_core::storage::LocationId;

use crate::http::{Request, Response, read_form};
use crate::{R, Services, bad, json, need_post};

fn count_json(c: Count) -> String {
    match c {
        Count::All => json::string("all"),
        Count::N(n) => n.to_string(),
    }
}

fn opt_id(id: Option<RequirementId>) -> String {
    id.map_or("null".into(), |i| i.to_string())
}

/// 策略的几个部分：没有给出的是 null。
pub(crate) fn parts_json(p: &PolicyParts) -> String {
    json::object(&[
        ("expected_placement", opt_id(p.expected_placement)),
        (
            "min_copies",
            p.min_copies.as_ref().map_or("null".into(), |m| {
                json::object(&[
                    ("copies", m.copies.to_string()),
                    ("count_by", json::opt_string(m.count_by.as_deref())),
                ])
            }),
        ),
        (
            "read",
            p.read.as_ref().map_or("null".into(), |r| {
                json::object(&[("cache", opt_id(r.cache)), ("ttl", r.ttl.to_string())])
            }),
        ),
        (
            "write",
            p.write.as_ref().map_or("null".into(), |w| {
                json::object(&[
                    ("concurrent_copies", count_json(w.concurrent_copies)),
                    ("cache", opt_id(w.cache)),
                    ("ttl", w.ttl.to_string()),
                ])
            }),
        ),
    ])
}

/// 点名的存储位置：id、现在的名字，已经移除的没有名字、`removed` 为真。按标签的选择器是 null，
/// 这时看 `selector`。
pub(crate) fn named_json(sel: &Selector, names: &LocationNames) -> String {
    match sel {
        Selector::Tags(_) => "null".into(),
        Selector::Named(ids) => json::array(
            ids.iter()
                .map(|id| {
                    let name = names.get(*id);
                    json::object(&[
                        ("id", json::string(&id.to_string())),
                        ("name", json::opt_string(name)),
                        ("removed", name.is_none().to_string()),
                    ])
                })
                .collect(),
        ),
    }
}

fn matched(sel: &Selector, locs: &[LocationInfo]) -> String {
    json::array(
        locs.iter()
            // 待启用的还不算。
            .filter(|l| l.desired != DesiredState::Pending && sel.matches(l))
            .map(|l| json::string(&l.name))
            .collect(),
    )
}

fn tags_json(tags: &[(String, String)]) -> String {
    json::array(
        tags.iter()
            .map(|(k, v)| json::object(&[("key", json::string(k)), ("value", json::string(v))]))
            .collect(),
    )
}

/// 持久副本会变少的文件；没有是 null。
pub(crate) fn fewer_json(f: Option<&Fewer>) -> String {
    f.map_or("null".into(), |f| {
        json::object(&[
            ("files", f.files.to_string()),
            ("from", f.from.to_string()),
            ("to", f.to.to_string()),
        ])
    })
}

/// 现在留着、以后才移除的多余副本；没有是 null。
pub(crate) fn later_json(l: Option<&Later>) -> String {
    l.map_or("null".into(), |l| {
        json::object(&[
            ("bytes", l.bytes.to_string()),
            (
                "waiting",
                json::array(l.waiting.iter().map(|n| json::string(n)).collect()),
            ),
            ("on_hold", l.on_hold.to_string()),
        ])
    })
}

/// `can_fill`：改的是副本要求时，改完的每个条目按配置凑不凑得满，按顺序；别的改动是 null。
fn preview_json(p: &Preview, can_fill: Option<&[bool]>) -> String {
    json::object(&[
        ("file_count", p.files.to_string()),
        ("orphan_blob_count", p.orphan_blobs.to_string()),
        ("copy_bytes", p.copy_bytes.to_string()),
        (
            "routes",
            json::array(
                p.routes
                    .iter()
                    .map(|r| {
                        json::object(&[
                            ("from", json::opt_string(r.from.as_deref())),
                            ("to", json::string(&r.to)),
                            ("bytes", r.bytes.to_string()),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("reclaim_bytes", p.reclaim_bytes.to_string()),
        (
            "reclaim_from",
            json::array(
                p.reclaim_from
                    .iter()
                    .map(|(l, b)| {
                        json::object(&[("location", json::string(l)), ("bytes", b.to_string())])
                    })
                    .collect(),
            ),
        ),
        ("fewer", fewer_json(p.fewer.as_ref())),
        ("later", later_json(p.later.as_ref())),
        (
            "short",
            json::array(
                p.short
                    .iter()
                    .map(|s| {
                        json::object(&[
                            ("location", json::string(&s.location)),
                            ("need", s.need.to_string()),
                            ("room", json::opt_u64(s.room)),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "conflicts",
            json::array(p.conflicts.iter().map(|c| json::string(c)).collect()),
        ),
        (
            "can_fill",
            can_fill.map_or("null".into(), |c| {
                json::array(c.iter().map(bool::to_string).collect())
            }),
        ),
    ])
}

fn err(e: impl ToString) -> (u16, String) {
    let m = e.to_string();
    if m.contains("被别处改过") {
        (409, m)
    } else {
        (400, m)
    }
}

/// 整套设置：`GET /api/policy`，保存之后也回它。
fn state(svc: &Services, version: &str, config: &PolicyConfig) -> Result<String, (u16, String)> {
    let locs = svc.live.locations();
    let fallback = policy_store::fallback(&svc.meta).map_err(err)?;
    let names = LocationNames::from(locs.as_slice());
    let counted = crate::counts::binding_hits(svc, version, config);
    let counted = counted.ok_or((500, "数不出绑定命中的文件".to_string()))?;
    let (hits, unmatched) = &counted.value;
    let survey = crate::counts::survey(svc, false);
    let (on_fallback, on_fallback_bytes) = survey.as_ref().map_or((0, 0), |s| s.value.fallback);
    let policy = config.fs_level_policy().map_err(err)?;
    let warnings = policy_store::warnings(&policy, fallback.as_ref(), &locs)
        .iter()
        .map(|w| {
            json::object(&[
                ("code", json::string(w.code)),
                ("text", json::string(&w.text)),
            ])
        })
        .collect();
    let requirements = config
        .requirements
        .iter()
        .map(|r| {
            json::object(&[
                ("id", r.id.to_string()),
                ("name", json::string(&r.name)),
                (
                    "clauses",
                    json::array(
                        r.clauses
                            .iter()
                            .map(|c| {
                                json::object(&[
                                    ("count", count_json(c.count)),
                                    // 点名的没有条件，是 null：空串是任意存储位置。
                                    (
                                        "selector",
                                        json::opt_string(c.selector.conditions_text().as_deref()),
                                    ),
                                    ("named", named_json(&c.selector, &names)),
                                    ("spread_by", json::opt_string(c.spread_by.as_deref())),
                                    ("matched", matched(&c.selector, &locs)),
                                    ("can_fill", policy_store::can_fill(c, &locs).to_string()),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "used_by",
                    json::array(
                        config
                            .used_by(r.id)
                            .iter()
                            .map(|u| json::string(u))
                            .collect(),
                    ),
                ),
            ])
        })
        .collect();
    let bindings = config
        .bindings
        .iter()
        .enumerate()
        .map(|(i, b)| {
            json::object(&[
                ("id", b.id.to_string()),
                ("condition", tags_json(&b.condition)),
                ("parts", parts_json(&b.parts)),
                ("file_count", hits.get(i).copied().unwrap_or(0).to_string()),
            ])
        })
        .collect();
    Ok(json::object(&[
        ("version", json::string(version)),
        ("requirements", json::array(requirements)),
        ("bindings", json::array(bindings)),
        ("fs_level", parts_json(&config.fs_level)),
        // 各条绑定和文件系统级设置的文件数是什么时候的（毫秒）：文件很多时不是每次都现数。
        ("files_counted_at", counted.at_ms.to_string()),
        ("fs_level_file_count", unmatched.to_string()),
        // 按标签的写在 `fallback`，点名的在 `fallback_named`；两个都是 null 就是不用。
        (
            "fallback",
            json::opt_string(
                fallback
                    .as_ref()
                    .and_then(Selector::conditions_text)
                    .as_deref(),
            ),
        ),
        (
            "fallback_named",
            fallback
                .as_ref()
                .map_or("null".into(), |s| named_json(s, &names)),
        ),
        (
            "fallback_matched",
            fallback
                .as_ref()
                .map_or("[]".into(), |sel| matched(sel, &locs)),
        ),
        // 下面两个数是什么时候的（毫秒）。
        (
            "fallback_counted_at",
            json::opt_u64(survey.as_ref().map(|s| s.at_ms)),
        ),
        ("fallback_object_count", on_fallback.to_string()),
        ("fallback_bytes", on_fallback_bytes.to_string()),
        ("warnings", json::array(warnings)),
    ]))
}

pub(crate) fn get(svc: &Services) -> R {
    let (version, config) = policy_store::snapshot(&svc.meta).map_err(err)?;
    Ok(Response::json(200, state(svc, &version, &config)?))
}

/// 请求体里的一组字段。
struct Form(Vec<(String, String)>);

impl Form {
    /// 只该出现一次的字段；出现几次时后面的算。
    fn one(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .rfind(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn all(&self, key: &str) -> Vec<&str> {
        self.0
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn number<T: std::str::FromStr>(
        &self,
        key: &str,
        what: &str,
    ) -> Result<Option<T>, (u16, String)> {
        self.one(key)
            .map(|v| v.trim().parse().map_err(|_| bad(format!("{what}：{v}"))))
            .transpose()
    }

    /// 引用的副本要求：编号，空表示不用。
    fn requirement(&self, key: &str) -> Result<Option<RequirementId>, (u16, String)> {
        match self.one(key).map(str::trim) {
            None | Some("") => Ok(None),
            Some(v) => v
                .parse()
                .map(Some)
                .map_err(|_| bad(format!("{key} 要是副本要求的编号：{v}"))),
        }
    }

    /// 点名的存储位置：逗号分隔的 id。是不是还在由保存和预览核对。
    fn named(ids: &str) -> Result<Selector, (u16, String)> {
        ids.split(',')
            .map(|s| {
                LocationId::parse(s.trim())
                    .ok_or_else(|| bad(format!("点名存储位置要写它们的 id，用逗号分隔：{ids}")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Selector::named)
    }

    /// 副本要求的条目：`count`、`selector`、`spread_by`、`named` 按顺序一一对应。`named` 是点名的
    /// 存储位置的 id，不是空的时候 `selector` 要空着；都按标签时可以整个不给。
    fn clauses(&self) -> Result<Vec<ReplicaRequirementClause>, (u16, String)> {
        let (counts, selectors, spreads) = (
            self.all("count"),
            self.all("selector"),
            self.all("spread_by"),
        );
        if selectors.len() != counts.len() || spreads.len() != counts.len() {
            return Err(bad("每个条目都要有 count、selector、spread_by 三项"));
        }
        let mut named = self.all("named");
        if named.is_empty() {
            named = vec![""; counts.len()];
        } else if named.len() != counts.len() {
            return Err(bad("给了 named 时每个条目都要有一项，按标签的留空"));
        }
        counts
            .iter()
            .zip(&selectors)
            .zip(&spreads)
            .zip(&named)
            .map(|(((n, sel), spread), named)| {
                let count = match n.trim() {
                    "all" => Count::All,
                    n => Count::N(
                        n.parse()
                            .map_err(|_| bad(format!("条目的份数要是正整数或 all：{n}")))?,
                    ),
                };
                let selector = match (sel.trim(), named.trim()) {
                    (sel, "") => policy_store::parse_clause_selector(sel).map_err(err)?,
                    ("", ids) => Self::named(ids)?,
                    _ => return Err(bad("一个条目不能既写存储位置条件又点名存储位置")),
                };
                Ok(ReplicaRequirementClause {
                    count,
                    selector,
                    spread_by: Some(spread.trim().to_string()).filter(|s| !s.is_empty()),
                })
            })
            .collect()
    }

    /// 策略的几个部分：给了 `placement` 才有预期位置；给了 `min_copies` 才有保底份数；
    /// `read=1` 才有读策略，`write=1` 才有写策略。
    fn parts(&self) -> Result<PolicyParts, (u16, String)> {
        let mut p = PolicyParts::default();
        if self.one("placement").is_some() {
            p.expected_placement = Some(
                self.requirement("placement")?
                    .ok_or_else(|| bad("预期位置要选一个副本要求"))?,
            );
        }
        if let Some(n) = self.number::<usize>("min_copies", "保底份数要是正整数")? {
            p.min_copies = Some(MinCopies {
                copies: n,
                count_by: self
                    .one("count_by")
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty()),
            });
        }
        if self.one("read") == Some("1") {
            p.read = Some(ReadPart {
                cache: self.requirement("read_cache")?,
                ttl: self
                    .number("read_ttl", "读缓存的有效期要是秒数")?
                    .unwrap_or(policy_store::DEFAULT_CACHE_TTL),
            });
        }
        if self.one("write") == Some("1") {
            p.write = Some(WritePart {
                concurrent_copies: match self.one("concurrent_copies") {
                    None => Count::All,
                    Some(v) => policy_store::parse_concurrent_copies(v)
                        .ok_or_else(|| bad("同时写几份持久副本要是非负整数或 all"))?,
                },
                cache: self.requirement("write_cache")?,
                ttl: self
                    .number("write_ttl", "写缓存的有效期要是秒数")?
                    .unwrap_or(policy_store::DEFAULT_CACHE_TTL),
            });
        }
        Ok(p)
    }

    fn condition(&self) -> Result<Vec<(String, String)>, (u16, String)> {
        policy_store::parse_condition(self.one("condition").unwrap_or_default()).map_err(err)
    }
}

fn id(req: &Request) -> Result<i64, (u16, String)> {
    let v = crate::param(req, "id")?;
    v.parse().map_err(|_| bad(format!("id 要是编号：{v}")))
}

/// 放在请求体里的字段。
const BODY_FIELDS: &[&str] = &[
    "name",
    "count",
    "selector",
    "named",
    "spread_by",
    "placement",
    "min_copies",
    "count_by",
    "read",
    "read_cache",
    "read_ttl",
    "write",
    "concurrent_copies",
    "write_cache",
    "write_ttl",
    "fallback",
    "fallback_named",
    "condition",
    "order",
    "clear",
];

/// `POST /api/policy/change`：预览或保存一次改动。
pub(crate) fn change(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    let op = crate::param(req, "op")?.to_string();
    let save = match req.query.get("action").map(String::as_str) {
        Some("save") => true,
        Some("preview") | None => false,
        Some(v) => return Err(bad(format!("action 只能是 preview 或 save：{v}"))),
    };
    // 删除只看查询串里的编号，不读请求体。
    let form = if matches!(op.as_str(), "delete_requirement" | "delete_binding") {
        Form(Vec::new())
    } else {
        crate::http::refuse_in_query(req, BODY_FIELDS)?;
        Form(read_form(req)?)
    };
    let (version, before) = policy_store::snapshot(&svc.meta).map_err(err)?;
    if save && req.query.get("version") != Some(&version) {
        return Err((409, "放置设置在这期间被别处改过，请重新查看后再改".into()));
    }
    // 备用存储位置不属于策略，和文件系统级设置一起改。
    let mut fallback: Option<Option<Selector>> = None;
    let change = match op.as_str() {
        "create_requirement" => ConfigChange::CreateRequirement {
            name: form.one("name").unwrap_or_default().to_string(),
            clauses: form.clauses()?,
        },
        "update_requirement" => {
            let id = id(req)?;
            let named = |r: &policy_store::NamedRequirement| {
                r.clauses
                    .iter()
                    .any(|c| c.selector.named_ids().next().is_some())
            };
            // 不知道有 `named` 的客户端把读到的条目原样写回来，点名的会变成任意存储位置。
            if form.all("named").is_empty() && before.requirement(id).is_some_and(named) {
                return Err(bad(
                    "这个副本要求里有点名存储位置的条目：每个条目都要给 named（点名的 id，按标签的留空），不给会把点名改成任意存储位置",
                ));
            }
            ConfigChange::UpdateRequirement {
                id,
                name: form.one("name").unwrap_or_default().to_string(),
                clauses: form.clauses()?,
            }
        }
        "delete_requirement" => ConfigChange::DeleteRequirement(id(req)?),
        "set_fs_level" => {
            // 一个部分都不给、也不改备用存储位置，就是把文件系统级设置全部改回内置默认：
            // 要明说，免得空的请求体做成这件事。
            let given = ["placement", "min_copies", "read", "write"]
                .iter()
                .any(|k| form.one(k).is_some())
                || ["fallback", "fallback_named"]
                    .iter()
                    .any(|k| form.one(k).is_some_and(|v| !v.trim().is_empty()));
            if !given && form.one("clear") != Some("1") {
                return Err(bad(
                    "没有给出任何部分：要把文件系统级设置全部改回内置默认，另给 clear=1",
                ));
            }
            // 标签条件写在 `fallback`，点名的 id 写在 `fallback_named`；给了而两个都空就是不用。
            let (by_tag, named) = (form.one("fallback"), form.one("fallback_named"));
            let now = policy_store::fallback(&svc.meta).map_err(err)?;
            if named.is_none()
                && by_tag.is_some()
                && now.is_some_and(|s| s.named_ids().next().is_some())
            {
                return Err(bad(
                    "备用存储位置现在是点名的：改它要同时给 fallback_named（改成按标签或不用时留空）",
                ));
            }
            if by_tag.is_some() || named.is_some() {
                let text = |v: Option<&str>| v.unwrap_or_default().trim().to_string();
                fallback = Some(match (text(by_tag).as_str(), text(named).as_str()) {
                    ("", "") => None,
                    (v, "") => Some(policy_store::parse_selector(v).map_err(err)?),
                    ("", ids) => Some(Form::named(ids)?),
                    _ => {
                        return Err(bad("备用存储位置不能既写存储位置条件又点名存储位置"));
                    }
                });
            }
            ConfigChange::SetFsLevel(form.parts()?)
        }
        "add_binding" => ConfigChange::AddBinding {
            condition: form.condition()?,
            parts: form.parts()?,
        },
        "update_binding" => ConfigChange::UpdateBinding {
            id: id(req)?,
            condition: form.condition()?,
            parts: form.parts()?,
        },
        "delete_binding" => ConfigChange::DeleteBinding(id(req)?),
        "reorder_bindings" => ConfigChange::ReorderBindings(
            form.one("order")
                .unwrap_or_default()
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| {
                    s.trim()
                        .parse()
                        .map_err(|_| bad(format!("order 要是逗号分隔的绑定编号：{s}")))
                })
                .collect::<Result<_, _>>()?,
        ),
        other => return Err(bad(format!("不认识的改动：{other}"))),
    };
    let after = before.apply(&change).map_err(err)?;
    let locs = svc.live.locations();
    let selector = match &fallback {
        Some(v) => v.clone(),
        None => policy_store::fallback(&svc.meta).map_err(err)?,
    };
    let preview = policy_preview::preview(&svc.meta, &locs, selector.as_ref(), &before, &after)
        .map_err(err)?;
    let can_fill: Option<Vec<bool>> = match &change {
        ConfigChange::CreateRequirement { clauses, .. }
        | ConfigChange::UpdateRequirement { clauses, .. } => {
            let fills = clauses.iter().map(|c| policy_store::can_fill(c, &locs));
            Some(fills.collect())
        }
        _ => None,
    };
    let preview = preview_json(&preview, can_fill.as_deref());
    if !save {
        return Ok(Response::json(200, json::object(&[("preview", preview)])));
    }
    let new_fallback = fallback.as_ref().map(Option::as_ref);
    let saved = policy_store::commit(&svc.meta, &version, &after, new_fallback).map_err(err)?;
    let new_id = match &change {
        ConfigChange::CreateRequirement { name, .. } => saved.requirement_named(name).map(|r| r.id),
        ConfigChange::AddBinding { .. } => saved.bindings.last().map(|b| b.id),
        _ => None,
    };
    let (version, config) = policy_store::snapshot(&svc.meta).map_err(err)?;
    Ok(Response::json(
        200,
        json::object(&[
            ("preview", preview),
            ("new_id", new_id.map_or("null".into(), |i| i.to_string())),
            ("policy", state(svc, &version, &config)?),
        ]),
    ))
}
