#![cfg(target_os = "linux")] // 真实挂载测试只在 Linux 上跑；macOS 的 macFUSE 需要手动批准内核扩展。
//! 真实挂载：需要 /dev/fuse 和 fusermount3，没有就跳过。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn fuse_available() -> bool {
    Path::new("/dev/fuse").exists()
        && Command::new("fusermount3")
            .arg("-V")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

fn cli(db: &Path, args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}：{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 创建文件系统，并把整个文件系统的保留空间设成 0。测试的存储位置都在临时目录里，内置默认的
/// 保留空间比较的是那里真实的可用空间：不设成 0，测试过不过就取决于机器上还剩多少空间。
fn create_fs(db: &Path, args: &[&str]) {
    cli(db, &[&["fs", "create"], args].concat());
    cli(db, &["fs", "reserve", "0"]);
}

/// 前台运行一个 mount，等它挂上。没挂上时把它的输出打出来。
fn mount(db: &Path, mnt: &Path) -> Stop {
    let mut child = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(db)
            .arg("mount")
            .arg(mnt)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    while !is_mounted(mnt) {
        let exited = child.0.try_wait().unwrap();
        if exited.is_some() || start.elapsed() > Duration::from_secs(60) {
            let mut stderr = child.0.stderr.take().unwrap();
            drop(child);
            let mut text = String::new();
            std::io::Read::read_to_string(&mut stderr, &mut text).unwrap();
            panic!("没有挂上（{exited:?}，{:?}）：{text}", start.elapsed());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child
}

fn is_mounted(mnt: &Path) -> bool {
    // 路径里的空格在挂载表里写成 `\040`。
    let mnt = mnt.to_str().unwrap().replace(' ', "\\040");
    std::fs::read_to_string("/proc/self/mountinfo")
        .map(|s| {
            // 有权限直接挂载时（以 root 运行）类型只写 `fuse`。
            s.lines().any(|l| {
                l.contains(&mnt)
                    && (l.contains("fuse.filestore") || l.contains(" - fuse filestore "))
            })
        })
        .unwrap_or(false)
}

/// 像用户在终端里那样直接卸载，不经过常驻进程。
/// 同一个进程里并行的测试刚启动、还没运行起来的子进程，会短暂拿着这里刚关掉的文件，挂载点就显得正被
/// 使用：过一会儿再试。
fn unmount_from_outside(mnt: &Path) {
    wait_until("从外面卸载", || {
        let st = Command::new("fusermount3").arg("-u").arg(mnt).status();
        st.unwrap().success()
    });
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "等不到：{what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 前台的 mount：用户在外面把它卸载了，它自己退出。
fn unmount(mnt: &Path, mut child: Stop) {
    unmount_from_outside(mnt);
    wait_until("挂载进程退出", || {
        child.0.try_wait().unwrap().is_some()
    });
    let status = child.0.wait().unwrap();
    assert!(status.success(), "挂载进程应正常退出");
}

/// 常驻进程写到标准错误的内容，收着；测试失败时打印出来（见 [`ShowOnPanic`]），好看出常驻进程
/// 那一侧出了什么事：转发的命令失败时，命令行那一侧只看得到它转回来的那句话。
#[derive(Clone, Default)]
struct ServeLog(std::sync::Arc<std::sync::Mutex<String>>);

impl ServeLog {
    fn push(&self, line: &str) {
        let mut s = self.0.lock().unwrap();
        s.push_str(line);
        if !line.ends_with('\n') {
            s.push('\n');
        }
    }

    /// 在别的线程里把剩下的读完，都收着。
    fn drain(&self, lines: impl std::io::BufRead + Send + 'static) {
        let log = self.clone();
        std::thread::spawn(move || {
            for l in lines.lines() {
                match l {
                    Ok(l) => log.push(&l),
                    Err(_) => break,
                }
            }
        });
    }
}

/// 测试失败（线程在异常退出）时打印收着的常驻进程的输出。要在常驻进程的 [`Stop`] 之前声明：
/// 后声明的先丢掉，常驻进程先退出，输出就是完整的。
struct ShowOnPanic(ServeLog);
impl Drop for ShowOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("常驻进程的输出：\n{}", self.0.0.lock().unwrap());
        }
    }
}

/// 测试中途失败时也要让常驻进程退出（它会先卸载），否则挂载会一直留着。
struct Stop(Child);
impl Drop for Stop {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
        let _ = Command::new("kill")
            .args(["-INT", &self.0.id().to_string()])
            .status();
        let start = Instant::now();
        while self.0.try_wait().ok().flatten().is_none() {
            if start.elapsed() > Duration::from_secs(10) {
                let _ = self.0.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn a_mounted_filesystem_behaves_like_one_and_keeps_data_across_remounts() {
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let mnt = dir.path().join("mnt");
    std::fs::create_dir(&mnt).unwrap();
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
    }
    create_fs(&db, &["--tile-size", "1048576"]);
    for d in ["d1", "d2"] {
        let path = format!("path={}", dir.path().join(d).display());
        cli(
            &db,
            &[
                "location",
                "add",
                "--enable",
                d,
                "--driver",
                "local-dir",
                "-c",
                &path,
            ],
        );
    }
    cli(&db, &["fs", "policy", "--copies", "2"]);

    let child = mount(&db, &mnt);
    let payload: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::create_dir_all(mnt.join("a/b")).unwrap();
    std::fs::write(mnt.join("a/b/big"), &payload).unwrap();
    std::fs::write(mnt.join("a/small"), b"hello").unwrap();
    std::fs::hard_link(mnt.join("a/small"), mnt.join("a/hard")).unwrap();
    std::os::unix::fs::symlink("small", mnt.join("a/sym")).unwrap();
    std::fs::rename(mnt.join("a/small"), mnt.join("a/b/moved")).unwrap();
    assert_eq!(std::fs::read(mnt.join("a/b/big")).unwrap(), payload);
    assert_eq!(std::fs::read(mnt.join("a/hard")).unwrap(), b"hello");
    assert_eq!(
        std::fs::read_link(mnt.join("a/sym")).unwrap().to_str(),
        Some("small")
    );
    let mut names: Vec<_> = std::fs::read_dir(mnt.join("a"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["b", "hard", "sym"]);
    // 删除仍被打开的文件：数据保持到关闭。
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(mnt.join("a/b/big")).unwrap();
        std::fs::remove_file(mnt.join("a/b/big")).unwrap();
        f.seek(SeekFrom::Start(2_999_990)).unwrap();
        let mut tail = vec![0u8; 10];
        f.read_exact(&mut tail).unwrap();
        assert_eq!(tail, payload[2_999_990..]);
    }
    assert!(!mnt.join("a/b/big").exists());
    unmount(&mnt, child);
    // 停止时元数据库收尾成单独一个文件。
    for f in ["fs.db-wal", "fs.db-shm"] {
        assert!(!dir.path().join(f).exists(), "留下了 {f}");
    }

    // 重新挂载：内容还在；两块盘各有一份。
    let child = mount(&db, &mnt);
    assert_eq!(std::fs::read(mnt.join("a/b/moved")).unwrap(), b"hello");
    assert_eq!(std::fs::read(mnt.join("a/hard")).unwrap(), b"hello");
    unmount(&mnt, child);
    let count = |d: &str| {
        let mut n = 0;
        let mut stack = vec![dir.path().join(d).join("object")];
        while let Some(p) = stack.pop() {
            for e in std::fs::read_dir(p).unwrap() {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    n += 1;
                }
            }
        }
        n
    };
    assert_eq!(count("d1"), count("d2"));
    assert!(count("d1") >= 1);

    // 压得动的压着存，关掉之后写的不压；换了设置再挂载，两个都读得出来。
    let stored = || -> u64 {
        let mut stack = vec![dir.path().join("d1/object")];
        let mut n = 0;
        while let Some(p) = stack.pop() {
            for e in std::fs::read_dir(p).unwrap() {
                let m = e.as_ref().unwrap().metadata().unwrap();
                if m.is_dir() {
                    stack.push(e.unwrap().path());
                } else {
                    n += m.len();
                }
            }
        }
        n
    };
    let before = stored();
    let child = mount(&db, &mnt);
    std::fs::write(mnt.join("packed"), &payload).unwrap();
    unmount(&mnt, child);
    let packed = stored() - before;
    assert!(packed > 0 && packed < 100_000, "{packed}");
    cli(&db, &["fs", "compression", "off"]);
    let child = mount(&db, &mnt);
    std::fs::write(mnt.join("plain"), &payload).unwrap();
    assert_eq!(std::fs::read(mnt.join("packed")).unwrap(), payload);
    unmount(&mnt, child);
    assert!(stored() - before - packed >= payload.len() as u64);
    cli(&db, &["fs", "compression", "--builtin"]);
    let child = mount(&db, &mnt);
    for f in ["packed", "plain"] {
        assert_eq!(std::fs::read(mnt.join(f)).unwrap(), payload);
    }
    unmount(&mnt, child);
}

fn cstr(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).unwrap()
}

/// 读扩展属性：`size` 是给的缓冲区大小（0 是只问长度）。返回读到的内容或 errno。
fn getxattr(path: &Path, name: &str, size: usize) -> Result<Vec<u8>, i32> {
    let mut buf = vec![0u8; size];
    let p = cstr(path.to_str().unwrap());
    let n = unsafe {
        libc::getxattr(
            p.as_ptr(),
            cstr(name).as_ptr(),
            buf.as_mut_ptr().cast(),
            size,
        )
    };
    if n < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap());
    }
    buf.truncate(if size == 0 { 0 } else { n as usize });
    if size == 0 {
        return Ok(vec![0; n as usize]);
    }
    Ok(buf)
}

fn setxattr(path: &Path, name: &str, value: &[u8], flags: i32) -> Result<(), i32> {
    let p = cstr(path.to_str().unwrap());
    let r = unsafe {
        libc::setxattr(
            p.as_ptr(),
            cstr(name).as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            flags,
        )
    };
    if r < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap());
    }
    Ok(())
}

fn listxattr(path: &Path) -> Vec<String> {
    let p = cstr(path.to_str().unwrap());
    let mut buf = vec![0u8; 4096];
    let n = unsafe { libc::listxattr(p.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    assert!(n >= 0);
    buf.truncate(n as usize);
    buf.split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8(s.to_vec()).unwrap())
        .collect()
}

#[test]
fn file_tags_are_read_and_written_as_extended_attributes_on_a_mount() {
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let mnt = dir.path().join("mnt");
    std::fs::create_dir(&mnt).unwrap();
    create_fs(&db, &[]);
    // 没有存储位置的话写下的内容没处放，停止时算丢失、退出码不是 0。
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    let path = format!("path={}", disk.display());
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
            &path,
        ],
    );
    let child = mount(&db, &mnt);
    let f = mnt.join("f");
    std::fs::write(&f, b"hello").unwrap();
    let tag = "user.filestore.tag.类型";
    setxattr(&f, tag, "照片".as_bytes(), libc::XATTR_CREATE).unwrap();
    assert_eq!(
        setxattr(&f, tag, b"x", libc::XATTR_CREATE),
        Err(libc::EEXIST)
    );
    assert_eq!(
        setxattr(&f, "user.filestore.tag.别的", b"x", libc::XATTR_REPLACE),
        Err(libc::ENODATA)
    );
    // 写法不对的值和键不收。
    assert_eq!(setxattr(&f, tag, b"a,b", 0), Err(libc::EINVAL));
    assert_eq!(setxattr(&f, tag, b"\xff", 0), Err(libc::EINVAL));
    assert_eq!(
        setxattr(&f, "user.filestore.tag.a=b", b"x", 0),
        Err(libc::EINVAL)
    );
    setxattr(&f, "user.other", b"1", 0).unwrap();
    assert_eq!(getxattr(&f, tag, 64).unwrap(), "照片".as_bytes());
    assert_eq!(getxattr(&f, tag, 0).unwrap().len(), "照片".len());
    assert_eq!(getxattr(&f, tag, 2), Err(libc::ERANGE));
    assert_eq!(
        getxattr(&f, "user.filestore.tag.没有", 64),
        Err(libc::ENODATA)
    );
    assert_eq!(listxattr(&f), [tag, "user.other"]);
    // 硬链接看到同一组标签。
    std::fs::hard_link(&f, mnt.join("g")).unwrap();
    assert_eq!(
        getxattr(&mnt.join("g"), tag, 64).unwrap(),
        "照片".as_bytes()
    );
    unmount(&mnt, child);
    let out = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["file", "xattr", "list", "/g"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("{tag}\nuser.other\n")
    );
}

