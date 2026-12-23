//! 存储层的约定，写成对任何驱动都能跑的检查：参照模型对比（[`run_actions`]，随机测试也用它），
//! 和 `driver test` 命令逐项打印的 [`run`]。

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{LocationId, ObjectId, ObjectStore, StorageError};
use crate::util::random16;

/// 随机操作使用的 id 范围很小，让同一个 id 被反复操作。
pub const ID_SPACE: u8 = 4;

#[derive(Clone, Debug)]
pub enum Action {
    Put(u8, Vec<u8>),
    Get(u8),
    Delete(u8),
}

fn oid(n: u8) -> ObjectId {
    ObjectId([n; 16])
}

/// 把操作依次作用于 `store` 和参照模型；第一处不一致时返回说明。
pub fn run_actions<S: ObjectStore + ?Sized>(store: &S, actions: &[Action]) -> Result<(), String> {
    let mut model: HashMap<u8, Vec<u8>> = HashMap::new();
    for (step, action) in actions.iter().enumerate() {
        let (actual, expected) = match action {
            Action::Put(i, data) => {
                let expected = if model.contains_key(i) {
                    Err(StorageError::AlreadyExists)
                } else {
                    model.insert(*i, data.clone());
                    Ok(Vec::new())
                };
                (store.put(oid(*i), data).map(|()| Vec::new()), expected)
            }
            Action::Get(i) => (
                store.get(oid(*i)),
                model.get(i).cloned().ok_or(StorageError::NotFound),
            ),
            Action::Delete(i) => {
                let expected = model
                    .remove(i)
                    .map(|_| Vec::new())
                    .ok_or(StorageError::NotFound);
                (store.delete(oid(*i)).map(|()| Vec::new()), expected)
            }
        };
        if actual != expected {
            return Err(format!(
                "第 {step} 步 {action:?}：实际 {actual:?}，参照模型 {expected:?}"
            ));
        }
    }
    // 最后核对每个 id 的内容。
    for i in 0..ID_SPACE {
        let actual = store.get(oid(i));
        let expected = model.get(&i).cloned().ok_or(StorageError::NotFound);
        if actual != expected {
            return Err(format!(
                "结束时 id {i}：实际 {actual:?}，参照模型 {expected:?}"
            ));
        }
    }
    Ok(())
}

/// 让驱动接入，不先核对身份标记。
pub type ClaimUnchecked<S> = fn(&S, LocationId) -> Result<(), StorageError>;

/// 要检查的驱动。`S` 是它的实例。
pub struct Subject<'a, S: ObjectStore + ?Sized> {
    /// 打开一个新的实例。
    pub open: &'a dyn Fn() -> Result<Arc<S>, StorageError>,
    /// 强行结束一个实例的驱动进程；没有进程的驱动不给，跳过那几项。
    pub crash: Option<fn(&S)>,
    /// 不先核对身份标记，直接让驱动自己接入；外面没有包一层核对的驱动不给，平常的接入就是。
    pub claim: Option<ClaimUnchecked<S>>,
    /// 那里是这台机器上的哪个目录；是网盘之类的、或者不知道时不给，跳过要直接看目录的那一项。
    pub folder: Option<&'a Path>,
    /// 用户不想等了：不再做后面的，只清理。
    pub stopped: &'a (dyn Fn() -> bool + Sync),
    /// 写下了还没有删掉的，随时看得到：来不及清理时告诉用户留下了什么。
    pub left: &'a Mutex<Left>,
}

/// 测试写下了、（可能）还没有删掉的东西。
#[derive(Default)]
pub struct Left {
    pub marker: Option<LocationId>,
    pub objects: BTreeSet<ObjectId>,
}

/// 一项检查的结果：做了什么，或者哪里不对。
pub type Outcome = Result<String, String>;

