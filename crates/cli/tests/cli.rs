//! 端到端：用真实的命令行进程走一遍创建文件系统、添加存储位置、blob 读写。

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(db: &Path, args: &[&str], stdin: Option<&[u8]>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_filestore"));
    cmd.arg("--db")
        .arg(db)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().unwrap();
    if let Some(data) = stdin {
        child.stdin.take().unwrap().write_all(data).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn ok(db: &Path, args: &[&str], stdin: Option<&[u8]>) -> String {
    let out = run(db, args, stdin);
    assert!(
        out.status.success(),
        "{args:?} 失败：{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// 创建文件系统，并把整个文件系统的保留空间设成 0。测试的存储位置都在临时目录里，内置默认的
/// 保留空间比较的是那里真实的可用空间：不设成 0，测试过不过就取决于机器上还剩多少空间。
fn create_fs(db: &Path, args: &[&str]) -> String {
    let out = ok(db, &[&["fs", "create"], args].concat(), None);
    ok(db, &["fs", "set", "--reserve", "0"], None);
    out
}

#[test]
fn create_add_location_write_read_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();

    create_fs(&db, &["--tile-size", "1024"]);
    ok(
        &db,
        &[
            "location",
            "add",
            "--enable",
            "disk1",
            "--driver",
            "local-dir",
            "-c",
            &format!("path={}", disk.display()),
        ],
        None,
    );
    assert!(ok(&db, &["location", "list"], None).contains("disk1"));

    let id = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    let payload: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
    ok(
        &db,
        &["debug", "blob", "write", &id, "--offset", "10"],
        Some(&payload),
    );
    assert_eq!(
        ok(&db, &["debug", "blob", "length", &id], None).trim(),
        "3010"
    );

    // 另一个进程读到同样的内容。
    let out = run(
        &db,
        &[
            "debug", "blob", "read", &id, "--offset", "10", "--length", "3000",
        ],
        None,
    );
    assert!(out.status.success());
    assert_eq!(out.stdout, payload);

    // 截断、删除。
    ok(&db, &["debug", "blob", "truncate", &id, "100"], None);
    assert_eq!(
        ok(&db, &["debug", "blob", "length", &id], None).trim(),
        "100"
    );
    assert!(ok(&db, &["debug", "blob", "list"], None).contains(&id));
    ok(&db, &["debug", "blob", "delete", &id], None);
    assert!(!ok(&db, &["debug", "blob", "list"], None).contains(&id));
    let again = run(&db, &["debug", "blob", "length", &id], None);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("不存在"));
}

#[test]
fn clear_errors_for_common_mistakes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    // 没创建就使用。
    let out = run(&db, &["debug", "blob", "create"], None);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("fs create"));
    create_fs(&db, &[]);
    // 重复创建。
    assert!(!run(&db, &["fs", "create"], None).status.success());
    // 没起名字的可以之后再起、再改，首尾的空白不算。
    assert!(ok(&db, &["fs", "info"], None).contains("没有起名字"));
    assert_eq!(
        ok(&db, &["fs", "set", "--name", " 家庭库 "], None).trim(),
        "名称：家庭库"
    );
    assert!(ok(&db, &["fs", "info"], None).contains("名称：家庭库"));
    let named = dir.path().join("named.db");
    create_fs(&named, &["--name", "备份库"]);
    assert!(ok(&named, &["fs", "info"], None).contains("名称：备份库"));
    // 目录已有身份标记时拒绝添加。
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    let cfg = format!("path={}", disk.display());
    ok(
        &db,
        &[
            "location",
            "add",
            "--enable",
            "a",
            "--driver",
            "local-dir",
            "-c",
            &cfg,
        ],
        None,
    );
    let other = dir.path().join("other.db");
    create_fs(&other, &[]);
    let out = run(
        &other,
        &[
            "location",
            "add",
            "--enable",
            "b",
            "--driver",
            "local-dir",
            "-c",
            &cfg,
        ],
        None,
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("身份标记"));
    // 没有存储位置时写入失败，并且说明原因。
    let id = ok(&other, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    let out = run(&other, &["debug", "blob", "write", &id], Some(b"x"));
    assert!(!out.status.success());
}

fn count_objects(dir: &Path) -> usize {
    fn walk(p: &Path, n: &mut usize) {
        for e in std::fs::read_dir(p).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), n);
            } else {
                *n += 1;
            }
        }
    }
    let mut n = 0;
    walk(&dir.join("object"), &mut n);
    n
}

#[test]
fn fallback_storage_locations_make_up_min_copies_the_durable_requirement_cannot_reach() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disks: Vec<_> = (0..2)
        .map(|i| dir.path().join(format!("disk{i}")))
        .collect();
    create_fs(&db, &["--tile-size", "1024"]);
    for (i, d) in disks.iter().enumerate() {
        std::fs::create_dir(d).unwrap();
        let name = format!("d{i}");
        let path = format!("path={}", d.display());
        ok(
            &db,
            &[
                "location",
                "add",
                "--enable",
                &name,
                "--driver",
                "local-dir",
                "-c",
                &path,
            ],
            None,
        );
        ok(&db, &["location", "set", &name, "--tag", "spare=y"], None);
    }
    // 持久副本要求一份、保底两份：没有备用存储位置时写入失败，错误里说没有设置。
    let out = ok(&db, &["policy", "set", "--min-copies", "2"], None);
    assert!(
        out.contains("备用存储位置：不用") && out.contains("写入会失败"),
        "{out}"
    );
    let id = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    let failed = run(&db, &["debug", "blob", "write", &id], Some(b"hello"));
    assert!(!failed.status.success());
    let why = String::from_utf8_lossy(&failed.stderr);
    assert!(why.contains("没有设置备用存储位置"), "{why}");

    // 设了备用存储位置：保存时说明副本会一直留在那里；写入成功，两块盘上各一份。
    let out = ok(&db, &["policy", "set", "--fallback", "spare=y"], None);
    assert!(
        out.contains("备用存储位置：spare=y") && out.contains("一直留在备用存储位置上"),
        "{out}"
    );
    ok(&db, &["debug", "blob", "write", &id], Some(b"hello"));
    assert_eq!((count_objects(&disks[0]), count_objects(&disks[1])), (1, 1));
    assert_eq!(ok(&db, &["debug", "blob", "read", &id], None), "hello");
    // 存储位置的用量和维护状态里看得到备用副本。
    let usage: String = ["d0", "d1"]
        .iter()
        .map(|n| ok(&db, &["location", "show", n], None))
        .collect();
    assert!(usage.contains("备用副本 1 份（5 B）"), "{usage}");
    let status = ok(&db, &["status"], None);
    assert!(
        status.contains("1 个 object（5 B）有副本临时放在备用存储位置上"),
        "{status}"
    );
    // 写错的不保存；空串表示不用。
    assert!(
        !run(&db, &["policy", "set", "--fallback", "spare"], None)
            .status
            .success()
    );
    assert!(ok(&db, &["policy", "show"], None).contains("备用存储位置：spare=y"));
    let out = ok(&db, &["policy", "set", "--fallback", ""], None);
    assert!(out.contains("备用存储位置：不用"), "{out}");
    // 只改备用存储位置也先预览；--dry-run 不保存。
    let out = ok(
        &db,
        &["policy", "set", "--fallback", "spare=y", "--dry-run"],
        None,
    );
    assert!(
        out.contains("预览（没有保存）") && !out.contains("没有变化"),
        "{out}"
    );
    assert!(ok(&db, &["policy", "show"], None).contains("备用存储位置：不用"));
    // 和别的部分一起改时，提示按新的备用存储位置算。
    let out = ok(
        &db,
        &["policy", "set", "--copies", "2", "--fallback", "spare=typo"],
        None,
    );
    assert!(
        out.contains("备用存储位置 spare=typo 没有匹配任何存储位置"),
        "{out}"
    );
    assert!(out.contains("备用存储位置：spare=typo"), "{out}");
}

