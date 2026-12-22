//! 驱动：列出、启用、停用外部驱动。

use filestore_core::locations;
use filestore_core::placement::DesiredState;
use filestore_core::storage::builtin_drivers;
use filestore_core::storage::external::{DriverState, Installed, Manifest, Setting};

use crate::http::{Request, Response};
use crate::{R, Services, fs_err, json, need_post, ok, param};

/// 能不能从这个请求启用驱动，也就是让这台机器运行一个程序。比别的写操作严：只监听本机，而且请求
/// 来自这台机器上的浏览器、没有经过代理；有登录的也一样。
fn may_enable(svc: &Services, req: &Request) -> bool {
    let header = |k: &str| req.headers.get(k).map(String::as_str);
    let local_origin = |o: &str| crate::is_local_host(o.split("://").nth(1).unwrap_or(""));
    svc.listen
        .get()
        .is_some_and(|l| crate::listen_is_loopback(l))
        && req.peer_loopback
        && header("host").is_some_and(crate::is_local_host)
        && header("origin").is_none_or(local_origin)
        && ["forwarded", "x-forwarded-for", "x-real-ip", "via"]
            .iter()
            .all(|h| header(h).is_none())
}

fn setting_json(s: &Setting) -> String {
    let default = s.default.as_deref();
    json::object(&[
        ("key", json::string(&s.key)),
        ("label", json::string(&s.label)),
        ("kind", json::string(s.kind.name())),
        (
            "choices",
            json::array(s.choices.iter().map(|c| json::string(c)).collect()),
        ),
        ("required", s.required.to_string()),
        ("default", default.map_or("null".into(), json::string)),
        ("help", json::string(&s.help)),
    ])
}

fn external_json(d: &Installed, used_by: String) -> String {
    let m = d.manifest.as_ref();
    let text = |f: fn(&Manifest) -> &str| m.map_or("null".into(), |m| json::string(f(m)));
    let problem = match &d.state {
        DriverState::Broken(why) => json::string(why),
        _ => "null".into(),
    };
    json::object(&[
        ("name", json::string(&d.id)),
        ("builtin", "false".into()),
        ("title", text(|m| &m.name)),
        ("version", text(|m| &m.version)),
        (
            "description",
            json::string(m.map_or("", |m| &m.description)),
        ),
        ("state", json::string(d.state.name())),
        ("problem", problem),
        (
            "command",
            m.and_then(|m| m.command.as_ref())
                .map_or("null".into(), |c| json::string(&c.join(" "))),
        ),
        ("dir", json::string(&d.dir.display().to_string())),
        (
            "fingerprint",
            d.fingerprint.as_deref().map_or("null".into(), json::string),
        ),
        ("network", m.is_some_and(|m| m.network).to_string()),
        (
            "unknown_space",
            m.is_some_and(|m| m.unknown_space).to_string(),
        ),
        (
            "settings",
            json::array(
                m.map_or(&[][..], |m| &m.settings)
                    .iter()
                    .map(setting_json)
                    .collect(),
            ),
        ),
        (
            "last_error",
            d.last_error.as_ref().map_or("null".into(), |(e, at)| {
                json::object(&[("message", json::string(e)), ("at", at.to_string())])
            }),
        ),
        ("used_by", used_by),
    ])
}

/// 内置的在前，装着的外部驱动在后，存储位置在用、这台机器上却没有的也列出来。
pub(crate) fn list(svc: &Services) -> R {
    let records = locations::list(&svc.meta).map_err(fs_err)?;
    let used_by = |id: &str| {
        let names = records.iter().filter(|r| r.driver == id);
        json::array(names.map(|r| json::string(&r.name)).collect())
    };
    let mut out: Vec<String> = builtin_drivers()
        .iter()
        .map(|d| {
            let i = d.info();
            json::object(&[
                ("name", json::string(&i.name)),
                ("builtin", "true".into()),
                ("description", json::string(&i.description)),
                ("state", json::string("enabled")),
                ("used_by", used_by(&i.name)),
            ])
        })
        .collect();
    let mut known: Vec<String> = builtin_drivers().iter().map(|d| d.info().name).collect();
    // 驱动目录读不了时内置的照样列出，添加存储位置还能用。
    for d in svc.drivers.list().unwrap_or_default() {
        out.push(external_json(&d, used_by(&d.id)));
        known.push(d.id);
    }
    for r in &records {
        if !known.contains(&r.driver) {
            out.push(json::object(&[
                ("name", json::string(&r.driver)),
                ("builtin", "false".into()),
                ("description", json::string("")),
                ("state", json::string("missing")),
                ("used_by", used_by(&r.driver)),
            ]));
            known.push(r.driver.clone());
        }
    }
    Ok(Response::json(200, json::array(out)))
}

/// 驱动目录在哪里、读不了的原因，和从这个浏览器能不能启用驱动。
pub(crate) fn info(svc: &Services, req: &Request) -> R {
    let dir = svc.drivers.dir();
    Ok(Response::json(
        200,
        json::object(&[
            (
                "dir",
                dir.map_or("null".into(), |d| json::string(&d.display().to_string())),
            ),
            (
                "problem",
                svc.drivers
                    .list()
                    .err()
                    .map_or("null".into(), |e| json::string(&e)),
            ),
            ("can_enable", may_enable(svc, req).to_string()),
        ]),
    ))
}

/// 启用。`fingerprint` 是页面上给用户看过的那份的指纹。
pub(crate) fn enable(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let id = param(req, "name")?;
    if !may_enable(svc, req) {
        return Err((
            403,
            format!(
                "启用驱动就是让运行服务的这台机器运行一个程序，只能在这台机器上做：在它的终端里运行 filestore driver enable {id}"
            ),
        ));
    }
    svc.drivers
        .enable(id, param(req, "fingerprint")?)
        .map_err(|e| (409, e))?;
    svc.events.push(format!("在这台机器上启用了驱动 {id}"));
    Ok(ok())
}

/// 停用。还有没下线的存储位置在用时拒绝。
pub(crate) fn disable(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let id = param(req, "name")?;
    let users: Vec<String> = locations::list(&svc.meta)
        .map_err(fs_err)?
        .into_iter()
        .filter(|r| r.driver == id && r.desired != DesiredState::Offline)
        .map(|r| r.name)
        .collect();
    if !users.is_empty() {
        return Err((
            409,
            format!(
                "存储位置 {} 在用驱动 {id}，没有停用；先把它们下线，还没有启用的移除",
                users.join("、")
            ),
        ));
    }
    svc.drivers.disable(id).map_err(|e| (409, e))?;
    svc.events.push(format!("停用了驱动 {id}"));
    Ok(ok())
}
