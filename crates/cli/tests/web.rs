//! 端到端：启动 `serve`，用原始 HTTP 请求走一遍网页界面的接口。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

fn cli(db: &Path, args: &[&str]) {
    let st = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(args)
        .status()
        .unwrap();
    assert!(st.success(), "{args:?}");
}

/// 创建文件系统，并把文件系统级的保留空间设成 0。测试的存储位置都在临时目录里，内置默认的
/// 保留空间比较的是那里真实的可用空间：不设成 0，测试过不过就取决于机器上还剩多少空间。
fn create_fs(db: &Path, args: &[&str]) {
    cli(db, &[&["fs", "create"], args].concat());
    cli(db, &["fs", "reserve", "0"]);
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 没有什么会读不到时，强制移除的预览给的 `confirm`。
const NO_LOSS: &str = "00000000000000000000000000000000";

fn http(
    addr: &str,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    let mut req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, raw[split + 4..].to_vec())
}

const X: (&str, &str) = ("X-Requested-With", "filestore");

/// 改放置设置：`query` 是查询串（op、action、id），`body` 是表单编码的请求体。保存时先读出版本号。
fn policy_change(addr: &str, query: &str, body: &str) -> (u16, String) {
    let version = if query.contains("action=save") {
        let (_, pol) = http(addr, "GET", "/api/policy", &[], b"");
        let pol = String::from_utf8(pol).unwrap();
        let at = pol.find("\"version\":\"").unwrap() + 11;
        format!("&version={}", &pol[at..at + pol[at..].find('"').unwrap()])
    } else {
        String::new()
    };
    let (code, out) = http(
        addr,
        "POST",
        &format!("/api/policy/change?{query}{version}"),
        &[X, ("Content-Type", "application/x-www-form-urlencoded")],
        body.as_bytes(),
    );
    (code, String::from_utf8(out).unwrap())
}

/// 回应里 `"name":"…"` 那个副本要求的编号。
fn requirement_id(policy: &str, name: &str) -> String {
    let at = policy.find(&format!("\"name\":\"{name}\"")).unwrap();
    let start = policy[..at].rfind("\"id\":").unwrap() + 5;
    policy[start..policy[start..].find(',').unwrap() + start].to_string()
}

/// 路径在 JSON 字符串里的写法：反斜杠要转义。
fn in_json(path: &std::path::Path) -> String {
    path.display().to_string().replace('\\', "\\\\")
}

#[test]
fn browse_upload_download_delete_and_guard_rails() {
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

    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    let _server = Server(child);

    let (c, page) = http(&addr, "GET", "/", &[], b"");
    assert_eq!(c, 200);
    assert!(String::from_utf8_lossy(&page).contains("FileStore"));

    // 写请求没带头：拒绝；Host 不是本机：拒绝。
    assert_eq!(http(&addr, "POST", "/api/mkdir?path=/a", &[], b"").0, 403);
    let mut s = TcpStream::connect(&addr).unwrap();
    s.write_all(b"GET /api/status HTTP/1.1\r\nHost: evil.example\r\n\r\n")
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 403"), "{out}");

    assert_eq!(
        http(&addr, "POST", "/api/mkdir?path=/docs", &[X], b"").0,
        200
    );
    let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/upload?path=/docs/%E4%B8%AD%20x.bin",
            &[X],
            &payload
        )
        .0,
        200
    );
    // 已存在时需要确认才覆盖。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/upload?path=/docs/%E4%B8%AD%20x.bin",
            &[X],
            b"new"
        )
        .0,
        409
    );
    let (c, listing) = http(&addr, "GET", "/api/ls?path=/docs", &[], b"");
    let listing = String::from_utf8(listing).unwrap();
    assert_eq!(c, 200);
    assert!(
        listing.contains("\"name\":\"中 x.bin\"") && listing.contains("\"length\":\"5000\"")
            || listing.contains("\"length\":5000"),
        "{listing}"
    );
    let (c, body) = http(
        &addr,
        "GET",
        "/api/download?path=/docs/%E4%B8%AD%20x.bin",
        &[],
        b"",
    );
    assert_eq!((c, body), (200, payload.clone()));

    // 列表里每个文件带副本状况；一份的策略、一个存储位置：已达成。
    let (_, listing) = http(&addr, "GET", "/api/ls?path=/docs", &[], b"");
    let listing = String::from_utf8(listing).unwrap();
    assert!(
        listing.contains("\"health\":{\"state\":\"ok\",\"need\":1,\"have\":1,\"unavailable\":0"),
        "{listing}"
    );
    // 保底份数：要求 1 份，有 1 份，没有靠缓存副本。
    assert!(
        listing.contains("\"min_copies\":{\"required\":1,\"have\":1,\"cache\":0}"),
        "{listing}"
    );
    // 文件详情：放置状态、副本所在的存储位置、存储结构（5000 字节、tile 1024 字节，5 个 tile）。
    let file = "/api/file?path=/docs/%E4%B8%AD%20x.bin";
    let (c, detail) = http(&addr, "GET", file, &[], b"");
    let detail = String::from_utf8(detail).unwrap();
    assert_eq!(c, 200, "{detail}");
    for want in [
        "\"tile_size\":1024",
        "\"tile_count\":5",
        "\"readable\":\"all\"",
        "\"location\":\"d1\"",
        "\"needed\":1,\"have\":1,\"available\":1",
        "\"min_copies\":{\"required\":1,\"count_by\":null,\"have\":1,\"cache\":0}",
        "\"protected_cache_object_count\":0",
        "\"index\":4,\"slice_count\":1",
    ] {
        assert!(detail.contains(want), "缺少 {want}：{detail}");
    }
    // 最后一个 tile 不满；object 带校验和算法和各副本。
    let (c, tile) = http(
        &addr,
        "GET",
        "/api/file/tile?path=/docs/%E4%B8%AD%20x.bin&index=4",
        &[],
        b"",
    );
    let tile = String::from_utf8(tile).unwrap();
    assert_eq!(c, 200, "{tile}");
    assert!(
        tile.contains("\"offset\":4096,\"length\":904")
            && tile.contains("\"checksum_algo\":\"BLAKE3\"")
            && tile.contains("\"location\":\"d1\""),
        "{tile}"
    );
    // 目录里有多少东西（删除前给用户看）。
    let (_, du) = http(&addr, "GET", "/api/du?path=/", &[], b"");
    assert_eq!(
        String::from_utf8(du).unwrap(),
        "{\"file_count\":1,\"dir_count\":1,\"bytes\":5000}"
    );
    // 下载前的检查：读得到。
    let (_, check) = http(
        &addr,
        "GET",
        "/api/download/check?path=/docs/%E4%B8%AD%20x.bin",
        &[],
        b"",
    );
    assert_eq!(String::from_utf8(check).unwrap(), "{\"readable\":true}");
    // 核对这个文件：先看要读多少，开始后等它核对完，每份副本都无误。
    let verify = "/api/file/verify?path=/docs/%E4%B8%AD%20x.bin";
    let get = |method: &str, url: &str| {
        let (c, body) = http(&addr, method, url, &[X], b"");
        let body = String::from_utf8(body).unwrap();
        assert_eq!(c, 200, "{body}");
        body
    };
    let wait_done = || {
        let start = std::time::Instant::now();
        loop {
            let v = get("GET", verify);
            if v.contains("\"phase\":\"done\"") {
                return v;
            }
            assert!(start.elapsed().as_secs() < 60, "核对没有结束：{v}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    let v = get("GET", verify);
    assert!(
        v.starts_with("{\"phase\":\"idle\",\"plan\":{\"replica_count\":5,\"bytes\":5000}"),
        "{v}"
    );
    get(
        "POST",
        "/api/file/verify/start?path=/docs/%E4%B8%AD%20x.bin",
    );
    let v = wait_done();
    assert!(
        v.contains("\"done\":5")
            && v.contains("\"counts\":{\"ok\":5,\"corrupt\":0,\"missing\":0,\"unreachable\":0}")
            && v.contains("{\"index\":4,\"check\":\"ok\"}"),
        "{v}"
    );
    let tile = get("GET", "/api/file/tile?path=/docs/%E4%B8%AD%20x.bin&index=4");
    assert!(tile.contains("\"check\":\"ok\""), "{tile}");
    // 把最后一个 tile 的 object（904 字节）在存储位置里改坏，再核对：报告损坏，唯一的一份坏了就是丢失。
    fn files_under(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                files_under(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    let mut objects = Vec::new();
    files_under(&disk, &mut objects);
    let victim = objects
        .iter()
        .find(|p| p.metadata().unwrap().len() == 904)
        .expect("没找到 904 字节的 object");
    let good = std::fs::read(victim).unwrap();
    let mut bad = good.clone();
    bad[0] ^= 0xff;
    std::fs::write(victim, &bad).unwrap();
    get(
        "POST",
        "/api/file/verify/start?path=/docs/%E4%B8%AD%20x.bin",
    );
    let v = wait_done();
    assert!(
        v.contains("\"counts\":{\"ok\":4,\"corrupt\":1,\"missing\":0,\"unreachable\":0}")
            && v.contains("{\"index\":4,\"check\":\"problem\"}")
            && v.contains("\"location\":\"d1\"")
            && v.contains("\"state\":\"corrupt\",\"has_good\":false,\"waiting\":false"),
        "{v}"
    );
    let tile = get("GET", "/api/file/tile?path=/docs/%E4%B8%AD%20x.bin&index=4");
    assert!(tile.contains("\"check\":\"corrupt\""), "{tile}");
    // 放回原样，关闭结果：回到没有核对过的样子，tile 细节里也不再带核对状态。
    std::fs::write(victim, &good).unwrap();
    let v = get(
        "POST",
        "/api/file/verify/close?path=/docs/%E4%B8%AD%20x.bin",
    );
    assert!(v.starts_with("{\"phase\":\"idle\""), "{v}");
    let tile = get("GET", "/api/file/tile?path=/docs/%E4%B8%AD%20x.bin&index=4");
    assert!(tile.contains("\"check\":null"), "{tile}");
    // 覆盖上传传到一半断开：旧内容保持原样，不留下临时文件。
    {
        let mut s = TcpStream::connect(&addr).unwrap();
        s.write_all(
            format!(
                "POST /api/upload?path=/docs/%E4%B8%AD%20x.bin&overwrite=1 HTTP/1.1\r\nHost: {addr}\r\nX-Requested-With: filestore\r\nContent-Length: 100\r\n\r\nonly ten b"
            )
            .as_bytes(),
        )
        .unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        assert!(out.starts_with("HTTP/1.1 400"), "{out}");
    }
    let (c, body) = http(
        &addr,
        "GET",
        "/api/download?path=/docs/%E4%B8%AD%20x.bin",
        &[],
        b"",
    );
    assert_eq!((c, body), (200, payload.clone()));
    let (_, listing) = http(&addr, "GET", "/api/ls?path=/docs", &[], b"");
    assert!(!String::from_utf8(listing).unwrap().contains(".upload-"));

    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    let loc = String::from_utf8(loc).unwrap();
    assert!(
        loc.contains("\"name\":\"d1\"") && loc.contains("\"online\":true"),
        "{loc}"
    );
    // 存储位置带着 ID 和占用的字节数（刚上传的 5000 字节只有这一份）。
    assert!(
        loc.contains("\"id\":\"")
            && loc.contains("\"replica_bytes\":5000")
            && loc.contains("\"only_copy_bytes\":5000")
            && loc.contains("\"error\":null,\"error_at\":null,\"error_resolved\":false"),
        "{loc}"
    );
    let (_, st) = http(&addr, "GET", "/api/status", &[], b"");
    let st = String::from_utf8(st).unwrap();
    assert!(
        st.contains(&format!("\"listen\":\"{addr}\""))
            && st.contains("\"auth\":false")
            && st.contains("\"tile_size\":1024")
            && st.contains("\"mount_count\":0"),
        "{st}"
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/desired?name=d1&desired=read-only",
            &[X],
            b""
        )
        .0,
        200
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/desired?name=d1&desired=bogus",
            &[X],
            b""
        )
        .0,
        400
    );
    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    assert!(
        String::from_utf8(loc)
            .unwrap()
            .contains("\"desired\":\"read-only\"")
    );
    // 运行中添加存储位置，立即接入；策略可以读写。
    let disk2 = dir.path().join("disk2");
    std::fs::create_dir(&disk2).unwrap();
    let add_url = |name: &str, disk: &Path| {
        let disk = disk.display();
        format!("/api/location/add?name={name}&driver=local-dir&config=path%3D{disk}")
    };
    let add = add_url("d2", &disk2);
    assert_eq!(http(&addr, "POST", &add, &[X], b"").0, 200);
    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    let loc = String::from_utf8(loc).unwrap();
    assert!(
        loc.contains("\"name\":\"d2\"") && loc.contains("\"attached\":true"),
        "{loc}"
    );
    // 添加之后是待启用，只能启用；添加时带 enable=1 的马上启用。
    let desired = |name: &str| {
        let (_, all) = http(&addr, "GET", "/api/locations", &[], b"");
        let all = String::from_utf8(all).unwrap();
        let (_, at) = all.split_once(&format!("\"name\":\"{name}\"")).unwrap();
        let (_, d) = at.split_once("\"desired\":\"").unwrap();
        d.split('"').next().unwrap().to_string()
    };
    assert_eq!(desired("d2"), "pending");
    let set = |d: &str| {
        let url = format!("/api/location/desired?name=d2&desired={d}");
        http(&addr, "POST", &url, &[X], b"").0
    };
    assert_eq!((set("drained"), set("pending")), (409, 400));
    // 没有这个存储位置：不论做什么都是 404。
    for what in [
        "desired?desired=enabled&",
        "desired?desired=drained&",
        "cancel-drain?",
        "online?",
        "remove?",
        "tags?tags=a%3Db&",
        "rename?new_name=x&",
        "reserve?bytes=1&",
        "auto-online?state=on&",
        "benchmark?",
        "encryption?to=off&",
    ] {
        let url = format!("/api/location/{what}name=nope");
        assert_eq!(http(&addr, "POST", &url, &[X], b"").0, 404, "{what}");
    }
    assert_eq!((set("enabled"), desired("d2")), (200, "enabled".into()));
    let disk3 = dir.path().join("disk3");
    std::fs::create_dir(&disk3).unwrap();
    let add = add_url("d3", &disk3) + "&enable=1";
    let (c, out) = http(&addr, "POST", &add, &[X], b"");
    assert_eq!(c, 200, "{}", String::from_utf8_lossy(&out));
    assert_eq!(desired("d3"), "enabled");
    let remove = format!("/api/location/remove?name=d3&force=1&confirm={NO_LOSS}");
    assert_eq!(http(&addr, "POST", &remove, &[X], b"").0, 200);
    // 改名：新名字立刻生效，再改回来；和别的存储位置重名时拒绝。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/rename?name=d2&new_name=second",
            &[X],
            b""
        )
        .0,
        200
    );
    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    let loc = String::from_utf8(loc).unwrap();
    assert!(
        loc.contains("\"name\":\"second\"") && !loc.contains("\"name\":\"d2\""),
        "{loc}"
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/rename?name=second&new_name=d1",
            &[X],
            b""
        )
        .0,
        409
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/rename?name=second&new_name=d2",
            &[X],
            b""
        )
        .0,
        200
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/add?name=d2&driver=local-dir&config=path%3Dx",
            &[X],
            b""
        )
        .0,
        409
    );
    // 使用中的不能直接移除。先排空再改放置设置：下面要求两份，它还在用的话，常驻进程随时会往这里
    // 复制，而别处放不下第二份，就排不空了。
    let (c, out) = http(&addr, "POST", "/api/location/remove?name=d2", &[X], b"");
    assert_eq!(c, 409, "{}", String::from_utf8_lossy(&out));
    assert_eq!(set("drained"), 200);
    // 放置设置：先建副本要求，文件系统级设置引用它们。
    for body in [
        "name=two&count=2&selector=&spread_by=",
        "name=ssd&count=1&selector=tier%3Dssd&spread_by=",
    ] {
        let (c, out) = policy_change(&addr, "op=create_requirement&action=save", body);
        assert_eq!(c, 200, "{out}");
    }
    let (_, pol) = http(&addr, "GET", "/api/policy", &[], b"");
    let pol = String::from_utf8(pol).unwrap();
    let (two, ssd) = (requirement_id(&pol, "two"), requirement_id(&pol, "ssd"));
    let (c, out) = policy_change(
        &addr,
        "op=set_default_policy&action=save",
        &format!("durable={two}&write=1&write_cache={ssd}&write_ttl=60"),
    );
    assert_eq!(c, 200, "{out}");
    let (_, pol) = http(&addr, "GET", "/api/policy", &[], b"");
    let pol = String::from_utf8(pol).unwrap();
    assert!(
        pol.contains(&format!(
            "\"default_policy\":{{\"durable_requirement\":{two},\"min_copies\":null,\"read\":null,\"write\":{{\"concurrent_copies\":\"all\",\"cache\":{ssd},\"ttl\":60}}}}"
        )) && pol.contains("\"used_by\":[\"文件系统级设置 · 预期位置\"]")
            && pol.contains("\"warnings\":[]"),
        "{pol}"
    );
    let parts = format!("durable={two}&write=1&write_cache={ssd}&write_ttl=60");
    for (extra, code) in [
        ("&min_copies=2&count_by=disk", 200),
        ("&min_copies=0", 400),
        ("&min_copies=1&count_by=disk%3Da", 400),
        ("&min_copies=x", 400),
        ("&write_cache=&concurrent_copies=0", 400),
        ("&write_cache=999", 400),
    ] {
        let body = format!("{parts}{extra}");
        let (c, out) = policy_change(&addr, "op=set_default_policy&action=save", &body);
        assert_eq!(c, code, "{body}：{out}");
    }
    let (_, pol) = http(&addr, "GET", "/api/policy", &[], b"");
    let pol = String::from_utf8(pol).unwrap();
    assert!(
        pol.contains("\"min_copies\":{\"copies\":2,\"count_by\":\"disk\"}"),
        "{pol}"
    );
    // 只预览、不保存：回应是预览和看得出的矛盾，再读还是原来的。
    let (c, out) = policy_change(
        &addr,
        "op=set_default_policy&action=preview",
        &format!("{parts}&min_copies=3"),
    );
    assert_eq!(c, 200, "{out}");
    assert!(
        out.contains("\"preview\":{\"file_count\":1,") && out.contains("写入会失败"),
        "{out}"
    );
    let (_, pol) = http(&addr, "GET", "/api/policy", &[], b"");
    assert!(
        String::from_utf8(pol)
            .unwrap()
            .contains("\"copies\":2,\"count_by\":\"disk\"")
    );
    // 保存要带读出设置时的版本号：没带或过时的拒绝。
    let (c, _) = http(
        &addr,
        "POST",
        "/api/policy/change?op=set_default_policy&action=save&version=0",
        &[X, ("Content-Type", "application/x-www-form-urlencoded")],
        b"min_copies=1",
    );
    assert_eq!(c, 409);
    // 还在用的副本要求不能删。
    let (c, out) = policy_change(
        &addr,
        &format!("op=delete_requirement&action=save&id={ssd}"),
        "",
    );
    assert_eq!(c, 400, "{out}");
    assert!(out.contains("还在用"), "{out}");
    // 空的、已排空的存储位置可以直接移除。
    let (c, out) = http(&addr, "POST", "/api/location/remove?name=d2", &[X], b"");
    assert_eq!(c, 200, "{}", String::from_utf8_lossy(&out));
    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    assert!(!String::from_utf8(loc).unwrap().contains("\"name\":\"d2\""));
    // 全部改回内置默认要明说。
    let (c, out) = policy_change(&addr, "op=set_default_policy&action=save", "clear=1");
    assert_eq!(c, 200, "{out}");
    assert_eq!(
        http(&addr, "POST", "/api/maintain?task=check", &[X], b"").0,
        200
    );
    // 等着做完的检查也登记成结束的任务，记下了结果；常驻进程定期做的几种任务列出安排。
    let tasks = || String::from_utf8(http(&addr, "GET", "/api/tasks", &[], b"").1).unwrap();
    // 常驻进程自己的调和、快照可能正在做，或者在它之后才做完：等到都做完，不管次序。
    let mut t = tasks();
    for _ in 0..1200 {
        if t.starts_with("{\"running\":[],\"queued\":[],\"finished\":[") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        t = tasks();
    }
    assert!(
        t.starts_with("{\"running\":[],\"queued\":[],\"finished\":[{\"id\":")
            && t.contains(",\"task\":\"check\",\"origin\":\"manual\",")
            && t.contains("\"scheduled\":[{\"task\":\"reconcile\",\"every\":300000,\"next_at\":")
            && t.contains("{\"task\":\"reclaim\",\"every\":60000,")
            && t.contains("\"last_check\":{\"at\":")
            && t.contains("\"last_check\":{\"at\":")
            && t.contains(",\"good\":"),
        "{t}"
    );
    // 结果记进后台事件，带着时间。
    let events = String::from_utf8(http(&addr, "GET", "/api/events", &[], b"").1).unwrap();
    assert!(
        events.starts_with("[{\"at\":1") && events.contains(",\"text\":\"核对 "),
        "{events}"
    );
    // 整体状态里也有上次检查。
    let status = String::from_utf8(http(&addr, "GET", "/api/status", &[], b"").1).unwrap();
    assert!(status.contains("\"last_check\":{\"at\":"), "{status}");
    // 在后台执行：立刻返回编号，做完后出现在结束的任务里，带着结果。
    assert_eq!(
        http(&addr, "POST", "/api/tasks/start?task=nope", &[X], b"").0,
        400
    );
    assert_eq!(
        http(&addr, "POST", "/api/tasks/start?task=check", &[], b"").0,
        403
    );
    // 编号不一定接着上一个：常驻进程自己发起的任务（调和、淘汰缓存、回收）也占编号。
    let task_id = |started: &[u8]| -> u64 {
        let s = std::str::from_utf8(started).unwrap();
        s.strip_prefix("{\"id\":")
            .and_then(|s| s.split(',').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{s}"))
    };
    let (c, started) = http(&addr, "POST", "/api/tasks/start?task=check", &[X], b"");
    assert_eq!(c, 200);
    let check = task_id(&started);
    let mut done = String::new();
    for _ in 0..1200 {
        done = tasks();
        if done.contains("\"running\":[]") && done.contains(&format!("\"id\":{check},")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        done.contains(&format!(
            "\"id\":{check},\"task\":\"check\",\"origin\":\"manual\""
        )) && done
            .contains("\"ok\":true,\"cancelled\":false,\"interrupted\":false,\"message\":\"核对 ")
            && done
                .contains("\"corrupt\":0,\"missing\":0,\"unreachable\":0,\"lost_object_count\":0"),
        "{done}"
    );
    let (c, started) = http(&addr, "POST", "/api/tasks/start?task=reclaim", &[X], b"");
    assert_eq!(c, 200);
    assert!(task_id(&started) > check, "{started:?}");
    // 已经结束的任务取消不了。
    assert_eq!(
        http(
            &addr,
            "POST",
            &format!("/api/tasks/cancel?id={check}"),
            &[X],
            b""
        )
        .0,
        404
    );

    // 限速按任务种类记在文件系统的设置里；只删东西的任务不能限速。暂停只对进行中的任务。
    let post = |q: &str| http(&addr, "POST", q, &[X], b"").0;
    assert_eq!(post("/api/tasks/limit?task=check&bytes=1000"), 200);
    assert!(
        tasks().contains("\"limits\":[{\"task\":\"check\",\"bytes_per_sec\":1000}]"),
        "{}",
        tasks()
    );
    assert_eq!(post("/api/tasks/limit?task=reclaim&bytes=1000"), 400);
    assert_eq!(post("/api/tasks/limit?task=check&bytes=x"), 400);
    assert_eq!(
        post("/api/tasks/limit?task=check"),
        400,
        "不给 bytes 的拒绝"
    );
    assert_eq!(post("/api/tasks/limit?task=check&bytes="), 400);
    assert!(
        tasks().contains("\"limits\":[{\"task\":\"check\",\"bytes_per_sec\":1000}]"),
        "拒绝的请求不改限速：{}",
        tasks()
    );
    assert_eq!(post("/api/tasks/limit?task=check&bytes=0"), 200);
    assert!(tasks().contains("\"limits\":[]"), "{}", tasks());
    assert_eq!(post(&format!("/api/tasks/pause?id={check}&paused=1")), 404);
    assert_eq!(post("/api/tasks/pause-all?paused=1"), 200);
    assert_eq!(post("/api/tasks/pause-all"), 200);
    // 非空目录：不带 recursive 删不掉，带了才删。
    assert_eq!(
        http(&addr, "POST", "/api/delete?path=/docs", &[X], b"").0,
        409
    );
    // 开关只认 1 和 true：recursive=0 不能当成“连同目录里的一切”。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/delete?path=/docs&recursive=0",
            &[X],
            b""
        )
        .0,
        400
    );
    assert_eq!(http(&addr, "GET", "/api/ls?path=/docs", &[], b"").0, 200);
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/delete?path=/docs&recursive=1",
            &[X],
            b""
        )
        .0,
        200
    );
    assert_eq!(http(&addr, "GET", "/api/ls?path=/docs", &[], b"").0, 404);
    assert_eq!(http(&addr, "POST", "/api/delete?path=/", &[X], b"").0, 400);
}

