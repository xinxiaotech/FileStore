//! 模拟的盘：记着哪些已经落盘、哪些只在缓存里，能在任何一步断电、出错、写满。

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};

use super::files::{Files, INCOMING, SEGMENT, SegmentFile};

/// 测试用的随机数，同样的种子总是一样。
#[derive(Clone)]
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ (x >> 31)
    }
    /// 小于 `n`。
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

#[derive(Clone, Default)]
struct Data {
    /// 现在读到的。
    now: Vec<u8>,
    /// 已经落盘的。
    durable: Vec<u8>,
    /// 写了、还没有落盘的。
    pending: Vec<(usize, Vec<u8>)>,
    /// 落盘失败了、盘上没有的：缓存里读得到，再落盘也不会写下去。
    lost: Vec<(usize, Vec<u8>)>,
    /// 读不出来的地方。
    bad: Vec<Range<u64>>,
}

#[derive(Clone)]
enum NameChange {
    Add(String, u64),
    Rename(String, String, u64),
    Remove(String),
}

fn apply(names: &mut BTreeMap<String, u64>, c: &NameChange) {
    match c {
        NameChange::Add(n, i) => drop(names.insert(n.clone(), *i)),
        NameChange::Rename(a, b, i) => {
            names.remove(a);
            names.insert(b.clone(), *i);
        }
        NameChange::Remove(n) => drop(names.remove(n)),
    }
}

/// 断电时没有落盘的怎样。
#[derive(Clone, Copy, Debug)]
pub enum Unsynced {
    /// 都没有写下去。
    Lost,
    /// 都写下去了。
    Kept,
    /// 每 512 字节各自在或不在，文件名的改动只到其中一步，或者随便少几步。
    Mixed,
}

/// 第几步出什么错。
#[derive(Clone, Copy, Debug)]
pub enum Fault {
    Io,
    Full,
    /// 其实做成了，却报告出错：网络上的目录丢了回答时就是这样。
    Done,
}

impl Fault {
    /// 照样做这一步。
    fn done(fault: Option<Fault>) -> bool {
        matches!(fault, None | Some(Fault::Done))
    }
}

struct World {
    files: BTreeMap<u64, Data>,
    names: BTreeMap<String, u64>,
    durable_names: BTreeMap<String, u64>,
    pending_names: Vec<NameChange>,
    next: u64,
    steps: u64,
    syncs: u64,
    /// 做到这一步断电。
    cut: Option<u64>,
    off: bool,
    fault: Option<(u64, Fault)>,
    capacity: Option<u64>,
    /// 删不掉的（只读的、别的程序占着的）。
    stays: BTreeSet<String>,
    /// 从缓存里去掉过的，每次从哪里到哪里。
    skips: Vec<(u64, u64)>,
    /// 每次只写下、读出一部分。
    short: bool,
    /// 再读这么多次时，这一次读不出来。
    fail_read: Option<u64>,
    /// 像 Windows 上不肯立刻去掉名字的文件系统那样删文件：删到一半、或者还有打开着的时候，名字还在，打开它、再删
    /// 它都被拒绝；都关掉了才没有。
    lingers: bool,
    /// 删了、名字还在的。
    doomed: BTreeSet<String>,
    /// 每个文件打开着几处。
    handles: BTreeMap<u64, usize>,
    /// 去不掉缓存（Windows、macOS 上就是这样）：落盘失败过的，读到的一直是缓存里的。
    keeps_cache: bool,
    /// 落盘卡住，和有没有卡在那里的。
    hang: bool,
    hanging: bool,
    random: Random,
}

#[derive(Clone)]
pub struct Sim(Arc<Mutex<World>>);

struct SimFile {
    sim: Sim,
    file: u64,
}

impl Drop for SimFile {
    fn drop(&mut self) {
        let mut w = self.sim.world();
        let left = w.handles.get_mut(&self.file).expect("打开着");
        *left -= 1;
        if *left == 0 {
            w.handles.remove(&self.file);
            w.finish_removals();
        }
    }
}

fn off() -> io::Error {
    io::Error::other("断电了")
}

impl World {
    fn alive(&self) -> io::Result<()> {
        if self.off { Err(off()) } else { Ok(()) }
    }

    /// 会改动盘上的一步。返回这一步要不要出错；断电的那一步照样做（做没做成由断电时的办法定），
    /// 做完再说断电了。
    fn step(&mut self) -> io::Result<Option<Fault>> {
        self.alive()?;
        self.steps += 1;
        if self.cut == Some(self.steps) {
            self.off = true;
        }
        Ok(self.fault.filter(|(n, _)| *n == self.steps).map(|f| f.1))
    }

