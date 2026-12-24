//! 端到端：启动 `serve`，用原始 HTTP 请求走一遍网页界面的接口。

mod checks;
#[path = "../common/mod.rs"]
mod common;
mod files;
mod locations;
mod metadata;
mod policy;
mod service;
mod tags_and_rules;
mod tasks;

use common::{Server, X, cli, create_fs, http, serve, web_address};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};

/// 没有什么会读不到时，强制移除的预览给的 `confirm`。
const NO_LOSS: &str = "00000000000000000000000000000000";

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
    cli(&db, &["policy", "set", "--copies", "2"]);
    serve(&db, extra)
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

/// 起一个只有一个存储位置 `d1`（目录是 `disk`）的文件系统的 `serve`，返回它和网页地址。
fn serve_one_location(dir: &Path) -> (Server, String) {
    let db = dir.join("fs.db");
    let disk = dir.join("disk");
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
    serve(&db, &[])
}

/// 同 [`serve_one_location`]，并且上传了 `/docs/中 x.bin`；另外返回它的内容。
fn serve_with_a_file(dir: &Path) -> (Server, String, Vec<u8>) {
    let (server, addr) = serve_one_location(dir);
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
    (server, addr, payload)
}