/// `stat -f`：（块大小，总块数，普通用户可用的块数）。
fn statfs(path: &Path) -> (u64, u64, u64) {
    let out = Command::new("stat")
        .args(["-f", "-c", "%S %b %a"])
        .arg(path)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let v: Vec<u64> = text
        .split_whitespace()
        .map(|x| x.parse().unwrap())
        .collect();
    (v[0], v[1], v[2])
}

#[test]
fn df_counts_a_shared_file_system_once_and_subtracts_the_reserve() {
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let mnt = dir.path().join("mnt");
    std::fs::create_dir(&mnt).unwrap();
    create_fs(&db, &[]);
    // 两个存储位置在同一个文件系统上。
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
        let path = format!("path={}", dir.path().join(d).display());
        cli(
            &db,
            &[
                "location",
                "add",
                "--enable",
                d,
                "--driver",
                "local-dir",
                "-c",
                &path,
            ],
        );
    }
    let child = mount(&db, &mnt);
    let bytes = |(bs, blocks, avail): (u64, u64, u64)| (bs * blocks, bs * avail);
    let (host_total, host_free) = bytes(statfs(dir.path()));
    let (total, free) = bytes(statfs(&mnt));
    // 只算一次，不是两倍；块大小取整的误差之内。别的程序同时在写，可用空间留些余地。
    assert!(host_total.abs_diff(total) < 1 << 20, "{host_total} {total}");
    assert!(host_free.abs_diff(free) < 256 << 20, "{host_free} {free}");
    // 整个盘都保留：可用空间是 0，总空间照算。保留空间的设置一秒之内生效。
    cli(&db, &["fs", "reserve", "100%"]);
    wait_until("可用空间变成 0", || bytes(statfs(&mnt)).1 == 0);
    assert!(host_total.abs_diff(bytes(statfs(&mnt)).0) < 1 << 20);
    // 只读、排空的不算。
    cli(&db, &["fs", "reserve", "0"]);
    cli(&db, &["location", "set", "d1", "--desired", "read-only"]);
    cli(&db, &["location", "set", "d2", "--desired", "drained"]);
    wait_until("总空间变成 0", || bytes(statfs(&mnt)) == (0, 0));
    unmount(&mnt, child);
}

