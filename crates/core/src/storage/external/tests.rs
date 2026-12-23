//! 用两个 Python 写的驱动测：仓库里的例子（`drivers/example-dir`），和一个专门捣乱的。没有装
//! Python 的机器上跳过。

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
use crate::storage::contract;
use crate::storage::{LocationId, ObjectId};

/// 这台机器上的 Python 叫什么；没有就跳过用它的测试。
fn python() -> Option<&'static str> {
    let found = ["python3", "python"].into_iter().find(|p| {
        std::process::Command::new(p)
            .args(["-c", "import sys; sys.exit(sys.version_info < (3, 8))"])
            .status()
            .is_ok_and(|s| s.success())
    });
    if found.is_none() {
        eprintln!("跳过：这台机器上没有 Python 3.8 或更新的");
    }
    found
}

/// 捣乱的驱动：身份标记和 object 放在目录里，按配置项 `mode` 在某一步出错。
const NAUGHTY: &str = r#"
import json, os, subprocess, sys, time
import helper
open("cwd", "w").close()
out = sys.stdout.buffer
mode = root = secret = None
held = None
def say(**m):
    body = m.pop("content", None)
    if body is not None: m["body"] = len(body)
    out.write(json.dumps(m).encode() + b"\n" + (body or b"")); out.flush()
def once():
    # 只捣乱一次：之后重新启动的照常。
    flag = os.path.join(root, "done")
    if os.path.exists(flag): return False
    open(flag, "w").close(); return True
while line := sys.stdin.buffer.readline():
    r = json.loads(line); body = sys.stdin.buffer.read(r.get("body", 0)); i, op = r["id"], r["op"]
    if op == "open":
        mode, root = r["settings"]["mode"], r["settings"]["path"]
        secret = r["settings"].get("token")
        open(os.path.join(root, "started"), "a").write("x")
        if mode == "no-open": time.sleep(1000)
        if mode == "dies": print("cannot find the cloud", file=sys.stderr); sys.exit(3)
        if mode == "child":
            p = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(1000)"])
            open(os.path.join(root, "child"), "w").write(str(p.pid))
        say(id=i, ok=True, protocol=2 if mode == "version" else 1,
            max_object_size=1000 if mode == "small" else 1 << 25); continue
    if op == "close":
        if mode == "stays":
            while True: time.sleep(1)
        say(id=i, ok=True); break
    marker = os.path.join(root, ".location")
    path = os.path.join(root, r.get("object", ""))
    if op == "identity":
        open("asked", "a").write("x")
        say(id=i, ok=True, location=open(marker).read() if os.path.exists(marker) else None)
    elif op == "init":
        open(marker, "w").write(r["location"])
        if mode.startswith("lost") and once(): os._exit(1)
        say(id=i, ok=True)
    elif op == "uninit" and mode != "lost-for-good": os.remove(marker); say(id=i, ok=True)
    elif op == "claim": say(id=i, ok=True)
    elif op == "put":
        if mode == "hang" and once(): time.sleep(1000)
        if mode == "exit" and once(): os._exit(1)
        if mode == "forever" and once():
            while True: say(id=i, progress=True); time.sleep(0.02)
        if mode == "slow": time.sleep(1.2)
        if mode == "late":
            for _ in range(35): say(id=i, progress=True); time.sleep(0.1)
        if mode == "nonsense": say(id=i, error="not-found"); continue
        if mode == "leaks":
            print("token is " + secret, file=sys.stderr, flush=True)
            say(id=i, error="needs-attention", message="refused " + secret); continue
        if mode == "leaks-late":
            # 密钥正好在各处截断的地方。
            n = int(r["object"][:2], 16)
            if n == 1: say(id=i, error="needs-attention", message="x" * 490 + secret)
            if n == 2: out.write(b"y" * 110 + secret.encode() + b"\n"); out.flush()
            if n >= 3:
                at = {3: 4090, 4: 995, 5: 65530}[n]
                print("z" * at + secret, file=sys.stderr, flush=True); time.sleep(0.2); os._exit(1)
            continue
        open(path, "wb").write(body); say(id=i, ok=True)
    elif op == "get":
        if mode == "hold" and held is None: held = i; continue
        if mode == "garbage" and once(): out.write(b"hello there\n"); out.flush(); continue
        if mode == "stranger" and once(): say(id=i + 77, ok=True); continue
        if mode == "huge" and once(): say(id=i, ok=True, body=1 << 40); continue
        if mode == "long" and once(): out.write(b"x" * 200000); out.flush(); continue
        if mode == "half" and once(): out.write(b'{"id":%d,"ok":true,"body":10}\nabc' % i); out.flush(); os._exit(0)
        if mode == "empty-handed" and once(): say(id=i, ok=True); continue
        # 不看是不是整个目录都不见了。
        if not os.path.exists(path): say(id=i, error="not-found"); continue
        say(id=i, ok=True, content=open(path, "rb").read())
        if held: say(id=held, ok=True, content=b"held"); held = None
    else: say(id=i, error="unsupported")
