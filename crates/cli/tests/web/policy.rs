//! 放置设置：副本要求和默认策略的预览、保存、拒绝。

use super::*;

#[test]
fn placement_settings_are_previewed_saved_and_refused_when_wrong() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr, _) = serve_with_a_file(dir.path());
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
    // 全部改回内置默认要明说。
    let (c, out) = policy_change(&addr, "op=set_default_policy&action=save", "clear=1");
    assert_eq!(c, 200, "{out}");
}
