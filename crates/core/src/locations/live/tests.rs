//! 运行中的存储位置的测试。

use rusqlite::params;

use super::*;
use crate::clock::{ManualClock, Timestamp};
use crate::locations::attach::attach_all;
use crate::locations::records::{
    by_name, cancel_drain, drain, list, set_desired, set_reserve, set_tags,
};
use crate::locations::removal::{occupancy, remove};
use crate::locations::testing::{add, dir_config, setup};
use crate::placement::Tags;
use crate::storage::{Config, Driver};

#[test]
fn the_view_carries_free_space_from_attach_and_the_reserve_of_the_first_layer_set() {
    use crate::placement::Locations;
    use crate::reserve::{BUILTIN_RESERVE, set_global};
    let (meta, drivers, clock) = setup();
    let a = tempfile::tempdir().unwrap();
    add(
        &meta,
        &drivers,
        &clock,
        "a",
        "local-dir",
        dir_config(a.path()),
    )
    .unwrap();
    let meta = Arc::new(meta);
    let attached = attach_all(&meta, &drivers).unwrap();
    let live = LiveLocations::new(meta.clone(), &attached);
    let total = attached.managed[0].1.health().space().0.unwrap();
    let reserve = || {
        live.invalidate();
        let v = live.locations();
        assert!(v[0].free.is_some(), "接入时已经查过空间");
        v[0].reserve
    };
    // 都没设置：内置默认。
    assert_eq!(reserve(), BUILTIN_RESERVE.effective(None));
    // 整个文件系统的设置整体替换内置默认。
    set_global(&meta, Some(Reserve::parse("5%").unwrap())).unwrap();
    assert_eq!(reserve(), (total as f64 * 0.05).ceil() as u64);
    // 存储位置自己的设置整体替换整个文件系统的；写 0 是不保留。
    set_reserve(&meta, "a", Some(Reserve::parse("3MiB").unwrap())).unwrap();
    assert_eq!(reserve(), 3 << 20);
    assert_eq!(
        list(&meta).unwrap()[0].reserve,
        Some(Reserve::parse("3MiB").unwrap())
    );
    set_reserve(&meta, "a", Some(Reserve::NONE)).unwrap();
    assert_eq!(reserve(), 0);
    // 去掉自己的设置：用整个文件系统的。
    set_reserve(&meta, "a", None).unwrap();
    assert_eq!(reserve(), (total as f64 * 0.05).ceil() as u64);
    assert!(set_reserve(&meta, "nope", None).is_err());
    let bad = Reserve {
        bytes: None,
        percent: Some(101.0),
    };
    assert!(set_reserve(&meta, "a", Some(bad)).is_err());
}

#[test]
fn tags_and_desired_state_persist_and_feed_the_view() {
    let (meta, drivers, clock) = setup();
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let ra = add(
        &meta,
        &drivers,
        &clock,
        "a",
        "local-dir",
        dir_config(a.path()),
    )
    .unwrap();
    add(
        &meta,
        &drivers,
        &clock,
        "b",
        "local-dir",
        dir_config(b.path()),
    )
    .unwrap();
    let tags: Tags = [("media".to_string(), "ssd".to_string())].into();
    set_tags(&meta, "a", &tags).unwrap();
    set_desired(&meta, "b", DesiredState::Drained).unwrap();
    assert!(set_tags(&meta, "nope", &tags).is_err());
    let bad: Tags = [("a=b".to_string(), "x".to_string())].into();
    assert!(set_tags(&meta, "a", &bad).is_err());

    let listed = list(&meta).unwrap();
    assert_eq!(listed[0].tags, tags);
    assert_eq!(listed[1].desired, DesiredState::Drained);

    // 拔掉 a 所在的目录的标记：接入失败，视图里是离线。
    std::fs::remove_file(a.path().join(".location")).unwrap();
    let attached = attach_all(&meta, &drivers).unwrap();
    let view = view(&meta, &attached).unwrap();
    let va = view.iter().find(|l| l.id == ra.id).unwrap();
    assert_eq!(va.observed, ObservedState::Offline);
    assert_eq!(va.tags, tags);
    let vb = view.iter().find(|l| l.name == "b").unwrap();
    assert_eq!(
        (vb.observed, vb.desired),
        (ObservedState::Online, DesiredState::Drained)
    );
}