#[test]
fn storage_locations_are_named_with_a_parameter_and_followed_when_renamed_or_removed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    let disks: Vec<_> = (0..3)
        .map(|i| dir.path().join(format!("disk{i}")))
        .collect();
    for (i, d) in disks.iter().enumerate() {
        std::fs::create_dir(d).unwrap();
        let (name, path) = (format!("d{i}"), format!("path={}", d.display()));
        let add = [
            "location",
            "add",
            "--enable",
            &name,
            "--driver",
            "local-dir",
            "-c",
            &path,
        ];
        ok(&db, &add, None);
    }
    let fail = |args: &[&str]| -> String {
        let out = run(&db, args, None);
        assert!(!out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let add = ["policy", "requirement", "add", "两块", "--clause"];
    let with = |rest: &[&'static str]| [&add[..], rest].concat();
    // 不认识的名字、没有的条目、和条件混用、当成条件写：都拒绝，什么都不存。
    assert!(
        fail(&with(&["1", "--at", "1=dx"])).contains("没有名为 dx 的存储位置（现有：d0、d1、d2）")
    );
    assert!(fail(&with(&["1", "--at", "2=d0"])).contains("第 2 个条目不存在"));
    assert!(fail(&with(&["1", "--at", "d0"])).contains("条目的序号"));
    assert!(fail(&with(&["1:a=b", "--at", "1=d0"])).contains("只能用一种"));
    // 名字写在了要条件的地方：说该用哪个参数；不是名字的照原来的说。
    let why = fail(&with(&["1", "--clause", "all:d0"]));
    assert!(why.contains("点名存储位置用 --at 2=d0"), "{why}");
    let why = fail(&with(&["1:dx"]));
    assert!(
        why.contains("要写成 键=值") && !why.contains("--at"),
        "{why}"
    );
    for (arg, at) in [
        ("--fallback", "--fallback-at d1"),
        ("--read-cache", "--read-cache-at d1"),
        ("--write-cache", "--write-cache-at d1"),
    ] {
        let why = fail(&["policy", "set", arg, "d1"]);
        assert!(why.contains(at), "{arg}: {why}");
        assert!(!fail(&["policy", "set", arg, "dx"]).contains("-at"));
    }
    assert!(ok(&db, &["policy", "requirement", "list"], None).contains("还没有副本要求"));
    // 第 1 个条目点名两块，第 2 个照旧。
    let named = with(&["all", "--clause", "1:a=b", "--at", "1=d0", "--at", "1=d1"]);
    ok(&db, &named, None);
    let listed = || ok(&db, &["policy", "requirement", "list"], None);
    let first = listed();
    assert!(
        first.contains("d0") && first.contains("d1") && first.contains("；1 份，放在 a=b"),
        "{first}"
    );
    let set = ["policy", "requirement", "set", "两块"];
    fail(&[&set[..], &["--at", "1=d0"]].concat());
    ok(
        &db,
        &[
            &set[..],
            &["--clause", "all", "--at", "1=d0", "--at", "1=d1"],
        ]
        .concat(),
        None,
    );
    ok(&db, &["policy", "set", "--durable", "两块"], None);
    let id = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    ok(&db, &["debug", "blob", "write", &id], Some(b"hello"));
    let counts = || -> Vec<usize> { disks.iter().map(|d| count_objects(d)).collect() };
    assert_eq!(counts(), [1, 1, 0]);
    // 改名之后还是那一个：列出现在的名字，放的地方不变；原来的名字给了别的存储位置也一样。
    ok(&db, &["location", "rename", "d0", "新盘"], None);
    ok(&db, &["location", "rename", "d2", "d0"], None);
    let out = listed();
    assert!(out.contains("新盘") && !out.contains("d0"), "{out}");
    let id = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    ok(&db, &["debug", "blob", "write", &id], Some(b"again"));
    assert_eq!(counts(), [2, 2, 0]);
    // 点名了只读的：预览里说现在不会往那里放。
    ok(&db, &["location", "read-only", "d1"], None);
    let policy = ["policy", "set"];
    let out = ok(
        &db,
        &[&policy[..], &["--read-cache-at", "d1", "--dry-run"]].concat(),
        None,
    );
    assert!(out.contains("点名的存储位置 d1 现在只读"), "{out}");
    ok(&db, &["location", "enable", "d1"], None);
    // 缓存和备用存储位置各有自己的参数。
    fail(&[&policy[..], &["--fallback-at", "d0", "--fallback", "a=b"]].concat());
    fail(&[&policy[..], &["--fallback-at", "没有"]].concat());
    let caches = [
        "--write-cache-at",
        "d1",
        "--read-cache-at",
        "d0",
        "--fallback-at",
        "d0",
        "--fallback-at",
        "d1",
    ];
    let out = ok(&db, &[&policy[..], &caches].concat(), None);
    assert!(
        out.contains("读缓存 1 份，放在 d0，有效期")
            && out.contains("写缓存 1 份，放在 d1，有效期")
            && (out.contains("备用存储位置：d0、d1") || out.contains("备用存储位置：d1、d0")),
        "{out}"
    );
    let status = ok(&db, &["status"], None);
    assert!(status.contains("写缓存 1 份，放在 d1"), "{status}");

    // 被点名的不能普通移除，说出是哪些；usage 里也看得到。
    let usage = ok(&db, &["location", "show", "d1"], None);
    assert!(usage.contains("点名它的设置：副本要求 "), "{usage}");
    let drain = |name| {
        let args = ["location", "drain", name];
        ok(&db, &args, None)
    };
    let out = drain("d1");
    assert!(
        out.contains("点名它的设置：")
            && out.contains("副本要求 两块（默认策略 · 持久副本要求）")
            && out.contains("排空不会完成：用 policy requirement set"),
        "{out}"
    );
    let refused = fail(&["location", "remove", "d1"]);
    assert!(
        refused.contains("副本要求 两块（默认策略 · 持久副本要求）")
            && refused.contains("默认策略 · 写缓存")
            && refused.contains("备用存储位置")
            && refused.contains("policy requirement set（--clause 和 --at）改"),
        "{refused}"
    );
    // 强制移除之后显示“已移除的存储位置”，每个各一份的条目算未达成，别处的副本都在。
    let out = ok(&db, &["location", "remove", "d1", "--force", "--yes"], None);
    assert!(out.contains("还点名它的设置："), "{out}");
    assert!(listed().contains("已移除的存储位置"));
    let status = ok(&db, &["status"], None);
    assert!(
        status.contains("副本要求 两块（默认策略 · 持久副本要求）、")
            && status.contains("去掉或换掉"),
        "{status}"
    );
    let out = ok(&db, &["maintain", "reconcile"], None);
    assert!(out.contains("未达成 2"), "{out}");
    assert_eq!(count_objects(&disks[0]), 2);
    // 只改名字时可以先留着它；重新给条目时去掉。
    ok(&db, &[&set[..], &["--rename", "一块"]].concat(), None);
    assert!(listed().contains("已移除的存储位置"));
    let set = ["policy", "requirement", "set", "一块"];
    ok(
        &db,
        &[&set[..], &["--clause", "all", "--at", "1=新盘"]].concat(),
        None,
    );
    assert!(!listed().contains("一块：每个各一份，放在 已移除"));
    let out = ok(&db, &["maintain", "reconcile"], None);
    assert!(out.contains("未达成 0"), "{out}");
    // 只点名了这一个，排空它：副本搬不走，说出是哪个设置、怎样改。改了就搬走。
    // 这次排空不用备用存储位置，不然副本先放到那里。
    let no_fallback = ["location", "drain", "新盘"];
    ok(&db, &[&no_fallback[..], &["--no-fallback"]].concat(), None);
    ok(&db, &["maintain", "reconcile"], None);
    let usage = || ok(&db, &["location", "show", "新盘"], None);
    let out = usage();
    assert!(
        out.contains("别处放不下的副本 2 份（10 B）：点名它的设置（副本要求 一块（")
            && !out.contains("符合条件的存储位置不够"),
        "{out}"
    );
    let here = ["--at", "1=新盘", "--at", "1=d0"];
    ok(&db, &[&set[..], &["--clause", "1"], &here].concat(), None);
    ok(&db, &["maintain", "reconcile"], None);
    assert!(usage().contains("数据：0 份副本"));
}

#[test]
fn replicas_follow_the_policy_and_survive_losing_a_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disks: Vec<_> = (0..2)
        .map(|i| dir.path().join(format!("disk{i}")))
        .collect();
    create_fs(&db, &["--tile-size", "1024"]);
    for (i, d) in disks.iter().enumerate() {
        std::fs::create_dir(d).unwrap();
        ok(
            &db,
            &[
                "location",
                "add",
                "--enable",
                &format!("d{i}"),
                "--driver",
                "local-dir",
                "-c",
                &format!("path={}", d.display()),
            ],
            None,
        );
        ok(
            &db,
            &[
                "location",
                "set",
                &format!("d{i}"),
                "--tag",
                &format!("disk={i}"),
            ],
            None,
        );
    }
    assert!(ok(&db, &["location", "list"], None).contains("disk=1"));

    let status = ok(&db, &["location", "status"], None);
    assert!(
        status.contains("d0") && status.contains("d1") && status.contains("在线"),
        "{status}"
    );

    // 默认一份。
    let id = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    let payload: Vec<u8> = (0..2500u32).map(|i| (i % 253) as u8).collect();
    ok(&db, &["debug", "blob", "write", &id], Some(&payload));
    let before: usize = disks.iter().map(|d| count_objects(d)).sum();
    assert!(before >= 3);

    // 改成两份分散在不同的盘，调和后每块盘上都有全部 object。
    ok(
        &db,
        &["policy", "set", "--copies", "2", "--spread-by", "disk"],
        None,
    );
    let out = ok(&db, &["maintain", "reconcile"], None);
    assert!(out.contains("未达成 0"), "{out}");
    assert_eq!(count_objects(&disks[0]), before);
    assert_eq!(count_objects(&disks[1]), before);

    // 保底份数和写入时同时写几份持久副本：默认保底 1 份、按存储位置计、同时写全部。
    let out = ok(&db, &["policy", "show"], None);
    assert!(
        out.contains("保底份数：1 份，按存储位置计（内置默认）\n  读策略：读缓存 不用（内置默认）\n  写策略：同时写持久副本 全部"),
        "{out}"
    );
    for bad in [
        &["--min-copies", "0"][..],
        &["--min-copies", "all"],
        &["--count-by", "disk=1"],
        &["--concurrent-copies", "some"],
        // 没有写缓存时不能是 0 份：那样写入时什么都没写。
        &["--concurrent-copies", "0"],
    ] {
        let out = run(&db, &[&["policy", "set"], bad].concat(), None);
        assert!(!out.status.success(), "{bad:?}");
    }
    assert!(
        ok(&db, &["policy", "show"], None).contains("保底份数：1 份，按存储位置计（内置默认）\n  读策略：读缓存 不用（内置默认）\n  写策略：同时写持久副本 全部"),
        "出错的修改什么都不改"
    );
    // 保底 2 份、按盘计，同时只写 1 份：可以保存，并指出写入时要多写 1 份。
    let out = ok(
        &db,
        &[
            "policy",
            "set",
            "--min-copies",
            "2",
            "--count-by",
            "disk",
            "--concurrent-copies",
            "1",
        ],
        None,
    );
    assert!(
        out.contains("保底份数：2 份，按 disk 计")
            && out.contains("写策略：同时写持久副本 1 份；写缓存 不用"),
        "{out}"
    );
    assert!(
        out.contains("提示：") && out.contains("会多写 1 份持久副本"),
        "{out}"
    );
    // 写入回报时两块盘上都已经有了。
    let id2 = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    ok(&db, &["debug", "blob", "write", &id2], Some(&payload));
    assert_eq!(count_objects(&disks[0]), before * 2);
    assert_eq!(count_objects(&disks[1]), before * 2);
    // 保底 3 份而只有两块盘：保存时指出写入会失败，写入也确实失败，什么都不留下。
    let out = ok(&db, &["policy", "set", "--min-copies", "3"], None);
    assert!(
        out.contains("提示：") && out.contains("写入会失败"),
        "{out}"
    );
    let id3 = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    let failed = run(&db, &["debug", "blob", "write", &id3], Some(&payload));
    assert!(!failed.status.success());
    let why = String::from_utf8_lossy(&failed.stderr);
    assert!(
        why.contains("凑不够保底份数：要 3 份，只凑得出 2 份"),
        "{why}"
    );
    assert_eq!(ok(&db, &["debug", "blob", "read", &id3], None), "");
    let out = ok(
        &db,
        &[
            "policy",
            "set",
            "--min-copies",
            "1",
            "--count-by",
            "",
            "--concurrent-copies",
            "all",
        ],
        None,
    );
    assert!(!out.contains("提示："), "{out}");
    // 保底 1 份、同时写两份：写成一份就算完成，另一份在后台写。命令退出之前等它写完。
    let id4 = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    ok(&db, &["debug", "blob", "write", &id4], Some(&payload));
    assert_eq!(count_objects(&disks[0]), before * 3);
    assert_eq!(count_objects(&disks[1]), before * 3);
    let out = ok(&db, &["maintain", "reconcile"], None);
    assert!(out.contains("复制 0"), "{out}");

    // 把一块盘的 object 全部删掉（模拟盘坏了又换了块空的）：读取回退到另一块盘，内容正确。
    std::fs::remove_dir_all(disks[0].join("object")).unwrap();
    std::fs::create_dir(disks[0].join("object")).unwrap();
    let got = run(&db, &["debug", "blob", "read", &id], None);
    assert!(
        got.status.success(),
        "{}",
        String::from_utf8_lossy(&got.stderr)
    );
    assert_eq!(got.stdout, payload);

    // 元数据仍然记着这些副本，调和器不会发现它们丢了：发现物理文件丢失是检查工具的事。
    let out = ok(&db, &["maintain", "reconcile"], None);
    assert!(out.contains("复制 0"), "{out}");
}

/// 写入时只写写缓存（同时写 0 份持久副本）时，不能单独去掉写缓存：那样写入时什么都没写。
#[test]
fn the_write_cache_cannot_be_taken_away_while_nothing_else_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    let policy = |args: &[&str]| run(&db, &[&["policy", "set"], args].concat(), None);
    let set = policy(&["--write-cache", "tier=ssd", "--concurrent-copies", "0"]);
    assert!(set.status.success());
    let before = ok(&db, &["policy", "show"], None);
    assert!(before.contains("同时写持久副本 0 份"), "{before}");
    let out = policy(&["--write-cache", ""]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("写缓存"), "{said}");
    assert_eq!(ok(&db, &["policy", "show"], None), before);
    let both = policy(&["--write-cache", "", "--concurrent-copies", "all"]);
    assert!(both.status.success());
}

