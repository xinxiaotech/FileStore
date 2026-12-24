//! 文件的接口：列目录、上传、下载，查看一个文件的副本状态、放置状态和存储结构，以及核对单个文件。

use std::io::{Read, Write};

use filestore_core::data::{
    BlobId, FallbackReason, MinCopiesStatus, PlacementStatus, Readable, ReplicaCheck, TileCheck,
    VerifyPhase, VerifyReport,
};
use filestore_core::locations;
use filestore_core::naming::path::{parent_of, resolve};
use filestore_core::naming::{
    Attr, Ctx, Entry, Fs, FsError, Ino, Kind, RenameFlags, RuleTag, TagOrigin,
};
use filestore_core::placement::{Count, LocationNames};
use filestore_core::storage::LocationId;

use crate::http::{Request, Response};
use crate::params::{flag, need_post, param};
use crate::reply::{R, bad, fs_err, ok};
use crate::{Services, json};

/// 存储位置 id 对应的名字；已经移除的存储位置没有名字，用 id 代替。
struct Names(LocationNames);

impl Names {
    fn load(svc: &Services) -> Self {
        Names(locations::names(&svc.meta).unwrap_or_default())
    }

    fn of(&self, id: LocationId) -> String {
        self.0
            .get(id)
            .map_or_else(|| id.to_string(), str::to_string)
    }
}

fn encode_name(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn attr_fields(name: &str, a: &Attr) -> Vec<(&'static str, String)> {
    let kind = match a.kind {
        Kind::File => "file",
        Kind::Dir => "dir",
        Kind::Symlink => "symlink",
        Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => "special",
    };
    vec![
        ("name", json::string(name)),
        ("kind", json::string(kind)),
        ("length", a.length.to_string()),
        ("mode", a.mode.to_string()),
        ("uid", a.uid.to_string()),
        ("gid", a.gid.to_string()),
        ("mtime", a.mtime.0.to_string()),
        ("nlink", a.nlink.to_string()),
    ]
}

fn readable_name(r: Readable) -> &'static str {
    match r {
        Readable::All => "all",
        Readable::Partial => "partial",
        Readable::None => "none",
    }
}

/// 一个文件的副本状况，按它最差的 object 算。状态从重到轻：
/// `undecodable` 有 object 副本完好、却解不开，读不出来（等存储位置上线也没有用）；
/// `unreadable` 全都读不到；`partly-unreadable` 一部分读不到；`cache-only` 有数据还没有持久副本；
/// `partial` 持久副本要求没有达成（持久副本不够）；`ok` 已达成（`unavailable` 是其中暂时读不到的份数）。
/// `names_removed` 是有条目点名的存储位置已经移除，和达没达成分开说，要用户改掉。
/// `min_copies` 是保底份数：要求几份、按计数键算现在有几份、其中几份是缓存副本。
fn health_json(p: &PlacementStatus, names: &Names) -> String {
    let need: usize = p.clauses.iter().map(|c| c.needed).sum();
    let have: usize = p.clauses.iter().map(|c| c.have.min(c.needed)).sum();
    let unavailable: usize = p
        .clauses
        .iter()
        .map(|c| c.have.saturating_sub(c.available))
        .sum();
    let state = match p.readable {
        _ if p.undecodable_object_count > 0 => "undecodable",
        Readable::None if p.object_count > 0 => "unreadable",
        Readable::Partial => "partly-unreadable",
        _ if p.cache_only_object_count > 0 => "cache-only",
        _ if have < need => "partial",
        _ => "ok",
    };
    json::object(&[
        ("state", json::string(state)),
        ("need", need.to_string()),
        ("have", have.to_string()),
        ("unavailable", unavailable.to_string()),
        (
            "names_removed",
            (p.object_count > 0 && p.clauses.iter().any(|c| c.removed > 0)).to_string(),
        ),
        (
            "unreadable_at",
            json::array(
                p.unreadable_at
                    .iter()
                    .map(|l| json::string(&names.of(*l)))
                    .collect(),
            ),
        ),
        ("min_copies", min_copies_json(&p.min_copies, false)),
    ])
}

