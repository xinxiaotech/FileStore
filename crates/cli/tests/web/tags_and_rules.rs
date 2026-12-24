//! 文件标签和新文件规则。

use super::*;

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
        &[
            "policy",
            "requirement",
            "add",
            "hdd",
            "--clause",
            "1:tier=hdd",
        ],
    );
    cli(&db, &["policy", "set", "--durable", "hdd"]);
    let (_server, addr) = serve(&db, &[]);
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
        &["file", "put", db.to_str().unwrap(), "/rec/sub/old.ts"],
    );
    let (_server, addr) = serve(&db, &["--webdav"]);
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
