//! 写：排队，一批一批地写下去、落盘；换段文件；删除记录；正常停下。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use super::super::root::classify;
use super::super::{ObjectId, StorageError};
use super::files::{SEGMENT, SegmentFile, write_all};
use super::format::{
    Directory, End, Entry, FileHead, MAX_OBJECT, SegmentId, UNIT, aligned, sum16, units,
};
use super::index::{Deleted, Held, Listing, Segment};
use super::recover::{NewDirectory, write_end};
use super::{Engine, State};
use crate::util::caught;

/// 正在写的段文件。
pub struct Active {
    pub slot: u32,
    pub id: SegmentId,
    pub file: Arc<dyn SegmentFile>,
    /// 写到哪里了：之前的都已经落盘。
    pub end: u64,
    pub entries: Vec<Entry>,
    pub covered: Covered,
    /// 正常停下时写的结尾还在末尾，之后没有写过。
    pub stopped: bool,
}

/// 文件里最近的一条目录列到哪里。
#[derive(Clone, Copy)]
pub struct Covered {
    /// 从哪里开始；还没有写过时没有。
    pub directory: Option<u64>,
    /// 它结束的地方：之后写的不在里面。
    pub to: u64,
}

impl Active {
    /// 不再往里写时，列表在哪里。
    fn listing(self) -> Listing {
        match self.covered.directory {
            Some(at) if self.covered.to == self.end => Listing::Disk(at),
            _ => Listing::Memory(self.entries),
        }
    }
}

#[derive(Default)]
pub struct Writer {
    pub active: Option<Active>,
}

struct Waiting {
    ticket: u64,
    id: ObjectId,
    /// 开头留着空的，后面是内容，补齐了。
    record: Vec<u8>,
    len: u32,
    sum: [u8; 16],
}

/// 等着写的。号按来的先后给，一批总是取最前面的一段。
#[derive(Default)]
pub struct Queue {
    waiting: VecDeque<Waiting>,
    next: u64,
    /// 这个号之前的都有结果了。
    done: u64,
    failed: HashMap<u64, StorageError>,
    /// 正在写的、等着写的 id。
    ids: HashSet<ObjectId>,
}

struct Batch {
    puts: Vec<Waiting>,
    deletes: Vec<Deleted>,
    seq: u64,
}

impl Batch {
    fn size(&self) -> u64 {
        let puts = self.puts.iter().map(|p| p.record.len() as u64);
        puts.sum::<u64>() + self.deletes.len() as u64 * UNIT
    }

    /// 从 `at` 起依次放在哪里。
    fn entries(&self, mut at: u64) -> Vec<Entry> {
        let deletes = self.deletes.iter().map(|d| Entry {
            id: d.id,
            at: 0,
            delete: true,
            value: 0,
            seq: d.seq,
            sum: d.target.bytes(),
        });
        let puts = self.puts.iter().zip(0..).map(|(p, n)| Entry {
            id: p.id,
            at: 0,
            delete: false,
            value: p.len,
            seq: self.seq.wrapping_add(n),
            sum: p.sum,
        });
        (deletes.chain(puts))
            .map(|e| {
                let e = Entry { at: units(at), ..e };
                at += e.size();
                e
            })
            .collect()
    }
}

/// 攒到这么多再写一次：小记录不一条一条地写。
const JOIN: usize = 1 << 20;

/// 接着写的一串字节：小的攒起来一起写。
pub struct Appender<'a> {
    file: &'a dyn SegmentFile,
    at: u64,
    buf: Vec<u8>,
}

impl<'a> Appender<'a> {
    pub fn new(file: &'a dyn SegmentFile, at: u64) -> Self {
        Self {
            file,
            at,
            buf: Vec::new(),
        }
    }

    pub fn add(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.buf.len() + bytes.len() > JOIN {
            self.finish()?;
        }
        if bytes.len() > JOIN {
            write_all(self.file, bytes, self.at)?;
            self.at += bytes.len() as u64;
        } else {
            self.buf.extend_from_slice(bytes);
        }
        Ok(())
    }

    pub fn finish(&mut self) -> io::Result<()> {
        write_all(self.file, &self.buf, self.at)?;
        self.at += self.buf.len() as u64;
        self.buf.clear();
        Ok(())
    }
}