#[test]
fn whether_a_drain_may_use_fallback_locations_is_kept_only_while_draining() {
    let (_, drivers, clock) = setup();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.db");
    let a = tempfile::tempdir().unwrap();
    let meta = Meta::open(&path).unwrap();
    add(
        &meta,
        &drivers,
        &clock,
        "a",
        "local-dir",
        dir_config(a.path()),
    )
    .unwrap();
    let stored = |meta: &Meta| -> (DesiredState, bool, Option<bool>) {
        let r = &list(meta).unwrap()[0];
        let raw = meta
            .with(|c| Ok(c.query_row("SELECT drain_fallback FROM location", [], |r| r.get(0))?))
            .unwrap();
        (r.desired, r.drain_fallback, raw)
    };
    // 没有在排空时没有这一项，按可以用算。
    assert_eq!(stored(&meta), (DesiredState::Enabled, true, None));
    // 不用备用存储位置的排空：记下来，重新打开元数据库之后还在，视图里也是。
    drain(&meta, "a", false).unwrap();
    drop(meta);
    let meta = Meta::open(&path).unwrap();
    assert_eq!(stored(&meta), (DesiredState::Drained, false, Some(false)));
    let attached = attach_all(&meta, &drivers).unwrap();
    let v = &view(&meta, &attached).unwrap()[0];
    assert!(v.drains_without_fallback());
    drop(attached);
    // 再排空一次就是改这一项；不说的排空可以用。
    drain(&meta, "a", true).unwrap();
    assert_eq!(stored(&meta), (DesiredState::Drained, true, Some(true)));
    drain(&meta, "a", false).unwrap();
    set_desired(&meta, "a", DesiredState::Drained).unwrap();
    assert_eq!(stored(&meta), (DesiredState::Drained, true, Some(true)));
    // 改成别的期望状态就清掉；之后再排空，按新的选择。
    for desired in [
        DesiredState::Enabled,
        DesiredState::ReadOnly,
        DesiredState::Offline,
    ] {
        drain(&meta, "a", false).unwrap();
        set_desired(&meta, "a", desired).unwrap();
        assert_eq!(stored(&meta), (desired, true, None));
    }
    assert!(drain(&meta, "nope", false).is_err());
}

/// 两块内存盘 a、b 上的文件系统，要求两份副本；数据层用运行时的存储位置视图。
struct Rig {
    meta: Arc<Meta>,
    mem: Arc<crate::storage::memory::MemoryDriver>,
    drivers: Vec<Arc<dyn Driver>>,
    live: Arc<LiveLocations>,
    layer: crate::data::DataLayer,
    policy: Arc<SharedPolicy>,
}

/// 测试中途可以改的策略。
struct SharedPolicy(std::sync::Mutex<crate::placement::Policy>);

impl crate::placement::PolicyProvider for SharedPolicy {
    fn policy_of(
        &self,
        _: crate::data::BlobId,
    ) -> Result<crate::placement::Policy, crate::data::DataError> {
        Ok(self.0.lock().unwrap().clone())
    }
}