#[test]
fn files_and_directories_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "1024"]);
    ok(
        &db,
        &[
            "location",
            "add",
            "--enable",
            "d",
            "--driver",
            "local-dir",
            "-c",
            &format!("path={}", disk.display()),
        ],
        None,
    );
    ok(&db, &["file", "mkdir", "-p", "/docs/2026"], None);
    let payload: Vec<u8> = (0..5000u32).map(|i| (i % 249) as u8).collect();
    ok(
        &db,
        &["file", "put", "-", "/docs/2026/report.bin"],
        Some(&payload),
    );
    let got = run(&db, &["file", "cat", "/docs/2026/report.bin"], None);
    assert!(got.status.success());
    assert_eq!(got.stdout, payload);
    assert!(ok(&db, &["file", "ls", "/docs/2026"], None).contains("report.bin"));

    // 改名、硬链接、符号链接，跨进程保持。
    ok(
        &db,
        &["file", "mv", "/docs/2026/report.bin", "/docs/final.bin"],
        None,
    );
    ok(
        &db,
        &["file", "ln", "/docs/final.bin", "/docs/again.bin"],
        None,
    );
    ok(
        &db,
        &["file", "ln", "-s", "/docs/final.bin", "/docs/sym"],
        None,
    );
    let ls = ok(&db, &["file", "ls", "/docs"], None);
    assert!(ls.contains("sym -> /docs/final.bin"), "{ls}");
    assert!(
        ok(&db, &["file", "stat", "/docs/final.bin"], None).contains("  2 "),
        "两个名字，链接数 2"
    );
    ok(
        &db,
        &[
            "file",
            "xattr",
            "set",
            "/docs/final.bin",
            "user.tag",
            "keep",
        ],
        None,
    );
    assert_eq!(
        ok(
            &db,
            &["file", "xattr", "get", "/docs/final.bin", "user.tag"],
            None
        )
        .trim(),
        "keep"
    );

    // 删掉一个名字内容仍在；删光后 blob 被回收。
    ok(&db, &["file", "rm", "/docs/final.bin"], None);
    assert_eq!(
        run(&db, &["file", "cat", "/docs/again.bin"], None).stdout,
        payload
    );
    assert!(
        !run(&db, &["file", "rmdir", "/docs"], None).status.success(),
        "非空目录不能删"
    );
    ok(&db, &["file", "rm", "/docs/again.bin"], None);
    assert!(ok(&db, &["debug", "blob", "list"], None).trim().is_empty());
    let bad = run(&db, &["file", "cat", "/nope"], None);
    assert!(!bad.status.success());
}

#[test]
fn backup_and_restore_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "1024"]);
    ok(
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
        None,
    );
    ok(&db, &["file", "put", "-", "/a.txt"], Some(b"hello backup"));

    let bak = dir.path().join("fs.bak");
    let msg = ok(&db, &["metadata", "backup", bak.to_str().unwrap()], None);
    assert!(msg.contains("不含文件内容"), "{msg}");
    assert!(ok(&db, &["metadata", "check"], None).contains("完整"));
    assert_eq!(
        ok(&db, &["metadata", "path"], None).trim(),
        db.to_str().unwrap()
    );
    // 不覆盖已有的备份。
    assert!(
        !run(&db, &["metadata", "backup", bak.to_str().unwrap()], None)
            .status
            .success()
    );
    // 备份之后的改动不在备份里。
    ok(&db, &["file", "put", "-", "/b.txt"], Some(b"later"));

    let restored = dir.path().join("restored.db");
    ok(
        &restored,
        &["metadata", "restore", bak.to_str().unwrap()],
        None,
    );
    assert_eq!(
        ok(&restored, &["file", "cat", "/a.txt"], None),
        "hello backup"
    );
    assert!(
        !run(&restored, &["file", "cat", "/b.txt"], None)
            .status
            .success()
    );
    // 目标已存在时拒绝恢复；不是元数据库的文件拒绝恢复。
    assert!(
        !run(
            &restored,
            &["metadata", "restore", bak.to_str().unwrap()],
            None
        )
        .status
        .success()
    );
    let junk = dir.path().join("junk");
    std::fs::write(&junk, b"not a database at all, just text").unwrap();
    let other = dir.path().join("other.db");
    assert!(
        !run(
            &other,
            &["metadata", "restore", junk.to_str().unwrap()],
            None
        )
        .status
        .success()
    );
    assert!(!other.exists());
}

#[test]
fn a_drain_can_leave_out_fallback_locations_and_usage_says_what_it_waits_for() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    for n in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(n)).unwrap();
        let p = format!("path={}", dir.path().join(n).display());
        ok(
            &db,
            &[
                "location",
                "add",
                "--enable",
                n,
                "--driver",
                "local-dir",
                "-c",
                &p,
            ],
            None,
        );
    }
    ok(
        &db,
        &["policy", "set", "--copies", "2", "--min-copies", "2"],
        None,
    );
    ok(&db, &["file", "put", "-", "/a.txt"], Some(b"keep me"));
    // --no-fallback 只和排空一起用。
    assert!(
        !run(&db, &["location", "enable", "d1", "--no-fallback"], None)
            .status
            .success()
    );
    assert!(
        !run(&db, &["location", "set", "d1", "--no-fallback"], None)
            .status
            .success()
    );
    // 有一项写错时什么都不改：标签也不写。
    let args = ["location", "set", "d1", "--tag", "k=v", "--reserve", "多"];
    assert!(!run(&db, &args, None).status.success());
    let list = ok(&db, &["location", "list"], None);
    assert!(!list.contains("k=v"), "{list}");
    ok(&db, &["location", "drain", "d1", "--no-fallback"], None);
    ok(&db, &["maintain", "reconcile"], None);
    // 别处放不下第二份：那份留着，用量里说明排空在等什么。
    let usage = ok(&db, &["location", "show", "d1"], None);
    assert!(
        usage.contains("排空：不用备用存储位置；别处放不下的副本 1"),
        "{usage}"
    );
    // 不给 --no-fallback 再排空一次：可以用。
    ok(&db, &["location", "drain", "d1"], None);
    let usage = ok(&db, &["location", "show", "d1"], None);
    assert!(
        usage.contains("排空：可以用备用存储位置；别处放不下的副本 1"),
        "{usage}"
    );
    assert_eq!(ok(&db, &["file", "cat", "/a.txt"], None), "keep me");
}

/// 策略要的副本里有一份在没接上的盘上：排空等它，`location show` 说等哪个存储位置。
#[test]
fn a_drain_names_the_storage_location_it_waits_for() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    let disk = |i: usize| dir.path().join(format!("disk{i}"));
    for i in 0..3 {
        std::fs::create_dir(disk(i)).unwrap();
        let (name, path) = (format!("d{i}"), format!("path={}", disk(i).display()));
        let add = [
            "location",
            "add",
            "--enable",
            &name,
            "--driver",
            "local-dir",
        ];
        ok(&db, &[&add[..], &["-c", &path]].concat(), None);
    }
    ok(&db, &["policy", "set", "--copies", "2"], None);
    let id = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    ok(&db, &["debug", "blob", "write", &id], Some(b"hello"));
    let on: Vec<usize> = (0..3).filter(|i| count_objects(&disk(*i)) > 0).collect();
    let (from, away) = (format!("d{}", on[0]), format!("d{}", on[1]));
    let elsewhere = dir.path().join("away");
    std::fs::rename(disk(on[1]), &elsewhere).unwrap();
    let drain = ["location", "drain", &from];
    ok(&db, &drain, None);
    ok(&db, &["maintain", "reconcile"], None);
    let usage = || ok(&db, &["location", "show", &from], None);
    let out = usage();
    assert!(
        out.contains(&format!("等存储位置 {away} 上线的副本 1 份（5 B）"))
            && !out.contains("别处放不下的副本"),
        "{out}"
    );
    std::fs::rename(&elsewhere, disk(on[1])).unwrap();
    assert!(!usage().contains("上线的副本"));
    ok(&db, &["maintain", "reconcile"], None);
    assert!(usage().contains("数据：0 份副本"));
}

#[test]
fn an_added_location_takes_nothing_until_it_is_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    let add = |name: &str, flags: &[&str]| {
        let disk = dir.path().join(name);
        std::fs::create_dir(&disk).unwrap();
        let cfg = format!("path={}", disk.display());
        let mut args = vec!["location", "add", name, "--driver", "local-dir", "-c", &cfg];
        args.extend(flags);
        ok(&db, &args, None)
    };
    let said = add("a", &[]);
    assert!(said.contains("待启用") && said.contains("location enable a"));
    assert!(ok(&db, &["location", "list"], None).contains("待启用"));
    // 只有待启用的存储位置：写不进去，说出为什么。
    let out = run(&db, &["file", "put", "-", "/x"], Some(b"hello"));
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("a 还没有启用"), "{err}");
    let location = |name: &str, to: &str| run(&db, &["location", to, name], None);
    assert!(!location("a", "drain").status.success());
    assert!(location("a", "enable").status.success());
    ok(&db, &["file", "put", "-", "/x"], Some(b"hello"));
    assert!(!add("b", &["--enable"]).contains("待启用"));
    // 要三份、只启用了两个：待启用的不接收，启用之后调和才往那里补。
    add("c", &[]);
    ok(&db, &["policy", "set", "--copies", "3"], None);
    ok(&db, &["maintain", "reconcile"], None);
    let count = |name: &str| count_objects(&dir.path().join(name));
    assert_eq!((count("a"), count("b"), count("c")), (1, 1, 0));
    assert!(location("c", "enable").status.success());
    ok(&db, &["maintain", "reconcile"], None);
    assert_eq!(count("c"), 1);
    // 没启用过的直接就能移除。
    add("d", &[]);
    ok(&db, &["location", "remove", "d"], None);
}

