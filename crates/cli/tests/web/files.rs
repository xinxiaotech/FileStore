//! 文件：上传、下载、详情和核对、怎么存的、删除之后。

use super::*;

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

    let (_server, addr) = serve(&db, &[]);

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
    // 放置设置：先建副本要求，默认策略引用它们。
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
        )) && pol.contains("\"used_by\":[\"默认策略 · 持久副本要求\"]")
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
    // 持久副本要求一份，写缓存一份（在 ssd 上），保底 2 份：持久副本和写缓存的副本一起才够。
    cli(
        &db,
        &[
            "policy",
            "set",
            "--copies",
            "1",
            "--min-copies",
            "2",
            "--write-cache",
            "tier=ssd",
        ],
    );
    let (_server, addr) = serve(&db, &[]);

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
        &["policy", "set", "--min-copies", "1", "--count-by", "tier"],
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
    let status = ok(&["status"]);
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
    assert!(!ok(&["status"]).contains("reclaim --now"));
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