/// 判定离线要在后台再读两次身份标记，等它做完。
fn wait_offline(m: &ManagedStore) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while m.health().offline_for().is_none() {
        assert!(std::time::Instant::now() < deadline, "没有判定离线");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn rig() -> Rig {
    use crate::placement::{Policy, ReplicaRequirementClause, Selector};
    let mem = Arc::new(crate::storage::memory::MemoryDriver::new());
    let drivers: Vec<Arc<dyn Driver>> = vec![mem.clone()];
    let meta = Arc::new(Meta::open_memory().unwrap());
    meta.init(16, 0).unwrap();
    let clock = ManualClock::new(Timestamp(5));
    for n in ["a", "b"] {
        add(
            &meta,
            &drivers,
            &clock,
            n,
            "memory",
            Config::new().with("name", n),
        )
        .unwrap();
    }
    let mut attached = attach_all(&meta, &drivers).unwrap();
    let live = Arc::new(LiveLocations::new(meta.clone(), &attached));
    let policy = Arc::new(SharedPolicy(std::sync::Mutex::new(Policy::new(vec![
        ReplicaRequirementClause::n_of(2, Selector::any()),
    ]))));
    let layer = crate::data::DataLayer::new(
        meta.clone(),
        std::mem::take(&mut attached.stores),
        Arc::new(crate::clock::SystemClock),
        crate::data::Options::default(),
    )
    .unwrap()
    .with_policy(policy.clone())
    .with_locations(live.clone());
    Rig {
        meta,
        mem,
        drivers,
        live,
        layer,
        policy,
    }
}

impl Rig {
    fn id(&self, name: &str) -> LocationId {
        by_name(&self.meta, name).unwrap().id
    }

    fn observed(&self, name: &str) -> ObservedState {
        use crate::placement::Locations;
        self.live.invalidate();
        let id = self.id(name);
        self.live
            .locations()
            .into_iter()
            .find(|l| l.id == id)
            .unwrap()
            .observed
    }

    fn store(&self, name: &str) -> Arc<ManagedStore> {
        let id = self.id(name);
        self.live
            .managed
            .read()
            .unwrap()
            .iter()
            .find(|(i, _)| *i == id)
            .unwrap()
            .1
            .clone()
    }

    fn objects_on(&self, name: &str) -> usize {
        self.mem.control(name).unwrap().object_count()
    }

    fn write_file(&self) {
        let id = self.layer.create().unwrap();
        self.layer.write_at(id, 0, b"0123456789").unwrap();
        self.layer.flush(id).unwrap();
        self.layer.wait_background_writes();
    }
}

/// 别的进程刚添加的接入一次；启动时就有的、判定离线的、下线的、没接入上的都等用户上线。
#[test]
fn locations_added_by_another_process_are_attached_once() {
    let r = rig();
    let layer = Arc::new(r.layer);
    let config = |n: &str| Config::new().with("name", n);
    let clock = ManualClock::new(Timestamp(5));
    let add = |n: &str| crate::locations::add(&r.meta, &r.drivers, &clock, n, "memory", config(n));
    let drivers: Arc<dyn DriverSource> = Arc::new(r.drivers.clone());
    let attach = || r.live.attach_added(&layer, &drivers);
    let id = |n: &str| by_name(&r.meta, n).unwrap().id;
    // 启动时就有的 a 判定离线，又能访问了：不碰。
    r.mem.control("a").unwrap().set_offline(true);
    let a = r.live.managed()[0].clone();
    for _ in 0..3 {
        let _ = a.get(crate::storage::ObjectId([1; 16]));
    }
    wait_offline(&a);
    r.mem.control("a").unwrap().set_offline(false);
    assert!(attach().is_empty());
    assert!(a.health().offline_for().is_some());

    for n in ["c", "d", "e"] {
        add(n).unwrap();
    }
    // d 已经不能访问；e 添加之后马上启用又下线了。
    r.mem.control("d").unwrap().set_offline(true);
    set_desired(&r.meta, "e", DesiredState::Enabled).unwrap();
    set_desired(&r.meta, "e", DesiredState::Offline).unwrap();
    assert_eq!(attach(), ["c"]);
    assert!(r.live.health_of(id("c")).is_some_and(|h| h.online()));
    assert!(r.live.problem_of(id("d")).is_some());
    // 只试一次。
    r.mem.control("d").unwrap().set_offline(false);
    set_desired(&r.meta, "e", DesiredState::Enabled).unwrap();
    assert!(attach().is_empty());
    for n in ["d", "e"] {
        assert!(r.live.health_of(id(n)).is_none(), "{n}");
    }
    // 正在被别处接入的等它，不重复接入。
    add("f").unwrap();
    r.live.attach_new(&layer, &r.drivers, "f").unwrap();
    assert!(attach().is_empty());
}

/// 接入要好一会儿的（网络上的），接入着的时候不说它没有接入、要用户上线。
#[test]
fn a_new_location_is_not_waiting_for_the_user_while_it_is_being_attached() {
    let r = rig();
    let clock = ManualClock::new(Timestamp(5));
    let config = Config::new().with("name", "c");
    crate::locations::add(&r.meta, &r.drivers, &clock, "c", "memory", config).unwrap();
    let waits = || r.live.waiting().iter().any(|w| w.name == "c");
    assert!(waits());
    let c = r.mem.control("c").unwrap();
    std::thread::scope(|s| {
        let held = c.hold_until_dropped(crate::storage::memory::Op::Identity);
        s.spawn(|| r.live.attach_new(&r.layer, &r.drivers, "c").unwrap());
        c.wait_held(1);
        let seen = waits();
        drop(held);
        assert!(!seen);
    });
    assert!(!waits());
}

/// 查空间很慢的不拖住启动，也不拖住别的：空间先不知道，查到了再补上。
#[test]
fn a_location_that_is_slow_to_tell_its_space_does_not_hold_up_the_start() {
    let r = rig();
    let a = r.mem.control("a").unwrap();
    a.set_capacity(Some(1000));
    for m in r.live.managed() {
        m.close().unwrap();
    }
    let held = a.hold_until_dropped(crate::storage::memory::Op::Stat);
    let begun = std::time::Instant::now();
    let attached = attach_all(&r.meta, &r.drivers).unwrap();
    assert!(begun.elapsed() < std::time::Duration::from_secs(30));
    assert!(attached.problems.is_empty());
    let of_a = attached.managed[0].1.health();
    assert_eq!(of_a.space().0, None);
    assert!(
        attached.managed[1..]
            .iter()
            .all(|(_, m)| m.health().online())
    );
    drop(held);
    while of_a.space().0 != Some(1000) {
        assert!(begun.elapsed() < std::time::Duration::from_secs(60));
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// 待启用的丢失过、又上线了也还是待启用：只有启用（先有预览）才往那里放数据。
#[test]
fn a_location_never_enabled_stays_pending_when_it_is_lost_and_brought_online() {
    let r = rig();
    let config = Config::new().with("name", "c");
    let clock = ManualClock::new(Timestamp(5));
    crate::locations::add(&r.meta, &r.drivers, &clock, "c", "memory", config).unwrap();
    r.live.attach_new(&r.layer, &r.drivers, "c").unwrap();
    let c = r.mem.control("c").unwrap();
    c.set_offline(true);
    let m = r.store("c");
    for _ in 0..3 {
        let _ = m.get(crate::storage::ObjectId([1; 16]));
    }
    wait_offline(&m);
    c.set_offline(false);
    let desired = || {
        let list = list(&r.meta).unwrap();
        list.iter().find(|l| l.name == "c").unwrap().desired
    };
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "c"),
        Ok(BroughtOnline::Online(DesiredState::Pending))
    );
    assert_eq!(r.observed("c"), ObservedState::Online);
    assert!(cancel_drain(&r.meta, "c").is_err());
    assert_eq!(desired(), DesiredState::Pending);
    *r.policy.0.lock().unwrap() =
        crate::placement::Policy::new(vec![crate::placement::ReplicaRequirementClause::all_of(
            crate::placement::Selector::any(),
        )]);
    r.write_file();
    r.layer.reconcile().unwrap();
    let held = (r.objects_on("a"), r.objects_on("b"), r.objects_on("c"));
    assert_eq!(held, (1, 1, 0));
}

#[test]
fn a_location_judged_offline_stays_out_of_use_until_brought_online() {
    let r = rig();
    let a = r.mem.control("a").unwrap();
    // 拔掉 a：连续失败，判定离线。
    a.set_offline(true);
    let m = r.store("a");
    for _ in 0..3 {
        let _ = m.get(crate::storage::ObjectId([1; 16]));
    }
    wait_offline(&m);
    assert_eq!(r.observed("a"), ObservedState::Offline);
    // 又接回来了：探测读到它自己的身份标记，只记下能访问了，仍然离线、不放数据。
    a.set_offline(false);
    m.check();
    assert!(m.health().reachable());
    assert_eq!(r.observed("a"), ObservedState::Offline);
    r.write_file();
    r.layer.reconcile().unwrap();
    assert_eq!((r.objects_on("a"), r.objects_on("b")), (0, 1));
    // 用户上线：重新接入、核对身份标记，回到使用中，调和补上这里的一份。
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Online(DesiredState::Enabled))
    );
    assert_eq!(r.observed("a"), ObservedState::Online);
    assert!(!Arc::ptr_eq(&m, &r.store("a")), "换了新的实例");
    r.layer.reconcile().unwrap();
    assert_eq!((r.objects_on("a"), r.objects_on("b")), (1, 1));
    // 已经在线的再上线一次：什么也不做。
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Already)
    );
}

