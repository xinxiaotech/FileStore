//! 新文件规则和“对已有文件应用”的接口。
//!
//! `GET /api/rules` 列出全部规则（失效的也在里面）；`GET /api/rules/dir?path=…` 给出一个目录
//! 自己的规则和它从哪个上级目录继承规则。`POST /api/rules/set?path=…` 整组设置一个目录的规则：
//! 请求体（表单编码）里每条规则是一对 `extensions`、`tags`，按顺序对应。`POST /api/rules/delete?id=…`
//! 删除一条规则，`POST /api/rules/attach?id=…&path=…` 把失效的规则重新设到一个目录上。
//!
//! 对已有文件应用：`POST /api/rules/apply/plan?path=…` 算出改动，记下并给出编号；
//! `POST /api/rules/apply/view?plan=…` 按请求体里的挑选给出各组的改动和对放置的影响；
//! `POST /api/rules/apply/start?plan=…` 按请求体里的挑选作为后台任务执行。挑选写成
//! `group=组:0|1`、`dir=组:0|1:子目录`、`file=组:0|1:inode 编号`，后者优先，没提到的按组的默认。
//! 正在上传的文件不算，列在 `uploading` 里（用上传完的名字）。

use std::collections::BTreeMap;
use std::sync::Arc;

use filestore_core::naming::path::resolve;
use filestore_core::naming::{
    ApplyGroup, ApplyItem, ApplyPlan, FsError, Ino, Kind, NewFileRule, RuleLine, Selection,
    TagChange, extensions_text, parse_extensions, parse_rule_tags,
};
use filestore_core::policy_preview::Preview;
use filestore_core::tasks::{Origin, Report};

use crate::http::{Request, Response, read_form, refuse_in_query};
use crate::{R, Services, bad, fs_err, json, need_post, param};

/// 记着的列出的改动：编号和内容。只留最近几份，常驻进程重启后就没有了。
#[derive(Default)]
pub struct Plans {
    next: u64,
    list: Vec<(u64, Arc<ApplyPlan>)>,
}

/// 最多记着几份列出的改动。
const KEEP_PLANS: usize = 8;
/// 每个子目录最多逐个列出几个文件。
const LISTED_FILES: usize = 200;

fn dir_at(svc: &Services, req: &Request) -> Result<Ino, (u16, String)> {
    let path = param(req, "path")?;
    let ino = resolve(&svc.fs, &svc.fs.admin_ctx(), path).map_err(fs_err)?;
    if svc.fs.getattr(ino).map_err(fs_err)?.kind != Kind::Dir {
        return Err(bad(format!("{path} 不是目录")));
    }
    Ok(ino)
}

fn tags_json(tags: &[(String, String)]) -> String {
    json::array(
        tags.iter()
            .map(|(k, v)| json::object(&[("key", json::string(k)), ("value", json::string(v))]))
            .collect(),
    )
}

fn rule_json(svc: &Services, r: &NewFileRule) -> Result<String, (u16, String)> {
    let counts = svc.fs.new_file_rule_counts(r).map_err(fs_err)?;
    Ok(json::object(&[
        ("id", r.id.to_string()),
        ("dir", json::string(&r.path)),
        ("orphaned_at", json::opt_u64(r.orphaned_at.map(|t| t.0))),
        ("file_count", counts.files.to_string()),
        (
            "lines",
            json::array(
                r.lines
                    .iter()
                    .zip(&counts.lines)
                    .map(|(l, n)| {
                        json::object(&[
                            ("extensions", json::string(&extensions_text(&l.extensions))),
                            ("tags", tags_json(&l.tags)),
                            ("file_count", n.to_string()),
                        ])
                    })
                    .collect(),
            ),
        ),
    ]))
}

/// `GET /api/rules`：全部新文件规则，设在目录上的在前，失效的在后。
pub(crate) fn list(svc: &Services) -> R {
    let rules = svc.fs.new_file_rules().map_err(fs_err)?;
    let items = rules
        .iter()
        .map(|r| rule_json(svc, r))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Response::json(
        200,
        json::object(&[("rules", json::array(items))]),
    ))
}