#[test]
fn changes_to_a_location_are_previewed_first_and_a_dry_run_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    // 盘很小也能跑：不保留空间。
    ok(&db, &["fs", "set", "--reserve", "0"], None);
    for n in ["a", "b"] {
        let disk = dir.path().join(n);
        std::fs::create_dir(&disk).unwrap();
        let p = format!("path={}", disk.display());
        ok(
            &db,
            &["location", "add", n, "--driver", "local-dir", "-c", &p],
            None,
        );
    }
    let location = |args: &[&str]| ok(&db, &[&["location"], args].concat(), None);
    location(&["enable", "a"]);
    ok(&db, &["file", "mkdir", "/相册"], None);
    ok(&db, &["file", "put", "-", "/相册/一.jpg"], Some(b"hello"));

    // 要两份：启用 b 会从 a 复制一份过去。
    ok(&db, &["policy", "set", "--copies", "2"], None);
    let state = || ok(&db, &["location", "list"], None);
    let was = state();
    let p = location(&["enable", "b", "--dry-run"]);
    assert!(
        p.contains("预计复制 1 份副本（5 B）：a → b 1 份副本（5 B）"),
        "{p}"
    );
    assert_eq!(state(), was, "--dry-run 什么都不改");
    let done = location(&["enable", "b"]);
    let lines = |s: &str| {
        let indented = s.lines().filter(|l| l.starts_with("  "));
        indented.map(str::to_string).collect::<Vec<_>>()
    };
    assert_eq!(lines(&done), lines(&p), "真改之前说的一样");

    assert_ne!(state(), was);
    ok(&db, &["maintain", "reconcile"], None);

    // 排空：别处凑不满两份，搬不走，说出原因。
    let p = location(&["drain", "a", "--dry-run"]);
    assert!(
        p.contains("搬不走、留在这里 1 份副本") && p.contains("符合条件的存储位置不够"),
        "{p}"
    );
    assert!(p.contains("1 个文件会算作未达成"), "{p}");
    assert!(!p.contains("副本会少于"), "一份也没有少：{p}");
    // 强制移除：别处有好的副本时不丢；只剩这里的一份时列出文件。
    let remove = ["location", "remove", "a", "--force", "--dry-run"];
    let p = ok(&db, &remove, None);
    assert!(p.contains("没有数据只靠这里的副本"), "{p}");
    ok(&db, &["location", "remove", "b", "--force", "--yes"], None);
    let p = ok(&db, &remove, None);
    assert!(
        p.contains("移除后读不到") && p.contains("/相册/一.jpg"),
        "{p}"
    );
    assert!(state().contains("  a  "), "--dry-run 没有移除");
    // 不带 --yes 时一样只列出会丢什么，说怎样才移除。
    let q = ok(&db, &["location", "remove", "a", "--force"], None);
    assert!(
        q.starts_with(&p) && q.contains("没有移除 a") && q.contains("--yes"),
        "{q}"
    );
    assert!(state().contains("  a  "), "没有确认就没有移除");
    // 不引起复制的改动没有预览；待启用之外的核对和真改时一样。
    let out = run(&db, &["location", "offline", "a", "--dry-run"], None);
    assert!(!out.status.success());
    let out = run(
        &db,
        &["location", "set", "没有", "--clear-tags", "--dry-run"],
        None,
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("没有名为"));
    // 算不出会读不到多少时不移除。
    let sql = |sql: &str| {
        let meta = filestore_core::meta::Meta::open(&db).unwrap();
        meta.with(|c| Ok(c.execute_batch(sql)?)).unwrap();
    };
    sql(
        "INSERT INTO object(object_id, size, stored_size, checksum, codec, live_bytes) VALUES(x'01', 1, 1, zeroblob(32), 'none', 1)",
    );
    let out = run(&db, &["location", "remove", "a", "--force", "--yes"], None);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("没有移除 a：算不出"),
        "{out:?}"
    );
    assert!(state().contains("  a  "));
    sql("DELETE FROM object WHERE object_id=x'01'");
    // 放置设置读不懂也照样说清丢失什么，再移除。
    sql("UPDATE replica_requirement_clause SET selector='='");
    let p = ok(&db, &["location", "remove", "a", "--force", "--yes"], None);
    assert!(
        p.contains("移除后读不到")
            && p.contains("/相册/一.jpg")
            && p.contains("放置设置读不懂")
            && p.contains("有 1 个 object 在别处没有好的副本"),
        "{p}"
    );
    assert!(!state().contains("  a  "));
}

#[test]
fn draining_moves_data_off_a_location_and_removal_is_guarded() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
    }
    let add = |n: &str| {
        let p = format!("path={}", dir.path().join(n).display());
        ok(
            &db,
            &[
                "location",
                "add",
                "--enable",
                n,
                "--driver",
                "local-dir",
                "-c",
                &p,
            ],
            None,
        );
    };
    create_fs(&db, &["--tile-size", "1024"]);
    add("d1");
    ok(&db, &["file", "put", "-", "/a.txt"], Some(b"drain me"));
    add("d2");

    let usage = ok(&db, &["location", "show", "d1"], None);
    assert!(
        usage.contains("数据：1 份副本") && usage.contains("只有这一份的 object 1 个"),
        "{usage}"
    );
    // 还在使用中：拒绝移除。
    assert!(
        !run(&db, &["location", "remove", "d1"], None)
            .status
            .success()
    );

    ok(&db, &["location", "drain", "d1"], None);
    // 排空前这里的数据是唯一副本：仍然拒绝。
    let out = run(&db, &["location", "remove", "d1"], None);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("先排空"));

    ok(&db, &["maintain", "reconcile"], None);
    let usage = ok(&db, &["location", "show", "d1"], None);
    assert!(usage.contains("数据：0 份副本"), "{usage}");
    assert!(usage.contains("等待删除的文件 1"), "{usage}");
    // 副本已经搬走，但物理文件要等宽限期后回收：普通移除仍然拒绝。
    let out = run(&db, &["location", "remove", "d1"], None);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("等待删除"));
    // 强制移除不丢数据（副本在 d2 上）。
    let msg = ok(&db, &["location", "remove", "d1", "--force", "--yes"], None);
    assert!(!msg.contains("读不到"), "{msg}");
    assert_eq!(ok(&db, &["file", "cat", "/a.txt"], None), "drain me");
    let list = ok(&db, &["location", "list"], None);
    assert!(
        !list
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("d1")),
        "{list}"
    );
    assert!(list.contains("d2"));
}

#[test]
fn policy_is_shown_and_locations_can_be_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
        let p = format!("path={}", dir.path().join(d).display());
        if d == "d1" {
            create_fs(&db, &[]);
        }
        ok(
            &db,
            &[
                "location",
                "add",
                "--enable",
                d,
                "--driver",
                "local-dir",
                "-c",
                &p,
            ],
            None,
        );
    }
    assert!(ok(&db, &["policy", "show"], None).contains("持久副本要求：1 份，放在任意存储位置"));
    ok(&db, &["policy", "set", "--copies", "2"], None);
    assert!(ok(&db, &["policy", "show"], None).contains("持久副本要求：2 份，放在任意存储位置"));

    ok(&db, &["location", "rename", "d1", "ssd"], None);
    let list = ok(&db, &["location", "list"], None);
    assert!(list.contains("ssd") && !list.contains(" d1 "), "{list}");
    // 重名和不存在都拒绝。
    assert!(
        !run(&db, &["location", "rename", "ssd", "d2"], None)
            .status
            .success()
    );
    assert!(
        !run(&db, &["location", "rename", "nope", "x"], None)
            .status
            .success()
    );
}

#[test]
fn status_points_at_what_needs_doing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
    }
    create_fs(&db, &["--tile-size", "1024"]);
    let add = |n: &str| {
        let p = format!("path={}", dir.path().join(n).display());
        ok(
            &db,
            &[
                "location",
                "add",
                "--enable",
                n,
                "--driver",
                "local-dir",
                "-c",
                &p,
            ],
            None,
        );
    };
    add("d1");
    ok(&db, &["file", "put", "-", "/a.txt"], Some(b"status"));
    let s = ok(&db, &["status"], None);
    assert!(
        s.contains("1 个 object") && s.contains("没有待处理的事"),
        "{s}"
    );

    // 策略要两份，但只有一个存储位置：副本不足。
    ok(&db, &["policy", "set", "--copies", "2"], None);
    let s = ok(&db, &["status"], None);
    // 按现在的存储位置凑不满，调和补不齐，不叫人去跑它；加了第二个之后才是。
    assert!(
        s.contains("1 个 object（6 B）的副本不足：按现在的存储位置")
            && !s.contains("副本不足：运行 maintain reconcile"),
        "{s}"
    );
    add("d2");
    let s = ok(&db, &["status"], None);
    assert!(s.contains("副本不足：运行 maintain reconcile"), "{s}");
    // 只差启用：说出是哪一个，不叫人再加一个。
    let sql = |desired: &str| {
        let meta = filestore_core::meta::Meta::open(&db).unwrap();
        let sql = format!("UPDATE location SET desired='{desired}' WHERE name='d2'");
        meta.with(|c| Ok(c.execute_batch(&sql)?)).unwrap();
    };
    sql("pending");
    let s = ok(&db, &["status"], None);
    assert!(
        s.contains("补不齐：符合条件的存储位置 d2 还没有启用") && !s.contains("添加符合条件"),
        "{s}"
    );
    let s = ok(
        &db,
        &["policy", "set", "--min-copies", "2", "--dry-run"],
        None,
    );
    assert!(
        s.contains("写入会失败。符合条件的存储位置 d2 还没有启用"),
        "{s}"
    );
    sql("enabled");
    ok(&db, &["maintain", "reconcile"], None);
    let s = ok(&db, &["status"], None);
    assert!(s.contains("没有待处理的事"), "{s}");
}

/// 每个 object 按它自己文件的策略、看全部条目算，不是按默认策略第一个条目的份数。
#[test]
fn status_counts_short_objects_by_every_clause_and_binding() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    let fs = |args: &[&str]| ok(&db, args, None);
    for name in ["home", "away"] {
        let disk = dir.path().join(name);
        std::fs::create_dir(&disk).unwrap();
        let path = format!("path={}", disk.display());
        let add = ["--driver", "local-dir", "-c", &path];
        fs(&[&["location", "add", "--enable", name], &add[..]].concat());
        fs(&["location", "set", name, "--tag", &format!("at={name}")]);
        // 第一个文件只放在 home 上。
        if name == "home" {
            ok(&db, &["file", "put", "-", "/a"], Some(b"a"));
        }
    }
    let clauses = ["--clause", "1:at=home", "--clause", "1:at=away"];
    fs(&[&["policy", "requirement", "add", "两处"], &clauses[..]].concat());
    fs(&["policy", "set", "--durable", "两处"]);
    let s = fs(&["status"]);
    assert!(
        s.contains("1 个 object（1 B）的副本不足：运行 maintain reconcile"),
        "{s}"
    );
    fs(&["maintain", "reconcile"]);
    assert!(fs(&["status"]).contains("没有待处理的事"));

    // 绑定给它另设的持久副本要求凑不满：和默认策略凑不凑得满无关。
    fs(&["file", "tag", "set", "/a", "kind=x"]);
    fs(&["policy", "requirement", "add", "三份", "--clause", "3"]);
    fs(&["policy", "binding", "add", "kind=x", "--durable", "三份"]);
    ok(&db, &["file", "put", "-", "/b"], Some(b"b"));
    let s = fs(&["status"]);
    assert!(
        s.contains("1 个 object（1 B）的副本不足：按现在的存储位置") && s.contains("补不齐"),
        "{s}"
    );
}