    /// 做成了的一步怎样回答。
    fn ended(&self, fault: Option<Fault>) -> io::Result<()> {
        self.alive()?;
        fault.map_or(Ok(()), |f| Err(failure(f)))
    }

    fn handle(&mut self, sim: &Sim, file: u64) -> Arc<dyn SegmentFile> {
        *self.handles.entry(file).or_default() += 1;
        let sim = sim.clone();
        Arc::new(SimFile { sim, file })
    }

    /// 删了的里面，已经没有打开着的，名字去掉。
    fn finish_removals(&mut self) {
        for name in std::mem::take(&mut self.doomed) {
            match self.names.get(&name) {
                Some(file) if self.handles.contains_key(file) => drop(self.doomed.insert(name)),
                Some(_) => {
                    let c = NameChange::Remove(name);
                    apply(&mut self.names, &c);
                    self.pending_names.push(c);
                }
                None => {}
            }
        }
    }

    fn used(&self) -> u64 {
        let named = self.names.values().map(|i| self.files[i].now.len() as u64);
        named.sum()
    }
}

fn failure(f: Fault) -> io::Error {
    match f {
        Fault::Io => io::Error::other("模拟的设备错误"),
        Fault::Done => io::Error::other("模拟的设备错误，其实做成了"),
        Fault::Full => io::ErrorKind::StorageFull.into(),
    }
}

fn put(to: &mut Vec<u8>, at: usize, bytes: &[u8]) {
    if to.len() < at + bytes.len() {
        to.resize(at + bytes.len(), 0);
    }
    to[at..at + bytes.len()].copy_from_slice(bytes);
}

impl Sim {
    pub fn new(seed: u64) -> Self {
        Self(Arc::new(Mutex::new(World {
            files: BTreeMap::new(),
            names: BTreeMap::new(),
            durable_names: BTreeMap::new(),
            pending_names: Vec::new(),
            next: 0,
            steps: 0,
            syncs: 0,
            cut: None,
            off: false,
            fault: None,
            capacity: None,
            stays: BTreeSet::new(),
            skips: Vec::new(),
            short: false,
            fail_read: None,
            lingers: false,
            doomed: BTreeSet::new(),
            handles: BTreeMap::new(),
            keeps_cache: false,
            hang: false,
            hanging: false,
            random: Random(seed),
        })))
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.0.lock().unwrap()
    }

    pub fn files(&self) -> Arc<dyn Files> {
        Arc::new(self.clone())
    }

    pub fn steps(&self) -> u64 {
        self.world().steps
    }
    pub fn syncs(&self) -> u64 {
        self.world().syncs
    }
    pub fn skips(&self) -> Vec<(u64, u64)> {
        self.world().skips.clone()
    }
    pub fn is_off(&self) -> bool {
        self.world().off
    }
    /// 再做 `n` 步就断电。
    pub fn cut_after(&self, n: u64) {
        let mut w = self.world();
        w.cut = Some(w.steps + n);
    }
    pub fn fault_after(&self, n: u64, f: Fault) {
        let mut w = self.world();
        w.fault = Some((w.steps + n, f));
    }
    /// 从现在起第 `n` 次读（从 1 数）读不出来，只这一次。
    pub fn fail_read(&self, n: u64) {
        self.world().fail_read = Some(n);
    }
    /// 从现在起 `skip_cache` 什么也不做，断电、重新接入之后也是。
    pub fn keep_cache(&self) {
        self.world().keeps_cache = true;
    }
    /// 从现在起删文件像 Windows 上那样，断电、重新接入之后也是。
    pub fn linger(&self) {
        self.world().lingers = true;
    }
    /// 从现在起落盘都卡住，或者不再卡住。
    pub fn hang(&self, on: bool) {
        self.world().hang = on;
    }
    pub fn is_hanging(&self) -> bool {
        self.world().hanging
    }
    pub fn no_fault(&self) {
        self.world().fault = None;
    }
    pub fn capacity(&self, n: Option<u64>) {
        self.world().capacity = n;
    }
    /// 从现在起，这几个文件删不掉；接回来之后仍然删不掉。
    pub fn cannot_remove(&self, names: impl IntoIterator<Item = String>) {
        self.world().stays = names.into_iter().collect();
    }
    pub fn short(&self) {
        self.world().short = true;
    }

