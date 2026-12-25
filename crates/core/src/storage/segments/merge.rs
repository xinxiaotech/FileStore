//! 合并：把几个段文件里还在用的抄进一个新的，落盘、改名放好之后再删掉旧的。一次做一步。

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::super::root::{SEGMENT_TEMP, classify, temp_name};
use super::super::{
    MergeBlocked, MergeSpace, MergeStep, MergeUrgency, Residue, SegmentInfo, SegmentState,
    StorageError,
};
use super::files::{SegmentFile, read_exact, write_all};
use super::format::{
    Directory, Entry, FileHead, Kind, RecordHead, SegmentId, UNIT, aligned, encode_sources, sum16,
    units,
};
use super::index::{Held, Index, Listing, Needs, Place, Segment, path};
use super::recover::{NewDirectory, read_directory};
use super::writer::Appender;
use super::{Engine, INCOMING, State};

impl Merging {
    /// 新的已经在盘上了：放进索引，还没有 object 改指它。
    fn settle(&self, index: &mut Index) -> u32 {
        let mut deletes = BTreeMap::new();
        for (e, _) in self.copied.iter().filter(|(e, _)| e.delete) {
            *deletes.entry(e.target()).or_default() += 1;
        }
        let mut held = Held::default();
        for (e, old) in &self.copied {
            // 抄的期间删掉了的，删除记录写的是原来那个段文件；新的里也有同一条。
            if let Some(old) = old.filter(|old| index.objects.get(&e.id) != Some(old)) {
                held.targets.insert(index.segments[&old.slot].id);
            }
        }
        let objects = self.copied.iter().filter(|(e, _)| !e.delete);
        let slot = index.add_segment(Segment {
            id: self.id,
            name: self.id.file_name(),
            len: self.end,
            objects: objects.map(|(e, _)| e.size()).sum(),
            live: 0,
            live_objects: 0,
            deletes,
            sources: Some(self.sources.clone()),
            active: false,
            count: self.copied.len(),
            listing: Listing::Disk(self.end - Directory::size_of(self.copied.len())),
            kept: None,
            doubt: false,
            merging: false,
            unknown: false,
            held,
        });
        for input in &self.inputs {
            index.join(*input, slot);
        }
        slot
    }
}

/// 要抄的一条，在哪个段文件里。
struct Item {
    slot: u32,
    entry: Entry,
}

/// 做到一半的一次合并。
pub struct Merging {
    inputs: Vec<u32>,
    sources: Vec<SegmentId>,
    items: Vec<Item>,
    next: usize,
    /// 正在读的那个段文件。
    reading: Option<(u32, Arc<dyn SegmentFile>)>,
    id: SegmentId,
    tmp: String,
    file: Arc<dyn SegmentFile>,
    end: u64,
    /// 到这里为止落过盘。
    synced: u64,
    /// 抄过去的在新文件里的样子，和 object 原来在哪里。
    copied: Vec<(Entry, Option<Place>)>,
}

#[cfg(test)]
impl Merging {
    pub fn copied_count(&self) -> usize {
        self.copied.len()
    }
}

/// 这一步没有做成。
enum Stopped {
    /// 要关了。
    Closing,
    /// 这个段文件里有读不出来的：不合并它。
    Unreadable(u32, String),
    /// 新文件写不下去。
    Output(io::Error),
    Other(StorageError),
}

fn qualifies(
    tuning: &super::Tuning,
    index: &Index,
    s: &Segment,
    how: MergeUrgency,
    needs: &Needs,
) -> bool {
    if s.kept.is_some() || needs.holds_back(s) || !within(how, s.id.number) {
        return false;
    }
    let dead = index.dead(s, needs);
    let (share, least) = match how {
        MergeUrgency::Routine => (2, tuning.segment / 8),
        MergeUrgency::LowSpace => (10, tuning.segment / 64),
        // 不管占多少，只要还有删掉了的内容。
        MergeUrgency::All | MergeUrgency::Before(_) if index.dead_content(s) > 0 => return true,
        MergeUrgency::All | MergeUrgency::Before(_) => (2, tuning.segment / 8),
    };
    // 正在写的太小就不动它：很快又要换一个。
    dead > 0 && dead.saturating_mul(share) >= s.len && (!s.active || s.len >= least)
}

/// 这个编号的段文件该不该管。
fn within(how: MergeUrgency, number: u64) -> bool {
    match how {
        MergeUrgency::Before(point) => number < point,
        _ => true,
    }
}