/// 两个存储位置、要两份的文件系统，里面有一个文件。
fn two_copies(dir: &Path) -> std::path::PathBuf {
    let db = dir.join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    for n in ["d1", "d2"] {
        std::fs::create_dir(dir.join(n)).unwrap();
        let p = format!("path={}", dir.join(n).display());
        ok(
            &db,
            &[
                "location",
                "add",
                "--enable",
                n,
                "--driver",
                "local-dir",
                "-c",
                &p,
            ],
            None,
        );
    }
    ok(&db, &["policy", "set", "--copies", "2"], None);
    ok(&db, &["file", "mkdir", "/照片"], None);
    ok(&db, &["file", "put", "-", "/照片/a.jpg"], Some(&[7u8; 300]));
    db
}

#[test]
fn quarantined_replicas_are_listed_and_deleted_only_with_yes() {
    let dir = tempfile::tempdir().unwrap();
    let db = two_copies(dir.path());
    let fails = |args: &[&str]| {
        let out = run(&db, args, None);
        assert!(!out.status.success(), "{args:?} 不该成功");
        String::from_utf8_lossy(&out.stderr).to_string()
    };

    // 没有被隔离的副本。
    let s = ok(&db, &["maintain", "quarantine", "list"], None);
    assert!(s.contains("没有被隔离的副本"), "{s}");
    let s = ok(&db, &["maintain", "quarantine", "delete", "--all"], None);
    assert!(s.contains("没有被隔离的副本"), "{s}");
    let s = ok(&db, &["location", "show", "d1"], None);
    assert!(s.contains("被隔离的副本 0"), "{s}");

    // 要说清删哪些。
    fails(&["maintain", "quarantine", "delete"]);
    fails(&["maintain", "quarantine", "delete", "--location", "d1"]);
    let id = "0".repeat(32);
    fails(&["maintain", "quarantine", "delete", &id, "d1", "--all"]);
    assert!(fails(&["maintain", "quarantine", "delete", "xyz", "d1"]).contains("认不出"));
    assert!(fails(&["maintain", "quarantine", "delete", &id, "nope"]).contains("没有名为 nope"));
    assert!(
        fails(&["maintain", "quarantine", "delete", &id, "d1", "--yes"]).contains("没有 object")
    );
    assert!(
        fails(&[
            "maintain",
            "quarantine",
            "delete",
            "--all",
            "--location",
            "nope"
        ])
        .contains("没有名为 nope")
    );
}

#[test]
fn the_check_quarantines_the_bad_replica_and_the_cli_lists_and_deletes_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = two_copies(dir.path());
    // 把 d1 里那个 object 的文件改坏（文件只有一个 tile，只有一个 object）。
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

    let s = ok(&db, &["maintain", "quarantine", "list"], None);
    assert!(s.contains("没有被隔离的副本"), "{s}");
    // 检查做完就修复：隔离，文件留着；接着调和（只有两个存储位置，补不了）。
    let s = ok(&db, &["check"], None);
    assert!(s.contains("损坏 1") && s.contains("已隔离 1"), "{s}");
    assert!(s.contains("调和：") && s.contains("未达成 1"), "{s}");
    assert!(victim.exists());
    let s = ok(&db, &["status"], None);
    assert!(s.contains("1 份副本被隔离"), "{s}");
    let s = ok(&db, &["maintain", "quarantine", "list"], None);
    assert!(
        s.contains("被隔离的副本 1 份")
            && s.contains(&object)
            && s.contains("d1")
            && s.contains("/照片/a.jpg")
            && s.contains("删除后才能补")
            && s.contains("不到 1 分钟前隔离"),
        "{s}"
    );
    // 只有两个存储位置：调和补不了，被隔离的文件不动；检查也不再报告它。
    ok(&db, &["maintain", "reconcile"], None);
    assert_eq!(std::fs::read(victim).unwrap(), bytes);
    let s = ok(&db, &["check"], None);
    assert!(s.contains("损坏 0") && s.contains("已隔离 0"), "{s}");
    assert!(!s.contains("调和："), "没有改动副本，不调和：{s}");
    // 读取用好的那份。
    assert_eq!(
        ok(&db, &["file", "cat", "/照片/a.jpg"], None).into_bytes(),
        vec![7u8; 300]
    );

    // 不带 --yes 只说明，不删。
    let out = run(
        &db,
        &["maintain", "quarantine", "delete", &object, "d1"],
        None,
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--yes"));
    let s = ok(
        &db,
        &["maintain", "quarantine", "delete", &object, "d1", "--yes"],
        None,
    );
    assert!(s.contains("已删除 1 份") && s.contains("1 个文件"), "{s}");
    let s = ok(&db, &["maintain", "quarantine", "list"], None);
    assert!(s.contains("没有被隔离的副本"), "{s}");
}

/// 不带 --db 时用各平台的默认位置；只有创建命令会建出它。
#[cfg(target_os = "linux")]
#[test]
fn default_database_location_is_used_without_db() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .args(args)
            .env("HOME", home.path())
            .env_remove("XDG_DATA_HOME")
            .env_remove("FILESTORE_DB")
            .output()
            .unwrap()
    };
    let default = home.path().join(".local/share/filestore/fs.db");
    // 其他命令不会悄悄建出一个空文件系统。
    let out = run(&["fs", "info"]);
    assert!(!out.status.success());
    assert!(!default.exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("先用 fs create"));
    assert!(run(&["fs", "create"]).status.success());
    assert!(default.exists());
    assert!(run(&["fs", "info"]).status.success());
    // 已经存在就不再创建。
    assert!(!run(&["fs", "create"]).status.success());
}

#[test]
fn new_entries_use_the_owner_of_the_root_directory() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let created = create_fs(&db, &["--owner", "1234:5678"]);
    assert!(created.contains("已创建"), "{created}");
    assert!(ok(&db, &["fs", "info"], None).contains("根目录的 uid:gid：1234:5678"));
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    let cfg = format!("path={}", disk.display());
    ok(
        &db,
        &[
            "location",
            "add",
            "--enable",
            "d1",
            "--driver",
            "local-dir",
            "-c",
            &cfg,
        ],
        None,
    );
    ok(&db, &["file", "mkdir", "/d"], None);
    ok(&db, &["file", "put", "-", "/d/f"], Some(b"x"));
    for p in ["/", "/d", "/d/f"] {
        let st = ok(&db, &["file", "stat", p], None);
        assert!(st.contains(" 1234 ") && st.contains(" 5678 "), "{p}: {st}");
    }

    // 改根目录的：已有的不变，以后新建的用新的。只写用户时组不变。
    ok(&db, &["file", "chown", "77", "/"], None);
    ok(&db, &["file", "mkdir", "/new"], None);
    for (p, uid, gid) in [("/", 77, 5678), ("/d", 1234, 5678), ("/new", 77, 5678)] {
        let st = ok(&db, &["file", "stat", p], None);
        assert!(
            st.contains(&format!(" {uid} ")) && st.contains(&format!(" {gid} ")),
            "{p}: {st}"
        );
    }
    let bad = run(&db, &["file", "chown", "no-such-user-here", "/"], None);
    assert!(!bad.status.success());
}

#[test]
fn an_owner_given_as_only_a_uid_uses_it_for_the_group_too() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--owner", "42"]);
    assert!(ok(&db, &["fs", "info"], None).contains("根目录的 uid:gid：42:42"));
    let bad = run(
        &dir.path().join("other.db"),
        &["fs", "create", "--owner", "abc"],
        None,
    );
    assert!(!bad.status.success());
}

#[test]
fn a_paused_location_is_shown_and_resumed_from_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let db = two_copies(dir.path());
    for i in 0..11 {
        ok(
            &db,
            &["file", "put", "-", &format!("/照片/{i}.jpg")],
            Some(&[i as u8; 300]),
        );
    }
    let fails = |args: &[&str]| {
        let out = run(&db, args, None);
        assert!(!out.status.success(), "{args:?} 不该成功");
        String::from_utf8_lossy(&out.stderr).to_string()
    };
    let s = fails(&["maintain", "resume-repair", "d1"]);
    assert!(s.contains("d1 没有暂停自动修复"), "{s}");
    let s = fails(&["maintain", "resume-repair", "nope"]);
    assert!(s.contains("没有名为 nope 的存储位置"), "{s}");
    // d1 上 12 份都不见了：检查之后暂停，不隔离，也不调和。
    std::fs::remove_dir_all(dir.path().join("d1").join("object")).unwrap();
    let s = ok(&db, &["check"], None);
    assert!(
        s.contains("d1 一次丢失了大量副本，已暂停对它的自动修复")
            && s.contains("maintain resume-repair d1")
            && !s.contains("调和："),
        "{s}"
    );
    let s = ok(&db, &["task", "list"], None);
    assert!(
        s.contains("暂停了自动修复：d1") && s.contains("12 份副本丢失、0 份损坏"),
        "{s}"
    );
    // 概况里列成待处理的事。
    let s = ok(&db, &["status"], None);
    assert!(
        s.contains("d1 暂停了自动修复") && s.contains("maintain resume-repair d1"),
        "{s}"
    );
    let s = ok(&db, &["maintain", "resume-repair", "d1"], None);
    assert!(
        s.contains("继续修复 d1：处理 12 份暂缓修复的副本，隔离 12") && s.contains("调和："),
        "{s}"
    );
    let s = ok(&db, &["task", "list"], None);
    assert!(!s.contains("暂停了自动修复"), "{s}");
    assert!(!ok(&db, &["status"], None).contains("暂停了自动修复"));
    let s = ok(&db, &["maintain", "quarantine", "list"], None);
    assert!(s.contains("被隔离的副本 12 份"), "{s}");
}