/// 一批没有写成。
struct Failed {
    error: io::Error,
    /// 已经往段文件里写过：它的末尾有什么说不准，不能再接着写。
    touched: bool,
}

fn untouched(error: io::Error) -> Failed {
    Failed {
        error,
        touched: false,
    }
}

impl Engine {
    pub fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        let ticket = self.enqueue(id, data)?;
        self.wait(ticket)
    }

    /// 排进队伍，还没有写。之后一定要 [`Self::wait`]。
    pub fn enqueue(&self, id: ObjectId, data: &[u8]) -> Result<u64, StorageError> {
        let len = data.len() as u64;
        if len > MAX_OBJECT {
            return Err(StorageError::NeedsAttention(format!(
                "object 太大：{}，段文件里一个最多 {}",
                super::size(len),
                super::size(MAX_OBJECT)
            )));
        }
        let refuse = |s: &State| {
            if s.closed {
                Err(StorageError::Unavailable)
            } else if s.index.stored(&id) || s.queue.ids.contains(&id) {
                Err(StorageError::AlreadyExists)
            } else {
                Ok(())
            }
        };
        refuse(&self.lock())?;
        // 抄一份、算校验和都不拿着锁。
        let mut record = Vec::with_capacity((UNIT + aligned(len)) as usize);
        record.resize(UNIT as usize, 0);
        record.extend_from_slice(data);
        record.resize((UNIT + aligned(len)) as usize, 0);
        let sum = sum16(data);
        let mut s = self.lock();
        refuse(&s)?;
        let ticket = s.queue.next;
        s.queue.next += 1;
        s.queue.ids.insert(id);
        s.queue.waiting.push_back(Waiting {
            ticket,
            id,
            record,
            len: len as u32,
            sum,
        });
        Ok(ticket)
    }

    /// 等到这个号有结果。没有人在写时自己把攒着的写下去；有人在写时等着，这期间来的都归下一批。
    pub fn wait(&self, ticket: u64) -> Result<(), StorageError> {
        let mut s = self.lock();
        loop {
            // 先看这个：关掉时它们不等前面的那一批，就有了结果。
            if let Some(e) = s.queue.failed.remove(&ticket) {
                return Err(e);
            }
            if s.queue.done > ticket {
                return Ok(());
            }
            s = match s.writer.take() {
                Some(w) => self.commit(s, w, false).0,
                None => self.changed.wait(s).unwrap(),
            };
        }
    }

    #[cfg(test)]
    pub fn has_waiting(&self) -> bool {
        !self.lock().queue.waiting.is_empty()
    }

    /// 等到没有人在写，自己拿过来。
    pub fn take_writer<'a>(
        &'a self,
        mut s: MutexGuard<'a, State>,
    ) -> (MutexGuard<'a, State>, Writer) {
        loop {
            match s.writer.take() {
                Some(w) => return (s, w),
                None => s = self.changed.wait(s).unwrap(),
            }
        }
    }

    pub fn return_writer(&self, s: &mut State, w: Writer) {
        s.writer = Some(w);
        self.changed.notify_all();
    }

    /// 写一批：等着的 object 和删除记录，`only_deletes` 时只有删除记录。返回这一批出的错。
    fn commit<'a>(
        &'a self,
        mut s: MutexGuard<'a, State>,
        mut w: Writer,
        only_deletes: bool,
    ) -> (MutexGuard<'a, State>, Option<StorageError>) {
        let batch = self.take_batch(&mut s, only_deletes);
        drop(s);
        // 中途崩溃也要把写的权利放回去，不然别的都一直等着。
        let wrote = caught(|| self.write_batch(&mut w, &batch)).unwrap_or_else(|m| {
            Err(Failed {
                error: io::Error::other(m),
                touched: true,
            })
        });
        let removed = match &wrote {
            Err(f) if f.touched => self.remove_if_empty(&w),
            _ => false,
        };
        // 问长度也可能卡在盘上：不拿着锁问。
        let len = match &wrote {
            Err(f) if f.touched => w.active.as_ref().and_then(|a| a.file.len().ok()),
            _ => None,
        };
        let mut s = self.lock();
        let last = batch.puts.last().map(|p| p.ticket);
        for p in &batch.puts {
            s.queue.ids.remove(&p.id);
        }
        let error = match wrote {
            Ok(entries) => {
                let a = w.active.as_ref().expect("刚写过");
                s.add_entries(a.slot, a.end, &entries);
                None
            }
            Err(f) => {
                let e = classify(&f.error);
                s.queue
                    .failed
                    .extend(batch.puts.iter().map(|p| (p.ticket, e.clone())));
                if f.touched
                    && let Some(a) = w.active.take()
                {
                    s.retire(a, &batch, removed, len);
                }
                s.index.deleted.extend(&batch.deletes);
                Some(e)
            }
        };
        if let Some(last) = last {
            s.queue.done = last + 1;
        }
        self.return_writer(&mut s, w);
        (s, error)
    }

    fn take_batch(&self, s: &mut State, only_deletes: bool) -> Batch {
        s.index.drop_unneeded_deletes();
        let mut deletes = std::mem::take(&mut s.index.deleted);
        // 盘满时要放得进让出来的空间。
        let most = (self.tuning.spare / 2 / UNIT) as usize;
        if deletes.len() > most {
            s.index.deleted = deletes.split_off(most);
        }
        let mut puts = Vec::new();
        let mut bytes = 0;
        while !only_deletes && let Some(next) = s.queue.waiting.front() {
            bytes += next.record.len() as u64;
            if bytes > self.tuning.batch && !puts.is_empty() {
                break;
            }
            puts.extend(s.queue.waiting.pop_front());
        }
        let seq = s.index.next_seq;
        s.index.next_seq = seq.wrapping_add(puts.len() as u64);
        Batch { puts, deletes, seq }
    }

    fn write_batch(&self, w: &mut Writer, batch: &Batch) -> Result<Vec<Entry>, Failed> {
        let bytes = batch.size();
        if bytes == 0 {
            return Err(untouched(io::Error::other("没有要写的")));
        }
        // 先看放不放得下：写到一半才满，这个段文件就不能接着写了。
        if !batch.puts.is_empty() {
            // 正在合并的已经用掉了留给它的一部分，不能再算一遍。
            let left = self.copied.load(Ordering::Relaxed);
            let left = self.tuning.keep_free.saturating_sub(left);
            if self.files.free().map_err(untouched)? < bytes + self.tuning.margin + left {
                return Err(untouched(io::ErrorKind::StorageFull.into()));
            }
        }
        let count = batch.puts.len() + batch.deletes.len();
        let full = |a: &Active| {
            !a.entries.is_empty()
                && (a.end + bytes > self.tuning.segment
                    || a.entries.len() + count > self.tuning.records)
        };
        if w.active.as_ref().is_some_and(full) {
            self.seal(w);
        }
        if w.active.is_none() {
            w.active = Some(self.new_segment().map_err(untouched)?);
        }
        let a = w.active.as_mut().expect("刚建好");
        let entries = batch.entries(a.end);
        let since = units(a.end);
        a.stopped = false;
        let wrote = (|| {
            let mut out = Appender::new(&*a.file, a.end);
            let (deletes, puts) = entries.split_at(batch.deletes.len());
            for e in deletes {
                out.add(&e.head(since).encode(&a.id, e.offset()))?;
            }
            for (e, p) in puts.iter().zip(&batch.puts) {
                out.add(&e.head(since).encode(&a.id, e.offset()))?;
                out.add(&p.record[UNIT as usize..])?;
            }
            out.finish()?;
            a.file.sync()
        })();
        wrote.map_err(|error| Failed {
            error,
            touched: true,
        })?;
        a.end += bytes;
        a.entries.extend_from_slice(&entries);
        Ok(entries)
    }

    /// 新建一个段文件：开头和它的名字都落盘了，才往里写。
    fn new_segment(&self) -> io::Result<Active> {
        let id = {
            let mut s = self.lock();
            s.index.next_number += 1;
            SegmentId::new(s.index.next_number - 1)
        };
        let name = id.file_name();
        let path = format!("{SEGMENT}/{name}");
        let head = FileHead {
            location: self.location,
            id,
            merged: false,
        };
        let file = self.files.create(&path)?;
        let made = write_all(&*file, &head.encode(), 0)
            .and_then(|()| file.sync())
            .and_then(|()| self.files.sync_dir());
        if let Err(e) = made {
            let _ = self.files.remove(&path);
            return Err(e);
        }
        let slot = self.lock().index.add_segment(Segment {
            id,
            name,
            len: UNIT,
            objects: 0,
            live: 0,
            live_objects: 0,
            deletes: Default::default(),
            sources: Some(Vec::new()),
            active: true,
            count: 0,
            listing: Listing::Memory(Vec::new()),
            kept: None,
            doubt: false,
            merging: false,
            unknown: false,
            held: Held::default(),
        });
        Ok(Active {
            slot,
            id,
            file,
            end: UNIT,
            entries: Vec::new(),
            covered: Covered {
                directory: None,
                to: UNIT,
            },
            stopped: false,
        })
    }

    /// 这个段文件写完了：写上目录记录，换新的。写不上也不要紧，下次接入时从头读一遍。
    pub fn seal(&self, w: &mut Writer) {
        let Some(mut a) = w.active.take() else {
            return;
        };
        if a.covered.to != a.end {
            let _ = self.add_directory(&mut a, false);
        }
        let len = a.file.len().unwrap_or(a.end).max(a.end);
        let mut s = self.lock();
        let seg = (s.index.segments.get_mut(&a.slot)).expect("正在写的在索引里");
        seg.active = false;
        seg.len = len;
        // 目录写了一半的。
        seg.objects += seg.len - a.end;
        seg.listing = a.listing();
    }

    fn add_directory(&self, a: &mut Active, continues: bool) -> io::Result<()> {
        let at = a.end;
        let new = NewDirectory {
            location: self.location,
            id: a.id,
            continues,
            tail: (0, 0),
            settled: at,
            entries: &a.entries,
        };
        let end = new.write(&*a.file, at)?;
        a.file.sync()?;
        a.end = end;
        a.covered = Covered {
            directory: Some(at),
            to: end,
        };
        a.stopped = continues;
        Ok(())
    }

    /// 正常停下：下次接入时接着往里写，不用从头读。
    ///
    /// 目录列的是全部，每次都写的话，写一点就停一次的（每条命令是一个进程）会把盘写满；所以上次的目录之后
    /// 写的比目录还少时，只写 64 字节，说目录在哪里，下次接入再读一遍之后写的这些。
    fn stop(&self, a: &mut Active) -> io::Result<()> {
        if a.stopped || a.entries.is_empty() {
            return Ok(());
        }
        if a.end - a.covered.to >= Directory::size_of(a.entries.len()) {
            return self.add_directory(a, true);
        }
        let end = End {
            directory: a.covered.directory,
            adjacent: false,
            continues: true,
            settled: a.end,
        };
        a.end = write_end(&*a.file, &a.id, a.end, &end)?;
        a.file.sync()?;
        a.stopped = true;
        Ok(())
    }

    /// 写坏了的段文件里还没有过写成的：整个删掉。这里还打开着它，名字可能要等关掉了才没有：那样就留给 [`Self::tidy`]。
    fn remove_if_empty(&self, w: &Writer) -> bool {
        let Some(a) = w.active.as_ref().filter(|a| a.entries.is_empty()) else {
            return false;
        };
        let path = format!("{SEGMENT}/{}", a.id.file_name());
        // 落盘之后再看一次，理由见 [`Self::tidy`]。
        self.unlink_once(&path).is_ok()
            && self.files.sync_dir().is_ok()
            && self.files.is_gone(&path).unwrap_or(false)
    }

    /// 有没有 [`Self::flush`] 要做的。
    pub fn has_chores(&self) -> bool {
        let s = self.lock();
        let needs = s.index.needs();
        !s.index.deleted.is_empty()
            || !s.index.gone.is_empty()
            || s.stuck.is_some()
            || (s.index.segments.values())
                .any(|seg| s.index.unused(seg, &needs) || self.idle_active(seg))
            || self.spare_missing.load(Ordering::Relaxed)
    }

    /// 把等着的删除记录都落盘；先删掉整个用不着的段文件，说到它们的就不用写了。返回腾出多少。
    pub fn flush(&self) -> Result<u64, StorageError> {
        self.leave_unused(self.tuning.segment / 8);
        let freed = self.tidy();
        match self.flush_deletes() {
            // 连一条删除记录也写不下。不需要空间也腾得出来的：做到一半的合并，和它占着不让删的；正在写的那个，
            // 里面一个在用的都没有了的话。
            Err(StorageError::NoSpace) => {
                self.stop_merging();
                self.leave_unused(0);
                let more = self.tidy()?;
                self.flush_deletes()?;
                Ok(freed.unwrap_or(0) + more)
            }
            r => r.and(freed),
        }
    }

    /// 正在写的，里面一个在用的都没有了，又占得不少。
    pub fn idle_active(&self, s: &Segment) -> bool {
        s.active && s.live == 0 && s.len >= self.tuning.segment / 8
    }

    /// 正在写的那个里面一个在用的都没有、至少有 `least` 字节时，不再往里写，好让 [`Self::tidy`] 删掉它。
    fn leave_unused(&self, least: u64) {
        let (mut s, mut w) = self.take_writer(self.lock());
        let unused = |a: &Active| s.index.segments[&a.slot].live == 0 && a.end >= least;
        if let Some(a) = w.active.take_if(|a| unused(a)) {
            let seg = (s.index.segments.get_mut(&a.slot)).expect("正在写的在索引里");
            seg.active = false;
            seg.listing = a.listing();
        }
        self.return_writer(&mut s, w);
    }

    fn flush_deletes(&self) -> Result<(), StorageError> {
        let r = self.write_deletes();
        self.lock().stuck = match &r {
            // 盘满了时再删一些才可能腾出空间，照样接受。
            Err(StorageError::NoSpace) | Ok(()) => None,
            Err(e) => Some(e.clone()),
        };
        r
    }

    fn write_deletes(&self) -> Result<(), StorageError> {
        loop {
            let (mut s, w) = self.take_writer(self.lock());
            s.index.drop_unneeded_deletes();
            if s.index.deleted.is_empty() {
                self.return_writer(&mut s, w);
                return Ok(());
            }
            let (s, error) = self.commit(s, w, true);
            drop(s);
            match error {
                None => {}
                // 盘满了：让出占着的空间再写一次。
                Some(StorageError::NoSpace) if self.release_spare() => {}
                Some(e) => return Err(e),
            }
        }
    }

    /// 删掉整个用不着的段文件，不用抄，盘满了也做得了。返回腾出多少。
    ///
    /// 删了、名字还在的（见 [`Files::is_gone`]）不算删掉，以后再来；一直去不掉的才报错。
    pub fn tidy(&self) -> Result<u64, StorageError> {
        let _one = self.tidying.lock().unwrap();
        let mut freed = 0;
        loop {
            let gone = {
                let mut s = self.lock();
                let index = &mut s.index;
                let needs = index.needs();
                let unused = |s: &Segment| !s.merging && index.unused(s, &needs);
                let slots: Vec<u32> = (index.segments.iter())
                    .filter(|(_, s)| unused(s))
                    .map(|(slot, _)| *slot)
                    .collect();
                for slot in slots {
                    let s = index.segments.remove(&slot).expect("刚看到");
                    index.gone.push(s.into());
                }
                index.gone.clone()
            };
            let mut removed = HashSet::new();
            let mut error = None;
            for g in &gone {
                match self.unlink(&super::index::path(&g.name)) {
                    Ok(true) => drop(removed.insert(g.id)),
                    Ok(false) => {
                        if let Some(e) = self.still_busy(g.id) {
                            error = Some(e);
                        }
                    }
                    Err(e) => error = Some(classify(&e)),
                }
            }
            if !removed.is_empty() {
                // 名字没有从盘上去掉之前，说到它们的删除记录还要留着。
                self.files.sync_dir().map_err(|e| classify(&e))?;
                // 刚才路径上可能是别的盘，在那里当然没有；落盘时核对过，是原来的盘：再看一次。
                for g in &gone {
                    let away = self.files.is_gone(&super::index::path(&g.name));
                    if !away.map_err(|e| classify(&e))? {
                        removed.remove(&g.id);
                    }
                }
                self.lock().index.forget(&removed);
                freed += (gone.iter().filter(|g| removed.contains(&g.id)))
                    .map(|g| g.len)
                    .sum::<u64>();
            }
            match error {
                Some(e) => return Err(e),
                // 说到它们的删除记录不用留了，可能又有整个用不着的。
                None if removed.is_empty() => return Ok(freed),
                None => {}
            }
        }
    }

    /// 段文件 `id` 删了，名字还在。去不掉太久的话，返回要报的错误。
    fn still_busy(&self, id: SegmentId) -> Option<StorageError> {
        /// 杀毒、索引、备份软件多半用不了这么久。
        const PASSES: Duration = Duration::from_secs(60);
        let mut s = self.lock();
        let g = s.index.gone.iter_mut().find(|g| g.id == id)?;
        let since = *g.busy.get_or_insert_with(Instant::now);
        (since.elapsed() > PASSES).then(|| {
            StorageError::Transient(format!(
                "旧的段文件 {} 删不掉：别的程序占着它，或者没有权限",
                g.name
            ))
        })
    }

    /// 关掉。返回之后谁也不再动盘，等着写的都有了结果：上层接着就放开锁，别的程序可能马上接手。
    ///
    /// `write` 为假时（那里现在是别的盘）什么也不写，和断电一样；做到一半的那一步还是要等它结束。
    pub fn close(&self, write: bool) {
        self.stopping.store(true, Ordering::Relaxed);
        if write && !self.read_only {
            self.finish_writing();
        }
        self.cut_off();
        self.gate.wait();
    }

    /// 正常停下：不再接收，等写着的写完，把删除记录落盘，写上结尾：下次接入不用从头读，接着往后写。
    fn finish_writing(&self) {
        let mut s = self.lock();
        if std::mem::replace(&mut s.closed, true) {
            return;
        }
        while !s.queue.waiting.is_empty() || s.writer.is_none() {
            s = match s.writer.take() {
                Some(w) => self.commit(s, w, false).0,
                None => self.changed.wait(s).unwrap(),
            };
        }
        drop(s);
        self.stop_merging();
        let _ = self.flush();
        let (s, mut w) = self.take_writer(self.lock());
        drop(s);
        if let Some(a) = &mut w.active {
            let _ = self.stop(a);
        }
        // 先关上，再放回写的权利：等着它的删除记录不能写在结尾后面。
        self.gate.shut();
        self.return_writer(&mut self.lock(), Writer::default());
    }

    /// 从这时起不再动盘，等着写的都报“不可用”。不等做到一半的那一步：盘可能卡住了。那一批里的，等到那一步
    /// 结束才有结果。
    pub fn cut_off(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.gate.shut();
        let mut s = self.lock();
        s.closed = true;
        for w in std::mem::take(&mut s.queue.waiting) {
            s.queue.ids.remove(&w.id);
            s.queue.failed.insert(w.ticket, StorageError::Unavailable);
        }
        self.changed.notify_all();
    }
}