#[test]
fn files_report_min_copies_and_the_cache_replicas_it_depends_on() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    for (name, tier) in [("d1", "hdd"), ("d2", "ssd")] {
        let disk = dir.path().join(name);
        std::fs::create_dir(&disk).unwrap();
        cli(
            &db,
            &[
                "location",
                "add",
                "--enable",
                name,
                "--driver",
                "local-dir",
                "-c",
                &format!("path={}", disk.display()),
            ],
        );
        cli(
            &db,
            &["location", "set", name, "--tag", &format!("tier={tier}")],
        );
    }
    // 预期位置一份，写缓存一份（在 ssd 上），保底 2 份：持久副本和写缓存的副本一起才够。
    cli(
        &db,
        &[
            "fs",
            "policy",
            "--copies",
            "1",
            "--min-copies",
            "2",
            "--write-cache",
            "tier=ssd",
        ],
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    let _server = Server(child);

    let payload = vec![7u8; 500];
    assert_eq!(
        http(&addr, "POST", "/api/upload?path=/a.bin", &[X], &payload).0,
        200
    );
    // 回报时已经有两份：一份持久副本、一份缓存副本。
    let (_, listing) = http(&addr, "GET", "/api/ls?path=/", &[], b"");
    let listing = String::from_utf8(listing).unwrap();
    assert!(
        listing.contains("\"state\":\"ok\",\"need\":1,\"have\":1")
            && listing.contains("\"min_copies\":{\"required\":2,\"have\":2,\"cache\":1}"),
        "{listing}"
    );
    let (c, detail) = http(&addr, "GET", "/api/file?path=/a.bin", &[], b"");
    let detail = String::from_utf8(detail).unwrap();
    assert_eq!(c, 200, "{detail}");
    for want in [
        "\"min_copies\":{\"required\":2,\"count_by\":null,\"have\":2,\"cache\":1}",
        "\"protected_cache_object_count\":1",
        "\"cache_only_object_count\":0",
    ] {
        assert!(detail.contains(want), "缺少 {want}：{detail}");
    }
    // 概况里能数出靠缓存副本才达到保底份数的 object 和它们的大小。
    let (_, st) = http(&addr, "GET", "/api/status", &[], b"");
    let st = String::from_utf8(st).unwrap();
    assert!(
        st.contains("\"protected_cache_object_count\":1")
            && st.contains("\"protected_cache_bytes\":500")
            && st.contains("\"cache_only_object_count\":0"),
        "{st}"
    );
    // 保底降到 1 份、按 tier 计：两份副本在不同的 tier 上，仍算两份，但不再靠缓存副本。
    cli(
        &db,
        &["fs", "policy", "--min-copies", "1", "--count-by", "tier"],
    );
    let (_, detail) = http(&addr, "GET", "/api/file?path=/a.bin", &[], b"");
    let detail = String::from_utf8(detail).unwrap();
    for want in [
        "\"min_copies\":{\"required\":1,\"count_by\":\"tier\",\"have\":2,\"cache\":1}",
        "\"protected_cache_object_count\":0",
    ] {
        assert!(detail.contains(want), "缺少 {want}：{detail}");
    }
    let (_, st) = http(&addr, "GET", "/api/status", &[], b"");
    let st = String::from_utf8(st).unwrap();
    assert!(st.contains("\"protected_cache_object_count\":0"), "{st}");
}

#[test]
fn fallback_storage_locations_are_set_and_reported_through_the_web_api() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    for name in ["d1", "d2"] {
        let disk = dir.path().join(name);
        std::fs::create_dir(&disk).unwrap();
        cli(
            &db,
            &[
                "location",
                "add",
                "--enable",
                name,
                "--driver",
                "local-dir",
                "-c",
                &format!("path={}", disk.display()),
            ],
        );
        cli(&db, &["location", "set", name, "--tag", "spare=y"]);
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});
    let _server = Server(child);
    let get = |target: &str| String::from_utf8(http(&addr, "GET", target, &[], b"").1).unwrap();

    // 默认不用。
    let pol = get("/api/policy");
    assert!(
        pol.contains("\"fallback\":null")
            && pol.contains("\"fallback_matched\":[]")
            && pol.contains("\"fallback_object_count\":0"),
        "{pol}"
    );
    // 只预览：选择器写错了（没有匹配的存储位置），保底份数也凑不够；不保存。
    let (c, pol) = policy_change(
        &addr,
        "op=set_default_policy&action=preview",
        "min_copies=2&fallback=spare%3Dyes",
    );
    assert_eq!(c, 200, "{pol}");
    assert!(
        pol.contains("没有匹配任何存储位置") && pol.contains("写入会失败"),
        "{pol}"
    );
    assert!(get("/api/policy").contains("\"fallback\":null"));
    // 写法不对：拒绝，什么都不改。
    let (c, _) = policy_change(
        &addr,
        "op=set_default_policy&action=save",
        "min_copies=2&fallback=spare",
    );
    assert_eq!(c, 400);
    assert!(get("/api/policy").contains("\"min_copies\":null"));
    // 保存：一直要靠备用存储位置补的提示，现在匹配到的存储位置。
    let (c, pol) = policy_change(
        &addr,
        "op=set_default_policy&action=save",
        "min_copies=2&fallback=spare%3Dy",
    );
    assert_eq!(c, 200, "{pol}");
    assert!(
        pol.contains("\"fallback\":\"spare=y\"")
            && pol.contains("\"fallback_matched\":[\"d1\",\"d2\"]")
            && pol.contains("\"code\":\"min_copies_needs_fallback\""),
        "{pol}"
    );

    // 写入成功，一份放在备用存储位置上。
    let payload = vec![7u8; 500];
    assert_eq!(
        http(&addr, "POST", "/api/upload?path=/a.bin", &[X], &payload).0,
        200
    );
    let detail = get("/api/file?path=/a.bin");
    for want in [
        "\"fallback_object_count\":1",
        "\"fallback_reason\":{\"kind\":\"by_configuration\",\"locations\":[]}",
        "\"cache\":true,\"fallback\":true",
    ] {
        assert!(detail.contains(want), "缺少 {want}：{detail}");
    }
    // 备用副本带放下的时间，别的副本没有。
    assert!(
        detail.contains("\"cache\":true,\"fallback\":true,\"placed_at\":1")
            && detail.contains("\"cache\":false,\"fallback\":false,\"placed_at\":null"),
        "{detail}"
    );
    let locs = get("/api/locations");
    assert!(
        locs.contains("\"fallback_replica_count\":1,\"fallback_replica_bytes\":500")
            && locs.contains("\"fallback_replica_count\":0"),
        "{locs}"
    );
    let usage: String = ["d1", "d2"]
        .iter()
        .map(|n| get(&format!("/api/location/usage?name={n}")))
        .collect();
    assert!(usage.contains("\"fallback_replica_count\":1"), "{usage}");
    let pol = get("/api/policy");
    assert!(
        pol.contains("\"fallback_object_count\":1") && pol.contains("\"fallback_bytes\":500"),
        "{pol}"
    );
    // 空串表示不用；别的部分也都不给，是全部改回内置默认，要明说。
    let (c, pol) = policy_change(
        &addr,
        "op=set_default_policy&action=save",
        "fallback=&clear=1",
    );
    assert_eq!(c, 200, "{pol}");
    assert!(pol.contains("\"fallback\":null"), "{pol}");
}

#[test]
fn serve_without_a_filesystem_offers_creating_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fresh.db");
    // 创建完成后服务要在同一个地址上重新起来，所以先挑一个空闲端口。
    // 挑出来到服务绑定之间端口可能被别的测试占走，这时服务会退出：换个端口重试，
    // 全部失败时把服务的 stderr 一并报出来。
    let mut attempts = Vec::new();
    let mut started = None;
    for _ in 0..5 {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr = format!("127.0.0.1:{port}");
        let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["serve", "--listen", &addr])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap());
        let server = Server(child);
        let mut seen = String::new();
        let ok = loop {
            let mut l = String::new();
            if lines.read_line(&mut l).unwrap() == 0 {
                break false;
            }
            seen.push_str(&l);
            if l.contains("请在浏览器打开") {
                break true;
            }
        };
        if ok {
            started = Some((addr, lines, server));
            break;
        }
        attempts.push(format!("{addr}: {seen}"));
    }
    let (addr, lines, _server) =
        started.unwrap_or_else(|| panic!("服务多次没有启动：\n{}", attempts.join("\n")));
    std::thread::spawn(move || for _ in lines.lines() {});

    let (c, body) = http(&addr, "GET", "/api/setup", &[], b"");
    assert_eq!(c, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("\"needed\":true"), "{body}");
    assert!(
        body.contains("\"can_choose_path\":true") && body.contains("fresh.db"),
        "{body}"
    );
    assert_eq!(http(&addr, "GET", "/", &[], b"").0, 200);
    // 创建之前其他接口都不可用，创建本身要带防跨站头、参数要合法。
    assert_eq!(http(&addr, "GET", "/api/status", &[], b"").0, 503);
    assert_eq!(
        http(&addr, "POST", "/api/setup/create?tile_size=4096", &[], b"").0,
        403
    );
    assert_eq!(
        http(&addr, "POST", "/api/setup/create?tile_size=0", &[X], b"").0,
        400
    );
    assert!(!db.exists());

    // 路径要写成绝对路径；已存在的文件不会被覆盖。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/setup/create?tile_size=4096&path=rel.db",
            &[X],
            b""
        )
        .0,
        500
    );
    let existing = dir.path().join("existing.db");
    std::fs::write(&existing, b"x").unwrap();
    let target = format!(
        "/api/setup/create?tile_size=4096&path={}",
        existing.display()
    );
    assert_eq!(http(&addr, "POST", &target, &[X], b"").0, 500);
    assert_eq!(std::fs::read(&existing).unwrap(), b"x");
    // 所有者要是数字。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/setup/create?tile_size=4096&owner=someone",
            &[X],
            b""
        )
        .0,
        400
    );
    assert!(!db.exists());
    // 带上名称（“家庭库”）和所有者创建。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/setup/create?tile_size=4096&name=%E5%AE%B6%E5%BA%AD%E5%BA%93&owner=1234:5678",
            &[X],
            b""
        )
        .0,
        200
    );
    // 换成正常服务后 needed 变成 false，其他接口可用。
    let mut ready = false;
    for _ in 0..600 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Ok(mut s) = TcpStream::connect(&addr) {
            let _ =
                s.write_all(format!("GET /api/setup HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes());
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            if out.contains("\"needed\":false") {
                ready = true;
                break;
            }
        }
    }
    assert!(ready, "创建之后服务没有换成正常模式");
    let (c, st) = http(&addr, "GET", "/api/status", &[], b"");
    assert_eq!(c, 200);
    let st = String::from_utf8(st).unwrap();
    // 名称、所有者、创建时间都记下了。
    assert!(
        st.contains("\"name\":\"家庭库\"")
            && st.contains("\"owner_uid\":1234")
            && st.contains("\"owner_gid\":5678")
            && !st.contains("\"created_at\":null"),
        "{st}"
    );
    assert!(db.exists());
}

