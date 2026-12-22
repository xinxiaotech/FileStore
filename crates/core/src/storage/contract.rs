//! 存储层的约定，写成对任何驱动都能跑的检查：参照模型对比（[`run_actions`]，随机测试也用它），
//! 和 `driver test` 命令逐项打印的 [`run`]。

use std::collections::{BTreeSet, HashMap};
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
pub fn run_actions(store: &dyn ObjectStore, actions: &[Action]) -> Result<(), String> {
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

/// 要检查的驱动。
pub struct Subject<'a> {
    /// 打开一个新的实例。
    pub open: &'a dyn Fn() -> Result<Arc<dyn ObjectStore>, StorageError>,
    /// 强行结束最近打开的那个实例的驱动进程；没有进程的驱动不给，跳过那一项。
    pub crash: Option<&'a dyn Fn()>,
    /// 撤销写入身份标记；做不到时不给。
    pub uninit: Option<&'a dyn Fn(LocationId) -> Result<(), StorageError>>,
}

/// 一项检查的结果：做了什么，或者哪里不对。
pub type Outcome = Result<String, String>;

/// 逐项检查，每做完一项报告一次。`big` 是大 object 的字节数。返回是不是全部通过。
///
/// 只在没有身份标记的地方做。中间出错也尽量把写下的删掉。
pub fn run(subject: &Subject, big: usize, report: &mut dyn FnMut(&str, &Outcome)) -> bool {
    let mut t = Run {
        subject,
        store: None,
        id: LocationId(random16()),
        initialized: false,
        written: Mutex::default(),
        big,
    };
    let mut good = true;
    let mut step = |name: &str, r: Outcome| {
        good &= r.is_ok();
        report(name, &r);
        r.is_ok()
    };
    // 前两项不过，后面的都没有意义。
    if step("打开，那里还没有身份标记", t.empty()) && step("写入和核对身份标记", t.marker())
    {
        step("写、读、删，只创建不覆盖", t.basics());
        step("空的和大的 object", t.sizes());
        step("随机操作，和参照模型对比", t.model());
        step("不同的 object 并发", t.many());
        step("同一个 id 并发写，只有一个成功", t.same_id());
        step("快照区", t.snapshots());
        step("空间", t.space());
        step("关掉再打开，都还在", t.reopen());
        if subject.crash.is_some() {
            step("写到一半驱动崩溃，再启动", t.crash());
        }
    }
    if t.initialized {
        step("清理", t.clean());
    }
    if let Some(s) = &t.store {
        let _ = s.close();
    }
    good
}

struct Run<'a> {
    subject: &'a Subject<'a>,
    store: Option<Arc<dyn ObjectStore>>,
    id: LocationId,
    initialized: bool,
    /// 可能写下了的 object，最后要删掉。
    written: Mutex<BTreeSet<ObjectId>>,
    big: usize,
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

/// 一个新的 id，记着最后要删掉它。
fn fresh(written: &Mutex<BTreeSet<ObjectId>>) -> ObjectId {
    let id = ObjectId(random16());
    written.lock().unwrap().insert(id);
    id
}

