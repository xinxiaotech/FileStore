//! 测速：不看真实的快慢，只看量了几轮、什么时候停、有没有留下东西。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::benchmark::{
    self, BenchmarkReport, BenchmarkResult, Limits, Options, Range, Speeds, dir,
};
use crate::clock::{ManualClock, Timestamp};
use crate::data::{DataError, DataLayer, Options as DataOptions};
use crate::events::Events;
use crate::locations::{self, LiveLocations};
use crate::meta::Meta;
use crate::naming::{Fs, ROOT};
use crate::placement::DesiredState;
use crate::storage::memory::{Control, MemoryDriver, Op};
use crate::storage::{Config, Driver, LocationId, ObjectId, ObjectStore, StorageError};
use crate::tasks::{Kind, Origin, Status, Tasks};

const MIB: u64 = 1 << 20;
const LEASE: u64 = 600_000;

struct Rig {
    meta: Arc<Meta>,
    clock: Arc<ManualClock>,
    layer: Arc<DataLayer>,
    live: Arc<LiveLocations>,
    mem: Arc<MemoryDriver>,
}

/// 两个启用的内存存储位置 a、b，不保留空间。
fn rig() -> Rig {
    let mem = Arc::new(MemoryDriver::new());
    let drivers: Vec<Arc<dyn Driver>> = vec![mem.clone()];
    let meta = Arc::new(Meta::open_memory().unwrap());
    meta.init(64 * MIB, 0).unwrap();
    crate::reserve::set_global(&meta, Some(crate::reserve::Reserve::parse("0").unwrap())).unwrap();
    let clock = Arc::new(ManualClock::new(Timestamp(5)));
    for n in ["a", "b"] {
        let config = Config::new().with("name", n);
        locations::add(&meta, &drivers, &*clock, n, "memory", config).unwrap();
        locations::set_desired(&meta, n, DesiredState::Enabled).unwrap();
    }
    let mut attached = locations::attach_all(&meta, &drivers).unwrap();
    let live = Arc::new(LiveLocations::new(meta.clone(), &attached));
    let layer = DataLayer::new(
        meta.clone(),
        std::mem::take(&mut attached.stores),
        clock.clone(),
        DataOptions {
            lease: Duration::from_millis(LEASE),
            ..Default::default()
        },
    )
    .unwrap()
    .with_locations(live.clone());
    Rig {
        meta,
        clock,
        layer: Arc::new(layer),
        live,
        mem,
    }
}

/// 每看一次时间就过去 `step`：一次读写正好花这么久。
fn ticking(step: Duration) -> benchmark::Now {
    let n = AtomicU64::new(0);
    Arc::new(move || step * n.fetch_add(1, Ordering::Relaxed) as u32)
}

fn small() -> Limits {
    Limits {
        probe: 64 << 10,
        large_bytes: 128 << 10,
        small_count: 3,
        ..Default::default()
    }
}

fn quick() -> Options {
    Options {
        limits: Some(small()),
        // 试写显得慢，大块留在 64 KiB。
        now: ticking(Duration::from_millis(200)),
    }
}

impl Rig {
    fn id(&self, name: &str) -> LocationId {
        let all = locations::list(&self.meta).unwrap();
        all.iter().find(|l| l.name == name).unwrap().id
    }

    fn control(&self, name: &str) -> Control {
        self.mem.control(name).unwrap()
    }

    fn test(&self, on: &mut dyn FnMut(usize) -> bool) -> Result<BenchmarkReport, DataError> {
        self.test_with(&quick(), &|| false, on)
    }

    fn test_with(
        &self,
        opts: &Options,
        copying: &dyn Fn() -> bool,
        on: &mut dyn FnMut(usize) -> bool,
    ) -> Result<BenchmarkReport, DataError> {
        let id = self.id("a");
        benchmark::test_location(&self.layer, &self.live, id, opts, copying, &mut |d, _| {
            on(d)
        })
    }

    fn last(&self) -> Option<BenchmarkResult> {
        benchmark::last(&self.meta, self.id("a")).unwrap()
    }

    fn queued(&self) -> u64 {
        self.layer.pending_delete_count().unwrap()
    }

    fn assert_clean(&self) {
        assert_eq!((self.control("a").object_count(), self.queued()), (0, 0));
    }

    fn drop_result(&self) {
        let id = self.id("a");
        self.meta.with(|c| benchmark::forget(c, id)).unwrap();
    }
}