    /// 断电，再接上：盘上现在是什么样。上次留在 `incoming/` 里的由接入时清掉，这里也一样。
    pub fn power_cut(&self, how: Unsynced, seed: u64) -> Self {
        let w = self.world();
        let mut r = Random(seed);
        let mut names = w.durable_names.clone();
        let prefix = r.below(w.pending_names.len() as u64 + 1) as usize;
        let ordered = r.chance(60);
        for (i, c) in w.pending_names.iter().enumerate() {
            let there = match how {
                Unsynced::Lost => false,
                Unsynced::Kept => true,
                Unsynced::Mixed if ordered => i < prefix,
                Unsynced::Mixed => r.chance(50),
            };
            if there {
                apply(&mut names, c);
            }
        }
        names.retain(|n, _| !n.starts_with(INCOMING));
        let out = Self::new(seed);
        let mut files = BTreeMap::new();
        for i in names.values() {
            let d = &w.files[i];
            let mut disk = d.durable.clone();
            let part = [10, 50, 90][r.below(3) as usize];
            match how {
                Unsynced::Lost => {}
                Unsynced::Kept => {
                    d.pending.iter().for_each(|(at, b)| put(&mut disk, *at, b));
                }
                Unsynced::Mixed => {
                    if r.chance(50) {
                        disk.resize(d.now.len(), 0);
                    }
                    for (at, b) in d.pending.iter().flat_map(sectors) {
                        if r.chance(part) {
                            put(&mut disk, at, b);
                        }
                    }
                }
            }
            files.insert(
                *i,
                Data {
                    now: disk.clone(),
                    durable: disk,
                    bad: d.bad.clone(),
                    ..Data::default()
                },
            );
        }
        {
            let mut o = out.world();
            o.files = files;
            o.durable_names = names.clone();
            o.names = names;
            o.next = w.next;
            o.capacity = w.capacity;
            o.stays = w.stays.clone();
            o.keeps_cache = w.keeps_cache;
            o.lingers = w.lingers;
        }
        out
    }

    /// 只是进程没了，系统还在：缓存里的都在，没有落盘的仍然没有落盘。
    pub fn restarted(&self) -> Self {
        let mut w = self.world();
        w.off = false;
        w.cut = None;
        w.fault = None;
        let left: Vec<String> = w.names.keys().cloned().collect();
        for n in left.into_iter().filter(|n| n.starts_with(INCOMING)) {
            w.names.remove(&n);
            w.pending_names.push(NameChange::Remove(n));
        }
        drop(w);
        self.clone()
    }

    /// 盘上的一份拷贝。
    pub fn copy(&self) -> Self {
        let w = self.world();
        let out = Self::new(1);
        {
            let mut o = out.world();
            o.files = w.files.clone();
            for d in o.files.values_mut() {
                d.durable = d.now.clone();
                d.pending.clear();
                d.lost.clear();
            }
            o.names = w.names.clone();
            o.durable_names = w.names.clone();
            o.next = w.next;
            o.stays = w.stays.clone();
            o.keeps_cache = w.keeps_cache;
            o.lingers = w.lingers;
        }
        out
    }

    pub fn names(&self) -> Vec<String> {
        self.world().names.keys().cloned().collect()
    }

    /// 段文件的名字（从根目录算起）。
    pub fn segments(&self) -> Vec<String> {
        let mut n = self.names();
        n.retain(|n| n.ends_with(".seg"));
        n
    }

    pub fn read(&self, name: &str) -> Vec<u8> {
        let w = self.world();
        w.files[&w.names[name]].now.clone()
    }

    /// 从旁边改盘上的内容，或者放进一个文件。
    pub fn write(&self, name: &str, bytes: Vec<u8>) {
        let mut w = self.world();
        let i = w.next;
        w.next += 1;
        w.files.insert(
            i,
            Data {
                now: bytes.clone(),
                durable: bytes,
                ..Data::default()
            },
        );
        // 以前对这个名字做过、还没有落盘的不能盖到它上面。
        w.pending_names.retain(|c| match c {
            NameChange::Add(n, _) | NameChange::Rename(_, n, _) | NameChange::Remove(n) => {
                n != name
            }
        });
        w.names.insert(name.into(), i);
        w.durable_names.insert(name.into(), i);
    }

    /// 改坏这一段。没有落盘的写入之后还会盖上来，所以只用在都落了盘的时候。
    pub fn damage(&self, name: &str, at: Range<u64>) {
        let mut w = self.world();
        let i = w.names[name];
        let d = w.files.get_mut(&i).unwrap();
        for i in at.start as usize..at.end as usize {
            d.now[i] ^= 0x5a;
            d.durable[i] ^= 0x5a;
        }
    }

