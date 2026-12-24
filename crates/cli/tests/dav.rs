//! 端到端：用原始 HTTP 请求走一遍 WebDAV。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cli(db: &Path, args: &[&str]) {
    assert!(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(db)
            .args(args)
            .status()
            .unwrap()
            .success()
    );
}

/// 创建文件系统，并把整个文件系统的保留空间设成 0。测试的存储位置都在临时目录里，内置默认的
/// 保留空间比较的是那里真实的可用空间：不设成 0，测试过不过就取决于机器上还剩多少空间。
fn create_fs(db: &Path, args: &[&str]) {
    cli(db, &[&["fs", "create"], args].concat());
    cli(db, &["fs", "reserve", "0"]);
}

fn start(db: &Path, auth: Option<&str>) -> (Server, String) {
    start_with(db, auth, true)
}

fn start_with(db: &Path, auth: Option<&str>, webdav: bool) -> (Server, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_filestore"));
    // 本机配置和元数据库放在一起，各个测试互不影响。
    cmd.env("FILESTORE_CONFIG_DIR", db.with_file_name("config"))
        .arg("--db")
        .arg(db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped());
    if webdav {
        cmd.arg("--webdav");
    }
    if let Some(a) = auth {
        cmd.env("FILESTORE_AUTH", a);
    }
    let mut child = cmd.spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0);
        if let Some(r) = l.trim().strip_prefix("网页界面：http://") {
            break r.trim_end_matches('/').to_string();
        }
    };
    // 管道的读端不能提前关掉，否则服务往标准错误写日志会失败。
    std::thread::spawn(move || for _ in lines.lines() {});
    (Server(child), addr)
}

fn req(
    addr: &str,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    let mut r = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        r.push_str(&format!("{k}: {v}\r\n"));
    }
    r.push_str("\r\n");
    s.write_all(r.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)
        .unwrap_or_else(|e| panic!("{method} {target}: {e}"));
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, head, raw[split + 4..].to_vec())
}

fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "1024"]);
    cli(
        &db,
        &[
            "location",
            "add",
            "--enable",
            "d1",
            "--driver",
            "local-dir",
            "-c",
            &format!("path={}", disk.display()),
        ],
    );
    (dir, db)
}

#[test]
fn webdav_is_off_unless_asked_for() {
    let (_dir, db) = setup();
    let (_s, a) = start_with(&db, None, false);
    let (c, _, body) = req(&a, "OPTIONS", "/dav/", &[], b"");
    assert_eq!(c, 404);
    assert!(String::from_utf8_lossy(&body).contains("--webdav"));
    let (_, _, status) = req(&a, "GET", "/api/status", &[], b"");
    assert!(String::from_utf8_lossy(&status).contains("\"webdav\":false"));
    drop(_s);
    let (_s2, a2) = start(&db, None);
    let (_, _, status) = req(&a2, "GET", "/api/status", &[], b"");
    assert!(String::from_utf8_lossy(&status).contains("\"webdav\":true"));
}