#[test]
fn reserved_space_is_set_per_location_and_for_the_file_system_and_refuses_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    // 不用 create_fs：这里要看到没有设置时的内置默认。之后不在内置默认下写入，
    // 测试不取决于机器上还剩多少空间。
    ok(&db, &["fs", "create", "--tile-size", "1024"], None);
    ok(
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
        None,
    );
    // 都没设置：内置默认。
    assert!(ok(&db, &["fs", "info"], None).contains("保留空间：1 GiB（内置默认）"));
    assert!(ok(&db, &["location", "status"], None).contains("保留空间：1 GiB（内置默认）"));

    // 整个文件系统的设置：整个盘都保留，写不进去，错误说明是触到了保留空间。
    assert!(ok(&db, &["fs", "set", "--reserve", "100%"], None).contains("总空间的 100%"));
    let status = ok(&db, &["location", "status"], None);
    assert!(
        status.contains("整个文件系统的设置：总空间的 100%"),
        "{status}"
    );
    assert!(status.contains("触到保留空间"), "{status}");
    assert!(status.contains("--reserve 调低保留空间"), "{status}");
    let out = run(&db, &["file", "put", "-", "/a.txt"], Some(b"hello"));
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("存储位置 d1 触到保留空间"), "{err}");

    // 存储位置自己写 0：不保留，整体替换整个文件系统的设置。
    ok(&db, &["location", "set", "d1", "--reserve", "0"], None);
    assert!(
        ok(&db, &["location", "status"], None)
            .contains("保留空间：不保留（这个存储位置自己的设置）")
    );
    ok(&db, &["file", "put", "-", "/a.txt"], Some(b"hello"));
    assert_eq!(ok(&db, &["file", "cat", "/a.txt"], None), "hello");

    // 去掉自己的设置：又用整个文件系统的。
    ok(
        &db,
        &["location", "set", "d1", "--reserve", "default"],
        None,
    );
    assert!(
        !run(&db, &["file", "put", "-", "/b.txt"], Some(b"x"))
            .status
            .success()
    );
    // 整个文件系统写 0：不保留，写得进去。
    ok(&db, &["fs", "set", "--reserve", "0"], None);
    ok(&db, &["file", "put", "-", "/b.txt"], Some(b"x"));
    // 去掉整个文件系统的设置：用内置默认。
    assert!(ok(&db, &["fs", "set", "--reserve", "default"], None).contains("1 GiB（内置默认）"));

    // 写错了的不改任何东西。
    for bad in [
        &["fs", "set", "--reserve", "5 parsecs"][..],
        &["location", "set", "d1", "--reserve", "101%"],
    ] {
        let out = run(&db, bad, None);
        assert!(!out.status.success(), "{bad:?}");
    }
    assert!(ok(&db, &["location", "status"], None).contains("保留空间：1 GiB（内置默认）"));
}

#[test]
fn the_periodic_check_period_is_set_per_location_and_for_the_file_system() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "1024"]);
    ok(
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
        None,
    );
    assert!(ok(&db, &["fs", "info"], None).contains("定期检查：每 30 天（内置默认）"));
    assert!(ok(&db, &["location", "status"], None).contains("定期检查：每 30 天（内置默认）"));
    let out = ok(&db, &["fs", "set", "--check-every", "7d"], None);
    // 设置的地方说明开销和现在到期多少；不定期检查的说明后果。
    assert!(
        out.contains("每 7 天")
            && out.contains("d1：每 7 天（整个文件系统的设置），现在到期 ")
            && out.contains("一轮读的数据量等于到期副本的总大小")
            && !out.contains("坏了不会被发现"),
        "{out}"
    );
    assert!(
        ok(&db, &["location", "status"], None).contains("定期检查：每 7 天（整个文件系统的设置）")
    );
    // 存储位置自己的整体替换整个文件系统的。
    let out = ok(
        &db,
        &["location", "set", "d1", "--check-every", "off"],
        None,
    );
    assert!(
        out.contains("d1：不定期检查（这个存储位置自己的设置）")
            && out.contains("坏了不会被发现")
            && !out.contains("一轮读的数据量"),
        "{out}"
    );
    assert!(
        ok(&db, &["location", "status"], None)
            .contains("定期检查：不定期检查（这个存储位置自己的设置）")
    );
    ok(&db, &["fs", "set", "--check-every", "off"], None);
    ok(
        &db,
        &["location", "set", "d1", "--check-every", "36h"],
        None,
    );
    assert!(
        ok(&db, &["location", "status"], None)
            .contains("定期检查：每 36 小时（这个存储位置自己的设置）")
    );
    ok(
        &db,
        &["location", "set", "d1", "--check-every", "default"],
        None,
    );
    assert!(
        ok(&db, &["location", "status"], None)
            .contains("定期检查：不定期检查（整个文件系统的设置）")
    );
    assert!(ok(&db, &["fs", "set", "--check-every", "default"], None).contains("（内置默认）"));
    // 写错了的不改任何东西。
    for bad in [
        &["fs", "set", "--check-every", "30 minutes"][..],
        &["fs", "set", "--check-every", "12h"],
        &["location", "set", "d1", "--check-every", "0"],
        &["location", "set", "d1", "--auto-online", "yes"],
    ] {
        assert!(!run(&db, bad, None).status.success(), "{bad:?}");
    }
    let status = ok(&db, &["location", "status"], None);
    assert!(
        status.contains("定期检查：每 30 天（内置默认）  离线后自动上线：开"),
        "{status}"
    );
    let off = ok(
        &db,
        &["location", "set", "d1", "--auto-online", "off"],
        None,
    );
    assert!(off.contains("不自动上线，等用户上线"), "{off}");
    assert!(ok(&db, &["location", "status"], None).contains("离线后自动上线：关"));
}

#[test]
fn files_are_placed_by_their_tags_through_named_requirements_and_bindings() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    let disks: Vec<_> = ["hdd", "ssd"]
        .iter()
        .map(|tier| {
            let d = dir.path().join(tier);
            std::fs::create_dir(&d).unwrap();
            let path = format!("path={}", d.display());
            ok(
                &db,
                &[
                    "location",
                    "add",
                    "--enable",
                    tier,
                    "--driver",
                    "local-dir",
                    "-c",
                    &path,
                ],
                None,
            );
            ok(
                &db,
                &["location", "set", tier, "--tag", &format!("tier={tier}")],
                None,
            );
            d
        })
        .collect();
    ok(
        &db,
        &[
            "policy",
            "requirement",
            "add",
            "机械盘",
            "--clause",
            "1:tier=hdd",
        ],
        None,
    );
    ok(&db, &["policy", "set", "--durable", "机械盘"], None);
    ok(&db, &["file", "put", "-", "/hot"], Some(&[7u8; 3000]));
    ok(&db, &["file", "put", "-", "/cold"], Some(&[9u8; 3000]));
    let hot_objects = count_objects(&disks[0]) / 2;
    assert!(hot_objects >= 1 && count_objects(&disks[1]) == 0);

    ok(
        &db,
        &[
            "file",
            "tag",
            "set",
            "/hot",
            "类型=热",
            "--name",
            "整理脚本",
            "--note",
            "试一下",
        ],
        None,
    );
    let tags = ok(&db, &["file", "tag", "list", "/hot"], None);
    assert!(
        tags.starts_with("类型=热  （命令行，整理脚本，") && tags.contains("秒前，试一下"),
        "{tags}"
    );
    ok(
        &db,
        &[
            "policy",
            "requirement",
            "add",
            "固态盘",
            "--clause",
            "1:tier=ssd",
        ],
        None,
    );
    // 预览：只有带标签的文件换策略，从机械盘复制到固态盘，多出来的回收。
    let out = ok(
        &db,
        &[
            "policy",
            "binding",
            "add",
            "类型=热",
            "--durable",
            "固态盘",
            "--dry-run",
        ],
        None,
    );
    assert!(
        out.contains("预览（没有保存）")
            && out.contains("1 个文件的策略会变")
            && out.contains("hdd → ssd")
            && out.contains("预计移除"),
        "{out}"
    );
    assert!(ok(&db, &["policy", "binding", "list"], None).contains("还没有绑定"));
    ok(
        &db,
        &["policy", "binding", "add", "类型=热", "--durable", "固态盘"],
        None,
    );
    let out = ok(&db, &["policy", "binding", "list"], None);
    assert!(
        out.contains("第 1 条：类型=热，命中 1 个文件") && out.contains("持久副本要求：固态盘"),
        "{out}"
    );
    ok(&db, &["maintain", "reconcile"], None);
    assert_eq!(count_objects(&disks[1]), hot_objects);
    // 还在用的副本要求不能删。
    let refused = run(&db, &["policy", "requirement", "remove", "固态盘"], None);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("第 1 条 · 持久副本要求"));
    let out = ok(&db, &["policy", "requirement", "list"], None);
    assert!(
        out.contains("固态盘：1 份，放在 tier=ssd\n  被引用：第 1 条 · 持久副本要求"),
        "{out}"
    );
    // 去掉标签：回到默认策略。
    ok(&db, &["file", "tag", "remove", "/hot", "类型"], None);
    assert_eq!(ok(&db, &["file", "tag", "list", "/hot"], None), "");
    let out = ok(&db, &["maintain", "reconcile"], None);
    assert!(
        out.contains(&format!("复制 {hot_objects}，移除多余 {hot_objects}")),
        "{out}"
    );
    assert!(
        ok(&db, &["policy", "binding", "list"], None).contains("命中 0 个文件"),
        "{out}"
    );
}