/// 一个运行中的 serve 同时挂载多个目录：整个文件系统、两个不同的子目录（其中一个只读），
/// 和网页并存；命令行向它发出挂载、卸载和列表请求。被外部卸载的挂载留在列表里，
/// 可以按原来的选项重新挂载，或清除记录。
#[test]
fn one_running_service_hosts_several_mounts_at_once() {
    use std::io::{BufRead, BufReader, Read, Write};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "4096"]);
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
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let out = |o: &std::process::Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };

    let mut serve = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["serve", "--listen", "127.0.0.1:0"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(serve.0.stderr.take().unwrap());
    let web = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "serve 没有起来");
        if let Some(rest) = l.strip_prefix("网页界面：http://") {
            break rest.trim().trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});

    assert!(out(&run(&["mounts"])).contains("没有挂载"));
    for d in ["/a", "/b"] {
        assert!(run(&["file", "mkdir", d]).status.success());
        // 命令行建的目录属于超级用户；放开权限，普通用户才能在挂载里写。
        assert!(run(&["file", "chmod", "777", d]).status.success());
    }
    let put = |path: &str, data: &[u8]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["file", "put", path])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(data).unwrap();
        assert!(c.wait().unwrap().success());
    };
    put("/a/x.txt", b"in a");
    put("/b/z.txt", b"in b");

    let (m1, m2, m3) = (
        dir.path().join("m1"),
        dir.path().join("m2"),
        dir.path().join("m3"),
    );
    for m in [&m1, &m2, &m3] {
        std::fs::create_dir(m).unwrap();
    }
    let s = |p: &Path| p.to_str().unwrap().to_string();
    let o = run(&["mount", &s(&m1), "--subtree", "/a"]);
    assert!(o.status.success(), "{}", out(&o));
    let o = run(&["mount", &s(&m2), "--subtree", "/b", "--read-only"]);
    assert!(o.status.success(), "{}", out(&o));
    let o = run(&["mount", &s(&m3)]);
    assert!(o.status.success(), "{}", out(&o));
    // 重复挂载同一个目录被拒绝；子树不存在被拒绝。
    assert!(!run(&["mount", &s(&m1)]).status.success());
    assert!(
        !run(&["mount", &s(&m2), "--subtree", "/nope"])
            .status
            .success()
    );

    let listed = out(&run(&["mounts"]));
    assert_eq!(listed.lines().count(), 3, "{listed}");
    assert!(listed.contains("只读"), "{listed}");

    // 子树挂载只看到那个目录，且它就是根。
    let mut names: Vec<_> = std::fs::read_dir(&m1)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["x.txt"]);
    assert_eq!(std::fs::read(m1.join("x.txt")).unwrap(), b"in a");
    assert_eq!(std::fs::read(m2.join("z.txt")).unwrap(), b"in b");
    assert_eq!(std::fs::read(m3.join("a/x.txt")).unwrap(), b"in a");
    // 在一个挂载里写，另一个挂载、命令行、网页立刻看到。
    std::fs::write(m1.join("y.txt"), b"written via m1").unwrap();
    assert_eq!(
        std::fs::read(m3.join("a/y.txt")).unwrap(),
        b"written via m1"
    );
    assert_eq!(run(&["file", "cat", "/a/y.txt"]).stdout, b"written via m1");
    // 只读挂载不能写。
    assert!(std::fs::write(m2.join("new.txt"), b"x").is_err());
    // 挂载和网页同时在。
    let mut c = std::net::TcpStream::connect(&web).unwrap();
    c.write_all(b"GET /api/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut reply = String::new();
    c.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");

    // 卸载其中一个；卸载没挂过的报错。
    let o = run(&["umount", &s(&m1)]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(!is_mounted(&m1));
    assert!(!run(&["umount", &s(&m1)]).status.success());
    assert_eq!(out(&run(&["mounts"])).lines().count(), 2);
    // 有程序在里面时卸不掉，说明原因，挂载保持原样。
    let busy = Command::new("sleep").arg("30").current_dir(&m3).spawn();
    let mut busy = busy.unwrap();
    let o = run(&["umount", &s(&m3)]);
    assert!(
        !o.status.success() && out(&o).contains("卸载"),
        "{}",
        out(&o)
    );
    assert!(is_mounted(&m3));
    busy.kill().unwrap();
    busy.wait().unwrap();
    // 用户在外面卸载：挂载留在列表里，标为“被外部卸载”，选项还记着；别的挂载不受影响。
    let line = |m: &Path| {
        let listed = out(&run(&["mounts"]));
        let prefix = format!("{}  ", s(m));
        let l = listed.lines().find(|l| l.starts_with(&prefix));
        l.unwrap_or_default().to_string()
    };
    assert!(line(&m2).contains("已挂载"), "{}", line(&m2));
    unmount_from_outside(&m2);
    // 刚挂上的几秒内不判断挂载是否还在，所以要等一会儿。
    wait_until("m2 标为被外部卸载", || {
        line(&m2).contains("被外部卸载")
    });
    let l = line(&m2);
    assert!(l.contains("/b") && l.contains("只读"), "{l}");
    assert!(line(&m3).contains("已挂载"));
    assert_eq!(out(&run(&["mounts"])).lines().count(), 2);
    // 这样的挂载没有可卸载的，要么重新挂载，要么清除记录。
    let o = run(&["umount", &s(&m2)]);
    assert!(
        !o.status.success() && out(&o).contains("被外部卸载"),
        "{}",
        out(&o)
    );
    assert!(line(&m2).contains("被外部卸载"));
    // 还挂着的不能重新挂载，也不能清除记录；不在列表里的两样都不行。
    assert!(!run(&["mounts", "remount", &s(&m3)]).status.success());
    let o = run(&["mounts", "forget", &s(&m3)]);
    assert!(
        !o.status.success() && out(&o).contains("还挂着"),
        "{}",
        out(&o)
    );
    assert!(is_mounted(&m3) && line(&m3).contains("已挂载"));
    assert!(!run(&["mounts", "remount", &s(&m1)]).status.success());
    assert!(!run(&["mounts", "forget", &s(&m1)]).status.success());

    // 重新挂载没成功（挂载点里有了东西）：说明原因，记录不动。
    std::fs::write(m2.join("stray"), b"x").unwrap();
    let o = run(&["mounts", "remount", &s(&m2)]);
    assert!(
        !o.status.success() && out(&o).contains("不是空目录"),
        "{}",
        out(&o)
    );
    assert!(line(&m2).contains("被外部卸载"));
    std::fs::remove_file(m2.join("stray")).unwrap();
    // 重新挂载：还是原来的子目录，还是只读。
    let o = run(&["mounts", "remount", &s(&m2)]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(is_mounted(&m2));
    assert_eq!(std::fs::read(m2.join("z.txt")).unwrap(), b"in b");
    assert!(std::fs::write(m2.join("new.txt"), b"x").is_err());
    let l = line(&m2);
    assert!(l.contains("已挂载") && l.contains("只读"), "{l}");

    // 再被外部卸载一次，这回清除记录。挂载点写成相对路径也认得。
    unmount_from_outside(&m2);
    wait_until("m2 再次标为被外部卸载", || {
        line(&m2).contains("被外部卸载")
    });
    let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["mounts", "forget", "m2"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", out(&o));
    let listed = out(&run(&["mounts"]));
    assert_eq!(listed.lines().count(), 1, "{listed}");
    assert!(!listed.contains(&s(&m2)), "{listed}");

    // 在留着记录的挂载点上直接再挂载：挂上之后新的选项取代原来的记录，没挂上时记录不动。
    let o = run(&["mount", &s(&m1), "--subtree", "/a", "--read-only"]);
    assert!(o.status.success(), "{}", out(&o));
    unmount_from_outside(&m1);
    wait_until("m1 标为被外部卸载", || {
        line(&m1).contains("被外部卸载")
    });
    assert!(
        !run(&["mount", &s(&m1), "--subtree", "/nope"])
            .status
            .success()
    );
    let l = line(&m1);
    assert!(
        l.contains("被外部卸载") && l.contains("/a") && l.contains("只读"),
        "{l}"
    );
    let o = run(&["mount", &s(&m1), "--subtree", "/b"]);
    assert!(o.status.success(), "{}", out(&o));
    let l = line(&m1);
    assert!(
        l.contains("已挂载") && l.contains("/b") && !l.contains("只读"),
        "{l}"
    );
    assert_eq!(out(&run(&["mounts"])).lines().count(), 2);
    assert_eq!(std::fs::read(m1.join("z.txt")).unwrap(), b"in b");
    std::fs::write(m1.join("w.txt"), b"written via m1 again").unwrap();

    // 正常退出时卸载剩下的，数据都在。
    assert!(
        Command::new("kill")
            .args(["-INT", &serve.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert!(serve.0.wait().unwrap().success());
    assert!(!is_mounted(&m3) && !is_mounted(&m1));
    assert_eq!(run(&["file", "cat", "/a/y.txt"]).stdout, b"written via m1");
    assert_eq!(
        run(&["file", "cat", "/b/w.txt"]).stdout,
        b"written via m1 again"
    );
}

/// 前台运行的 mount：挂着的一个都不剩了才退出。被外部卸载的挂载留在列表里，可以重新挂上；
/// 但只剩这样的记录时，进程不再留着。
#[test]
fn a_foreground_mount_exits_once_nothing_is_mounted_any_more() {
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "4096"]);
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
    let (m1, m2) = (dir.path().join("m1"), dir.path().join("m2"));
    for m in [&m1, &m2] {
        std::fs::create_dir(m).unwrap();
    }
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    };
    let listed = |m: &Path, state: &str| {
        let prefix = format!("{}  {state}  ", m.display());
        run(&["mounts"]).1.lines().any(|l| l.starts_with(&prefix))
    };

    let mut fg = mount(&db, &m1);
    // 向它再要一个挂载。
    let (ok, text) = run(&["mount", m2.to_str().unwrap()]);
    assert!(ok, "{text}");
    assert!(listed(&m1, "已挂载") && listed(&m2, "已挂载"));

    // 命令行给的那个被外部卸载：还有一个挂着，进程留着，它留在列表里，可以重新挂上。
    unmount_from_outside(&m1);
    wait_until("m1 标为被外部卸载", || listed(&m1, "被外部卸载"));
    assert!(listed(&m2, "已挂载"));
    assert!(fg.0.try_wait().unwrap().is_none(), "还有挂着的，不该退出");
    let (ok, text) = run(&["mounts", "remount", m1.to_str().unwrap()]);
    assert!(ok, "{text}");
    assert!(is_mounted(&m1) && listed(&m1, "已挂载"));
    std::fs::write(m1.join("f"), b"kept").unwrap();

    // 两个都被外部卸载：列表里只剩记录，进程自己退出，数据已经落盘。
    unmount_from_outside(&m2);
    wait_until("m2 标为被外部卸载", || listed(&m2, "被外部卸载"));
    assert!(fg.0.try_wait().unwrap().is_none(), "还有挂着的，不该退出");
    unmount_from_outside(&m1);
    wait_until("挂载进程退出", || fg.0.try_wait().unwrap().is_some());
    assert!(fg.0.wait().unwrap().success(), "挂载进程应正常退出");
    // 没有常驻进程时，`mounts` 只说明这一点（这次运行里的挂载都没有记进本机配置）。
    let (ok, text) = run(&["mounts"]);
    assert!(ok && text.contains("没有运行中的"), "{text}");
    let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["file", "cat", "/f"])
        .output()
        .unwrap();
    assert_eq!(o.stdout, b"kept");
}

fn http(addr: &str, method: &str, path: &str, extra: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    write!(
        c,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nX-Requested-With: filestore\r\nConnection: close\r\nContent-Length: 0\r\n{extra}\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    c.read_to_string(&mut reply).unwrap();
    let code = reply[9..12].parse().unwrap();
    let body = reply.split_once("\r\n\r\n").map_or("", |x| x.1).to_string();
    (code, body)
}

/// 网页接口：挂载、卸载、列表和服务器目录浏览；被外部卸载的挂载留在列表里，可以重新挂载
/// 或清除记录；设置了登录后，没有认证的请求被拒绝。
#[test]
fn the_web_api_manages_mounts_and_browses_directories() {
    use std::io::{BufRead, BufReader};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "4096"]);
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
    cli(&db, &["file", "mkdir", "/docs"]);
    let mut serve = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env("FILESTORE_AUTH", "me:secret")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(serve.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0);
        if let Some(r) = l.strip_prefix("网页界面：http://") {
            break r.trim().trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});
    let _stop = Stop(serve);
    let auth = "Authorization: Basic bWU6c2VjcmV0\r\n"; // me:secret

    // 设置了登录：没有认证的请求被拒绝。
    assert_eq!(http(&addr, "GET", "/api/mounts", "").0, 401);
    assert_eq!(http(&addr, "GET", "/api/browse", "").0, 401);
    let (c, body) = http(&addr, "GET", "/api/mounts", auth);
    assert_eq!(c, 200, "{body}");
    assert!(
        body.contains("\"supported\":true") && body.contains("\"allowed\":true"),
        "{body}"
    );
    assert!(body.contains("\"mounts\":[]"), "{body}");

    // 浏览：列出子目录，不列文件和隐藏目录；能新建目录。
    let root = dir.path().display().to_string();
    std::fs::create_dir(dir.path().join(".hidden")).unwrap();
    std::fs::write(dir.path().join("afile"), b"x").unwrap();
    let (c, body) = http(&addr, "GET", &format!("/api/browse?path={root}"), auth);
    assert_eq!(c, 200, "{body}");
    assert!(
        body.contains("\"disk\"") && !body.contains("afile") && !body.contains(".hidden"),
        "{body}"
    );
    assert_eq!(http(&addr, "GET", "/api/browse?path=relative", auth).0, 400);
    let m1 = dir.path().join("m1");
    assert_eq!(
        http(
            &addr,
            "POST",
            &format!("/api/browse/mkdir?path={root}&name=m1"),
            auth
        )
        .0,
        200
    );
    assert!(m1.is_dir());
    assert_eq!(
        http(
            &addr,
            "POST",
            &format!("/api/browse/mkdir?path={root}&name=..%2Fx"),
            auth
        )
        .0,
        400
    );

    // 开关只认 1 或 true，不要时不给：read_only=0 不能被当成“只读”。
    for opt in ["read_only=0", "allow_other=false"] {
        let (c, body) = http(
            &addr,
            "POST",
            &format!("/api/mounts/mount?mountpoint={}&{opt}", m1.display()),
            auth,
        );
        assert_eq!(c, 400, "{opt}：{body}");
        assert!(!is_mounted(&m1), "{opt}");
    }

    // 挂载一个子目录、只读；列表里出现；卸载后消失。
    let q = format!(
        "/api/mounts/mount?mountpoint={}&subtree=/docs&read_only=1",
        m1.display()
    );
    let (c, body) = http(&addr, "POST", &q, auth);
    assert_eq!(c, 200, "{body}");
    assert!(is_mounted(&m1));
    let (_, body) = http(&addr, "GET", "/api/mounts", auth);
    assert!(
        body.contains("/docs")
            && body.contains("\"read_only\":true")
            && body.contains("\"allow_other\":false")
            && body.contains("\"status\":\"mounted\""),
        "{body}"
    );
    // 同一个目录不能挂两次；不存在的子树被拒绝；缺少认证头的变更请求被拒绝。
    assert_eq!(http(&addr, "POST", &q, auth).0, 409);
    let bad = format!(
        "/api/mounts/mount?mountpoint={}&subtree=/nope",
        dir.path().join("m2").display()
    );
    std::fs::create_dir(dir.path().join("m2")).unwrap();
    assert_eq!(http(&addr, "POST", &bad, auth).0, 409);
    assert_eq!(http(&addr, "POST", &q, "").0, 401);
    // 挂载点不是空目录被拒绝（挂上去会盖住里面原来的东西）。
    std::fs::write(dir.path().join("m2").join("keep"), b"x").unwrap();
    let full = format!(
        "/api/mounts/mount?mountpoint={}",
        dir.path().join("m2").display()
    );
    let (c, body) = http(&addr, "POST", &full, auth);
    assert_eq!(c, 409, "{body}");
    assert!(body.contains("不是空目录"), "{body}");

    // 状态以系统里实际的为准：被外部卸载的留在列表里，选项还记着，但不再算作挂载。
    let u = format!("/api/mounts/umount?mountpoint={}", m1.display());
    let remount = format!("/api/mounts/remount?mountpoint={}", m1.display());
    let forget = format!("/api/mounts/forget?mountpoint={}", m1.display());
    let listed = || http(&addr, "GET", "/api/mounts", auth).1;
    let mount_count = |n: u32| {
        let (_, st) = http(&addr, "GET", "/api/status", auth);
        st.contains(&format!("\"mount_count\":{n},"))
    };
    assert!(mount_count(1));
    // 还挂着的不能重新挂载，也不能清除记录。
    assert_eq!(http(&addr, "POST", &remount, auth).0, 409);
    let (c, body) = http(&addr, "POST", &forget, auth);
    assert_eq!(c, 409, "{body}");
    assert!(body.contains("还挂着"), "{body}");
    unmount_from_outside(&m1);
    wait_until("m1 标为被外部卸载", || {
        listed().contains("\"status\":\"unmounted-externally\"")
    });
    let body = listed();
    assert!(
        body.contains(m1.to_str().unwrap())
            && body.contains("/docs")
            && body.contains("\"read_only\":true"),
        "{body}"
    );
    assert!(mount_count(0));
    // 没有可卸载的：说明原因，记录不动。
    let (c, body) = http(&addr, "POST", &u, auth);
    assert_eq!(c, 409, "{body}");
    assert!(body.contains("被外部卸载"), "{body}");
    // 重新挂载和清除记录同样要认证、要用 POST、要给挂载点。
    for path in [&remount, &forget] {
        assert_eq!(http(&addr, "POST", path, "").0, 401);
        assert_eq!(http(&addr, "GET", path, auth).0, 405);
    }
    assert_eq!(http(&addr, "POST", "/api/mounts/remount", auth).0, 400);
    assert_eq!(http(&addr, "POST", "/api/mounts/forget", auth).0, 400);
    assert!(listed().contains("\"status\":\"unmounted-externally\""));
    // 重新挂载：按原来的选项挂回去。
    let (c, body) = http(&addr, "POST", &remount, auth);
    assert_eq!(c, 200, "{body}");
    assert!(is_mounted(&m1));
    let body = listed();
    assert!(
        body.contains("\"status\":\"mounted\"")
            && body.contains("/docs")
            && body.contains("\"read_only\":true"),
        "{body}"
    );
    assert!(mount_count(1));
    // 再被外部卸载，这次清除记录；清除之后它不在列表里，再清除、再重新挂载都被拒绝。
    unmount_from_outside(&m1);
    wait_until("m1 再次标为被外部卸载", || {
        listed().contains("\"status\":\"unmounted-externally\"")
    });
    let (c, body) = http(&addr, "POST", &forget, auth);
    assert_eq!(c, 200, "{body}");
    assert!(listed().contains("\"mounts\":[]"));
    let (c, body) = http(&addr, "POST", &forget, auth);
    assert_eq!(c, 409, "{body}");
    assert!(body.contains("不在挂载列表里"), "{body}");
    assert_eq!(http(&addr, "POST", &remount, auth).0, 409);

    // 挂回去，再经接口卸载：从列表里去掉。
    assert_eq!(http(&addr, "POST", &q, auth).0, 200);
    assert_eq!(http(&addr, "POST", &u, auth).0, 200);
    assert!(!is_mounted(&m1));
    let (_, body) = http(&addr, "GET", "/api/mounts", auth);
    assert!(body.contains("\"mounts\":[]"), "{body}");
    assert_eq!(http(&addr, "POST", &u, auth).0, 409);
}

/// 一个什么都不做的 FUSE 文件系统，名字不是 filestore：在外面挂到同一个目录上的“别的东西”。
struct Other;
impl fuser::Filesystem for Other {}

/// 被外部卸载的挂载，常驻进程发现它不在了之后放手，不再按路径卸载：那时挂在这个目录上的
/// 可能已经是别的文件系统。懒卸载（`fusermount3 -uz`）且还有程序开着里面的东西时，内核
/// 连接还在，按路径卸载就会卸掉别人的。
#[test]
fn letting_go_of_an_externally_unmounted_mount_leaves_what_is_mounted_there_now() {
    use std::io::{BufRead, BufReader};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "4096"]);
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
    let log = ServeLog::default();
    let _show = ShowOnPanic(log.clone());
    let mut serve = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["serve", "--listen", "127.0.0.1:0"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(serve.0.stderr.take().unwrap());
    loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "serve 没有起来");
        log.push(&l);
        if l.starts_with("网页界面：") {
            break;
        }
    }
    log.drain(lines);
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    };

    let m = dir.path().join("m");
    std::fs::create_dir(&m).unwrap();
    let s = m.to_str().unwrap();
    let (ok, text) = run(&["mount", s]);
    assert!(ok, "{text}");
    // 开着挂载的根目录，懒卸载之后内核连接还在。
    let held = std::fs::File::open(&m).unwrap();
    let st = Command::new("fusermount3")
        .args(["-u", "-z"])
        .arg(&m)
        .status()
        .unwrap();
    assert!(st.success());
    assert!(!is_mounted(&m));
    let mut cfg = fuser::Config::default();
    cfg.mount_options = vec![fuser::MountOption::FSName("other".into())];
    let other = fuser::spawn_mount(Other, &m, &cfg).unwrap();
    let other_there = || {
        std::fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .lines()
            .any(|l| l.contains(&format!(" {s} ")) && l.contains(" other "))
    };
    assert!(other_there());

    let prefix = format!("{s}  被外部卸载  ");
    wait_until("标为被外部卸载", || {
        run(&["mounts"]).1.lines().any(|l| l.starts_with(&prefix))
    });
    assert!(other_there(), "别的文件系统被卸掉了");

    drop(held);
    drop(other);
    drop(serve);
}