/// 在另一个线程里做 `f`，卡住（5 秒内没做完）就失败。
fn finishes<T: Send>(what: &str, f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| {
        let h = s.spawn(f);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !h.is_finished() {
            if std::time::Instant::now() >= deadline {
                eprintln!("卡住了：{what}");
                std::process::abort();
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        h.join().unwrap()
    })
}

#[test]
fn a_hung_location_does_not_hold_up_bringing_others_online_or_taking_them_offline() {
    use crate::storage::memory::Op;
    let r = rig();
    for n in ["a", "b"] {
        set_desired(&r.meta, n, DesiredState::Offline).unwrap();
    }
    r.live.release_taken_offline(&r.layer);
    let a = r.mem.control("a").unwrap();
    a.hold(Op::Identity);
    std::thread::scope(|s| {
        // a 卡在读身份标记里。
        let hung = s.spawn(|| r.live.bring_online(&r.layer, &r.drivers, "a"));
        a.wait_held(1);
        assert_eq!(
            finishes("上线 b", || r
                .live
                .bring_online(&r.layer, &r.drivers, "b")),
            Ok(BroughtOnline::Online(DesiredState::Enabled))
        );
        set_desired(&r.meta, "b", DesiredState::Offline).unwrap();
        finishes("放开 b", || r.live.release_taken_offline(&r.layer));
        assert!(r.live.health_of(r.id("b")).is_none());
        // 同一个存储位置再点一次：马上说还没有结束，不排队。
        let again = finishes("再上线 a", || {
            r.live.bring_online(&r.layer, &r.drivers, "a")
        });
        assert!(again.unwrap_err().to_string().contains("还没有结束"));
        a.release(Op::Identity);
        assert_eq!(
            hung.join().unwrap(),
            Ok(BroughtOnline::Online(DesiredState::Enabled))
        );
    });
}

#[test]
fn the_space_reported_comes_from_the_record_and_does_not_touch_the_locations() {
    use crate::storage::memory::Op;
    let r = rig();
    for n in ["a", "b"] {
        r.mem.control(n).unwrap().set_capacity(Some(1000));
        r.store(n).stat().unwrap();
    }
    r.live.invalidate();
    let (_, before) = r.layer.capacity();
    // a 卡住：报告空间不等它，也不多占一个名额。
    let a = r.mem.control("a").unwrap();
    a.hold(Op::Stat);
    assert_eq!(finishes("报告空间", || r.layer.capacity()), (2000, before));
    assert!(!r.store("a").in_use());
    a.release(Op::Stat);
}

#[test]
fn bringing_online_right_after_taking_offline_does_not_wait_for_calls_in_flight() {
    let (meta, drivers, clock) = setup();
    let a = tempfile::tempdir().unwrap();
    add(
        &meta,
        &drivers,
        &clock,
        "a",
        "local-dir",
        dir_config(a.path()),
    )
    .unwrap();
    let meta = Arc::new(meta);
    let mut attached = attach_all(&meta, &drivers).unwrap();
    let live = LiveLocations::new(meta.clone(), &attached);
    let layer = crate::data::DataLayer::new(
        meta.clone(),
        std::mem::take(&mut attached.stores),
        Arc::new(crate::clock::SystemClock),
        crate::data::Options::default(),
    )
    .unwrap();
    // 一个还没结束的调用拿着旧的句柄：目录里的独占锁还在它手里。
    let in_flight = attached.managed.pop().unwrap().1;
    set_desired(&meta, "a", DesiredState::Offline).unwrap();
    live.release_taken_offline(&layer);
    assert_eq!(
        live.bring_online(&layer, &drivers, "a"),
        Ok(BroughtOnline::Online(DesiredState::Enabled))
    );
    // 旧的句柄关掉了，那个调用接下来的访问失败，不会和新的实例一起写。
    let id = crate::storage::ObjectId([1; 16]);
    assert_eq!(
        in_flight.put(id, b"x"),
        Err(crate::storage::StorageError::Unavailable)
    );
    live.managed()[0].put(id, b"x").unwrap();
}

#[test]
fn calls_stuck_in_a_location_that_does_not_answer_are_told_apart_from_work_in_progress() {
    use crate::storage::ObjectId;
    use crate::storage::memory::Op;
    let r = rig();
    let (a, b) = (r.mem.control("a").unwrap(), r.mem.control("b").unwrap());
    assert!(r.live.stuck().is_empty());
    let (ma, mb) = (r.store("a"), r.store("b"));
    std::thread::scope(|s| {
        a.hold(Op::Put);
        b.hold(Op::Put);
        s.spawn(|| ma.put(ObjectId([1; 16]), b"x"));
        s.spawn(|| mb.put(ObjectId([1; 16]), b"x"));
        a.wait_held(1);
        b.wait_held(1);
        // a 判定离线了，但 b 上还有没做完的：不算卡住。
        a.swap_identity(None);
        ma.check();
        assert!(r.live.stuck().is_empty());
        // b 做完了：只剩卡在 a 里的。放开 a 之后也还是它。
        b.release(Op::Put);
        while mb.in_use() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(r.live.stuck(), ["a"]);
        r.live.detach(&r.layer, r.id("a"));
        assert_eq!(r.live.stuck(), ["a"]);
        a.release(Op::Put);
    });
    drop(ma);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !r.live.stuck().is_empty() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn a_slow_location_let_go_of_is_not_stuck_while_its_marker_can_be_read() {
    use crate::storage::ObjectId;
    use crate::storage::memory::Op;
    let r = rig();
    let a = r.mem.control("a").unwrap();
    let ma = r.store("a");
    std::thread::scope(|s| {
        let held = a.hold_until_dropped(Op::Put);
        // 调用自己拿着句柄，和数据层里的写一样；放开之后只剩它拿着。
        let slow = s.spawn(move || ma.put(ObjectId([1; 16]), b"x"));
        a.wait_held(1);
        // 写得慢、但盘好好的时候下线：放开了，还在写。
        set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
        r.live.release_taken_offline(&r.layer);
        for _ in 0..5 {
            r.live.check_released();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(r.live.stuck().is_empty(), "还在写，不是卡住");
        // 写完的算进展。
        let before = r.live.calls_done();
        drop(held);
        slow.join().unwrap().unwrap();
        assert_ne!(r.live.calls_done(), before);
        assert!(r.live.stuck().is_empty());
    });
}

#[test]
fn a_location_let_go_of_whose_marker_cannot_be_read_is_stuck() {
    use crate::storage::ObjectId;
    use crate::storage::memory::Op;
    let r = rig();
    let ida = r.id("a");
    let a = r.mem.control("a").unwrap();
    let ma = r.store("a");
    std::thread::scope(|s| {
        let held = a.hold_until_dropped(Op::Put);
        s.spawn(move || ma.put(ObjectId([1; 16]), b"x"));
        a.wait_held(1);
        r.live.detach(&r.layer, ida);
        assert!(r.live.stuck().is_empty());
        // 放开之后才卡住的，照样看得出来。
        a.swap_identity(None);
        let settled = |what: &str, stuck: &[&str]| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while r.live.stuck() != stuck {
                assert!(std::time::Instant::now() < deadline, "{what}");
                r.live.check_released();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        settled("读不到自己的身份标记：卡住了", &["a"]);
        // 又读得到了：可能只是慢，接着等。
        a.swap_identity(Some(ida));
        settled("又读得到了", &[]);
        drop(held);
    });
}

#[test]
fn a_write_stuck_in_a_lost_location_goes_to_another_one() {
    use crate::placement::{ReplicaRequirementClause, Selector};
    use crate::storage::memory::Op;
    for released in [false, true] {
        let r = rig();
        r.policy.0.lock().unwrap().durable_requirement =
            vec![ReplicaRequirementClause::n_of(1, Selector::any())];
        let id = r.layer.create().unwrap();
        r.layer.write_at(id, 0, b"0123456789").unwrap();
        std::thread::scope(|s| {
            let controls = ["a", "b"].map(|n| r.mem.control(n).unwrap());
            let mut held = controls
                .each_ref()
                .map(|c| Some(c.hold_until_dropped(Op::Put)));
            let flush = s.spawn(|| r.layer.flush(id));
            // 看它写到了哪一个上，另一个放开。
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let stuck = loop {
                if let Some(i) = ["a", "b"].iter().position(|n| r.store(n).in_use()) {
                    break i;
                }
                assert!(std::time::Instant::now() < deadline);
            };
            held[1 - stuck] = None;
            let (name, other) = (["a", "b"][stuck], ["b", "a"][stuck]);
            let m = r.store(name);
            let id_of = r.id(name);
            if released {
                r.live.detach(&r.layer, id_of);
            }
            // 只是慢、还读得到标记：接着等它，不重复写。
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert_eq!(r.objects_on(other), 0, "{released}");
            // 判定离线：换一个写，这次刷出照样成功。
            controls[stuck].swap_identity(None);
            m.check();
            while !flush.is_finished() {
                assert!(std::time::Instant::now() < deadline, "刷出没有换地方");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            flush.join().unwrap().unwrap();
            assert_eq!(r.objects_on(other), 1);
            assert_eq!(occupancy(&r.meta, other).unwrap().replica_count, 1);
            // 卡住的那一份登记着，写成与否都有下落：没写成的由回收清理。
            assert_eq!(occupancy(&r.meta, name).unwrap().pending_delete_count, 1);
            // 它后来写成了：和别的后台写完的一样，补记成副本。
            controls[stuck].swap_identity(Some(id_of));
            held[stuck] = None;
            r.layer.wait_background_writes();
            let o = occupancy(&r.meta, name).unwrap();
            assert_eq!((o.replica_count, o.pending_delete_count), (1, 0));
        });
        assert_eq!(r.layer.read_at(id, 0, 10).unwrap(), b"0123456789");
    }
}

#[test]
fn waiting_for_background_writes_ends_once_the_rest_is_in_lost_locations() {
    use crate::storage::memory::Op;
    let r = rig();
    let (a, b) = (r.mem.control("a").unwrap(), r.mem.control("b").unwrap());
    std::thread::scope(|s| {
        let held = b.hold_until_dropped(Op::Put);
        for _ in 0..2 {
            let id = r.layer.create().unwrap();
            r.layer.write_at(id, 0, b"01234").unwrap();
            r.layer.flush(id).unwrap();
        }
        b.wait_held(2);
        assert_eq!(a.object_count(), 2);
        let wait = s.spawn(|| r.layer.wait_background_writes_or_lost());
        // 只是慢：接着等。
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!wait.is_finished());
        // 判定离线：不再等，说出是哪里的几份。
        b.swap_identity(None);
        r.store("b").check();
        assert_eq!(wait.join().unwrap(), vec![r.id("b"); 2]);
        drop(held);
    });
    r.layer.wait_background_writes();
    assert!(r.layer.wait_background_writes_or_lost().is_empty());
}

#[test]
fn draining_a_location_taken_offline_waits_for_it_to_be_brought_online() {
    use crate::placement::{ReplicaRequirementClause, Selector};
    let r = rig();
    r.policy.0.lock().unwrap().durable_requirement =
        vec![ReplicaRequirementClause::n_of(1, Selector::any())];
    // 一份只写在 a 上。
    set_desired(&r.meta, "b", DesiredState::ReadOnly).unwrap();
    r.live.invalidate();
    r.write_file();
    assert_eq!((r.objects_on("a"), r.objects_on("b")), (1, 0));
    set_desired(&r.meta, "b", DesiredState::Enabled).unwrap();
    // 下线之后再排空：放开了它，只有它有的数据读不出来，搬不走。
    set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
    r.live.release_taken_offline(&r.layer);
    set_desired(&r.meta, "a", DesiredState::Drained).unwrap();
    r.live.invalidate();
    let _ = r.layer.reconcile();
    assert_eq!(occupancy(&r.meta, "a").unwrap().replica_count, 1);
    // 上线之后仍是排空，接着搬。
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Online(DesiredState::Drained))
    );
    r.layer.reconcile().unwrap();
    assert_eq!(occupancy(&r.meta, "a").unwrap().replica_count, 0);
    assert_eq!(r.objects_on("b"), 1);
}

/// 上线 a，趁它在读身份标记时做 `meanwhile`，返回上线的结果。
fn online_while(r: &Rig, meanwhile: impl FnOnce()) -> Result<BroughtOnline, OnlineError> {
    use crate::storage::memory::Op;
    let a = r.mem.control("a").unwrap();
    a.hold(Op::Identity);
    std::thread::scope(|s| {
        let online = s.spawn(|| r.live.bring_online(&r.layer, &r.drivers, "a"));
        a.wait_held(1);
        meanwhile();
        a.release(Op::Identity);
        online.join().unwrap()
    })
}

#[test]
fn a_choice_made_while_bringing_online_is_kept() {
    let r = rig();
    let ida = r.id("a");
    let attached = || r.live.health_of(ida).is_some() || r.layer.has_store(ida);
    let desired = || list(&r.meta).unwrap()[0].desired;
    // 下线的，上线期间用户改成了排空：接入它，期望状态仍是排空。
    set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
    r.live.release_taken_offline(&r.layer);
    assert_eq!(
        online_while(&r, || drain(&r.meta, "a", false).unwrap()),
        Ok(BroughtOnline::Online(DesiredState::Drained))
    );
    assert_eq!(desired(), DesiredState::Drained);
    assert!(!list(&r.meta).unwrap()[0].drain_fallback);
    assert!(attached());
    // 离线的，上线期间用户把它下线了：不接入。
    r.live.close(&r.layer, ida);
    let err = online_while(&r, || {
        set_desired(&r.meta, "a", DesiredState::Offline).unwrap()
    })
    .unwrap_err();
    assert!(err.to_string().contains("下线"), "{err}");
    assert_eq!(desired(), DesiredState::Offline);
    assert!(!attached());
    // 上线期间它被移除了：不留下接入着的实例。
    let err = online_while(&r, || {
        remove(&r.meta, "a", true).unwrap();
    })
    .unwrap_err();
    assert!(err.to_string().contains("移除"), "{err}");
    assert!(!attached());
    assert_eq!(list(&r.meta).unwrap().len(), 1);
}

#[test]
fn a_disk_swapped_under_its_directory_is_offline_at_once_and_does_not_count_as_a_copy() {
    use crate::placement::{ReplicaRequirementClause, Selector};
    let r = rig();
    r.write_file();
    assert_eq!((r.objects_on("a"), r.objects_on("b")), (1, 1));
    let (ida, idb) = (r.id("a"), r.id("b"));
    // a 的盘被换掉，目录还在；此后还没有人访问过它。要求降到一份，a、b 里有一份多余。
    r.mem.control("a").unwrap().swap_identity(None);
    r.policy.0.lock().unwrap().durable_requirement =
        vec![ReplicaRequirementClause::n_of(1, Selector::any())];
    let _ = r.layer.reconcile();
    let left: i64 = r
        .meta
        .with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM replica WHERE location_id=?1",
                params![idb.0.as_slice()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(left, 1, "b 上的是唯一读得到的一份，不能当多余的移除");
    // 一次调用就看出来了：马上离线，说明原因，不等连续失败。
    assert_eq!(r.observed("a"), ObservedState::Offline);
    let error = r.store("a").health().last_error().unwrap();
    assert!(error.message.contains("身份标记不符"), "{error:?}");
    // 换回原来的盘也不自己回来，要上线。
    r.mem.control("a").unwrap().swap_identity(Some(ida));
    assert!(r.store("a").stat().is_err());
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Online(DesiredState::Enabled))
    );
}

#[test]
fn a_surplus_copy_stays_when_the_other_one_is_on_a_dead_disk_with_a_cached_marker() {
    use crate::placement::{ReplicaRequirementClause, Selector};
    let r = rig();
    r.write_file();
    // a 的盘坏了，身份标记还在系统的缓存里；此后还没有人访问过它。
    let a = r.mem.control("a").unwrap();
    a.set_marker_cached(true);
    a.set_offline(true);
    r.policy.0.lock().unwrap().durable_requirement =
        vec![ReplicaRequirementClause::n_of(1, Selector::any())];
    r.live.invalidate();
    let _ = r.layer.reconcile();
    let left = occupancy(&r.meta, "b").unwrap().replica_count;
    assert_eq!(left, 1, "b 上的是唯一读得到的一份");
}

#[test]
fn bringing_online_a_location_whose_disk_was_just_swapped_does_not_say_it_is_online() {
    let r = rig();
    // 没有任何调用发现它被换掉了，记着的还是在线。
    r.mem.control("a").unwrap().swap_identity(Some(r.id("b")));
    assert_eq!(r.observed("a"), ObservedState::Online);
    let err = r.live.bring_online(&r.layer, &r.drivers, "a").unwrap_err();
    assert!(matches!(err, OnlineError::Mismatch { .. }), "{err}");
    assert_eq!(r.observed("a"), ObservedState::Offline);
}

#[test]
fn bringing_online_keeps_the_working_instance_when_this_process_cannot_read_the_marker() {
    use crate::storage::memory::Op;
    let r = rig();
    let before = r.store("a");
    let a = r.mem.control("a").unwrap();
    a.fail_next(
        Op::Identity,
        StorageError::ProcessLimit("打开的文件太多".into()),
        1,
    );
    let err = r.live.bring_online(&r.layer, &r.drivers, "a").unwrap_err();
    assert!(err.to_string().contains("打开的文件太多"), "{err}");
    // 它本来好好的：照常使用，还是原来的实例。
    assert_eq!(r.observed("a"), ObservedState::Online);
    assert!(Arc::ptr_eq(&before, &r.store("a")));
    assert_eq!(r.live.problem_of(r.id("a")), None);
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Already)
    );
}

