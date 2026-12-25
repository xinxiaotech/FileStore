//! 接入时从段文件重新建起索引：写完的只读开头和末尾的目录记录；正常停下时没有写目录的，再读目录之后写的
//! 那一段；没有正常停下的从头读一遍、核对每条内容。

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;

use super::super::root::classify;
use super::super::{LocationId, ObjectId, StorageError};
use super::files::{Files, SegmentFile, read_exact, write_all};
use super::format::{
    Directory, End, Entry, FileHead, FileHeadRead, Kind, RecordHead, SegmentId, UNIT, aligned,
    decode_sources, sum16, units,
};
use super::index::{Deleted, Held, Index, Listing, Segment, Unreadable, path};
use super::writer::{Active, Covered};
use super::{Tuning, size};

pub struct Loaded {
    pub index: Index,
    /// 接着往里写的。
    pub active: Option<Active>,
}

/// 出了这样的错就不接入：不是某个段文件坏了，跳过它只会把在的说成没有。
fn fatal(e: &io::Error) -> bool {
    !matches!(classify(e), StorageError::Transient(_))
}

/// 一条目录记录要写什么。
pub struct NewDirectory<'a> {
    pub location: LocationId,
    pub id: SegmentId,
    pub continues: bool,
    /// 没写完的尾巴从哪里到哪里。
    pub tail: (u64, u64),
    /// 哪里之前的都落过盘。
    pub settled: u64,
    pub entries: &'a [Entry],
}

impl NewDirectory<'_> {
    /// 在 `at` 写下它和末尾的 64 字节。前面的都已经落盘；写完由调用方落盘。返回新的末尾。
    pub fn write(&self, f: &dyn SegmentFile, at: u64) -> io::Result<u64> {
        let content = Directory::encode(self.location, self.id, self.tail, self.entries);
        let head = RecordHead {
            kind: Kind::Directory,
            id: [0; 16],
            value: content.len() as u32,
            since: units(self.settled),
            seq: 0,
            sum: sum16(&content),
        };
        write_all(f, &head.encode(&self.id, at), at)?;
        write_all(f, &content, at + UNIT)?;
        let end = End {
            directory: Some(at),
            adjacent: true,
            continues: self.continues,
            settled: self.settled,
        };
        write_end(f, &self.id, at + head.size(), &end)
    }
}

/// 在 `at` 写下末尾的 64 字节，由调用方落盘。返回新的末尾。
pub fn write_end(f: &dyn SegmentFile, id: &SegmentId, at: u64, end: &End) -> io::Result<u64> {
    write_all(f, &RecordHead::end(id, end).encode(id, at), at)?;
    Ok(at + UNIT)
}

/// 从 `at` 开始的目录记录，和它后面的 64 字节到哪里为止。不完好时没有。
pub fn read_directory(
    f: &dyn SegmentFile,
    id: &SegmentId,
    at: u64,
) -> io::Result<Option<(Directory, u64)>> {
    let len = f.len()?;
    if !at.is_multiple_of(UNIT) || at + 2 * UNIT > len {
        return Ok(None);
    }
    let mut head = [0; UNIT as usize];
    read_exact(f, &mut head, at)?;
    let Some(h) = RecordHead::decode(id, at, &head).filter(|h| h.kind == Kind::Directory) else {
        return Ok(None);
    };
    let after = at + h.size() + UNIT;
    if after > len {
        return Ok(None);
    }
    let mut content = vec![0; h.value as usize];
    read_exact(f, &mut content, at + UNIT)?;
    if sum16(&content) != h.sum {
        return Ok(None);
    }
    let directory = Directory::decode(&content).filter(|d| d.segment == *id);
    Ok(directory.map(|d| (d, after)))
}

/// 一段一段地读，读不出来的地方当作 0，记下出过错。
struct Reader<'a> {
    file: &'a dyn SegmentFile,
    len: u64,
    from: u64,
    buf: Vec<u8>,
    error: Option<String>,
}

impl<'a> Reader<'a> {
    const CHUNK: u64 = 1 << 20;
    /// 一段读不出来时，按这么大再试：只丢读不出来的那几块。
    const BLOCK: usize = 4096;