/// 刚挂上的几秒内不判断挂载是否还在；这时它已经被外部卸载了，用户再卸载它，结果就是
/// 它不在了，不该报“卸载失败”、让它留在列表里显示已挂载。
#[test]
fn unmounting_a_mount_that_was_just_unmounted_from_outside_succeeds() {
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "4096"]);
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
    let (m1, m2) = (dir.path().join("m1"), dir.path().join("m2"));
    for m in [&m1, &m2] {
        std::fs::create_dir(m).unwrap();
    }
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap();
        (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    };
    let _fg = mount(&db, &m1);
    let s = m2.to_str().unwrap();
    let start = Instant::now();
    let (ok, text) = run(&["mount", s]);
    assert!(ok, "{text}");
    unmount_from_outside(&m2);
    let (ok, text) = run(&["umount", s]);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "太慢，没有落在刚挂上的那几秒里"
    );
    assert!(ok, "{text}");
    let (_, listed) = run(&["mounts"]);
    assert!(!listed.contains(s), "{listed}");
    // 之后照常可以再挂上。
    let (ok, text) = run(&["mount", s]);
    assert!(ok, "{text}");
    assert!(is_mounted(&m2));
}

/// 自动挂载：勾了的记进本机配置（每台机器、每个文件系统一个文件），常驻进程启动时挂上；
/// 没挂上的留在列表里写明原因，可以重试；用户卸载、清除记录、取消勾选都去掉记录，
/// 被外部卸载的不去掉。本机配置读不了时只报告，不覆盖。
#[test]
fn auto_mounts_are_recorded_on_this_machine_and_mounted_when_the_service_starts() {
    use std::io::{BufRead, BufReader};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    let conf = dir.path().join("conf");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "4096"]);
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
    let (m1, m2, m3) = (
        dir.path().join("m1"),
        dir.path().join("m2"),
        dir.path().join("m3"),
    );
    for m in [&m1, &m2, &m3] {
        std::fs::create_dir(m).unwrap();
    }
    let s = |p: &Path| p.to_str().unwrap().to_string();
    // 每条命令都把本机配置指到临时目录；`conf_dir` 换成别的目录就像换了一台机器。
    let run_in = |conf_dir: &Path, args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .env("FILESTORE_CONFIG_DIR", conf_dir)
            .output()
            .unwrap();
        (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    };
    let run = |args: &[&str]| run_in(&conf, args);
    let line = |m: &Path| {
        let prefix = format!("{}  ", s(m));
        run(&["mounts"])
            .1
            .lines()
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_default()
            .to_string()
    };
    let log = ServeLog::default();
    let _show = ShowOnPanic(log.clone());
    let start = |conf_dir: &Path| {
        log.push(&format!(
            "--- 启动 serve（本机配置在 {}）",
            conf_dir.display()
        ));
        let mut child = Stop(
            Command::new(env!("CARGO_BIN_EXE_filestore"))
                .arg("--db")
                .arg(&db)
                .args(["serve", "--listen", "127.0.0.1:0"])
                .env("FILESTORE_CONFIG_DIR", conf_dir)
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut lines = BufReader::new(child.0.stderr.take().unwrap());
        let mut said = String::new();
        let web = loop {
            let mut l = String::new();
            assert!(
                lines.read_line(&mut l).unwrap() > 0,
                "serve 没有起来：{said}"
            );
            said.push_str(&l);
            log.push(&l);
            if let Some(rest) = l.strip_prefix("网页界面：http://") {
                break rest.trim().trim_end_matches('/').to_string();
            }
        };
        log.drain(lines);
        (child, web)
    };
    let stop = |mut child: Stop| {
        assert!(
            Command::new("kill")
                .args(["-INT", &child.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        assert!(child.0.wait().unwrap().success());
    };
    let files = || -> Vec<_> {
        std::fs::read_dir(conf.join("mounts"))
            .map(|d| d.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default()
    };

    // 没有常驻进程时，前台的 mount 不能自动挂载。
    let (ok, text) = run(&["mount", &s(&m1), "--auto-mount"]);
    assert!(!ok && text.contains("不能自动挂载"), "{text}");

    let (serve, web) = start(&conf);
    cli(&db, &["file", "mkdir", "/a"]);
    // 勾了自动挂载的记进本机配置；没勾的不记，常驻进程一次也没写过时连目录都没有。
    let (ok, text) = run(&["mount", &s(&m2)]);
    assert!(ok, "{text}");
    assert!(files().is_empty());
    let (ok, text) = run(&[
        "mount",
        &s(&m1),
        "--subtree",
        "/a",
        "--read-only",
        "--auto-mount",
    ]);
    assert!(ok, "{text}");
    assert_eq!(files().len(), 1);
    let file = files().remove(0);
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains(&s(&m1)) && !text.contains(&s(&m2)), "{text}");
    assert!(
        file.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("fs-")
    );
    let l = line(&m1);
    assert!(
        l.contains("已挂载") && l.contains("自动挂载") && l.contains("只读"),
        "{l}"
    );
    assert!(!line(&m2).contains("自动挂载"));
    // 网页接口：列表里带着自动挂载和记录所在的文件；挂 m3 时勾上，再取消。
    let (code, body) = http(&web, "GET", "/api/mounts", "");
    assert_eq!(code, 200, "{body}");
    assert!(
        body.contains(r#""auto_mount":true"#) && body.contains(r#""auto_mount":false"#),
        "{body}"
    );
    assert!(
        body.contains(&format!(r#""config_file":"{}""#, file.display())),
        "{body}"
    );
    assert!(body.contains(r#""config_error":null"#), "{body}");
    let (code, body) = http(
        &web,
        "POST",
        &format!("/api/mounts/mount?mountpoint={}&auto_mount=1", s(&m3)),
        "",
    );
    assert_eq!(code, 200, "{body}");
    assert!(std::fs::read_to_string(&file).unwrap().contains(&s(&m3)));
    let (code, body) = http(
        &web,
        "POST",
        &format!("/api/mounts/auto-mount?mountpoint={}", s(&m3)),
        "",
    );
    assert_eq!(code, 200, "{body}");
    assert!(!std::fs::read_to_string(&file).unwrap().contains(&s(&m3)));
    assert!(is_mounted(&m3), "取消自动挂载不卸载");
    // 命令行也能改：m2 勾上再取消。
    let (ok, text) = run(&["mounts", "auto", &s(&m2)]);
    assert!(ok, "{text}");
    assert!(line(&m2).contains("自动挂载"));
    let (ok, text) = run(&["mounts", "auto", &s(&m2), "--off"]);
    assert!(ok, "{text}");
    assert!(!line(&m2).contains("自动挂载"));
    assert!(!std::fs::read_to_string(&file).unwrap().contains(&s(&m2)));

    // 被外部卸载的自动挂载：记录还在。
    unmount_from_outside(&m1);
    wait_until("m1 标为被外部卸载", || {
        line(&m1).contains("被外部卸载")
    });
    assert!(std::fs::read_to_string(&file).unwrap().contains(&s(&m1)));
    let (ok, text) = run(&["mounts", "remount", &s(&m1)]);
    assert!(ok, "{text}");

    // 常驻进程退出时卸载全部，记录留着；没有常驻进程时 `mounts` 列出记录。
    stop(serve);
    assert!(!is_mounted(&m1) && !is_mounted(&m2) && !is_mounted(&m3));
    let (ok, text) = run(&["mounts"]);
    assert!(ok && text.contains("没有运行中的"), "{text}");
    assert!(text.contains(&s(&m1)) && !text.contains(&s(&m2)), "{text}");
    // 换一台机器（另一个本机配置目录）：什么也不自动挂载。
    let other = dir.path().join("other-conf");
    let (serve, _) = start(&other);
    assert_eq!(run_in(&other, &["mounts"]).1.trim(), "没有挂载");
    assert!(!is_mounted(&m1));
    stop(serve);

    // 再启动：按记录挂上，还是原来的子目录、只读。
    cli(
        &db,
        &["file", "put", "/a/x.txt", "--file", file.to_str().unwrap()],
    );
    let (serve, _) = start(&conf);
    // 自动挂载在网页开好之后才做，要等一会儿。
    wait_until("按记录挂上 m1", || line(&m1).contains("已挂载"));
    assert!(is_mounted(&m1));
    let l = line(&m1);
    assert!(
        l.contains("已挂载") && l.contains("只读") && l.contains("自动挂载"),
        "{l}"
    );
    assert!(m1.join("x.txt").exists());
    assert!(std::fs::write(m1.join("new"), b"x").is_err());
    assert!(!is_mounted(&m2) && line(&m2).is_empty(), "没勾的不留");
    // 用户卸载：记录一起去掉，之后不再自动挂载。
    let (ok, text) = run(&["umount", &s(&m1)]);
    assert!(ok, "{text}");
    assert!(!file.exists(), "最后一条记录去掉后文件删掉");
    stop(serve);
    let (serve, _) = start(&conf);
    assert!(!is_mounted(&m1));
    // 启动时没挂上（挂载点不空）：常驻进程照常运行，列表里写明原因；不能卸载，能重试、能清除。
    let (ok, text) = run(&["mount", &s(&m1), "--auto-mount"]);
    assert!(ok, "{text}");
    let (ok, text) = run(&["mount", &s(&m2), "--auto-mount"]);
    assert!(ok, "{text}");
    stop(serve);
    std::fs::write(m1.join("stray"), b"x").unwrap();
    std::fs::write(m2.join("stray"), b"x").unwrap();
    let (serve, _) = start(&conf);
    wait_until("m1 标为没有挂上", || line(&m1).contains("没有挂上"));
    wait_until("m2 标为没有挂上", || line(&m2).contains("没有挂上"));
    let l = line(&m1);
    assert!(
        l.contains("没有挂上") && l.contains("不是空目录") && l.contains("自动挂载"),
        "{l}"
    );
    let (ok, text) = run(&["umount", &s(&m1)]);
    assert!(!ok && text.contains("启动时自动挂载没有挂上"), "{text}");
    let (ok, text) = run(&["mounts", "remount", &s(&m1)]);
    assert!(!ok && text.contains("不是空目录"), "{text}");
    assert!(line(&m1).contains("没有挂上"));
    std::fs::remove_file(m1.join("stray")).unwrap();
    let (ok, text) = run(&["mounts", "remount", &s(&m1)]);
    assert!(ok, "{text}");
    assert!(is_mounted(&m1) && line(&m1).contains("已挂载"));
    // 清除没挂上的那条：本机配置里的也去掉。
    let (ok, text) = run(&["mounts", "forget", &s(&m2)]);
    assert!(ok, "{text}");
    assert!(line(&m2).is_empty());
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains(&s(&m1)) && !text.contains(&s(&m2)), "{text}");
    std::fs::remove_file(m2.join("stray")).unwrap();
    stop(serve);

    // 前台的 mount 也挂上记录里的；命令行给的那个不记进去。
    let mut fg = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .arg("mount")
            .arg(&m2)
            .env("FILESTORE_CONFIG_DIR", &conf)
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until("前台的 mount 挂上两个", || {
        is_mounted(&m1) && is_mounted(&m2)
    });
    assert!(!std::fs::read_to_string(&file).unwrap().contains(&s(&m2)));
    let (ok, text) = run(&["umount", &s(&m2)]);
    assert!(ok, "{text}");
    assert!(
        fg.0.try_wait().unwrap().is_none(),
        "自动挂载的还挂着，不该退出"
    );
    stop(fg);
    // 挂载点和一条自动挂载的记录相同、选项不同：什么也不挂（选项相同的另有测试）。
    let (ok, text) = run(&["mount", &s(&m1), "--read-only"]);
    assert!(!ok && text.contains("自动挂载"), "{text}");
    assert!(!is_mounted(&m1));

    // 本机配置看不懂：照常启动，说明原因；不能勾自动挂载，文件不被改写。
    std::fs::write(&file, b"garbage\n").unwrap();
    let (serve, web) = start(&conf);
    wait_until("说明本机配置用不了", || {
        run(&["mounts"]).1.contains("用不了")
    });
    assert!(!is_mounted(&m1));
    let (_, text) = run(&["mounts"]);
    assert!(
        text.contains("自动挂载现在用不了") && text.contains("看不懂"),
        "{text}"
    );
    let (ok, text) = run(&["mount", &s(&m2), "--auto-mount"]);
    assert!(!ok && text.contains("自动挂载现在用不了"), "{text}");
    assert!(!is_mounted(&m2));
    let (_, body) = http(&web, "GET", "/api/mounts", "");
    assert!(
        body.contains(r#""config_file":null"#) && body.contains("看不懂"),
        "{body}"
    );
    let (ok, text) = run(&["mount", &s(&m2)]);
    assert!(ok, "没勾自动挂载的照常能挂：{text}");
    stop(serve);
    assert_eq!(std::fs::read(&file).unwrap(), b"garbage\n");
}

/// 前台运行的 mount 在命令行上给的挂载只在这次运行里有效：命令行和网页都不能给它勾自动挂载。
/// 它的挂载点有一条自动挂载的记录时：记录挂上了、选项也相同，照常运行；不同的，什么也不挂，
/// 说明怎么办（没有常驻进程时 `mounts auto <目录> --off` 直接去掉本机配置里的记录）。
#[test]
fn a_foreground_mount_is_for_this_run_only_and_respects_a_record_for_its_mountpoint() {
    use std::io::{BufRead, BufReader};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    let conf = dir.path().join("conf");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "4096"]);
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
    cli(&db, &["file", "mkdir", "/a"]);
    let (m1, m2) = (dir.path().join("m1"), dir.path().join("m2"));
    for m in [&m1, &m2] {
        std::fs::create_dir(m).unwrap();
    }
    let s = |p: &Path| p.to_str().unwrap().to_string();
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .env("FILESTORE_CONFIG_DIR", &conf)
            .output()
            .unwrap();
        (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    };
    let line = |m: &Path| {
        let prefix = format!("{}  ", s(m));
        run(&["mounts"])
            .1
            .lines()
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_default()
            .to_string()
    };
    let recorded = || {
        std::fs::read_dir(conf.join("mounts"))
            .map(|d| {
                d.map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
                    .collect::<String>()
            })
            .unwrap_or_default()
    };
    // 前台运行 mount，读它的输出直到挂上（“Ctrl-C 卸载”）。
    let foreground = |args: &[&str]| {
        let mut child = Stop(
            Command::new(env!("CARGO_BIN_EXE_filestore"))
                .arg("--db")
                .arg(&db)
                .arg("mount")
                .args(args)
                .env("FILESTORE_CONFIG_DIR", &conf)
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut lines = BufReader::new(child.0.stderr.take().unwrap());
        let mut said = String::new();
        loop {
            let mut l = String::new();
            assert!(
                lines.read_line(&mut l).unwrap() > 0,
                "mount 没有起来：{said}"
            );
            said.push_str(&l);
            if l.contains("Ctrl-C") {
                break;
            }
        }
        std::thread::spawn(move || for _ in lines.lines() {});
        (child, said)
    };
    let stop = |mut child: Stop| {
        assert!(
            Command::new("kill")
                .args(["-INT", &child.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        assert!(child.0.wait().unwrap().success());
    };

    // 命令行给的挂载：不能勾自动挂载，命令行和网页都拒绝；列表和网页接口里标着只在这次运行里有效。
    let (fg, said) = foreground(&[&s(&m1), "--web", "127.0.0.1:0"]);
    let web = said
        .lines()
        .find_map(|l| l.strip_prefix("网页界面：http://"))
        .unwrap()
        .trim()
        .trim_end_matches('/')
        .to_string();
    let (ok, text) = run(&["mounts", "auto", &s(&m1)]);
    assert!(!ok && text.contains("只在这次运行里有效"), "{text}");
    assert!(
        line(&m1).contains("只在这次运行里有效") && !line(&m1).contains("自动挂载"),
        "{}",
        line(&m1)
    );
    let (code, body) = http(&web, "GET", "/api/mounts", "");
    assert!(
        code == 200 && body.contains(r#""this_run_only":true"#),
        "{body}"
    );
    let (code, body) = http(
        &web,
        "POST",
        &format!("/api/mounts/auto-mount?mountpoint={}&auto_mount=1", s(&m1)),
        "",
    );
    assert_eq!(code, 409, "{body}");
    assert!(recorded().is_empty());
    // 向它再要的挂载可以自动挂载。
    let (ok, text) = run(&["mount", &s(&m2), "--subtree", "/a", "--auto-mount"]);
    assert!(ok, "{text}");
    assert!(!line(&m2).contains("只在这次运行里有效"));
    stop(fg);
    assert!(recorded().contains(&s(&m2)) && !recorded().contains(&s(&m1)));

    // 记录挂上了、选项相同：照常运行，它就是那个自动挂载，能取消勾选。
    let (fg, said) = foreground(&[&s(&m2), "--subtree", "/a"]);
    assert!(said.contains("已自动挂载"), "{said}");
    assert!(is_mounted(&m2));
    let l = line(&m2);
    assert!(
        l.contains("自动挂载") && !l.contains("只在这次运行里有效"),
        "{l}"
    );
    // 再记一个 m1，下面看拒绝时它也没有被挂上。
    let (ok, text) = run(&["mount", &s(&m1), "--auto-mount"]);
    assert!(ok, "{text}");
    stop(fg);
    assert!(recorded().contains(&s(&m2)) && recorded().contains(&s(&m1)));

    // 选项相同，但启动时没挂上（挂载点不空）：说明，整个进程退出，别的自动挂载也卸掉。
    std::fs::write(m2.join("stray"), b"x").unwrap();
    let (ok, text) = run(&["mount", &s(&m2), "--subtree", "/a"]);
    assert!(!ok && text.contains("启动时没有挂上"), "{text}");
    assert!(!is_mounted(&m1) && !is_mounted(&m2));
    std::fs::remove_file(m2.join("stray")).unwrap();

    // 选项不同：什么也不挂，说明怎么办；记录不动。
    let (ok, text) = run(&["mount", &s(&m2)]);
    assert!(!ok && text.contains("mounts auto"), "{text}");
    assert!(!text.contains("已自动挂载"), "{text}");
    assert!(!is_mounted(&m1) && !is_mounted(&m2));
    assert!(recorded().contains(&s(&m2)));
    // 照说明做：没有常驻进程时也能取消勾选；之后再运行就能挂上。
    let (ok, text) = run(&["mounts", "auto", &s(&m2), "--off"]);
    assert!(ok, "{text}");
    assert!(!recorded().contains(&s(&m2)) && recorded().contains(&s(&m1)));
    let (ok, text) = run(&["mounts", "auto", &s(&m2), "--off"]);
    assert!(!ok && text.contains("没有"), "没有这条记录时说明：{text}");
    let (fg, _) = foreground(&[&s(&m2)]);
    assert!(is_mounted(&m1) && is_mounted(&m2));
    stop(fg);
}

/// 没有常驻进程时，`mounts auto <目录> --off` 直接去掉本机配置里的记录；没有这条记录时说明。
#[test]
fn without_a_daemon_turning_auto_mount_off_drops_the_record() {
    use std::io::{BufRead, BufReader};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    let conf = dir.path().join("conf");
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &["--tile-size", "4096"]);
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
    let (m1, m2) = (dir.path().join("m1"), dir.path().join("m2"));
    for m in [&m1, &m2] {
        std::fs::create_dir(m).unwrap();
    }
    let s = |p: &Path| p.to_str().unwrap().to_string();
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .env("FILESTORE_CONFIG_DIR", &conf)
            .output()
            .unwrap();
        (
            o.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        )
    };
    let mut serve = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["serve", "--listen", "127.0.0.1:0"])
            .env("FILESTORE_CONFIG_DIR", &conf)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(serve.0.stderr.take().unwrap());
    loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "serve 没有起来");
        if l.starts_with("网页界面：") {
            break;
        }
    }
    std::thread::spawn(move || for _ in lines.lines() {});
    for m in [&m1, &m2] {
        let (ok, text) = run(&["mount", &s(m), "--auto-mount"]);
        assert!(ok, "{text}");
    }
    assert!(
        Command::new("kill")
            .args(["-INT", &serve.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert!(serve.0.wait().unwrap().success());

    let (ok, text) = run(&["mounts", "auto", &s(&m1), "--off"]);
    assert!(ok && text.contains("不再自动挂载"), "{text}");
    let (ok, text) = run(&["mounts"]);
    assert!(
        ok && !text.contains(&s(&m1)) && text.contains(&s(&m2)),
        "{text}"
    );
    let (ok, text) = run(&["mounts", "auto", &s(&m1), "--off"]);
    assert!(
        !ok && text.contains("没有") && text.contains(&s(&m1)),
        "{text}"
    );
    // 勾上要有常驻进程：没有列表，不知道照什么选项挂。
    let (ok, text) = run(&["mounts", "auto", &s(&m1)]);
    assert!(!ok && text.contains("没有运行中的"), "{text}");
}

/// 停止时有数据写不出去（唯一的存储位置不见了）：退出时说明是哪些文件，退出码不是 0；写出去了的
/// 不提。
#[test]
fn stopping_names_the_files_whose_data_could_not_be_written() {
    use std::io::{Read, Write};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let (disk, mnt) = (dir.path().join("disk"), dir.path().join("mnt"));
    for d in [&disk, &mnt] {
        std::fs::create_dir(d).unwrap();
    }
    create_fs(&db, &["--tile-size", "4096"]);
    let path = format!("path={}", disk.display());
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
            &path,
        ],
    );
    let mut fg = mount(&db, &mnt);
    std::fs::create_dir(mnt.join("sub")).unwrap();
    std::fs::write(mnt.join("sub/saved.txt"), b"saved").unwrap();
    std::fs::rename(&disk, dir.path().join("gone")).unwrap();
    // 关闭时写不出去，程序当时就知道；数据还留在内存里。
    let mut f = std::fs::File::create(mnt.join("sub/lost.txt")).unwrap();
    f.write_all(b"lost").unwrap();
    assert!(f.sync_all().is_err());
    drop(f);
    Command::new("kill")
        .args(["-INT", &fg.0.id().to_string()])
        .status()
        .unwrap();
    let start = Instant::now();
    while fg.0.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(60), "没有退出");
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut said = String::new();
    let mut err = fg.0.stderr.take().unwrap();
    err.read_to_string(&mut said).unwrap();
    assert!(!fg.0.wait().unwrap().success(), "{said}");
    assert!(
        said.contains("1 个文件有数据没能写到存储位置上") && said.contains("  /sub/lost.txt"),
        "{said}"
    );
    assert!(!said.contains("saved.txt"), "{said}");
    assert!(!is_mounted(&mnt));
}

/// 有没有某项内核权限（`/proc/self/status` 的 `CapEff`）。
fn has_capability(bit: u32) -> bool {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
        .is_some_and(|caps| caps & (1 << bit) != 0)
}

/// 内核给文件的句柄：NFS 服务发给客户端的就是它。
#[repr(C)]
struct Handle {
    bytes: u32,
    kind: i32,
    data: [u8; 128],
}

fn handle_of(path: &Path) -> Handle {
    let c = cstr(path.to_str().unwrap());
    let mut h = Handle {
        bytes: 128,
        kind: 0,
        data: [0; 128],
    };
    let mut mount_id = 0i32;
    // SAFETY: `h` 开头写着后面缓冲区的大小，内核最多写这么多。
    let r = unsafe {
        libc::syscall(
            libc::SYS_name_to_handle_at,
            libc::AT_FDCWD,
            c.as_ptr(),
            &mut h as *mut Handle,
            &mut mount_id as *mut i32,
            0,
        )
    };
    assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
    h
}

/// 用句柄打开，和 NFS 服务收到客户端请求时一样。失败时是错误号。
fn open_handle(mnt: &Path, h: &Handle) -> Result<std::fs::File, i32> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let at = std::fs::File::open(mnt).unwrap();
    // SAFETY: 传入的是上面那个系统调用填好的结构；成功时返回一个新的描述符，只交给这个 `File`。
    unsafe {
        let fd = libc::syscall(
            libc::SYS_open_by_handle_at,
            at.as_raw_fd(),
            h as *const Handle,
            libc::O_RDONLY,
        );
        if fd < 0 {
            Err(std::io::Error::last_os_error().raw_os_error().unwrap())
        } else {
            Ok(std::fs::File::from_raw_fd(fd as i32))
        }
    }
}

#[test]
fn file_handles_stay_valid_after_a_restart() {
    use std::io::Read;
    const CAP_DAC_READ_SEARCH: u32 = 2;
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    if !has_capability(CAP_DAC_READ_SEARCH) {
        eprintln!("用句柄打开文件要有 CAP_DAC_READ_SEARCH（以 root 运行），跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let (mnt, disk) = (dir.path().join("mnt"), dir.path().join("disk"));
    std::fs::create_dir(&mnt).unwrap();
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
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
            &path,
        ],
    );
    let child = mount(&db, &mnt);
    std::fs::create_dir_all(mnt.join("a/b")).unwrap();
    std::fs::write(mnt.join("a/b/f"), b"hello").unwrap();
    std::fs::write(mnt.join("deleted"), b"x").unwrap();
    std::fs::write(mnt.join("outside"), b"x").unwrap();
    let [root, a, b, f, deleted, outside] =
        ["", "a", "a/b", "a/b/f", "deleted", "outside"].map(|p| handle_of(&mnt.join(p)));
    std::fs::remove_file(mnt.join("deleted")).unwrap();
    unmount(&mnt, child);

    let read = |h: &Handle| -> Result<String, i32> {
        let mut s = String::new();
        open_handle(&mnt, h)?.read_to_string(&mut s).unwrap();
        Ok(s)
    };
    let child = mount(&db, &mnt);
    assert_eq!(read(&f).as_deref(), Ok("hello"));
    for h in [&root, &a, &b] {
        assert!(open_handle(&mnt, h).unwrap().metadata().unwrap().is_dir());
    }
    assert_eq!(read(&deleted), Err(libc::ESTALE));
    unmount(&mnt, child);

    // 只挂载 a：里面的照样找得到，外面的（包括整个文件系统的根）找不到。
    let child = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["mount", "--subtree", "/a"])
            .arg(&mnt)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_until("挂上子目录", || is_mounted(&mnt));
    assert_eq!(read(&f).as_deref(), Ok("hello"));
    assert!(open_handle(&mnt, &b).is_ok());
    assert_eq!(read(&outside), Err(libc::ESTALE));
    assert_eq!(open_handle(&mnt, &a).unwrap_err(), libc::ESTALE);
    unmount(&mnt, child);
}

#[test]
fn a_file_deleted_elsewhere_is_reported_as_missing() {
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let (mnt, disk) = (dir.path().join("mnt"), dir.path().join("disk"));
    std::fs::create_dir(&mnt).unwrap();
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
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
            &path,
        ],
    );
    let child = mount(&db, &mnt);
    std::fs::write(mnt.join("f"), b"x").unwrap();
    // 内核还记着这个名字时，在命令行里删掉它。
    assert!(mnt.join("f").exists());
    cli(&db, &["file", "rm", "/f"]);
    let e = std::fs::read(mnt.join("f")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
    unmount(&mnt, child);
}

/// 直接改元数据库里的属主、属组和权限位：普通用户自己做不到，命令行也没有这个操作。
/// 只在没有常驻进程时用。
fn set_owner(db: &Path, name: &str, uid: u32, gid: u32, mode: u32) {
    let sql = format!(
        "UPDATE inode SET uid={uid}, gid={gid}, mode={mode}
         WHERE ino=(SELECT ino FROM dentry WHERE parent=1 AND name='{name}')"
    );
    let meta = filestore_core::meta::Meta::open(db).unwrap();
    assert_eq!(meta.with(|c| Ok(c.execute(&sql, [])?)).unwrap(), 1);
}

#[test]
fn supplementary_groups_count_on_a_mount() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    // SAFETY: 第一次只问个数，第二次缓冲区就是那么大；另外两个调用没有参数。
    let (uid, gid, groups) = unsafe {
        let n = libc::getgroups(0, std::ptr::null_mut());
        let mut v = vec![0; n as usize];
        libc::getgroups(n, v.as_mut_ptr());
        (libc::geteuid(), libc::getegid(), v)
    };
    let Some(&mine) = groups.iter().find(|g| **g != gid) else {
        eprintln!("运行测试的用户没有附加组，跳过");
        return;
    };
    if uid == 0 {
        eprintln!("超级用户不受权限位限制，跳过");
        return;
    }
    // 不属于的组，和别的用户。
    let other = (50_000..)
        .find(|g| !groups.contains(g) && *g != gid)
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let (mnt, disk) = (dir.path().join("mnt"), dir.path().join("disk"));
    std::fs::create_dir(&mnt).unwrap();
    std::fs::create_dir(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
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
            &path,
        ],
    );
    for d in ["/shared", "/closed", "/sticky"] {
        cli(&db, &["file", "mkdir", d]);
    }
    let child = mount(&db, &mnt);
    for f in ["shared-file", "closed-file"] {
        std::fs::write(mnt.join(f), b"before").unwrap();
    }
    std::fs::write(mnt.join("sticky/theirs"), b"x").unwrap();
    unmount(&mnt, child);
    set_owner(&db, "shared", 60_000, mine, 0o2770);
    set_owner(&db, "closed", 60_000, other, 0o2770);
    set_owner(&db, "sticky", 60_000, mine, 0o1770);
    set_owner(&db, "shared-file", 60_000, mine, 0o660);
    set_owner(&db, "closed-file", 60_000, other, 0o660);
    {
        let meta = filestore_core::meta::Meta::open(&db).unwrap();
        let sql =
            "UPDATE inode SET uid=60000 WHERE ino=(SELECT ino FROM dentry WHERE name='theirs')";
        meta.with(|c| Ok(c.execute(sql, [])?)).unwrap();
    }

    let child = mount(&db, &mnt);
    let denied = |r: std::io::Result<()>| {
        let e = r.unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EACCES), "{e}");
    };
    let not_permitted = |r: std::io::Result<()>| {
        let e = r.unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EPERM), "{e}");
    };
    // 靠附加组读、写、新建、改名、删除；新建的归目录的组。
    let s = mnt.join("shared");
    std::fs::write(s.join("a"), b"x").unwrap();
    assert_eq!(std::fs::metadata(s.join("a")).unwrap().gid(), mine);
    std::fs::rename(s.join("a"), s.join("b")).unwrap();
    std::fs::create_dir(s.join("sub")).unwrap();
    assert_eq!(
        std::fs::metadata(s.join("sub")).unwrap().mode() & 0o7000,
        0o2000
    );
    std::fs::remove_file(s.join("b")).unwrap();
    assert_eq!(std::fs::read(mnt.join("shared-file")).unwrap(), b"before");
    std::fs::write(mnt.join("shared-file"), b"after").unwrap();
    setxattr(&mnt.join("shared-file"), "user.k", b"v", 0).unwrap();
    assert_eq!(
        getxattr(&mnt.join("shared-file"), "user.k", 10).unwrap(),
        b"v"
    );
    // 不属于的组照样拦住。
    let c = mnt.join("closed");
    denied(std::fs::write(c.join("a"), b"x"));
    denied(std::fs::read_dir(&c).map(|_| ()));
    denied(std::fs::read(mnt.join("closed-file")).map(|_| ()));
    denied(std::fs::write(mnt.join("closed-file"), b"x"));
    assert_eq!(
        setxattr(&mnt.join("closed-file"), "user.k", b"v", 0),
        Err(libc::EACCES)
    );
    // 组里的人不是属主：不能改权限位和时间；粘滞位的目录里不能删别人的。
    let perm = |m| std::fs::Permissions::from_mode(m);
    not_permitted(std::fs::set_permissions(
        mnt.join("shared-file"),
        perm(0o666),
    ));
    not_permitted(std::fs::remove_file(mnt.join("sticky/theirs")));
    // 自己的文件可以改给附加组，不能改给不属于的组，也不能改属主。
    let f = mnt.join("mine");
    std::fs::write(&f, b"x").unwrap();
    chown(&f, None, Some(mine)).unwrap();
    assert_eq!(std::fs::metadata(&f).unwrap().gid(), mine);
    std::fs::set_permissions(&f, perm(0o2770)).unwrap();
    assert_eq!(std::fs::metadata(&f).unwrap().mode() & 0o7777, 0o2770);
    not_permitted(chown(&f, None, Some(other)));
    not_permitted(chown(&f, Some(60_000), None));
    // 改属组清掉 setgid。
    chown(&f, None, Some(gid)).unwrap();
    assert_eq!(std::fs::metadata(&f).unwrap().mode() & 0o7777, 0o770);
    unmount(&mnt, child);
}