impl State {
    /// 落盘了的一批：从这时起读得到。
    fn add_entries(&mut self, slot: u32, end: u64, entries: &[Entry]) {
        let seg = (self.index.segments.get_mut(&slot)).expect("正在写的在索引里");
        seg.len = end;
        seg.count += entries.len();
        for e in entries {
            if e.delete {
                *seg.deletes.entry(e.target()).or_default() += 1;
            } else {
                seg.objects += e.size();
            }
        }
        for e in entries.iter().filter(|e| !e.delete) {
            self.index.insert(slot, e);
        }
    }

    /// 写坏了的段文件不再往里写。报了错的可能其实写成了：记着，删除时说到它们。
    fn retire(&mut self, a: Active, batch: &Batch, removed: bool, len: Option<u64>) {
        if removed {
            self.index.segments.remove(&a.slot);
            return;
        }
        let seg = (self.index.segments.get_mut(&a.slot)).expect("正在写的在索引里");
        seg.active = false;
        // 问不出来的按都写进去了算。
        let len = len.unwrap_or(a.end + batch.size());
        seg.len = len.max(a.end);
        seg.objects += seg.len - a.end;
        seg.listing = Listing::Memory(a.entries);
        for e in batch.entries(a.end).iter().filter(|e| !e.delete) {
            self.index.skip(a.slot, e);
        }
    }
}