"#;

struct Rig {
    _dir: tempfile::TempDir,
    registry: Registry,
    disk: PathBuf,
}

fn timing() -> Timing {
    Timing {
        open: Duration::from_secs(20),
        silent: Duration::from_millis(2500),
        total: Duration::from_secs(6),
        probe: Duration::from_secs(10),
        claim: Duration::from_secs(10),
        stop: Duration::from_secs(1),
        pause: Duration::from_millis(50),
        pause_max: Duration::from_millis(400),
    }
}

/// 装上一个驱动，还没有启用。
fn rig(id: &str, manifest: &str, program: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let own = dir.path().join("config/drivers").join(id);
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("driver.json"), manifest).unwrap();
    std::fs::write(own.join("driver.py"), program).unwrap();
    std::fs::write(own.join("helper.py"), "").unwrap();
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    let mut registry = Registry::new(Ok(dir.path().join("config")));
    registry.timing = timing();
    Rig {
        registry,
        disk,
        _dir: dir,
    }
}

fn naughty(python: &str) -> Rig {
    naughty_doing(python, 4)
}

/// 说自己同时做 `concurrency` 件事。
fn naughty_doing(python: &str, concurrency: usize) -> Rig {
    let manifest = format!(
        r#"{{"id":"naughty","name":"捣乱的","version":"1","protocol":1,"concurrency":{concurrency},"command":["{python}","{{dir}}/driver.py"],
        "settings":[{{"key":"path","kind":"path","required":true}},{{"key":"mode","kind":"text"}},
        {{"key":"token","kind":"secret"}}]}}"#
    );
    let r = rig("naughty", &manifest, NAUGHTY);
    r.enable("naughty");
    r
}

const ID: LocationId = LocationId([9; 16]);

fn oid(n: u8) -> ObjectId {
    ObjectId([n; 16])
}

impl Rig {
    fn enable(&self, id: &str) {
        let seen = self.registry.get(id).unwrap().fingerprint.unwrap();
        self.registry.enable(id, &seen).unwrap();
    }

    fn config(&self, mode: &str) -> Config {
        Config::new()
            .with("path", self.disk.to_str().unwrap())
            .with("mode", mode)
    }

    fn open(&self, mode: &str) -> Result<ExternalStore, StorageError> {
        self.registry
            .external("naughty")
            .unwrap()
            .open_store(&self.config(mode))
    }

    fn ready(&self, mode: &str) -> ExternalStore {
        let s = self.open(mode).unwrap();
        s.init(ID).unwrap();
        s
    }

    /// 读过几次身份标记。
    fn asked(&self) -> usize {
        let base = self.registry.base.as_ref().unwrap();
        std::fs::read(base.join("driver-state/naughty/asked")).map_or(0, |b| b.len())
    }

    fn started(&self) -> usize {
        std::fs::read(self.disk.join("started")).map_or(0, |b| b.len())
    }
}