/// 从 `cookie` 接着读目录，最多 `n` 项：像 NFS 服务那样每次重新打开。返回读到的名字和下一次的位置。
fn list_from(dir: &Path, cookie: i64, n: usize) -> (Vec<String>, i64) {
    let c = cstr(dir.to_str().unwrap());
    let mut names = Vec::new();
    // SAFETY: 目录流只在这里用，用完关掉；`readdir` 返回的名字在下一次调用之前拷走。
    unsafe {
        let d = libc::opendir(c.as_ptr());
        assert!(!d.is_null());
        if cookie != 0 {
            libc::seekdir(d, cookie);
        }
        while names.len() < n {
            let e = libc::readdir(d);
            if e.is_null() {
                break;
            }
            let name = std::ffi::CStr::from_ptr((*e).d_name.as_ptr());
            names.push(name.to_str().unwrap().to_string());
        }
        let at = libc::telldir(d);
        libc::closedir(d);
        (names, at)
    }
}

#[test]
fn deleting_and_creating_while_listing_skips_nothing() {
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let mnt = dir.path().join("mnt");
    std::fs::create_dir(&mnt).unwrap();
    create_fs(&db, &[]);
    let child = mount(&db, &mnt);
    let d = mnt.join("d");
    std::fs::create_dir(&d).unwrap();
    const N: usize = 700;
    for i in 0..N {
        std::os::unix::fs::symlink("x", d.join(format!("old{i}"))).unwrap();
    }
    let (mut seen, mut at) = (Vec::new(), 0);
    loop {
        let (page, next) = list_from(&d, at, 50);
        if page.is_empty() {
            break;
        }
        for n in page.iter().filter(|n| n.starts_with("old")) {
            std::fs::remove_file(d.join(n)).unwrap();
        }
        std::os::unix::fs::symlink("x", d.join(format!("new{at}"))).unwrap();
        at = next;
        seen.extend(page);
        assert!(seen.len() < 2 * N, "列不完");
    }
    for n in [".", ".."] {
        assert_eq!(seen.iter().filter(|s| *s == n).count(), 1);
    }
    assert_eq!(seen.iter().filter(|s| s.starts_with("old")).count(), N);
    // 不重新打开、边列边删也一样；倒回开头看得到打开之后新建的。
    let c = cstr(d.to_str().unwrap());
    // SAFETY: 目录流只在这里用，用完关掉。
    unsafe {
        let stream = libc::opendir(c.as_ptr());
        let count = || {
            let mut n = 0;
            while !libc::readdir(stream).is_null() {
                n += 1;
            }
            n
        };
        let before = count();
        std::os::unix::fs::symlink("x", d.join("later")).unwrap();
        libc::rewinddir(stream);
        assert_eq!(count(), before + 1);
        libc::closedir(stream);
    }
    std::fs::remove_dir_all(&d).unwrap();
    unmount(&mnt, child);
}

