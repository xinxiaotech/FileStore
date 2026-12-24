//! 元数据库的检查、备份和快照，文件系统的设置。

use super::*;

#[test]
fn settings_actions_check_and_back_up_the_metadata_rename_and_stop() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    let (mut server, addr) = serve(&db, &[]);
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
    cli(&db, &["metadata", "check", dest.to_str().unwrap()]);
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

/// 有常驻进程时，`metadata snapshot create` 和 `metadata snapshot list` 转给它：快照作为手动开始的后台任务做。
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
    let (ok, out) = run(&["metadata", "snapshot", "create"]);
    assert!(ok, "{out}");
    assert!(out.contains("元数据库快照（任务"), "{out}");
    assert!(out.contains("放到了 2 个存储位置"), "{out}");
    let (ok, out) = run(&["metadata", "snapshot", "list"]);
    assert!(ok, "{out}");
    assert!(out.contains("最近一次成功"), "{out}");
    assert!(!out.contains("只在 serve 或 mount 运行时做"), "{out}");
    let count = |d: &str| {
        std::fs::read_dir(dir.path().join(d).join("metadata"))
            .unwrap()
            .count()
    };
    assert!(count("d1") >= 1 && count("d2") >= 1);
    let (ok, out) = run(&["metadata", "snapshot", "create", "--no-wait"]);
    assert!(ok, "{out}");
    assert!(out.contains("已交给运行中的服务"), "{out}");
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
