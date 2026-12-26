//! 服务本身：还没有文件系统时、和命令行一起用、整体状态。

use super::*;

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
    // 默认用的是运行服务的用户，页面先填好它；填的是谁可以查。
    let (_, info) = http(&addr, "GET", "/api/setup", &[], b"");
    let info = String::from_utf8(info).unwrap();
    assert_eq!(
        info.contains("\"default_owner\":null"),
        cfg!(windows),
        "{info}"
    );
    let (c, who) = http(&addr, "GET", "/api/account?owner=1234:5678", &[], b"");
    assert_eq!(c, 200);
    assert!(String::from_utf8(who).unwrap().contains("\"uid\":1234"));
    // 没有这个用户。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/setup/create?tile_size=4096&owner=no-such-user-here",
            &[X],
            b""
        )
        .0,
        400
    );
    assert!(!db.exists());
    // 带上名称（“家庭库”）和根目录的 uid、gid 创建。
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
    // 名称、根目录的 uid 和 gid、创建时间都记下了。
    assert!(
        st.contains("\"name\":\"家庭库\"")
            && st.contains("\"root_owner\":{\"uid\":1234,\"gid\":5678")
            && !st.contains("\"created_at\":null"),
        "{st}"
    );
    assert!(db.exists());

    // 之后也能改，要带防跨站头；马上看得到。
    let change = "/api/fs/root-owner?owner=42:43";
    assert_eq!(http(&addr, "POST", change, &[], b"").0, 403);
    assert_eq!(http(&addr, "POST", change, &[X], b"").0, 200);
    let bad = "/api/fs/root-owner?owner=no-such-user-here";
    assert_eq!(http(&addr, "POST", bad, &[X], b"").0, 400);
    let (_, st) = http(&addr, "GET", "/api/status", &[], b"");
    let st = String::from_utf8(st).unwrap();
    assert!(st.contains("\"root_owner\":{\"uid\":42,\"gid\":43"), "{st}");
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
    let (server, web_addr) = serve(&db, &["--webdav"]);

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
        &["debug", "blob", "list"][..],
        &["file", "ls", "/"],
        &["file", "stat", "/"],
        &["location", "list"],
        &["location", "rename", "d1", "disk1"],
        &["fs", "info"],
        &["policy", "show"],
        &["metadata", "check"],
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
    let o = run_in(&["file", "put", "-", "/docs/a.txt"], b"hello through serve");
    assert!(o.status.success(), "{}", text(&o));
    let local = dir.path().join("local.bin");
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&local, &big).unwrap();
    let o = run(&["file", "put", local.to_str().unwrap(), "/docs/big.bin"]);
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
    let id = String::from_utf8(run(&["debug", "blob", "create"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    assert!(
        run_in(&["debug", "blob", "write", &id], b"blob data")
            .status
            .success()
    );
    assert_eq!(run(&["debug", "blob", "read", &id]).stdout, b"blob data");
    let saved = dir.path().join("saved.bin");
    assert!(
        run(&[
            "debug",
            "blob",
            "read",
            &id,
            "--out",
            saved.to_str().unwrap()
        ])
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
    run_here(&words("file put ./in.txt /docs/rel.txt"));
    run_here(&words("metadata backup sub.db --plain"));
    assert!(here.join("sub.db").exists());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let odd = std::ffi::OsStr::from_bytes(b"odd-\xff.db");
        run_here(&["metadata".as_ref(), "backup".as_ref(), odd]);
        assert!(here.join(odd).exists());
    }
    let mut read = words("debug blob read --out out.bin --offset 5");
    read.push(id.as_ref());
    let o = run_here(&read);
    assert!(o.stdout.is_empty());
    assert_eq!(std::fs::read(here.join("out.bin")).unwrap(), b"data");
    // 不带 --dry-run 的设置也先请 serve 算预览，再改。
    run_here(&words("location set disk1 --tag kind=hdd"));
    let o = run_here(&words("location drain disk1 --no-fallback"));
    let said = text(&o);
    assert!(
        said.starts_with("会引起的改动") && !said.contains("没能预览"),
        "{said}"
    );
    run_here(&words("location cancel-drain disk1"));
    assert!(text(&run(&["location", "list"])).contains("启用  [kind=hdd]"));
    // serve 那边不合要求的参数一样拒绝，说的是同一句话。
    let o = run(&["location", "set", "disk1", "--dry-run", "--tag", "没有等号"]);
    assert!(
        !o.status.success() && text(&o).contains("键=值"),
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
    let o = run(&["check"]);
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
        text(&o).contains("回收已交给运行中的服务（任务 "),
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
    // 前面命令行做的那次检查也在“最近结束的”里，服务自己开始的调和也可能还没有完：等到要的都有了。
    let complete = |t: &str| {
        t.matches("结束）：核对 ").count() == 2
            && t.contains("完整性检查（手动开始，")
            && t.contains("调和：每 5 分钟一次，下次约 ")
            && t.contains("回收：每 1 分钟一次，")
            && t.contains("上次检查（")
    };
    for _ in 0..1200 {
        let o = run(&["task", "list"]);
        assert!(o.status.success(), "{}", text(&o));
        listed = text(&o);
        if complete(&listed) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(complete(&listed), "{listed}");
    // 查看状态：转给 serve 回答，看得到存储位置真实的状态。
    for args in [&["location", "status"][..], &["status"]] {
        let o = run(args);
        assert!(o.status.success(), "{args:?}: {}", text(&o));
        assert!(
            text(&o).contains("  在线  启用  可用 ") && !text(&o).contains("另一个实例"),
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
    let o = run(&["task", "list"]);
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
    let o = run(&["check", "--no-wait"]);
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
        run_in(&["file", "put", "-", "/after/a.txt"], b"direct")
            .status
            .success()
    );
    assert_eq!(run(&["file", "cat", "/after/a.txt"]).stdout, b"direct");
    // 进程是被强行结束的，留下的连接信息过期了，但不影响上面的直接执行：以锁为准。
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
        "short_bytes",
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

#[test]
fn the_page_opens_and_requests_from_elsewhere_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_one_location(dir.path());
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
}

/// 许可随程序走：不要元数据库就能显示，网页上的和命令行的是同一份。
#[test]
fn licenses_come_with_the_program() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .arg("licenses")
        .output()
        .unwrap();
    assert!(o.status.success());
    let shown = String::from_utf8(o.stdout).unwrap();
    assert!(shown.starts_with("MIT License"), "{shown}");
    for part in ["Zstandard", "SQLite", "react", "Rust standard library"] {
        assert!(shown.contains(part), "没有 {part}");
    }
    assert!(!db.exists());

    create_fs(&db, &[]);
    let (_server, addr) = serve(&db, &[]);
    let (code, page) = http(&addr, "GET", "/third-party-licenses.txt", &[], b"");
    assert_eq!(code, 200);
    assert!(shown.ends_with(&*String::from_utf8_lossy(&page)));
}

/// 没有设置登录时，别的机器连过来一律拒绝，伪造请求里的 Host 也没有用：页面、读、写都一样。
#[test]
fn without_a_login_only_this_machine_gets_in() {
    // 经这台机器对外的地址连自己，和别的机器连过来一样不是本机回环。只问路由，不发东西。
    let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let own = udp
        .connect("192.0.2.1:9")
        .and_then(|()| udp.local_addr())
        .map(|a| a.ip());
    let Some(own) = own.ok().filter(|ip| !ip.is_loopback()) else {
        eprintln!("跳过：这台机器没有对外的地址");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    for login in [false, true] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"));
        child.arg("--db").arg(&db);
        child.args(["serve", "--webdav", "--listen", "0.0.0.0:0"]);
        if login {
            child.env("FILESTORE_AUTH", "me:secret");
        }
        let mut child = child.stderr(Stdio::piped()).spawn().unwrap();
        let addr = web_address(&mut child);
        let _server = Server(child);
        let port = addr.rsplit(':').next().unwrap();
        let get = |method: &str, target: &str, auth: &str| {
            let mut s = TcpStream::connect(format!("{own}:{port}")).unwrap();
            write!(
                s,
                "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}\
                 X-Requested-With: filestore\r\nContent-Length: 0\r\n\r\n"
            )
            .unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out.split(' ').nth(1).unwrap().parse::<u16>().unwrap()
        };
        for (method, target) in [
            ("GET", "/"),
            ("GET", "/api/status"),
            ("GET", "/api/mounts"),
            ("POST", "/api/encryption/master/prepare"),
            ("POST", "/api/fs/name?name=x"),
            ("PROPFIND", "/dav/"),
        ] {
            let refused = if login { 401 } else { 403 };
            assert_eq!(get(method, target, ""), refused, "{method} {target}");
        }
        if login {
            let me = "Authorization: Basic bWU6c2VjcmV0\r\n";
            assert_eq!(get("GET", "/api/status", me), 200);
        }
    }
}

/// 登录从文件里读；文件不在、写得不对时不启动，不当作没有设置登录。
#[test]
fn a_login_file_that_cannot_be_used_stops_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    let file = dir.path().join("login");
    let arg = ["--auth-file", file.to_str().unwrap()];
    let refused = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        c.arg("--db")
            .arg(&db)
            .args(["serve", "--listen", "127.0.0.1:0"]);
        let o = c.args(arg).output().unwrap();
        assert!(!o.status.success());
        assert!(String::from_utf8_lossy(&o.stderr).contains("读登录的文件"));
    };
    refused();
    for bad in ["", "\nme:secret\n", "me\n", "me:\n", ":secret\n"] {
        std::fs::write(&file, bad).unwrap();
        refused();
    }
    std::fs::write(&file, "me:secret\n").unwrap();
    let (_server, addr) = serve(&db, &arg);
    assert_eq!(http(&addr, "GET", "/api/status", &[], b"").0, 401);
    let login = ("Authorization", "Basic bWU6c2VjcmV0");
    assert_eq!(http(&addr, "GET", "/api/status", &[login], b"").0, 200);
}

/// 自动启动的登记。用假的 systemctl 和临时的配置目录，不碰运行测试的用户的设置；真的登记在
/// `tests/service/run.sh` 和 CI 里试。
#[cfg(target_os = "linux")]
#[test]
fn the_running_service_can_be_registered_to_start_at_login() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = tempfile::tempdir().unwrap();
    if std::fs::metadata(dir.path()).unwrap().uid() == 0 {
        eprintln!("跳过：root 不能登记成登录后启动");
        return;
    }
    let db = dir.path().join("a b.db");
    create_fs(&db, &[]);
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let calls = dir.path().join("calls");
    let start = |auth: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"));
        c.arg("--db").arg(&db);
        c.args(["serve", "--listen", "127.0.0.1:0", "--webdav"]);
        c.env("PATH", &bin)
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("xdg"))
            .env("FILESTORE_CONFIG_DIR", dir.path().join("config"))
            .env("FILESTORE_AUTH", auth);
        let mut server = Server(c.stderr(Stdio::piped()).spawn().unwrap());
        let addr = web_address(&mut server.0);
        (server, addr)
    };
    let login = ("Authorization", "Basic bWU6c2VjcmV0");
    let ask = |addr: &str, method: &str, path: &str| {
        let (code, body) = http(addr, method, path, &[X, login], b"");
        (code, String::from_utf8(body).unwrap())
    };
    let register = "/api/service/register";
    let (server, addr) = start("me:secret");

    // 没有 systemd：说明原因，不登记。
    let (code, body) = ask(&addr, "GET", "/api/service");
    assert!(
        code == 200 && body.contains("\"state\":\"unsupported\"") && body.contains("容器"),
        "{body}"
    );
    assert_eq!(ask(&addr, "POST", register).0, 409);
    assert!(!dir.path().join("config/service-auth").exists());

    let fake = bin.join("systemctl");
    let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\n", calls.display());
    std::fs::write(&fake, script).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_, body) = ask(&addr, "GET", "/api/service");
    assert!(body.contains("\"state\":\"not-registered\""), "{body}");
    assert_eq!(ask(&addr, "GET", register).0, 405);
    let (code, body) = ask(&addr, "POST", register);
    assert_eq!(code, 200, "{body}");

    // 登记的是正在运行的这个：元数据库、地址、WebDAV、登录都一样；密码只在只有本人能读的文件里。
    let unit = dir.path().join("xdg/systemd/user/filestore.service");
    let text = std::fs::read_to_string(&unit).unwrap();
    for part in ["a b.db", &addr, "\"--webdav\"", "service-auth"] {
        assert!(text.contains(part), "{part}：{text}");
    }
    assert!(!text.contains("secret"));
    let auth = dir.path().join("config/service-auth");
    assert_eq!(std::fs::read_to_string(&auth).unwrap(), "me:secret\n");
    let mode = std::fs::metadata(&auth).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // 只登记，不启动也不停止。
    let said = std::fs::read_to_string(&calls).unwrap();
    assert!(
        said.contains("--user enable --quiet filestore.service"),
        "{said}"
    );
    for l in said.lines() {
        assert!(!l.contains(" start") && !l.contains(" stop"), "{said}");
    }

    let (_, body) = ask(&addr, "GET", "/api/service");
    assert!(
        body.contains("\"state\":\"registered\"")
            && body.contains(&addr)
            && body.contains("journalctl")
            && body.contains("\"other_db\":null"),
        "{body}"
    );
    let (code, body) = ask(&addr, "POST", register);
    assert!(code == 409 && body.contains("已经登记过了"), "{body}");
    drop(server);

    // 登记的是另一个文件系统的，说出是哪个。
    let other = text.replace("a b.db", "other.db");
    std::fs::write(&unit, other).unwrap();
    let (_server, addr) = start("me:secret");
    let (_, body) = ask(&addr, "GET", "/api/service");
    assert!(body.contains("other.db\""), "{body}");
    // 手工写的看不懂，照实说，也不盖掉。
    std::fs::write(&unit, "[Service]\n").unwrap();
    let (_, body) = ask(&addr, "GET", "/api/service");
    assert!(
        body.contains("\"state\":\"unknown\"") && body.contains("没有动它"),
        "{body}"
    );
    assert_eq!(ask(&addr, "POST", register).0, 409);
    assert_eq!(std::fs::read_to_string(&unit).unwrap(), "[Service]\n");
}