#[test]
fn a_dead_mount_left_by_a_killed_service_is_replaced_at_the_next_start() {
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("conf");
    let (m, n) = (dir.path().join("a b"), dir.path().join("n"));
    let (db, other) = (dir.path().join("fs.db"), dir.path().join("other.db"));
    for d in [&m, &n] {
        std::fs::create_dir(d).unwrap();
    }
    for d in [&db, &other] {
        create_fs(d, &[]);
        cli(d, &["file", "mkdir", "/inside"]);
    }
    let run = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .env("FILESTORE_CONFIG_DIR", &conf)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    };
    let serve = || {
        let child = Stop(
            Command::new(env!("CARGO_BIN_EXE_filestore"))
                .arg("--db")
                .arg(&db)
                .args(["serve", "--listen", "127.0.0.1:0"])
                .env("FILESTORE_CONFIG_DIR", &conf)
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        wait_until("常驻进程起来", || {
            dir.path().join("fs.db.daemon.addr").exists()
        });
        child
    };
    // 被强杀的进程来不及卸载：挂载点还在，访问它报“没有连接”。
    let kill = |mut child: Stop| {
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        std::fs::remove_file(dir.path().join("fs.db.daemon.addr")).unwrap();
        let e = std::fs::read_dir(&m).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOTCONN), "{e}");
    };
    let paths = [&m, &n].map(|p| p.to_str().unwrap());
    let child = serve();
    for p in paths {
        run(&["mount", p, "--auto-mount"]);
    }
    assert!(m.join("inside").exists());
    kill(child);

    // 其中一个断开之后被撤掉，换上了别的文件系统：不是断开的，不能动它。
    let st = Command::new("fusermount3")
        .args(["-u", "-z"])
        .arg(&n)
        .status();
    assert!(st.unwrap().success());
    let foreign = mount(&other, &n);

    let child = serve();
    wait_until("重新挂上", || m.join("inside").exists());
    let listed = run(&["mounts"]);
    let line = |p: &str| {
        listed
            .lines()
            .find(|l| l.starts_with(p))
            .unwrap()
            .to_string()
    };
    assert!(line(paths[0]).contains("  已挂载"), "{listed}");
    assert!(line(paths[1]).contains("  没有挂上"), "{listed}");
    let mounts_at = |p: &Path| {
        // 路径里的空格在挂载表里写成 `\040`。
        let p = p.to_str().unwrap().replace(' ', "\\040");
        let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        table
            .lines()
            .filter(|l| l.split(' ').nth(4) == Some(&p))
            .count()
    };
    assert_eq!((mounts_at(&m), mounts_at(&n)), (1, 1));
    unmount(&n, foreign);

    // 断开的挂载点上，用户自己再挂载也一样。
    kill(child);
    let child = mount(&db, &m);
    wait_until("换掉断开的", || m.join("inside").exists());
    assert_eq!(mounts_at(&m), 1);
    unmount(&m, child);
}

