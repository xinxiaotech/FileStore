//! 谁可以用：登录，没有设置登录时只接受用本机地址打开的页面。

use crate::http::{Request, Response};

pub(crate) fn is_local_host(h: &str) -> bool {
    let host = h.rsplit_once(':').map_or(h, |(a, p)| {
        if p.chars().all(|c| c.is_ascii_digit()) {
            a
        } else {
            h
        }
    });
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// 是否设置了登录（环境变量 `FILESTORE_AUTH=用户名:密码`）。
pub(crate) fn auth_configured() -> bool {
    std::env::var("FILESTORE_AUTH").is_ok_and(|v| !v.is_empty())
}

fn authorized(req: &Request) -> bool {
    let Ok(want) = std::env::var("FILESTORE_AUTH") else {
        return true;
    };
    let Some(v) = req.headers.get("authorization") else {
        return false;
    };
    let Some(b64) = v.strip_prefix("Basic ") else {
        return false;
    };
    base64_decode(b64.trim()).is_some_and(|got| got == want.as_bytes())
}

pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// 登录，没有设置登录时是 Host 和 Origin 的检查；拒绝时返回响应。
pub(crate) fn guard(req: &Request) -> Option<Response> {
    if auth_configured() {
        // 有登录保护时，没有通过认证的请求一律拒绝；通过的可以从任何地址访问，
        // Host 和 Origin 的限制不再需要。
        if authorized(req) {
            return None;
        }
        let mut r = Response::error(401, "需要登录");
        r.extra.push((
            "WWW-Authenticate".into(),
            "Basic realm=\"FileStore\"".into(),
        ));
        return Some(r);
    }
    // 没有登录时只接受用本机的地址打开的页面，免得别的网页借浏览器发请求。
    match req.headers.get("host") {
        Some(h) if is_local_host(h) => {}
        _ => return Some(Response::error(403, "host not allowed")),
    }
    if let Some(o) = req.headers.get("origin") {
        let host = o.split("://").nth(1).unwrap_or("");
        if !is_local_host(host) {
            return Some(Response::error(403, "origin not allowed"));
        }
    }
    None
}