/// 逐项检查，每做完一项报告一次。`big` 是大 object 的字节数。返回是不是全部通过。
///
/// 只在没有身份标记的地方做。中间出错、停下了也尽量把写下的删掉。
pub fn run<'r, S: ObjectStore + ?Sized>(
    subject: &'r Subject<'r, S>,
    big: usize,
    report: &mut dyn FnMut(&str, &Outcome),
) -> bool {
    let mut t = Run {
        subject,
        store: None,
        id: LocationId(random16()),
        big,
        undone: false,
    };
    type Step<'r, S> = (&'static str, fn(&mut Run<'r, S>) -> Outcome);
    let mut steps: Vec<Step<'r, S>> = vec![
        ("打开，那里还没有身份标记", Run::empty),
        ("写入和核对身份标记", Run::marker),
        ("写、读、删，只创建不覆盖", Run::basics),
        ("空的和大的 object", Run::sizes),
        ("正在写的，别人读不到一半", Run::unfinished),
        ("随机操作，和参照模型对比", Run::model),
        ("不同的 object 并发", Run::many),
        ("同一个 id 并发写，只有一个成功", Run::same_id),
        ("快照区", Run::snapshots),
        ("空间", Run::space),
        ("用着的时候，另一个实例接入不上", Run::second),
        ("关掉再打开，都还在；别的 id 接入不上", Run::reopen),
    ];
    if subject.crash.is_some() {
        steps.push(("接连写的时候驱动崩溃，再启动", Run::crash));
        steps.push(("写大的 object，在不同的时刻崩溃", Run::kills));
    }
    let mut good = true;
    for (n, (name, step)) in steps.into_iter().enumerate() {
        if (subject.stopped)() {
            good = false;
            break;
        }
        let r = step(&mut t);
        if (subject.stopped)() && r.is_err() {
            // 停下时正做着的这一项，说明不了什么。
            good = false;
            break;
        }
        good &= r.is_ok();
        report(name, &r);
        // 前两项不过，后面的都没有意义。
        if r.is_err() && n < 2 {
            break;
        }
    }
    if subject.left.lock().unwrap().marker.is_some() {
        let r = t.clean();
        good &= r.is_ok();
        report("清理", &r);
    }
    if let Some(folder) = subject.folder.filter(|_| t.undone && !(subject.stopped)()) {
        let r = t.spares(folder);
        good &= r.is_ok();
        if !((subject.stopped)() && r.is_err()) {
            report("撤销新建，原来就有的空目录还在", &r);
        }
    }
    if let Some(s) = &t.store {
        let _ = s.close();
    }
    good
}

struct Run<'a, S: ObjectStore + ?Sized> {
    subject: &'a Subject<'a, S>,
    store: Option<Arc<S>>,
    id: LocationId,
    big: usize,
    /// 清理时用 `uninit` 撤掉了身份标记。
    undone: bool,
}