/// serve 在运行时独占着存储位置：只动元数据的命令照常可用，要读写文件内容的命令
/// 说明原因后失败，查看状态的命令如实显示被占用。
#[test]
fn commands_coexist_with_a_running_serve() {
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0", "--webdav"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let server = Server(child);
    let web_addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0);
        if let Some(rest) = l.strip_prefix("网页界面：http://") {
            break rest.trim().trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let text = |o: &std::process::Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };
    // 只读元数据，以及存储位置和策略的设置：成功，而且没有任何警告。
    for args in [
        &["blob", "list"][..],
        &["file", "ls", "/"],
        &["file", "stat", "/"],
        &["location", "list"],
        &["location", "rename", "d1", "disk1"],
        &["fs", "info"],
        &["fs", "policy"],
        &["metadata", "verify"],
    ] {
        let o = run(args);
        assert!(o.status.success(), "{args:?}: {}", text(&o));
        assert!(!text(&o).contains("警告"), "{args:?}: {}", text(&o));
    }
    // 文件和 blob 命令转给运行中的 serve 执行：内容、输出和结果都和直接执行一样。
    let run_in = |args: &[&str], input: &[u8]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input).unwrap();
        c.wait_with_output().unwrap()
    };
    let o = run(&["file", "mkdir", "/docs"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = run_in(&["file", "put", "/docs/a.txt"], b"hello through serve");
    assert!(o.status.success(), "{}", text(&o));
    let local = dir.path().join("local.bin");
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&local, &big).unwrap();
    let o = run(&[
        "file",
        "put",
        "/docs/big.bin",
        "--file",
        local.to_str().unwrap(),
    ]);
    assert!(o.status.success(), "{}", text(&o));
    let o = run(&["file", "cat", "/docs/a.txt"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(o.stdout, b"hello through serve");
    let o = run(&["file", "cat", "/docs/big.bin"]);
    assert!(
        o.status.success() && o.stdout == big,
        "{:?} {} {}",
        o.status,
        o.stdout.len(),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(text(&run(&["file", "ls", "/docs"])).contains("a.txt"));
    // 同一个 serve 的 WebDAV 立即看到命令行写入的内容。
    let (c, body) = http(&web_addr, "GET", "/dav/docs/a.txt", &[], b"");
    assert_eq!((c, body.as_slice()), (200, &b"hello through serve"[..]));
    let o = run(&["file", "rm", "/nothing"]);
    assert!(!o.status.success());
    assert!(text(&o).contains("错误"), "{}", text(&o));
    let id = String::from_utf8(run(&["blob", "create"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    assert!(
        run_in(&["blob", "write", &id], b"blob data")
            .status
            .success()
    );
    assert_eq!(run(&["blob", "read", &id]).stdout, b"blob data");
    let saved = dir.path().join("saved.bin");
    assert!(
        run(&["blob", "read", &id, "--out", saved.to_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(std::fs::read(&saved).unwrap(), b"blob data");
    // 相对路径按命令行的当前目录算，不是 serve 的；参数原样转过去，不管写在哪里、是不是 UTF-8。
    let here = dir.path().join("here");
    std::fs::create_dir(&here).unwrap();
    std::fs::write(here.join("in.txt"), b"relative").unwrap();
    let run_here = |args: &[&std::ffi::OsStr]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        c.current_dir(&here).args(args).arg("--db").arg(&db);
        let o = c.output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", text(&o));
        o
    };
    let words = |line: &'static str| line.split(' ').map(AsRef::as_ref).collect::<Vec<_>>();
    run_here(&words("file put /docs/rel.txt --file ./in.txt"));
    run_here(&words("metadata backup sub.db --plain"));
    assert!(here.join("sub.db").exists());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let odd = std::ffi::OsStr::from_bytes(b"odd-\xff.db");
        run_here(&["metadata".as_ref(), "backup".as_ref(), odd]);
        assert!(here.join(odd).exists());
    }
    let mut read = words("blob read --out out.bin --offset 5");
    read.push(id.as_ref());
    let o = run_here(&read);
    assert!(o.stdout.is_empty());
    assert_eq!(std::fs::read(here.join("out.bin")).unwrap(), b"data");
    // 不带 --dry-run 的设置也先请 serve 算预览，再改。
    let o = run_here(&words(
        "location set disk1 --tag kind=hdd --desired drained --no-fallback",
    ));
    let said = text(&o);
    assert!(
        said.starts_with("预览") && !said.contains("没能预览"),
        "{said}"
    );
    run_here(&words("location cancel-drain disk1"));
    assert!(text(&run(&["location", "list"])).contains("enabled  [kind=hdd]"));
    // serve 那边不合要求的参数一样拒绝，说的是同一句话。
    let o = run(&["location", "set", "disk1", "--dry-run"]);
    assert!(
        !o.status.success() && text(&o).contains("--dry-run 只预览"),
        "{}",
        text(&o)
    );
    // 连接信息只有本人能读；令牌不对的连接被拒绝，什么也执行不了。
    let ep = dir.path().join("fs.db.daemon.addr");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&ep).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let text_ep = std::fs::read_to_string(&ep).unwrap();
    let cmd_addr = text_ep.split(' ').next().unwrap();
    let mut c = TcpStream::connect(cmd_addr).unwrap();
    c.write_all(b"FILESTORE-CLI 2 wrong\n").unwrap();
    let mut reply = Vec::new();
    c.read_to_end(&mut reply).unwrap();
    assert!(String::from_utf8_lossy(&reply).contains("令牌不对"));
    // 检查、调和和回收交给 serve 作为后台任务：等它做完，写出结果；--no-wait 交出去就返回。
    let o = run(&["maintain", "check"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        text(&o).contains("完整性检查（任务 ") && text(&o).contains("核对 "),
        "{}",
        text(&o)
    );
    let o = run(&["maintain", "reconcile"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("个 object：复制 "), "{}", text(&o));
    let o = run(&["maintain", "compact"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        text(&o).contains("整理（任务 ") && text(&o).contains("整理：看了 "),
        "{}",
        text(&o)
    );
    let o = run(&["maintain", "reclaim", "--no-wait"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        text(&o).contains("回收已交给常驻进程（任务 "),
        "{}",
        text(&o)
    );
    // 移除存储位置不能转发，说明原因。
    let o = run(&["location", "remove", "disk1"]);
    assert!(!o.status.success());
    assert!(text(&o).contains("serve 或 mount 正在使用"), "{}", text(&o));
    let o = run(&["location", "remove", "disk1", "--force", "--yes"]);
    assert!(!o.status.success());
    assert!(text(&o).contains("serve 或 mount 正在使用"), "{}", text(&o));
    // 查看后台任务：转给 serve 回答，列出网页上开始的任务和定期任务的安排。
    let (c, _) = http(&web_addr, "POST", "/api/tasks/start?task=check", &[X], b"");
    assert_eq!(c, 200);
    let mut listed = String::new();
    for _ in 0..1200 {
        let o = run(&["maintain", "tasks"]);
        assert!(o.status.success(), "{}", text(&o));
        listed = text(&o);
        if listed.contains("最近结束的") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        listed.contains("完整性检查（手动开始，")
            && listed.contains("结束）：核对 ")
            && listed.contains("调和：每 5 分钟一次，下次约 ")
            && listed.contains("回收：每 1 分钟一次，")
            && listed.contains("上次检查（"),
        "{listed}"
    );
    // 查看状态：转给 serve 回答，看得到存储位置真实的状态。
    for args in [&["location", "status"][..], &["maintain", "status"]] {
        let o = run(args);
        assert!(o.status.success(), "{args:?}: {}", text(&o));
        assert!(
            text(&o).contains("  在线  enabled  总 ") && !text(&o).contains("另一个实例"),
            "{args:?}: {}",
            text(&o)
        );
    }
    // 第二个 serve 起不来，而不是带着残缺的视图运行。
    let o = run(&["serve", "--listen", "127.0.0.1:0"]);
    assert!(!o.status.success());
    assert!(
        text(&o).contains("正被另一个 filestore 实例使用"),
        "{}",
        text(&o)
    );
    // serve 停掉之后一切恢复。
    drop(server);
    // 没有常驻进程时查看后台任务：说明它们只在常驻进程里进行，列出记在元数据库里的任务记录
    // （serve 被强行结束，记录还在）和上次检查。
    let o = run(&["maintain", "tasks"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(
        text(&o).contains("没有运行中的 serve 或 mount")
            && text(&o).contains("完整性检查（手动开始，")
            && text(&o).contains("结束）：核对 ")
            && text(&o).contains("上次检查（"),
        "{}",
        text(&o)
    );
    // 没有常驻进程时不能 --no-wait：直接执行的命令要等它做完。
    let o = run(&["maintain", "check", "--no-wait"]);
    assert!(
        !o.status.success() && text(&o).contains("--no-wait 只在"),
        "{}",
        text(&o)
    );
    // 没有常驻进程时直接整理。
    let o = run(&["maintain", "compact"]);
    assert!(
        o.status.success() && text(&o).contains("整理：看了 "),
        "{}",
        text(&o)
    );
    assert!(run(&["file", "mkdir", "/after"]).status.success());
    assert!(
        run_in(&["file", "put", "/after/a.txt"], b"direct")
            .status
            .success()
    );
    assert_eq!(run(&["file", "cat", "/after/a.txt"]).stdout, b"direct");
    // 进程是被强行结束的，留下的连接信息过期了，但不影响上面的直接执行：以锁为准。
}

#[test]
fn settings_actions_check_and_back_up_the_metadata_rename_and_stop() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let mut server = Server(child);
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0);
        if let Some(rest) = l.strip_prefix("网页界面：http://") {
            break rest.trim().trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});
    let status = || String::from_utf8(http(&addr, "GET", "/api/status", &[], b"").1).unwrap();
    let post = |target: &str| {
        let (c, body) = http(&addr, "POST", target, &[X], b"");
        (c, String::from_utf8(body).unwrap())
    };

    // 还没备份、没检查过；这个进程可以从网页停止。
    let st = status();
    assert!(
        st.contains("\"backup\":{\"last\":null,\"target\":null}")
            && st.contains("\"db_check\":null")
            && st.contains("\"can_stop\":true"),
        "{st}"
    );

    // 检查元数据库：完好，结果记在状态里。
    let (c, body) = post("/api/metadata/check");
    assert_eq!(c, 200, "{body}");
    assert!(body.contains("\"ok\":true,\"message\":\"\""), "{body}");
    assert!(status().contains("\"ok\":true"));

    // 备份：路径要是绝对路径；写出的文件是完好的元数据库；已存在的不覆盖；记下时间和目标。
    // 路径从临时目录拼出来：什么样的写法算绝对路径各平台不同。
    assert_eq!(post("/api/metadata/backup?path=relative.db").0, 400);
    let missing = dir.path().join("no-such-dir");
    let (c, body) = post(&format!(
        "/api/metadata/backup?path={}",
        missing.join("x.db").display()
    ));
    assert_eq!(c, 400);
    assert!(
        body.contains(&format!("目录 {} 不存在", in_json(&missing))),
        "{body}"
    );
    let dest = dir.path().join("backup.db");
    let target = format!("/api/metadata/backup?path={}", dest.display());
    let (c, body) = post(&target);
    assert_eq!(c, 200, "{body}");
    let recorded = format!("\"target\":\"{}\"", in_json(&dest));
    assert!(
        body.contains(&recorded) && !body.contains("\"last\":null"),
        "{body}"
    );
    cli(&db, &["metadata", "verify", dest.to_str().unwrap()]);
    assert_eq!(post(&target).0, 409);
    assert!(status().contains(&recorded));

    // 改名，再清掉名字。
    assert_eq!(post("/api/fs/name?name=%E5%AE%B6%E9%87%8C").0, 200);
    assert!(status().contains("\"name\":\"家里\""));
    assert_eq!(post("/api/fs/name?name=").0, 200);
    assert!(status().contains("\"name\":\"\""));

    // 停止：不带防跨站头不行；带上之后进程自己正常退出。
    assert_eq!(http(&addr, "POST", "/api/stop", &[], b"").0, 403);
    assert_eq!(post("/api/stop").0, 200);
    let mut exited = None;
    for _ in 0..600 {
        if let Some(st) = server.0.try_wait().unwrap() {
            exited = Some(st);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(exited.expect("停止之后进程没有退出").success());
}

#[test]
fn storage_locations_are_named_by_id_through_the_web_api_and_marked_once_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let get = |target: &str| String::from_utf8(http(&addr, "GET", target, &[], b"").1).unwrap();
    let post = |target: &str| {
        let (code, body) = http(&addr, "POST", target, &[X], b"");
        (code, String::from_utf8(body).unwrap())
    };
    let id = |name: &str| {
        let all = get("/api/locations");
        let at = all.find(&format!("\",\"name\":\"{name}\"")).unwrap();
        all[at - 32..at].to_string()
    };
    let (d1, d2) = (id("d1"), id("d2"));
    let create = |body: &str| policy_change(&addr, "op=create_requirement&action=save", body);
    // 名字、写错的 id、不存在的 id、既有条件又点名、少一项：都拒绝。
    for bad in [
        "named=d1&selector=".to_string(),
        format!("named={d1},&selector="),
        format!("named={}&selector=", "0".repeat(32)),
        format!("named={d1}&selector=a%3Db"),
        format!("named={d1}&named=&selector="),
        // 存下来的写法不能当条件写进来。
        format!("selector=location%3A{d1}"),
    ] {
        let (c, out) = create(&format!("name=x&count=1&spread_by=&{bad}"));
        assert_eq!(c, 400, "{bad} {out}");
    }
    let body = format!(
        "name=both&count=all&selector=&spread_by=&named={d1},{d2}&count=1&selector=a%3Db&spread_by=&named="
    );
    let (c, out) = create(&body);
    assert_eq!(c, 200, "{out}");
    let entry =
        |id: &str, name: &str| format!("{{\"id\":\"{id}\",\"name\":\"{name}\",\"removed\":false}}");
    let pol = get("/api/policy");
    assert!(
        pol.contains(&entry(&d1, "d1"))
            && pol.contains("\"selector\":null,\"named\":[")
            && pol.contains("\"selector\":\"a=b\",\"named\":null"),
        "{pol}"
    );
    let both = requirement_id(&pol, "both");
    let (c, out) = policy_change(
        &addr,
        &format!("op=update_requirement&action=save&id={both}"),
        &format!("name=both&count=all&selector=&spread_by=&named={d1},{d2}"),
    );
    assert_eq!(c, 200, "{out}");
    // 不给 named 的写回（不认得它的客户端）会把点名改成任意存储位置：预览和保存都拒绝，什么都没变。
    for action in ["preview", "save"] {
        let (c, out) = policy_change(
            &addr,
            &format!("op=update_requirement&action={action}&id={both}"),
            "name=both&count=all&selector=&spread_by=",
        );
        assert!(c == 400 && out.contains("named"), "{action}: {out}");
    }
    assert!(get("/api/policy").contains("\"selector\":null,\"named\":["));
    let default_policy = format!("durable={both}");
    let set = |extra: &str| {
        policy_change(
            &addr,
            "op=set_default_policy&action=save",
            &format!("{default_policy}{extra}"),
        )
    };
    assert_eq!(set(&format!("&fallback=a%3Db&fallback_named={d2}")).0, 400);
    let (c, out) = set(&format!("&fallback=&fallback_named={d2}"));
    assert_eq!(c, 200, "{out}");
    let pol = get("/api/policy");
    assert!(
        pol.contains(&format!(
            "\"fallback\":null,\"fallback_named\":[{}],\"fallback_matched\":[\"d2\"]",
            entry(&d2, "d2")
        )),
        "{pol}"
    );
    // 不给就不改；只给按标签的那一项（不认得点名的客户端）拒绝。
    assert_eq!(set("").0, 200);
    assert_eq!(set("&fallback=").0, 400);
    assert_eq!(set("&fallback=a%3Db").0, 400);
    assert!(get("/api/policy").contains("\"fallback_named\":[{"));
    let up = http(&addr, "POST", "/api/upload?path=/a.bin", &[X], &[5u8; 300]);
    assert_eq!(up.0, 200);

    // 改名之后是同一个，显示现在的名字。
    assert_eq!(post("/api/location/rename?name=d2&new_name=archive").0, 200);
    assert!(get("/api/policy").contains(&entry(&d2, "archive")));
    let file = get("/api/file?path=/a.bin");
    assert!(
        file.contains(&entry(&d2, "archive"))
            && file.contains("放在 ")
            && file.contains("\"removed\":0,"),
        "{file}"
    );
    // 列出点名它的设置，普通移除被拒绝并说出是哪些。
    let all = get("/api/locations");
    assert!(
        all.contains(
            "\"named_by\":[\"副本要求 both（文件系统级设置 · 预期位置）\",\"备用存储位置\"]"
        ),
        "{all}"
    );
    assert_eq!(
        post("/api/location/desired?name=archive&desired=offline").0,
        200
    );
    let (c, out) = post("/api/location/remove?name=archive");
    assert!(c == 409 && out.contains("副本要求 both"), "{out}");
    // 强制移除：回答里说还有谁点名它，之后标成已移除，每个各一份的条目算未达成。
    let (c, out) = post(&format!(
        "/api/location/remove?name=archive&force=1&confirm={NO_LOSS}"
    ));
    assert!(
        c == 200 && out.contains("\"named_by\":[\"副本要求 both"),
        "{out}"
    );
    let pol = get("/api/policy");
    let status = get("/api/status");
    let said = format!("备用存储位置 点名的已移除的存储位置 {}", &d2[..8]);
    assert!(status.contains(&said), "{status}");
    let gone = format!("{{\"id\":\"{d2}\",\"name\":null,\"removed\":true}}");
    assert!(
        pol.contains(&gone)
            && pol.contains("\"fallback_matched\":[]")
            && pol.contains("\"code\":\"named_location_removed\"")
            && pol.contains("\"code\":\"fallback_no_match\""),
        "{pol}"
    );
    let file = get("/api/file?path=/a.bin");
    assert!(
        file.contains("\"state\":\"partial\",\"need\":2,\"have\":1")
            && file.contains("\"names_removed\":true")
            && file.contains("\"removed\":1,"),
        "{file}"
    );
    assert!(pol.contains("剩下的凑不满它要的份数，算未达成"), "{pol}");
    // 改掉之前可以留着它，新的副本要求不能再点名它；去掉它就达成了。
    let update = |ids: &str| {
        policy_change(
            &addr,
            &format!("op=update_requirement&action=save&id={both}"),
            &format!("name=both&count=all&selector=&spread_by=&named={ids}"),
        )
    };
    assert_eq!(update(&format!("{d1},{d2}")).0, 200);
    // 只要一份的：剩下的那个上有就是已达成，另外说还点名着已移除的。
    let one = policy_change(
        &addr,
        &format!("op=update_requirement&action=save&id={both}"),
        &format!("name=both&count=1&selector=&spread_by=&named={d1},{d2}"),
    );
    assert_eq!(one.0, 200, "{}", one.1);
    let file = get("/api/file?path=/a.bin");
    assert!(
        file.contains("\"state\":\"ok\",\"need\":1,\"have\":1")
            && file.contains("\"names_removed\":true"),
        "{file}"
    );
    let pol = get("/api/policy");
    assert!(pol.contains("剩下的凑得满它要的份数，照常算达成"), "{pol}");
    assert!(pol.contains("\"can_fill\":true"), "{pol}");
    // 凑不凑得满由服务端按规划说：剩下的在排空，匹配得到也放不进去；要两份的预览也不够。
    let desired = |d: &str| {
        let target = format!("/api/location/desired?name=d1&desired={d}");
        assert_eq!(http(&addr, "POST", &target, &[X], b"").0, 200);
    };
    desired("drained");
    let pol = get("/api/policy");
    assert!(pol.contains("剩下的凑不满它要的份数，算未达成"), "{pol}");
    assert!(
        pol.contains("\"matched\":[\"d1\"],\"can_fill\":false"),
        "{pol}"
    );
    desired("enabled");
    let (c, out) = policy_change(
        &addr,
        &format!("op=update_requirement&action=preview&id={both}"),
        &format!(
            "name=both&count=1&selector=&spread_by=&named={d1},{d2}&count=2&selector=&spread_by=&named={d1},{d2}"
        ),
    );
    assert!(
        c == 200 && out.contains("\"can_fill\":[true,false]"),
        "{out}"
    );
    assert!(get("/api/status").contains(&d2[..8]));
    let (c, out) = create(&format!("name=y&count=1&selector=&spread_by=&named={d2}"));
    assert!(c == 400 && out.contains("已经不在了"), "{out}");
    assert_eq!(update(&d1).0, 200);
    let file = get("/api/file?path=/a.bin");
    assert!(
        file.contains("\"state\":\"ok\",\"need\":1,\"have\":1")
            && file.contains("\"names_removed\":false"),
        "{file}"
    );
}

#[test]
fn draining_through_the_web_api_can_leave_out_fallback_locations() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let post = |target: &str| {
        let (code, body) = http(&addr, "POST", target, &[X], b"");
        (code, String::from_utf8(body).unwrap())
    };
    let get = |target: &str| String::from_utf8(http(&addr, "GET", target, &[], b"").1).unwrap();
    // 只有一个存储位置的那一项。
    let loc = |name: &str| {
        let all = get("/api/locations");
        let at = all
            .find(&format!("\"name\":\"{name}\""))
            .unwrap_or_else(|| panic!("{all}"));
        let end = all[at..].find('}').unwrap() + at;
        all[at..end].to_string()
    };
    assert_eq!(post("/api/policy?min_copies=2").0, 200);
    assert_eq!(
        http(&addr, "POST", "/api/upload?path=/a.bin", &[X], &[5u8; 300]).0,
        200
    );
    // 没在排空：没有这几项。
    assert!(
        loc("d1")
            .contains("\"drain_fallback\":null,\"protected_count\":null,\"protected_bytes\":null,\"unplaced_count\":null,\"unplaced_bytes\":null,\"unplaced_named_count\":null,\"unplaced_named_by\":null,\"unreachable_count\":null,\"unreachable_bytes\":null,\"unreachable_at\":null"),
        "{}",
        loc("d1")
    );
    // no_fallback 只和排空一起用。
    let (c, msg) = post("/api/location/desired?name=d1&desired=read-only&no_fallback=1");
    assert_eq!(c, 400, "{msg}");
    assert!(loc("d1").contains("\"desired\":\"enabled\""));
    // no_fallback 只认 1 和 true：别的值（例如 0）拒绝，什么都不改。
    for v in ["0", "false", "", "yes"] {
        let (c, msg) = post(&format!(
            "/api/location/desired?name=d1&desired=drained&no_fallback={v}"
        ));
        assert_eq!(c, 400, "no_fallback={v}: {msg}");
        assert!(
            loc("d1").contains("\"desired\":\"enabled\""),
            "{}",
            loc("d1")
        );
    }
    assert_eq!(
        post("/api/location/desired?name=d1&desired=drained&no_fallback=true").0,
        200
    );
    assert!(
        loc("d1").contains("\"desired\":\"drained\",\"drain_fallback\":false"),
        "{}",
        loc("d1")
    );
    assert_eq!(post("/api/location/desired?name=d1&desired=enabled").0, 200);
    // 不用备用存储位置的排空：记下来；别处放不下第二份，调和之后那份原样留着，挡着排空完成。
    assert_eq!(
        post("/api/location/desired?name=d1&desired=drained&no_fallback=1").0,
        200
    );
    assert!(
        loc("d1").contains("\"desired\":\"drained\",\"drain_fallback\":false"),
        "{}",
        loc("d1")
    );
    loop {
        match post("/api/maintain?task=reconcile") {
            (200, _) => break,
            (409, _) => std::thread::sleep(std::time::Duration::from_millis(100)),
            other => panic!("{other:?}"),
        }
    }
    assert!(
        loc("d1").contains(
            "\"protected_count\":0,\"protected_bytes\":0,\"unplaced_count\":1,\"unplaced_bytes\":300,\"unplaced_named_count\":0,\"unplaced_named_by\":[],\"unreachable_count\":0,\"unreachable_bytes\":0,\"unreachable_at\":[]"
        ),
        "{}",
        loc("d1")
    );
    // 不给 no_fallback 再排空一次：改成可以用。
    assert_eq!(post("/api/location/desired?name=d1&desired=drained").0, 200);
    assert!(
        loc("d1").contains("\"drain_fallback\":true"),
        "{}",
        loc("d1")
    );
    // 取消排空就清掉，回到排空之前的期望状态。
    assert_eq!(
        post("/api/location/cancel-drain?name=d1"),
        (200, "{\"desired\":\"enabled\"}".to_string())
    );
    assert!(
        loc("d1").contains("\"desired\":\"enabled\",\"drain_fallback\":null"),
        "{}",
        loc("d1")
    );
    // 不在排空的取消不了。
    assert_eq!(post("/api/location/cancel-drain?name=d1").0, 409);
    // 只读时排空：取消后回到只读。
    assert_eq!(
        post("/api/location/desired?name=d1&desired=read-only").0,
        200
    );
    assert_eq!(post("/api/location/desired?name=d1&desired=drained").0, 200);
    assert_eq!(
        post("/api/location/cancel-drain?name=d1"),
        (200, "{\"desired\":\"read-only\"}".to_string())
    );
}

/// 起一个两个存储位置、要两份的文件系统的 `serve`，返回它和网页地址。
fn serve_two_copies(dir: &Path) -> (Server, String) {
    serve_two_copies_with(dir, &[])
}

fn serve_two_copies_with(dir: &Path, extra: &[&str]) -> (Server, String) {
    serve_two_copies_of(dir, "1024", extra)
}

/// 指定 tile 大小。
fn serve_two_copies_of(dir: &Path, tile: &str, extra: &[&str]) -> (Server, String) {
    let db = dir.join("fs.db");
    create_fs(&db, &["--tile-size", tile]);
    for name in ["d1", "d2"] {
        let disk = dir.join(name);
        std::fs::create_dir(&disk).unwrap();
        cli(
            &db,
            &[
                "location",
                "add",
                "--enable",
                name,
                "--driver",
                "local-dir",
                "-c",
                &format!("path={}", disk.display()),
            ],
        );
    }
    cli(&db, &["fs", "policy", "--copies", "2"]);
    serve(&db, extra)
}

/// 对已有的文件系统启动服务，返回它和网页的地址。
fn serve(db: &Path, extra: &[&str]) -> (Server, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .args(extra)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});
    (Server(child), addr)
}

/// 服务运行时从命令行添加、启用存储位置：不用重新启动，也不用上线，它自己接入，照要求复制过去。
#[test]
fn a_location_added_from_the_command_line_is_used_by_a_running_serve() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let up = http(&addr, "POST", "/api/upload?path=/x", &[X], b"hello");
    assert_eq!(up.0, 200);
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("新盘");
    std::fs::create_dir(&disk).unwrap();
    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        // 相对路径按命令行的当前目录算，不按服务的。
        c.current_dir(dir.path()).arg("--db").arg(&db).args(args);
        let out = c.output().unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["fs", "policy", "--copies", "3"]);
    let path = "path=新盘";
    run(&["location", "add", "d3", "--driver", "local-dir", "-c", path]);
    // 马上启用：预览已经看得到它在线。
    let p = run(&["location", "set", "d3", "--desired", "enabled"]);
    assert!(
        p.contains("→ d3 1 份副本（5 B）") && !p.contains("放不了新副本"),
        "{p}"
    );
    let start = std::time::Instant::now();
    loop {
        let (_, body) = http(&addr, "GET", "/api/location/usage?name=d3", &[], b"");
        if String::from_utf8_lossy(&body).contains("\"replica_count\":1") {
            break;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(60),
            "没有复制到新添加的存储位置"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// 服务运行时存储位置被它占着：命令行改存储位置之前的预览由它算，看得到在线和空间。
#[test]
fn a_preview_from_the_command_line_is_answered_by_a_running_serve() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let up = http(&addr, "POST", "/api/upload?path=/x", &[X], b"hello");
    assert_eq!(up.0, 200);
    let db = dir.path().join("fs.db");
    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        let out = c.arg("--db").arg(&db).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let p = run(&["location", "set", "d1", "--desired", "drained", "--dry-run"]);
    assert!(
        p.contains("符合条件的存储位置不够") && !p.contains("没有接入"),
        "{p}"
    );
    // 强制移除不带 --yes 时一样由它算，说清楚没有移除、要怎样才移除。
    for flag in ["--dry-run", "--force"] {
        let p = run(&["location", "remove", "d1", flag]);
        assert!(p.contains("没有数据只靠这里的副本"), "{p}");
        assert!(p.contains("没有移除 d1") && p.contains("停下 serve"), "{p}");
    }
    // 参数和没有常驻进程时一样先核对：不对的、没有可预览的都报错，不说成“不会引起复制”。
    for (args, why) in [
        (&["--desired", "nope"][..], "期望状态只能是"),
        (&["--desired", "pending"], "不能改回待启用"),
        (&["--desired", "enabled", "--no-fallback"], "--no-fallback"),
        (&["--desired", "offline"], "--dry-run 只预览"),
        (&["--tag", "没有等号"], "键=值"),
        (&[], "--dry-run 只预览"),
    ] {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        c.arg("--db").arg(&db);
        c.args(["location", "set", "d1", "--dry-run"]).args(args);
        let out = c.output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(why),
            "{args:?} {out:?}"
        );
    }
    // 网页接口给出同样的预览。
    let get = |query: &str| {
        let url = format!("/api/location/preview?name=d1&{query}");
        let (code, body) = http(&addr, "GET", &url, &[], b"");
        (code, String::from_utf8(body).unwrap())
    };
    let (code, p) = get("change=drain&no_fallback=1&id=t1");
    assert_eq!(code, 200, "{p}");
    assert!(p.contains("\"stuck\":[{\"why\":\"no_match\","), "{p}");
    assert!(p.contains("\"below_policy_file_count\":1,"), "{p}");
    assert!(p.contains("\"copy\":{\"count\":0,\"bytes\":0}"), "{p}");
    let (_, p) = get("change=remove");
    assert!(p.contains("\"lost\":{\"file_count\":0,"), "{p}");
    assert_eq!(get("change=tags&tags=disk%3Da").0, 200);
    for refused in ["change=x", "change=tags", "change=enable&no_fallback=1"] {
        assert_eq!(get(refused).0, 400, "{refused}");
    }
    // 算完了就不再有进度，取消什么也不做。
    let (code, body) = http(
        &addr,
        "GET",
        "/api/location/preview/progress?id=t1",
        &[],
        b"",
    );
    assert_eq!((code, &body[..]), (200, &b"null"[..]));
    let cancel = "/api/location/preview/cancel?id=t1";
    assert_eq!(http(&addr, "GET", cancel, &[], b"").0, 405);
    assert_eq!(http(&addr, "POST", cancel, &[X], b"").0, 200);
    // 真改：先是同样的预览，记录由命令行自己改，运行中的服务会读到。
    let p = run(&[
        "location",
        "set",
        "d1",
        "--clear-tags",
        "--desired",
        "enabled",
    ]);
    assert!(p.contains("不会引起数据的复制和移除"), "{p}");
    // 强制移除 d2 之后 d1 是唯一的副本：确认的不是现在会丢失的这些就拒绝。
    let remove = |q: &str| {
        let url = format!("/api/location/remove?force=1&{q}");
        http(&addr, "POST", &url, &[X], b"").0
    };
    // 没说看过的是哪次预览、或者写得不对，什么也不移除。
    for q in ["", "&confirm=", "&confirm=0", "&lost=0&unreadable=0"] {
        assert_eq!(remove(&format!("name=d2{q}")), 400, "{q}");
    }
    assert_eq!(remove(&format!("name=d2&confirm={NO_LOSS}")), 200);
    let (_, p) = get("change=remove");
    assert!(
        p.contains("\"file_count\":1,") && p.contains("\"paths\":[\"/x\"]"),
        "{p}"
    );
    let (_, confirm) = p.split_once("\"confirm\":\"").unwrap();
    let confirm = confirm.split('"').next().unwrap();
    assert_eq!(
        (
            remove(&format!("name=d1&confirm={NO_LOSS}")),
            remove(&format!("name=d1&confirm={confirm}"))
        ),
        (409, 200)
    );
}

#[test]
fn quarantined_replicas_are_listed_and_deleted_on_request() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let get = |target: &str| {
        let (code, body) = http(&addr, "GET", target, &[], b"");
        assert_eq!(code, 200, "{target}");
        String::from_utf8(body).unwrap()
    };
    let post = |target: &str| {
        let (code, body) = http(&addr, "POST", target, &[X], b"");
        (code, String::from_utf8(body).unwrap())
    };
    assert_eq!(
        http(&addr, "POST", "/api/upload?path=/a.bin", &[X], &[7u8; 500]).0,
        200
    );

    // 没有被隔离的副本：合计都是零，列表为空。
    assert_eq!(
        get("/api/quarantine"),
        "{\"count\":0,\"bytes\":0,\"missing_count\":0,\"blocked_count\":0,\"latest_at\":null,\
         \"locations\":[],\"copies\":[]}"
    );
    assert!(get("/api/status").contains("\"quarantined_count\":0"));
    assert!(get("/api/locations").contains("\"quarantined_count\":0"));
    assert!(
        get("/api/location/usage?name=d1")
            .contains("\"quarantined_count\":0,\"quarantined_bytes\":0")
    );
    // 下线、移除之前要现数的。
    let now = || {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        since.unwrap().as_millis() as u64
    };
    let asked = now();
    let fresh = get("/api/location/usage?name=d1&fresh=1");
    let counted_at = fresh.split("\"counted_at\":").nth(1).unwrap();
    let counted_at: u64 = counted_at.split(',').next().unwrap().parse().unwrap();
    assert!((asked..=now()).contains(&counted_at), "{fresh}");
    assert!(fresh.contains("\"replica_count\":1"), "{fresh}");
    let bad = http(
        &addr,
        "GET",
        "/api/location/usage?name=d1&fresh=yes",
        &[],
        b"",
    );
    assert_eq!(bad.0, 400);
    // 文件详情里每个 object 另有一列被隔离的副本。
    assert!(get("/api/file/tile?path=/a.bin&index=0").contains("\"quarantined\":[]"));

    // 删除：要带防跨站的请求头，要说清删哪些；“全部”必须带上看到列表的时间。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/quarantine/delete?all=1&until=1",
            &[],
            b""
        )
        .0,
        403
    );
    assert_eq!(
        http(&addr, "GET", "/api/quarantine/delete?ids=x", &[], b"").0,
        405
    );
    assert_eq!(post("/api/quarantine/delete").0, 400);
    assert_eq!(post("/api/quarantine/delete?ids=").0, 400);
    assert_eq!(post("/api/quarantine/delete?ids=abc").0, 400);
    assert_eq!(post("/api/quarantine/delete?all=1").0, 400);
    assert_eq!(
        post("/api/quarantine/delete?all=1&until=1&location=nope").0,
        404
    );
    // 指到不存在的副本上：什么也不删，不算出错。
    let id = format!("{}:{}", "0".repeat(32), "1".repeat(32));
    assert_eq!(
        post(&format!("/api/quarantine/delete?ids={id}")),
        (
            200,
            "{\"deleted\":0,\"files\":0,\"bytes\":0,\"kept\":0}".to_string()
        )
    );
    assert_eq!(
        post("/api/quarantine/delete?all=1&until=99999999999999&location=d1"),
        (
            200,
            "{\"deleted\":0,\"files\":0,\"bytes\":0,\"kept\":0}".to_string()
        )
    );

    // 把 d1 里的 object 文件改坏，做一次检查：做完就修复，它被隔离。
    let mut stack = vec![dir.path().join("d1").join("object")];
    let mut files = Vec::new();
    while let Some(p) = stack.pop() {
        for e in std::fs::read_dir(&p).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                files.push(p);
            }
        }
    }
    assert_eq!(files.len(), 1, "{files:?}");
    let victim = &files[0];
    let object = victim.file_name().unwrap().to_str().unwrap().to_string();
    let mut bytes = std::fs::read(victim).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(victim, &bytes).unwrap();
    assert_eq!(
        post("/api/maintain?task=repair").0,
        400,
        "没有单独的修复任务了"
    );
    assert_eq!(post("/api/maintain?task=check").0, 200);
    let last = get("/api/tasks");
    assert!(
        last.contains("\"corrupt\":1") && last.contains("\"quarantined_count\":1"),
        "{last}"
    );
    let events = get("/api/events");
    assert!(events.contains("损坏 1，接入不上 0，隔离 1"), "{events}");
    let list = get("/api/quarantine");
    let d1 = String::from_utf8(http(&addr, "GET", "/api/locations", &[], b"").1).unwrap();
    assert!(d1.contains("\"quarantined_count\":1"), "{d1}");
    assert!(
        list.starts_with("{\"count\":1,\"bytes\":")
            && list.contains("\"missing_count\":0,\"blocked_count\":1")
            && list.contains(&format!("\"object_id\":\"{object}\",\"location\":\"d1\""))
            && list.contains("\"file\":\"/a.bin\",\"file_count\":1,\"reason\":\"corrupt\"")
            && list.contains("\"refill\":\"blocked\""),
        "{list}"
    );
    assert!(get("/api/status").contains("\"quarantined_count\":1"));
    assert!(
        get("/api/file/tile?path=/a.bin&index=0").contains("\"quarantined\":[{\"location\":\"d1\""),
    );
    // 读取用好的那份；被隔离的文件不动。
    assert_eq!(
        http(&addr, "GET", "/api/download?path=/a.bin", &[], b"").1,
        vec![7u8; 500]
    );
    assert_eq!(std::fs::read(victim).unwrap(), bytes);
    // 按列表里的 id 删除：文件交给待删除。
    let id = list
        .split("\"id\":\"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .unwrap()
        .to_string();
    assert_eq!(
        post(&format!("/api/quarantine/delete?ids={id}")),
        (
            200,
            "{\"deleted\":1,\"files\":1,\"bytes\":500,\"kept\":0}".to_string()
        )
    );
    let events = get("/api/events");
    assert!(
        events.contains("删除了 1 份被隔离的副本：1 份的文件交给回收，0 份只删了记录"),
        "{events}"
    );
    assert!(get("/api/quarantine").starts_with("{\"count\":0,"));
    assert!(get("/api/status").contains("\"quarantined_count\":0"));
}

#[test]
fn a_location_that_loses_many_replicas_pauses_repair_until_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let get = |target: &str| {
        let (code, body) = http(&addr, "GET", target, &[], b"");
        assert_eq!(code, 200, "{target}");
        String::from_utf8(body).unwrap()
    };
    let post = |target: &str| {
        let (code, body) = http(&addr, "POST", target, &[X], b"");
        (code, String::from_utf8(body).unwrap())
    };
    for i in 0..12 {
        assert_eq!(
            http(
                &addr,
                "POST",
                &format!("/api/upload?path=/f{i}.bin"),
                &[X],
                &[i as u8; 500]
            )
            .0,
            200
        );
    }
    assert!(get("/api/tasks").contains("\"repair_paused\":[]"));
    assert!(get("/api/status").contains("\"repair_paused\":[]"));
    // d1 上的文件都不见了（像是路径指错了）：检查之后暂停对它的自动修复，什么都不隔离。
    std::fs::remove_dir_all(dir.path().join("d1").join("object")).unwrap();
    assert_eq!(post("/api/maintain?task=check").0, 200);
    let tasks = get("/api/tasks");
    assert!(
        tasks.contains("\"repair_paused\":[{\"location\":\"d1\",\"location_id\":\"")
            && tasks.contains("\"missing\":12,\"corrupt\":0,\"found_at\":"),
        "{tasks}"
    );
    assert!(get("/api/status").contains("\"repair_paused\":[{\"location\":\"d1\""));
    assert!(get("/api/quarantine").starts_with("{\"count\":0,"));
    let events = get("/api/events");
    assert!(events.contains("暂停"), "{events}");

    // 照常修复：要 POST、带防跨站头，要说清哪个存储位置，它要暂停着。
    assert_eq!(
        http(&addr, "POST", "/api/repair/resume?location=d1", &[], b"").0,
        403
    );
    assert_eq!(post("/api/repair/resume").0, 400);
    assert_eq!(post("/api/repair/resume?location=nope").0, 404);
    assert_eq!(post("/api/repair/resume?location=d2").0, 409);
    assert_eq!(
        post("/api/tasks/start?task=resume-repair").0,
        400,
        "照常修复不能不指定存储位置"
    );
    assert_eq!(
        post("/api/tasks/start?task=recheck").0,
        400,
        "读到损坏之后的核对只由常驻进程发起"
    );
    let (code, body) = post("/api/repair/resume?location=d1");
    assert_eq!(code, 200, "{body}");
    assert!(body.starts_with("{\"id\":"), "{body}");
    // 做完：12 份都隔离了，暂停解除。（只有两个存储位置，要删除被隔离的副本之后才能在 d1 补回。）
    let mut done = false;
    for _ in 0..1200 {
        let events = get("/api/events");
        if events.contains("d1：照常修复：处理 12 份暂缓修复的副本，隔离 12") {
            done = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(done, "{}", get("/api/events"));
    assert!(get("/api/tasks").contains("\"repair_paused\":[]"));
    assert!(get("/api/quarantine").starts_with("{\"count\":12,"));
    assert_eq!(post("/api/repair/resume?location=d1").0, 409, "不再暂停");
    for i in 0..12 {
        assert_eq!(
            http(
                &addr,
                "GET",
                &format!("/api/download?path=/f{i}.bin"),
                &[],
                b""
            )
            .1,
            vec![i as u8; 500]
        );
    }
}

#[test]
fn reserved_space_is_set_and_reported_through_the_web_api() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("d1");
    std::fs::create_dir(&disk).unwrap();
    // 不用 create_fs：这里要看到没有设置时的内置默认，之后不在内置默认下写入。
    cli(&db, &["fs", "create", "--tile-size", "1024"]);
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
    // d2 接入不了（目录没了）：总空间不知道。
    let gone = dir.path().join("d2");
    std::fs::create_dir(&gone).unwrap();
    cli(
        &db,
        &[
            "location",
            "add",
            "--enable",
            "d2",
            "--driver",
            "local-dir",
            "-c",
            &format!("path={}", gone.display()),
        ],
    );
    std::fs::remove_dir_all(&gone).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});
    let _server = Server(child);
    let post = |target: &str| {
        let (code, body) = http(&addr, "POST", target, &[X], b"");
        (code, String::from_utf8(body).unwrap())
    };
    let get = |target: &str| String::from_utf8(http(&addr, "GET", target, &[], b"").1).unwrap();

    // 都没设置：内置默认 1 GiB。
    assert_eq!(
        get("/api/fs/reserve"),
        "{\"setting\":null,\"builtin\":{\"bytes\":1073741824,\"percent\":null}}"
    );
    let locs = get("/api/locations");
    assert!(
        locs.contains(
            "\"reserve\":1073741824,\"reserve_from\":\"builtin\",\"reserve_setting\":null"
        ),
        "{locs}"
    );
    // 写操作要带请求头、用 POST。
    assert_eq!(
        http(&addr, "POST", "/api/fs/reserve?percent=100", &[], b"").0,
        403
    );
    // 文件系统级：整个盘都保留，触到了，写入失败并说明原因。
    let (c, body) = post("/api/fs/reserve?percent=100");
    assert_eq!(c, 200, "{body}");
    assert!(
        body.contains("\"setting\":{\"bytes\":null,\"percent\":100}"),
        "{body}"
    );
    let locs = get("/api/locations");
    assert!(
        locs.contains("\"reserve_from\":\"global\"") && locs.contains("\"reserve_hit\":true"),
        "{locs}"
    );
    // 按比例保留：d1 知道总空间，d2 不知道，比例暂按 0 算并说明。
    let (d1, d2) = locs.split_at(locs.find("\"name\":\"d2\"").unwrap());
    assert!(d1.contains("\"reserve_share_unknown\":false"), "{d1}");
    assert!(
        d2.contains("\"reserve\":0,") && d2.contains("\"reserve_share_unknown\":true"),
        "{d2}"
    );
    let (c, body) = http(&addr, "POST", "/api/upload?path=/a.bin", &[X], b"hello");
    let body = String::from_utf8(body).unwrap();
    assert_ne!(c, 200);
    assert!(body.contains("存储位置 d1 触到保留空间"), "{body}");
    let status = get("/api/status");
    assert!(status.contains("\"capacity_free\":0"), "{status}");
    // 两个都不给不算“不保留”：拒绝，免得漏了参数的请求把保留空间去掉。
    for target in [
        "/api/location/reserve?name=d1",
        "/api/location/reserve?name=d1&bytes=&percent=",
        "/api/fs/reserve",
    ] {
        let (c, body) = post(target);
        assert_eq!(c, 400, "{target}: {body}");
    }
    assert!(get("/api/locations").contains("\"reserve_from\":\"global\""));
    // 存储位置自己的设置：不保留（明说 bytes=0），整体替换文件系统级的。
    assert_eq!(post("/api/location/reserve?name=d1&bytes=0").0, 200);
    let locs = get("/api/locations");
    assert!(
        locs.contains("\"reserve\":0,\"reserve_from\":\"location\",\"reserve_setting\":{\"bytes\":0,\"percent\":null},\"reserve_hit\":false"),
        "{locs}"
    );
    assert_eq!(
        http(&addr, "POST", "/api/upload?path=/a.bin", &[X], b"hello").0,
        200
    );
    // 两种都写。
    assert_eq!(
        post("/api/location/reserve?name=d1&bytes=1048576&percent=2.5").0,
        200
    );
    assert!(
        get("/api/locations").contains("\"reserve_setting\":{\"bytes\":1048576,\"percent\":2.5}")
    );
    // 写错了：拒绝，不改。
    for bad in [
        "/api/location/reserve?name=d1&percent=101",
        "/api/location/reserve?name=d1&bytes=-1",
        "/api/location/reserve?name=d1&inherit=yes",
        "/api/location/reserve?name=nope&bytes=1",
        "/api/fs/reserve?percent=abc",
    ] {
        assert!(post(bad).0 >= 400, "{bad}");
    }
    assert!(
        get("/api/locations").contains("\"reserve_setting\":{\"bytes\":1048576,\"percent\":2.5}")
    );
    // 沿用文件系统级的；文件系统级改回内置默认。
    assert_eq!(post("/api/location/reserve?name=d1&inherit=1").0, 200);
    let (c, body) = post("/api/fs/reserve?builtin=1");
    assert_eq!(c, 200, "{body}");
    assert!(body.starts_with("{\"setting\":null"), "{body}");
    assert!(
        get("/api/locations").contains("\"reserve_from\":\"builtin\",\"reserve_setting\":null")
    );
    // 定期检查：都没设置，内置默认每 30 天；/a.bin 在 d1 上的副本从来没核对过，已经到期。
    let p = get("/api/periodic-check");
    assert!(
        p.starts_with(
            "{\"setting\":null,\"builtin\":2592000000,\"due_count\":1,\"due_bytes\":5,\"offline_due_count\":0,"
        ),
        "{p}"
    );
    assert!(p.contains("\"gap\":86400000,\"last\":null"), "{p}");
    assert!(get("/api/locations").contains(
        "\"check_every\":2592000000,\"check_every_from\":\"builtin\",\"check_every_setting\":null"
    ));
    // 文件系统级不定期检查：没有要查的。
    let (c, body) = post("/api/periodic-check?every=0");
    assert_eq!(c, 200, "{body}");
    assert!(
        body.starts_with("{\"setting\":0,") && body.contains("\"due_count\":0,"),
        "{body}"
    );
    assert!(body.contains("\"next_at\":null"), "{body}");
    // d1 自己每天一次，整体替换文件系统级的。
    assert_eq!(
        post("/api/location/check-every?name=d1&every=86400000").0,
        200
    );
    let locs = get("/api/locations");
    let (d1, d2) = locs.split_at(locs.find("\"name\":\"d2\"").unwrap());
    assert!(
        d1.contains("\"check_every\":86400000,\"check_every_from\":\"location\",\"check_every_setting\":86400000,\"check_due_count\":1,\"check_due_bytes\":5"),
        "{d1}"
    );
    // 不定期检查的没有到期的说法。
    assert!(
        d2.contains(
            "\"check_every\":0,\"check_every_from\":\"global\",\"check_every_setting\":null,\"check_due_count\":null,\"check_due_bytes\":null"
        ),
        "{d2}"
    );
    assert!(get("/api/periodic-check").contains("\"due_count\":1,"));
    // 写错了：拒绝，不改。
    for bad in [
        "/api/location/check-every?name=d1&every=60000",
        "/api/location/check-every?name=d1&every=43200000",
        "/api/periodic-check?every=43200000",
        "/api/location/check-every?name=d1&every=abc",
        "/api/location/check-every?name=d1",
        "/api/location/check-every?name=d1&inherit=yes",
        "/api/location/check-every?name=nope&every=0",
        "/api/periodic-check?every=-1",
        "/api/periodic-check",
    ] {
        assert!(post(bad).0 >= 400, "{bad}");
    }
    assert!(get("/api/locations").contains("\"check_every_setting\":86400000"));
    assert_eq!(post("/api/location/check-every?name=d1&inherit=1").0, 200);
    assert!(get("/api/locations").contains("\"check_every_from\":\"global\""));
    let (c, body) = post("/api/periodic-check?builtin=1");
    assert_eq!(c, 200, "{body}");
    assert!(body.starts_with("{\"setting\":null,"), "{body}");
}