/// 要求把删掉了的内容全部去掉。
fn thorough(how: MergeUrgency) -> bool {
    matches!(how, MergeUrgency::All | MergeUrgency::Before(_))
}

/// 合并时每抄这么多落一次盘。
const SYNC_EVERY: u64 = 32 << 20;

/// 没写满就停用的小段文件攒到这么多个就合在一起。
const FEW: usize = 4;

impl Engine {
    /// 做一步合并，最多抄 `most` 字节（至少抄一个 object）。没有可做的时候什么也不做。
    pub fn merge_step(&self, most: u64, how: MergeUrgency) -> Result<MergeStep, StorageError> {
        let mut merging = self.merging.lock().unwrap();
        let mut out = MergeStep::default();
        if self.stopping.load(Ordering::Relaxed) {
            return Err(StorageError::Unavailable);
        }
        // 有删不掉的也照样合并别的，最后再说。
        let tidied = self.tidy();
        out.freed = *tidied.as_ref().unwrap_or(&0);
        if merging.is_none() {
            *merging = self.start(how, &mut out)?;
        }
        if let Some(m) = merging.as_mut() {
            let done = self.copy(m, most, &mut out.copied);
            let done = done.and_then(|all| if all { self.place(m) } else { Ok(false) });
            match done {
                Ok(false) => {}
                Ok(true) => {
                    let m = merging.take().expect("正在做");
                    out.freed += self.switch(m)?;
                }
                Err(stopped) => {
                    self.discard(merging.take().expect("正在做"));
                    match stopped {
                        Stopped::Closing => return Err(StorageError::Unavailable),
                        Stopped::Other(e) => return Err(e),
                        Stopped::Unreadable(slot, why) => self.keep(slot, why),
                        Stopped::Output(e) => match classify(&e) {
                            StorageError::NoSpace => {
                                out.blocked = Some(MergeBlocked::NoSpace { need: None });
                            }
                            e => return Err(e),
                        },
                    }
                }
            }
        }
        out.remaining = self.remaining(how);
        out.done = out.blocked.is_none() && merging.is_none() && !self.more(how);
        // 可做的都做完了，还有的是不能动的。做到一半时不说：`remaining` 是 0 也可能在合并几个小的。
        if out.done {
            out.blocked = self.kept_back(how).map(MergeBlocked::Unreadable);
        }
        match tidied {
            Err(e) if out.copied == 0 => Err(e),
            _ => Ok(out),
        }
    }

    /// 有删掉了的内容、却不能合并的一个段文件，和原因。要求全部去掉时，不知道里面有什么的都算。
    fn kept_back(&self, how: MergeUrgency) -> Option<String> {
        let index = &self.lock().index;
        let part = index.segments.values().filter(|s| within(how, s.id.number));
        let mut part = part
            .filter(|s| s.objects > s.live || thorough(how))
            .filter_map(|s| Some((&s.name, s.kept.as_ref()?)));
        let whole = index.unreadable.iter().filter(|_| thorough(how));
        let kept = part
            .next()
            .or_else(|| whole.map(|u| (&u.name, &u.why)).next());
        if let Some((name, why)) = kept {
            return Some(format!("段文件 {name} {why}"));
        }
        let needs = index.needs();
        let mut twice = index.segments.values().filter(|s| needs.holds_back(s));
        let s = twice.find(|s| within(how, s.id.number) && s.objects > s.live)?;
        let (name, why) = (&s.name, index.cause()?);
        Some(format!(
            "段文件 {name} 里有写过两次的 object，暂时分不清哪一份算数：{why}"
        ))
    }

    /// 编号小于 `before` 的段文件里还有没有删掉了的内容。`clean` 清掉合并留下的临时文件，返回是不是都没有了。
    pub fn residue(&self, before: u64, clean: impl FnOnce() -> bool) -> Residue {
        let merging = self.merging.lock().unwrap();
        if merging.is_some() || !clean() {
            return Residue::Possible;
        }
        let index = &self.lock().index;
        // 读不懂的里面有什么、删不掉的有没有真的没了，都不知道。
        if index.uncertain() || !index.gone.is_empty() {
            return Residue::Possible;
        }
        let mut found = Residue::Empty;
        for s in index.segments.values() {
            if s.id.number < before && (s.kept.is_some() || index.dead_content(s) > 0) {
                return Residue::Possible;
            }
            if s.objects > 0 {
                found = Residue::None;
            }
        }
        found
    }