/// 看上去随机、写法固定的内容。
fn content(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn want<T: PartialEq + std::fmt::Debug>(what: &str, got: T, expected: T) -> Result<(), String> {
    if got == expected {
        return Ok(());
    }
    // 内容可能很大，只给开头。
    let short = |v: &T| {
        let s = format!("{v:?}");
        match s.char_indices().nth(200) {
            Some((i, _)) => format!("{}…", &s[..i]),
            None => s,
        }
    };
    Err(format!(
        "{what}：应当是 {}，实际是 {}",
        short(&expected),
        short(&got)
    ))
}

fn worked<T>(what: &str, r: Result<T, StorageError>) -> Result<T, String> {
    r.map_err(|e| format!("{what}：{e}"))
}

fn worked_io<T>(what: &str, r: std::io::Result<T>) -> Result<T, String> {
    r.map_err(|e| format!("{what}：{e}"))
}

/// 一个新的 id，记着最后要删掉它。
fn fresh(left: &Mutex<Left>) -> ObjectId {
    let id = ObjectId(random16());
    left.lock().unwrap().objects.insert(id);
    id
}

/// 崩溃前后写过的一个 object：内容的种子和长度，写的时候有没有确认。
type Tried = (ObjectId, u64, usize, bool);

/// 确认了的要完整地在，没有确认的要么完整要么没有。返回各有几个：（确认了的、没有确认却完整的、没有的）。
fn survived<S: ObjectStore + ?Sized>(s: &S, tried: Vec<Tried>) -> Result<[usize; 3], String> {
    let mut out = [0; 3];
    for (id, seed, len, ok) in tried {
        match (s.get(id), ok) {
            (Ok(d), _) if d == content(seed, len) => out[usize::from(!ok)] += 1,
            (Ok(_), true) => return Err("确认写成功了的 object 内容不对".into()),
            (Ok(d), false) => {
                return Err(format!(
                    "没有写完的 object 读得到，内容是残缺的（{len} 字节的只有 {}）",
                    d.len()
                ));
            }
            (Err(StorageError::NotFound), true) => {
                return Err("确认写成功了的 object 不见了".into());
            }
            (Err(StorageError::NotFound), false) => out[2] += 1,
            (Err(e), _) => return Err(format!("读：{e}")),
        }
    }
    Ok(out)
}

impl<S: ObjectStore + ?Sized> Run<'_, S> {
    fn store(&self) -> Result<Arc<S>, String> {
        self.store.clone().ok_or_else(|| "没有打开".into())
    }

    fn new_id(&self) -> ObjectId {
        fresh(self.subject.left)
    }

    fn open(&mut self) -> Result<Arc<S>, String> {
        let s = worked("打开", (self.subject.open)())?;
        self.store = Some(s.clone());
        Ok(s)
    }

    /// 关掉现在的，打开一个新的，接入。刚崩溃过的可能要等一会儿。
    fn again(&mut self) -> Result<Arc<S>, String> {
        if let Some(old) = self.store.take() {
            let _ = old.close();
        }
        let begun = Instant::now();
        loop {
            let e = match (self.subject.open)() {
                Ok(s) => match s.claim(self.id) {
                    Ok(()) => {
                        self.store = Some(s.clone());
                        return Ok(s);
                    }
                    Err(e) => {
                        let _ = s.close();
                        e
                    }
                },
                Err(e) => e,
            };
            if e == StorageError::IdentityMismatch {
                return Err("再打开之后身份标记不对".into());
            }
            if begun.elapsed() > Duration::from_secs(90) {
                return Err(format!("90 秒之后还接入不上：{e}"));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn empty(&mut self) -> Outcome {
        let s = self.open()?;
        match worked("读身份标记", s.identity_from_device())? {
            None => Ok(String::new()),
            Some(_) => Err("那里已经有身份标记，是在用的存储位置；换一个地方测".into()),
        }
    }

    fn marker(&mut self) -> Outcome {
        let s = self.store()?;
        let other = LocationId(random16());
        want(
            "没有身份标记时接入",
            s.claim(self.id),
            Err(StorageError::IdentityMismatch),
        )?;
        // 从这里起那里可能有了标记，失败也要清理。
        self.subject.left.lock().unwrap().marker = Some(self.id);
        worked("写入身份标记", s.init(self.id))?;
        want("读回来", s.identity_from_device(), Ok(Some(self.id)))?;
        want("再写一次", s.init(other), Err(StorageError::AlreadyExists))?;
        want(
            "用别的 id 接入",
            s.claim(other),
            Err(StorageError::IdentityMismatch),
        )?;
        want("标记没有变", s.identity_from_device(), Ok(Some(self.id)))?;
        Ok(String::new())
    }

    fn basics(&mut self) -> Outcome {
        let s = self.store()?;
        let (a, missing) = (self.new_id(), ObjectId(random16()));
        worked("写", s.put(a, b"first"))?;
        want("读", s.get(a), Ok(b"first".to_vec()))?;
        want(
            "写已经有的 id",
            s.put(a, b"second!"),
            Err(StorageError::AlreadyExists),
        )?;
        want("原来的内容没有变", s.get(a), Ok(b"first".to_vec()))?;
        want("读没有的 id", s.get(missing), Err(StorageError::NotFound))?;
        want(
            "删没有的 id",
            s.delete(missing),
            Err(StorageError::NotFound),
        )?;
        worked("删", s.delete(a))?;
        want("读删掉的", s.get(a), Err(StorageError::NotFound))?;
        want("再删一次", s.delete(a), Err(StorageError::NotFound))?;
        Ok(String::new())
    }

    fn sizes(&mut self) -> Outcome {
        let s = self.store()?;
        for len in [0, 1, 65_537, self.big] {
            let id = self.new_id();
            let data = content(len as u64 + 7, len);
            worked(&format!("写 {len} 字节"), s.put(id, &data))?;
            let got = worked(&format!("读 {len} 字节"), s.get(id))?;
            if got != data {
                return Err(format!("{len} 字节的 object 读回来不一样"));
            }
        }
        Ok(format!("最大 {} 字节", self.big))
    }

    fn model(&mut self) -> Outcome {
        let s = self.store()?;
        let ids = (0..ID_SPACE).map(oid);
        self.subject.left.lock().unwrap().objects.extend(ids);
        let mut steps = 0;
        for _ in 0..3 {
            let dice = [random16(), random16(), random16()].concat();
            let actions: Vec<Action> = dice
                .chunks(2)
                .map(|d| {
                    let i = d[0] % ID_SPACE;
                    match d[1] % 8 {
                        0..=2 => Action::Put(i, content(u64::from(d[1]), usize::from(d[0]) / 4)),
                        3..=5 => Action::Get(i),
                        _ => Action::Delete(i),
                    }
                })
                .collect();
            steps += actions.len();
            run_actions(&*s, &actions)?;
            for i in 0..ID_SPACE {
                match s.delete(oid(i)) {
                    Ok(()) | Err(StorageError::NotFound) => {}
                    Err(e) => return Err(format!("删：{e}")),
                }
            }
        }
        Ok(format!("{steps} 步"))
    }

    fn many(&mut self) -> Outcome {
        let s = self.store()?;
        let ids: Vec<Vec<ObjectId>> = (0..8)
            .map(|_| (0..3).map(|_| self.new_id()).collect())
            .collect();
        std::thread::scope(|scope| {
            let running: Vec<_> = ids
                .iter()
                .enumerate()
                .map(|(t, ids)| {
                    let s = &s;
                    scope.spawn(move || -> Result<(), String> {
                        for (n, id) in ids.iter().enumerate() {
                            let data = content((t * 100 + n) as u64, 100_000 + t * 1000 + n);
                            worked("写", s.put(*id, &data))?;
                            if worked("读", s.get(*id))? != data {
                                return Err("并发时读到的内容不对".into());
                            }
                        }
                        Ok(())
                    })
                })
                .collect();
            running
                .into_iter()
                .try_for_each(|h| h.join().map_err(|_| "检查出错".to_string())?)
        })?;
        Ok("8 个同时".into())
    }

    fn same_id(&mut self) -> Outcome {
        let s = self.store()?;
        let id = self.new_id();
        let results: Vec<_> = std::thread::scope(|scope| {
            let running: Vec<_> = (0..4u64)
                .map(|n| {
                    let s = &s;
                    scope.spawn(move || s.put(id, &content(n, 50_000)))
                })
                .collect();
            running.into_iter().map(|h| h.join()).collect()
        });
        let mut winner = None;
        for (n, r) in results.into_iter().enumerate() {
            match r.map_err(|_| "检查出错".to_string())? {
                Ok(()) if winner.is_none() => winner = Some(n as u64),
                Ok(()) => return Err("有两个都说写成功了".into()),
                Err(StorageError::AlreadyExists) => {}
                Err(e) => return Err(format!("应当是“已存在”，实际是：{e}")),
            }
        }
        let winner = winner.ok_or("一个也没有成功")?;
        if worked("读", s.get(id))? != content(winner, 50_000) {
            return Err("内容不是说成功的那一个写的".into());
        }
        Ok(String::new())
    }

    fn snapshots(&mut self) -> Outcome {
        let s = self.store()?;
        let name = "filestore-driver-test.snapshot";
        let data = content(3, 3 * 1024 * 1024 + 5);
        let put = |d: &[u8]| s.put_snapshot(name, &mut &d[..], d.len() as u64);
        match put(&data) {
            Err(StorageError::Unsupported) => {
                return Ok("驱动没有快照区：元数据库快照不会放在这里".into());
            }
            r => worked("写", r)?,
        }
        let checked = (|| {
            want(
                "写已经有的名字",
                put(b"x"),
                Err(StorageError::AlreadyExists),
            )?;
            let mut got = Vec::new();
            worked("读", s.get_snapshot(name, &mut got))?;
            if got != data {
                return Err("读回来不一样".into());
            }
            let names = worked("列出", s.list_snapshots())?;
            want("列出的名字", names, vec![name.to_string()])
        })();
        let removed = worked("删", s.delete_snapshot(name));
        checked?;
        removed?;
        want(
            "读删掉的",
            s.get_snapshot(name, &mut Vec::new()),
            Err(StorageError::NotFound),
        )?;
        want("列出的名字", s.list_snapshots(), Ok(Vec::new()))?;
        Ok(String::new())
    }

    fn space(&mut self) -> Outcome {
        let st = worked("查空间", self.store()?.stat())?;
        Ok(match (st.total, st.free) {
            (None, None) => "给不出：保留空间在这里不起作用".into(),
            (total, free) => {
                let text = |v: Option<u64>| v.map_or("未知".into(), crate::reserve::size_text);
                format!("总 {}，可用 {}", text(total), text(free))
            }
        })
    }

    /// 大的 object 正在写的时候一直读它：要么没有，要么完整。
    fn unfinished(&mut self) -> Outcome {
        let s = self.store()?;
        let (mut early, mut looks) = (0, 0);
        for n in 0..3 {
            let (id, data) = (self.new_id(), content(40 + n, self.big));
            std::thread::scope(|scope| {
                let writing = scope.spawn(|| s.put(id, &data));
                while !writing.is_finished() {
                    looks += 1;
                    match s.get(id) {
                        Ok(d) if d == data => early += 1,
                        Ok(d) => {
                            return Err(format!(
                                "还没有写完就读得到，{} 字节的只有 {}：要先写到别的名字，写完再改名",
                                data.len(),
                                d.len()
                            ));
                        }
                        Err(StorageError::NotFound) => {}
                        Err(e) => return Err(format!("读：{e}")),
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                writing
                    .join()
                    .map_err(|_| "检查出错".to_string())?
                    .map_err(|e| format!("写：{e}"))
            })?;
        }
        Ok(format!("写的时候读了 {looks} 次，{early} 次已经完整"))
    }

    /// 这个实例用着的时候再打开一个：接入不上，也不影响用着的。
    fn second(&mut self) -> Outcome {
        let s = self.store()?;
        let two = worked("再打开一个实例", (self.subject.open)())?;
        let seen = two.identity_from_device();
        let claimed = two.claim(self.id);
        let _ = two.close();
        want("它读身份标记", seen, Ok(Some(self.id)))?;
        match claimed {
            Err(StorageError::NeedsAttention(_)) => {}
            Ok(()) => {
                return Err(
                    "它也接入了：接入时要占住存储位置，不能让两个程序同时用（见 claim）".into(),
                );
            }
            Err(e) => return Err(format!("它接入时应当说正被占用，实际是：{e}")),
        }
        let id = self.new_id();
        worked("原来的实例写", s.put(id, b"still"))?;
        want("原来的实例读", s.get(id), Ok(b"still".to_vec()))?;
        want(
            "身份标记没有变",
            s.identity_from_device(),
            Ok(Some(self.id)),
        )?;
        Ok("在这台机器上；不同机器之间没有测".into())
    }

    fn reopen(&mut self) -> Outcome {
        let id = self.new_id();
        let old = self.store()?;
        worked("写", old.put(id, b"stays"))?;
        worked("关掉", old.close())?;
        want("关掉之后再读", old.get(id), Err(StorageError::Unavailable))?;
        let s = self.open()?;
        want("读身份标记", s.identity_from_device(), Ok(Some(self.id)))?;
        if let Some(claim) = self.subject.claim {
            want(
                "让驱动用别的 id 接入",
                claim(&s, LocationId(random16())),
                Err(StorageError::IdentityMismatch),
            )?;
            want("标记没有变", s.identity_from_device(), Ok(Some(self.id)))?;
        }
        worked("接入", s.claim(self.id))?;
        want("读", s.get(id), Ok(b"stays".to_vec()))?;
        Ok(String::new())
    }

    fn crash(&mut self) -> Outcome {
        const WRITERS: u64 = 4;
        let s = self.store()?;
        let crash = self.subject.crash.ok_or("没有办法结束它")?;
        // 每个写的人接连写，直到出错；写成了几个之后结束驱动。
        let left = self.subject.left;
        let tried: Vec<Tried> = std::thread::scope(|scope| {
            let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let running: Vec<_> = (0..WRITERS)
                .map(|t| {
                    let (s, done) = (&s, done.clone());
                    scope.spawn(move || {
                        let mut out = Vec::new();
                        for n in 0..200 {
                            let (id, seed) = (fresh(left), t * 1000 + n);
                            let ok = s.put(id, &content(seed, 300_000)).is_ok();
                            out.push((id, seed, 300_000, ok));
                            if !ok {
                                break;
                            }
                            done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        out
                    })
                })
                .collect();
            let begun = Instant::now();
            while done.load(std::sync::atomic::Ordering::SeqCst) < 6
                && begun.elapsed() < Duration::from_secs(60)
                && running.iter().any(|h| !h.is_finished())
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            crash(&s);
            running
                .into_iter()
                .flat_map(|h| h.join().unwrap_or_default())
                .collect()
        });
        // 再启动要隔一会儿：等到能用。
        let begun = Instant::now();
        loop {
            match s.identity_from_device() {
                Ok(Some(id)) if id == self.id => break,
                Err(StorageError::IdentityMismatch) | Ok(_) => {
                    return Err("再启动之后身份标记不对".into());
                }
                Err(e) if begun.elapsed() > Duration::from_secs(90) => {
                    return Err(format!("90 秒之后还不能用：{e}"));
                }
                Err(_) if (self.subject.stopped)() => return Err("停下了".into()),
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        let [confirmed, whole, absent] = survived(&*s, tried)?;
        if confirmed == 0 {
            return Err("一个也没有写成，说明不了什么".into());
        }
        Ok(format!(
            "确认了的 {confirmed} 个都在；没有确认的，完整的 {whole} 个、没有的 {absent} 个"
        ))
    }

    /// 写到一半的时刻只占很短一段：先量写一个要多久，再在这段时间里挑不同的时刻结束驱动。
    fn kills(&mut self) -> Outcome {
        const ROUNDS: u32 = 30;
        const WRITERS: u64 = 3;
        // 慢的地方（网盘）不做完全部的次数。
        const ENOUGH: Duration = Duration::from_secs(40);
        let crash = self.subject.crash.ok_or("没有办法结束它")?;
        let mut s = self.again()?;
        let id = self.new_id();
        let begun = Instant::now();
        worked("写", s.put(id, &content(50, self.big)))?;
        let mut one = begun.elapsed();
        let begun = Instant::now();
        // `caught`：结束的时候还有没写完的，有几次。
        let (mut total, mut rounds, mut caught) = ([0; 3], 0, 0);
        for n in 0..ROUNDS {
            if (self.subject.stopped)() || (caught >= 3 && begun.elapsed() > ENOUGH) {
                break;
            }
            // 几个同时写比一个慢：时刻铺到两倍的时间。隔着取，次数不够时也早晚都有。
            // 刚开始写的那一刻最看不出什么，放在最后。
            let at = one.mul_f64(f64::from((n + 1) * 11 % ROUNDS) * 2.0 / f64::from(ROUNDS));
            let tried: Vec<Tried> = std::thread::scope(|scope| {
                let running: Vec<_> = (0..WRITERS)
                    .map(|t| {
                        let (s, left, len) = (&s, self.subject.left, self.big);
                        let seed = 60 + u64::from(n) * WRITERS + t;
                        let (id, data) = (fresh(left), content(seed, len));
                        scope.spawn(move || (id, seed, len, s.put(id, &data).is_ok()))
                    })
                    .collect();
                std::thread::sleep(at);
                crash(&s);
                running.into_iter().filter_map(|h| h.join().ok()).collect()
            });
            s = self.again()?;
            let ids: Vec<ObjectId> = tried.iter().map(|t| t.0).collect();
            let seen = survived(&*s, tried)?;
            (0..3).for_each(|i| total[i] += seen[i]);
            if seen[1] + seen[2] > 0 {
                caught += 1;
            } else {
                // 都写完了才结束它：量的那一次碰巧慢，之后早一些。
                one /= 2;
            }
            rounds += 1;
            // 都很大：看过就删，不攒着。
            for id in ids {
                if matches!(s.delete(id), Ok(()) | Err(StorageError::NotFound)) {
                    self.subject.left.lock().unwrap().objects.remove(&id);
                }
            }
        }
        let [confirmed, whole, absent] = total;
        Ok(format!(
            "结束了 {rounds} 次；确认了的 {confirmed} 个都在；没有确认的，完整的 {whole} 个、没有的 {absent} 个"
        ))
    }

    fn clean(&mut self) -> Outcome {
        let s = match self.store.clone() {
            Some(s) => match s.identity_from_device() {
                Ok(Some(id)) if id == self.id => s,
                // 标记没有写成。
                Ok(None) => {
                    self.subject.left.lock().unwrap().marker = None;
                    return Ok("没有写下什么".into());
                }
                // 前面出过错的，换一个新的实例试。
                _ => self.again()?,
            },
            None => self.again()?,
        };
        let mut failed = None;
        let left = || self.subject.left.lock().unwrap();
        let ids = left().objects.clone();
        for id in ids {
            match s.delete(id) {
                Ok(()) | Err(StorageError::NotFound) => {
                    left().objects.remove(&id);
                }
                Err(e) => failed = Some(e),
            }
        }
        if let Some(e) = failed {
            return Err(format!("有 object 没删掉：{e}"));
        }
        match s.uninit(self.id) {
            Ok(()) => {
                want("删掉了身份标记", s.identity_from_device(), Ok(None))?;
                left().marker = None;
                self.undone = true;
                Ok("都删掉了".into())
            }
            Err(StorageError::Unsupported) => Ok(
                "写的 object 都删掉了；身份标记和空目录还在（驱动没有 uninit），要自己删".into(),
            ),
            Err(e) => Err(format!("删身份标记：{e}")),
        }
    }

    /// 添加没有成功时用 `uninit` 撤销，那里可能是用户自己的目录：只能删驱动自己建的，原来就有的空目录
    /// （包括根目录）要留着。撤销前换一个实例，和驱动写下标记之后就崩溃了时一样。
    fn spares(&mut self, folder: &Path) -> Outcome {
        let there = folder.exists();
        let theirs = folder.join(format!("filestore-driver-test-{}", ObjectId(random16())));
        let r = (|| {
            worked_io("建目录", std::fs::create_dir_all(theirs.join("empty")))?;
            self.undo(folder)?;
            if !theirs.join("empty").is_dir() {
                return Err("把别人的空目录也删掉了：只能删驱动自己建的".into());
            }
            if there {
                return Ok(String::new());
            }
            worked_io("删目录", std::fs::remove_dir_all(&theirs))?;
            self.undo(folder)?;
            if !folder.is_dir() {
                return Err("根目录原来就有，也删掉了：只有 init 建的才能删".into());
            }
            Ok(String::new())
        })();
        if let Some(s) = self.store.take() {
            let _ = s.close();
        }
        let _ = std::fs::remove_dir_all(&theirs);
        // 整个都是这里建的，没有撤掉的也一起删。
        if !there && std::fs::remove_dir_all(folder).is_ok() {
            self.subject.left.lock().unwrap().marker = None;
        }
        r
    }

    /// 在 `folder` 里新建、写一个再删掉、换一个实例撤销；做完那里的东西要和原来一样。
    fn undo(&mut self, folder: &Path) -> Result<(), String> {
        let names = || -> Result<BTreeSet<_>, String> {
            let list = worked_io("列目录", std::fs::read_dir(folder))?;
            Ok(list.flatten().map(|e| e.file_name()).collect())
        };
        let before = names()?;
        self.id = LocationId(random16());
        let s = self.open()?;
        self.subject.left.lock().unwrap().marker = Some(self.id);
        worked("写入身份标记", s.init(self.id))?;
        let object = ObjectId(random16());
        worked("写", s.put(object, b"x"))?;
        worked("删", s.delete(object))?;
        let s = self.again()?;
        worked("撤销", s.uninit(self.id))?;
        self.subject.left.lock().unwrap().marker = None;
        // 根目录不见了的由调用方说。
        if folder.exists() {
            let more: Vec<_> = names()?.difference(&before).cloned().collect();
            if !more.is_empty() {
                return Err(format!("撤销之后还留着自己建的：{more:?}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::memory::MemoryStore;
    use crate::storage::{Config, Driver, local::LocalDirDriver};

    fn outcomes(
        open: &dyn Fn() -> Result<Arc<dyn ObjectStore>, StorageError>,
    ) -> (bool, Vec<(String, Outcome)>) {
        let mut out = Vec::new();
        let subject = Subject {
            open,
            crash: None,
            claim: None,
            folder: None,
            stopped: &|| false,
            left: &Mutex::default(),
        };
        let good = run(&subject, 100_000, &mut |n, r| {
            out.push((n.into(), r.clone()))
        });
        (good, out)
    }

    #[test]
    fn the_local_directory_driver_keeps_the_contract() {
        let d = tempfile::tempdir().unwrap();
        let config = Config::new().with("path", d.path().to_str().unwrap());
        let (good, out) = outcomes(&|| Ok(Arc::from(LocalDirDriver.open(&config)?)));
        assert!(good, "{out:#?}");
        assert!(
            out.iter().any(|(n, _)| n.starts_with("关掉再打开")),
            "{out:#?}"
        );
    }

    /// 会撒谎的驱动：`put` 覆盖已有的。
    #[test]
    fn a_driver_that_overwrites_is_found_out() {
        struct Overwrites(MemoryStore);
        impl ObjectStore for Overwrites {
            fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
                let _ = self.0.delete(id);
                self.0.put(id, data)
            }
            fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
                self.0.get(id)
            }
            fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
                self.0.delete(id)
            }
            fn stat(&self) -> Result<crate::storage::Stat, StorageError> {
                self.0.stat()
            }
            fn limits(&self) -> crate::storage::Limits {
                self.0.limits()
            }
            fn capabilities(&self) -> crate::storage::Capabilities {
                self.0.capabilities()
            }
            fn identity(&self) -> Result<Option<LocationId>, StorageError> {
                self.0.identity()
            }
            fn init(&self, id: LocationId) -> Result<(), StorageError> {
                self.0.init(id)
            }
            fn close(&self) -> Result<(), StorageError> {
                self.0.close()
            }
        }
        let (good, out) = outcomes(&|| Ok(Arc::new(Overwrites(MemoryStore::standalone(None).0))));
        assert!(!good);
        let failed = out
            .iter()
            .find(|(n, _)| n.contains("只创建不覆盖"))
            .unwrap();
        assert!(
            failed.1.as_ref().unwrap_err().contains("写已经有的 id"),
            "{out:#?}"
        );
    }
}
