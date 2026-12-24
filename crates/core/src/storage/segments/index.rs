//! 索引和各段文件的账：哪个 object 在哪里，每个段文件里多少在用、多少用不着，哪些删除记录还要留着。
//! 只在内存里，不碰文件。

use std::collections::{BTreeMap, HashMap, HashSet};

use super::super::ObjectId;
use super::format::{Directory, Entry, SegmentId, UNIT, aligned};

/// 一个 object 在哪里。每个 object 一份，要小。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// [`Index::segments`] 里的哪一个。
    pub slot: u32,
    /// 以 [`UNIT`] 计的位置。
    pub at: u32,
    pub len: u32,
    /// 这条记录的号，分成两半：整个放的话每个要多占 4 字节。
    seq: [u32; 2],
}

impl Place {
    pub fn new(slot: u32, e: &Entry) -> Self {
        Self {
            slot,
            at: e.at,
            len: e.value,
            seq: [e.seq as u32, (e.seq >> 32) as u32],
        }
    }

    /// 见 [`super::format::RecordHead::seq`]。
    pub fn seq(&self) -> u64 {
        u64::from(self.seq[1]) << 32 | u64::from(self.seq[0])
    }

    fn size(&self) -> u64 {
        UNIT + aligned(self.len.into())
    }
}

/// 一个段文件里全部记录的列表在哪里。
#[derive(Clone, Debug)]
pub enum Listing {
    /// 文件里的目录记录，从这里开始。
    Disk(u64),
    /// 文件里没有（正在写的、落盘失败停用的、有读不出来的地方的）。
    Memory(Vec<Entry>),
}

/// 一个段文件。正在写的也在这里，它的列表由写的人拿着，这里是空的。
#[derive(Clone, Debug)]
pub struct Segment {
    pub id: SegmentId,
    pub name: String,
    pub len: u64,
    /// object 的记录一共占多少：在用的、删掉了的、没写完的尾巴。
    pub objects: u64,
    /// 其中在用的。
    pub live: u64,
    /// 里面的删除记录，说的是哪个段文件里的，各几条。
    pub deletes: BTreeMap<SegmentId, u32>,
    /// 由哪几个合并来。不知道（写着它的地方坏了）时没有。
    pub sources: Option<Vec<SegmentId>>,
    pub active: bool,
    /// 一共几条 object 和删除记录。
    pub count: usize,
    pub listing: Listing,
    /// 有读不出来、认不出来的地方，不合并也不删，和原因。
    pub kept: Option<String>,
    /// 接入时有设备读不出来的地方：里面可能还有不知道是谁的 object。
    pub doubt: bool,
    /// 正在合并它。
    pub merging: bool,
}

impl Segment {
    pub fn path(&self) -> String {
        path(&self.name)
    }

    fn lists(&self, id: &SegmentId) -> bool {
        self.sources.iter().flatten().any(|s| s == id)
    }

    /// 以前正常停下时写的目录：后来又写了新的，不再用它们。
    fn superseded(&self) -> u64 {
        let sources = match self.sources.as_ref().map_or(0, Vec::len) as u64 {
            0 => 0,
            n => UNIT + aligned(n * 16),
        };
        let deletes: u64 = self.deletes.values().map(|n| u64::from(*n)).sum();
        let used = UNIT + sources + self.objects + deletes * UNIT + Directory::size_of(self.count);
        self.len.saturating_sub(used)
    }
}

/// `segment/` 里的一个文件从根目录算起的名字。
pub fn path(name: &str) -> String {
    format!("{}/{name}", super::files::SEGMENT)
}

/// 该删、还没有删掉的段文件：里面的都不算数了。
#[derive(Clone, Debug)]
pub struct Gone {
    pub id: SegmentId,
    pub name: String,
    pub len: u64,
    pub sources: Vec<SegmentId>,
}

impl From<Segment> for Gone {
    fn from(s: Segment) -> Self {
        Self {
            id: s.id,
            name: s.name,
            len: s.len,
            sources: s.sources.unwrap_or_default(),
        }
    }
}