#[test]
fn every_thread_of_the_service_is_marked_as_writing_out_data_when_allowed() {
    const CAP_SYS_RESOURCE: u32 = 24;
    // 内核 `linux/sched.h` 里的 PF_MEMALLOC_NOIO：要内存时不等别的数据写出去。
    const NO_IO: u64 = 0x0008_0000;
    if !has_capability(CAP_SYS_RESOURCE) {
        eprintln!("要有 CAP_SYS_RESOURCE（以 root 运行），跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    create_fs(&db, &[]);
    let child = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["serve", "--listen", "127.0.0.1:0"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until("常驻进程起来", || {
        dir.path().join("fs.db.daemon.addr").exists()
    });
    let tasks = std::fs::read_dir(format!("/proc/{}/task", child.0.id())).unwrap();
    let flags: Vec<u64> = tasks
        .map(|t| {
            let stat = std::fs::read_to_string(t.unwrap().path().join("stat")).unwrap();
            // 名字在括号里，可能有空格；括号后面第 7 项是标志。
            let after = stat.rsplit_once(") ").unwrap().1;
            after.split(' ').nth(6).unwrap().parse().unwrap()
        })
        .collect();
    assert!(flags.len() > 1);
    assert!(flags.iter().all(|f| f & NO_IO != 0), "{flags:x?}");
}

/// 另一个进程能不能拿到这个文件的锁（不等）：`flock`，或者 `fcntl` 锁住从 `start` 起的 10 个字节。
fn another_process_can_lock(path: &Path, start: Option<i64>) -> bool {
    let c = cstr(path.to_str().unwrap());
    // SAFETY: 子进程里只做系统调用，做完直接退出，不碰别的线程可能拿着的锁。
    unsafe {
        let pid = libc::fork();
        if pid == 0 {
            let fd = libc::open(c.as_ptr(), libc::O_RDWR);
            let r = match start {
                None => libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB),
                Some(start) => lock_range(fd, start),
            };
            libc::_exit(if fd < 0 { 2 } else { (r != 0) as i32 });
        }
        let mut status = 0;
        assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) < 2);
        libc::WEXITSTATUS(status) == 0
    }
}

fn lock_range(fd: i32, start: i64) -> i32 {
    // SAFETY: 全零的 `flock` 是合法的值，内核只读它。
    unsafe {
        let mut l: libc::flock = std::mem::zeroed();
        l.l_type = libc::F_WRLCK as i16;
        l.l_whence = libc::SEEK_SET as i16;
        l.l_start = start;
        l.l_len = 10;
        libc::fcntl(fd, libc::F_SETLK, &l)
    }
}

/// 文件锁由内核在一个挂载之内管，本程序不参与。同一个文件系统的两个挂载之间互相看不见，设计里写明了；
/// 这里一起测，免得说明和实际不一致。
#[test]
fn file_locks_work_between_processes_on_one_mount() {
    use std::os::fd::AsRawFd;
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let (m, n) = (dir.path().join("m"), dir.path().join("n"));
    for d in [&m, &n] {
        std::fs::create_dir(d).unwrap();
    }
    create_fs(&db, &[]);
    let child = mount(&db, &m);
    let f = m.join("f");
    std::fs::write(&f, b"").unwrap();
    let open = || {
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true).open(&f).unwrap()
    };
    assert!(another_process_can_lock(&f, None) && another_process_can_lock(&f, Some(0)));
    let held = open();
    // SAFETY: 描述符开着。
    assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    assert!(!another_process_can_lock(&f, None));
    cli(&db, &["mount", n.to_str().unwrap()]);
    assert!(another_process_can_lock(&n.join("f"), None), "两个挂载之间");
    cli(&db, &["umount", n.to_str().unwrap()]);
    drop(held);
    // `flock` 的锁跟着打开的文件：并行的测试刚启动、还没运行起来的子进程也短暂拿着它。
    wait_until("放开的锁别人拿得到", || {
        another_process_can_lock(&f, None)
    });

    let held = open();
    assert_eq!(lock_range(held.as_raw_fd(), 0), 0);
    assert!(!another_process_can_lock(&f, Some(5)));
    assert!(another_process_can_lock(&f, Some(10)), "没有重叠的一段");
    drop(held);
    assert!(another_process_can_lock(&f, Some(0)));
    unmount(&m, child);
}

/// 在单独的线程里换成普通用户 `id`（用户和组同一个编号）做 `f`：只换这个线程的，别的线程不变。
fn as_user<T: Send>(id: u32, f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| {
        let work = move || {
            // SAFETY: 直接的系统调用只改这个线程的身份（C 库的函数会改全部线程的），没有指针被写。
            unsafe {
                let none = std::ptr::null::<libc::gid_t>();
                assert_eq!(libc::syscall(libc::SYS_setgroups, 0, none), 0);
                assert_eq!(libc::syscall(libc::SYS_setresgid, id, id, id), 0);
                assert_eq!(libc::syscall(libc::SYS_setresuid, id, id, id), 0);
            }
            f()
        };
        s.spawn(work).join().unwrap()
    })
}

/// 一个常驻进程，两个挂载，别的用户都能访问。
fn two_mounts_for_everyone(dir: &Path) -> (Stop, PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let db = dir.join("fs.db");
    let (m, n) = (dir.join("m"), dir.join("n"));
    for d in [&m, &n] {
        std::fs::create_dir(d).unwrap();
    }
    create_fs(&db, &[]);
    let child = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["serve", "--listen", "127.0.0.1:0"])
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until("常驻进程起来", || {
        dir.join("fs.db.daemon.addr").exists()
    });
    for d in [&m, &n] {
        cli(&db, &["mount", d.to_str().unwrap(), "--allow-other"]);
    }
    (child, db, m, n)
}

type Change = fn(&std::fs::File) -> std::io::Result<()>;

/// 打开着文件，属主在另一个挂载上被改掉：内核还记着原来的属主，不会重新来取，不能因此让他接着改。
#[test]
fn a_former_owner_cannot_change_an_open_file_through_another_mount() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
    const CAP_SETUID: u32 = 7;
    if !fuse_available() || !has_capability(CAP_SETUID) {
        eprintln!("没有 FUSE，或者不能换用户（要以 root 运行），跳过");
        return;
    }
    const OLD: u32 = 1000;
    const NEW: u32 = 2000;
    let dir = tempfile::tempdir().unwrap();
    let (child, db, m, n) = two_mounts_for_everyone(dir.path());
    fn mode(file: &std::fs::File, m: u32) -> std::io::Result<()> {
        file.set_permissions(std::fs::Permissions::from_mode(m))
    }
    // 改普通文件的属主时内核会先重新取一次属性，所以每样各用一个没有动过的。
    let ways: [(&str, bool, Change); 6] = [
        ("chmod", false, |f| mode(f, 0o666)),
        ("times", false, |f| {
            f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(5))
        }),
        ("dir-chmod", true, |f| mode(f, 0o777)),
        ("dir-owner", true, |f| {
            std::os::unix::fs::fchown(f, Some(OLD), None)
        }),
        ("dir-group", true, |f| {
            std::os::unix::fs::fchown(f, None, Some(OLD))
        }),
        ("owner", false, |f| {
            std::os::unix::fs::fchown(f, Some(OLD), None)
        }),
    ];
    let held = ways.map(|(name, dir, change)| {
        let p = m.join(name);
        if dir {
            std::fs::create_dir(&p).unwrap();
        } else {
            std::fs::write(&p, b"x").unwrap();
        }
        chown(&p, Some(OLD), Some(OLD)).unwrap();
        let file = as_user(OLD, || std::fs::File::open(&p).unwrap());
        as_user(OLD, || mode(&file, 0o640)).unwrap();
        (name, file, change)
    });
    for (name, ..) in &held {
        chown(n.join(name), Some(NEW), Some(NEW)).unwrap();
    }
    // 比属性缓存的时间长：靠缓存过期是等不来的。
    std::thread::sleep(Duration::from_millis(1500));
    for (name, file, change) in &held {
        let e = as_user(OLD, || change(file));
        assert_eq!(
            e.map_err(|e| e.raw_os_error()),
            Err(Some(libc::EPERM)),
            "{name}"
        );
        let now = std::fs::metadata(n.join(name)).unwrap();
        let state = (now.uid(), now.gid(), now.mode() & 0o7777);
        assert_eq!(state, (NEW, NEW, 0o640), "{name}");
        assert_ne!(now.mtime(), 5);
    }
    let f = m.join("f");
    std::fs::write(&f, b"x").unwrap();
    chown(&f, Some(NEW), Some(NEW)).unwrap();
    let open = |id| {
        as_user(id, || {
            std::fs::File::options().write(true).open(&f).unwrap()
        })
    };
    // 现在的属主照常。
    let theirs = open(NEW);
    as_user(NEW, || mode(&theirs, 0o660)).unwrap();
    // 不是属主、靠权限位能写的照常写和截断，内核顺带清掉 setuid 也不受影响。
    chown(&f, Some(NEW), Some(OLD)).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o6770)).unwrap();
    as_user(OLD, || std::fs::write(&f, b"by group")).unwrap();
    assert_eq!(std::fs::read(&f).unwrap(), b"by group");
    let now = std::fs::metadata(&f).unwrap();
    assert_eq!(now.mode() & 0o7777, 0o770);
    drop((held, theirs));
    for d in [&m, &n] {
        cli(&db, &["umount", d.to_str().unwrap()]);
    }
    drop(child);
}