/// 失败过的驱动过一会儿就恢复。
fn recovers<T>(what: &str, f: impl Fn() -> Result<T, StorageError>) -> T {
    let begun = Instant::now();
    loop {
        match f() {
            Ok(v) => return v,
            Err(e) if begun.elapsed() > Duration::from_secs(20) => panic!("{what}：{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn transient(r: Result<Vec<u8>, StorageError>) -> String {
    match r {
        Err(StorageError::Transient(m)) => m,
        other => panic!("应当是临时错误：{other:?}"),
    }
}

/// 装好、启用了仓库里的例子，先按 `changes` 改掉几处。
fn example(python: &str, changes: &[(&str, &str)]) -> Rig {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../drivers/example-dir");
    let read = |n: &str| std::fs::read_to_string(source.join(n)).unwrap();
    // 不同机器上 Python 的名字不同。
    let manifest = read("driver.json")
        .replace("[\"python3\"", &format!("[\"{python}\""))
        .replace("[\"python\"", &format!("[\"{python}\""));
    let (mut manifest, mut program) = (manifest, read("driver.py"));
    for (from, to) in changes {
        assert!(manifest.contains(from) || program.contains(from), "{from}");
        (manifest, program) = (manifest.replace(from, to), program.replace(from, to));
    }
    let mut r = rig("example-dir", &manifest, &program);
    r.registry.timing = Timing {
        pause: Duration::from_millis(50),
        ..Default::default()
    };
    r.enable("example-dir");
    r
}

fn open_example(r: &Rig, place: &Path) -> ExternalStore {
    let config = Config::new().with("path", place.to_str().unwrap());
    let driver = r.registry.external("example-dir").unwrap();
    driver.open_store(&config).unwrap()
}

type Outcomes = Vec<(String, contract::Outcome)>;

/// 有一项不对就不再做后面的：说明问题就够了。
fn tested(r: &Rig, place: &Path) -> (bool, Outcomes) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let failed = AtomicBool::new(false);
    let driver = r.registry.external("example-dir").unwrap();
    let config = Config::new().with("path", place.to_str().unwrap());
    let mut out = Vec::new();
    let good = contract::run(
        &contract::Subject::<ExternalStore> {
            open: &|| driver.open_store(&config).map(Arc::new),
            crash: Some(ExternalStore::crash),
            claim: Some(ExternalStore::claim_unchecked),
            folder: Some(place),
            stopped: &|| failed.load(Ordering::SeqCst),
            left: &Mutex::default(),
        },
        8 << 20,
        &mut |n, o| {
            failed.fetch_or(o.is_err(), Ordering::SeqCst);
            out.push((n.to_string(), o.clone()));
        },
    );
    (good, out)
}

#[test]
fn the_example_driver_keeps_the_contract_even_when_it_is_killed_in_the_middle() {
    let Some(python) = python() else { return };
    let r = example(python, &[]);
    let place = r.disk.join("sub");
    let (good, out) = tested(&r, &place);
    assert!(good, "{out:#?}");
    assert_eq!(out.len(), 16, "{out:#?}");
    assert!(!place.exists(), "清理之后不留东西");
}

/// 例子里去掉一处要紧的，测试都要看得出来。
#[test]
fn the_contract_finds_out_a_driver_that_leaves_something_out() {
    let Some(python) = python() else { return };
    let direct = [(
        "    create(object_path(request), lambda f: f.write(body))\n",
        "    path = object_path(request)\n    make_dir(os.path.dirname(path), top=root)\n    \
         if os.path.exists(path): raise Refuse(\"already-exists\")\n    \
         with open(path, \"wb\") as f: f.write(body)\n",
    )];
    // 写得慢，像写到网络上的，写一个要一秒多：本机的盘写这一下太短，不一定撞得上。
    let slowly = (
        "as f: f.write(body)",
        "as f:\n        import time\n        for i in range(0, len(body), 1 << 19): \
         f.write(body[i:i + (1 << 19)]); f.flush(); time.sleep(0.08)",
    );
    let one = ("\"concurrency\": 8", "\"concurrency\": 1");
    let same_id = "if marker() != request[\"location\"]:\n        raise Refuse(\"identity-mismatch\")\n    lock()";
    for (what, changes, found_by) in [
        ("直接写在最终的名字上", &[direct[0], slowly][..], "正在写的"),
        // 一次只做一件事的，写的时候读不了：靠在不同的时刻结束它。
        (
            "同上，一次一件",
            &[direct[0], slowly, one],
            // 小的正好在打开文件之后被结束时，前一项就看出来了。
            "崩溃",
        ),
        ("不看是哪个 id", &[(same_id, "lock()")], "别的 id 接入不上"),
        (
            "不独占",
            &[("            raise Refuse(\"busy\")", "            return")],
            "另一个实例",
        ),
    ] {
        let r = example(python, changes);
        let (good, out) = tested(&r, &r.disk.join("sub"));
        assert!(!good, "{what}：{out:#?}");
        let step = out.iter().find(|(_, o)| o.is_err()).unwrap();
        assert!(step.0.contains(found_by), "{what}：{out:#?}");
    }
}

#[test]
fn nothing_runs_before_it_was_enabled_or_after_it_changed() {
    let Some(python) = python() else { return };
    let r = naughty(python);
    r.registry.disable("naughty").unwrap();
    let why = |r: &Rig| r.registry.external("naughty").err().unwrap();
    assert!(why(&r).contains("没有启用"), "{}", why(&r));
    r.registry.list().unwrap();
    assert_eq!(r.started(), 0);

    r.enable("naughty");
    let s = r.ready("ok");
    assert_eq!(r.started(), 1);
    // 用了自己目录里的模块、往当前目录写了东西，都不算程序变了。
    assert_eq!(
        r.registry.get("naughty").unwrap().state,
        DriverState::Enabled
    );
    let base = r.registry.base.clone().unwrap();
    assert!(base.join("driver-state/naughty/cwd").exists());
    // 程序变了：列表里看得出来，正在运行的照常，重新启动时拒绝。
    let program = r.registry.dir().unwrap().join("naughty/driver.py");
    let old = std::fs::read(&program).unwrap();
    let seen = r.registry.get("naughty").unwrap().fingerprint.unwrap();
    std::fs::write(&program, [&old[..], b"# new\n"].concat()).unwrap();
    std::fs::write(program.with_file_name("extra"), "").unwrap();
    let state = r.registry.get("naughty").unwrap().state;
    let what = "（改了 driver.py，多了 extra）";
    assert_eq!(state, DriverState::Changed(what.into()));
    assert!(why(&r).contains("重新启用") && why(&r).contains(what));
    assert_eq!(s.identity(), Ok(Some(ID)));
    s.crash();
    std::thread::sleep(Duration::from_millis(100));
    match s.identity() {
        Err(StorageError::NeedsAttention(e)) => assert!(e.contains(what), "{e}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(r.started(), 1);
    // 给用户看过的是原来那份：不能启用成现在这份。
    assert!(r.registry.enable("naughty", &seen).is_err());
    r.enable("naughty");
    assert_eq!(
        r.registry.get("naughty").unwrap().state,
        DriverState::Enabled
    );
}

/// 说明文件里写了 `network` 的，读写都当作经过网络：几份副本读哪份都行时先读别的。
#[test]
fn the_network_flag_of_a_driver_is_what_its_locations_say_about_themselves() {
    let Some(python) = python() else { return };
    for (flag, network) in [("", false), (r#""network":true,"#, true)] {
        let manifest = format!(
            r#"{{"id":"naughty","name":"n","version":"1","protocol":1,{flag}
            "command":["{python}","{{dir}}/driver.py"],
            "settings":[{{"key":"path","kind":"path","required":true}},{{"key":"mode","kind":"text"}}]}}"#
        );
        let r = rig("naughty", &manifest, NAUGHTY);
        r.enable("naughty");
        assert_eq!(r.open("ok").unwrap().network(), network);
    }
}

#[test]
fn a_file_of_enabled_drivers_that_cannot_be_read_enables_nothing() {
    let r = rig("naughty", "{}", "");
    assert!(matches!(
        r.registry.get("naughty").unwrap().state,
        DriverState::Broken(_)
    ));
    let file = r.registry.base.clone().unwrap().join(ENABLED_FILE);
    std::fs::write(&file, "something else\n").unwrap();
    assert!(r.registry.list().unwrap_err().contains("第 1 行"));
    assert!(r.registry.disable("naughty").is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "something else\n");
}

#[test]
fn a_driver_that_hangs_dies_or_talks_nonsense_fails_the_call_and_is_started_again() {
    let Some(python) = python() else { return };
    for mode in ["hang", "exit", "forever"] {
        let r = naughty(python);
        let s = r.ready(mode);
        let begun = Instant::now();
        transient(s.put(oid(1), b"x").map(|()| Vec::new()));
        assert!(begun.elapsed() < Duration::from_secs(12), "{mode}");
        recovers(mode, || s.put(oid(2), b"y"));
        assert_eq!(s.get(oid(2)).unwrap(), b"y", "{mode}");
        assert_eq!(r.started(), 2, "{mode}");
    }
    for mode in [
        "garbage",
        "stranger",
        "huge",
        "long",
        "half",
        "empty-handed",
    ] {
        let r = naughty(python);
        let s = r.ready(mode);
        s.put(oid(1), b"data").unwrap();
        let why = transient(s.get(oid(1)));
        assert!(!why.is_empty());
        assert_eq!(recovers(mode, || s.get(oid(1))), b"data", "{mode}");
    }
}

#[test]
fn a_driver_that_does_not_open_properly_is_refused_with_the_reason() {
    let Some(python) = python() else { return };
    for (mode, why) in [
        ("no-open", "没有回应"),
        ("version", "协议版本是 2"),
        ("small", "太小"),
        ("dies", "cannot find the cloud"),
    ] {
        let mut r = naughty(python);
        if mode == "no-open" {
            r.registry.timing.open = Duration::from_millis(800);
        }
        let begun = Instant::now();
        let e = r.open(mode).err().unwrap().to_string();
        assert!(e.contains(why), "{mode}：{e}");
        assert!(begun.elapsed() < Duration::from_secs(25), "{mode}");
        let noted = r.registry.get("naughty").unwrap().last_error.unwrap();
        assert!(noted.0.contains(why), "{mode}：{}", noted.0);
    }
}

#[test]
fn an_error_that_makes_no_sense_is_only_a_temporary_failure() {
    let Some(python) = python() else { return };
    let r = naughty(python);
    let e = transient(r.ready("nonsense").put(oid(1), b"x").map(|()| Vec::new()));
    assert!(e.contains("说不通"), "{e}");
}

#[test]
fn a_call_that_reports_progress_is_waited_for_and_a_slow_one_does_not_hold_up_others() {
    let Some(python) = python() else { return };
    let r = naughty(python);
    // 一共 3.5 秒，超过“没有回应”的 2.5 秒。
    r.ready("late").put(oid(1), b"x").unwrap();

    let mut r = naughty(python);
    r.registry.timing.silent = Duration::from_secs(20);
    let s = r.ready("hold");
    s.put(oid(1), b"one").unwrap();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| s.get(oid(1)));
        while !s.current().unwrap().waiting() {
            std::thread::sleep(Duration::from_millis(5));
        }
        // 第二个先答完，第一个才得到回答。
        assert_eq!(s.get(oid(1)).unwrap(), b"one");
        assert_eq!(first.join().unwrap().unwrap(), b"held");
    });
}