#[test]
fn a_test_leaves_a_result_and_nothing_else() {
    let r = rig();
    let mut steps = Vec::new();
    let report = r
        .test(&mut |d| {
            steps.push(d);
            true
        })
        .unwrap();
    let result = report.result.clone().unwrap();
    assert_eq!((result.rounds, result.large_size), (3, 64 << 10));
    assert!(!result.disturbed && result.stopped.is_none());
    // 内存驱动说不了自己有没有缓存。
    assert!(result.cached);
    assert!(steps.is_sorted() && steps.last() == Some(&12));
    // 每次 200 毫秒：每秒 320 KiB、5 个。
    assert_eq!(
        report.message(),
        "大文件：写入约 0.3 MiB/s，读取约 0.3 MiB/s；小文件（4 KiB）：每秒写入约 5.0 个，\
         读取每个约 200 毫秒。比较慢，适合放不常读写的数据，比如备份。\
         读的速度可能来自系统缓存，比盘实际的快"
    );
    assert_eq!(r.last(), Some(result));
    r.assert_clean();
}

#[test]
fn a_slow_location_gets_fewer_and_smaller_writes() {
    let r = rig();
    let opts = Options {
        limits: None,
        now: ticking(Duration::from_secs(3)),
    };
    let mut calls = 0;
    let report = r
        .test_with(&opts, &|| false, &mut |_| {
            calls += 1;
            true
        })
        .unwrap();
    let result = report.result.unwrap();
    // 一轮：大块写、读各两次，小块写、读各一次，共 18 秒。三轮之后过了 40 秒也不多做。
    assert_eq!((result.rounds, result.large_size), (3, MIB));
    assert_eq!(calls, 1 + 3 * 6 + 1);

    let opts = Options {
        limits: None,
        now: ticking(Duration::from_secs(30)),
    };
    let result = r.test_with(&opts, &|| false, &mut |_| true).unwrap().result;
    let result = result.unwrap();
    assert_eq!((result.rounds, result.stopped), (1, None));
    r.assert_clean();
}

#[test]
fn a_fast_location_is_tested_with_objects_as_large_as_files_use() {
    let r = rig();
    let opts = Options {
        limits: Some(Limits {
            large_bytes: 8 * MIB,
            rounds: 1,
            ..small()
        }),
        now: ticking(Duration::from_millis(1)),
    };
    let result = r.test_with(&opts, &|| false, &mut |_| true).unwrap().result;
    assert_eq!(result.unwrap().large_size, 8 * MIB);
}

#[test]
fn cancelling_at_any_point_cleans_up_and_keeps_the_last_result() {
    let r = rig();
    r.test(&mut |_| true).unwrap();
    let last = r.last();
    for stop_at in 0..40 {
        let mut n = 0;
        let report = r
            .test(&mut |_| {
                n += 1;
                n <= stop_at
            })
            .unwrap();
        if report.result.is_none() {
            r.assert_clean();
            assert_eq!(r.last(), last);
        }
    }
}

#[test]
fn an_error_stops_it_and_does_not_take_the_location_offline() {
    let r = rig();
    let broken = StorageError::Transient("坏了".into());
    r.control("a").fail_next(Op::Put, broken.clone(), 1);
    let e = r.test(&mut |_| true).unwrap_err().to_string();
    assert_eq!(e, "没有测成：临时错误：坏了");
    assert_eq!(r.last(), None);
    r.assert_clean();

    // 测完一轮之后才出错：量到的留着。
    let c = r.control("a");
    let mut failed = false;
    let report = r
        .test(&mut |d| {
            if d == 4 && !std::mem::replace(&mut failed, true) {
                c.fail_next(Op::Put, broken.clone(), 1);
            }
            true
        })
        .unwrap();
    let result = report.result.unwrap();
    assert_eq!(result.rounds, 1);
    assert_eq!(
        result.notes().last().unwrap(),
        "只测完 1 轮就停下了：临时错误：坏了"
    );
    assert_eq!(r.last(), Some(result));
    r.assert_clean();
    assert!(r.live.health_of(r.id("a")).unwrap().online());
}

#[test]
fn content_that_comes_back_different_fails_the_test() {
    let r = rig();
    let c = r.control("a");
    let e = r
        .test(&mut |d| {
            if d == 1 {
                for id in c.object_ids() {
                    c.overwrite_directly(id, vec![0; 64 << 10]);
                }
            }
            true
        })
        .unwrap_err();
    assert!(e.to_string().contains("读回来的内容和刚写的不同"), "{e}");
    r.assert_clean();
}

