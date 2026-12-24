//! 一个文件的详情：属性、标签、策略、放置状态、存储结构，和对它的核对。

use filestore_core::data::{
    BlobId, FallbackReason, MinCopiesStatus, ReplicaCheck, TileCheck, VerifyPhase, VerifyReport,
};
use filestore_core::naming::path::resolve;
use filestore_core::naming::{Attr, Entry, Ino, Kind, RuleTag, TagOrigin};
use filestore_core::placement::Count;
use filestore_core::storage::LocationId;

use crate::files_api::{Names, entry_json, readable_name};
use crate::http::{Request, Response};
use crate::params::{need_post, param};
use crate::reply::{R, bad, fs_err};
use crate::{Services, json};

/// 保底份数的达成情况。`with_key` 时带上计数键（按存储位置数时是 `null`）。
pub(crate) fn min_copies_json(m: &MinCopiesStatus, with_key: bool) -> String {
    let mut fields = vec![("required", m.required.to_string())];
    if with_key {
        fields.push((
            "count_by",
            m.count_by.as_deref().map_or("null".into(), json::string),
        ));
    }
    fields.push(("have", m.have.to_string()));
    fields.push(("cache", m.cache.to_string()));
    json::object(&fields)
}

pub(crate) fn file_at(svc: &Services, req: &Request) -> Result<(String, Attr), (u16, String)> {
    let ctx = svc.fs.admin_ctx();
    let path = param(req, "path")?;
    let ino = resolve(&svc.fs, &ctx, path).map_err(fs_err)?;
    let attr = svc.fs.getattr(ino).map_err(fs_err)?;
    Ok((path.to_string(), attr))
}

fn count_json(c: Count) -> String {
    match c {
        Count::N(n) => n.to_string(),
        Count::All => json::string("all"),
    }
}

/// 副本为什么在备用存储位置上：`kind` 是 `by_configuration`（按配置持久副本要求和写缓存就凑不够）、
/// `unavailable`（`locations` 里的存储位置现在放不下新副本）或 `settled`（已经补上，等淘汰）。
fn fallback_reason_json(names: &Names, r: &FallbackReason) -> String {
    let (kind, locations): (&str, &[LocationId]) = match r {
        FallbackReason::ByConfiguration => ("by_configuration", &[]),
        FallbackReason::Unavailable(at) => ("unavailable", at),
        FallbackReason::Settled => ("settled", &[]),
    };
    json::object(&[
        ("kind", json::string(kind)),
        (
            "locations",
            json::array(
                locations
                    .iter()
                    .map(|id| json::string(&names.of(*id)))
                    .collect(),
            ),
        ),
    ])
}