impl Run<'_> {
    fn store(&self) -> Result<Arc<dyn ObjectStore>, String> {
        self.store.clone().ok_or_else(|| "没有打开".into())
    }

    fn new_id(&self) -> ObjectId {
        fresh(&self.written)
    }

    fn open(&mut self) -> Result<Arc<dyn ObjectStore>, String> {
        let s = worked("打开", (self.subject.open)())?;
        self.store = Some(s.clone());
        Ok(s)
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
        self.initialized = true;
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
        self.written.lock().unwrap().extend((0..ID_SPACE).map(oid));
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
            run_actions(s.as_ref(), &actions)?;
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

    fn reopen(&mut self) -> Outcome {
        let id = self.new_id();
        let old = self.store()?;
        worked("写", old.put(id, b"stays"))?;
        worked("关掉", old.close())?;
        want("关掉之后再读", old.get(id), Err(StorageError::Unavailable))?;
        let s = self.open()?;
        want("读身份标记", s.identity_from_device(), Ok(Some(self.id)))?;
        worked("接入", s.claim(self.id))?;
        want("读", s.get(id), Ok(b"stays".to_vec()))?;
        Ok(String::new())
    }

    fn crash(&mut self) -> Outcome {
        const WRITERS: u64 = 4;
        let s = self.store()?;
        let crash = self.subject.crash.ok_or("没有办法结束它")?;
        // 每个写的人接连写，直到出错；写成了几个之后结束驱动。
        let tried: Vec<(ObjectId, u64, bool)> = std::thread::scope(|scope| {
            let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let running: Vec<_> = (0..WRITERS)
                .map(|t| {
                    let (s, written, done) = (&s, &self.written, done.clone());
                    scope.spawn(move || {
                        let mut out = Vec::new();
                        for n in 0..200 {
                            let (id, seed) = (fresh(written), t * 1000 + n);
                            let ok = s.put(id, &content(seed, 300_000)).is_ok();
                            out.push((id, seed, ok));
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
            crash();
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
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        let (mut confirmed, mut whole, mut absent) = (0, 0, 0);
        for (id, seed, ok) in tried {
            match (s.get(id), ok) {
                (Ok(d), _) if d == content(seed, 300_000) => {
                    confirmed += usize::from(ok);
                    whole += usize::from(!ok);
                }
                (Ok(_), true) => return Err("确认写成功了的 object 内容不对".into()),
                (Ok(_), false) => {
                    return Err("没有写完的 object 读得到，内容是残缺的".into());
                }
                (Err(StorageError::NotFound), true) => {
                    return Err("确认写成功了的 object 不见了".into());
                }
                (Err(StorageError::NotFound), false) => absent += 1,
                (Err(e), _) => return Err(format!("读：{e}")),
            }
        }
        if confirmed == 0 {
            return Err("一个也没有写成，说明不了什么".into());
        }
        Ok(format!(
            "确认了的 {confirmed} 个都在；没有确认的，完整的 {whole} 个、没有的 {absent} 个"
        ))
    }

    fn clean(&mut self) -> Outcome {
        let s = match self.store()? {
            s if s.identity_from_device().is_ok() => s,
            // 前面出过错的，换一个新的实例试。
            old => {
                let _ = old.close();
                let s = self.open()?;
                worked("接入", s.claim(self.id))?;
                s
            }
        };
        let mut failed = None;
        for id in std::mem::take(&mut *self.written.lock().unwrap()) {
            match s.delete(id) {
                Ok(()) | Err(StorageError::NotFound) => {}
                Err(e) => failed = Some(e),
            }
        }
        if let Some(e) = failed {
            return Err(format!("有 object 没删掉：{e}"));
        }
        match self.subject.uninit.map(|f| f(self.id)) {
            Some(Ok(())) => {
                want("删掉了身份标记", s.identity_from_device(), Ok(None))?;
                Ok("都删掉了".into())
            }
            None | Some(Err(StorageError::Unsupported)) => Ok(
                "写的 object 都删掉了；身份标记和空目录还在（驱动没有 uninit），要自己删".into(),
            ),
            Some(Err(e)) => Err(format!("删身份标记：{e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::memory::MemoryStore;
    use crate::storage::{Config, Driver, local::LocalDirDriver};

    fn outcomes(subject: &Subject) -> (bool, Vec<(String, Outcome)>) {
        let mut out = Vec::new();
        let good = run(subject, 100_000, &mut |n, r| {
            out.push((n.into(), r.clone()))
        });
        (good, out)
    }

    #[test]
    fn the_local_directory_driver_keeps_the_contract() {
        let d = tempfile::tempdir().unwrap();
        let config = Config::new().with("path", d.path().to_str().unwrap());
        let (good, out) = outcomes(&Subject {
            open: &|| Ok(Arc::from(LocalDirDriver.open(&config)?)),
            crash: None,
            uninit: None,
        });
        assert!(good, "{out:#?}");
        assert!(
            out.iter().any(|(n, _)| n == "关掉再打开，都还在"),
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
        let (good, out) = outcomes(&Subject {
            open: &|| Ok(Arc::new(Overwrites(MemoryStore::standalone(None).0))),
            crash: None,
            uninit: None,
        });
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