#[test]
fn a_driver_that_does_one_thing_at_a_time_is_neither_killed_nor_taken_for_lost() {
    use crate::storage::managed::ManagedStore;
    let Some(python) = python() else { return };
    // 四个一起写，每个 1.2 秒：排在后面的等的时间超过“没有回应”的 2.5 秒。
    let r = naughty_doing(python, 1);
    let s = r.ready("slow");
    std::thread::scope(|scope| {
        for n in 1..=4 {
            let s = &s;
            scope.spawn(move || s.put(oid(n), b"x").unwrap());
        }
    });
    assert_eq!(r.started(), 1);

    // 写着一个要 3.5 秒的，后面还排着别的：等不到标记（最多等 1 秒）不算访问不到，轮到时先读标记。
    let r = naughty_doing(python, 1);
    let s = Arc::new(r.ready("late"));
    let m = ManagedStore::new(ID, s.clone(), Default::default());
    let before = r.asked();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| m.put(oid(1), b"x"));
        while !s.current().unwrap().waiting() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let second = scope.spawn(|| m.put(oid(2), b"x"));
        for _ in 0..3 {
            m.check();
            assert_eq!(m.health().last_error(), None);
        }
        // 第一个做完之后先读标记，再做第二个：第二个还要 3.5 秒。
        first.join().unwrap().unwrap();
        while r.asked() == before {
            assert!(!second.is_finished());
            std::thread::sleep(Duration::from_millis(5));
        }
        second.join().unwrap().unwrap();
    });
    assert_eq!(r.started(), 1);
}

