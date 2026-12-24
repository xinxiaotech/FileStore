//! 加密的接口（“加密”页、存储位置的加密开关）：现在怎样、备份和确认主密钥、导入、换主密钥、启用和停用。
//!
//! 主密钥只出现在一个回答里：`/api/encryption/master/export`，用户明确要显示或者存成文件时才调用。
//! 用户输入的主密钥和核对用的几组放在请求体里，不放在地址里：地址会被别的程序记下来。

use filestore_core::encryption::{self, Lost, OldBackups, StillOld};
use filestore_core::keys::{self, KeyId, MasterInfo};
use filestore_core::tasks::Kind;

use crate::http::{Request, Response, read_form, refuse_in_query};
use crate::json::strings;
use crate::params::{flag, need_post, param};
use crate::reply::{R, bad, fs_err, ok};
use crate::{Services, json};

/// 看主密钥、换主密钥的，要是信得过的：设置了登录的已经验证过；没有设置登录时只信本机。
fn need_trusted(req: &Request) -> Result<(), (u16, String)> {
    match crate::mounts_api::trusted(req) {
        true => Ok(()),
        false => Err((
            403,
            "没有设置登录时，只有本机能看和改主密钥、启用和停用加密；要从别处使用，请先设置环境变量 FILESTORE_AUTH=用户名:密码"
                .into(),
        )),
    }
}

/// 在用的主密钥不在这台机器上时，它的编号；这台机器上存主密钥的文件读不出来时，原因。
pub(crate) fn missing(svc: &Services) -> (Option<String>, Option<String>) {
    match encryption::current_master(&svc.meta) {
        Ok(m) => (m.filter(|m| !m.present).map(|m| m.id.short()), None),
        Err(e) => (None, Some(e.to_string())),
    }
}

/// 旧主密钥锁着的手动备份。
fn old_backups(b: Option<&OldBackups>) -> String {
    b.map_or("null".into(), |b| {
        json::object(&[
            ("count", b.count.to_string()),
            ("last_at", b.last_at_ms.to_string()),
            ("last_name", json::string(&b.last_name)),
        ])
    })
}

/// 主密钥不在这台机器上、现在读不出来的有哪些。
fn lost(l: Option<&Lost>) -> String {
    l.map_or("null".into(), |l| {
        let at = l.locations.iter().map(|a| {
            json::object(&[
                ("name", json::string(&a.name)),
                ("count", a.count.to_string()),
                ("bytes", a.bytes.to_string()),
            ])
        });
        let masters: Vec<String> = l.masters.iter().map(|m| m.short()).collect();
        json::object(&[
            ("masters", strings(&masters)),
            ("locations", json::array(at.collect())),
            // 其中别处也没有打得开的副本的 object。
            ("only_count", l.only_count.to_string()),
            ("only_bytes", l.only_bytes.to_string()),
            ("backups", old_backups(l.backups.as_ref())),
        ])
    })
}

/// 还要用旧主密钥打开的是什么：`keys`、`snapshot`、`unchecked`（没有查过，不知道）。
fn still_old(what: &[StillOld]) -> String {
    json::array(what.iter().map(|w| json::string(w.name())).collect())
}

fn master_json(m: Option<&MasterInfo>) -> String {
    m.map_or("null".into(), |m| {
        json::object(&[
            ("id", json::string(&m.id.to_string())),
            // 给人看的编号，和备份上写着的一样。
            ("short_id", json::string(&m.id.short())),
            ("created_at", m.created_at_ms.to_string()),
            ("confirmed", m.confirmed.to_string()),
            ("present", m.present.to_string()),
        ])
    })
}