/// `GET /api/rules/dir?path=…`：这个目录自己的规则（没有是 null），以及离它最近的、设有规则的
/// 上级目录（在这里新建的文件也按那里的规则打标签；没有是 null）。
pub(crate) fn of_dir(svc: &Services, req: &Request) -> R {
    let dir = dir_at(svc, req)?;
    let own = svc.fs.new_file_rule_of(dir).map_err(fs_err)?;
    let rules = svc.fs.new_file_rules().map_err(fs_err)?;
    let mut inherited = None;
    let mut cur = dir;
    while cur != filestore_core::naming::ROOT {
        cur = svc.fs.parent_of_dir(cur).map_err(fs_err)?;
        if let Some(r) = rules.iter().find(|r| r.dir == Some(cur)) {
            inherited = Some(r.path.clone());
            break;
        }
    }
    Ok(Response::json(
        200,
        json::object(&[
            (
                "rule",
                match &own {
                    Some(r) => rule_json(svc, r)?,
                    None => "null".into(),
                },
            ),
            ("inherited_from", json::opt_string(inherited.as_deref())),
        ]),
    ))
}

/// `POST /api/rules/set?path=…`：整组设置一个目录的规则。已经打下的标签不动；回答里有带着这里
/// 的规则以前打的标签的文件数，界面据此提示可以去“对已有文件应用”。
pub(crate) fn set(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    refuse_in_query(req, &["extensions", "tags"])?;
    let dir = dir_at(svc, req)?;
    let form = read_form(req)?;
    let exts: Vec<&str> = form
        .iter()
        .filter(|(k, _)| k == "extensions")
        .map(|(_, v)| v.as_str())
        .collect();
    let tags: Vec<&str> = form
        .iter()
        .filter(|(k, _)| k == "tags")
        .map(|(_, v)| v.as_str())
        .collect();
    if exts.len() != tags.len() {
        return Err(bad("每条规则都要有 extensions 和 tags 两项"));
    }
    if exts.is_empty() {
        return Err(bad(
            "请求体里没有规则：要去掉这个目录的规则，用 /api/rules/delete",
        ));
    }
    let lines = exts
        .iter()
        .zip(&tags)
        .map(|(e, t)| {
            Ok(RuleLine {
                extensions: parse_extensions(e).map_err(fs_err)?,
                tags: parse_rule_tags(t).map_err(fs_err)?,
            })
        })
        .collect::<Result<Vec<_>, (u16, String)>>()?;
    let id = svc.fs.set_new_file_rule(dir, &lines).map_err(fs_err)?;
    let rule = svc.fs.new_file_rule(id).map_err(fs_err)?;
    Ok(Response::json(200, rule_json(svc, &rule)?))
}

fn rule_id(req: &Request) -> Result<i64, (u16, String)> {
    let v = param(req, "id")?;
    v.parse().map_err(|_| bad(format!("id 要是编号：{v}")))
}

/// `POST /api/rules/delete?id=…`：删除一条规则（失效的也可以）。它打过的标签保留。
pub(crate) fn delete(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let kept = svc.fs.delete_new_file_rule(rule_id(req)?).map_err(fs_err)?;
    Ok(Response::json(
        200,
        json::object(&[("file_count", kept.to_string())]),
    ))
}

/// `POST /api/rules/attach?id=…&path=…`：把失效的规则重新设到一个目录上。
pub(crate) fn attach(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let id = rule_id(req)?;
    let dir = dir_at(svc, req)?;
    svc.fs.attach_new_file_rule(id, dir).map_err(fs_err)?;
    let rule = svc.fs.new_file_rule(id).map_err(fs_err)?;
    Ok(Response::json(200, rule_json(svc, &rule)?))
}