    fn new(file: &'a dyn SegmentFile, len: u64) -> Self {
        Self {
            file,
            len,
            from: 0,
            buf: Vec::new(),
            error: None,
        }
    }

    /// 从 `at` 起至多 `want` 字节，至少 1 字节；`at` 在文件里。
    fn get(&mut self, at: u64, want: u64) -> &[u8] {
        let end = self.from + self.buf.len() as u64;
        // 记录的开头不跨两段：段从 `UNIT` 的倍数开始，长度也是它的倍数。
        if at < self.from || at >= end {
            self.fill(at / UNIT * UNIT);
        }
        let skip = (at - self.from) as usize;
        let n = (self.buf.len() - skip).min(want as usize);
        &self.buf[skip..skip + n]
    }

    fn fill(&mut self, from: u64) {
        self.from = from;
        self.buf.clear();
        self.buf
            .resize((self.len - from).min(Self::CHUNK) as usize, 0);
        if read_exact(self.file, &mut self.buf, from).is_ok() {
            return;
        }
        let mut at = from;
        for block in self.buf.chunks_mut(Self::BLOCK) {
            if let Err(e) = read_exact(self.file, block, at) {
                block.fill(0);
                self.error
                    .get_or_insert_with(|| format!("第 {at} 字节处读不出来：{e}"));
            }
            at += block.len() as u64;
        }
    }

    fn head(&mut self, at: u64) -> [u8; UNIT as usize] {
        let mut out = [0; UNIT as usize];
        let got = self.get(at, UNIT);
        out[..got.len()].copy_from_slice(got);
        out
    }

    fn sum(&mut self, mut at: u64, mut len: u64) -> [u8; 16] {
        let mut h = blake3::Hasher::new();
        while len > 0 {
            let part = self.get(at, len);
            let n = part.len() as u64;
            h.update(part);
            at += n;
            len -= n;
        }
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }

    fn content(&mut self, mut at: u64, len: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(len as usize);
        while (out.len() as u64) < len {
            let part = self.get(at, len - out.len() as u64);
            at += part.len() as u64;
            out.extend_from_slice(part);
        }
        out
    }
}

/// 把 `from` 到 `to` 读到的原样再写一遍，落盘。返回做成了没有。
///
/// 用在去不掉系统缓存的地方：落盘失败过的，缓存里还读得到，再落盘也不报错，其实不会写下去。再写一遍之后，
/// 落盘成功才算数。写的和读到的一样，所以中间断电只会和没有写过时一样。
fn write_again(file: &dyn SegmentFile, from: u64, to: u64) -> bool {
    let mut r = Reader::new(file, to);
    let mut at = from;
    while at < to {
        let part = r.get(at, to - at).to_vec();
        if r.error.is_some() || write_all(file, &part, at).is_err() {
            return false;
        }
        at += part.len() as u64;
    }
    file.sync().is_ok()
}

/// 读一段得出的。
#[derive(Debug, Default)]
pub struct Scanned {
    /// 完好的，和落过盘、之后坏了的：坏了的也要说有，读的时候核对得出来。
    pub entries: Vec<Entry>,
    /// 其中内容坏了的在哪里。
    pub bad: HashSet<u32>,
    /// 其中读得出来、说不准在不在盘上的在哪里：缓存里的，落盘又失败了。
    pub unsure: HashSet<u32>,
    /// 最后一批里没有写完、认得出是谁的。
    pub unfinished: Vec<Entry>,
    /// 最后一批里没有写完的，从哪里到哪里。
    pub tail: (u64, u64),
    /// 落过盘的里面有这么多字节认不出是什么。
    pub lost: u64,
    /// 哪里之前的都落过盘。
    pub settled: u64,
}

/// 读哪一段，怎么看。
struct Part {
    from: u64,
    to: u64,
    /// 已经知道哪里之前的都落过盘。
    settled: u64,
    /// 读到的都在盘上。不是时（落盘失败），完好的也可能只在缓存里，断电就没有。最后一批回报过没有，从盘上
    /// 看不出来，所以也不能说它们没有写成。
    durable: bool,
}