#[test]
fn bringing_online_checks_the_identity_marker_and_says_whose_disk_it_is() {
    let r = rig();
    let (ida, idb) = (r.id("a"), r.id("b"));
    r.mem.control("a").unwrap().set_offline(true);
    let m = r.store("a");
    for _ in 0..3 {
        let _ = m.get(crate::storage::ObjectId([1; 16]));
    }
    wait_offline(&m);
    // a 的位置上接的是 b 的盘：拒绝，并说出这像是哪个存储位置；a 保持离线。
    r.meta
        .with(|c| {
            c.execute("UPDATE location SET config='name=b\n' WHERE name='a'", [])?;
            Ok(())
        })
        .unwrap();
    let err = r.live.bring_online(&r.layer, &r.drivers, "a").unwrap_err();
    assert_eq!(
        err,
        OnlineError::Mismatch {
            expected: ida,
            found: idb,
            found_name: Some("b".into()),
            path: None,
        }
    );
    assert!(err.to_string().contains("存储位置 b"), "{err}");
    assert_eq!(r.observed("a"), ObservedState::Offline);
    assert!(
        r.live
            .problem_of(ida)
            .is_some_and(|p| p.text.contains("身份标记不符"))
    );
    // 一块没有标记的新盘：也拒绝。
    r.meta
        .with(|c| {
            c.execute(
                "UPDATE location SET config='name=blank\n' WHERE name='a'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let err = r.live.bring_online(&r.layer, &r.drivers, "a").unwrap_err();
    assert!(
        matches!(err, OnlineError::Failed(ref m) if m.contains("没有身份标记")),
        "{err}"
    );
    // 换回原来的盘：上线成功，原因清掉。
    r.meta
        .with(|c| {
            c.execute("UPDATE location SET config='name=a\n' WHERE name='a'", [])?;
            Ok(())
        })
        .unwrap();
    r.mem.control("a").unwrap().set_offline(false);
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Online(DesiredState::Enabled))
    );
    assert_eq!(r.observed("a"), ObservedState::Online);
    assert_eq!(r.live.problem_of(ida), None);
}

#[test]
fn bringing_online_a_foreign_directory_is_refused_and_leaves_it_untouched() {
    let (meta, drivers, clock) = setup();
    let a = tempfile::tempdir().unwrap();
    let dir = a.path().join("disk");
    std::fs::create_dir(&dir).unwrap();
    add(&meta, &drivers, &clock, "a", "local-dir", dir_config(&dir)).unwrap();
    let meta = Arc::new(meta);
    set_desired(&meta, "a", DesiredState::Offline).unwrap();
    let live = LiveLocations::new(meta.clone(), &attach_all(&meta, &drivers).unwrap());
    let layer = crate::data::DataLayer::new(
        meta.clone(),
        Vec::new(),
        Arc::new(crate::clock::SystemClock),
        crate::data::Options::default(),
    )
    .unwrap();
    // 原来的盘拔走了，同一个路径上接着别的盘：另一个文件系统的，或者不是存储位置的目录。里面的
    // incoming/ 有用户的照片，和名字像临时文件的。
    std::fs::rename(&dir, a.path().join("away")).unwrap();
    let files = [
        dir.join("incoming/photo.jpg"),
        dir.join(format!("incoming/filestore-object.{}", "0a".repeat(16))),
    ];
    std::fs::create_dir_all(dir.join("incoming")).unwrap();
    for f in &files {
        std::fs::write(f, b"mine").unwrap();
    }
    for marker in [None, Some("0b".repeat(16))] {
        if let Some(m) = &marker {
            std::fs::write(dir.join(".location"), m).unwrap();
        }
        let err = live.bring_online(&layer, &drivers, "a").unwrap_err();
        assert_eq!(
            matches!(err, OnlineError::Mismatch { .. }),
            marker.is_some(),
            "{err}"
        );
        assert!(files.iter().all(|f| f.exists()), "{marker:?}");
        assert!(!dir.join(".lock").exists(), "{marker:?}");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1 + usize::from(marker.is_some())
        );
    }
}

