//! 后台任务：结果记在哪里，开始、取消、限速、暂停。

use super::*;

#[test]
fn a_check_leaves_its_result_in_tasks_events_and_status() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr, _) = serve_with_a_file(dir.path());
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
}

#[test]
fn background_tasks_are_started_cancelled_limited_and_paused() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr, _) = serve_with_a_file(dir.path());
    let tasks = || String::from_utf8(http(&addr, "GET", "/api/tasks", &[], b"").1).unwrap();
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
}