    /// 这一段读不出来。
    pub fn make_unreadable(&self, name: &str, at: Range<u64>) {
        let mut w = self.world();
        let i = w.names[name];
        w.files.get_mut(&i).unwrap().bad.push(at);
    }

    /// 又都读得出来了。
    pub fn heal(&self) {
        for d in self.world().files.values_mut() {
            d.bad.clear();
        }
    }

    /// 拿走一个文件，返回它的内容；用 [`Self::write`] 放回来。只在都落了盘的时候。
    pub fn take(&self, name: &str) -> Vec<u8> {
        let bytes = self.read(name);
        let mut w = self.world();
        w.names.remove(name);
        w.durable_names.remove(name);
        bytes
    }
}

impl Files for Sim {
    fn create(&self, name: &str) -> io::Result<Arc<dyn SegmentFile>> {
        let mut w = self.world();
        if w.doomed.contains(name) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if w.names.contains_key(name) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let fault = w.step()?;
        if let Some(f) = fault.filter(|_| !Fault::done(fault)) {
            return Err(failure(f));
        }
        let file = w.next;
        w.next += 1;
        w.files.insert(file, Data::default());
        let c = NameChange::Add(name.into(), file);
        apply(&mut w.names, &c);
        w.pending_names.push(c);
        w.ended(fault)?;
        Ok(w.handle(self, file))
    }

    fn open(&self, name: &str, _write: bool) -> io::Result<Arc<dyn SegmentFile>> {
        let mut w = self.world();
        w.alive()?;
        let file = *w.names.get(name).ok_or(io::ErrorKind::NotFound)?;
        if w.doomed.contains(name) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(w.handle(self, file))
    }

    fn list(&self) -> io::Result<Vec<String>> {
        self.world().alive()?;
        let prefix = format!("{SEGMENT}/");
        let names = self.names();
        let inside = names.iter().filter_map(|n| n.strip_prefix(&prefix));
        Ok(inside.map(String::from).collect())
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let mut w = self.world();
        let fault = w.step()?;
        if let Some(f) = fault.filter(|_| !Fault::done(fault)) {
            return Err(failure(f));
        }
        let file = *w.names.get(from).ok_or(io::ErrorKind::NotFound)?;
        let c = NameChange::Rename(from.into(), to.into(), file);
        apply(&mut w.names, &c);
        w.pending_names.push(c);
        w.ended(fault)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        let mut w = self.world();
        w.alive()?;
        if !w.names.contains_key(name) {
            return Err(io::ErrorKind::NotFound.into());
        }
        if w.stays.contains(name) || w.doomed.contains(name) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let fault = w.step()?;
        if let Some(f) = fault.filter(|_| !Fault::done(fault)) {
            return Err(failure(f));
        }
        if w.lingers {
            w.doomed.insert(name.into());
            let ended = w.ended(fault);
            drop(w);
            // 标成要删和真的没有之间，别处看得见。
            std::thread::sleep(std::time::Duration::from_micros(50));
            self.world().finish_removals();
            return ended;
        }
        let c = NameChange::Remove(name.into());
        apply(&mut w.names, &c);
        w.pending_names.push(c);
        w.ended(fault)
    }

    fn is_gone(&self, name: &str) -> io::Result<bool> {
        let w = self.world();
        w.alive()?;
        Ok(!w.names.contains_key(name))
    }

    /// 模拟的盘上什么都快得多。
    fn pause(&self, how_long: std::time::Duration) {
        std::thread::sleep(how_long / 100);
    }

    fn is_passing(&self, e: &io::Error) -> bool {
        self.world().lingers && e.kind() == io::ErrorKind::PermissionDenied
    }

    fn sync_dir(&self) -> io::Result<()> {
        let mut w = self.world();
        let fault = w.step()?;
        if let Some(f) = fault.filter(|_| !Fault::done(fault)) {
            return Err(failure(f));
        }
        w.alive()?;
        for c in std::mem::take(&mut w.pending_names) {
            apply(&mut w.durable_names, &c);
        }
        w.ended(fault)
    }

    fn free(&self) -> io::Result<u64> {
        let w = self.world();
        w.alive()?;
        Ok(w.capacity.map_or(1 << 40, |c| c.saturating_sub(w.used())))
    }
}