    /// 到现在为止的段文件，编号都小于它。
    pub fn merge_point(&self) -> u64 {
        self.lock().index.next_number
    }

    pub fn merge_space(&self) -> MergeSpace {
        MergeSpace {
            due: self.more(MergeUrgency::Routine),
            gain: self.remaining(MergeUrgency::LowSpace),
            copied: self.copied.load(Ordering::Relaxed),
            keep_free: self.tuning.keep_free,
            damaged: self.lock().index.damaged(),
        }
    }

    /// 全部段文件，照写下的先后；整个读不懂的在最后。
    pub fn segments(&self) -> Vec<SegmentInfo> {
        let index = &self.lock().index;
        let needs = index.needs();
        let due = self.candidates(index, MergeUrgency::Routine);
        let gone = index.gone.iter().map(|g| {
            let info = SegmentInfo {
                name: g.name.clone(),
                len: Some(g.len),
                objects: 0,
                live: 0,
                unused: g.len,
                state: SegmentState::Deleting,
            };
            (g.id.number, info)
        });
        let known = index.segments.iter().map(|(slot, s)| {
            let held_back = needs.holds_back(s);
            let state = match &s.kept {
                Some(why) => SegmentState::Damaged(why.clone()),
                None if s.merging => SegmentState::Merging,
                None if s.active => SegmentState::Writing,
                None if held_back => SegmentState::HeldBack,
                None if index.unused(s, &needs) => SegmentState::Deleting,
                None if due.contains(slot) => SegmentState::Due,
                None => SegmentState::Done,
            };
            let info = SegmentInfo {
                name: s.name.clone(),
                len: Some(s.len),
                objects: s.live_objects,
                live: s.live,
                unused: match s.kept.is_some() || held_back {
                    true => index.dead_content(s),
                    false => index.dead(s, &needs),
                },
                state,
            };
            (s.id.number, info)
        });
        let mut all: Vec<_> = known.chain(gone).collect();
        all.sort_by_key(|(number, _)| *number);
        let unreadable = index.unreadable.iter().map(|u| SegmentInfo {
            name: u.name.clone(),
            len: None,
            objects: 0,
            live: 0,
            unused: 0,
            state: SegmentState::Unreadable(u.why.clone()),
        });
        all.into_iter().map(|(_, s)| s).chain(unreadable).collect()
    }

    /// 关掉之前、或者不想做了：扔掉做到一半的。
    pub fn stop_merging(&self) {
        if let Some(m) = self.merging.lock().unwrap().take() {
            self.discard(m);
        }
    }

    /// 这样做下去还能腾出多少。
    fn remaining(&self, how: MergeUrgency) -> u64 {
        let index = &self.lock().index;
        let needs = index.needs();
        let doing = index.segments.values();
        let doing = doing.filter(|s| s.merging || qualifies(&self.tuning, index, s, how, &needs));
        doing.map(|s| index.dead(s, &needs)).sum()
    }

    fn more(&self, how: MergeUrgency) -> bool {
        !self.candidates(&self.lock().index, how).is_empty()
    }

    /// 可以合并的，用不着的占得多的在前。
    fn candidates(&self, index: &Index, how: MergeUrgency) -> Vec<u32> {
        let needs = index.needs();
        let mut found: Vec<(u64, u32)> = Vec::new();
        let mut small = Vec::new();
        for (slot, s) in &index.segments {
            if qualifies(&self.tuning, index, s, how, &needs) {
                let share = index.dead(s, &needs).saturating_mul(1000) / s.len.max(1);
                found.push((share, *slot));
            } else if s.len < self.tuning.segment / 8
                && !s.active
                && s.kept.is_none()
                && !needs.holds_back(s)
            {
                small.push(*slot);
            }
        }
        found.sort_by_key(|(share, slot)| (std::cmp::Reverse(*share), *slot));
        let mut out: Vec<u32> = found.into_iter().map(|(_, slot)| slot).collect();
        let fit = small
            .iter()
            .map(|slot| index.segments[slot].count)
            .sum::<usize>();
        if small.len() >= FEW && fit <= self.tuning.records && !thorough(how) {
            out.extend(small);
        }
        out
    }