/// 在别的入口改的属性，不用等内核缓存的过期就看得到。
#[test]
fn attributes_changed_elsewhere_show_up_without_waiting_for_the_cache() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    let (m, n, sub) = (
        dir.path().join("m"),
        dir.path().join("n"),
        dir.path().join("sub"),
    );
    for d in [&m, &n, &sub, &disk] {
        std::fs::create_dir(d).unwrap();
    }
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
    let add = ["location", "add", "--enable", "d1", "--driver", "local-dir"];
    cli(&db, &[&add[..], &["-c", &path]].concat());
    let child = mount(&db, &m);
    std::fs::create_dir(m.join("d")).unwrap();
    std::fs::write(m.join("d/f"), b"x").unwrap();
    cli(&db, &["mount", n.to_str().unwrap()]);
    cli(&db, &["mount", "--subtree", "/d", sub.to_str().unwrap()]);

    let perm = |p: &Path, m| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    };
    // 缓存 1 秒过期。刚取来的属性在半秒之内变了，就不是等到过期的；机器忙时半秒可能不够，多试几次。
    let soon = |what: &str, seen: &Path, change: &dyn Fn(u32), value: &dyn Fn() -> u32| {
        for i in 0..8 {
            std::thread::sleep(Duration::from_millis(1100));
            std::fs::metadata(seen).unwrap();
            let fetched = Instant::now();
            change(i);
            while fetched.elapsed() < Duration::from_millis(500) {
                if value() == i {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        panic!("{what}：等到缓存过期才看得到");
    };
    let mode = |p: &Path| std::fs::metadata(p).unwrap().mode() & 0o7;
    let (mf, nf, sf) = (m.join("d/f"), n.join("d/f"), sub.join("f"));
    soon("另一个挂载", &mf, &|i| perm(&nf, 0o600 + i), &|| {
        mode(&mf)
    });
    soon(
        "子目录的挂载",
        &sf,
        &|i| perm(&mf, 0o600 + i),
        &|| mode(&sf),
    );
    // 子目录的挂载的根，在它那里的编号和别处不一样。
    let md = m.join("d");
    soon("子目录的根", &sub, &|i| perm(&md, 0o700 + i), &|| {
        mode(&sub)
    });
    let write = |i: u32| std::fs::write(&nf, vec![b'x'; i as usize]).unwrap();
    let size = || std::fs::metadata(&mf).unwrap().len() as u32;
    soon("写入", &mf, &write, &size);
    // 命令行转给常驻进程做的。
    let mkdir = |i| cli(&db, &["file", "mkdir", &format!("/d/{i}")]);
    let subdirs = || std::fs::metadata(&md).unwrap().nlink() as u32 - 2;
    soon("命令行", &md, &mkdir, &|| subdirs().wrapping_sub(1));
    for d in [&n, &sub] {
        cli(&db, &["umount", d.to_str().unwrap()]);
    }
    unmount(&m, child);
}

/// 断开的旧挂载里面还挂着别的文件系统：不能连它们一起撤掉，要说明是哪些、怎么办。
#[test]
fn a_dead_mount_with_live_mounts_inside_is_left_alone() {
    const CAP_SYS_ADMIN: u32 = 21;
    if !fuse_available() || !has_capability(CAP_SYS_ADMIN) {
        eprintln!("没有 FUSE，或者不能挂载别的文件系统（要以 root 运行），跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let m = dir.path().join("m");
    std::fs::create_dir(&m).unwrap();
    create_fs(&db, &[]);
    let mut child = mount(&db, &m);
    let inside = m.join("a/b");
    std::fs::create_dir_all(&inside).unwrap();
    let st = Command::new("mount")
        .args(["-t", "tmpfs", "none"])
        .arg(&inside)
        .status();
    assert!(st.unwrap().success());
    std::fs::write(inside.join("f"), b"still here").unwrap();
    let mut held = std::fs::File::open(inside.join("f")).unwrap();
    child.0.kill().unwrap();
    child.0.wait().unwrap();

    let mut again = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .arg("mount")
            .arg(&m)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    wait_until("没有挂上就退出", || {
        again.0.try_wait().unwrap().is_some()
    });
    assert!(!again.0.wait().unwrap().success());
    let mut said = String::new();
    let stderr = again.0.stderr.take().unwrap();
    std::io::Read::read_to_string(&mut { stderr }, &mut said).unwrap();
    assert!(said.contains(inside.to_str().unwrap()), "{said}");
    let command = format!("umount -l {}", m.display());
    assert!(said.contains(&command), "{said}");
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(table.contains(inside.to_str().unwrap()), "{table}");
    let mut s = String::new();
    std::io::Read::read_to_string(&mut held, &mut s).unwrap();
    assert_eq!(s, "still here");

    // 照说的做，就能再挂上。
    drop(held);
    let st = Command::new("umount").arg("-l").arg(&m).status();
    assert!(st.unwrap().success());
    let child = mount(&db, &m);
    assert!(inside.is_dir());
    unmount(&m, child);
}

/// 打开着的文件在别处改了内容、长度没变：只读的挂载和选了“内容保持最新”的挂载接着读就读得到新的，
/// 自己用内存映射改了、还没写出去的那部分不丢。
#[test]
fn contents_changed_elsewhere_are_read_through_a_file_that_stays_open() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    const PAGE: usize = 4096;
    let dir = tempfile::tempdir().unwrap();
    let (db, disk) = (dir.path().join("fs.db"), dir.path().join("disk"));
    let [plain, fresh, ro] = ["plain", "fresh", "ro"].map(|n| dir.path().join(n));
    for d in [&plain, &fresh, &ro, &disk] {
        std::fs::create_dir(d).unwrap();
    }
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
    let add = ["location", "add", "--enable", "d1", "--driver", "local-dir"];
    cli(&db, &[&add[..], &["-c", &path]].concat());
    let child = mount(&db, &plain);
    cli(&db, &["mount", fresh.to_str().unwrap(), "--fresh-contents"]);
    cli(&db, &["mount", ro.to_str().unwrap(), "--read-only"]);

    let size = 4 * PAGE;
    std::fs::write(plain.join("f"), vec![b'0'; size]).unwrap();
    let open = |d: &Path| std::fs::File::open(d.join("f")).unwrap();
    let readers = [("内容保持最新", open(&fresh)), ("只读", open(&ro))];
    let read = |f: &std::fs::File| {
        let mut b = vec![0; size];
        f.read_exact_at(&mut b, 0).unwrap();
        b
    };
    // 每次改之前都读一遍，让内核缓存着旧的。
    let changed = |how: &str, change: &dyn Fn(), new: &[u8]| {
        for (_, f) in &readers {
            read(f);
        }
        change();
        for (what, f) in &readers {
            wait_until(
                &format!("{how}之后，{what}的挂载读到新的"),
                || read(f) == new,
            );
        }
    };
    let elsewhere = std::fs::File::options().write(true).open(plain.join("f"));
    let elsewhere = elsewhere.unwrap();
    let mut now = vec![b'0'; size];
    now[PAGE..PAGE + 3].copy_from_slice(b"new");
    let write = || elsewhere.write_all_at(b"new", PAGE as u64).unwrap();
    changed("在别的挂载上改", &write, &now);

    let local = dir.path().join("local");
    std::fs::write(&local, vec![b'2'; size]).unwrap();
    let put = || {
        cli(
            &db,
            &["file", "put", "/f", "--file", local.to_str().unwrap()],
        )
    };
    changed("用命令行换掉", &put, &vec![b'2'; size]);

    // 在“内容保持最新”的挂载上用内存映射改第一页，不写出去；别处改第三页。
    let mapped = std::fs::File::options()
        .read(true)
        .write(true)
        .open(fresh.join("f"))
        .unwrap();
    // SAFETY: 映射的长度和文件一样，用完解除，之后不再用这个指针。
    unsafe {
        let p = libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            mapped.as_raw_fd(),
            0,
        );
        assert_ne!(p, libc::MAP_FAILED);
        p.cast::<u8>().write_bytes(b'm', PAGE);
        elsewhere
            .write_all_at(b"elsewhere", 2 * PAGE as u64)
            .unwrap();
        let mut now = vec![b'2'; size];
        now[..PAGE].fill(b'm');
        now[2 * PAGE..2 * PAGE + 9].copy_from_slice(b"elsewhere");
        wait_until("映射着的文件读到两边的改动", || {
            read(&mapped) == now
        });
        assert_eq!(std::slice::from_raw_parts(p.cast::<u8>(), size), now);
        assert_eq!(libc::msync(p, size, libc::MS_SYNC), 0);
        assert_eq!(libc::munmap(p, size), 0);
        assert_eq!(std::fs::read(plain.join("f")).unwrap(), now);
    }
    drop((mapped, readers, elsewhere));

    let list = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .arg("mounts")
        .output()
        .unwrap();
    let list = String::from_utf8(list.stdout).unwrap();
    let line = list.lines().find(|l| l.contains(fresh.to_str().unwrap()));
    assert!(line.unwrap().contains("内容保持最新"), "{list}");
    for d in [&fresh, &ro] {
        cli(&db, &["umount", d.to_str().unwrap()]);
    }
    unmount(&plain, child);
}

/// 几个文件同时一小段一小段地顺着读：内容都对，每个 object 只取大约一次，不是每一段都整个重取。
#[test]
fn sequential_reads_do_not_fetch_the_same_object_over_and_over() {
    if !fuse_available() {
        eprintln!("跳过：没有 /dev/fuse 或 fusermount3");
        return;
    }
    const MIB: usize = 1 << 20;
    let dir = tempfile::tempdir().unwrap();
    let (db, mnt, disk) = (
        dir.path().join("fs.db"),
        dir.path().join("mnt"),
        dir.path().join("disk"),
    );
    std::fs::create_dir_all(&mnt).unwrap();
    std::fs::create_dir_all(&disk).unwrap();
    create_fs(&db, &[]);
    let path = format!("path={}", disk.display());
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
            &path,
        ],
    );
    let content =
        |n: usize| -> Vec<u8> { (0..10 * MIB).map(|i| (i / 977 + n * 31) as u8).collect() };
    let child = mount(&db, &mnt);
    for n in 0..2 {
        std::fs::write(mnt.join(format!("f{n}")), content(n)).unwrap();
    }
    unmount(&mnt, child);

    // 重新挂载，内核里没有这些文件的缓存。
    let child = mount(&db, &mnt);
    let fetched = || -> usize {
        let io = std::fs::read_to_string(format!("/proc/{}/io", child.0.id())).unwrap();
        let line = io.lines().find_map(|l| l.strip_prefix("rchar: ")).unwrap();
        line.parse().unwrap()
    };
    let before = fetched();
    std::thread::scope(|s| {
        for n in 0..2 {
            let file = mnt.join(format!("f{n}"));
            s.spawn(move || {
                use std::io::Read;
                let mut f = std::fs::File::open(file).unwrap();
                let (mut got, mut part) = (Vec::new(), vec![0; 100_000]);
                loop {
                    let k = f.read(&mut part).unwrap();
                    if k == 0 {
                        break;
                    }
                    got.extend_from_slice(&part[..k]);
                }
                assert!(got == content(n), "f{n} 的内容不对");
            });
        }
    });
    // 每一段都重取的话是 1 GiB 以上。
    let read = fetched() - before;
    assert!(
        read < 100 * MIB,
        "读 20 MiB 从存储位置取了 {} MiB",
        read / MIB
    );
    unmount(&mnt, child);
}