/// 整个读不懂的段文件：留着，不知道里面有什么。
#[derive(Clone, Debug)]
pub struct Unreadable {
    pub name: String,
    pub why: String,
    /// 是设备读不出来，不是内容坏了。
    pub doubt: bool,
}

/// 从索引里去掉了、还没有写下删除记录的一条。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deleted {
    pub id: ObjectId,
    pub target: SegmentId,
    pub seq: u64,
}

pub struct Index {
    pub objects: HashMap<ObjectId, Place>,
    /// 按记进来的先后编号，编号不重用。
    pub segments: BTreeMap<u32, Segment>,
    pub gone: Vec<Gone>,
    pub unreadable: Vec<Unreadable>,
    pub deleted: Vec<Deleted>,
    /// 读得出来，但是接入时落盘失败、说不准在不在盘上的：不能对再写它的说“已存在”。
    pub unsure: HashSet<ObjectId>,
    pub next_slot: u32,
    pub next_number: u64,
    pub next_seq: u64,
}

/// 哪些段文件里的记录还可能活过来：说到它们的删除记录要留着。
pub struct Needs {
    present: HashSet<SegmentId>,
    /// 现有的段文件里，写着是由它合并来的有几个。
    merged: HashMap<SegmentId, u32>,
    /// 有的段文件不知道里面是什么：全部留着。
    all: bool,
}

impl Needs {
    /// 还在盘上，或者说不准去掉了没有。
    pub fn present(&self, id: &SegmentId) -> bool {
        self.present.contains(id)
    }

    /// 要不要为 `target` 里的一条写下删除记录：它还在，或者现有的有一个写着由它合并来——合并抄的时候删掉
    /// 的，抄过去的那一条要靠它。
    pub fn wants(&self, target: &SegmentId) -> bool {
        self.all || self.present.contains(target) || self.merged.contains_key(target)
    }

    /// 段文件 `s` 里说到 `target` 的删除记录，`s` 没有了之后还要不要。只有 `s` 自己里面的靠它时不要：跟着
    /// `s` 一起没有；合并时断电、`s` 还在的话，它里面的这条也还在。
    pub fn keeps(&self, s: &Segment, target: &SegmentId) -> bool {
        let lists = self.merged.get(target).copied().unwrap_or(0);
        self.all
            || (*target != s.id && self.present.contains(target))
            || lists > u32::from(s.lists(target))
    }
}

impl From<&Entry> for Deleted {
    /// 一条删除记录。
    fn from(e: &Entry) -> Self {
        Self {
            id: e.id,
            target: e.target(),
            seq: e.seq,
        }
    }
}

impl Default for Index {
    fn default() -> Self {
        let random = crate::util::random16();
        Self {
            objects: HashMap::new(),
            segments: BTreeMap::new(),
            gone: Vec::new(),
            unreadable: Vec::new(),
            deleted: Vec::new(),
            unsure: HashSet::new(),
            next_slot: 0,
            next_number: 0,
            next_seq: u64::from_le_bytes(random[..8].try_into().unwrap()),
        }
    }
}

impl Index {
    /// 有它，而且在盘上。
    pub fn stored(&self, id: &ObjectId) -> bool {
        self.objects.contains_key(id) && !self.unsure.contains(id)
    }

    pub fn add_segment(&mut self, s: Segment) -> u32 {
        let slot = self.next_slot;
        self.next_slot += 1;
        self.segments.insert(slot, s);
        slot
    }

    /// 记下一个 object 在 `slot` 的 `e`；它的记录已经算进 [`Segment::objects`]。返回原来的地方。
    pub fn insert(&mut self, slot: u32, e: &Entry) -> Option<Place> {
        let place = Place::new(slot, e);
        let old = self.objects.insert(e.id, place);
        self.unsure.remove(&e.id);
        if let Some(old) = old {
            self.unlive(old);
            if old.seq() != place.seq() {
                // 是两次写下的（那一份说不准在不在盘上，又写了一份；或者来自别的拷贝）：以后删掉它时，原来
                // 的那一份不能又冒出来。
                let target = self.segments[&old.slot].id;
                self.deleted.push(Deleted {
                    id: e.id,
                    target,
                    seq: old.seq(),
                });
            }
        }
        if let Some(s) = self.segments.get_mut(&slot) {
            s.live += place.size();
        }
        old
    }

