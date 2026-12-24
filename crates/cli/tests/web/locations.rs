//! 存储位置：添加、改设置、排空、丢失和回来、预览、速度测试。

use super::*;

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
    let (_server, addr) = serve(&db, &[]);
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
            "\"named_by\":[\"副本要求 both（默认策略 · 持久副本要求）\",\"备用存储位置\"]"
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
    run(&["policy", "set", "--copies", "3"]);
    let path = "path=新盘";
    run(&["location", "add", "d3", "--driver", "local-dir", "-c", path]);
    // 马上启用：预览已经看得到它在线。
    let p = run(&["location", "enable", "d3"]);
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
    let p = run(&["location", "drain", "d1", "--dry-run"]);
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
        (&["--tag", "没有等号"][..], "键=值"),
        (&["--reserve", "1GiB"], "--dry-run"),
        (&[], "--tag"),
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
    let p = run(&["location", "enable", "d1"]);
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

    // 继续修复：要 POST、带防跨站头，要说清哪个存储位置，它要暂停着。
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
        "继续修复不能不指定存储位置"
    );
    assert_eq!(
        post("/api/tasks/start?task=recheck").0,
        400,
        "读到损坏之后的核对只由服务发起"
    );
    let (code, body) = post("/api/repair/resume?location=d1");
    assert_eq!(code, 200, "{body}");
    assert!(body.starts_with("{\"id\":"), "{body}");
    // 做完：12 份都隔离了，暂停解除。（只有两个存储位置，要删除被隔离的副本之后才能在 d1 补回。）
    let mut done = false;
    for _ in 0..1200 {
        let events = get("/api/events");
        if events.contains("d1：继续修复：处理 12 份暂缓修复的副本，隔离 12") {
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
    let (_server, addr) = serve(&db, &[]);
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
    // 整个文件系统：整个盘都保留，触到了，写入失败并说明原因。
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
    // 存储位置自己的设置：不保留（明说 bytes=0），整体替换整个文件系统的。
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
    // 用整个文件系统的；整个文件系统改回内置默认。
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
    // 整个文件系统不定期检查：没有要查的。
    let (c, body) = post("/api/periodic-check?every=0");
    assert_eq!(c, 200, "{body}");
    assert!(
        body.starts_with("{\"setting\":0,") && body.contains("\"due_count\":0,"),
        "{body}"
    );
    assert!(body.contains("\"next_at\":null"), "{body}");
    // d1 自己每天一次，整体替换整个文件系统的。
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
    // 先关掉自动上线：等用户上线。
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
    let lost = "，不会自动上线：接回后用 location online d1 上线";
    says(&["location", "status"], lost);
    let s = says(&["status"], lost);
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
    let back = "存储位置 d1 又能访问了，但不会自动上线：用 location online d1 上线";
    says(&["location", "status"], back);
    says(&["status"], back);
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
    says(&["status"], "没有待处理的事");

    // 打开自动上线，再拔掉、接回来：又能访问一会儿之后自己回来，记下什么时候离线、什么时候恢复。
    cli(&db, &["location", "set", "d1", "--auto-online", "on"]);
    std::fs::rename(&pulled, &away).unwrap();
    let lost = "都能访问就自动上线；不想等就用 location online d1 上线";
    wait("日志说 d1 离线了、会自动上线", &|| event(lost));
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
    wait("日志说 d1 自动上线了", &|| {
        event("存储位置 d1 自动上线了")
    });
    says(&["status"], "没有待处理的事");
    says(&["location", "status"], "离线后自动上线：开");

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

    // 核对有效期：默认 1 天，改成 0。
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
    let add = ["policy", "requirement", "add", "只要一", "--clause", "1"];
    cli(&db, &[&add[..], &["--at", "1=d1"]].concat());
    cli(&db, &["policy", "set", "--durable", "只要一"]);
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
    let listed = cli(&db, &["maintain", "waiting", "list"]);
    assert!(listed.contains("等 d1 上线"), "{listed}");
    // 在等的只有多余的副本：照着提示做删得了。
    assert!(
        listed.contains("maintain waiting delete d1 --surplus"),
        "{listed}"
    );
    assert!(listed.contains("/a.bin"), "{listed}");

    // 命令行先说明，给确认码；默认不删多余的副本。
    let said = cli(&db, &["maintain", "waiting", "delete", "d1"]);
    assert!(
        said.contains("没有只等 d1 上线、可以这样删的副本"),
        "{said}"
    );
    let said = cli(&db, &["maintain", "waiting", "delete", "d1", "--surplus"]);
    assert!(said.contains("2 个文件只剩 d1 上的副本"), "{said}");
    let code = said.rsplit("--confirm ").next().unwrap().trim().to_string();
    // 看的是连多余的一起删，不能拿去确认别的勾法。
    let refused = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args([
            "maintain",
            "waiting",
            "delete",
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
    cli(&db, &["policy", "set", "--copies", "2"]);
    until("又有两份", &|| {
        get("/api/location/usage?name=d2&fresh=1").contains("\"replica_count\":2")
    });
    assert_eq!(post("/api/location/desired?name=d1&desired=offline").0, 200);
    cli(&db, &["policy", "set", "--durable", "只要一"]);
    let status = cli(&db, &["status"]);
    assert!(
        status.contains("2 份副本") && status.contains("等 d1 上线"),
        "{status}"
    );
    assert_eq!(post("/api/location/online?name=d1").0, 200);
    until("自动删掉", &|| {
        get("/api/location/usage?name=d2&fresh=1").contains("\"replica_count\":0")
    });

    // 要留的那份也坏了：别的副本读不出来，一份都不删，状态里、网页上都说得出来。
    cli(&db, &["policy", "set", "--copies", "2"]);
    until("第三次有两份", &|| {
        get("/api/location/usage?name=d2&fresh=1").contains("\"replica_count\":2")
    });
    cli(&db, &["fs", "set", "--check-valid-for", "0"]);
    for d in ["d1", "d2"] {
        for sub in std::fs::read_dir(dir.path().join(d).join("object")).unwrap() {
            for f in std::fs::read_dir(sub.unwrap().path()).unwrap() {
                std::fs::write(f.unwrap().path(), b"bad").unwrap();
            }
        }
    }
    cli(&db, &["policy", "set", "--durable", "只要一"]);
    let said =
        "2 个 object 的其他副本读不出来，多余的、到期的副本和等着删的旧文件先留着（读不出来的：";
    until("读不出来的说得出来", &|| {
        cli(&db, &["status"]).contains(said)
    });
    assert!(cli(&db, &["maintain", "waiting", "list"]).contains(said));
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
    let addr = web_address(&mut child);
    let _server = Server(child);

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
    cli(&db, &["location", "read-only", "d1"]);
    let (ok, out) = run(&["location", "benchmark", "d1"]);
    assert!(!ok && out.contains("只读"), "{out}");
    let (ok, out) = run(&["location", "benchmark", "d1", "--last"]);
    assert!(ok && out.contains("上次测速"), "{out}");
}

#[test]
fn a_location_tells_what_it_holds_and_takes_a_desired_state() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr, _) = serve_with_a_file(dir.path());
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
}

#[test]
fn a_location_is_added_enabled_renamed_drained_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = serve_one_location(dir.path());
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
    // 使用中的不能直接移除，要先排空。
    let (c, out) = http(&addr, "POST", "/api/location/remove?name=d2", &[X], b"");
    assert_eq!(c, 409, "{}", String::from_utf8_lossy(&out));
    assert_eq!(set("drained"), 200);
    // 空的、已排空的存储位置可以直接移除。
    let (c, out) = http(&addr, "POST", "/api/location/remove?name=d2", &[X], b"");
    assert_eq!(c, 200, "{}", String::from_utf8_lossy(&out));
    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    assert!(!String::from_utf8(loc).unwrap().contains("\"name\":\"d2\""));
}