#[test]
fn a_location_swapped_while_the_driver_was_down_is_not_used() {
    let Some(python) = python() else { return };
    let r = naughty(python);
    let s = r.ready("ok");
    s.crash();
    std::fs::write(r.disk.join(".location"), "0b".repeat(16)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(s.put(oid(1), b"x"), Err(StorageError::IdentityMismatch));
    assert!(!r.disk.join(oid(1).to_string()).exists());
}

#[test]
fn an_object_is_only_missing_when_the_location_is_still_there() {
    let Some(python) = python() else { return };
    let r = naughty(python);
    let s = r.ready("ok");
    let before = r.asked();
    for n in 1..=5 {
        assert_eq!(s.get(oid(n)), Err(StorageError::NotFound));
    }
    assert_eq!(r.asked(), before + 1, "不是每个 object 都去核对一次");
    s.close().unwrap();

    let s = r.open("ok").unwrap();
    s.claim(ID).unwrap();
    s.put(oid(1), b"x").unwrap();
    let away = r.disk.with_extension("away");
    std::fs::rename(&r.disk, &away).unwrap();
    std::fs::create_dir(&r.disk).unwrap();
    assert_eq!(s.get(oid(1)), Err(StorageError::IdentityMismatch));
    std::fs::remove_dir(&r.disk).unwrap();
    std::fs::rename(&away, &r.disk).unwrap();
    assert_eq!(s.get(oid(1)).unwrap(), b"x");
}

/// 例子不能把“整个目录不见了”说成“没有这个 object”，也不能在那里重新建一个。
/// Windows 上挪不走正在用的目录（里面的锁文件开着）。
#[cfg(unix)]
#[test]
fn the_example_driver_does_not_go_on_without_its_directory() {
    let Some(python) = python() else { return };
    let r = example(python, &[]);
    let place = r.disk.join("sub");
    let s = open_example(&r, &place);
    s.init(ID).unwrap();
    s.put(oid(1), b"x").unwrap();
    let away = r.disk.join("away");
    std::fs::rename(&place, &away).unwrap();
    // 整个不见了，和只剩空的挂载点。
    for empty in [false, true] {
        if empty {
            std::fs::create_dir(&place).unwrap();
        }
        let raw = |op, body| s.call(op, store::object(oid(1)), body, 100).err();
        for r in [
            raw("get", None),
            raw("delete", None),
            raw("put", Some(b"y".to_vec())),
        ] {
            let e = r.unwrap().to_string();
            assert!(e.contains("身份标记"), "{e}");
        }
        assert_eq!(place.exists(), empty);
        assert!(!place.join("object").exists());
    }
    std::fs::remove_dir(&place).unwrap();
    std::fs::rename(&away, &place).unwrap();
    assert_eq!(s.get(oid(1)).unwrap(), b"x");
}

/// 目录成为存储位置之前里面就有的，接入时的清理和撤销新建都不动。
#[test]
fn the_example_driver_leaves_alone_what_was_there_before() {
    let Some(python) = python() else { return };
    let r = example(python, &[]);
    let theirs = [
        "incoming/photo.jpg",
        "object/photos/a.jpg",
        "metadata/notes",
    ];
    for f in theirs {
        let f = r.disk.join(f);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "theirs").unwrap();
    }
    let ours = r.disk.join("incoming/example-dir.0a");
    let s = open_example(&r, &r.disk);
    s.init(ID).unwrap();
    std::fs::write(&ours, "half").unwrap();
    s.close().unwrap();
    let s = open_example(&r, &r.disk);
    s.claim(ID).unwrap();
    assert!(!ours.exists());
    s.uninit(ID).unwrap();
    for f in theirs {
        assert!(r.disk.join(f).exists(), "{f}");
    }
    assert!(!r.disk.join(".location").exists() && !r.disk.join(".lock").exists());
}

