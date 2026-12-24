//! 接入时从段文件重新建起索引：写完的只读开头和末尾的目录记录，没有目录的从头读一遍、核对每条内容。

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;

use super::super::root::classify;
use super::super::{LocationId, StorageError};
use super::files::{Files, SegmentFile, read_exact, write_all};
use super::format::{
    Directory, Entry, FileHead, FileHeadRead, Kind, RecordHead, SegmentId, Source, UNIT, aligned,
    decode_sources, sum16, units,
};
use super::index::{Deleted, Gone, Index, Listing, Place, Segment, Unreadable, path};
use super::writer::Active;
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
        let content = Directory::encode(
            self.location,
            self.id,
            self.continues,
            self.tail,
            self.entries,
        );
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
        let end = at + head.size();
        let last = RecordHead::end(&self.id, at, self.settled);
        write_all(f, &last.encode(&self.id, end), end)?;
        Ok(end + UNIT)
    }
}

/// 从 `at` 开始、正好到文件末尾那 64 字节之前的目录记录。不完好时没有。
pub fn read_directory(
    f: &dyn SegmentFile,
    id: &SegmentId,
    at: u64,
) -> io::Result<Option<Directory>> {
    let len = f.len()?;
    if !at.is_multiple_of(UNIT) || at + 2 * UNIT > len {
        return Ok(None);
    }
    let mut head = [0; UNIT as usize];
    read_exact(f, &mut head, at)?;
    let Some(h) = RecordHead::decode(id, at, &head).filter(|h| h.kind == Kind::Directory) else {
        return Ok(None);
    };
    if at + h.size() + UNIT != len {
        return Ok(None);
    }
    let mut content = vec![0; h.value as usize];
    read_exact(f, &mut content, at + UNIT)?;
    if sum16(&content) != h.sum {
        return Ok(None);
    }
    Ok(Directory::decode(&content).filter(|d| d.segment == *id))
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

/// 从头读一遍得出的。
#[derive(Debug, Default)]
pub struct Scanned {
    /// 完好的，和落过盘、之后坏了的：坏了的也要说有，读的时候核对得出来。
    pub entries: Vec<Entry>,
    /// 最后一批里没有写完、认得出是谁的。
    pub unfinished: Vec<Entry>,
    /// 最后一批里没有写完的，从哪里到哪里，一共多少。
    pub tail: (u64, u64),
    /// 落过盘的里面有这么多字节认不出是什么。
    pub lost: u64,
    /// 哪里之前的都落过盘。
    pub settled: u64,
}

/// 从头读段文件 `id`。`merged`：是合并出来的，放进 `segment/` 时整个都已经落盘。
///
/// 断电之后，最后一批（写了还没有落盘的）里哪些在、哪些不在说不准。每条记录的开头写着它那一批从哪里
/// 开始，那之前的都落过盘：之前的不完好是坏了，之后的不完好是没有写完，从来没有回报过成功。
fn scan(r: &mut Reader, id: &SegmentId, merged: bool) -> Scanned {
    let mut end = r.len / UNIT * UNIT;
    // 末尾那 64 字节在，目录记录没读成：目录自己不算丢了什么。
    let ending = (end > UNIT)
        .then(|| RecordHead::decode_end(end - UNIT, &r.head(end - UNIT)))
        .flatten()
        .filter(|(found, at, _)| found == id && *at < end && end == r.len);
    let mut settled = if merged { u64::MAX } else { UNIT };
    if let Some((_, directory, since)) = ending {
        // 上次接入时补的目录：它也没有把最后一批没写完的当成落过盘的。
        settled = settled.max(since);
        end = directory;
    }

    let mut records = Vec::new();
    let mut gaps: Vec<(u64, u64)> = Vec::new();
    let mut gap = |from: u64, to: u64| match gaps.last_mut() {
        Some(last) if last.1 == from => last.1 = to,
        _ => gaps.push((from, to)),
    };
    let mut listed = Vec::new();
    let mut at = UNIT;
    while at + UNIT <= r.len.min(end) {
        let Some(h) = RecordHead::decode(id, at, &r.head(at)) else {
            gap(at, at + UNIT);
            at += UNIT;
            continue;
        };
        if settled != u64::MAX {
            settled = settled.max(u64::from(h.since) * UNIT);
        }
        let good = match h.kind {
            Kind::Delete | Kind::End => true,
            _ => at + UNIT + h.content() <= r.len && r.sum(at + UNIT, h.content()) == h.sum,
        };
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
    if at < r.len.min(end) {
        gap(at, r.len.min(end));
    }

    let mut out = Scanned {
        settled: settled.min(r.len / UNIT * UNIT),
        ..Scanned::default()
    };
    // 开头坏了的，以前正常停下时写的目录里可能还有。
    let known: HashSet<u32> = records.iter().map(|(e, _)| e.at).collect();
    let recovered: Vec<_> = listed
        .into_iter()
        .filter(|e| !known.contains(&e.at))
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
        } else if !(merged && from == UNIT) {
            // 合并出来的，第一条是来源，不是 object。
            let inside = recovered
                .iter()
                .filter(|e| (from..to).contains(&e.offset()));
            let found: u64 = inside.map(|e| e.size()).sum();
            out.lost += (to.min(settled) - from).saturating_sub(found);
        }
    }
    for (e, good) in records {
        if good || e.offset() < settled {
            out.entries.push(e);
        } else {
            loose(e.offset(), e.offset() + e.size());
            out.unfinished.push(e);
        }
    }
    out.entries.extend(recovered);
    out.entries.sort_unstable_by_key(|e| e.at);
    out
}