/// `GET /api/encryption`：主密钥在不在、备份确认过没有，各存储位置加密了没有、还剩多少没有换过来，
/// 换主密钥、怀疑泄露之后还差什么，重写副本的任务做到哪里。
pub(crate) fn status(svc: &Services) -> R {
    let s = encryption::status(&svc.meta).map_err(fs_err)?;
    let locations = s.locations.iter().map(|l| {
        json::object(&[
            ("id", json::string(&l.id.to_string())),
            ("name", json::string(&l.name)),
            ("encrypted", l.encrypted.to_string()),
            // 还没有换成现在的方式的副本。
            ("left_count", l.left_count.to_string()),
            ("left_bytes", l.left_bytes.to_string()),
            // 上面还有什么要用旧主密钥打开。
            ("behind", still_old(&l.behind)),
            // 删掉了、可能还留在盘上的旧内容，合并之后才没有；没有是 null。
            (
                "old_content",
                l.old_content.as_ref().map_or("null".into(), |o| {
                    let merge = svc.layer.merge_state(l.id);
                    let text = merge.as_ref().and_then(|m| m.text());
                    json::object(&[
                        ("bytes", json::opt_u64(o.bytes)),
                        ("problem", json::opt_string(o.problem.as_deref())),
                        // 那里的合并现在怎样，给人看的一句；离线时是 null。
                        ("merge", json::opt_string(text.as_deref())),
                        // 现在能要求合并：在线，而且没有正在做或者排着的。
                        (
                            "can_merge",
                            merge.is_some_and(|m| !m.under_way()).to_string(),
                        ),
                    ])
                }),
            ),
            // 上面可能还有没有加密的旧快照。
            ("plain_snapshots", l.plain_snapshots.to_string()),
            // 元数据库和它可能不是同一个时候的，还没有整个检查过它。
            ("unchecked", l.unchecked.to_string()),
            // 上面打不开、没有动的密钥文件，名字和原因。
            ("unopened", strings(&l.unopened)),
            // 启用加密之前就被隔离的、没有加密的副本：不会换过来。
            ("plain_quarantined", l.plain_quarantined.to_string()),
            // 怀疑主密钥泄露之后，还有数据用着那之前的密钥。
            ("leaked", l.leaked.to_string()),
            // 其中被隔离的副本：不会重写，删掉它们才换得完。
            ("leaked_quarantined", l.leaked_quarantined.to_string()),
        ])
    });
    let running = svc.tasks.running();
    let running = running.iter().find(|t| t.kind == Kind::Rewrite);
    let finished = svc.tasks.finished();
    let last = finished.iter().rev().find(|t| t.kind == Kind::Rewrite);
    let queued = svc.tasks.queued().iter().any(|q| q.kind == Kind::Rewrite);
    let hold = svc.layer.recovery_hold().map_err(fs_err)?;
    Ok(Response::json(
        200,
        json::object(&[
            ("current", master_json(s.master.current.as_ref())),
            // 准备好的、还没有用上的。
            ("pending", master_json(s.master.pending.as_ref())),
            (
                "wanted",
                json::array(
                    s.master
                        .wanted
                        .iter()
                        .map(|id| json::string(&id.short()))
                        .collect(),
                ),
            ),
            // 本机存主密钥的文件读不出来的原因。
            ("problem", json::opt_string(s.problem.as_deref())),
            ("locations", json::array(locations.collect())),
            ("snapshots_encrypted", s.snapshots_encrypted.to_string()),
            (
                "leak",
                s.leak.as_ref().map_or("null".into(), |l| {
                    json::object(&[
                        ("at", l.at_ms.to_string()),
                        ("snapshots_left", strings(&l.snapshots_left)),
                        // 其中上面有序号更大的快照的，要用户删。
                        ("snapshots_newer", strings(&l.snapshots_newer)),
                        // 等着删除的旧文件。
                        ("waiting_deletion", l.waiting_deletion.to_string()),
                    ])
                }),
            ),
            ("old_backups", old_backups(s.old_backups.as_ref())),
            ("lost", lost(s.lost.as_ref())),
            (
                "rewrite",
                json::object(&[
                    (
                        "running",
                        running.map_or("null".into(), |t| {
                            json::object(&[
                                ("id", t.id.to_string()),
                                ("done", t.done().to_string()),
                                ("total", t.total().to_string()),
                                ("paused", t.paused().to_string()),
                            ])
                        }),
                    ),
                    ("queued", queued.to_string()),
                    (
                        "last",
                        last.map_or("null".into(), |t| {
                            json::object(&[
                                ("at", t.finished_at_ms.to_string()),
                                ("ok", t.ok.to_string()),
                                ("message", json::string(&t.message)),
                            ])
                        }),
                    ),
                    // 恢复后保护期间不重写。
                    ("held", hold.is_some().to_string()),
                ]),
            ),
            ("key_groups", keys::KEY_GROUPS.to_string()),
        ]),
    ))
}

/// `POST /api/encryption/master/prepare`：准备好一把主密钥等用户备份。已经有一把没有用上的，沿用它；
/// `fresh=1` 总是另做一把。返回它的编号，不返回密钥。
pub(crate) fn prepare(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    let id = keys::prepare_master(&svc.meta, flag(req, "fresh")?).map_err(fs_err)?;
    Ok(id_json(id))
}

fn id_json(id: KeyId) -> Response {
    Response::json(
        200,
        json::object(&[
            ("id", json::string(&id.to_string())),
            ("short_id", json::string(&id.short())),
        ]),
    )
}

fn id_param(req: &Request) -> Result<KeyId, (u16, String)> {
    KeyId::parse(param(req, "id")?).ok_or_else(|| bad("id 不是主密钥的编号"))
}

/// `POST /api/encryption/master/export?id=…`：把主密钥交给用户备份——各组字符，和存成文件的内容。
pub(crate) fn export(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    let id = id_param(req)?;
    let secret = keys::export_master(&svc.meta, id).map_err(fs_err)?;
    let fs = svc.meta.fs_id().map_err(fs_err)?;
    let name = svc.meta.fs_name().map_err(fs_err)?.unwrap_or_default();
    let groups = keys::show(&secret);
    Ok(Response::json(
        200,
        json::object(&[
            ("id", json::string(&id.to_string())),
            ("short_id", json::string(&id.short())),
            ("groups", strings(&groups)),
            (
                "file_name",
                json::string(&format!("filestore-master-key-{}.txt", id.short())),
            ),
            (
                "file_text",
                json::string(&keys::file_text(&secret, &fs, &name)),
            ),
        ]),
    ))
}