#[test]
fn what_an_offline_location_keeps_is_reclaimed_when_it_is_back() {
    let r = rig();
    let c = r.control("a");
    let e = r
        .test(&mut |d| {
            if d == 1 {
                c.set_offline(true);
            }
            true
        })
        .unwrap_err();
    assert!(e.to_string().contains("不可用"), "{e}");
    assert_eq!(c.object_count(), 2);
    // 写过的还记着，马上到期；一次读、一次删没有成功，不够判定离线。
    assert_eq!(r.queued(), 2);
    assert!(r.live.health_of(r.id("a")).unwrap().online());
    c.set_offline(false);
    r.layer.reclaim().unwrap();
    r.assert_clean();
}

#[test]
fn what_a_crash_leaves_is_reclaimed_after_the_lease() {
    let r = rig();
    let id = r.id("a");
    // 进程在写了一个之后被杀掉：只登记、没有清理。
    let ids = r.layer.register_scratch(id, 3).unwrap();
    let store = r.live.managed_of(id).unwrap();
    store.put(ids[0], b"speed").unwrap();
    assert_eq!(r.layer.reclaim().unwrap(), 0);
    r.clock.advance(Duration::from_millis(LEASE + 1));
    r.layer.reclaim().unwrap();
    r.assert_clean();
}

#[test]
fn a_test_paused_for_too_long_stops_instead_of_reading_deleted_data() {
    let r = rig();
    let now = Arc::new(Mutex::new(Duration::ZERO));
    let opts = {
        let now = now.clone();
        Options {
            limits: Some(small()),
            now: Arc::new(move || {
                let mut t = now.lock().unwrap();
                *t += Duration::from_millis(200);
                *t
            }),
        }
    };
    // 隔一会儿续一次期，就不会被回收。
    let wait = |ms: u64| {
        *now.lock().unwrap() += Duration::from_millis(ms);
        r.clock.advance(Duration::from_millis(ms));
        r.layer.reclaim().unwrap();
    };
    let report = r.test_with(&opts, &|| false, &mut |_| {
        wait(LEASE / 2);
        true
    });
    assert_eq!(report.unwrap().result.unwrap().rounds, 3);
    let mut paused = false;
    let e = r
        .test_with(&opts, &|| false, &mut |d| {
            if d == 1 && !std::mem::replace(&mut paused, true) {
                wait(LEASE * 2);
            }
            true
        })
        .unwrap_err();
    assert!(e.to_string().contains("停得太久"), "{e}");
    r.assert_clean();
}

#[test]
fn it_needs_room_beyond_the_reserve_and_stops_when_that_is_gone() {
    let r = rig();
    let id = r.id("a");
    let c = r.control("a");
    let need = Limits::default().round_bytes();
    let reserve = crate::reserve::Reserve::parse(&(100 * MIB).to_string()).unwrap();
    locations::set_reserve(&r.meta, "a", Some(reserve)).unwrap();
    c.set_capacity(Some(100 * MIB + need - 1));
    let e = r.test(&mut |_| true).unwrap_err().to_string();
    assert!(e.contains("空间不够") && e.contains("保留空间"), "{e}");
    c.set_capacity(Some(100 * MIB + need));
    r.test(&mut |_| true).unwrap();

    // 测到一半别的程序写满了盘。
    r.drop_result();
    let live = r.live.clone();
    let e = r
        .test(&mut |d| {
            if d == 1 {
                c.set_capacity(Some(100 * MIB));
                live.managed_of(id).unwrap().stat().unwrap();
            }
            true
        })
        .unwrap_err();
    assert!(e.to_string().contains("空间不够了"), "{e}");
    r.assert_clean();
    assert_eq!(r.last(), None);
}

#[test]
fn only_a_location_that_may_be_written_to_is_tested() {
    let r = rig();
    for (desired, why) in [
        (DesiredState::ReadOnly, "只读"),
        (DesiredState::Drained, "排空"),
        (DesiredState::Offline, "下线"),
    ] {
        locations::set_desired(&r.meta, "a", desired).unwrap();
        let e = r.test(&mut |_| true).unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
    }
    // 测的时候改成只读：停下，照样清理。
    locations::set_desired(&r.meta, "a", DesiredState::Enabled).unwrap();
    let e = r
        .test(&mut |d| {
            if d == 1 {
                locations::set_desired(&r.meta, "a", DesiredState::ReadOnly).unwrap();
                r.live.invalidate();
            }
            true
        })
        .unwrap_err();
    assert!(e.to_string().contains("只读"), "{e}");
    r.assert_clean();
    // 刚添加、还没启用的可以测。
    r.meta
        .with(|c| Ok(c.execute("UPDATE location SET desired='pending'", [])?))
        .unwrap();
    r.test(&mut |_| true).unwrap();
}