/// 一个文件的详情：属性、放置状态、副本所在的存储位置、存储结构的概况。
/// 目录和其他类型只有属性，其余是 null。副本的每一行里，备用副本带 `placed_at`（这些备用副本里
/// 最早放下的时间，毫秒），别的是 null。
pub(crate) fn file(svc: &Services, req: &Request) -> R {
    let (path, attr) = file_at(svc, req)?;
    let names = Names::load(svc);
    let mut fields = vec![("entry", entry_json(svc, &names, &path, &attr))];
    let blob = svc.fs.blob_of(attr.ino).map_err(fs_err)?;
    let (mut placement, mut structure) = ("null".to_string(), "null".to_string());
    if let Some(blob) = blob {
        let p = svc.layer.placement_status(blob).map_err(fs_err)?;
        let clauses = p
            .clauses
            .iter()
            .map(|c| {
                let selector = &c.clause.selector;
                json::object(&[
                    ("count", count_json(c.clause.count)),
                    (
                        "selector",
                        json::opt_string(selector.conditions_text().as_deref()),
                    ),
                    ("named", crate::policy_api::named_json(selector, &names.0)),
                    (
                        "spread_by",
                        c.clause
                            .spread_by
                            .as_deref()
                            .map_or("null".into(), json::string),
                    ),
                    ("needed", c.needed.to_string()),
                    ("have", c.have.to_string()),
                    ("available", c.available.to_string()),
                    ("no_match", c.no_match.to_string()),
                    ("removed", c.removed.to_string()),
                    ("spread_key_missing", c.spread_key_missing.to_string()),
                ])
            })
            .collect();
        let replicas = p
            .replicas
            .iter()
            .map(|r| {
                json::object(&[
                    ("location", json::string(&names.of(r.location))),
                    ("location_id", json::string(&r.location.to_string())),
                    ("cache", r.cache.to_string()),
                    ("fallback", r.fallback.to_string()),
                    ("placed_at", json::opt_u64(r.placed_at)),
                    ("available", r.available.to_string()),
                    ("object_count", r.object_count.to_string()),
                ])
            })
            .collect();
        placement = json::object(&[
            ("object_count", p.object_count.to_string()),
            ("readable", json::string(readable_name(p.readable))),
            (
                "unreadable_object_count",
                p.unreadable_object_count.to_string(),
            ),
            (
                "cache_only_object_count",
                p.cache_only_object_count.to_string(),
            ),
            (
                "protected_cache_object_count",
                p.protected_cache_object_count.to_string(),
            ),
            ("fallback_object_count", p.fallback_object_count.to_string()),
            (
                "fallback_reason",
                p.fallback_reason
                    .as_ref()
                    .map_or("null".into(), |r| fallback_reason_json(&names, r)),
            ),
            ("min_copies", min_copies_json(&p.min_copies, true)),
            ("clauses", json::array(clauses)),
            ("replicas", json::array(replicas)),
            (
                "undecodable_object_count",
                p.undecodable_object_count.to_string(),
            ),
        ]);
        let s = svc.layer.blob_structure(blob).map_err(fs_err)?;
        let tiles = s
            .tiles
            .iter()
            .map(|t| {
                json::object(&[
                    ("index", t.index.to_string()),
                    ("slice_count", t.slice_count.to_string()),
                    ("readable", json::string(readable_name(t.readable))),
                    ("needs_compaction", t.needs_compaction.to_string()),
                ])
            })
            .collect();
        structure = json::object(&[
            ("blob_id", json::string(&s.blob.to_string())),
            // 已经存到存储位置上的长度；还在内存里没刷出的写入不算。
            ("length", s.length.to_string()),
            // 用到的 object 解开之后和存下的（一份副本）各多大。
            ("object_bytes", s.object_bytes.to_string()),
            ("stored_bytes", s.stored_bytes.to_string()),
            ("tile_size", s.tile_size.to_string()),
            ("max_object_size", s.max_object_size.to_string()),
            (
                "compact_slice_threshold",
                s.compact_slice_threshold.to_string(),
            ),
            ("tile_count", s.length.div_ceil(s.tile_size).to_string()),
            // 只列写过的 tile。
            ("tiles", json::array(tiles)),
        ]);
    }
    fields.push(("placement", placement));
    fields.push(("structure", structure));
    fields.push(("file_tags", tags_json(svc, attr.ino)?));
    fields.push((
        "policy",
        if attr.kind == Kind::File {
            policy_json(svc, &names, attr.ino)?
        } else {
            "null".into()
        },
    ));
    Ok(Response::json(200, json::object(&fields)))
}

/// 文件标签和各自的来源。
fn tags_json(svc: &Services, ino: Ino) -> Result<String, (u16, String)> {
    let tags = svc.fs.tags(&svc.fs.admin_ctx(), ino).map_err(fs_err)?;
    Ok(json::array(
        tags.iter()
            .map(|t| {
                json::object(&[
                    ("key", json::string(&t.key)),
                    ("value", json::string(&t.value)),
                    ("entry", json::string(t.source.entry.code())),
                    ("source_name", json::string(&t.source.name)),
                    ("note", json::string(&t.source.note)),
                    ("at", t.source.at.0.to_string()),
                    ("by_rule", t.source.rule.is_some().to_string()),
                    (
                        "rule_state",
                        json::opt_string(t.source.rule.map(|r| match r {
                            RuleTag::Live(_) => "live",
                            RuleTag::Orphaned(_) => "orphaned",
                            RuleTag::Deleted => "deleted",
                        })),
                    ),
                ])
            })
            .collect(),
    ))
}