/// 从头到尾一条一条地读段文件 `id` 的一段。
///
/// 断电之后，最后一批（写了还没有落盘的）里哪些在、哪些不在说不准。每条记录的开头写着它那一批从哪里
/// 开始，那之前的都落过盘：之前的不完好是坏了，之后的不完好是没有写完，从来没有回报过成功。
fn scan(r: &mut Reader, id: &SegmentId, part: &Part) -> Scanned {
    let mut settled = part.settled;
    let mut records = Vec::new();
    let mut gaps: Vec<(u64, u64)> = Vec::new();
    fn gap(gaps: &mut Vec<(u64, u64)>, from: u64, to: u64) {
        match gaps.last_mut() {
            Some(last) if last.1 == from => last.1 = to,
            _ => gaps.push((from, to)),
        }
    }
    let mut listed = Vec::new();
    let mut at = part.from;
    while at + UNIT <= part.to {
        let Some(h) = RecordHead::decode(id, at, &r.head(at)) else {
            gap(&mut gaps, at, at + UNIT);
            at += UNIT;
            continue;
        };
        settled = settled.max(u64::from(h.since) * UNIT);
        let good = match h.kind {
            Kind::Delete | Kind::End => true,
            _ => at + UNIT + h.content() <= r.len && r.sum(at + UNIT, h.content()) == h.sum,
        };
        // 目录自己坏了不算丢了什么：后面的 64 字节说得出它从哪里开始。
        if let Some(end) = h.as_end().filter(|e| e.adjacent)
            && let Some(directory) = end.directory
            && let Some(last) = gaps.last_mut().filter(|g| g.1 == at)
        {
            last.1 = last.1.min(directory.max(last.0));
        }
        match Entry::from_head(at, &h) {
            Some(e) => records.push((e, good)),
            None if h.kind == Kind::Directory && good => {
                let d = Directory::decode(&r.content(at + UNIT, h.content()));
                if let Some(d) = d.filter(|d| d.segment == *id) {
                    listed = d.entries;
                }
            }
            None => {}
        }
        at += h.size();
    }
    if at < part.to {
        gap(&mut gaps, at, part.to);
    }

    let mut out = Scanned {
        settled: settled.min(r.len / UNIT * UNIT),
        ..Scanned::default()
    };
    // 开头坏了的，以前正常停下时写的目录里可能还有。
    let known: HashSet<u32> = records.iter().map(|(e, _)| e.at).collect();
    let recovered: Vec<_> = listed
        .into_iter()
        .filter(|e| !known.contains(&e.at) && e.offset() >= part.from)
        .collect();
    let mut loose = |from: u64, to: u64| {
        out.tail.0 = match out.tail.1 {
            0 => from,
            _ => out.tail.0.min(from),
        };
        out.tail.1 = out.tail.1.max(to);
    };
    for (from, to) in gaps {
        if from >= settled {
            loose(from, to);
        } else {
            let inside = recovered
                .iter()
                .filter(|e| (from..to).contains(&e.offset()));
            let found: u64 = inside.map(|e| e.size()).sum();
            out.lost += (to.min(settled) - from).saturating_sub(found);
        }
    }
    for (e, good) in records {
        if !good && e.offset() >= settled {
            loose(e.offset(), e.offset() + e.size());
            out.unfinished.push(e);
            continue;
        }
        if !good {
            out.bad.insert(e.at);
        } else if e.offset() >= settled && !part.durable {
            out.unsure.insert(e.at);
        }
        out.entries.push(e);
    }
    for e in recovered {
        // 开头坏了，内容也可能坏了：照样要认得出来。
        let (at, len) = (e.offset() + UNIT, u64::from(e.value));
        if !e.delete && (at + len > r.len || r.sum(at, len) != e.sum) {
            out.bad.insert(e.at);
        }
        out.entries.push(e);
    }
    out.entries.sort_unstable_by_key(|e| e.at);
    out
}

/// 完好的结尾：写完了，或者正常停下的。
#[derive(Clone, Copy)]
struct Ending {
    directory: Option<u64>,
    /// 目录里没有列的，从哪里到哪里。
    rest: (u64, u64),
    /// 可以接着往后写：正常停下时写的，而且核对过都在盘上。
    continues: bool,
}

