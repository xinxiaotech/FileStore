//! 驱动：列出、启用、停用外部驱动。

use filestore_core::locations;
use filestore_core::placement::DesiredState;
use filestore_core::storage::builtin_drivers;
use filestore_core::storage::external::{DriverState, Installed, Kind, Manifest, Setting};

use crate::http::{Request, Response};
use crate::params::{need_post, param};
use crate::reply::{R, fs_err, ok};
use crate::{Services, json};

/// 从这个请求不能启用驱动（也就是让这台机器运行一个程序）的原因；看不出不能的是 `None`。比别的写
/// 操作严：只监听本机，而且请求来自这台机器上的浏览器、没有经过代理；有登录的也一样。
///
/// 普通的反向代理不一定留下痕迹，要靠浏览器在写操作里带的 `Origin` 才看得出来，所以启用时还要用
/// [`from_local_page`]；读操作里浏览器不带它，这里说“看不出”不等于能启用。
fn cannot_enable(svc: &Services, req: &Request) -> Option<&'static str> {
    let header = |k: &str| req.headers.get(k).map(String::as_str);
    let listen = svc.listen.get();
    if !listen.is_some_and(|l| crate::server::listen_is_loopback(l)) {
        return Some("服务监听的不是本机地址，别的机器也能访问");
    }
    let direct = req.peer_loopback
        && header("host").is_some_and(crate::auth::is_local_host)
        && ["forwarded", "x-forwarded-for", "x-real-ip", "via"]
            .iter()
            .all(|h| header(h).is_none());
    if !direct || (header("origin").is_some() && !from_local_page(req)) {
        return Some("这个网页不是在这台机器上直接打开的");
    }
    None
}

/// 浏览器说这个请求是本机地址上的网页发的。没有说的不算：别处的浏览器经过代理来、代理去掉了它，或者
/// 根本不是浏览器。
fn from_local_page(req: &Request) -> bool {
    let origin = req.headers.get("origin").and_then(|o| o.split_once("://"));
    origin.is_some_and(|(_, host)| crate::auth::is_local_host(host))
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

/// 内置驱动给人看的名字。
fn title(driver: &str) -> &'static str {
    match driver {
        "local-segments" => "本地目录（合成大文件）",
        _ => "本地目录",
    }
}

/// 内置的本地目录驱动要填的：没有说明文件，写在这里。
fn directory() -> Setting {
    Setting {
        key: "path".into(),
        label: "目录".into(),
        kind: Kind::Path,
        choices: Vec::new(),
        required: true,
        default: None,
        help: String::new(),
        test_subdir: false,
    }
}

fn external_json(d: &Installed, used_by: String) -> String {
    let m = d.manifest.as_ref();
    let text = |f: fn(&Manifest) -> &str| m.map_or("null".into(), |m| json::string(f(m)));
    let problem = match &d.state {
        DriverState::Broken(why) => json::string(why),
        DriverState::Changed(what) => json::string(&format!("程序和启用时不一样了{what}")),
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
            m.and_then(|m| m.shown_command(&d.dir))
                .map_or("null".into(), |c| json::string(&c)),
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
                ("title", json::string(title(&i.name))),
                ("description", json::string(&i.description)),
                ("state", json::string("enabled")),
                ("settings", json::array(vec![setting_json(&directory())])),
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

/// 驱动目录在哪里、读不了的原因。`cannot_enable`：已经看得出从这个浏览器不能启用驱动的原因；空的只是
/// 看不出，启用时可能还会拒绝。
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
            (
                "cannot_enable",
                cannot_enable(svc, req).map_or("null".into(), json::string),
            ),
        ]),
    ))
}

/// 启用。`fingerprint` 是页面上给用户看过的那份的指纹。
pub(crate) fn enable(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let id = param(req, "name")?;
    let no = cannot_enable(svc, req).or_else(|| {
        (!from_local_page(req)).then_some("看不出这个网页是在这台机器上打开的（请求里没有 Origin）")
    });
    if let Some(why) = no {
        return Err((
            403,
            format!(
                "{why}。启用驱动就是让运行服务的这台机器运行一个程序，只能在这台机器上做：在它的终端里运行 filestore driver enable {id}"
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