#[test]
fn a_location_taken_offline_is_let_go_and_only_comes_back_through_bringing_online() {
    let r = rig();
    let ida = r.id("a");
    set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
    r.live.release_taken_offline(&r.layer);
    assert!(r.live.health_of(ida).is_none(), "下线之后放开了它");
    // 启动时也不接入下线的存储位置，也不当作没接入的问题。
    let attached = attach_all(&r.meta, &r.drivers).unwrap();
    assert_eq!(attached.managed.len(), 1);
    assert!(attached.problems.is_empty());
    // 只改期望状态不会接入它：它离线，等用户上线。
    set_desired(&r.meta, "a", DesiredState::Enabled).unwrap();
    r.live.release_taken_offline(&r.layer);
    assert_eq!(r.observed("a"), ObservedState::Offline);
    set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
    // 上线：接入、核对，期望状态改回启用。
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Online(DesiredState::Enabled))
    );
    assert_eq!(list(&r.meta).unwrap()[0].desired, DesiredState::Enabled);
    assert_eq!(r.observed("a"), ObservedState::Online);
    r.live.release_taken_offline(&r.layer);
    assert!(r.live.health_of(ida).is_some());
    r.write_file();
    assert_eq!((r.objects_on("a"), r.objects_on("b")), (1, 1));
}