/// 保底份数的达成情况。`with_key` 时带上计数键（按存储位置数时是 `null`）。
fn min_copies_json(m: &MinCopiesStatus, with_key: bool) -> String {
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

/// 普通文件的放置状态；不是普通文件、或查不出来时是 `None`。
fn placement_of(svc: &Services, ino: Ino) -> Option<PlacementStatus> {
    let blob = svc.fs.blob_of(ino).ok()??;
    svc.layer.placement_status(blob).ok()
}

fn entry_json(svc: &Services, names: &Names, name: &str, a: &Attr) -> String {
    let mut fields = attr_fields(name, a);
    let health = if a.kind == Kind::File {
        placement_of(svc, a.ino).map(|p| health_json(&p, names))
    } else {
        None
    };
    fields.push(("health", health.unwrap_or_else(|| "null".into())));
    json::object(&fields)
}

fn each_entry(fs: &Fs, ctx: &Ctx, dir: Ino, mut f: impl FnMut(&str, &Attr)) -> Result<(), FsError> {
    let mut after: Option<String> = None;
    loop {
        let page = fs.readdir(ctx, dir, after.as_deref(), 1000)?;
        if page.is_empty() {
            return Ok(());
        }
        for e in &page {
            if e.name == "." || e.name == ".." {
                continue;
            }
            if let Ok(a) = fs.getattr(e.ino) {
                f(&e.name, &a);
            }
        }
        after = page.last().map(|e| e.name.clone());
    }
}

/// 列目录。每个普通文件带上副本状况（`health`）；目录和其他类型没有，是 null。
pub(crate) fn ls(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    let path = param(req, "path")?;
    let ino = resolve(&svc.fs, &ctx, path).map_err(fs_err)?;
    let attr = svc.fs.getattr(ino).map_err(fs_err)?;
    let names = Names::load(svc);
    let mut out = Vec::new();
    if attr.kind == Kind::Dir {
        each_entry(&svc.fs, &ctx, ino, |name, a| {
            out.push(entry_json(svc, &names, name, a));
        })
        .map_err(fs_err)?;
    }
    Ok(Response::json(
        200,
        json::object(&[
            ("entry", entry_json(svc, &names, path, &attr)),
            ("entries", json::array(out)),
        ]),
    ))
}

fn file_at(svc: &Services, req: &Request) -> Result<(String, Attr), (u16, String)> {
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

/// 一个目录里（含各层子目录）有多少东西：删除之前给用户看。文件本身则是它自己的大小。
pub(crate) fn du(svc: &Services, req: &Request) -> R {
    fn walk(fs: &Fs, ctx: &Ctx, dir: Ino, total: &mut (u64, u64, u64)) -> Result<(), FsError> {
        let mut dirs = Vec::new();
        each_entry(fs, ctx, dir, |_, a| {
            if a.kind == Kind::Dir {
                total.1 += 1;
                dirs.push(a.ino);
            } else {
                total.0 += 1;
                if a.kind == Kind::File {
                    total.2 += a.length;
                }
            }
        })?;
        for d in dirs {
            walk(fs, ctx, d, total)?;
        }
        Ok(())
    }
    let (_, attr) = file_at(svc, req)?;
    // （文件数，目录数，字节数）
    let mut total = (0u64, 0u64, 0u64);
    if attr.kind == Kind::Dir {
        walk(&svc.fs, &svc.fs.admin_ctx(), attr.ino, &mut total).map_err(fs_err)?;
    } else if attr.kind == Kind::File {
        total.2 = attr.length;
    }
    Ok(Response::json(
        200,
        json::object(&[
            ("file_count", total.0.to_string()),
            ("dir_count", total.1.to_string()),
            ("bytes", total.2.to_string()),
        ]),
    ))
}

/// 这个文件现在读得全吗；读不全时是哪些存储位置不可用。
fn unreadable(svc: &Services, attr: &Attr) -> Option<(String, Vec<String>)> {
    let p = placement_of(svc, attr.ino)?;
    if p.undecodable_object_count > 0 {
        let why =
            "它有一部分内容解不开：副本是完好的，每份都一样，不是存储位置的问题。原因见文件详情";
        return Some((why.into(), Vec::new()));
    }
    if p.readable == Readable::All {
        return None;
    }
    let names = Names::load(svc);
    let at: Vec<String> = p.unreadable_at.iter().map(|l| names.of(*l)).collect();
    Some((unreadable_reason(p.readable, &at), at))
}

fn unreadable_reason(r: Readable, locations: &[String]) -> String {
    let part = if r == Readable::None {
        "数据"
    } else {
        "一部分数据"
    };
    if locations.is_empty() {
        format!("它的{part}没有任何副本，已经读不到")
    } else {
        format!(
            "它的{part}只在现在不可用的存储位置上（{}）",
            locations.join("、")
        )
    }
}

/// 下载之前先问一下读不读得到，读不到时说明原因，免得浏览器存下一个错误页。
pub(crate) fn download_check(svc: &Services, req: &Request) -> R {
    let (_, attr) = file_at(svc, req)?;
    if attr.kind != Kind::File {
        return Err(bad("不是普通文件"));
    }
    let body = match unreadable(svc, &attr) {
        None => json::object(&[("readable", "true".into())]),
        Some((why, locations)) => json::object(&[
            ("readable", "false".into()),
            ("reason", json::string(&why)),
            (
                "locations",
                json::array(locations.iter().map(|l| json::string(l)).collect()),
            ),
        ]),
    };
    Ok(Response::json(200, body))
}

/// 下载：边读边发，不把整个文件放进内存。开始之前确认数据读得到。
pub(crate) fn download(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    let (path, attr) = file_at(svc, req)?;
    if attr.kind != Kind::File {
        return Err(bad("不是普通文件"));
    }
    if let Some((why, _)) = unreadable(svc, &attr) {
        return Err((409, why));
    }
    svc.fs.open(&ctx, attr.ino, true, false).map_err(fs_err)?;
    let name = path.rsplit('/').next().unwrap_or("file");
    let (fs, ino, length) = (svc.fs.clone(), attr.ino, attr.length);
    Ok(Response {
        status: 200,
        content_type: "application/octet-stream".into(),
        extra: vec![(
            "Content-Disposition".into(),
            format!("attachment; filename*=UTF-8''{}", encode_name(name)),
        )],
        body: Vec::new(),
        stream: Some((
            length,
            Box::new(move |w: &mut dyn Write| {
                let result = (|| {
                    let mut off = 0;
                    while off < length {
                        let chunk = fs
                            .read(ino, off, (length - off).min(1 << 20))
                            .map_err(|e| std::io::Error::other(e.to_string()))?;
                        if chunk.is_empty() {
                            break;
                        }
                        w.write_all(&chunk)?;
                        off += chunk.len() as u64;
                    }
                    Ok(())
                })();
                let _ = fs.close(ino);
                result
            }),
        )),
    })
}

/// 上传：先写成临时名，传完再改名。中断不留半个文件；覆盖时旧文件在新内容传完之前保持原样。
pub(crate) fn upload(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    let ctx = svc.fs.admin_ctx();
    let fs = &svc.fs;
    let path = param(req, "path")?.to_string();
    let overwrite = flag(req, "overwrite")?;
    let (dir, name) = parent_of(fs, &ctx, &path).map_err(fs_err)?;
    match fs.lookup(&ctx, dir, &name) {
        Ok(a) if a.kind == Kind::Dir => return Err((409, "已存在同名的目录".into())),
        Ok(_) if !overwrite => return Err((409, "已存在；覆盖需要确认".into())),
        _ => {}
    }
    let tmp = format!(".upload-{:016x}", crate::dav::rand_u64());
    // 新文件规则按最终的名字算；覆盖时改名留下原文件的标签。
    let a = fs
        .create_as(&ctx, dir, &tmp, &name, 0o644, 0o022)
        .map_err(fs_err)?;
    let written = fs
        .open(&ctx, a.ino, false, true)
        .map_err(fs_err)
        .and_then(|()| {
            let r = (|| -> Result<(), (u16, String)> {
                let mut off = 0u64;
                let mut buf = vec![0u8; 1 << 20];
                loop {
                    let n = req.body.read(&mut buf).map_err(bad)?;
                    if n == 0 {
                        break;
                    }
                    fs.write(&ctx, a.ino, off, &buf[..n]).map_err(fs_err)?;
                    off += n as u64;
                }
                if off != req.body_len {
                    return Err(bad("上传中断了，没有收全"));
                }
                fs.flush(a.ino).map_err(fs_err)
            })();
            let _ = fs.close(a.ino);
            r
        });
    let renamed = written.and_then(|()| {
        // 不覆盖时，如果这期间有别人建了同名的，改名会失败，不会悄悄盖掉它。
        let flags = RenameFlags {
            no_replace: !overwrite,
            exchange: false,
        };
        fs.rename(&ctx, dir, &tmp, dir, &name, flags)
            .map_err(fs_err)
    });
    if let Err(e) = renamed {
        let _ = fs.unlink(&ctx, dir, &tmp);
        return Err(e);
    }
    Ok(ok())
}

pub(crate) fn remove_tree(
    fs: &Fs,
    ctx: &Ctx,
    dir: Ino,
    name: &str,
    ino: Ino,
) -> Result<(), FsError> {
    let mut after: Option<String> = None;
    loop {
        let page = fs.readdir(ctx, ino, after.as_deref(), 1000)?;
        if page.is_empty() {
            break;
        }
        for e in &page {
            if e.name == "." || e.name == ".." {
                continue;
            }
            if e.kind == Kind::Dir {
                remove_tree(fs, ctx, ino, &e.name, e.ino)?;
            } else {
                fs.unlink(ctx, ino, &e.name)?;
            }
        }
        // 删掉的条目已不在目录里，从头再读。
        after = None;
        if page.iter().all(|e| e.name == "." || e.name == "..") {
            break;
        }
    }
    fs.rmdir(ctx, dir, name)
}

/// `POST /api/mkdir`：新建目录。
pub(crate) fn mkdir(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    need_post(req)?;
    let (dir, name) = parent_of(&svc.fs, &ctx, param(req, "path")?).map_err(fs_err)?;
    svc.fs
        .mkdir(&ctx, dir, &name, 0o755, 0o022)
        .map_err(fs_err)?;
    Ok(ok())
}

/// `POST /api/delete`：删除文件或目录；非空的目录要带 `recursive=1`。
pub(crate) fn delete(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    need_post(req)?;
    let path = param(req, "path")?;
    if path.trim_matches('/').is_empty() {
        return Err(bad("不能删除根目录"));
    }
    let (dir, name) = parent_of(&svc.fs, &ctx, path).map_err(fs_err)?;
    let attr = svc.fs.lookup(&ctx, dir, &name).map_err(fs_err)?;
    if attr.kind == Kind::Dir {
        if !flag(req, "recursive")? {
            svc.fs.rmdir(&ctx, dir, &name).map_err(fs_err)?;
        } else {
            remove_tree(&svc.fs, &ctx, dir, &name, attr.ino).map_err(fs_err)?;
        }
    } else {
        svc.fs.unlink(&ctx, dir, &name).map_err(fs_err)?;
    }
    Ok(ok())
}

/// `POST /api/rename`：改名或移动，不覆盖已有的。
pub(crate) fn rename(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    need_post(req)?;
    let (sd, sn) = parent_of(&svc.fs, &ctx, param(req, "from")?).map_err(fs_err)?;
    let (dd, dn) = parent_of(&svc.fs, &ctx, param(req, "to")?).map_err(fs_err)?;
    svc.fs
        .rename(
            &ctx,
            sd,
            &sn,
            dd,
            &dn,
            filestore_core::naming::RenameFlags {
                no_replace: true,
                exchange: false,
            },
        )
        .map_err(fs_err)?;
    Ok(ok())
}