/// 看过开头和末尾的一个段文件。
struct Seen {
    id: SegmentId,
    name: String,
    len: u64,
    merged: bool,
    sources: Option<Vec<Source>>,
    /// 完好的目录记录从哪里开始。
    directory: Option<u64>,
    continues: bool,
    error: Option<String>,
}

enum Look {
    Seen(Seen),
    /// 别的存储位置的。
    Skip,
    /// 新建之后还没有写进过什么。
    Residue,
}

fn look(
    file: &dyn SegmentFile,
    name: &str,
    named: SegmentId,
    location: LocationId,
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
    let end = (len.is_multiple_of(UNIT) && len >= 3 * UNIT)
        .then(|| {
            let mut b = [0; UNIT as usize];
            read_exact(file, &mut b, len - UNIT).ok()?;
            RecordHead::decode_end(len - UNIT, &b)
        })
        .flatten()
        .filter(|(id, _, _)| head.is_none_or(|h| h.id == *id));
    // 开头坏了：编号在目录和文件名里也有；记录开头的校验和连编号一起算，用错了认得出来。
    let id = head.map(|h| h.id).or(end.map(|e| e.0)).unwrap_or(named);
    let read = |at| match read_directory(file, &id, at) {
        Err(e) if fatal(&e) => Err(classify(&e)),
        // 别的错：重新从头读时说清楚是哪里。
        r => Ok(r.ok().flatten().map(|d| (at, d))),
    };
    let mut directory = match end {
        Some((_, at, _)) => read(at)?,
        None => None,
    };
    // 要接着往后写的：上次停下时这条目录落盘失败过的话，缓存里的不作数，从设备上再读一次。
    if let Some((at, _)) = directory.as_ref().filter(|(_, d)| d.continues) {
        file.skip_cache(*at, len - at);
        directory = read(*at)?;
    }
    if head.is_none() && (directory.as_ref()).is_some_and(|(_, d)| d.location != location) {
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
        merged,
        sources,
        continues: directory.as_ref().is_some_and(|(_, d)| d.continues),
        directory: directory.map(|(at, _)| at),
        error: r.error,
    }))
}

/// 列表：在文件里的读出来，没有的给出从头读到的。
struct Listed {
    seen: Seen,
    scanned: Option<Scanned>,
}

/// 建起索引。`write`：可以改动——删掉已经合并过的，给没有目录的补上目录；只是看一眼时什么也不改。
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
    index.next_number = names.last().map_or(0, |(id, _)| id.number) + 1;

    let mut seen: Vec<Seen> = Vec::new();
    let mut known: HashMap<SegmentId, String> = HashMap::new();
    for (named, name) in names {
        let unreadable = |why| Unreadable {
            name: name.clone(),
            why,
        };
        let file = match files.open(&path(&name), false) {
            Ok(f) => f,
            Err(e) if fatal(&e) => return Err(classify(&e)),
            Err(e) => {
                index.unreadable.push(unreadable(format!("打不开：{e}")));
                continue;
            }
        };
        match look(&*file, &name, named, location)? {
            Look::Skip => {}
            Look::Residue if write => {
                let _ = files.remove(&path(&name));
            }
            Look::Residue => {}
            Look::Seen(s) => match known.get(&s.id) {
                Some(first) => index.unreadable.push(unreadable(format!(
                    "和 {first} 是同一个段文件的两份，没有用它"
                ))),
                None => {
                    known.insert(s.id, name.clone());
                    seen.push(s);
                }
            },
        }
    }

    remove_merged(files, &mut seen, &mut index, write)?;

    let mut all = Vec::new();
    for s in seen {
        if s.directory.is_some() {
            all.push(Listed {
                seen: s,
                scanned: None,
            });
        } else if let Some(l) = read_through(files, location, tuning, write, s, &mut index)? {
            all.push(l);
        }
    }
    let active = fill(files, tuning, write, all, &mut index)?;
    Ok(Loaded { index, active })
}

