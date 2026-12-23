//! 用真的 rclone 和一个本机目录当远端，走一遍存储约定、租约、传到一半崩溃。没有装 rclone（或者太旧）
//! 时跳过，并说明。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use filestore_core::storage::contract;
use filestore_core::storage::external::{ExternalStore, Registry};
use filestore_core::storage::managed::ManagedStore;
use filestore_core::storage::{Config, LocationId, ObjectId, ObjectStore, StorageError};

/// 1.64 起才会先传成 `.partial` 再改名。
fn rclone_is_usable() -> bool {
    let out = std::process::Command::new("rclone").arg("version").output();
    let version = out.ok().and_then(|o| {
        let text = String::from_utf8_lossy(&o.stdout).to_string();
        let v = text.lines().next()?.split_once(" v1.")?.1.to_string();
        v.split('.').next()?.parse::<u32>().ok()
    });
    match version {
        Some(v) if v >= 64 => true,
        Some(v) => {
            eprintln!("跳过：rclone 1.{v} 太旧，要 1.64 或更新的");
            false
        }
        None => {
            eprintln!("跳过：这台机器上没有 rclone");
            false
        }
    }
}

/// 一台“机器”：它自己的本机配置目录，装好、启用了驱动。
fn machine(base: &Path) -> Registry {
    let own = base.join("drivers/rclone");
    std::fs::create_dir_all(&own).unwrap();
    let exe = Path::new(env!("CARGO_BIN_EXE_filestore-driver-rclone"));
    std::fs::copy(exe, own.join(exe.file_name().unwrap())).unwrap();
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("driver.json");
    std::fs::copy(manifest, own.join("driver.json")).unwrap();
    let r = Registry::new(Ok(base.to_path_buf()));
    let seen = r.get("rclone").unwrap().fingerprint.unwrap();
    r.enable("rclone", &seen).unwrap();
    r
}

const ID: LocationId = LocationId([9; 16]);

fn oid(n: u8) -> ObjectId {
    ObjectId([n; 16])
}

fn config(path: &Path) -> Config {
    Config::new()
        .with("remote", "disk")
        .with("path", path.to_str().unwrap())
}

fn open(machine: &Registry, path: &Path) -> ExternalStore {
    let driver = machine.external("rclone").unwrap();
    driver.open_store(&config(path)).unwrap()
}

fn attention(r: Result<(), StorageError>) -> String {
    match r {
        Err(StorageError::NeedsAttention(m)) => m,
        other => panic!("应当是需要处理：{other:?}"),
    }
}

fn eventually<T>(what: &str, f: impl Fn() -> Option<T>) -> T {
    let begun = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(begun.elapsed() < Duration::from_secs(60), "等不到：{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn partials(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            out.extend(partials(&e.path()));
        } else if e.file_name().to_string_lossy().ends_with(".partial") {
            out.push(e.path());
        }
    }
    out
}

/// 一个测试从头走到尾：驱动从环境变量里得到 rclone 的设置，几个测试同时改环境变量会互相影响。
#[test]
fn the_rclone_driver_on_a_real_rclone() {
    if !rclone_is_usable() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("rclone.conf");
    std::fs::write(&empty, "").unwrap();
    // SAFETY: 这个文件里只有这一个测试，这时还没有别的线程在读环境变量。
    unsafe {
        std::env::set_var("RCLONE_CONFIG", &empty);
        std::env::set_var("RCLONE_CONFIG_DISK_TYPE", "local");
    }
    let here = machine(&dir.path().join("here"));
    let there = machine(&dir.path().join("there"));

    keeps_the_contract(&here, &dir.path().join("contract"));
    a_location_that_cannot_be_attached_is_not_created(&here, &dir.path().join("refused"));
    only_one_instance_at_a_time(&here, &there, &dir.path().join("shared"));
    a_remote_that_vanished_is_not_missing_objects(&here, &dir.path().join("vanishing"));
    a_long_list_of_snapshots_is_read_whole(&here, &dir.path().join("listed"));

    // SAFETY: 上面的都做完了，它们的线程已经结束。
    unsafe { std::env::set_var("RCLONE_BWLIMIT", "1M") };
    let interrupted = dir.path().join("interrupted");
    an_interrupted_upload_leaves_nothing_behind(&here, &interrupted);
    #[cfg(target_os = "linux")]
    rclone_never_outlives_the_driver(&dir.path().join("orphan"));

    unsafe {
        std::env::remove_var("RCLONE_BWLIMIT");
        std::env::set_var("DRIVER_RCLONE_LEASE_SECONDS", "2");
    }
    a_lease_taken_over_takes_this_side_offline(&here, &dir.path().join("taken"));
}