    /// 选几个，算出要抄哪些，建好新文件。没有可做的、放不下时没有。
    fn start(
        &self,
        how: MergeUrgency,
        out: &mut MergeStep,
    ) -> Result<Option<Merging>, StorageError> {
        // 正在写的也要合并：先换一个新的写。
        let active = {
            let s = self.lock();
            let chosen = self.candidates(&s.index, how);
            chosen.iter().any(|slot| s.index.segments[slot].active)
        };
        if active {
            let (s, mut w) = self.take_writer(self.lock());
            drop(s);
            self.seal(&mut w);
            self.return_writer(&mut self.lock(), w);
        }
        let free = self.files.free().map_err(|e| classify(&e))?;
        let inputs = {
            let mut s = self.lock();
            let mut chosen = self.candidates(&s.index, how);
            // 刚才换的新的可能又有删掉了的：正在写的这次不动。
            chosen.retain(|slot| !s.index.segments[slot].active);
            let inputs = match self.fitting(&s.index, &chosen, free) {
                Ok(inputs) => inputs,
                Err(need) => {
                    out.blocked = Some(MergeBlocked::NoSpace { need: Some(need) });
                    return Ok(None);
                }
            };
            if inputs.is_empty() {
                return Ok(None);
            }
            // 小的要几个合在一起才有用，盘上只放得下一个时不做。
            if let [one] = inputs[..]
                && s.index.dead(&s.index.segments[&one], &s.index.needs()) == 0
            {
                out.blocked = Some(MergeBlocked::NoSpace { need: None });
                return Ok(None);
            }
            for slot in &inputs {
                s.index.segments.get_mut(slot).expect("刚选的").merging = true;
            }
            inputs
        };
        match self.prepare(&inputs) {
            Ok(m) => Ok(Some(m)),
            Err(stopped) => {
                self.release(&inputs);
                match stopped {
                    Stopped::Closing => Err(StorageError::Unavailable),
                    Stopped::Unreadable(slot, why) => {
                        self.keep(slot, why);
                        Ok(None)
                    }
                    Stopped::Output(e) => match classify(&e) {
                        StorageError::NoSpace => {
                            out.blocked = Some(MergeBlocked::NoSpace { need: None });
                            Ok(None)
                        }
                        e => Err(e),
                    },
                    Stopped::Other(e) => Err(e),
                }
            }
        }
    }

    /// 依次取，直到一个段文件装不下、或者盘上放不下；第一个就放不下时改取在用的最少的一个。还放不下时说出
    /// 差多少。
    fn fitting(&self, index: &Index, chosen: &[u32], free: u64) -> Result<Vec<u32>, u64> {
        let room = |copy: u64, count: usize| {
            copy + Directory::len_of(count) + 4 * UNIT + self.tuning.margin
        };
        let cost = |slot: &u32| {
            let s = &index.segments[slot];
            let deletes = s.deletes.values().map(|n| u64::from(*n) * UNIT);
            (s.live + deletes.sum::<u64>(), s.count)
        };
        let (mut copy, mut count) = (0, 0);
        let mut out = Vec::new();
        for slot in chosen {
            let (c, n) = cost(slot);
            let full = copy + c > self.tuning.segment || count + n > self.tuning.records;
            if (full && !out.is_empty()) || room(copy + c, count + n) > free {
                break;
            }
            (copy, count) = (copy + c, count + n);
            out.push(*slot);
        }
        if out.is_empty()
            && let Some(least) = chosen.iter().min_by_key(|slot| cost(slot).0)
        {
            let (c, n) = cost(least);
            if room(c, n) > free {
                return Err(room(c, n) - free);
            }
            out.push(*least);
        }
        Ok(out)
    }