#[test]
fn webdav_is_switched_while_running_and_remembered_on_this_machine() {
    let (dir, db) = setup();
    let switch = |a: &str, on: bool| {
        let target = if on {
            "/api/webdav?on=1"
        } else {
            "/api/webdav"
        };
        let own = [("X-Requested-With", "filestore")];
        let (c, _, body) = req(a, "POST", target, &own, b"");
        (c, String::from_utf8_lossy(&body).into_owned())
    };
    let answers = |a: &str| req(a, "OPTIONS", "/dav/", &[], b"").0 == 200;
    let (s, a) = start_with(&db, None, false);
    assert!(!answers(&a));
    // 不是从自己的网页来的请求不能打开它。
    assert_eq!(req(&a, "POST", "/api/webdav?on=1", &[], b"").0, 403);
    assert!(!answers(&a));
    assert_eq!(switch(&a, true).0, 200);
    assert!(answers(&a));
    drop(s);
    // 重启之后还开着；关掉之后重启就不再开。
    let (s, a) = start_with(&db, None, false);
    assert!(answers(&a));
    assert_eq!(switch(&a, false).0, 200);
    assert!(!answers(&a));
    drop(s);
    let (s, a) = start_with(&db, None, false);
    assert!(!answers(&a));
    drop(s);
    // 启动参数打开的也关得掉，只管这次运行。
    let (s, a) = start_with(&db, None, true);
    assert!(answers(&a));
    assert_eq!(switch(&a, false).0, 200);
    assert!(!answers(&a));
    // 又在网页上打开的就记下了，不带参数启动也会打开：状态里说得出来。
    let recorded = |a: &str| {
        let status = req(a, "GET", "/api/status", &[], b"").2;
        String::from_utf8_lossy(&status).contains("\"webdav_recorded\":true")
    };
    assert!(!recorded(&a));
    assert_eq!(switch(&a, true).0, 200);
    assert!(recorded(&a));
    drop(s);
    // 本机配置看不懂：打不开并说明原因，不改那个文件；带参数启动的照样关得掉。
    let (s, a) = start_with(&db, None, false);
    assert!(answers(&a) && recorded(&a));
    drop(s);
    let file = std::fs::read_dir(dir.path().join("config/mounts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(&file, "garbage\n").unwrap();
    let (s, a) = start_with(&db, None, false);
    assert!(!answers(&a));
    let (c, body) = switch(&a, true);
    assert_eq!(c, 409, "{body}");
    assert!(body.contains("看不懂"), "{body}");
    assert!(!answers(&a));
    drop(s);
    let (_s, a) = start_with(&db, None, true);
    let (c, body) = switch(&a, false);
    assert_eq!(c, 200, "{body}");
    assert!(body.contains("看不懂"), "{body}");
    assert!(!answers(&a));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "garbage\n");
}

#[test]
fn webdav_basic_operations() {
    let (_dir, db) = setup();
    let (_s, a) = start(&db, None);

    let (c, head, _) = req(&a, "OPTIONS", "/dav/", &[], b"");
    assert_eq!(c, 200);
    assert!(head.to_lowercase().contains("dav: 1, 2"), "{head}");

    assert_eq!(req(&a, "MKCOL", "/dav/docs", &[], b"").0, 201);
    assert_eq!(req(&a, "MKCOL", "/dav/docs", &[], b"").0, 405);
    assert_eq!(req(&a, "MKCOL", "/dav/nope/sub", &[], b"").0, 409);

    let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        req(&a, "PUT", "/dav/docs/%E4%B8%AD%20a.bin", &[], &payload).0,
        201
    );
    assert_eq!(
        req(&a, "PUT", "/dav/docs/%E4%B8%AD%20a.bin", &[], b"v2").0,
        204
    );
    assert_eq!(
        req(&a, "PUT", "/dav/docs/%E4%B8%AD%20a.bin", &[], &payload).0,
        204
    );
    assert_eq!(req(&a, "PUT", "/dav/docs", &[], b"x").0, 405);

    // 不留下临时文件。
    let (c, _, body) = req(&a, "PROPFIND", "/dav/docs/", &[("Depth", "1")], b"");
    let xml = String::from_utf8(body).unwrap();
    assert_eq!(c, 207);
    assert!(
        xml.contains("/dav/docs/%E4%B8%AD%20a.bin") && xml.contains("<D:getcontentlength>5000<"),
        "{xml}"
    );
    assert!(!xml.contains(".dav-upload"), "{xml}");
    assert!(xml.contains("<D:collection/>"));
    // Depth: 0 只有自己。
    let (_, _, body) = req(&a, "PROPFIND", "/dav/docs", &[("Depth", "0")], b"");
    assert!(!String::from_utf8(body).unwrap().contains("a.bin"));
    assert_eq!(
        req(&a, "PROPFIND", "/dav/missing", &[("Depth", "0")], b"").0,
        404
    );

    let (c, _, body) = req(&a, "GET", "/dav/docs/%E4%B8%AD%20a.bin", &[], b"");
    assert_eq!((c, body), (200, payload.clone()));
    let (c, head, body) = req(
        &a,
        "GET",
        "/dav/docs/%E4%B8%AD%20a.bin",
        &[("Range", "bytes=100-199")],
        b"",
    );
    assert_eq!(c, 206);
    assert!(head.contains("bytes 100-199/5000"), "{head}");
    assert_eq!(body, payload[100..200]);
    let (c, _, body) = req(
        &a,
        "GET",
        "/dav/docs/%E4%B8%AD%20a.bin",
        &[("Range", "bytes=-10")],
        b"",
    );
    assert_eq!((c, body), (206, payload[4990..].to_vec()));
    assert_eq!(
        req(
            &a,
            "GET",
            "/dav/docs/%E4%B8%AD%20a.bin",
            &[("Range", "bytes=9000-")],
            b""
        )
        .0,
        416
    );
    assert_eq!(
        req(&a, "HEAD", "/dav/docs/%E4%B8%AD%20a.bin", &[], b"").0,
        200
    );
    assert_eq!(req(&a, "GET", "/dav/docs/none", &[], b"").0, 404);

    // 复制、移动、覆盖规则。
    let dest = format!("http://{a}/dav/docs/copy.bin");
    assert_eq!(
        req(
            &a,
            "COPY",
            "/dav/docs/%E4%B8%AD%20a.bin",
            &[("Destination", &dest)],
            b""
        )
        .0,
        201
    );
    assert_eq!(req(&a, "GET", "/dav/docs/copy.bin", &[], b"").2, payload);
    assert_eq!(
        req(
            &a,
            "COPY",
            "/dav/docs/%E4%B8%AD%20a.bin",
            &[("Destination", &dest), ("Overwrite", "F")],
            b""
        )
        .0,
        412
    );
    assert_eq!(
        req(
            &a,
            "COPY",
            "/dav/docs/%E4%B8%AD%20a.bin",
            &[("Destination", &dest)],
            b""
        )
        .0,
        204
    );
    let moved = format!("http://{a}/dav/moved");
    assert_eq!(
        req(&a, "MOVE", "/dav/docs", &[("Destination", &moved)], b"").0,
        201
    );
    assert_eq!(req(&a, "GET", "/dav/docs/copy.bin", &[], b"").0, 404);
    assert_eq!(req(&a, "GET", "/dav/moved/copy.bin", &[], b"").2, payload);
    // 把目录移进自己里面：拒绝。
    let into = format!("http://{a}/dav/moved/inner");
    assert_eq!(
        req(&a, "MOVE", "/dav/moved", &[("Destination", &into)], b"").0,
        403
    );

    assert_eq!(req(&a, "LOCK", "/dav/moved/copy.bin", &[], b"").0, 200);
    assert_eq!(req(&a, "UNLOCK", "/dav/moved/copy.bin", &[], b"").0, 204);

    // 目录递归删除。
    assert_eq!(req(&a, "DELETE", "/dav/moved", &[], b"").0, 204);
    assert_eq!(
        req(&a, "PROPFIND", "/dav/moved", &[("Depth", "0")], b"").0,
        404
    );
    assert_eq!(req(&a, "DELETE", "/dav/moved", &[], b"").0, 404);

    // 和命令行共用同一份数据。
    assert_eq!(req(&a, "PUT", "/dav/shared.txt", &[], b"from dav").0, 201);
}