impl SegmentFile for SimFile {
    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize> {
        let mut w = self.sim.world();
        w.alive()?;
        w.fail_read = w.fail_read.map(|n| n.saturating_sub(1));
        if w.fail_read == Some(0) {
            w.fail_read = None;
            return Err(io::Error::other("模拟的读不出来"));
        }
        let short = w.short;
        let some = w.random.below(buf.len() as u64) as usize + 1;
        let d = &w.files[&self.file];
        let from = (at as usize).min(d.now.len());
        let mut n = buf.len().min(d.now.len() - from);
        if short {
            n = n.min(some);
        }
        if (d.bad.iter()).any(|b| b.start < at + n as u64 && at < b.end) {
            return Err(io::Error::other("模拟的读不出来"));
        }
        buf[..n].copy_from_slice(&d.now[from..from + n]);
        Ok(n)
    }

    fn write_at(&self, buf: &[u8], at: u64) -> io::Result<usize> {
        let mut w = self.sim.world();
        let fault = w.step()?;
        let mut n = buf.len();
        if !Fault::done(fault) || w.short {
            n = w.random.below(n as u64) as usize + usize::from(fault.is_none());
        }
        let mut full = false;
        if let Some(c) = w.capacity {
            let grow = (at as usize + n).saturating_sub(w.files[&self.file].now.len()) as u64;
            let over = grow.saturating_sub(c.saturating_sub(w.used())) as usize;
            n -= over.min(n);
            full = n == 0;
        }
        let d = w.files.get_mut(&self.file).unwrap();
        put(&mut d.now, at as usize, &buf[..n]);
        d.pending.push((at as usize, buf[..n].to_vec()));
        w.alive()?;
        match fault {
            Some(f) => Err(failure(f)),
            None if full => Err(io::ErrorKind::StorageFull.into()),
            None => Ok(n),
        }
    }

    fn sync(&self) -> io::Result<()> {
        let mut w = self.sim.world();
        let fault = w.step()?;
        while w.hang {
            w.hanging = true;
            drop(w);
            std::thread::sleep(std::time::Duration::from_millis(1));
            w = self.sim.world();
        }
        w.alive()?;
        w.syncs += 1;
        let mut random = w.random.clone();
        w.random.next();
        let d = w.files.get_mut(&self.file).unwrap();
        let pending = std::mem::take(&mut d.pending);
        if let Some(f) = fault.filter(|_| !Fault::done(fault)) {
            // 出错之前有一些已经写下去了。
            for (at, b) in pending.iter().flat_map(sectors) {
                match random.chance(50) {
                    true => put(&mut d.durable, at, b),
                    false => d.lost.push((at, b.to_vec())),
                }
            }
            return Err(failure(f));
        }
        for (at, b) in pending {
            put(&mut d.durable, at, &b);
        }
        w.ended(fault)
    }

    fn len(&self) -> io::Result<u64> {
        let w = self.sim.world();
        w.alive()?;
        Ok(w.files[&self.file].now.len() as u64)
    }

    /// 落盘失败过的，缓存丢掉之后读到的是盘上的。按整页丢，还没有落盘的不丢，和 Linux 上一样。
    fn skip_cache(&self, at: u64, len: u64) -> bool {
        let mut w = self.sim.world();
        if w.keeps_cache {
            return false;
        }
        w.skips.push((at, at + len));
        let d = w.files.get_mut(&self.file).unwrap();
        let from = at as usize / PAGE * PAGE;
        let to = (at + len).next_multiple_of(PAGE as u64) as usize;
        let inside = |at: usize| (from..to).contains(&at);
        for (at, b) in d.lost.extract_if(.., |(at, _)| inside(*at)) {
            let mut disk = vec![0; b.len()];
            let there = d.durable.get(at..).unwrap_or_default();
            let n = there.len().min(b.len());
            disk[..n].copy_from_slice(&there[..n]);
            put(&mut d.now, at, &disk);
        }
        for (at, b) in &d.pending {
            put(&mut d.now, *at, b);
        }
        true
    }
}

const PAGE: usize = 4096;

/// 写下的一段按 512 字节分开：断电、出错时各自在或不在。
fn sectors((at, b): &(usize, Vec<u8>)) -> Vec<(usize, &[u8])> {
    let mut out = Vec::new();
    let mut from = 0;
    while from < b.len() {
        let to = b.len().min(((at + from) / 512 + 1) * 512 - at);
        out.push((at + from, &b[from..to]));
        from = to;
    }
    out
}