/// 写下了身份标记、没来得及回答就退出了：不能让再添加时说“已被某个文件系统使用”，又不说怎么办。
#[test]
fn a_marker_left_by_an_answer_that_was_lost_is_taken_back() {
    let Some(python) = python() else { return };
    let r = naughty(python);
    let meta = crate::meta::Meta::open_memory().unwrap();
    let add = |mode: &str| {
        let clock = crate::clock::SystemClock;
        crate::locations::add(&meta, &r.registry, &clock, "x", "naughty", r.config(mode))
    };
    let marker = r.disk.join(".location");
    let e = add("lost").unwrap_err().to_string();
    assert!(e.contains("已经撤掉") && !marker.exists(), "{e}");
    // 驱动撤不掉的：说清楚删什么。
    std::fs::remove_file(r.disk.join("done")).unwrap();
    let e = add("lost-for-good").unwrap_err().to_string();
    let left = std::fs::read_to_string(&marker).unwrap();
    assert!(e.contains(".location") && e.contains(&left), "{e}");
    let e = add("lost").unwrap_err().to_string();
    assert!(e.contains(&left), "{e}");
    std::fs::remove_file(&marker).unwrap();
    add("lost").unwrap();
}

#[test]
fn stopping_does_not_wait_for_a_driver_that_will_not_leave() {
    let Some(python) = python() else { return };
    let r = naughty(python);
    let s = r.ready("stays");
    let begun = Instant::now();
    s.close().unwrap();
    assert!(begun.elapsed() < Duration::from_secs(4));
    assert_eq!(s.get(oid(1)), Err(StorageError::Unavailable));
    assert_eq!(r.started(), 1);

    // 一次只做一件事、正忙着的：轮不到它放开，也只等这么久。
    let mut r = naughty_doing(python, 1);
    r.registry.timing.silent = Duration::from_secs(30);
    let s = r.ready("hang");
    std::thread::scope(|scope| {
        let writing = scope.spawn(|| s.put(oid(1), b"x"));
        while !s.current().unwrap().waiting() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let begun = Instant::now();
        s.close().unwrap();
        assert!(begun.elapsed() < Duration::from_secs(4));
        assert!(writing.join().unwrap().is_err());
    });
}