fn keeps_the_contract(here: &Registry, path: &Path) {
    let driver = here.external("rclone").unwrap();
    let mut out = Vec::new();
    let good = contract::run(
        &contract::Subject::<ExternalStore> {
            open: &|| driver.open_store(&config(path)).map(Arc::new),
            crash: Some(ExternalStore::crash),
            claim: Some(ExternalStore::claim_unchecked),
            folder: Some(path),
            stopped: &|| false,
            left: &Mutex::default(),
        },
        2_000_000,
        &mut |n, o| out.push((n.to_string(), o.clone())),
    );
    assert!(good, "{out:#?}");
    assert!(!path.exists(), "清理之后不留东西");
}

fn a_location_that_cannot_be_attached_is_not_created(here: &Registry, path: &Path) {
    std::fs::create_dir(path).unwrap();
    let lease = path.join(".lease");
    std::fs::write(&lease, r#"{"owner":"someone else","until":99999999999}"#).unwrap();
    let s = open(here, path);
    assert!(attention(s.init(ID)).contains("另一台机器"));
    assert!(!path.join(".location").exists());
    // 占着的走了之后能重新添加。
    std::fs::remove_file(&lease).unwrap();
    s.init(ID).unwrap();
    s.close().unwrap();
}

fn only_one_instance_at_a_time(here: &Registry, there: &Registry, path: &Path) {
    let first = open(here, path);
    first.init(ID).unwrap();
    first.put(oid(1), b"mine").unwrap();
    // 同一台机器上的另一个实例，和另一台机器。
    let same = open(here, path);
    let e = attention(same.claim(ID));
    assert!(e.contains(filestore_core::storage::BUSY), "{e}");
    let other = open(there, path);
    let e = attention(other.claim(ID));
    assert!(e.contains("另一台机器"), "{e}");
    // 崩溃之后自己马上能接着用，不用等租约到期。
    first.crash();
    eventually("崩溃之后又能用", || first.get(oid(1)).ok());
    assert!(other.claim(ID).is_err());
    // 正常放开之后，别的机器马上能接手。
    first.close().unwrap();
    assert!(!path.join(".lease").exists());
    other.claim(ID).unwrap();
    assert_eq!(other.get(oid(1)).unwrap(), b"mine");
    other.close().unwrap();
}

fn a_remote_that_vanished_is_not_missing_objects(here: &Registry, path: &Path) {
    let s = open(here, path);
    s.init(ID).unwrap();
    s.put(oid(1), b"x").unwrap();
    let away = path.with_extension("away");
    std::fs::rename(path, &away).unwrap();
    assert_eq!(s.get(oid(1)), Err(StorageError::IdentityMismatch));
    assert_eq!(s.identity_from_device(), Ok(None));
    std::fs::rename(&away, path).unwrap();
    assert_eq!(s.get(oid(1)).unwrap(), b"x");
    s.close().unwrap();
}

/// 列表长了，rclone 的回答里没有长度。
fn a_long_list_of_snapshots_is_read_whole(here: &Registry, path: &Path) {
    let s = open(here, path);
    s.init(ID).unwrap();
    let mut names: Vec<String> = (0..60).map(|n| format!("some-snapshot-{n:03}")).collect();
    std::fs::create_dir(path.join("metadata")).unwrap();
    for n in &names {
        std::fs::write(path.join("metadata").join(n), b"x").unwrap();
    }
    let mut seen = s.list_snapshots().unwrap();
    seen.sort();
    names.sort();
    assert_eq!(seen, names);
    s.close().unwrap();
}

fn an_interrupted_upload_leaves_nothing_behind(here: &Registry, path: &Path) {
    let s = open(here, path);
    s.init(ID).unwrap();
    let data = vec![7u8; 8 << 20];
    std::thread::scope(|scope| {
        let writing = scope.spawn(|| s.put(oid(1), &data));
        eventually("上传了一部分", || {
            (!partials(path).is_empty()).then_some(())
        });
        s.crash();
        assert!(writing.join().unwrap().is_err());
    });
    assert!(!partials(path).is_empty(), "这时应当留着半个文件");
    // 再接入时清掉；没有写完的读不到，可以重新写。
    eventually("崩溃之后又能用", || s.identity_from_device().ok());
    assert_eq!(partials(path), Vec::<PathBuf>::new());
    assert_eq!(s.get(oid(1)), Err(StorageError::NotFound));
    s.put(oid(1), b"again").unwrap();
    assert_eq!(s.get(oid(1)).unwrap(), b"again");
    s.close().unwrap();
}

/// 直接按协议和驱动说话：FileStore 在它正上传时没了（管道两头都断）、它自己被强行结束，都不留下
/// rclone。
#[cfg(target_os = "linux")]
fn rclone_never_outlives_the_driver(base: &Path) {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    let children = |pid: u32| -> Vec<String> {
        let list = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
        list.split_whitespace().map(str::to_string).collect()
    };
    // 僵尸进程的 cmdline 是空的。
    let gone =
        |pid: &str| std::fs::read(format!("/proc/{pid}/cmdline")).map_or(true, |b| b.is_empty());
    for round in 0..6 {
        let state = base.join(format!("state{round}"));
        std::fs::create_dir_all(&state).unwrap();
        let mut driver = Command::new(env!("CARGO_BIN_EXE_filestore-driver-rclone"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut to = driver.stdin.take().unwrap();
        let mut from = BufReader::new(driver.stdout.take().unwrap());
        // 慢的时候先说“还在做”，等到真正的回答。
        let mut answer = || loop {
            let mut line = String::new();
            assert!(from.read_line(&mut line).unwrap() > 0, "驱动退出了");
            if !line.contains("\"progress\"") {
                assert!(line.contains("\"ok\":true"), "{line}");
                break;
            }
        };
        let settings = config(&base.join(format!("place{round}")))
            .0
            .iter()
            .map(|(k, v)| (k.clone(), v.clone().into()))
            .collect::<serde_json::Map<_, _>>();
        let open = serde_json::json!({"id": 1, "op": "open", "protocol": 1, "settings": settings,
            "state_dir": state.to_str().unwrap()});
        writeln!(to, "{open}").unwrap();
        answer();
        writeln!(to, r#"{{"id":2,"op":"init","location":"{ID}"}}"#).unwrap();
        answer();
        let rclone = children(driver.id());
        assert_eq!(rclone.len(), 1);
        // 大小不一：有的正好在回答，有的还在传。
        for n in 0..6u8 {
            let body = vec![n; 20_000 << (n * 2).min(6)];
            let (id, object, len) = (3 + u32::from(n), oid(n), body.len());
            writeln!(
                to,
                r#"{{"id":{id},"op":"put","object":"{object}","body":{len}}}"#
            )
            .unwrap();
            to.write_all(&body).unwrap();
        }
        std::thread::sleep(Duration::from_millis(100 * round));
        if round == 5 {
            driver.kill().unwrap();
        }
        drop(from);
        drop(to);
        driver.wait().unwrap();
        eventually("rclone 也结束", || gone(&rclone[0]).then_some(()));
    }
}

fn a_lease_taken_over_takes_this_side_offline(here: &Registry, path: &Path) {
    let s = Arc::new(open(here, path));
    s.init(ID).unwrap();
    s.put(oid(1), b"x").unwrap();
    let far = 1u64 << 40;
    std::fs::write(
        path.join(".lease"),
        format!("{{\"owner\":\"someone else\",\"until\":{far}}}"),
    )
    .unwrap();
    // 进行中的说明原因；之后驱动退出、再启动时接入不上，存储位置就判定离线了。
    let m = ManagedStore::new(ID, s.clone(), Default::default());
    let health = m.health();
    eventually("判定离线", || {
        let _ = m.put(oid(2), b"y");
        let _ = m.delete(oid(2));
        m.check();
        health.offline_for()
    });
    // 机器很忙时，重新启动、再被拒绝要的时间可能超过等标记的时限，判定离线时记下的就不是这个原因。
    eventually("说明是被接手了", || match s.get(oid(1)) {
        Err(e) => e.to_string().contains("另一台机器").then_some(()),
        Ok(_) => panic!("被接手之后还读得到"),
    });
    // 还占着时不算又能访问了；对方放开之后算，能重新接入。
    m.probe_device(true);
    m.check();
    assert!(!health.reachable());
    assert!(path.join(".lease").exists(), "别人的租约不能删");
    std::fs::remove_file(path.join(".lease")).unwrap();
    eventually("又能访问了", || {
        m.check();
        (health.own_in_a_row() >= 3).then_some(())
    });
    s.close().unwrap();
    let again = open(here, path);
    again.claim(ID).unwrap();
    assert_eq!(again.get(oid(1)).unwrap(), b"x");
    again.close().unwrap();
}