#[test]
fn new_file_rules_tag_new_files_outlive_their_directory_and_apply_to_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "1024"]);
    ok(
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
        None,
    );
    ok(&db, &["file", "mkdir", "-p", "/录播/2024"], None);
    ok(&db, &["file", "put", "-", "/录播/2024/旧.ts"], Some(b"old"));
    let out = ok(
        &db,
        &[
            "file",
            "rule",
            "set",
            "/录播",
            "--line",
            ".ts, .FLV:类型=录像,用途=录制",
            "--line",
            ":重要度=高",
        ],
        None,
    );
    assert!(out.contains(".ts, .flv → 类型=录像, 用途=录制"), "{out}");
    // 写法不对的拒绝。
    let bad = run(
        &db,
        &["file", "rule", "set", "/录播", "--line", "tar.gz:a=b"],
        None,
    );
    assert!(!bad.status.success());
    // 写错了只说哪里错，不带“数据层错误”之类的前缀。
    let why = String::from_utf8_lossy(&bad.stderr);
    assert!(why.starts_with("错误：扩展名里不能有点"), "{why}");
    let bad = run(
        &db,
        &["file", "tag", "set", "/录播", "a=1", "--note", "两\n行"],
        None,
    );
    let why = String::from_utf8_lossy(&bad.stderr);
    assert!(why.starts_with("错误：a=1：来源的说明里不能有"), "{why}");
    ok(&db, &["file", "put", "-", "/录播/2024/新.ts"], Some(b"new"));
    let tags = ok(&db, &["file", "tag", "list", "/录播/2024/新.ts"], None);
    assert!(
        tags.contains("类型=录像  （规则 /录播，") && tags.contains("用途=录制"),
        "{tags}"
    );
    assert!(ok(&db, &["file", "tag", "list", "/录播/2024/旧.ts"], None).is_empty());
    let shown = ok(&db, &["file", "rule", "show", "/录播/2024"], None);
    assert!(shown.contains("上级目录 /录播 设了规则"), "{shown}");

    // 对放置的影响按存储位置真正的状态算：新标签命中的绑定点名了另一块盘。
    let second = dir.path().join("disk2");
    std::fs::create_dir(&second).unwrap();
    let config = format!("path={}", second.display());
    let add = [
        "location",
        "add",
        "--enable",
        "d2",
        "--driver",
        "local-dir",
        "-c",
        &config,
    ];
    ok(&db, &add, None);
    let req = ["policy", "requirement", "add", "录制盘", "--clause", "1"];
    ok(&db, &[&req[..], &["--at", "1=d2"]].concat(), None);
    let bind = [
        "policy",
        "binding",
        "add",
        "用途=录制",
        "--durable",
        "录制盘",
    ];
    ok(&db, &bind, None);
    let dry_run = || ok(&db, &["file", "rule", "apply", "/录播", "--dry-run"], None);
    let out = dry_run();
    assert!(
        out.contains("预计复制 3 B：d1 → d2 3 B") && !out.contains("离线"),
        "{out}"
    );
    let location = |to| ok(&db, &["location", to, "d2"], None);
    location("read-only");
    assert!(dry_run().contains("点名的存储位置 d2 现在只读"));
    location("enable");

    // 对已有文件应用：先只列出，再执行。
    let dry = ok(&db, &["file", "rule", "apply", "/录播", "--dry-run"], None);
    assert!(
        dry.contains("补上没有的标签（add）：1 个文件，执行")
            && dry.contains("2024/旧.ts  用途：无 → 录制；类型：无 → 录像")
            && dry.contains("对放置的影响"),
        "{dry}"
    );
    assert!(ok(&db, &["file", "tag", "list", "/录播/2024/旧.ts"], None).is_empty());
    let done = ok(&db, &["file", "rule", "apply", "/录播"], None);
    assert!(done.contains("改了 1 个文件的标签"), "{done}");
    assert!(ok(&db, &["file", "tag", "list", "/录播/2024/旧.ts"], None).contains("类型=录像"));
    assert!(ok(&db, &["file", "rule", "apply", "/录播"], None).contains("没有要改的"));

    // 目录删除：规则失效，列出来，可以重新设到别的目录上；标签留着。
    ok(&db, &["file", "mkdir", "/临时"], None);
    ok(
        &db,
        &["file", "rule", "set", "/临时", "--line", ":用途=临时"],
        None,
    );
    ok(&db, &["file", "rmdir", "/临时"], None);
    let ls = ok(&db, &["file", "rule", "list"], None);
    assert!(ls.contains("/临时  （编号 2，失效的规则：目录"), "{ls}");
    let when = &ls[ls.find("失效的规则：目录").unwrap()..];
    let when = &when[..when.find('）').unwrap()];
    assert!(
        when == "失效的规则：目录刚刚删除"
            || (when.ends_with("秒前删除") && when.contains("目录 ")),
        "{ls}"
    );
    let help = ok(&db, &["file", "rule", "apply", "--help"], None);
    assert!(
        help.contains("remove（去掉）、overwrite") && help.contains("。默认前三组"),
        "{help}"
    );
    ok(&db, &["file", "mkdir", "/临时"], None);
    ok(&db, &["file", "put", "-", "/临时/x"], Some(b"x"));
    assert!(ok(&db, &["file", "tag", "list", "/临时/x"], None).is_empty());
    ok(&db, &["file", "rule", "attach", "2", "/临时"], None);
    ok(&db, &["file", "put", "-", "/临时/y"], Some(b"y"));
    assert!(ok(&db, &["file", "tag", "list", "/临时/y"], None).contains("用途=临时"));
    // 删除规则：标签保留，来源显示规则已删除。
    let rm = ok(&db, &["file", "rule", "remove", "/录播"], None);
    assert!(rm.contains("2 个文件"), "{rm}");
    let tags = ok(&db, &["file", "tag", "list", "/录播/2024/新.ts"], None);
    assert!(tags.contains("规则已删除（原设在 /录播）"), "{tags}");
}

#[test]
fn bringing_a_location_online_checks_its_identity_marker() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    for name in ["d1", "d2"] {
        let disk = dir.path().join(name);
        std::fs::create_dir(&disk).unwrap();
        ok(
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
            None,
        );
    }
    let line = |name: &str| {
        ok(&db, &["location", "status"], None)
            .lines()
            .find(|l| l.starts_with(&format!("{name}  ")))
            .unwrap()
            .to_string()
    };
    assert!(ok(&db, &["location", "online", "d1"], None).contains("d1 已经在线"));
    // 下线的不接入；目录里换成了 d2 的标记：上线被拒绝，说明像是 d2，期望状态不变。
    ok(&db, &["location", "offline", "d1"], None);
    assert!(line("d1").contains("离线  下线"), "{}", line("d1"));
    let marker = dir.path().join("d1/.location");
    let own = std::fs::read(&marker).unwrap();
    std::fs::copy(dir.path().join("d2/.location"), &marker).unwrap();
    let out = run(&db, &["location", "online", "d1"], None);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("身份标记不符：接上的像是存储位置 d2"), "{err}");
    assert!(line("d1").contains("下线"), "{}", line("d1"));
    // 换回原来的标记：上线，恢复启用。
    std::fs::write(&marker, own).unwrap();
    let said = ok(&db, &["location", "online", "d1"], None);
    assert!(
        said.contains("d1 已上线") && said.contains("现在的期望状态是启用"),
        "{said}"
    );
    assert!(said.contains("location offline d1"), "{said}");
    assert!(line("d1").contains("在线  启用"), "{}", line("d1"));
    // 只读时下线：列表里说上线后回到只读，上线后果然是只读。
    ok(&db, &["location", "read-only", "d1"], None);
    ok(&db, &["location", "offline", "d1"], None);
    let list = ok(&db, &["location", "list"], None);
    assert!(
        list.contains("d1  local-dir  下线（之后回到只读）"),
        "{list}"
    );
    // 只改期望状态：提示它不会因此接入。
    let hint = ok(&db, &["location", "read-only", "d1"], None);
    assert!(hint.contains("location online d1"), "{hint}");
    ok(&db, &["location", "offline", "d1"], None);
    assert!(ok(&db, &["location", "online", "d1"], None).contains("期望状态是只读"));
    assert!(line("d1").contains("在线  只读"), "{}", line("d1"));
    // 只读时排空，再取消排空：回到只读。
    let out = run(&db, &["location", "cancel-drain", "d1"], None);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("没有在排空"));
    ok(&db, &["location", "drain", "d1"], None);
    assert!(
        ok(&db, &["location", "cancel-drain", "d1"], None).contains("已取消排空 d1，回到只读；")
    );
    assert!(line("d1").contains("在线  只读"), "{}", line("d1"));
}

/// 元数据库丢了：从存储位置里的快照恢复，文件读得回来；快照之后的改动不在。
#[test]
fn a_lost_metadata_database_is_recovered_from_snapshots_on_storage_locations() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disks: Vec<_> = ["d1", "d2", "d3"]
        .iter()
        .map(|n| {
            let p = dir.path().join(n);
            std::fs::create_dir(&p).unwrap();
            p
        })
        .collect();
    create_fs(&db, &["--tile-size", "1024", "--name", "家里"]);
    for (i, d) in disks.iter().enumerate() {
        ok(
            &db,
            &[
                "location",
                "add",
                "--enable",
                &format!("d{}", i + 1),
                "--driver",
                "local-dir",
                "-c",
                &format!("path={}", d.display()),
            ],
            None,
        );
    }
    // d3 只读：不放快照。
    ok(&db, &["location", "read-only", "d3"], None);
    let big: Vec<u8> = (0..5000u32).map(|i| (i % 253) as u8).collect();
    ok(&db, &["file", "mkdir", "/docs"], None);
    ok(&db, &["file", "put", "-", "/docs/a.bin"], Some(&big));
    ok(
        &db,
        &["file", "put", "-", "/b.txt"],
        Some(b"hello snapshot"),
    );
    let msg = ok(&db, &["metadata", "snapshot", "create"], None);
    assert!(msg.contains("放到了 2 个存储位置"), "{msg}");
    assert!(msg.contains("d3（只读）"), "{msg}");
    assert_eq!(
        std::fs::read_dir(disks[0].join("metadata"))
            .unwrap()
            .count(),
        1
    );
    assert!(!disks[2].join("metadata").exists());
    let listing = ok(&db, &["metadata", "snapshot", "list"], None);
    assert!(listing.contains("每 6 小时（内置默认）"), "{listing}");
    assert!(listing.contains("d1：1 份，最新的是第 1 份"), "{listing}");
    assert!(listing.contains("d3：没有"), "{listing}");
    // 只能是 --no-wait 交给常驻进程时才行。
    assert!(
        !run(&db, &["metadata", "snapshot", "create", "--no-wait"], None)
            .status
            .success()
    );
    // 快照之后的改动。
    ok(&db, &["file", "put", "-", "/later.txt"], Some(b"later"));

    // 元数据库连同 WAL 一起丢了。
    for suffix in ["", "-wal", "-shm"] {
        let mut p = db.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(p));
    }
    let from = |i: usize| disks[i].to_str().unwrap().to_string();
    let listed = ok(
        &db,
        &["metadata", "snapshot", "list", "--from", &from(0)],
        None,
    );
    assert!(listed.contains("1 份快照"), "{listed}");
    assert!(!db.exists(), "--list 不恢复");
    let out = ok(
        &db,
        &[
            "metadata",
            "snapshot",
            "restore",
            "--from",
            &from(0),
            "--from",
            &from(1),
            "--from",
            &from(2),
        ],
        None,
    );
    assert!(out.contains("恢复出的元数据库里记着 3 个存储位置"), "{out}");
    assert!(out.contains("d3：就是给出的"), "{out}");
    assert!(out.contains(" check）"), "{out}");
    assert_eq!(ok(&db, &["file", "cat", "/b.txt"], None), "hello snapshot");
    let back = run(&db, &["file", "cat", "/docs/a.bin"], None);
    assert!(back.status.success());
    assert_eq!(back.stdout, big);
    assert!(
        !run(&db, &["file", "cat", "/later.txt"], None)
            .status
            .success()
    );
    assert!(ok(&db, &["fs", "info"], None).contains("家里"));
    // 恢复出的元数据库照常能用：再做一份快照，存储位置上的旧快照还在。
    let msg = ok(&db, &["metadata", "snapshot", "create"], None);
    assert!(msg.contains("放到了 2 个存储位置"), "{msg}");
    assert_eq!(
        std::fs::read_dir(disks[0].join("metadata"))
            .unwrap()
            .count(),
        2
    );
    // 目标已经存在时不覆盖。
    let again = run(
        &db,
        &["metadata", "snapshot", "restore", "--from", &from(0)],
        None,
    );
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("已存在"));
}