#[test]
fn webdav_requires_the_password_when_configured_and_relaxes_host_checks_only_with_a_login() {
    let (_dir, db) = setup();
    let (_s, a) = start(&db, Some("me:secret"));
    assert_eq!(req(&a, "PROPFIND", "/dav/", &[("Depth", "0")], b"").0, 401);
    // base64("me:secret") = bWU6c2VjcmV0
    assert_eq!(
        req(
            &a,
            "PROPFIND",
            "/dav/",
            &[("Depth", "0"), ("Authorization", "Basic bWU6c2VjcmV0")],
            b""
        )
        .0,
        207
    );
    assert_eq!(
        req(
            &a,
            "PROPFIND",
            "/dav/",
            &[("Depth", "0"), ("Authorization", "Basic d3Jvbmc6eA==")],
            b""
        )
        .0,
        401
    );

    // 设置了登录：通过认证的请求可以用任何主机名访问，没认证的还是拒绝。
    let raw = |addr: &str, extra: &str| {
        let mut s = TcpStream::connect(addr).unwrap();
        write!(
            s,
            "PROPFIND /dav/ HTTP/1.1\r\nHost: nas.example\r\nDepth: 0\r\n{extra}\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    };
    assert!(raw(&a, "Authorization: Basic bWU6c2VjcmV0\r\n").starts_with("HTTP/1.1 207"));
    assert!(raw(&a, "").starts_with("HTTP/1.1 401"));
    // 没设置登录：外来的主机名一律拒绝，防止别的网页借浏览器访问。
    let db2 = _dir.path().join("plain.db");
    create_fs(&db2, &[]);
    let (_s2, b) = start(&db2, None);
    let out = raw(&b, "");
    assert!(out.starts_with("HTTP/1.1 403"), "{out}");
}

#[test]
fn a_chunked_upload_is_refused_instead_of_stored_empty() {
    let (_dir, db) = setup();
    let (_server, addr) = start(&db, None);
    // 不带长度、分块传输的 PUT（例如 `curl -T -`）：要明确拒绝，不能回 201 而存成空文件。
    let mut s = TcpStream::connect(&addr).unwrap();
    let head =
        format!("PUT /dav/c.txt HTTP/1.1\r\nHost: {addr}\r\nTransfer-Encoding: chunked\r\n\r\n");
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(b"e\r\nhello chunked\n\r\n0\r\n\r\n").unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw);
    assert!(text.starts_with("HTTP/1.1 411"), "{text}");
    assert_eq!(req(&addr, "GET", "/dav/c.txt", &[], b"").0, 404);
}

#[test]
fn an_upload_with_no_room_is_answered_as_insufficient_storage() {
    let (_dir, db) = setup();
    // 唯一的存储位置保留全部空间：放不下新数据。
    cli(&db, &["fs", "reserve", "100%"]);
    let (_server, addr) = start(&db, None);
    let (c, _, body) = req(&addr, "PUT", "/dav/full.bin", &[], &[7u8; 5000]);
    assert_eq!(c, 507, "{}", String::from_utf8_lossy(&body));
    assert!(
        String::from_utf8_lossy(&body).contains("触到保留空间"),
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(req(&addr, "GET", "/dav/full.bin", &[], b"").0, 404);
}

#[test]
fn an_upload_with_no_storage_location_to_take_it_is_not_called_insufficient_storage() {
    let (_dir, db) = setup();
    // 唯一的存储位置下线了：缺的不是空间，不能回答 507 让客户端以为盘满了。
    cli(&db, &["location", "set", "d1", "--desired", "offline"]);
    let (_server, addr) = start(&db, None);
    let (c, _, body) = req(&addr, "PUT", "/dav/off.bin", &[], &[7u8; 5000]);
    let body = String::from_utf8_lossy(&body);
    assert_eq!(c, 503, "{body}");
    assert!(body.contains("已下线"), "{body}");
    assert_eq!(req(&addr, "GET", "/dav/off.bin", &[], b"").0, 404);
}