#[test]
fn bringing_online_goes_back_to_read_only_if_it_was_read_only_before() {
    let r = rig();
    let desired = || list(&r.meta).unwrap()[0].clone();
    set_desired(&r.meta, "a", DesiredState::ReadOnly).unwrap();
    set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
    assert_eq!(desired().resume_desired, DesiredState::ReadOnly);
    r.live.release_taken_offline(&r.layer);
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Online(DesiredState::ReadOnly))
    );
    assert_eq!(desired().desired, DesiredState::ReadOnly);
    assert_eq!(
        desired().resume_desired,
        DesiredState::Enabled,
        "回到使用中就清掉"
    );
    // 只读的排空、排空中又下线：记着的仍是只读，上线回到只读（排空随之取消）。
    set_desired(&r.meta, "a", DesiredState::Drained).unwrap();
    set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
    assert_eq!(desired().resume_desired, DesiredState::ReadOnly);
    r.live.release_taken_offline(&r.layer);
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Online(DesiredState::ReadOnly))
    );
    // 启用时下线：上线回到启用。
    set_desired(&r.meta, "a", DesiredState::Enabled).unwrap();
    set_desired(&r.meta, "a", DesiredState::Offline).unwrap();
    r.live.release_taken_offline(&r.layer);
    assert_eq!(
        r.live.bring_online(&r.layer, &r.drivers, "a"),
        Ok(BroughtOnline::Online(DesiredState::Enabled))
    );
    assert_eq!(desired().desired, DesiredState::Enabled);
}