#[test]
fn snapshot_settings_are_shown_and_changed_from_the_command_line() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    assert!(ok(&db, &["fs", "info"], None).contains("每 6 小时（内置默认）"));
    assert!(ok(&db, &["fs", "set", "--snapshot-every", "2d"], None).contains("每 2 天"));
    assert!(
        !run(&db, &["fs", "set", "--snapshot-every", "30m"], None)
            .status
            .success()
    );
    assert!(ok(&db, &["fs", "set", "--snapshot-every", "off"], None).contains("不定期做"));
    assert!(ok(&db, &["fs", "set", "--snapshot-every", "default"], None).contains("内置默认"));
    assert!(ok(&db, &["fs", "set", "--snapshot-keep", "3"], None).contains("最新的 3 份"));
    assert!(
        !run(&db, &["fs", "set", "--snapshot-keep", "0"], None)
            .status
            .success()
    );
    // 还没有存储位置：做不成，说明原因。
    let none = run(&db, &["metadata", "snapshot", "create"], None);
    assert!(!none.status.success());
    assert!(String::from_utf8_lossy(&none.stderr).contains("还没有存储位置"));
    // 不算做过一次；也不说“已经到期”，添加存储位置之前不会做。
    let shown = ok(&db, &["metadata", "snapshot", "list"], None);
    assert!(shown.contains("还没有做过"), "{shown}");
    assert!(shown.contains("还没有存储位置，添加之后才做"), "{shown}");
}

/// 新建两个存储位置 `d0`、`d1`（标签 disk=0、disk=1），返回各自的目录。
fn two_disks(db: &Path) -> Vec<std::path::PathBuf> {
    let root = db.parent().unwrap();
    (0..2)
        .map(|i| {
            let dir = root.join(format!("disk{i}"));
            std::fs::create_dir(&dir).unwrap();
            let (name, tag) = (format!("d{i}"), format!("disk={i}"));
            let path = format!("path={}", dir.display());
            let add = [
                "location",
                "add",
                "--enable",
                &name,
                "--driver",
                "local-dir",
            ];
            ok(db, &[&add[..], &["-c", &path]].concat(), None);
            ok(db, &["location", "set", &name, "--tag", &tag], None);
            dir
        })
        .collect()
}

/// 要留着的那份其实已经没了时，调低份数不删另一份；接着修复，之后还读得到。
#[test]
fn lowering_copies_reads_the_one_to_keep_before_removing_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &["--tile-size", "1024"]);
    let disks = two_disks(&db);
    ok(&db, &["policy", "set", "--copies", "2"], None);
    let id = ok(&db, &["debug", "blob", "create"], None)
        .trim()
        .to_string();
    ok(&db, &["debug", "blob", "write", &id], Some(b"only this"));
    assert_eq!([0, 1].map(|i| count_objects(&disks[i])), [1, 1]);

    // 只要 d0 上的；d0 上的文件被误删了。
    std::fs::remove_dir_all(disks[0].join("object")).unwrap();
    let add = [
        "policy",
        "requirement",
        "add",
        "留下",
        "--clause",
        "1:disk=0",
    ];
    ok(&db, &add, None);
    ok(&db, &["policy", "set", "--durable", "留下"], None);
    let out = ok(&db, &["maintain", "reconcile"], None);
    assert!(out.contains("移除多余 0"), "{out}");
    assert!(out.contains("删副本前核对时读到了有问题的副本"), "{out}");
    assert!(out.contains("已隔离 1"), "{out}");
    assert_eq!(ok(&db, &["debug", "blob", "read", &id], None), "only this");
    assert_eq!(count_objects(&disks[1]), 1);

    // 核对有效期：默认、改、改不了、改回去。
    let info = ok(&db, &["fs", "info"], None);
    assert!(info.contains("1 天（内置默认）"), "{info}");
    let set = |v: &str| ok(&db, &["fs", "set", "--check-valid-for", v], None);
    assert!(set("12h").contains("12 小时\n"));
    assert!(set("0").contains("每次都重读\n"));
    let out = run(&db, &["fs", "set", "--check-valid-for", "31d"], None);
    assert!(String::from_utf8_lossy(&out.stderr).contains("最长 30 天"));
    assert!(set("default").contains("内置默认"));
}

#[test]
fn compression_is_on_until_switched_off_and_what_it_saves_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("d");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
    let add = ["location", "add", "--enable", "d", "--driver", "local-dir"];
    ok(&db, &[&add[..], &["-c", &path]].concat(), None);

    let info = ok(&db, &["fs", "info"], None);
    assert!(info.contains("开（内置默认）"), "{info}");
    let set = |v: &str| ok(&db, &["fs", "set", "--compression", v], None);
    let text = "一行一行的文字压得动\n".repeat(1000);
    let write = || {
        let id = ok(&db, &["debug", "blob", "create"], None)
            .trim()
            .to_string();
        ok(&db, &["debug", "blob", "write", &id], Some(text.as_bytes()));
        assert_eq!(ok(&db, &["debug", "blob", "read", &id], None), text);
        id
    };
    let first = write();
    let usage = || {
        let meta = filestore_core::meta::Meta::open(&db).unwrap();
        let o = filestore_core::locations::occupancy(&meta, "d").unwrap();
        (o.replica_bytes as usize, o.content_bytes as usize)
    };
    let (stored, content) = usage();
    assert!(stored < 2000 && content == text.len(), "{stored} {content}");
    assert!(set("off").contains("关。"));
    let second = write();
    let (after, content) = usage();
    assert_eq!((after - stored, content), (text.len(), 2 * text.len()));
    // 关着也读得出原来压缩的。
    assert_eq!(ok(&db, &["debug", "blob", "read", &first], None), text);
    assert!(ok(&db, &["check"], None).contains("损坏 0"));
    assert!(set("on").contains("开。"));
    let out = ok(&db, &["maintain", "compact"], None);
    assert!(out.contains("1 个没有压缩的一天之内改过"), "{out}");
    let meta = filestore_core::meta::Meta::open(&db).unwrap();
    let old = "UPDATE tile_state SET last_write=0";
    meta.with(|c| Ok(c.execute_batch(old)?)).unwrap();
    drop(meta);
    let out = ok(&db, &["maintain", "compact"], None);
    let told = "压缩了 1 个原来没有压缩的 object，每份副本省下";
    assert!(out.contains(told), "{out}");
    let (after, content) = usage();
    assert!(after < 4000 && content == 2 * text.len(), "{after}");
    assert_eq!(ok(&db, &["debug", "blob", "read", &second], None), text);
    assert!(
        !run(&db, &["fs", "set", "--compression", "maybe"], None)
            .status
            .success()
    );
    assert!(set("default").contains("内置默认"));
}

/// 元数据库里有全部文件名：新建的、备份和恢复出来的都只有属主能读写；已经有的不改权限，只提醒。
#[cfg(unix)]
#[test]
fn a_new_metadata_database_and_its_copies_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let at = |n: &str| dir.path().join(n);
    let chmod = |p: &Path, m| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    };
    let private = |p: &Path| {
        let mode = std::fs::metadata(p).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o600, "{}", p.display());
    };
    chmod(dir.path(), 0o755);
    let (db, disk, backup) = (at("fs.db"), at("disk"), at("backup.db"));
    std::fs::create_dir(&disk).unwrap();
    ok(&db, &["fs", "create"], None);
    ok(&db, &["fs", "set", "--reserve", "0"], None);
    let path = format!("path={}", disk.display());
    let add = ["location", "add", "--enable", "d1", "--driver", "local-dir"];
    ok(&db, &[&add[..], &["-c", &path]].concat(), None);
    private(&db);
    {
        // 开着、写过时才有 WAL 和共享内存。
        let meta = filestore_core::meta::Meta::open(&db).unwrap();
        meta.set_fs_name("n").unwrap();
        private(&at("fs.db-wal"));
        private(&at("fs.db-shm"));
    }
    ok(&db, &["metadata", "backup", backup.to_str().unwrap()], None);
    private(&backup);
    ok(&db, &["metadata", "snapshot", "create"], None);
    let find = Command::new("find")
        .arg(&disk)
        .args(["-path", "*metadata/fs-*", "-type", "f"])
        .output()
        .unwrap();
    let found = String::from_utf8(find.stdout).unwrap();
    assert!(found.lines().count() > 0);
    found.lines().for_each(|l| private(Path::new(l)));

    // 从别人能读的备份和从快照恢复出来的也一样。
    chmod(&backup, 0o644);
    let (restored, recovered) = (at("restored.db"), at("recovered.db"));
    let from = backup.to_str().unwrap();
    ok(&restored, &["metadata", "restore", from], None);
    private(&restored);
    let from = disk.to_str().unwrap();
    ok(
        &recovered,
        &["metadata", "snapshot", "restore", "--from", from],
        None,
    );
    private(&recovered);

    let warned = || {
        let said = ok(&db, &["status"], None);
        said.contains("别的用户能读元数据库")
    };
    assert!(!warned());
    chmod(&db, 0o644);
    assert!(warned());
    let mode = std::fs::metadata(&db).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o644, "已经有的不改");
    chmod(dir.path(), 0o700);
    assert!(!warned(), "目录进不去就读不到");
}

/// 没有常驻进程时测速：直接做，做完存储位置里不留东西；`--last` 看上次的；普通目录也能测。
#[test]
fn a_location_is_benchmarked_without_a_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    ok(&db, &["fs", "create"], None);
    ok(&db, &["fs", "set", "--reserve", "0"], None);
    let path = format!("path={}", disk.display());
    ok(
        &db,
        &[
            "location",
            "add",
            "d1",
            "--driver",
            "local-dir",
            "-c",
            &path,
        ],
        None,
    );
    let tiny = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .env("FILESTORE_SPEED_TEST_TINY", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&o.stdout) + String::from_utf8_lossy(&o.stderr);
        (o.status.success(), text.into_owned())
    };
    let last = ["location", "benchmark", "d1", "--last"];
    assert!(ok(&db, &last, None).contains("还没有测过速"));
    // 还没启用的也能测。
    let (good, out) = tiny(&["location", "benchmark", "d1"]);
    assert!(good, "{out}");
    for line in ["大文件：写入", "小文件（4 KiB）：每秒写入", "看起来："] {
        assert!(out.contains(line), "{out}");
    }
    assert!(ok(&db, &last, None).contains("看起来："));
    let mut objects = std::fs::read_dir(disk.join("object")).unwrap();
    assert!(objects.all(|d| std::fs::read_dir(d.unwrap().path()).unwrap().count() == 0));
    assert!(!tiny(&["location", "benchmark", "d1", "--no-wait"]).0);
    assert!(!tiny(&["location", "benchmark", "nope"]).0);

    // 没有启用的存储位置时，文件系统写不进去：说明原因，临时目录删掉。
    let (good, out) = tiny(&["file", "benchmark", "/"]);
    assert!(!good && out.contains("没有测成"), "{out}");
    assert_eq!(ok(&db, &["file", "ls", "/"], None), "");

    let plain = dir.path().join("plain");
    std::fs::create_dir(&plain).unwrap();
    let (good, out) = tiny(&["file", "benchmark", "--mounted", plain.to_str().unwrap()]);
    assert!(good && out.contains("经过操作系统"), "{out}");
    assert_eq!(std::fs::read_dir(&plain).unwrap().count(), 0);
}