/// 看过开头和末尾的一个段文件。
struct Seen {
    id: SegmentId,
    name: String,
    len: u64,
    /// 开头坏了。
    headless: bool,
    merged: bool,
    sources: Option<Vec<SegmentId>>,
    ending: Option<Ending>,
    error: Option<String>,
    /// `error` 是设备读不出来，不是内容坏了。
    doubt: bool,
    /// 刚才落盘失败过：再落盘一次即使成功也不算数。
    unsynced: bool,
}

enum Look {
    Seen(Seen),
    /// 别的存储位置的。
    Skip,
    /// 新建之后还没有写进过什么。
    Residue,
}

/// `synced`：刚落过盘。这时末尾那些从设备上读，核对得过才接着往里写：上次停下时没有来得及落盘、落盘失败
/// 过的，缓存里的都不作数。
fn look(
    file: &dyn SegmentFile,
    name: &str,
    named: SegmentId,
    location: LocationId,
    synced: bool,
) -> Result<Look, StorageError> {
    let len = file.len().map_err(|e| classify(&e))?;
    let mut r = Reader::new(file, len);
    let first = if len >= UNIT {
        let mut b = [0; UNIT as usize];
        match read_exact(file, &mut b, 0) {
            Err(e) if fatal(&e) => return Err(classify(&e)),
            Err(e) => {
                r.error = Some(format!("开头读不出来：{e}"));
                FileHeadRead::Bad
            }
            Ok(()) => FileHead::decode(&b),
        }
    } else {
        FileHeadRead::Bad
    };
    let head = match first {
        FileHeadRead::Ok(h) if h.location != location => return Ok(Look::Skip),
        FileHeadRead::Ok(h) => Some(h),
        FileHeadRead::Newer(v) => {
            return Err(StorageError::NeedsAttention(format!(
                "段文件 {name} 是更新的 filestore 写的（格式版本 {v}），这个版本读不懂：先更新程序"
            )));
        }
        // 建好文件、写下开头并落盘之后才写记录：比开头还短的里面没有过 object。
        FileHeadRead::Bad if len <= UNIT && r.error.is_none() => return Ok(Look::Residue),
        FileHeadRead::Bad => None,
    };
    let ending = || -> io::Result<Option<(SegmentId, Ending, Option<LocationId>)>> {
        if !len.is_multiple_of(UNIT) || len < 2 * UNIT {
            return Ok(None);
        }
        let last = len - UNIT;
        let mut fresh = synced && file.skip_cache(last, UNIT);
        let mut b = [0; UNIT as usize];
        read_exact(file, &mut b, last)?;
        let found = RecordHead::decode_end(last, &b);
        let Some((id, end)) = found.filter(|(id, _)| head.is_none_or(|h| h.id == *id)) else {
            return Ok(None);
        };
        let from = end.directory.unwrap_or(UNIT);
        if from > last {
            return Ok(None);
        }
        if synced {
            fresh &= file.skip_cache(from, len - from);
        }
        let (rest, listed_in) = match end.directory {
            None => (UNIT, None),
            Some(at) => match read_directory(file, &id, at)? {
                Some((d, after)) => (after, Some(d.location)),
                None => return Ok(None),
            },
        };
        if end.continues && synced && !fresh {
            // 更早的目录，上次接着写之前就这样核对过。
            let from = if end.adjacent { from } else { last };
            fresh = write_again(file, from, len);
        }
        let ending = Ending {
            directory: end.directory,
            rest: (rest, last.max(rest)),
            continues: end.continues && fresh,
        };
        Ok(Some((id, ending, listed_in)))
    };
    let ending = match ending() {
        Err(e) if fatal(&e) => return Err(classify(&e)),
        // 别的错：重新从头读时说清楚是哪里。
        r => r.ok().flatten(),
    };
    // 开头坏了：编号在末尾和文件名里也有；记录开头的校验和连编号一起算，用错了认得出来。
    let id = head.map(|h| h.id);
    let id = id.or(ending.as_ref().map(|e| e.0)).unwrap_or(named);
    let listed_in = ending.as_ref().and_then(|e| e.2);
    if head.is_none() && listed_in.is_some_and(|l| l != location) {
        return Ok(Look::Skip);
    }
    let mut merged = head.is_some_and(|h| h.merged);
    let mut sources = head.filter(|h| !h.merged).map(|_| Vec::new());
    if sources.is_none() && len >= 2 * UNIT {
        let first = RecordHead::decode(&id, UNIT, &r.head(UNIT));
        match first {
            Some(h) if h.kind == Kind::Sources => {
                merged = true;
                let b = (2 * UNIT + h.content() <= len).then(|| r.content(2 * UNIT, h.content()));
                sources = b.filter(|b| sum16(b) == h.sum).map(|b| decode_sources(&b));
            }
            // 第一条完好，不是来源：开头坏了的这个不是合并来的。
            Some(_) if !merged => sources = Some(Vec::new()),
            _ => {}
        }
    }
    Ok(Look::Seen(Seen {
        id,
        name: name.into(),
        len,
        headless: head.is_none(),
        merged,
        sources,
        ending: ending.map(|e| e.1),
        doubt: r.error.is_some(),
        error: r.error,
        unsynced: false,
    }))
}