#[cfg(target_os = "linux")]
#[test]
fn processes_the_driver_started_end_with_it() {
    let Some(python) = python() else { return };
    let r = naughty(python);
    let s = r.ready("child");
    let child = std::fs::read_to_string(r.disk.join("child")).unwrap();
    // 僵尸进程的 cmdline 是空的。
    let gone =
        |pid: &str| std::fs::read(format!("/proc/{pid}/cmdline")).map_or(true, |b| b.is_empty());
    let own = s.current().unwrap().pid().unwrap().to_string();
    let begun = Instant::now();
    // 刚换成新程序的一瞬间 cmdline 也是空的。
    while gone(&child) || gone(&own) {
        assert!(begun.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    s.crash();
    let begun = Instant::now();
    while !gone(&child) || !gone(&own) {
        assert!(begun.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn secret_values_are_neither_shown_nor_repeated() {
    let Some(python) = python() else { return };
    let r = naughty(python);
    let config = r.config("leaks").with("token", "hunter2-abc");
    let driver = r.registry.external("naughty").unwrap();
    let s = driver.open_store(&config).unwrap();
    s.init(ID).unwrap();
    match s.put(oid(1), b"x") {
        Err(StorageError::NeedsAttention(m)) => assert_eq!(m, "refused ***"),
        other => panic!("{other:?}"),
    }
    // 正好在截断的地方，或者写在 JSON 里的，也遮得住：看得到开头也不行。
    let secret = "秘hunter\"2-abcdefgh";
    let config = r.config("leaks-late").with("token", secret);
    let s = driver.open_store(&config).unwrap();
    for n in 1..=5 {
        let e = recovers("说出原因", || match s.put(oid(n), b"x") {
            Err(StorageError::Transient(e)) if e.contains("没有在运行") => {
                Err(StorageError::Transient(e))
            }
            Err(e) => Ok(e.to_string()),
            Ok(()) => panic!("{n}"),
        });
        assert!(!e.contains("hunt") && !e.contains('秘'), "{n}：{e}");
    }
    let shown = r.registry.shown_config("naughty", &config);
    assert!(shown.contains(&("token".into(), None)), "{shown:?}");
    assert!(shown.contains(&("mode".into(), Some("leaks-late".into()))));
    // 说明文件不在了就分不清哪些是密钥：都不给。
    let unknown = r.registry.shown_config("gone", &config);
    assert!(unknown.iter().all(|(_, v)| v.is_none()));
}