    fn prepare(&self, inputs: &[u32]) -> Result<Merging, Stopped> {
        let mut inputs = inputs.to_vec();
        // 新文件里也按原来的先后。
        inputs.sort_by_key(|slot| self.lock().index.segments[slot].id);
        let mut items = Vec::new();
        for slot in &inputs {
            for entry in self.listing(*slot)? {
                items.push(Item { slot: *slot, entry });
            }
        }
        let (id, sources) = {
            let mut s = self.lock();
            // 要合并的这几个里还有的，删除记录也留着：断电时它们可能还在，靠它们认得出哪些是删掉了的。
            let needs = s.index.needs();
            items.retain(|i| match i.entry.delete {
                true => needs.keeps(&s.index.segments[&i.slot], &i.entry.target()),
                false => s.index.objects.get(&i.entry.id) == Some(&Place::new(i.slot, &i.entry)),
            });
            let mut sources: Vec<SegmentId> = Vec::new();
            for slot in &inputs {
                let input = &s.index.segments[slot];
                sources.push(input.id);
                // 它的来源有还在盘上的，全部写上：接入时看到来源还在，要先把新的落盘，才能删它们。
                let from = input.sources.as_deref().unwrap_or_default();
                if from.iter().any(|id| needs.present(id)) {
                    sources.extend(from);
                }
            }
            sources.sort_unstable();
            sources.dedup();
            s.index.next_number += 1;
            (SegmentId::new(s.index.next_number - 1), sources)
        };
        let tmp = format!("{INCOMING}/{}", temp_name(SEGMENT_TEMP));
        let file = self.files.create(&tmp).map_err(Stopped::Output)?;
        let content = encode_sources(&sources);
        let head = RecordHead {
            kind: Kind::Sources,
            id: [0; 16],
            value: content.len() as u32,
            since: units(UNIT),
            seq: 0,
            sum: sum16(&content),
        };
        let first = FileHead {
            location: self.location,
            id,
            merged: true,
        };
        let mut bytes = first.encode().to_vec();
        bytes.extend_from_slice(&head.encode(&id, UNIT));
        bytes.extend_from_slice(&content);
        bytes.resize(aligned(bytes.len() as u64) as usize, 0);
        if let Err(e) = write_all(&*file, &bytes, 0) {
            let _ = self.files.remove(&tmp);
            return Err(Stopped::Output(e));
        }
        Ok(Merging {
            inputs,
            sources,
            items,
            next: 0,
            reading: None,
            id,
            tmp,
            file,
            end: bytes.len() as u64,
            synced: 0,
            copied: Vec::new(),
        })
    }

    /// 一个段文件里全部的记录。
    fn listing(&self, slot: u32) -> Result<Vec<Entry>, Stopped> {
        let (name, id, at) = {
            let s = self.lock();
            let seg = &s.index.segments[&slot];
            match &seg.listing {
                Listing::Memory(list) => return Ok(list.clone()),
                Listing::Disk(at) => (seg.path(), seg.id, *at),
            }
        };
        let read = self
            .files
            .open(&name, false)
            .and_then(|f| read_directory(&*f, &id, at));
        match read {
            Ok(Some((d, _))) => Ok(d.entries),
            Ok(None) => Err(Stopped::Unreadable(
                slot,
                "的目录坏了，重新接入时再看".into(),
            )),
            Err(e) => Err(unreadable(slot, "目录", e)),
        }
    }

    /// 抄到 `most` 字节为止；都抄完了返回真。
    fn copy(&self, m: &mut Merging, most: u64, copied: &mut u64) -> Result<bool, Stopped> {
        let mut out = Appender::new(&*m.file, m.end);
        while m.next < m.items.len() && (*copied == 0 || *copied < most) {
            if self.stopping.load(Ordering::Relaxed) {
                return Err(Stopped::Closing);
            }
            let Item { slot, entry } = &m.items[m.next];
            m.next += 1;
            let old = (!entry.delete).then(|| Place::new(*slot, entry));
            // 抄之前就删掉了的不抄。
            if old.is_some() && self.lock().index.objects.get(&entry.id) != old.as_ref() {
                continue;
            }
            let new = Entry {
                at: units(m.end),
                ..*entry
            };
            out.add(&new.head(new.at).encode(&m.id, m.end))
                .map_err(Stopped::Output)?;
            if !entry.delete {
                let content = self.content(&mut m.reading, *slot, entry)?;
                out.add(&content).map_err(Stopped::Output)?;
            }
            m.end += new.size();
            *copied += new.size();
            self.copied.store(m.end, Ordering::Relaxed);
            m.copied.push((new, old));
            // 不攒到最后才落盘：那一下要写一个段文件那么多，期间别的读写都要等。
            if m.end - m.synced >= SYNC_EVERY {
                (out.finish().and_then(|()| m.file.sync())).map_err(Stopped::Output)?;
                m.synced = m.end;
            }
        }
        out.finish().map_err(Stopped::Output)?;
        Ok(m.next == m.items.len())
    }