/// 目录下的文件（递归）。
fn files_under(dir: &Path) -> std::collections::BTreeSet<std::path::PathBuf> {
    let mut out = std::collections::BTreeSet::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(files_under(&p));
        } else {
            out.insert(p);
        }
    }
    out
}

/// 服务运行时，检查叫人去运行的几条命令都转给它做，不拒绝。
#[test]
fn quarantine_and_resume_repair_work_while_serve_is_running() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, _) = serve_two_copies(dir.path());
    let db = dir.path().join("fs.db");
    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        c.arg("--db").arg(&db).args(args).stdin(Stdio::null());
        let out = c.output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    };
    let local = dir.path().join("local.bin");
    for i in 0..12 {
        std::fs::write(&local, [i as u8; 500]).unwrap();
        let (path, from) = (format!("/f{i}"), local.to_str().unwrap());
        assert!(run(&["file", "put", &path, "--file", from]).0);
    }
    let (ok, s) = run(&["maintain", "quarantine", "list"]);
    assert!(ok && s.contains("没有被隔离的副本"), "{s}");
    std::fs::remove_dir_all(dir.path().join("d1").join("object")).unwrap();
    let (ok, s) = run(&["maintain", "check"]);
    assert!(ok && s.contains("maintain resume-repair d1"), "{s}");
    for (name, why) in [("nope", "没有名为 nope"), ("d2", "d2 没有暂停自动修复")] {
        let (ok, s) = run(&["maintain", "resume-repair", name]);
        assert!(!ok && s.contains(why), "{s}");
    }
    let (ok, s) = run(&["maintain", "resume-repair", "d1"]);
    assert!(ok && s.contains("处理 12 份暂缓修复的副本，隔离 12"), "{s}");
    let (ok, s) = run(&["maintain", "quarantine", "list"]);
    assert!(ok && s.contains("被隔离的副本 12 份"), "{s}");
    let (ok, s) = run(&["maintain", "quarantine", "delete", "--all"]);
    assert!(!ok && s.contains("加上 --yes"), "{s}");
    let (ok, s) = run(&["maintain", "quarantine", "delete", "--all", "--yes"]);
    assert!(ok && s.contains("已删除 12 份被隔离的副本"), "{s}");
}