/// `POST /api/encryption/master/confirm?id=…`：用户照着备份输回来的几组，请求体里每组一个
/// `group=第几组:内容`。都对上了就记下备份确认过。
pub(crate) fn confirm(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    refuse_in_query(req, &["group"])?;
    let id = id_param(req)?;
    let mut typed = Vec::new();
    for (k, v) in read_form(req)? {
        if k != "group" {
            return Err(bad(format!("请求体里不认识的字段：{k}")));
        }
        let (n, text) = v
            .split_once(':')
            .ok_or_else(|| bad("group 要写成 第几组:内容"))?;
        let n = n.parse().map_err(|_| bad("group 要写成 第几组:内容"))?;
        typed.push((n, text.to_string()));
    }
    keys::confirm_backup(&svc.meta, id, &typed).map_err(fs_err)?;
    Ok(ok())
}

/// 没有接入的存储位置都再接入一次：接入了的名字，和没有接入的（名字、原因）。
fn attach_waiting(svc: &Services) -> (Vec<String>, Vec<String>) {
    let mut attached = Vec::new();
    let mut failed = Vec::new();
    for w in svc.live.waiting().into_iter().filter(|w| !w.attached) {
        match svc
            .live
            .bring_online(&svc.layer, svc.drivers.as_ref(), &w.name)
        {
            Ok(_) => attached.push(w.name),
            Err(e) => failed.push(json::object(&[
                ("location", json::string(&w.name)),
                ("reason", json::string(&e.to_string())),
            ])),
        }
    }
    svc.live.invalidate();
    (attached, failed)
}

/// `POST /api/encryption/master/import`：请求体里的 `key` 是主密钥的备份（各组字符，或者存成的文件的
/// 内容）。收下之后把没有接入的存储位置再接入一次，返回各个的结果。
pub(crate) fn import(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    refuse_in_query(req, &["key"])?;
    let form = read_form(req)?;
    let key = form.iter().find(|(k, _)| k == "key");
    let key = &key.ok_or_else(|| bad("请求体里缺少 key"))?.1;
    let id = keys::import_master(&svc.meta, key).map_err(fs_err)?;
    let (attached, failed) = attach_waiting(svc);
    // 离线期间换过主密钥的，上面的密钥马上更新，不等常驻进程下一次看。出的错它会再试、记进事件。
    let _ = encryption::upkeep(&svc.layer);
    svc.events
        .push(format!("导入了主密钥（编号 {}）", id.short()));
    Ok(Response::json(
        200,
        json::object(&[
            ("short_id", json::string(&id.short())),
            ("attached", strings(&attached)),
            ("failed", json::array(failed)),
        ]),
    ))
}

/// `POST /api/encryption/master/change`：换上准备好、确认过备份的新主密钥。`leaked=1` 是怀疑旧的泄露
/// 了，另外换掉它锁着的一切；`lost=1` 是旧的和它的备份都找不回来了，用新的重新开始，没有接入的存储位置再
/// 接入一次。返回旧主密钥还有什么用得上：各存储位置上的，和手动备份。
pub(crate) fn change(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    let leaked = flag(req, "leaked")?;
    let old = if flag(req, "lost")? {
        encryption::start_over(&svc.layer).map_err(fs_err)?;
        attach_waiting(svc);
        svc.events
            .push("旧的主密钥找不回来了，换了新的重新开始用加密".into());
        encryption::old_master_use(&svc.meta).map_err(fs_err)?
    } else {
        let old = encryption::change_master(&svc.layer, leaked).map_err(fs_err)?;
        svc.events.push(match leaked {
            true => "换了主密钥，正在换掉旧的锁着的一切".to_string(),
            false => "换了主密钥".to_string(),
        });
        old
    };
    Ok(Response::json(
        200,
        json::object(&[
            (
                "behind",
                json::array(
                    old.locations
                        .iter()
                        .map(|(name, what)| {
                            json::object(&[("name", json::string(name)), ("what", still_old(what))])
                        })
                        .collect(),
                ),
            ),
            ("old_backups", old_backups(old.backups.as_ref())),
        ]),
    ))
}

/// `POST /api/location/encryption?name=…&to=on|off|renew`：启用、停用加密，或者换一把新的密钥。返回这个
/// 存储位置还有多少副本要在后台换过来。
pub(crate) fn location(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    let name = param(req, "name")?;
    match param(req, "to")? {
        "on" => encryption::set_encrypted(&svc.layer, name, true).map(drop),
        "off" => encryption::set_encrypted(&svc.layer, name, false).map(drop),
        "renew" => encryption::change_data_key(&svc.layer, name),
        _ => return Err(bad("to 只能是 on、off、renew")),
    }
    .map_err(fs_err)?;
    svc.live.invalidate();
    let now = encryption::status_of(&svc.layer, name).map_err(fs_err)?;
    let left = now.map_or((0, 0), |l| (l.left_count, l.left_bytes));
    Ok(Response::json(
        200,
        json::object(&[
            ("left_count", left.0.to_string()),
            ("left_bytes", left.1.to_string()),
        ]),
    ))
}