/// 去掉已经合并过的：现有的、完好的段文件写着由它合并来，还在用的都已经抄过去。比那时候长的不算：是
/// 从别的拷贝来的，后面还写过别的。
fn remove_merged(
    files: &dyn Files,
    seen: &mut Vec<Seen>,
    index: &mut Index,
    write: bool,
) -> Result<(), StorageError> {
    let mut merged: HashMap<SegmentId, u64> = HashMap::new();
    for s in seen.iter().filter(|s| s.directory.is_some()) {
        merged.extend(s.sources.iter().flatten().copied());
    }
    let old = |s: &Seen| merged.get(&s.id).is_some_and(|len| s.len <= *len);
    if write && seen.iter().any(old) {
        // 上次进程死在改名和落盘之间的话，新的名字还只在缓存里：先落盘，才能删掉旧的。
        files.sync_dir().map_err(|e| classify(&e))?;
    }
    let mut removed = false;
    for s in seen.extract_if(.., |s| old(s)) {
        if write && files.remove(&path(&s.name)).is_ok() {
            removed = true;
        } else {
            index.gone.push(Gone {
                id: s.id,
                name: s.name,
                len: s.len,
            });
        }
    }
    if removed {
        files.sync_dir().map_err(|e| classify(&e))?;
    }
    Ok(())
}

/// 没有完好的目录：从头读一遍，补上目录。整个读不懂时记在 [`Index::unreadable`] 里。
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
    // 上一次落盘失败过的话，系统缓存里的不作数。
    file.skip_cache(0, seen.len);
    let mut r = Reader::new(&*file, seen.len);
    let scanned = scan(&mut r, &seen.id, seen.merged);
    seen.error = seen.error.take().or(r.error);
    let tail = scanned.tail.1 - scanned.tail.0;
    // 一批没有写完的不会比一批还大；认得出是谁的，它自己可能就很大。
    let named: u64 = scanned.unfinished.iter().map(Entry::size).sum();
    let odd = tail.saturating_sub(named) > 2 * tuning.batch + UNIT;
    if seen.error.is_none() {
        if scanned.lost > 0 {
            let lost = size(scanned.lost);
            seen.error = Some(format!("里面有 {lost} 坏了，认不出是哪些 object"));
        } else if odd {
            let tail = size(tail);
            seen.error = Some(format!("末尾有 {tail} 读不懂，不像是没有写完的"));
        }
    }
    if scanned.entries.is_empty()
        && let Some(why) = seen.error.take()
    {
        index.unreadable.push(Unreadable {
            name: seen.name,
            why,
        });
        return Ok(None);
    }
    if write && seen.error.is_none() {
        // 从缓存里读到的可能还没有落盘（上次只是进程没了）：先落盘，目录说的才是真的。
        let added = file.sync().and_then(|()| {
            let at = aligned(seen.len);
            let new = NewDirectory {
                location,
                id: seen.id,
                continues: false,
                tail: scanned.tail,
                settled: scanned.settled,
                entries: &scanned.entries,
            };
            let end = new.write(&*file, at)?;
            file.sync()?;
            Ok((at, end))
        });
        // 补不上（盘满了）也能用，下次再读一遍。
        match added {
            Ok((at, end)) => {
                seen.directory = Some(at);
                seen.len = end;
            }
            Err(_) => seen.len = file.len().unwrap_or(seen.len),
        }
    }
    Ok(Some(Listed {
        seen,
        scanned: Some(scanned),
    }))
}