/// 列表：全部在文件末尾的目录里时现读，不同时都放在内存里；不是的已经读出来。
struct Listed {
    seen: Seen,
    read: Option<Read>,
}

#[derive(Default)]
struct Read {
    entries: Vec<Entry>,
    bad: HashSet<u32>,
    unsure: HashSet<u32>,
    unfinished: Vec<Entry>,
    tail: u64,
    /// 完整的列表在文件里的哪里，补上了的话。
    directory: Option<u64>,
}

/// 建起索引。`write`：可以改动——给没有目录的补上目录；只是看一眼时什么也不改。
pub fn load(
    files: &dyn Files,
    location: LocationId,
    tuning: &Tuning,
    write: bool,
) -> Result<Loaded, StorageError> {
    let io_error = |e: io::Error| classify(&e);
    let mut index = Index::default();
    let mut names: Vec<_> = (files.list().map_err(io_error)?.into_iter())
        .filter_map(|n| Some((SegmentId::parse(&n)?, n)))
        .collect();
    names.sort();
    let last = names.last().map(|(id, _)| *id);
    index.next_number = last.map_or(0, |id| id.number) + 1;

    let mut seen: Vec<Seen> = Vec::new();
    let mut known: HashMap<SegmentId, String> = HashMap::new();
    let mut residue = Vec::new();
    for (named, name) in names {
        let unreadable = |why, doubt| Unreadable {
            name: name.clone(),
            why,
            doubt,
        };
        // 只有最新的那个会接着写：先落盘，不然缓存里看着在的，说成落过盘就错了。
        let newest = write && last == Some(named);
        let file = match files.open(&path(&name), newest) {
            Ok(f) => f,
            Err(e) if fatal(&e) => return Err(classify(&e)),
            Err(e) => {
                let why = format!("打不开：{e}");
                index.unreadable.push(unreadable(why, true));
                continue;
            }
        };
        let synced = newest && file.sync().is_ok();
        match look(&*file, &name, named, location, synced)? {
            Look::Skip => {}
            Look::Residue => residue.push(name),
            Look::Seen(mut s) => match known.get(&s.id) {
                Some(first) => {
                    let why = format!("和 {first} 是同一个段文件的两份，没有用它");
                    index.unreadable.push(unreadable(why, false));
                }
                None => {
                    known.insert(s.id, name.clone());
                    s.unsynced = newest && !synced;
                    seen.push(s);
                }
            },
        }
    }
    if write {
        // 合并来的和它的来源都在：是断在了一半，或者有人拷来的。来源里两边都有的接下来就删，先把留下的落盘。
        let has = |id: &SegmentId| known.contains_key(id);
        for s in &seen {
            if s.sources.iter().flatten().any(has) {
                let file = files.open(&path(&s.name), true).map_err(io_error)?;
                file.sync().map_err(io_error)?;
            }
        }
        // 上次进程死在改名、删除和目录落盘之间的话，看到的还只在缓存里：先落盘。不然照新的删了旧的、照
        // 没有了的丢了删除记录，这时断电就错了。
        files.sync_dir().map_err(io_error)?;
        for name in residue {
            let _ = files.remove(&path(&name));
        }
    }

    let mut all = Vec::new();
    for s in seen {
        match s.ending {
            Some(e) if e.rest.0 == e.rest.1 => all.push(Listed {
                seen: s,
                read: None,
            }),
            Some(e) => all.push(read_rest(files, s, e)?),
            None => all.extend(read_through(files, location, tuning, write, s, &mut index)?),
        }
    }
    let active = fill(files, tuning, write, all, &mut index)?;
    Ok(Loaded { index, active })
}

