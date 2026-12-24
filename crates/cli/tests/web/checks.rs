//! 检查和它的结果：隔离的副本、暂停的修复、并进排着的检查。

use super::*;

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
    assert!(events.contains("损坏 1，读不到 0，隔离 1"), "{events}");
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
        assert!(run(&["file", "put", from, &path]).0);
    }
    let (ok, s) = run(&["maintain", "quarantine", "list"]);
    assert!(ok && s.contains("没有被隔离的副本"), "{s}");
    std::fs::remove_dir_all(dir.path().join("d1").join("object")).unwrap();
    let (ok, s) = run(&["check"]);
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
        let o = run(&["file", "put", local.to_str().unwrap(), path]);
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
    let o = run(&["check", "--no-wait"]);
    assert!(text(&o).contains("已经开始"), "{}", text(&o));
    let o = run(&["check", "--no-wait"]);
    assert!(text(&o).contains("等它结束后开始"), "{}", text(&o));
    // 再交一次：并进排着的那一次，等它做完。
    let mut merged = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["check"])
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