#[test]
fn a_forwarded_check_merged_into_a_queued_one_fails_when_objects_are_lost() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let db = dir.path().join("fs.db");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let text = |o: &std::process::Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };
    let put = |path: &str| {
        let local = dir.path().join("local.bin");
        std::fs::write(&local, vec![7u8; 4000]).unwrap();
        let o = run(&["file", "put", path, "--file", local.to_str().unwrap()]);
        assert!(o.status.success(), "{}", text(&o));
    };
    put("/keep.bin");
    let disks = [dir.path().join("d1"), dir.path().join("d2")];
    let before: Vec<_> = disks.iter().map(|d| files_under(d)).collect();
    put("/lost.bin");
    // 第二个文件的两份副本都删掉：它的数据丢了。
    for (d, before) in disks.iter().zip(&before) {
        let new: Vec<_> = files_under(d).difference(before).cloned().collect();
        assert!(!new.is_empty());
        for f in new {
            std::fs::remove_file(f).unwrap();
        }
    }
    // 检查限速到每秒 1 字节：第一次检查读完第一份就停在那里等。
    let post = |target: &str| {
        let (c, body) = http(&addr, "POST", target, &[X], b"");
        assert_eq!(c, 200, "{target}: {}", String::from_utf8_lossy(&body));
    };
    post("/api/tasks/limit?task=check&bytes=1");
    let o = run(&["maintain", "check", "--no-wait"]);
    assert!(text(&o).contains("已经开始"), "{}", text(&o));
    let o = run(&["maintain", "check", "--no-wait"]);
    assert!(text(&o).contains("等它结束后开始"), "{}", text(&o));
    // 再交一次：并进排着的那一次，等它做完。
    let mut merged = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["maintain", "check"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(merged.stdout.as_mut().unwrap())
        .read_line(&mut first)
        .unwrap();
    assert!(first.contains("并进那一次"), "{first}");
    // 去掉限速：前面的检查做完，排着的那一次接着做。
    post("/api/tasks/limit?task=check&bytes=0");
    let o = merged.wait_with_output().unwrap();
    let all = format!("{first}{}", text(&o));
    assert!(!o.status.success(), "并进的检查发现了丢失却算成功：{all}");
    assert!(all.contains("个 object 没有好副本，数据已丢失"), "{all}");
    assert!(all.contains("有 object 的所有副本都已丢失"), "{all}");
}

