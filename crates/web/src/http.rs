//! 极简的 HTTP/1.1 服务：每个连接一个线程，一个请求一个响应，然后关闭连接。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

pub const MAX_BODY: u64 = 1 << 30;

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Box<dyn Read>,
    pub body_len: u64,
    /// 连接是不是来自本机。
    pub peer_loopback: bool,
    /// 同一个连接，用来看对方还在不在。
    peer: Option<TcpStream>,
}

impl Request {
    /// 对方已经断开，没有人等着这次的结果了。请求体要已经读完。
    pub fn abandoned(&self) -> bool {
        self.peer.as_ref().is_some_and(peer_gone)
    }
}

/// 连接的另一头是不是已经关掉了。不等，也不取走收到的内容；还有没读的内容时看不出来，按还在算。
pub fn peer_gone(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let seen = stream.peek(&mut [0; 1]);
    let _ = stream.set_nonblocking(false);
    match seen {
        Ok(n) => n == 0,
        Err(e) => !matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        ),
    }
}

/// 大响应体边读边写：长度，和把内容写到连接里的函数。
pub type Streamer = (u64, Box<dyn FnOnce(&mut dyn Write) -> std::io::Result<()>>);

pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub extra: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// 有值时忽略 `body`，不把整个内容放进内存。
    pub stream: Option<Streamer>,
}

impl Response {
    pub fn json(status: u16, body: String) -> Self {
        Self {
            status,
            content_type: "application/json; charset=utf-8".into(),
            extra: vec![],
            body: body.into_bytes(),
            stream: None,
        }
    }

    pub fn error(status: u16, msg: &str) -> Self {
        Self::json(
            status,
            crate::json::object(&[("error", crate::json::string(msg))]),
        )
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match h {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

/// 表单编码（`application/x-www-form-urlencoded`）的请求体最长多少字节。
const MAX_FORM: u64 = 1 << 20;

/// 读出表单编码的请求体：按出现的顺序，同一个键可以出现几次。整组一起保存的设置放在请求体里
/// （见 `AGENTS.md` 的网页接口约定）。
/// 别的格式（没有说明格式、JSON 等）的请求体拒绝，不当成空的表单：整组替换时空的表单意味着
/// 全部清掉。
pub fn read_form(req: &mut Request) -> Result<Vec<(String, String)>, (u16, String)> {
    let form = req
        .headers
        .get("content-type")
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| {
            v.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        });
    if !form {
        return Err((
            415,
            "请求体要是表单编码的（Content-Type: application/x-www-form-urlencoded）".into(),
        ));
    }
    if req.body_len > MAX_FORM {
        return Err((413, "请求体太大".into()));
    }
    let mut body = String::new();
    req.body
        .by_ref()
        .take(MAX_FORM)
        .read_to_string(&mut body)
        .map_err(|_| (400, "请求体要是 UTF-8 的表单编码".to_string()))?;
    Ok(body
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect())
}

/// 只该放在请求体里的字段出现在查询串里时拒绝，免得它被当成没给。
pub fn refuse_in_query(req: &Request, keys: &[&str]) -> Result<(), (u16, String)> {
    match keys.iter().find(|k| req.query.contains_key(**k)) {
        Some(k) => Err((400, format!("{k} 要放在表单编码的请求体里，不是查询串里"))),
        None => Ok(()),
    }
}

/// 读一个请求；格式不对返回 `Err(要回的状态码)`。
pub fn read_request(stream: &TcpStream) -> Result<Request, u16> {
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
    let mut r = BufReader::new(stream.try_clone().map_err(|_| 500u16)?);
    let mut line = String::new();
    r.by_ref()
        .take(8192)
        .read_line(&mut line)
        .map_err(|_| 400u16)?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().ok_or(400u16)?, parts.next().ok_or(400u16)?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = HashMap::new();
    let mut total = 0;
    loop {
        let mut h = String::new();
        let n = r
            .by_ref()
            .take(8192)
            .read_line(&mut h)
            .map_err(|_| 400u16)?;
        total += n;
        if n == 0 || total > 65536 {
            return Err(431);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    // 分块传输的请求体按长度读不出来：不支持就明说，不能当成空的内容收下。
    if headers.contains_key("transfer-encoding") {
        return Err(411);
    }
    let body_len: u64 = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if body_len > MAX_BODY {
        return Err(413);
    }
    Ok(Request {
        method: method.to_string(),
        path: percent_decode(path),
        query: parse_query(query),
        headers,
        body: Box::new(r.take(body_len)),
        body_len,
        peer_loopback: stream.peer_addr().is_ok_and(|a| a.ip().is_loopback()),
        peer: stream.try_clone().ok(),
    })
}

pub fn write_response(mut stream: &TcpStream, resp: Response) {
    let reason = match resp.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        401 => "Unauthorized",
        412 => "Precondition Failed",
        416 => "Range Not Satisfiable",
        423 => "Locked",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        411 => "Length Required",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n",
        resp.status,
        resp.content_type,
        resp.stream.as_ref().map_or(resp.body.len() as u64, |s| s.0)
    );
    for (k, v) in &resp.extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    match resp.stream {
        Some((_, f)) => {
            let _ = f(&mut stream);
        }
        None => {
            let _ = stream.write_all(&resp.body);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_connection_is_noticed_without_reading_from_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        assert!(!peer_gone(&server));
        client.write_all(b"x").unwrap();
        let mut b = [0; 1];
        server.read_exact(&mut b).unwrap();
        assert_eq!((b, peer_gone(&server)), (*b"x", false));
        drop(client);
        let start = std::time::Instant::now();
        while !peer_gone(&server) {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn decodes_percent_escapes_and_queries() {
        assert_eq!(percent_decode("/a%20b/%E4%B8%AD"), "/a b/中");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
        let q = parse_query("path=%2Fx%2Fy&flag=1&e=");
        assert_eq!(q["path"], "/x/y");
        assert_eq!(q["e"], "");
    }
}