fn lost(n: u64) -> String {
    format!("里面有 {} 坏了，认不出是哪些 object", size(n))
}

/// 正常停下时没有写目录：目录里的，加上之后写的那一段。
fn read_rest(files: &dyn Files, mut seen: Seen, e: Ending) -> Result<Listed, StorageError> {
    let file = files
        .open(&path(&seen.name), false)
        .map_err(|e| classify(&e))?;
    let mut entries = Vec::new();
    if let Some(at) = e.directory {
        entries = reread(&*file, &seen, at)?.entries;
    }
    let mut r = Reader::new(&*file, seen.len);
    let part = Part {
        from: e.rest.0,
        to: e.rest.1,
        settled: e.rest.1,
        durable: true,
    };
    let scanned = scan(&mut r, &seen.id, &part);
    entries.extend(scanned.entries);
    if let Some(why) = r.error {
        (seen.error, seen.doubt) = (seen.error.or(Some(why)), true);
    } else if scanned.lost > 0 {
        seen.error = seen.error.or_else(|| Some(lost(scanned.lost)));
    }
    let read = Read {
        entries,
        bad: scanned.bad,
        ..Read::default()
    };
    Ok(Listed {
        seen,
        read: Some(read),
    })
}

/// 没有完好的结尾：从头读一遍，补上目录。整个读不懂时记在 [`Index::unreadable`] 里。
fn read_through(
    files: &dyn Files,
    location: LocationId,
    tuning: &Tuning,
    write: bool,
    mut seen: Seen,
    index: &mut Index,
) -> Result<Option<Listed>, StorageError> {
    let file = files
        .open(&path(&seen.name), write)
        .map_err(|e| classify(&e))?;
    // 上次可能只是进程没了，读到的还在缓存里：先落盘。落盘失败过的，缓存里的不作数，从设备上读。
    let synced = write && !seen.unsynced && file.sync().is_ok();
    let fresh = file.skip_cache(0, seen.len);
    let mut r = Reader::new(&*file, seen.len);
    let part = Part {
        from: UNIT,
        to: seen.len / UNIT * UNIT,
        // 合并出来的，放进 `segment/` 时整个都已经落盘。
        settled: if seen.merged { u64::MAX } else { UNIT },
        durable: synced && fresh || !write,
    };
    let mut scanned = scan(&mut r, &seen.id, &part);
    let mut durable = synced && fresh;
    if synced && !fresh && r.error.is_none() && write_again(&*file, scanned.settled, seen.len) {
        durable = true;
        scanned.unsure.clear();
    }
    if part.to < seen.len {
        scanned.tail = match scanned.tail {
            (0, 0) => (part.to, seen.len),
            (from, _) => (from, seen.len),
        };
    }
    if seen.merged && seen.sources.is_none() {
        // 坏了的是来源那一条，不是 object。
        scanned.lost = scanned.lost.saturating_sub(sources_gap(&mut r, &seen));
    }
    if let Some(why) = r.error {
        (seen.error, seen.doubt) = (seen.error.or(Some(why)), true);
    }
    let tail = scanned.tail.1 - scanned.tail.0;
    // 没有写完的是一批，或者一条目录；认得出是谁的，它自己可能就很大。
    let named: u64 = scanned.unfinished.iter().map(Entry::size).sum();
    let most = 2 * tuning.batch + UNIT + Directory::size_of(tuning.records);
    if seen.error.is_none() {
        if scanned.lost > 0 {
            seen.error = Some(lost(scanned.lost));
        } else if tail.saturating_sub(named) > most {
            let tail = size(tail);
            seen.error = Some(format!("末尾有 {tail} 读不懂，不像是没有写完的"));
        } else if seen.headless && scanned.entries.is_empty() {
            // 开头落盘之后才写记录：后面有东西，开头却不对，是坏了，不是没有写完。
            seen.error = Some("从开头起都读不懂".into());
        }
    }
    if scanned.entries.is_empty()
        && let Some(why) = seen.error.take()
    {
        index.unreadable.push(Unreadable {
            name: seen.name,
            why,
            doubt: seen.doubt,
        });
        return Ok(None);
    }
    // 有坏了的就不补：目录里看不出哪条是坏的，下次接入会当成好的，不用别处的那一份好的了。
    //
    // 合并出来的也不补：它放进 `segment/` 时整个落过盘，里面有不完好的就是坏了；补到一半断了电的话，这条
    // 目录自己就成了坏了的一处。它本来就有目录，没有读到多半只是这一次读不出来。
    let mut directory = None;
    if durable && !seen.merged && seen.error.is_none() && scanned.bad.is_empty() {
        let at = aligned(seen.len);
        let new = NewDirectory {
            location,
            id: seen.id,
            continues: false,
            tail: scanned.tail,
            settled: scanned.settled,
            entries: &scanned.entries,
        };
        // 补不上（盘满了）也能用，下次再读一遍。
        match new.write(&*file, at).and_then(|e| file.sync().map(|()| e)) {
            Ok(end) => (directory, seen.len) = (Some(at), end),
            Err(_) => seen.len = file.len().unwrap_or(seen.len),
        }
    }
    let read = Read {
        entries: scanned.entries,
        bad: scanned.bad,
        unsure: scanned.unsure,
        unfinished: scanned.unfinished,
        tail,
        directory,
    };
    Ok(Some(Listed {
        seen,
        read: Some(read),
    }))
}