#[test]
fn file_tags_and_bindings_through_the_web_api() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    for (name, tier) in [("d1", "hdd"), ("d2", "ssd")] {
        let disk = dir.path().join(name);
        std::fs::create_dir(&disk).unwrap();
        cli(
            &db,
            &[
                "location",
                "add",
                "--enable",
                name,
                "--driver",
                "local-dir",
                "-c",
                &format!("path={}", disk.display()),
            ],
        );
        cli(
            &db,
            &["location", "set", name, "--tag", &format!("tier={tier}")],
        );
    }
    cli(
        &db,
        &["fs", "requirement", "add", "hdd", "--clause", "1:tier=hdd"],
    );
    cli(&db, &["fs", "policy", "--durable", "hdd"]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});
    let _server = Server(child);
    let get = |target: &str| String::from_utf8(http(&addr, "GET", target, &[], b"").1).unwrap();
    let form = ("Content-Type", "application/x-www-form-urlencoded");
    assert_eq!(
        http(&addr, "POST", "/api/upload?path=/a.bin", &[X], &[7u8; 500]).0,
        200
    );

    // 等上传的数据刷出：预览只算已经存下的数据（还在内存里的，刷出时直接按新的设置放）。
    let start = std::time::Instant::now();
    while !get("/api/file?path=/a.bin").contains("\"object_count\":1") {
        assert!(start.elapsed().as_secs() < 60, "上传的数据一直没有刷出");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // 网页界面写的标签记成“网页”，带自报的名字和说明。
    let (c, out) = http(
        &addr,
        "POST",
        "/api/file/tags?path=/a.bin&entry=web",
        &[X, form],
        "tag=%E7%B1%BB%E5%9E%8B%3D%E7%83%AD&name=me&note=first".as_bytes(),
    );
    let out = String::from_utf8(out).unwrap();
    assert_eq!(c, 200, "{out}");
    assert!(
        out.contains("\"key\":\"类型\",\"value\":\"热\",\"entry\":\"web\",\"source_name\":\"me\",\"note\":\"first\""),
        "{out}"
    );
    // 整组替换、没说入口：新加的记成“接口”，值没变的保持原来的来源。
    let (c, out) = http(
        &addr,
        "POST",
        "/api/file/tags?path=/a.bin",
        &[X, form],
        "tag=%E7%B1%BB%E5%9E%8B%3D%E7%83%AD&tag=k%3Dv".as_bytes(),
    );
    let out = String::from_utf8(out).unwrap();
    assert_eq!(c, 200, "{out}");
    assert!(
        out.contains("\"value\":\"热\",\"entry\":\"web\"")
            && out.contains("\"key\":\"k\",\"value\":\"v\",\"entry\":\"api\""),
        "{out}"
    );
    for bad in ["tag=novalue", "tag=a%3Db&tag=a%3Dc", "tag=a%3Db%2Cc"] {
        let (c, _) = http(
            &addr,
            "POST",
            "/api/file/tags?path=/a.bin",
            &[X, form],
            bad.as_bytes(),
        );
        assert_eq!(c, 400, "{bad}");
    }
    let (c, _) = http(
        &addr,
        "POST",
        "/api/file/tags?path=/a.bin&entry=mount",
        &[X, form],
        b"tag=a%3Db",
    );
    assert_eq!(c, 400);

    // 绑定：预览说出受影响的文件和搬动的路线，保存后文件详情说出每部分来自哪里。
    let (c, out) = policy_change(
        &addr,
        "op=create_requirement&action=save",
        "name=ssd&count=1&selector=tier%3Dssd&spread_by=",
    );
    assert_eq!(c, 200, "{out}");
    let ssd = requirement_id(&out, "ssd");
    let binding = format!("condition=%E7%B1%BB%E5%9E%8B%3D%E7%83%AD&durable={ssd}");
    let (c, out) = policy_change(&addr, "op=add_binding&action=preview", &binding);
    assert_eq!(c, 200, "{out}");
    assert!(
        out.contains("\"file_count\":1")
            && out.contains("\"routes\":[{\"from\":\"d1\",\"to\":\"d2\",\"bytes\":500}]"),
        "{out}"
    );
    let (c, out) = policy_change(&addr, "op=add_binding&action=save", &binding);
    assert_eq!(c, 200, "{out}");
    assert!(
        out.contains("\"file_count\":1}],\"default_policy\""),
        "{out}"
    );
    let first = out[out.find("\"new_id\":").unwrap() + 9..]
        .split(',')
        .next()
        .unwrap()
        .to_string();
    let detail = get("/api/file?path=/a.bin");
    assert!(
        detail.contains(
            "{\"part\":\"durable_requirement\",\"text\":\"ssd（1 份，放在 tier=ssd）\",\"from\":\"binding\",\"binding_number\":1,\"binding_condition\":\"类型=热\"}"
        ) && detail.contains(
            "{\"part\":\"min_copies\",\"text\":\"1 份，按存储位置计\",\"from\":\"builtin\""
        ),
        "{detail}"
    );
    // 第二条绑定；调整顺序和删除都先预览。
    let (c, out) = policy_change(
        &addr,
        "op=add_binding&action=save",
        &format!(
            "condition=k%3Dv&durable={}",
            requirement_id(&get("/api/policy"), "hdd")
        ),
    );
    assert_eq!(c, 200, "{out}");
    let second = out[out.find("\"new_id\":").unwrap() + 9..]
        .split(',')
        .next()
        .unwrap()
        .to_string();
    let order = format!("order={second},{first}");
    let (c, out) = policy_change(&addr, "op=reorder_bindings&action=preview", &order);
    assert_eq!(c, 200, "{out}");
    // 搬多少取决于常驻进程是不是已经按上一次改动调和过，这里只核对受影响的文件。
    assert!(out.contains("\"file_count\":1"), "{out}");
    let (c, out) = policy_change(
        &addr,
        &format!("op=delete_binding&action=preview&id={second}"),
        "",
    );
    assert_eq!(c, 200, "{out}");
    assert!(out.contains("\"file_count\":0"), "{out}");
    let (c, out) = policy_change(
        &addr,
        "op=reorder_bindings&action=save",
        &format!("order={first}"),
    );
    // 少列了一条：多半是别处刚加了绑定，和版本号对不上一样按冲突回答。
    assert_eq!(c, 409, "{out}");
    let (c, out) = policy_change(&addr, "op=reorder_bindings&action=save", &order);
    assert_eq!(c, 200, "{out}");
    assert!(get("/api/file?path=/a.bin").contains("\"binding_condition\":\"k=v\""));

    // 整组替换的接口不把空的或别的格式的请求体当成“全部清掉”。
    let post = |target: &str, headers: &[(&str, &str)], body: &str| {
        let (c, out) = http(&addr, "POST", target, headers, body.as_bytes());
        (c, String::from_utf8(out).unwrap())
    };
    let json = ("Content-Type", "application/json");
    for (target, headers, body) in [
        ("/api/file/tags?path=/a.bin", &[X, form][..], ""),
        ("/api/file/tags?path=/a.bin", &[X][..], "tag=k%3Dv"),
        (
            "/api/file/tags?path=/a.bin",
            &[X, json][..],
            r#"{"tag":["k=v"]}"#,
        ),
        ("/api/file/tags?path=/a.bin&tag=k%3Dv", &[X, form][..], ""),
        (
            "/api/file/tags?path=/a.bin&clear=1",
            &[X, form][..],
            "tag=k%3Dv",
        ),
    ] {
        let (c, out) = post(target, headers, body);
        assert!(c == 400 || c == 415, "{target} {body}: {c} {out}");
    }
    assert!(
        get("/api/file?path=/a.bin").contains("\"key\":\"k\""),
        "标签没被清掉"
    );
    for (query, body) in [
        ("op=set_default_policy&action=preview", ""),
        ("op=set_default_policy&action=preview&min_copies=2", ""),
        ("op=add_binding&action=preview&condition=k%3Dv", "durable=1"),
    ] {
        let (c, out) = policy_change(&addr, query, body);
        assert_eq!(c, 400, "{query} {body}: {out}");
    }
    let (c, out) = post(
        "/api/policy/change?op=set_default_policy&action=preview",
        &[X, json],
        "{}",
    );
    assert_eq!(c, 415, "{out}");
    // 要清空就明说。
    let (c, out) = policy_change(&addr, "op=set_default_policy&action=preview", "clear=1");
    assert_eq!(c, 200, "{out}");
    let (c, out) = post("/api/file/tags?path=/a.bin&clear=1", &[X, form], "");
    assert_eq!(c, 200, "{out}");
    assert!(out.contains("\"file_tags\":[]"), "{out}");
}

#[test]
fn new_file_rules_are_set_and_applied_through_the_web_api_and_follow_uploads_and_webdav() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    let disk = dir.path().join("d1");
    std::fs::create_dir(&disk).unwrap();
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
    cli(&db, &["file", "mkdir", "-p", "/rec/sub"]);
    cli(
        &db,
        &[
            "file",
            "put",
            "/rec/sub/old.ts",
            "--file",
            db.to_str().unwrap(),
        ],
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0", "--webdav"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});
    let _server = Server(child);
    let get = |target: &str| String::from_utf8(http(&addr, "GET", target, &[], b"").1).unwrap();
    let form = ("Content-Type", "application/x-www-form-urlencoded");
    let post = |target: &str, body: &str| {
        let (code, out) = http(&addr, "POST", target, &[X, form], body.as_bytes());
        (code, String::from_utf8(out).unwrap())
    };

    // 规则整组放在请求体里；写在查询串里、不是表单编码、空的请求体都拒绝。
    let body = "extensions=.ts%2C+.flv&tags=kind%3Dvideo%2Cuse%3Drec&extensions=&tags=level%3Dhigh";
    assert_eq!(post("/api/rules/set?path=/rec&tags=a%3Db", body).0, 400);
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/rules/set?path=/rec",
            &[X],
            body.as_bytes()
        )
        .0,
        415
    );
    assert_eq!(post("/api/rules/set?path=/rec", "").0, 400);
    assert_eq!(post("/api/rules/set?path=/rec", "extensions=.ts").0, 400);
    let (code, out) = post("/api/rules/set?path=/rec", body);
    assert_eq!(code, 200, "{out}");
    assert!(out.contains("\"extensions\":\".ts, .flv\""), "{out}");
    let rules = get("/api/rules");
    assert!(
        rules.contains("\"dir\":\"/rec\",\"orphaned_at\":null"),
        "{rules}"
    );
    let of_sub = get("/api/rules/dir?path=/rec/sub");
    assert!(
        of_sub.contains("\"rule\":null") && of_sub.contains("\"inherited_from\":\"/rec\""),
        "{of_sub}"
    );

    // 网页上传先写临时名：规则按最终的名字算；覆盖时留下原文件的标签。
    let upload = |path: &str, overwrite: bool| {
        http(
            &addr,
            "POST",
            &format!(
                "/api/upload?path={path}{}",
                if overwrite { "&overwrite=1" } else { "" }
            ),
            &[X],
            b"data",
        )
        .0
    };
    assert_eq!(upload("/rec/a.ts", false), 200);
    let file = get("/api/file?path=/rec/a.ts");
    assert!(
        file.contains(
            "\"key\":\"kind\",\"value\":\"video\",\"entry\":\"api\",\"source_name\":\"/rec\""
        ) && file.contains("\"by_rule\":true,\"rule_state\":\"live\""),
        "{file}"
    );
    let (code, _) = post(
        "/api/file/tags?path=/rec/a.ts&entry=web",
        "tag=kind%3Dmine&tag=use%3Drec",
    );
    assert_eq!(code, 200);
    assert_eq!(upload("/rec/a.ts", true), 200);
    let file = get("/api/file?path=/rec/a.ts");
    assert!(
        file.contains("\"value\":\"mine\",\"entry\":\"web\"") && !file.contains("level"),
        "{file}"
    );

    // WebDAV：写入按最终的名字算；MOVE 覆盖留下原文件的标签；COPY 按目标目录的规则新打。
    let dav = |method: &str, target: &str, headers: &[(&str, &str)], body: &[u8]| {
        http(&addr, method, target, headers, body).0
    };
    assert_eq!(dav("PUT", "/dav/rec/b.flv", &[], b"b"), 201);
    assert!(get("/api/file?path=/rec/b.flv").contains("\"value\":\"video\""));
    assert_eq!(dav("PUT", "/dav/rec/b.flv.tmp", &[], b"b2"), 201);
    let dest = format!("http://{addr}/dav/rec/b.flv");
    assert_eq!(
        dav("MOVE", "/dav/rec/b.flv.tmp", &[("Destination", &dest)], b""),
        204
    );
    let b = get("/api/file?path=/rec/b.flv");
    assert!(
        b.contains("\"key\":\"kind\",\"value\":\"video\"") && !b.contains("\"key\":\"level\""),
        "{b}"
    );
    cli_free_mkdir(&addr);
    let dest = format!("http://{addr}/dav/plain/c.flv");
    assert_eq!(
        dav("COPY", "/dav/rec/b.flv", &[("Destination", &dest)], b""),
        201
    );
    assert!(!get("/api/file?path=/plain/c.flv").contains("\"by_rule\":true"));

    // 对已有文件应用：列出、改挑选、开始，作为后台任务执行。
    let (code, plan) = post("/api/rules/apply/plan?path=/rec", "");
    assert_eq!(code, 200, "{plan}");
    assert!(
        plan.contains("\"id\":\"add\",\"default_on\":true,\"dirs\":[{\"path\":\"sub\",\"file_count\":1,\"on_count\":1")
            && plan.contains("\"name\":\"old.ts\""),
        "{plan}"
    );
    let at = plan.find("\"plan\":").unwrap() + 7;
    let id = &plan[at..at + plan[at..].find(',').unwrap()];
    let (_, view) = post(&format!("/api/rules/apply/view?plan={id}"), "group=add%3A0");
    assert!(view.contains("\"on_count\":0"), "{view}");
    assert_eq!(
        post(
            &format!("/api/rules/apply/view?plan={id}&group=add%3A0"),
            ""
        )
        .0,
        400
    );
    assert_eq!(
        post(
            &format!("/api/rules/apply/start?plan={id}"),
            "group=add%3A0&group=overwrite%3A0"
        )
        .0,
        400
    );
    let (code, started) = post(
        &format!("/api/rules/apply/start?plan={id}"),
        "dir=add%3A1%3Asub",
    );
    assert_eq!(code, 200, "{started}");
    // 一份列出的改动只能执行一次。
    assert_eq!(
        post(&format!("/api/rules/apply/start?plan={id}"), "").0,
        409
    );
    let mut done = false;
    for _ in 0..600 {
        let tasks = get("/api/tasks");
        if tasks.contains("对 /rec 应用新文件规则：改了 1 个文件的标签") {
            assert!(tasks.contains("\"task\":\"apply-rules\""), "{tasks}");
            done = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(done, "{}", get("/api/tasks"));
    assert!(get("/api/file?path=/rec/sub/old.ts").contains("\"value\":\"video\""));

    // 删除目录：规则失效，可以重新设到别的目录上；删除规则后标签显示规则已删除。
    let (code, _) = post("/api/mkdir?path=/tmpdir", "");
    assert_eq!(code, 200);
    post("/api/rules/set?path=/tmpdir", "extensions=&tags=t%3D1");
    assert_eq!(post("/api/delete?path=/tmpdir", "").0, 200);
    let rules = get("/api/rules");
    assert!(
        rules.contains("\"dir\":\"/tmpdir\",\"orphaned_at\":1"),
        "{rules}"
    );
    let at = rules.find("\"dir\":\"/tmpdir\"").unwrap();
    let start = rules[..at].rfind("\"id\":").unwrap() + 5;
    let orphan = &rules[start..start + rules[start..].find(',').unwrap()];
    let (code, out) = post(&format!("/api/rules/attach?id={orphan}&path=/plain"), "");
    assert_eq!(code, 200, "{out}");
    assert!(
        out.contains("\"dir\":\"/plain\",\"orphaned_at\":null"),
        "{out}"
    );
    let rec_id = {
        let at = rules.find("\"dir\":\"/rec\"").unwrap();
        let start = rules[..at].rfind("\"id\":").unwrap() + 5;
        rules[start..start + rules[start..].find(',').unwrap()].to_string()
    };
    assert_eq!(post(&format!("/api/rules/delete?id={rec_id}"), "").0, 200);
    assert!(
        get("/api/file?path=/rec/sub/old.ts").contains("\"rule_state\":\"deleted\""),
        "规则删除后标签仍算规则打的"
    );
}

/// 不带规则的目录 /plain。
fn cli_free_mkdir(addr: &str) {
    let (code, _) = http(addr, "POST", "/api/mkdir?path=/plain", &[X], b"");
    assert_eq!(code, 200);
}

/// 列出一份 /r 的改动（/r 下有一个还没有规则标签的文件），返回它的编号。
fn plan_one_change(addr: &str) -> String {
    let form = ("Content-Type", "application/x-www-form-urlencoded");
    assert_eq!(http(addr, "POST", "/api/mkdir?path=/r", &[X], b"").0, 200);
    assert_eq!(
        http(addr, "POST", "/api/upload?path=/r/a.ts", &[X], b"data").0,
        200
    );
    let (code, out) = http(
        addr,
        "POST",
        "/api/rules/set?path=/r",
        &[X, form],
        b"extensions=&tags=k%3Dv",
    );
    assert_eq!(code, 200, "{}", String::from_utf8_lossy(&out));
    let (code, plan) = http(addr, "POST", "/api/rules/apply/plan?path=/r", &[X], b"");
    let plan = String::from_utf8(plan).unwrap();
    assert_eq!(code, 200, "{plan}");
    let at = plan.find("\"plan\":").unwrap() + 7;
    plan[at..at + plan[at..].find(',').unwrap()].to_string()
}

#[test]
fn an_apply_plan_starts_only_once_even_when_two_starts_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let id = plan_one_change(&addr);
    // 两个开始的请求先都送出请求头，过一会儿再送请求体：读挑选的时候两个都已经在处理中。
    let body = b"group=add%3A1";
    let mut conns: Vec<TcpStream> = (0..2)
        .map(|_| {
            let mut s = TcpStream::connect(&addr).unwrap();
            let head = format!(
                "POST /api/rules/apply/start?plan={id} HTTP/1.1\r\nHost: {addr}\r\n\
                 Content-Length: {}\r\nX-Requested-With: filestore\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\n\r\n",
                body.len()
            );
            s.write_all(head.as_bytes()).unwrap();
            s
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let mut codes: Vec<String> = conns
        .iter_mut()
        .map(|s| {
            s.write_all(body).unwrap();
            let mut raw = String::new();
            s.read_to_string(&mut raw).unwrap();
            raw.split_whitespace().nth(1).unwrap().to_string()
        })
        .collect();
    codes.sort();
    assert_eq!(codes, ["200", "409"]);
    let mut tasks = String::new();
    for _ in 0..600 {
        tasks = String::from_utf8(http(&addr, "GET", "/api/tasks", &[], b"").1).unwrap();
        if tasks.contains("改了 1 个文件的标签") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(tasks.matches("对 /r 应用新文件规则").count(), 1, "{tasks}");
}

#[test]
fn applying_rules_cannot_be_started_as_a_generic_task() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    for target in [
        "/api/tasks/start?task=apply-rules",
        "/api/maintain?task=apply-rules",
    ] {
        let (code, out) = http(&addr, "POST", target, &[X], b"");
        let out = String::from_utf8(out).unwrap();
        assert_eq!(code, 400, "{target}: {out}");
        assert!(out.contains("/api/rules/apply/plan"), "{out}");
    }
    // 拒绝的请求不留失败的任务记录。
    let tasks = String::from_utf8(http(&addr, "GET", "/api/tasks", &[], b"").1).unwrap();
    assert!(!tasks.contains("apply-rules"), "{tasks}");
}

#[test]
fn a_file_being_uploaded_is_left_out_of_applying_rules() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let form = ("Content-Type", "application/x-www-form-urlencoded");
    assert_eq!(http(&addr, "POST", "/api/mkdir?path=/r", &[X], b"").0, 200);
    let (code, _) = http(
        &addr,
        "POST",
        "/api/rules/set?path=/r",
        &[X, form],
        b"extensions=.ts&tags=k%3Dv",
    );
    assert_eq!(code, 200);
    // 上传写到一半：临时文件已经按最终的名字打了规则标签，列出改动时不算它。
    let mut up = TcpStream::connect(&addr).unwrap();
    up.write_all(
        format!(
            "POST /api/upload?path=/r/big.ts HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 8\r\n\
             X-Requested-With: filestore\r\n\r\nhalf"
        )
        .as_bytes(),
    )
    .unwrap();
    let mut plan = String::new();
    for _ in 0..600 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        plan = String::from_utf8(http(&addr, "POST", "/api/rules/apply/plan?path=/r", &[X], b"").1)
            .unwrap();
        if plan.contains("\"uploading\":[\"big.ts\"]") {
            break;
        }
    }
    assert!(
        plan.contains("\"file_total\":0,\"uploading\":[\"big.ts\"]") && !plan.contains("upload-"),
        "{plan}"
    );
    up.write_all(b"done").unwrap();
    let mut raw = String::new();
    up.read_to_string(&mut raw).unwrap();
    assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
    let plan = String::from_utf8(http(&addr, "POST", "/api/rules/apply/plan?path=/r", &[X], b"").1)
        .unwrap();
    assert!(
        plan.contains("\"file_total\":1,\"uploading\":[]") && !plan.contains("\"changes\":[{"),
        "{plan}"
    );
    let file =
        String::from_utf8(http(&addr, "GET", "/api/file?path=/r/big.ts", &[], b"").1).unwrap();
    assert!(file.contains("\"key\":\"k\",\"value\":\"v\""), "{file}");
}