#[test]
fn other_use_is_told_and_copying_makes_it_give_way() {
    let r = rig();
    let store = r.live.managed_of(r.id("a")).unwrap();
    let mut n = 0u8;
    let mut other = |d: usize| {
        if d >= 5 {
            n += 1;
            store.put(ObjectId([n; 16]), b"x").unwrap();
        }
        true
    };
    let result = r.test(&mut other).unwrap().result.unwrap();
    assert!(result.disturbed);
    assert_eq!(result.notes()[0], "测的时候有别的读写，结果可能偏低");

    // 调和在复制，但没有用到这里：接着测。用到了就停。
    let e = r.test_with(&quick(), &|| true, &mut |_| true).unwrap_err();
    assert!(e.to_string().contains("等做完再测"), "{e}");
    let started = std::cell::Cell::new(false);
    let result = r
        .test_with(&quick(), &|| started.get(), &mut |d| {
            started.set(true);
            n = 100 + d as u8;
            if d == 6 {
                let _ = store.put(ObjectId([n; 16]), b"x");
            }
            true
        })
        .unwrap()
        .result
        .unwrap();
    assert_eq!(result.rounds, 1);
    assert_eq!(result.stopped.unwrap(), "正在用它复制或核对副本，先让开");
    assert_eq!(r.queued(), 0);
}

/// 为删副本读出别的副本核对时，和调和复制时一样不测；还没有读写的不算。
#[test]
fn reads_that_confirm_copies_count_as_copying() {
    use crate::tasks::{Kind, Origin, Tasks};
    for (kind, counts) in [
        (Kind::Reconcile, true),
        (Kind::Evict, true),
        (Kind::DeleteWaiting, true),
        (Kind::Reclaim, false),
    ] {
        let tasks = std::sync::Arc::new(Tasks::default());
        let task = tasks.begin(kind, Origin::Manual).unwrap();
        task.progress(0, 2);
        assert!(!benchmark::copying(&tasks));
        crate::storage::meter::add(10);
        task.progress(1, 2);
        assert_eq!(benchmark::copying(&tasks), counts, "{kind:?}");
    }
}

#[test]
fn removing_a_location_forgets_its_result() {
    let r = rig();
    r.test(&mut |_| true).unwrap();
    let id = r.id("a");
    locations::set_desired(&r.meta, "a", DesiredState::Drained).unwrap();
    locations::remove(&r.meta, "a", false).unwrap();
    assert_eq!(benchmark::last(&r.meta, id).unwrap(), None);
}

#[test]
fn a_location_on_the_network_is_only_tested_after_asking() {
    let r = rig();
    let tasks = Arc::new(Tasks::default());
    let events = Arc::new(Events::default());
    r.control("a").set_network(true);
    let plan = benchmark::plan(&r.live, r.id("a"));
    assert!(plan.network && plan.blocked.is_none());
    assert_eq!(plan.max_bytes, Limits::network().total_bytes());
    let start = |yes| benchmark::submit(&tasks, &r.layer, &r.live, &events, "a", yes);
    let e = start(false).unwrap_err();
    assert!(
        e.to_string().contains("占用流量") && e.to_string().contains("97.6 MiB"),
        "{e}"
    );
    assert!(tasks.running().is_empty() && tasks.finished().is_empty());

    // 停住第一次写：看得到进行中，同一个存储位置再交一次排在后面。
    let held = r.control("a").hold_until_dropped(Op::Put);
    let first = start(true).unwrap();
    r.control("a").wait_held(1);
    let second = start(true).unwrap();
    assert!(!first.queued && second.queued);
    assert_eq!(start(true).unwrap().id, second.id);
    tasks.cancel(second.id).unwrap();
    tasks.cancel(first.id).unwrap();
    drop(held);
    match tasks.wait(first.id, Duration::from_secs(60)) {
        Status::Finished(f) => {
            assert!(f.cancelled && f.ok, "{f:?}");
            assert_eq!((f.kind, f.target.as_deref()), (Kind::Benchmark, Some("a")));
            assert_eq!(f.kind.label(Origin::Manual), "测速");
        }
        s => panic!("{s:?}"),
    }
    r.assert_clean();
    let e = benchmark::submit(&tasks, &r.layer, &r.live, &events, "c", true).unwrap_err();
    assert!(e.to_string().contains("没有名为 c"), "{e}");
}