/// 合并出来的段文件，来源那一条坏了时，它后面第一条完好的记录之前有多少。
fn sources_gap(r: &mut Reader, seen: &Seen) -> u64 {
    let mut at = UNIT;
    while at + UNIT <= seen.len && RecordHead::decode(&seen.id, at, &r.head(at)).is_none() {
        at += UNIT;
    }
    at - UNIT
}

/// 接入时读过一次的目录再读一次。刚才还读得出来：这时出错不当作里面什么都没有。
fn reread(file: &dyn SegmentFile, seen: &Seen, at: u64) -> Result<Directory, StorageError> {
    match read_directory(file, &seen.id, at) {
        Ok(Some((d, _))) => Ok(d),
        Ok(None) => Err(StorageError::Transient(format!(
            "段文件 {} 的目录前后两次读得不一样",
            seen.name
        ))),
        Err(e) => Err(classify(&e)),
    }
}

/// 一个段文件的列表，和没写完的尾巴有多长。
fn entries(files: &dyn Files, l: &Listed) -> Result<(Vec<Entry>, u64), StorageError> {
    if let Some(r) = &l.read {
        return Ok((r.entries.clone(), r.tail));
    }
    let file: Arc<dyn SegmentFile> = files
        .open(&path(&l.seen.name), false)
        .map_err(|e| classify(&e))?;
    let at = l.seen.ending.and_then(|e| e.directory);
    let Some(at) = at else {
        return Ok((Vec::new(), 0));
    };
    let d = reread(&*file, &l.seen, at)?;
    Ok((d.entries, d.tail.1 - d.tail.0))
}