/// 每个段文件的列表依次给出；在文件里的现读，不同时都放在内存里。
fn entries(files: &dyn Files, l: &Listed) -> Result<(Vec<Entry>, u64), StorageError> {
    if let Some(s) = &l.scanned {
        return Ok((s.entries.clone(), s.tail.1 - s.tail.0));
    }
    let file: Arc<dyn SegmentFile> = files
        .open(&path(&l.seen.name), false)
        .map_err(|e| classify(&e))?;
    let at = l.seen.directory.expect("没有从头读的都有目录");
    // 刚才还读得出来：这时出错不当作里面什么都没有。
    match read_directory(&*file, &l.seen.id, at) {
        Ok(Some(d)) => Ok((d.entries, d.tail.1 - d.tail.0)),
        Ok(None) => Err(StorageError::Transient(format!(
            "段文件 {} 的目录前后两次读得不一样",
            l.seen.name
        ))),
        Err(e) => Err(classify(&e)),
    }
}

/// 先收集删除记录，再放进还在用的。返回接着写的那一个。
fn fill(
    files: &dyn Files,
    tuning: &Tuning,
    write: bool,
    mut all: Vec<Listed>,
    index: &mut Index,
) -> Result<Option<Active>, StorageError> {
    let mut deletes: Vec<Deleted> = Vec::new();
    let mut objects = 0;
    for l in &all {
        let (list, _) = entries(files, l)?;
        objects += list.len();
        deletes.extend(list.iter().filter(|e| e.delete).map(|e| Deleted {
            id: e.id,
            target: e.target(),
            seq: e.value,
        }));
    }
    deletes.sort_unstable_by_key(|d| d.id);
    objects -= deletes.len();
    index.objects.reserve(objects);

    // 接着写最新的那个，只要它是正常停下的；别处有说不清的地方时换新的。
    let last = all.iter().map(|l| l.seen.id).max();
    let mut active = None;
    let mut top = 0;
    let mut guess = !index.unreadable.is_empty();
    for l in &mut all {
        let (list, tail) = entries(files, l)?;
        let s = &l.seen;
        guess |= l.scanned.is_some() || s.error.is_some();
        let continues = write
            && s.continues
            && s.error.is_none()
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
            deletes: Default::default(),
            sources: s.sources.clone(),
            active: continues,
            count: list.len(),
            listing: Listing::Memory(Vec::new()),
            kept: s.error.clone(),
            merging: false,
        });
        for e in &list {
            top = top.max(e.seq);
            let segment = index.segments.get_mut(&slot).unwrap();
            if e.delete {
                *segment.deletes.entry(e.target()).or_default() += 1;
                continue;
            }
            segment.objects += e.size();
            if deleted(&deletes, e, s) {
                continue;
            }
            // 同一个 object 有几条时（只拷回了几个旧的段文件），号大的算数；内容都一样。
            let old = index.objects.get(&e.id);
            if old.is_none_or(|old| newer(&Place::new(slot, e), old)) {
                index.insert(slot, e);
            }
        }
        if let Some(scanned) = &l.scanned {
            // 没有写完的不算数，写一条删除记录：以后目录坏了、再从头读时也不会当成坏了的 object。
            index
                .deleted
                .extend(scanned.unfinished.iter().map(|e| Deleted {
                    id: e.id,
                    target: s.id,
                    seq: e.short_seq(),
                }));
            top = (scanned.unfinished.iter()).fold(top, |t, e| t.max(e.seq));
        }
        if continues {
            let file = files.open(&path(&s.name), true).map_err(|e| classify(&e))?;
            active = Some(Active {
                slot,
                id: s.id,
                file,
                end: s.len,
                entries: list,
                directory: s.directory,
            });
        } else {
            index.segments.get_mut(&slot).unwrap().listing = match s.directory {
                Some(at) => Listing::Disk(at),
                None => Listing::Memory(list),
            };
        }
    }
    // 没有写完的、读不懂的里面可能用过更大的号：隔开一段。
    index.next_seq = top + if guess { 1 << 20 } else { 1 };
    Ok(active)
}

fn newer(a: &Place, b: &Place) -> bool {
    a.seq.wrapping_sub(b.seq) as i32 >= 0
}

/// `s` 里的这一条是不是删掉了：删除记录说的正是它，或者说的是它合并之前所在的段文件里的那一条。
fn deleted(deletes: &[Deleted], e: &Entry, s: &Seen) -> bool {
    let from = deletes.partition_point(|d| d.id < e.id);
    deletes[from..]
        .iter()
        .take_while(|d| d.id == e.id)
        .any(|d| {
            d.seq == e.short_seq()
                && (d.target == s.id
                    || (s.sources.iter().flatten()).any(|(from, _)| *from == d.target))
        })
}