/// 这个文件的策略：各部分的值写成一句话，以及来自哪里（第几条绑定、默认策略、内置默认）。
fn policy_json(svc: &Services, names: &Names, ino: Ino) -> Result<String, (u16, String)> {
    use filestore_core::policy_store::{self, Part, PartOrigin};
    let tags: filestore_core::placement::Tags = svc
        .fs
        .tags(&svc.fs.admin_ctx(), ino)
        .map_err(fs_err)?
        .into_iter()
        .map(|t| (t.key, t.value))
        .collect();
    let config = policy_store::config(&svc.meta).map_err(fs_err)?;
    let resolved = config.resolve(&tags).map_err(fs_err)?;
    let parts = Part::ALL
        .iter()
        .zip(resolved.origins)
        .map(|(part, origin)| {
            let (kind, number, condition, text) = match origin {
                PartOrigin::Binding(i, _) => {
                    let b = &config.bindings[i];
                    (
                        "binding",
                        (i + 1).to_string(),
                        json::string(&policy_store::condition_text(&b.condition)),
                        policy_store::part_text(&config, &b.parts, *part, &names.0),
                    )
                }
                PartOrigin::DefaultPolicy => (
                    "default_policy",
                    "null".into(),
                    "null".into(),
                    policy_store::part_text(&config, &config.default_policy, *part, &names.0),
                ),
                PartOrigin::Builtin => ("builtin", "null".into(), "null".into(), None),
            };
            let text = text.unwrap_or_else(|| policy_store::builtin_part_text(*part).into());
            json::object(&[
                ("part", json::string(part.code())),
                ("text", json::string(&text)),
                ("from", json::string(kind)),
                ("binding_number", number),
                ("binding_condition", condition),
            ])
        })
        .collect();
    Ok(json::array(parts))
}

/// 整组替换一个文件的标签：`POST /api/file/tags?path=…&entry=web|api`，请求体（表单编码）里
/// 每个 `tag` 是一条 `键=值`，另有来源的 `name`、`note`。没给 `entry` 按别的程序调用接口算。
/// 一个 `tag` 也没有时要另给 `clear=1`（请求体或查询串里）才清空，免得空的请求体清掉全部标签。
pub(crate) fn set_tags(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    crate::http::refuse_in_query(req, &["tag", "name", "note"])?;
    let (_, attr) = file_at(svc, req)?;
    let entry = match req.query.get("entry").map(String::as_str) {
        None | Some("api") => Entry::Api,
        Some("web") => Entry::Web,
        Some(v) => return Err(bad(format!("entry 只能是 web 或 api：{v}"))),
    };
    let form = crate::http::read_form(req)?;
    let get = |key: &str| {
        form.iter()
            .find(|(k, _)| k == key)
            .map_or(String::new(), |(_, v)| v.clone())
    };
    let mut tags = Vec::new();
    for (k, v) in &form {
        if k != "tag" {
            continue;
        }
        let (key, value) = v
            .split_once('=')
            .ok_or_else(|| bad(format!("标签要写成 键=值：{v}")))?;
        tags.push((key.to_string(), value.to_string()));
    }
    let clear = req.query.get("clear").map(String::as_str) == Some("1") || get("clear") == "1";
    match (tags.is_empty(), clear) {
        (true, false) => {
            return Err(bad(
                "请求体里没有标签：要清空一个文件的全部标签，另给 clear=1",
            ));
        }
        (false, true) => return Err(bad("给了标签又要求清空（clear=1），不知道要哪个")),
        _ => {}
    }
    let origin = TagOrigin {
        entry,
        name: get("name"),
        note: get("note"),
    };
    let changed = svc
        .fs
        .replace_tags(&svc.fs.admin_ctx(), attr.ino, &tags, &origin)
        .map_err(fs_err)?;
    Ok(Response::json(
        200,
        json::object(&[
            ("changed", changed.to_string()),
            ("file_tags", tags_json(svc, attr.ino)?),
        ]),
    ))
}