#[test]
fn the_judgement_follows_the_documented_limits() {
    let speeds = |mib: f64, count: f64| {
        let r = |v: f64| Range {
            lo: v,
            mid: v,
            hi: v,
        };
        Speeds {
            write: r(mib * MIB as f64),
            read: r(500.0 * MIB as f64),
            small_write: r(count),
            small_read_ms: r(0.01),
        }
    };
    let say = |mib, count| speeds(mib, count).verdict();
    assert_eq!(say(60.0, 50.0), "大文件、小文件都合适");
    assert_eq!(say(60.0, 49.0), "适合存大文件；一次写很多小文件会比较慢");
    assert_eq!(say(59.0, 50.0), "日常文件合适；很大的文件要多等一会儿");
    assert_eq!(say(10.0, 1.0), "存大文件可以；一次写很多小文件会比较慢");
    assert_eq!(say(9.0, 50.0), "小文件合适；大文件读写比较慢");
    assert_eq!(say(9.0, 1.0), "比较慢，适合放不常读写的数据，比如备份");
    assert_eq!(
        speeds(80.0, 5.0).lines()[1],
        "小文件（4 KiB）：每秒写入约 5.0 个，读取每个不到 0.1 毫秒"
    );
}

#[test]
fn a_directory_test_goes_through_the_file_system_and_compares() {
    let r = rig();
    let fs = Fs::new(r.meta.clone(), r.layer.clone(), r.clock.clone()).unwrap();
    let ctx = fs.admin_ctx();
    let photos = fs.mkdir(&ctx, ROOT, "photos", 0o755, 0o022).unwrap().ino;
    fs.create(&ctx, photos, "keep", 0o644, 0o022).unwrap();
    let names = |dir| -> Vec<String> {
        let page = fs.readdir(&ctx, dir, None, 100).unwrap();
        let names = page.into_iter().map(|e| e.name);
        names.filter(|n| n != "." && n != "..").collect()
    };
    let free = |c: &str| r.control(c).set_capacity(Some(1000 * MIB));
    free("a");
    free("b");
    for m in r.live.managed() {
        m.stat().unwrap();
    }
    let run = |path: &str, yes: bool, on: &mut dyn FnMut(&str, usize) -> bool| {
        dir::test_dir(
            &fs,
            &r.live,
            path,
            yes,
            &quick(),
            &|| false,
            &mut |w, d, _| on(w, d),
        )
    };
    let mut during = Vec::new();
    let report = run("/photos", false, &mut |_, _| {
        during = [during.clone(), names(photos)].concat();
        true
    })
    .unwrap();
    assert!(
        during
            .iter()
            .any(|n| n.starts_with(".filestore-benchmark-"))
    );
    assert_eq!(names(photos), ["keep"]);
    // 一份副本，各个文件各自挑存储位置：一个或两个。
    assert!(report.rounds == 3 && !report.locations.is_empty());
    let text = report.lines().join("\n");
    assert!(text.contains("经过整个文件系统（目录 /photos）"), "{text}");
    assert!(text.contains("直接在存储位置 "), "{text}");
    assert!(text.contains("写一个小文件约 200.0 毫秒"), "{text}");

    // 取消：子目录删掉了。
    let e = run("/photos", false, &mut |_, d| d < 2).unwrap_err();
    assert!(e.contains("已取消"), "{e}");
    assert_eq!(names(photos), ["keep"]);

    // 有在网络上的：先问。
    r.control("b").set_network(true);
    let e = run("/photos", false, &mut |_, _| true).unwrap_err();
    assert!(e.contains("b 在网络上") && e.contains("流量"), "{e}");
    let e = run("/photos/keep", true, &mut |_, _| true).unwrap_err();
    assert!(e.contains("不是目录"), "{e}");

    // 崩溃留下的：下次启动时删掉，别的不动。
    let left = fs.mkdir(&ctx, photos, ".filestore-benchmark-1", 0o700, 0o022);
    fs.create(&ctx, left.unwrap().ino, "t0", 0o600, 0o022)
        .unwrap();
    r.meta
        .put_param(
            "benchmark_dir",
            Some(&format!("{photos}\t.filestore-benchmark-1")),
        )
        .unwrap();
    dir::clean_leftover(&fs).unwrap();
    assert_eq!(names(photos), ["keep"]);
    dir::clean_leftover(&fs).unwrap();
}

#[test]
fn an_ordinary_directory_is_left_as_it_was() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("keep"), b"x").unwrap();
    let lines = dir::test_os_dir(d.path(), &quick(), &mut |_, _| true).unwrap();
    assert!(lines[1].contains("大文件：写入"), "{lines:?}");
    assert!(dir::test_os_dir(d.path(), &quick(), &mut |d, _| d < 3).is_err());
    let names: Vec<_> = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["keep"]);
}