    fn unlive(&mut self, p: Place) {
        if let Some(s) = self.segments.get_mut(&p.slot) {
            s.live -= p.size();
        }
    }

    /// 从索引里去掉，记着要写一条删除记录。返回它原来所在的段文件；没有这个 object 时没有。
    pub fn delete(&mut self, id: ObjectId) -> Option<u32> {
        let p = self.objects.remove(&id)?;
        self.unsure.remove(&id);
        self.unlive(p);
        let target = self.segments[&p.slot].id;
        self.deleted.push(Deleted {
            id,
            target,
            seq: p.seq(),
        });
        Some(p.slot)
    }

    /// 哪些删除记录还要留着。
    pub fn needs(&self) -> Needs {
        let mut out = Needs {
            present: self.gone.iter().map(|g| g.id).collect(),
            merged: HashMap::new(),
            all: !self.unreadable.is_empty(),
        };
        let mut list = |from: &[SegmentId]| {
            for id in from {
                *out.merged.entry(*id).or_default() += 1;
            }
        };
        self.gone.iter().for_each(|g| list(&g.sources));
        for s in self.segments.values() {
            out.present.insert(s.id);
            match &s.sources {
                Some(from) => list(from),
                None => out.all = true,
            }
        }
        out
    }

    /// 设备有读不出来的地方：索引里没有的，不能说就是没有。返回一处的说明。
    pub fn doubt(&self) -> Option<String> {
        let whole = self.unreadable.iter().filter(|u| u.doubt);
        let mut whole = whole.map(|u| (&u.name, &u.why));
        let part = self.segments.values().filter(|s| s.doubt);
        let mut part = part.filter_map(|s| Some((&s.name, s.kept.as_ref()?)));
        let (name, why) = whole.next().or_else(|| part.next())?;
        Some(format!("段文件 {name} {why}"))
    }

    /// 合并一个段文件能腾出多少：删掉了的 object、没写完的尾巴、不用再留的删除记录、以前的目录。
    pub fn dead(&self, s: &Segment, needs: &Needs) -> u64 {
        if s.kept.is_some() {
            return 0;
        }
        if self.unused(s, needs) {
            return s.len;
        }
        let deletes = s.deletes.iter().filter(|(t, _)| !needs.keeps(s, t));
        let deletes: u64 = deletes.map(|(_, n)| u64::from(*n) * UNIT).sum();
        self.dead_content(s) + deletes + s.superseded()
    }

    /// 其中 object 的内容（删掉了的和没写完的）。
    pub fn dead_content(&self, s: &Segment) -> u64 {
        s.objects.saturating_sub(s.live)
    }

    /// 里面一个在用的、要留的都没有：整个删掉就行，不用抄。
    ///
    /// 合并来的，来源还在时不删：从它里面删掉的 object，来源里也有同样的一条，要靠它说明删除记录还不能丢。
    pub fn unused(&self, s: &Segment, needs: &Needs) -> bool {
        let source = |id: &SegmentId| needs.present.contains(id);
        !s.active
            && s.live == 0
            && s.kept.is_none()
            && !s.sources.iter().flatten().any(source)
            && !s.deletes.keys().any(|t| needs.keeps(s, t))
    }

    /// 有没有删掉了、还占着的 object，不算不能合并的段文件里的。
    pub fn holds_deleted(&self) -> bool {
        let content = |s: &Segment| s.kept.is_none() && self.dead_content(s) > 0;
        !self.gone.is_empty() || self.segments.values().any(content)
    }

    /// 用不着的一共多少，连同以前的目录之类的。
    pub fn reclaimable(&self) -> u64 {
        let needs = self.needs();
        let segments = self.segments.values().map(|s| self.dead(s, &needs));
        segments.sum::<u64>() + self.gone.iter().map(|g| g.len).sum::<u64>()
    }
}