/// 一个 tile 的细节：slice 的叠层、指向的 object 和各自的副本（含最后核对时间）。
pub(crate) fn tile(svc: &Services, req: &Request) -> R {
    let (_, attr) = file_at(svc, req)?;
    let index: u64 = param(req, "index")?
        .parse()
        .map_err(|_| bad("index 要是非负整数"))?;
    let blob = svc
        .fs
        .blob_of(attr.ino)
        .map_err(fs_err)?
        .ok_or_else(|| bad("不是普通文件"))?;
    let names = Names::load(svc);
    let t = svc.layer.tile_detail(blob, index).map_err(fs_err)?;
    // 有核对（进行中或留着结果）时带上每份副本的核对状态；被完全遮住的 object 不核对，不带。
    let checks = svc.verify.replica_checks(blob);
    let slices = t
        .slices
        .iter()
        .map(|s| {
            json::object(&[
                ("seq", s.seq.to_string()),
                ("start", s.start.to_string()),
                ("length", s.length.to_string()),
                ("object_id", json::string(&s.object.to_string())),
                ("object_offset", s.object_offset.to_string()),
            ])
        })
        .collect();
    let objects = t
        .objects
        .iter()
        .map(|o| {
            let replicas = o
                .replicas
                .iter()
                .map(|r| {
                    let check = checks.as_ref().filter(|_| o.live_bytes > 0).map(|c| {
                        c.get(&(o.id, r.location))
                            .copied()
                            .unwrap_or(ReplicaCheck::Pending)
                    });
                    json::object(&[
                        ("location", json::string(&names.of(r.location))),
                        ("location_id", json::string(&r.location.to_string())),
                        ("cache", r.cache.to_string()),
                        ("fallback", r.fallback.to_string()),
                        ("available", r.available.to_string()),
                        ("verified_at", json::opt_u64(r.verified_at)),
                        (
                            "check",
                            check.map_or("null".into(), |c| json::string(replica_check_name(c))),
                        ),
                    ])
                })
                .collect();
            json::object(&[
                ("id", json::string(&o.id.to_string())),
                ("size", o.size.to_string()),
                ("stored_size", o.stored_size.to_string()),
                ("codec", json::string(o.codec.name())),
                // 副本完好、却解不开的原因；没有发现过是 null。
                ("undecodable", json::opt_string(o.undecodable.as_deref())),
                ("live_bytes", o.live_bytes.to_string()),
                ("checksum_algo", json::string("BLAKE3")),
                ("replicas", json::array(replicas)),
                // 被隔离的副本另外列：它们不算副本，上面的各种状态都不看它们。
                (
                    "quarantined",
                    json::array(
                        o.quarantined
                            .iter()
                            .map(|q| {
                                json::object(&[
                                    ("location", json::string(&names.of(q.location))),
                                    ("location_id", json::string(&q.location.to_string())),
                                    ("reason", json::string(q.reason.name())),
                                    ("at", q.at.to_string()),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ])
        })
        .collect();
    Ok(Response::json(
        200,
        json::object(&[
            ("index", t.index.to_string()),
            ("offset", t.offset.to_string()),
            ("length", t.length.to_string()),
            ("slices", json::array(slices)),
            ("objects", json::array(objects)),
        ]),
    ))
}

fn replica_check_name(c: ReplicaCheck) -> &'static str {
    match c {
        ReplicaCheck::Pending => "pending",
        ReplicaCheck::Checking => "checking",
        ReplicaCheck::Ok => "ok",
        ReplicaCheck::Missing => "missing",
        ReplicaCheck::Corrupt => "corrupt",
        ReplicaCheck::Unreachable => "unreachable",
        ReplicaCheck::Quarantined => "quarantined",
    }
}

fn verify_json(r: &VerifyReport, names: &Names) -> String {
    let phase = match r.phase {
        VerifyPhase::Idle => "idle",
        VerifyPhase::Running => "running",
        VerifyPhase::Cancelled => "cancelled",
        VerifyPhase::Done => "done",
    };
    let tiles = r
        .tiles
        .iter()
        .map(|(index, check)| {
            let check = match check {
                TileCheck::Problem => "problem",
                TileCheck::Refill => "refill",
                TileCheck::Unreachable => "unreachable",
                TileCheck::Checking => "checking",
                TileCheck::Pending => "pending",
                TileCheck::Ok => "ok",
            };
            json::object(&[("index", index.to_string()), ("check", json::string(check))])
        })
        .collect();
    let problems = r
        .problems
        .iter()
        .map(|p| {
            json::object(&[
                ("tile", p.tile.to_string()),
                ("object_id", json::string(&p.object.to_string())),
                ("location", json::string(&names.of(p.location))),
                ("location_id", json::string(&p.location.to_string())),
                ("state", json::string(replica_check_name(p.state))),
                ("has_good", p.has_good.to_string()),
                ("waiting", p.waiting.to_string()),
                (
                    "unopened",
                    p.unopened.as_deref().map_or("null".into(), json::string),
                ),
                ("quarantined", p.quarantined.to_string()),
                ("held", p.held.to_string()),
            ])
        })
        .collect();
    json::object(&[
        ("phase", json::string(phase)),
        (
            "plan",
            json::object(&[
                ("replica_count", r.replica_count.to_string()),
                ("bytes", r.bytes.to_string()),
            ]),
        ),
        ("done", r.done.to_string()),
        ("tiles", json::array(tiles)),
        (
            "counts",
            json::object(&[
                ("ok", r.ok.to_string()),
                ("corrupt", r.corrupt.to_string()),
                ("missing", r.missing.to_string()),
                ("unreachable", r.unreachable.to_string()),
            ]),
        ),
        (
            "unreachable_at",
            json::array(
                r.unreachable_at
                    .iter()
                    .map(|l| json::string(&names.of(*l)))
                    .collect(),
            ),
        ),
        ("problems", json::array(problems)),
        // 副本完好、却解不开的 object。
        (
            "undecodable",
            json::array(
                r.undecodable
                    .iter()
                    .map(|(tile, (object, why))| {
                        json::object(&[
                            ("tile", tile.to_string()),
                            ("object_id", json::string(&object.to_string())),
                            ("why", json::string(why)),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("quarantined", r.quarantined.to_string()),
    ])
}

fn blob_at(svc: &Services, req: &Request) -> Result<BlobId, (u16, String)> {
    let (_, attr) = file_at(svc, req)?;
    svc.fs
        .blob_of(attr.ino)
        .map_err(fs_err)?
        .ok_or_else(|| bad("不是普通文件"))
}

/// 对一个文件的核对的进度和结果；没有核对过时给出核对要读多少。
pub(crate) fn verify(svc: &Services, req: &Request) -> R {
    let blob = blob_at(svc, req)?;
    let report = svc.verify.report(&svc.layer, blob).map_err(fs_err)?;
    Ok(Response::json(200, verify_json(&report, &Names::load(svc))))
}

/// 开始、取消核对，或者关闭结果。返回之后的状态。
pub(crate) fn verify_control(svc: &Services, req: &Request, action: &str) -> R {
    need_post(req)?;
    let blob = blob_at(svc, req)?;
    match action {
        "start" => {
            // 核对完的修复隔离了副本时马上调和，不等下一轮。
            let tasks = svc.tasks.clone();
            svc.verify
                .start(&svc.layer, blob, move || {
                    tasks.request(filestore_core::tasks::Kind::Reconcile);
                })
                .map_err(fs_err)?
        }
        "cancel" => svc.verify.cancel(blob),
        _ => svc.verify.close(blob),
    }
    let report = svc.verify.report(&svc.layer, blob).map_err(fs_err)?;
    Ok(Response::json(200, verify_json(&report, &Names::load(svc))))
}