    /// 读出一个 object 的内容，补齐。校验和对不上的再从设备上读一次，还对不上就照抄：连原来的校验和一起，
    /// 仍然看得出是坏的。读不出来的，这个段文件不合并。
    fn content(
        &self,
        reading: &mut Option<(u32, Arc<dyn SegmentFile>)>,
        slot: u32,
        e: &Entry,
    ) -> Result<Vec<u8>, Stopped> {
        let file = match reading {
            Some((open, file)) if *open == slot => file.clone(),
            _ => {
                let name = self.lock().index.segments[&slot].path();
                let file = self.files.open(&name, false);
                let file = file.map_err(|e| unreadable(slot, "它", e))?;
                *reading = Some((slot, file.clone()));
                file
            }
        };
        let len = e.value as usize;
        let mut data = vec![0; aligned(len as u64) as usize];
        let (at, what) = (e.offset() + UNIT, format!("第 {} 字节处", e.offset()));
        let read = |data: &mut [u8]| {
            read_exact(&*file, &mut data[..len], at).map_err(|e| unreadable(slot, &what, e))
        };
        read(&mut data)?;
        if sum16(&data[..len]) != e.sum {
            file.skip_cache(at, len as u64);
            read(&mut data)?;
        }
        Ok(data)
    }

    /// 都抄完了：写目录，落盘，改名放进 `segment/`，把目录落盘。之后旧的才能删。
    fn place(&self, m: &mut Merging) -> Result<bool, Stopped> {
        let entries: Vec<Entry> = m.copied.iter().map(|(e, _)| *e).collect();
        let new = NewDirectory {
            location: self.location,
            id: m.id,
            continues: false,
            tail: (0, 0),
            settled: m.end,
            entries: &entries,
        };
        m.end = (new.write(&*m.file, m.end))
            .and_then(|end| m.file.sync().map(|()| end))
            .map_err(Stopped::Output)?;
        let name = path(&m.id.file_name());
        let placed = match self.files.rename(&m.tmp, &name) {
            Ok(()) => (self.files.sync_dir()).map_err(|e| Stopped::Other(classify(&e))),
            // 报了错也可能其实做成了：网络上的目录丢了回答时就是这样。
            Err(e) => Err(Stopped::Output(e)),
        };
        if placed.is_err() {
            // 名字说不准在不在、有没有落盘：旧的照用，去掉新的。去掉并落盘之前它都可能还在。
            let mut s = self.lock();
            let slot = m.settle(&mut s.index);
            let new = s.index.segments.remove(&slot).expect("刚放进去");
            s.index.gone.push(new.into());
        }
        placed.map(|()| true)
    }

    /// 索引改指新的，删掉旧的。返回腾出多少。
    fn switch(&self, m: Merging) -> Result<u64, StorageError> {
        {
            let mut s = self.lock();
            let slot = m.settle(&mut s.index);
            for (e, old) in &m.copied {
                // 抄的期间删掉了的、又写了一份的不改指。
                if old.is_some() && s.index.objects.get(&e.id) == old.as_ref() {
                    s.index.insert(slot, e);
                }
            }
            let State { index, .. } = &mut *s;
            for slot in &m.inputs {
                let old = index.segments.remove(slot).expect("合并着的不会删");
                index.gone.push(old.into());
            }
        }
        // Windows 上打开着的删不干净。
        drop(m.reading);
        let freed = self.tidy();
        self.copied.store(0, Ordering::Relaxed);
        Ok(freed?.saturating_sub(m.end))
    }

    fn discard(&self, m: Merging) {
        self.release(&m.inputs);
        drop(m.file);
        let _ = self.files.remove(&m.tmp);
        self.copied.store(0, Ordering::Relaxed);
    }

    fn release(&self, inputs: &[u32]) {
        let mut s = self.lock();
        for slot in inputs {
            if let Some(s) = s.index.segments.get_mut(slot) {
                s.merging = false;
            }
        }
    }

    fn keep(&self, slot: u32, why: String) {
        if let Some(s) = self.lock().index.segments.get_mut(&slot) {
            s.kept = Some(why);
        }
    }
}

/// 读不出来：是这个段文件的问题就留着它不合并；存储位置不在了、本进程的问题，不怪它。
fn unreadable(slot: u32, what: &str, e: io::Error) -> Stopped {
    match classify(&e) {
        StorageError::Transient(why) => Stopped::Unreadable(slot, format!("{what}读不出来：{why}")),
        e => Stopped::Other(e),
    }
}