/// 先收集删除记录，再放进还在用的。返回接着写的那一个。
fn fill(
    files: &dyn Files,
    tuning: &Tuning,
    write: bool,
    mut all: Vec<Listed>,
    index: &mut Index,
) -> Result<Option<Active>, StorageError> {
    let mut deletes: Vec<(ObjectId, u64, SegmentId)> = Vec::new();
    let mut objects = 0;
    for l in &all {
        let (list, _) = entries(files, l)?;
        objects += list.len();
        let list = list.iter().filter(|e| e.delete);
        deletes.extend(list.map(|e| (e.id, e.seq, e.target())));
    }
    deletes.sort_unstable();
    // 说到这一条的删除记录，写的是哪几个段文件。
    let named = |e: &Entry| {
        let key = (e.id, e.seq);
        let from = deletes.partition_point(|d| (d.0, d.1) < key);
        let same = deletes[from..]
            .iter()
            .take_while(move |d| (d.0, d.1) == key);
        same.map(|d| d.2)
    };
    objects -= deletes.len();
    index.objects.reserve(objects);

    let last = all.iter().map(|l| l.seen.id).max();
    let mut active = None;
    // 放进索引的这一条内容坏了：有别的一份时用别的。
    let mut bad: HashSet<ObjectId> = HashSet::new();
    for l in &mut all {
        let (list, tail) = entries(files, l)?;
        let s = &l.seen;
        // 别处有说不清的地方时换新的。里面有坏了的也换：接着写的话，以后要补一条看不出哪条坏了的目录。
        let continues = write
            && s.ending.is_some_and(|e| e.continues)
            && s.error.is_none()
            && l.read.as_ref().is_none_or(|r| r.bad.is_empty())
            && last == Some(s.id)
            && index.unreadable.is_empty()
            && s.len < tuning.segment
            && list.len() < tuning.records;
        let slot = index.add_segment(Segment {
            id: s.id,
            name: s.name.clone(),
            len: s.len,
            objects: tail,
            live: 0,
            live_objects: 0,
            deletes: Default::default(),
            sources: s.sources.clone(),
            active: continues,
            count: list.len(),
            listing: Listing::Memory(Vec::new()),
            kept: s.error.clone(),
            doubt: s.doubt,
            merging: false,
            unknown: s.error.is_some(),
            held: Held::default(),
        });
        for e in &list {
            let segment = index.segments.get_mut(&slot).unwrap();
            let unsure = l.read.as_ref().is_some_and(|r| r.unsure.contains(&e.at));
            if e.delete {
                *segment.deletes.entry(e.target()).or_default() += 1;
                if unsure {
                    // 照样算数，另外再写一条。
                    index.deleted.push(Deleted::from(e));
                }
                continue;
            }
            segment.objects += e.size();
            let mut deleted = false;
            for target in named(e) {
                deleted = true;
                segment.held.targets.insert(target);
            }
            if deleted {
                continue;
            }
            // 同一个 object 有几条时内容都一样，用最靠得住的一条：确实在盘上的，说不准在不在盘上的，坏了
            // 的。一样靠得住时用新的：合并到一半断了电的，旧的就整个用不着了。没有用的只记着，不替谁删掉。
            let broken = l.read.as_ref().is_some_and(|r| r.bad.contains(&e.at));
            if (broken || unsure) && index.objects.contains_key(&e.id) {
                let now = match () {
                    () if bad.contains(&e.id) => 0,
                    () if index.unsure.contains(&e.id) => 1,
                    () => 2,
                };
                if now > u8::from(!broken) {
                    index.skip(slot, e);
                    continue;
                }
            }
            match broken {
                true => bad.insert(e.id),
                false => !bad.is_empty() && bad.remove(&e.id),
            };
            index.insert(slot, e);
            if unsure {
                index.unsure.insert(e.id);
            }
        }
        for e in l.read.iter().flat_map(|r| &r.unfinished) {
            // 没有写完的不算数。也记着：过后又读得出来的话，删除时说到了它才不会冒出来。
            let segment = index.segments.get_mut(&slot).unwrap();
            segment.held.targets.extend(named(e));
            if named(e).next().is_none() {
                index.skip(slot, e);
            }
        }
        let directory = match &l.read {
            Some(r) => r.directory,
            None => s.ending.and_then(|e| e.directory),
        };
        if continues {
            let file = files.open(&path(&s.name), true).map_err(|e| classify(&e))?;
            let ending = s.ending.expect("刚看过");
            active = Some(Active {
                slot,
                id: s.id,
                file,
                end: s.len,
                entries: list,
                covered: Covered {
                    directory: ending.directory,
                    to: ending.rest.0,
                },
                stopped: true,
            });
        } else {
            index.segments.get_mut(&slot).unwrap().listing = match directory {
                Some(at) => Listing::Disk(at),
                None => Listing::Memory(list),
            };
        }
    }
    Ok(active)
}