fn changes_json(changes: &[TagChange]) -> String {
    json::array(
        changes
            .iter()
            .map(|c| {
                json::object(&[
                    ("key", json::string(&c.key)),
                    ("from", json::opt_string(c.from.as_deref())),
                    ("to", json::opt_string(c.to.as_deref())),
                ])
            })
            .collect(),
    )
}

fn preview_json(p: &Preview) -> String {
    json::object(&[
        ("file_count", p.files.to_string()),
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
            "fewer",
            p.fewer.as_ref().map_or("null".into(), |f| {
                json::object(&[
                    ("file_count", f.files.to_string()),
                    ("from", f.from.to_string()),
                    ("to", f.to.to_string()),
                ])
            }),
        ),
        (
            "later",
            p.later.as_ref().map_or("null".into(), |l| {
                json::object(&[
                    ("bytes", l.bytes.to_string()),
                    (
                        "waiting",
                        json::array(l.waiting.iter().map(|n| json::string(n)).collect()),
                    ),
                    ("on_hold", l.on_hold.to_string()),
                ])
            }),
        ),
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
    ])
}

/// 列出的改动按挑选给出：各组按子目录汇总（文件数、选中的文件数、最常见的改动、前面一部分
/// 文件），和对放置的影响。
fn view_json(
    svc: &Services,
    id: u64,
    plan: &ApplyPlan,
    sel: &Selection,
) -> Result<String, (u16, String)> {
    let mut groups = Vec::new();
    for g in ApplyGroup::ALL {
        let mut dirs: BTreeMap<&str, Vec<&ApplyItem>> = BTreeMap::new();
        for item in plan.items.iter().filter(|i| i.group == g) {
            dirs.entry(item.dir()).or_default().push(item);
        }
        let dirs = dirs
            .into_iter()
            .map(|(path, items)| {
                let mut common: BTreeMap<&[TagChange], usize> = BTreeMap::new();
                for i in &items {
                    *common.entry(i.changes.as_slice()).or_default() += 1;
                }
                let most = common
                    .iter()
                    .max_by_key(|(_, n)| **n)
                    .map_or(&[][..], |(c, _)| *c);
                let on = items.iter().filter(|i| sel.selects(i)).count();
                json::object(&[
                    ("path", json::string(path)),
                    ("file_count", items.len().to_string()),
                    ("on_count", on.to_string()),
                    ("changes", changes_json(most)),
                    (
                        "files",
                        json::array(
                            items
                                .iter()
                                .take(LISTED_FILES)
                                .map(|i| {
                                    json::object(&[
                                        ("ino", i.ino.to_string()),
                                        ("name", json::string(i.name())),
                                        ("changes", changes_json(&i.changes)),
                                        ("on", sel.selects(i).to_string()),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                ])
            })
            .collect();
        groups.push(json::object(&[
            ("id", json::string(g.code())),
            ("default_on", g.default_on().to_string()),
            ("dirs", json::array(dirs)),
        ]));
    }
    let impact = svc.fs.preview_apply(plan, sel).map_err(fs_err)?;
    Ok(json::object(&[
        ("plan", id.to_string()),
        ("dir", json::string(&plan.dir_path)),
        ("file_total", plan.file_total.to_string()),
        (
            "uploading",
            json::array(plan.uploading.iter().map(|p| json::string(p)).collect()),
        ),
        ("computed_at", plan.computed_at.0.to_string()),
        ("groups", json::array(groups)),
        ("impact", preview_json(&impact)),
    ]))
}

/// `POST /api/rules/apply/plan?path=…`：算出对这个目录应用规则会有哪些改动，按默认的挑选给出。
pub(crate) fn plan(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let dir = dir_at(svc, req)?;
    let plan = Arc::new(svc.fs.plan_apply_rules(dir).map_err(fs_err)?);
    let id = {
        let mut plans = svc.apply_plans.lock().unwrap_or_else(|e| e.into_inner());
        plans.next += 1;
        let id = plans.next;
        plans.list.push((id, plan.clone()));
        if plans.list.len() > KEEP_PLANS {
            plans.list.remove(0);
        }
        id
    };
    Ok(Response::json(
        200,
        view_json(svc, id, &plan, &Selection::default())?,
    ))
}

/// 查询串里的 `plan` 编号。
fn plan_id(req: &Request) -> Result<u64, (u16, String)> {
    param(req, "plan")?
        .parse()
        .map_err(|_| bad("plan 要是编号"))
}

fn plan_gone() -> (u16, String) {
    (
        409,
        "列出的改动已经不在了（常驻进程重启过，或者又列出了好几次，或者已经开始执行），请重新列出"
            .to_string(),
    )
}

/// 请求体里的挑选。
fn selection(req: &mut Request) -> Result<Selection, (u16, String)> {
    refuse_in_query(req, &["group", "dir", "file"])?;
    let mut sel = Selection::default();
    for (k, v) in read_form(req)? {
        let mut parts = v.splitn(3, ':');
        let group = parts
            .next()
            .and_then(ApplyGroup::parse)
            .ok_or_else(|| bad(format!("{k} 的组不认识：{v}")))?;
        let on = match parts.next() {
            Some("1") => true,
            Some("0") => false,
            _ => return Err(bad(format!("{k} 要写成 组:0|1…：{v}"))),
        };
        match k.as_str() {
            "group" => sel.groups.push((group, on)),
            "dir" => sel
                .dirs
                .push((group, parts.next().unwrap_or_default().to_string(), on)),
            "file" => sel.files.push((
                group,
                parts
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| bad(format!("file 要写成 组:0|1:inode 编号：{v}")))?,
                on,
            )),
            other => return Err(bad(format!("不认识的字段：{other}"))),
        }
    }
    Ok(sel)
}

/// `POST /api/rules/apply/view?plan=…`：按挑选给出各组的改动和对放置的影响。
pub(crate) fn view(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    let id = plan_id(req)?;
    let sel = selection(req)?;
    let plan = svc
        .apply_plans
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .list
        .iter()
        .find(|(i, _)| *i == id)
        .map(|(_, p)| p.clone())
        .ok_or_else(plan_gone)?;
    Ok(Response::json(200, view_json(svc, id, &plan, &sel)?))
}

/// `POST /api/rules/apply/start?plan=…`：按挑选作为后台任务执行，立刻返回任务的编号。一份
/// 列出的改动只能执行一次：先读完挑选，再在同一次加锁里找到并取走它，同时来的两个开始
/// 只有一个拿得到。
pub(crate) fn start(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    let id = plan_id(req)?;
    let sel = selection(req)?;
    let plan = {
        let mut plans = svc.apply_plans.lock().unwrap_or_else(|e| e.into_inner());
        let at = plans
            .list
            .iter()
            .position(|(i, _)| *i == id)
            .ok_or_else(plan_gone)?;
        if !plans.list[at].1.items.iter().any(|i| sel.selects(i)) {
            return Err(bad("没有选中任何改动"));
        }
        plans.list.remove(at).1
    };
    let (fs, events) = (svc.fs.clone(), svc.events.clone());
    let submitted = svc.tasks.submit(
        filestore_core::tasks::Kind::ApplyRules,
        Origin::Manual,
        Some(plan.dir_path.clone()),
        Box::new(move |task| {
            let result = fs
                .apply_rules(&plan, &sel, &mut |done, total| task.progress(done, total))
                .map(Report::ApplyRules)
                .map_err(|e| match e {
                    FsError::Data(d) => d,
                    FsError::Rejected(m) => filestore_core::data::DataError::Invalid(m),
                    other => filestore_core::data::DataError::Meta(other.to_string()),
                });
            events.push(match &result {
                Ok(r) => r.message(),
                Err(e) => format!("对 {} 应用新文件规则失败：{e}", plan.dir_path),
            });
            result
        }),
    );
    Ok(crate::tasks_api::submitted_json(submitted))
}