#[test]
fn uploading_or_putting_over_a_file_keeps_its_tags_and_adds_the_missing_rule_tags() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies_with(dir.path(), &["--webdav"]);
    let form = ("Content-Type", "application/x-www-form-urlencoded");
    let get = |t: &str| String::from_utf8(http(&addr, "GET", t, &[], b"").1).unwrap();
    assert_eq!(http(&addr, "POST", "/api/mkdir?path=/r", &[X], b"").0, 200);
    // 设规则之前就有的两个文件，用户各打了一个标签。
    for name in ["a.ts", "b.ts"] {
        let path = format!("/r/{name}");
        assert_eq!(
            http(
                &addr,
                "POST",
                &format!("/api/upload?path={path}"),
                &[X],
                b"1"
            )
            .0,
            200
        );
        let (code, _) = http(
            &addr,
            "POST",
            &format!("/api/file/tags?path={path}&entry=web"),
            &[X, form],
            b"tag=level%3Dhigh",
        );
        assert_eq!(code, 200);
    }
    let (code, _) = http(
        &addr,
        "POST",
        "/api/rules/set?path=/r",
        &[X, form],
        b"extensions=.ts&tags=kind%3Dvideo%2Clevel%3Dlow",
    );
    assert_eq!(code, 200);
    // 网页上传覆盖、WebDAV 写入覆盖：原文件的标签留下，原文件没有的键补上规则标签。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/upload?path=/r/a.ts&overwrite=1",
            &[X],
            b"2"
        )
        .0,
        200
    );
    assert_eq!(http(&addr, "PUT", "/dav/r/b.ts", &[], b"2").0, 204);
    for name in ["a.ts", "b.ts"] {
        let file = get(&format!("/api/file?path=/r/{name}"));
        assert!(
            file.contains("\"key\":\"kind\",\"value\":\"video\"")
                && file.contains("\"key\":\"level\",\"value\":\"high\"")
                && !file.contains("\"value\":\"low\""),
            "{name}: {file}"
        );
    }
}

#[test]
fn rule_and_tag_mistakes_are_400_with_the_bare_message_and_a_missing_rule_is_404() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let form = ("Content-Type", "application/x-www-form-urlencoded");
    let post = |target: &str, body: &str| {
        let (code, out) = http(&addr, "POST", target, &[X, form], body.as_bytes());
        (code, String::from_utf8(out).unwrap())
    };
    assert_eq!(post("/api/mkdir?path=/r", "").0, 200);
    assert_eq!(
        http(&addr, "POST", "/api/upload?path=/r/a.ts", &[X], b"1").0,
        200
    );
    // 说明里碰巧有“不存在”“已存在”也还是 400。
    for (target, body) in [
        ("/api/rules/set?path=/r", "extensions=.不存在.x&tags=k%3Dv"),
        ("/api/rules/set?path=/r", "extensions=&tags=已存在%2C%3Dv"),
        ("/api/file/tags?path=/r/a.ts", "tag=不存在%3D%0A"),
    ] {
        let (code, out) = post(target, body);
        assert_eq!(code, 400, "{target} {body}: {out}");
        assert!(!out.contains("数据层错误"), "{out}");
    }
    let (code, out) = post("/api/rules/delete?id=999", "");
    assert_eq!(code, 404, "{out}");
    assert!(out.contains("没有编号为 999 的新文件规则"), "{out}");
    let (code, out) = post("/api/rules/attach?id=999&path=/r", "");
    assert_eq!(code, 404, "{out}");
}

#[test]
fn a_lost_location_comes_back_when_brought_online_or_by_itself_and_its_marker_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let post = |target: &str| {
        let (code, body) = http(&addr, "POST", target, &[X], b"");
        (code, String::from_utf8(body).unwrap())
    };
    let loc = |name: &str| {
        let all = String::from_utf8(http(&addr, "GET", "/api/locations", &[], b"").1).unwrap();
        let at = all
            .find(&format!("\"name\":\"{name}\""))
            .unwrap_or_else(|| panic!("{all}"));
        let end = all[at..].find("\"error_resolved\"").unwrap() + at;
        all[at..end].to_string()
    };
    let wait = |what: &str, f: &dyn Fn() -> bool| {
        let start = std::time::Instant::now();
        while !f() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(60),
                "等待超时：{what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    let d1 = dir.path().join("d1");
    // Windows 不允许改名正被占用的目录：那里只挪走身份标记，和换成了没有标记的目录一样。
    let (pulled, away) = if cfg!(windows) {
        (d1.join(".location"), d1.join(".location.away"))
    } else {
        (d1.clone(), dir.path().join("d1.away"))
    };
    // 先关掉自动恢复：等用户上线。
    assert!(loc("d1").contains("\"auto_online\":true"), "{}", loc("d1"));
    for bad in ["", "&state=1"] {
        let (c, body) = post(&format!("/api/location/auto-online?name=d1{bad}"));
        assert_eq!(c, 400, "{bad}: {body}");
    }
    assert_eq!(post("/api/location/auto-online?name=d1&state=off").0, 200);
    assert!(loc("d1").contains("\"auto_online\":false"), "{}", loc("d1"));
    // 两个目录在同一块盘上，空间是共用的。
    let knows_space = |name: &str| {
        let l = loc(name);
        (
            !l.contains("\"free\":null"),
            !l.contains("\"same_disk\":[]"),
        )
    };
    wait("查到 d1 和 d2 的空间", &|| {
        (knows_space("d1"), knows_space("d2")) == ((true, true), (true, true))
    });
    // 拔掉 d1，没有人读写它：后台核对身份标记发现了，确认之后判定离线。
    std::fs::rename(&pulled, &away).unwrap();
    wait("d1 判定离线", &|| {
        loc("d1").contains("\"online\":false") && loc("d1").contains("\"confirming\":false")
    });
    // 离线了就不知道还剩多少，也不再说和谁在同一块盘上；总空间不变，接着给。
    assert_eq!(knows_space("d1"), (false, false), "{}", loc("d1"));
    assert_eq!(knows_space("d2"), (true, false), "{}", loc("d2"));
    assert!(!loc("d1").contains("\"total\":null"), "{}", loc("d1"));
    // 命令行的状态和概况都说它离线了、要用户做什么；日志里也有。
    let db = dir.path().join("fs.db");
    let says = |args: &[&str], what: &str| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout).to_string();
        assert!(out.contains(what), "{args:?}: {out}");
        out
    };
    let lost = "，不会自动恢复：接回后用 location online d1 上线";
    says(&["location", "status"], lost);
    let s = says(&["maintain", "status"], lost);
    assert!(!s.contains("没有待处理的事"), "{s}");
    let event = |what: &str| {
        let all = http(&addr, "GET", "/api/events", &[], b"").1;
        String::from_utf8(all).unwrap().contains(what)
    };
    wait("日志说 d1 离线了", &|| event(lost));
    // 接回来：探测发现又能访问了，但它保持离线，等用户上线。
    std::fs::rename(&away, &pulled).unwrap();
    wait("探测发现 d1 又能访问了", &|| {
        loc("d1").contains("\"reachable\":true")
    });
    assert!(loc("d1").contains("\"online\":false"), "{}", loc("d1"));
    let back = "存储位置 d1 又能访问了，但不会自动恢复：用 location online d1 上线";
    says(&["location", "status"], back);
    says(&["maintain", "status"], back);
    wait("日志说 d1 又能访问了", &|| event(back));
    let (c, body) = post("/api/location/online?name=d1");
    assert_eq!(
        (c, body.as_str()),
        (200, "{\"already\":false,\"desired\":\"enabled\"}")
    );
    assert!(
        loc("d1").contains("\"online\":true,\"attached\":true,\"reachable\":false"),
        "{}",
        loc("d1")
    );
    assert_eq!(
        post("/api/location/online?name=d1"),
        (200, "{\"already\":true,\"desired\":null}".to_string())
    );
    says(&["maintain", "status"], "没有待处理的事");

    // 打开自动恢复，再拔掉、接回来：又能访问一会儿之后自己回来，记下什么时候离线、什么时候恢复。
    cli(&db, &["location", "set", "d1", "--auto-online", "on"]);
    std::fs::rename(&pulled, &away).unwrap();
    let lost = "都能访问就自动恢复使用；不想等就用 location online d1 上线";
    wait("日志说 d1 离线了、会自动恢复", &|| event(lost));
    assert!(
        !loc("d1").contains("\"auto_back_wait\":null")
            && loc("d1").contains("\"auto_back_in\":null"),
        "{}",
        loc("d1")
    );
    says(&["location", "status"], lost);
    std::fs::rename(&away, &pulled).unwrap();
    // 从又能访问的那一刻起就说得出还有多久，不会显示成要用户上线。
    wait("d1 自己回来了", &|| {
        let l = loc("d1");
        assert!(
            l.contains("\"reachable\":false") || !l.contains("\"auto_back_in\":null"),
            "{l}"
        );
        l.contains("\"online\":true")
    });
    wait("日志说 d1 自动恢复了", &|| {
        event("存储位置 d1 自动恢复了")
    });
    says(&["maintain", "status"], "没有待处理的事");
    says(&["location", "status"], "意外离线后自动恢复 开");

    // 下线：放开它（不再接入）。之后目录里换成了 d2 的身份标记：上线被拒绝，说明这像是 d2。
    assert_eq!(post("/api/location/desired?name=d1&desired=offline").0, 200);
    assert!(
        loc("d1").contains("\"online\":false,\"attached\":false"),
        "{}",
        loc("d1")
    );
    let marker = d1.join(".location");
    let own = std::fs::read(&marker).unwrap();
    std::fs::copy(dir.path().join("d2/.location"), &marker).unwrap();
    let (c, body) = post("/api/location/online?name=d1");
    assert_eq!(c, 409, "{body}");
    assert!(
        body.contains("\"found_name\":\"d2\"") && body.contains("身份标记不符"),
        "{body}"
    );
    assert!(
        loc("d1").contains("\"desired\":\"offline\""),
        "{}",
        loc("d1")
    );
    assert!(loc("d1").contains("身份标记不符"), "{}", loc("d1"));
    // 换回原来的标记：上线成功，恢复启用，原因清掉。
    std::fs::write(&marker, own).unwrap();
    assert_eq!(post("/api/location/online?name=d1").0, 200);
    let l = loc("d1");
    assert!(
        l.contains("\"desired\":\"enabled\"") && l.contains("\"online\":true"),
        "{l}"
    );
    assert!(!l.contains("身份标记不符"), "{l}");
    assert_eq!(post("/api/location/online?name=nope").0, 404);
    // 只读时下线：记着只读。命令行的上线转给运行中的服务，上线后回到只读。
    assert_eq!(
        post("/api/location/desired?name=d1&desired=read-only").0,
        200
    );
    assert!(
        loc("d1").contains("\"resume_desired\":null"),
        "{}",
        loc("d1")
    );
    assert_eq!(post("/api/location/desired?name=d1&desired=offline").0, 200);
    assert!(
        loc("d1").contains("\"resume_desired\":\"read-only\""),
        "{}",
        loc("d1")
    );
    cli(&dir.path().join("fs.db"), &["location", "online", "d1"]);
    let l = loc("d1");
    assert!(
        l.contains("\"desired\":\"read-only\"") && l.contains("\"online\":true"),
        "{l}"
    );
}

/// 有常驻进程时，`metadata snapshot` 和 `metadata snapshots` 转给它：快照作为手动开始的后台任务做。
#[test]
fn snapshot_commands_are_forwarded_to_a_running_serve() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let db = dir.path().join("fs.db");
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr),
        )
    };
    let (ok, out) = run(&["metadata", "snapshot"]);
    assert!(ok, "{out}");
    assert!(out.contains("元数据库快照（任务"), "{out}");
    assert!(out.contains("放到了 2 个存储位置"), "{out}");
    let (ok, out) = run(&["metadata", "snapshots"]);
    assert!(ok, "{out}");
    assert!(out.contains("最近一次成功"), "{out}");
    assert!(!out.contains("只在 serve 或 mount 运行时做"), "{out}");
    let count = |d: &str| {
        std::fs::read_dir(dir.path().join(d).join("metadata"))
            .unwrap()
            .count()
    };
    assert!(count("d1") >= 1 && count("d2") >= 1);
    let (ok, out) = run(&["metadata", "snapshot", "--no-wait"]);
    assert!(ok, "{out}");
    assert!(out.contains("已交给常驻进程"), "{out}");
    // 任务列表里看得到。
    let (code, body) = http(&addr, "GET", "/api/tasks", &[], b"");
    assert_eq!(code, 200);
    assert!(String::from_utf8_lossy(&body).contains("\"snapshot\""));
}

/// 设置页的元数据库快照：查看、改设置（参数不对的拒绝、不改一半）、经任务接口现在做一份。
#[test]
fn snapshots_are_shown_set_and_taken_through_the_web_api() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let get = || {
        let (code, body) = http(&addr, "GET", "/api/metadata/snapshots", &[], b"");
        assert_eq!(code, 200);
        String::from_utf8(body).unwrap()
    };
    let post = |q: &str| {
        let (code, body) = http(&addr, "POST", q, &[X], b"");
        (code, String::from_utf8_lossy(&body).to_string())
    };
    let s = get();
    assert!(
        s.contains("\"every\":21600000,\"every_builtin\":true"),
        "{s}"
    );
    assert!(s.contains("\"keep\":8,\"keep_builtin\":true"), "{s}");
    assert!(s.contains("\"location\":\"d1\""), "{s}");
    // 参数不对：不改。
    for bad in [
        "/api/metadata/snapshot/settings",
        "/api/metadata/snapshot/settings?every=60000&keep=3",
        "/api/metadata/snapshot/settings?every=5400000",
        "/api/metadata/snapshot/settings?every=7200000&keep=0",
        "/api/metadata/snapshot/settings?keep=3&keep_builtin=1",
    ] {
        assert_eq!(post(bad).0, 400, "{bad}");
    }
    assert!(get().contains("\"keep\":8,\"keep_builtin\":true"));
    // 没带防跨站请求头的写操作拒绝。
    let (code, _) = http(
        &addr,
        "POST",
        "/api/metadata/snapshot/settings?keep=3",
        &[],
        b"",
    );
    assert_eq!(code, 403);
    let (code, s) = post("/api/metadata/snapshot/settings?every=7200000&keep=3");
    assert_eq!(code, 200, "{s}");
    assert!(
        s.contains("\"every\":7200000,\"every_builtin\":false"),
        "{s}"
    );
    assert!(s.contains("\"keep\":3,\"keep_builtin\":false"), "{s}");
    let (code, s) = post("/api/metadata/snapshot/settings?every=0");
    assert_eq!(code, 200);
    assert!(
        s.contains("\"every\":0") && s.contains("\"next\":null"),
        "{s}"
    );
    // 现在做一份。
    let (code, s) = post("/api/tasks/start?task=snapshot");
    assert_eq!(code, 200, "{s}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let done = loop {
        let s = get();
        if s.contains("\"written\":[\"d1\",\"d2\"]") && s.contains("\"running\":false") {
            break s;
        }
        assert!(std::time::Instant::now() < deadline, "{s}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    assert!(done.contains("\"failed\":[]"), "{done}");
    // 常驻进程启动之后自己也可能已经做过一次（从来没做过的马上做）。
    assert!(!done.contains("\"count\":0"), "{done}");
    assert!(
        std::fs::read_dir(dir.path().join("d2").join("metadata"))
            .unwrap()
            .count()
            >= 1
    );
    let (code, _) = post("/api/metadata/snapshot/settings?every_builtin=1&keep_builtin=1");
    assert_eq!(code, 200);
    assert!(get().contains("\"every_builtin\":true"));
}

#[test]
fn compression_is_a_setting_and_files_tell_how_they_are_stored() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies_of(dir.path(), "1048576", &[]);
    let get = |target: &str| {
        let (code, body) = http(&addr, "GET", target, &[], b"");
        assert_eq!(code, 200, "{target}");
        String::from_utf8(body).unwrap()
    };
    let post = |target: &str| http(&addr, "POST", target, &[X], b"");
    // 压缩：默认开，压得动的存得少，每个 object 说得出怎么存的；关掉只管之后写的。
    let compression = "/api/fs/compression";
    assert!(get(compression).contains("\"on\":true,\"set\":false"));
    assert_eq!(post("/api/fs/compression?state=1").0, 400);
    let body = b"compressible ".repeat(1000);
    let put = |name: &str| {
        let up = format!("/api/upload?path=/{name}");
        assert_eq!(http(&addr, "POST", &up, &[X], &body).0, 200);
        let (code, back) = http(
            &addr,
            "GET",
            &format!("/api/download?path=/{name}"),
            &[],
            b"",
        );
        assert!(code == 200 && back == body);
        let of = |api: &str| get(&format!("{api}?path=/{name}&index=0"));
        (of("/api/file"), of("/api/file/tile"))
    };
    let (file, tile) = put("packed");
    assert!(
        file.contains("\"object_bytes\":13000,\"stored_bytes\":"),
        "{file}"
    );
    assert!(!file.contains("\"stored_bytes\":13000"), "{file}");
    assert!(tile.contains("\"codec\":\"zstd\""), "{tile}");
    assert_eq!(post("/api/fs/compression?state=off").0, 200);
    let (file, tile) = put("plain");
    assert!(file.contains("\"stored_bytes\":13000"), "{file}");
    assert!(tile.contains("\"codec\":\"none\""), "{tile}");
    assert!(get(compression).contains("\"on\":false,\"set\":true"));
    assert_eq!(post("/api/fs/compression?builtin=1").0, 200);
    // 存储位置上的数隔一会儿才重新数。
    let start = std::time::Instant::now();
    let usage = loop {
        let s = get("/api/locations");
        if s.contains("\"content_bytes\":26000") {
            break s;
        }
        assert!(start.elapsed().as_secs() < 60, "{s}");
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    assert!(!usage.contains("\"replica_bytes\":26000"), "{usage}");

    // 副本完好却解不开的：核对文件时查得出来，文件的状态、下载、状态页和日志都说得出。
    let meta = filestore_core::meta::Meta::open(&dir.path().join("fs.db")).unwrap();
    let wrong = "UPDATE object SET size=size+1 WHERE codec='zstd'";
    meta.with(|c| Ok(c.execute_batch(wrong)?)).unwrap();
    drop(meta);
    assert_eq!(post("/api/file/verify/start?path=/packed").0, 200);
    let until = |what: &str, target: &str, part: &str| {
        let start = std::time::Instant::now();
        loop {
            let s = get(target);
            if s.contains(part) {
                return s;
            }
            assert!(start.elapsed().as_secs() < 60, "{what}：{s}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    let s = until(
        "核对完",
        "/api/file/verify?path=/packed",
        "\"done\",\"plan\"",
    );
    assert!(
        s.contains("\"corrupt\":0") && s.contains("\"why\":\""),
        "{s}"
    );
    assert!(get("/api/ls?path=/").contains("\"state\":\"undecodable\""));
    assert!(get("/api/status").contains("\"undecodable_object_count\":1"));
    let tile = get("/api/file/tile?path=/packed&index=0");
    assert!(!tile.contains("\"undecodable\":null"), "{tile}");
    let (code, _) = http(&addr, "GET", "/api/download?path=/packed", &[], b"");
    assert_eq!(code, 409);
    let check = get("/api/download/check?path=/packed");
    assert!(check.contains("解不开"), "{check}");
    until("日志", "/api/events", "/packed 有内容读不出来");
}

/// 离线的存储位置上的副本确认不了：多余的副本先不删，列在它名下；用户可以不等，只删看过的那一批；
/// 它上线之后也会自己接着删。
#[test]
fn copies_waiting_for_an_offline_location_are_listed_and_can_be_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let db = dir.path().join("fs.db");
    let get = |target: &str| {
        let (code, body) = http(&addr, "GET", target, &[], b"");
        assert_eq!(code, 200, "{target}");
        String::from_utf8(body).unwrap()
    };
    let post = |target: &str| {
        let (code, body) = http(&addr, "POST", target, &[X], b"");
        (code, String::from_utf8(body).unwrap())
    };
    let cli = |_: &Path, args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        let out = c.arg("--db").arg(&db).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let objects = |name: &str| {
        let mut n = 0;
        for sub in std::fs::read_dir(dir.path().join(name).join("object")).unwrap() {
            n += std::fs::read_dir(sub.unwrap().path()).unwrap().count();
        }
        n
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        for _ in 0..300 {
            if done() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("没有等到：{what}");
    };

    // 确认有效期：默认 1 天，改成 0。
    let window = get("/api/fs/check-valid-for");
    assert!(window.contains("\"ms\":86400000,\"set\":false"), "{window}");
    assert_eq!(post("/api/fs/check-valid-for?ms=99999999999").0, 400);
    assert_eq!(post("/api/fs/check-valid-for?ms=0").0, 200);

    let none = get("/api/waiting");
    assert!(none.contains("\"locations\":[],\"short\":[]"), "{none}");
    for name in ["a.bin", "b.bin"] {
        let up = format!("/api/upload?path=/{name}");
        assert_eq!(http(&addr, "POST", &up, &[X], &[7u8; 500]).0, 200);
    }
    until("两份都写完", &|| {
        (objects("d1"), objects("d2")) == (2, 2)
    });

    // d1 下线之后只要 d1 上的：d2 上的多余，但确认不了 d1 上的还在。
    assert_eq!(post("/api/location/desired?name=d1&desired=offline").0, 200);
    cli(&db, &["location", "set", "d2", "--tag", "media=b"]);
    let add = ["fs", "requirement", "add", "只要一", "--clause", "1"];
    cli(&db, &[&add[..], &["--at", "1=d1"]].concat());
    cli(&db, &["fs", "policy", "--durable", "只要一"]);
    let shown = get("/api/waiting?fresh=1");
    assert!(
        shown.contains("\"location\":\"d1\",\"location_id\"")
            && shown.contains(
                "\"cache\":{\"count\":0,\"bytes\":0},\"surplus\":{\"count\":2,\"bytes\":1000},\
             \"with_others\":{\"count\":0,\"bytes\":0},\"others\":[],\
             \"on\":[{\"location\":\"d2\",\"count\":2,\"bytes\":1000}],\
             \"file_count\":2,\"files\":[\"/a.bin\",\"/b.bin\"]"
            )
            && shown.contains("\"only_there_surplus\":2"),
        "{shown}"
    );
    let done = cli(&db, &["maintain", "reconcile"]);
    assert!(done.contains("2 份多余的副本先不移除"), "{done}");
    assert_eq!(objects("d2"), 2);
    let listed = cli(&db, &["maintain", "waiting"]);
    assert!(listed.contains("等 d1 上线"), "{listed}");
    // 在等的只有多余的副本：照着提示做删得了。
    assert!(
        listed.contains("maintain delete-waiting d1 --surplus"),
        "{listed}"
    );
    assert!(listed.contains("/a.bin"), "{listed}");

    // 命令行先说明，给确认码；默认不删多余的副本。
    let said = cli(&db, &["maintain", "delete-waiting", "d1"]);
    assert!(
        said.contains("没有只等 d1 上线、可以这样删的副本"),
        "{said}"
    );
    let said = cli(&db, &["maintain", "delete-waiting", "d1", "--surplus"]);
    assert!(said.contains("2 个文件只剩 d1 上的副本"), "{said}");
    let code = said.rsplit("--confirm ").next().unwrap().trim().to_string();
    // 看的是连多余的一起删，不能拿去确认别的勾法。
    let refused = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args([
            "maintain",
            "delete-waiting",
            "d1",
            "--surplus",
            "--no-cache",
        ])
        .arg(format!("--confirm={code}"))
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(objects("d2"), 2);
    let code = shown.split("\"confirm\":\"").nth(1).unwrap()[..32].to_string();

    // 看过之后又多了一个文件：确认码对不上，什么都不删。
    let c = http(&addr, "POST", "/api/upload?path=/c.bin", &[X], &[8u8; 10]);
    assert_ne!(c.0, 200, "只能放在 d1 上，d1 下线着写不了");
    let before = format!(
        "/api/waiting/delete?location=d1&surplus=1&confirm={}",
        "0".repeat(32)
    );
    let (status, why) = post(&before);
    assert_eq!(status, 409);
    assert!(why.contains("重新看过"), "{why}");
    assert_eq!(
        post("/api/waiting/delete?location=d1&confirm=x&cache=1").0,
        400
    );
    assert_eq!(
        post(&format!("/api/waiting/delete?location=d1&confirm={code}")).0,
        400
    );
    assert_eq!(
        post(&format!(
            "/api/waiting/delete?location=no&surplus=1&confirm={code}"
        ))
        .0,
        404
    );
    assert_eq!(post("/api/tasks/start?task=delete-waiting").0, 400);

    // 不等了：记录去掉，任务里有结果；d1 上线之后还读得到。
    let (status, _) = post(&format!(
        "/api/waiting/delete?location=d1&surplus=1&confirm={code}"
    ));
    assert_eq!(status, 200);
    until("删完", &|| {
        get("/api/tasks").contains("2 份多余的副本（共 1000 B）")
    });
    assert!(get("/api/tasks").contains("\"task\":\"delete-waiting\""));
    assert!(get("/api/waiting?fresh=1").contains("\"locations\":[]"));
    assert_eq!(post("/api/location/online?name=d1").0, 200);
    assert_eq!(
        http(&addr, "GET", "/api/download?path=/a.bin", &[], b"").1,
        [7u8; 500]
    );

    assert!(get("/api/waiting?fresh=1").contains("\"unread\":{\"count\":0,"));

    // 上线之后自己接着删：再来一次，这次等。
    cli(&db, &["fs", "policy", "--copies", "2"]);
    until("又有两份", &|| {
        get("/api/location/usage?name=d2&fresh=1").contains("\"replica_count\":2")
    });
    assert_eq!(post("/api/location/desired?name=d1&desired=offline").0, 200);
    cli(&db, &["fs", "policy", "--durable", "只要一"]);
    let status = cli(&db, &["maintain", "status"]);
    assert!(
        status.contains("2 份副本") && status.contains("等 d1 上线"),
        "{status}"
    );
    assert_eq!(post("/api/location/online?name=d1").0, 200);
    until("自动删掉", &|| {
        get("/api/location/usage?name=d2&fresh=1").contains("\"replica_count\":0")
    });

    // 要留的那份也坏了：别的副本读不出来，一份都不删，状态里、网页上都说得出来。
    cli(&db, &["fs", "policy", "--copies", "2"]);
    until("第三次有两份", &|| {
        get("/api/location/usage?name=d2&fresh=1").contains("\"replica_count\":2")
    });
    cli(&db, &["fs", "check-valid-for", "0"]);
    for d in ["d1", "d2"] {
        for sub in std::fs::read_dir(dir.path().join(d).join("object")).unwrap() {
            for f in std::fs::read_dir(sub.unwrap().path()).unwrap() {
                std::fs::write(f.unwrap().path(), b"bad").unwrap();
            }
        }
    }
    cli(&db, &["fs", "policy", "--durable", "只要一"]);
    let said =
        "2 个 object 的其他副本读不出来，多余的、到期的副本和等着删的旧文件先留着（读不出来的：";
    until("读不出来的说得出来", &|| {
        cli(&db, &["maintain", "status"]).contains(said)
    });
    assert!(cli(&db, &["maintain", "waiting"]).contains(said));
    let shown = get("/api/waiting?fresh=1");
    assert!(
        shown.contains("\"unread\":{\"count\":2,\"bytes\":1000,")
            && shown.contains("{\"location\":\"d1\",\"count\":2}"),
        "{shown}"
    );
    assert!(get("/api/location/usage?name=d2&fresh=1").contains("\"replica_count\":2"));
}

/// 测速：没有带要求的请求头、存储位置不对的拒绝；开始后是后台任务，做完结果在列表里，什么也不留下；
/// 命令转给常驻进程；目录测速和存储位置测速的数字摆在一起。
#[test]
fn benchmarks_run_as_tasks_and_leave_only_a_result() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    let disk = dir.path().join("d1");
    std::fs::create_dir(&disk).unwrap();
    let path = format!("path={}", disk.display());
    let add = ["location", "add", "--enable", "d1", "--driver", "local-dir"];
    cli(&db, &[&add[..], &["-c", &path]].concat());
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env("FILESTORE_SPEED_TEST_TINY", "1")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let addr = loop {
        let line = lines.next().unwrap().unwrap();
        if let Some(rest) = line.strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    let _server = Server(child);
    std::thread::spawn(move || lines.for_each(drop));

    let call = |method: &str, target: &str, headers: &[(&str, &str)]| {
        let (code, body) = http(&addr, method, target, headers, b"");
        (code, String::from_utf8(body).unwrap())
    };
    let speed = || {
        let (code, body) = call("GET", "/api/locations", &[]);
        assert_eq!(code, 200);
        let at = body.find("\"benchmark\":").unwrap();
        body[at..body[at..].find("\"total\":").map_or(body.len(), |i| at + i)].to_string()
    };
    assert!(speed().contains("\"last\":null"), "{}", speed());
    assert!(speed().contains("\"blocked\":null"), "{}", speed());
    let start = "/api/location/benchmark?name=d1";
    assert_eq!(call("POST", start, &[]).0, 403);
    assert_eq!(call("GET", start, &[]).0, 405);
    let (code, e) = call("POST", "/api/location/benchmark?name=no", &[X]);
    assert!(code == 404 && e.contains("没有名为 no"), "{e}");
    let (code, e) = call("POST", "/api/tasks/start?task=benchmark", &[X]);
    assert!(code == 400 && e.contains("/api/location/benchmark"), "{e}");
    let (code, e) = call("POST", "/api/tasks/limit?task=benchmark&bytes=1", &[X]);
    assert!(code == 400 && e.contains("不能限速"), "{e}");

    let (code, body) = call("POST", start, &[X]);
    assert!(code == 200 && body.contains("\"id\":"), "{body}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while speed().contains("\"last\":null") {
        assert!(std::time::Instant::now() < deadline, "测速没有做完");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let s = speed();
    assert!(
        s.contains("\"verdict\":") && s.contains("\"small_read_ms\":{\"low\":"),
        "{s}"
    );

    // 命令转给常驻进程。
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&o.stdout) + String::from_utf8_lossy(&o.stderr);
        (o.status.success(), text.into_owned())
    };
    let (ok, out) = run(&["location", "benchmark", "d1"]);
    assert!(
        ok && out.contains("测速（任务") && out.contains("看起来："),
        "{out}"
    );
    let (ok, out) = run(&["file", "benchmark", "/"]);
    assert!(ok && out.contains("经过整个文件系统（目录 /）"), "{out}");
    assert!(
        out.contains("直接在存储位置 d1 上") && out.contains("元数据库落盘一次"),
        "{out}"
    );
    let (_, listed) = call("GET", "/api/ls?path=/", &[]);
    assert!(listed.contains("\"entries\":[]"), "{listed}");

    // 只读之后不能测，说明原因；上次的结果还在。
    cli(&db, &["location", "set", "d1", "--desired", "read-only"]);
    let (ok, out) = run(&["location", "benchmark", "d1"]);
    assert!(!ok && out.contains("只读"), "{out}");
    let (ok, out) = run(&["location", "benchmark", "d1", "--last"]);
    assert!(ok && out.contains("上次测速"), "{out}");
}

/// 删掉的文件还占着空间：网页和命令行说出还有多少份在等，不想等的确认之后现在就删。
#[test]
fn deleted_files_are_shown_until_they_are_gone_and_can_be_deleted_now() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_two_copies(dir.path());
    let db = dir.path().join("fs.db");
    let run = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        let out = c.arg("--db").arg(&db).args(args).output().unwrap();
        (out.status.success(), format!("{out:?}"), out.stdout)
    };
    let ok = |args: &[&str]| {
        let (good, all, out) = run(args);
        assert!(good, "{args:?} {all}");
        String::from_utf8(out).unwrap()
    };
    let locations = || String::from_utf8(http(&addr, "GET", "/api/locations", &[], b"").1).unwrap();
    for name in ["a", "b", "c"] {
        let (code, _) = http(
            &addr,
            "POST",
            &format!("/api/upload?path=/{name}"),
            &[X],
            b"hello",
        );
        assert_eq!(code, 200);
    }
    assert_eq!(locations().matches("\"pending_delete\":null").count(), 2);
    ok(&["file", "rm", "/a"]);
    let shown = locations();
    let one = "\"pending_delete\":{\"count\":1,\"bytes\":5,\"unsized_count\":0,";
    assert_eq!(shown.matches(one).count(), 2, "{shown}");
    let status = ok(&["maintain", "status"]);
    assert!(
        status.contains("d1 上 1 份旧数据等待删除，共 5 B，最早约"),
        "{status}"
    );
    // 只列出，不删。
    let listed = ok(&["maintain", "reclaim", "--now"]);
    assert!(
        listed.contains("加上 --yes") && listed.contains("可能读到错误"),
        "{listed}"
    );
    assert_eq!(locations().matches(one).count(), 2);
    // 只提前列出过的：之后才删的文件照常等宽限期。
    let until = listed.split("--until ").nth(1).unwrap();
    let until = until.split(char::is_whitespace).next().unwrap();
    let until = until.trim_end_matches(|c: char| !c.is_ascii_digit());
    ok(&["file", "rm", "/c"]);
    let two = one
        .replace("\"count\":1,", "\"count\":2,")
        .replace("\"bytes\":5,", "\"bytes\":10,");
    assert_eq!(locations().matches(&two).count(), 2, "{}", locations());
    let done = ok(&[
        "maintain",
        "reclaim",
        "--now",
        "--yes",
        "--until",
        until,
        "--location",
        "d2",
    ]);
    assert!(done.contains("已回收 1 个 object"), "{done}");
    assert_eq!(locations().matches(one).count(), 1, "{}", locations());
    assert_eq!(locations().matches(&two).count(), 1, "{}", locations());
    // 只删一个存储位置上的，现在等着的全部。
    let done = ok(&["maintain", "reclaim", "--now", "--yes", "--location", "d2"]);
    assert!(done.contains("已回收 1 个 object"), "{done}");
    assert_eq!(locations().matches(&two).count(), 1);
    assert_eq!(locations().matches("\"pending_delete\":null").count(), 1);
    assert!(!run(&["maintain", "reclaim", "--now", "--location", "d9"]).0);
    // 离线的要等它上线：照实说，不问要不要现在就删。
    let desired = |to: &str| {
        let target = format!("/api/location/{to}");
        http(&addr, "POST", &target, &[X], b"").0
    };
    assert_eq!(desired("desired?name=d1&desired=offline"), 200);
    for yes in [&[][..], &["--yes"][..]] {
        let said = ok(&[&["maintain", "reclaim", "--now"][..], yes].concat());
        assert!(
            said.contains("d1 上 2 份旧数据等待删除，共 10 B，它现在离线，等它上线后删")
                && said.contains("现在删不了")
                && !said.contains("--yes"),
            "{said}"
        );
    }
    assert!(!ok(&["maintain", "status"]).contains("reclaim --now"));
    assert_eq!(locations().matches(&two).count(), 1);
    assert_eq!(desired("online?name=d1"), 200);
    // 从网页把剩下的都删掉。
    let now = |q: &str| http(&addr, "POST", &format!("/api/reclaim/now{q}"), &[X], b"").0;
    // 要说看过的是到什么时候的，免得多删。
    assert_eq!((now("?name=d1"), now("?until=x")), (400, 400));
    let all = locations();
    let last = all.split("\"last_due_at\":").nth(1).unwrap();
    let last: String = last.chars().take_while(char::is_ascii_digit).collect();
    assert_eq!(now(&format!("?name=d9&until={last}")), 404);
    assert_eq!(now(&format!("?until={last}")), 200);
    for _ in 0..300 {
        if locations().matches("\"pending_delete\":null").count() == 2 {
            assert_eq!(ok(&["file", "cat", "/b"]), "hello");
            assert!(ok(&["maintain", "reclaim", "--now"]).contains("没有等待删除"));
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("没有删掉：{}", locations());
}

/// 副本不足的 object 数不出来（这里是有一条副本要求读不懂）：说没有数，不说一个也没有。
#[test]
fn the_status_does_not_give_counts_that_could_not_be_made() {
    let dir = tempfile::tempdir().unwrap();
    let (server, addr) = serve_two_copies(dir.path());
    let (c, _) = http(&addr, "POST", "/api/upload?path=/a", &[X], b"hello");
    assert!(c < 300, "{c}");
    drop(server);
    let db = dir.path().join("fs.db");
    let of = |st: &str, key: &str| {
        let rest = st.split(&format!("\"{key}\":")).nth(1).unwrap();
        rest.split([',', '}']).next().unwrap().to_string()
    };
    let counts = [
        "short_object_count",
        "unfillable_object_count",
        "cache_only_object_count",
        "cache_only_bytes",
        "protected_cache_object_count",
        "protected_cache_bytes",
    ];
    let meta = filestore_core::meta::Meta::open(&db).unwrap();
    let wrong = "UPDATE replica_requirement_clause SET selector='='";
    assert!(meta.with(|c| Ok(c.execute(wrong, [])?)).unwrap() > 0);
    drop(meta);
    let (_server, addr) = serve(&db, &[]);
    let st = String::from_utf8(http(&addr, "GET", "/api/status", &[], b"").1).unwrap();
    for key in counts {
        assert_eq!(of(&st, key), "null", "{key}：{st}");
    }
    assert_eq!(of(&st, "counted_at"), "null");
}
