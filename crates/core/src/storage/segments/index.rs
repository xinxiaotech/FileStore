//! 索引和各段文件的账：哪个 object 在哪里，每个段文件里多少在用、多少用不着，哪些删除记录还要留着。
//! 只在内存里，不碰文件。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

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
    /// 在用的几个。
    pub live_objects: u64,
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
    /// 接入时有认不出来的地方：里面可能还有别的 object 记录。
    pub unknown: bool,
    pub held: Held,
}

/// 一个段文件里可能有哪些 object 记录是删掉了的。宁可多算，不能少算。
#[derive(Clone, Debug, Default)]
pub struct Held {
    /// 说到它里面某一条的删除记录，写的是哪几个段文件（[`Deleted::target`]）。
    pub targets: BTreeSet<SegmentId>,
    /// 可能有同一条 object 记录的段文件（合并的来源和结果）是一族，这个数相同。由 [`Index::add_segment`] 和
    /// [`Index::join`] 定。
    family: u32,
}

impl Segment {
    pub fn path(&self) -> String {
        path(&self.name)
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
    pub held: Held,
    /// 从什么时候起一直被占着、去不掉。
    pub busy: Option<Instant>,
}

impl From<Segment> for Gone {
    fn from(s: Segment) -> Self {
        Self {
            id: s.id,
            name: s.name,
            len: s.len,
            held: s.held,
            busy: None,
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

/// 等着写下的一条删除记录。
///
/// 只有 [`Index::delete`] 造得出新的；另外只能从盘上已有的一条来（再写一遍）。接入、合并、写入都不能自己
/// 决定删掉哪一条：别处又有一份的，只记在 [`Index::others`] 里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deleted {
    pub id: ObjectId,
    /// 删掉的那条在哪个段文件里，或者在和它一族的哪一个里。只用来决定删除记录什么时候可以丢。
    pub target: SegmentId,
    pub seq: u64,
    _by_delete: (),
}

/// 一个 object 没有在用的另一条记录：两次写下的（说不准在不在盘上的又写了一份，报了错的又写了一次），或者来自
/// 别的拷贝。
#[derive(Clone, Copy, Debug)]
pub struct Other {
    /// 在哪个段文件里，或者在和它一族的哪一个里。
    target: SegmentId,
    seq: u64,
}

pub struct Index {
    pub objects: HashMap<ObjectId, Place>,
    /// 按记进来的先后编号，编号不重用。
    pub segments: BTreeMap<u32, Segment>,
    pub gone: Vec<Gone>,
    pub unreadable: Vec<Unreadable>,
    pub deleted: Vec<Deleted>,
    /// 还有别的记录的那些 object（很少）：删除时一起说到。在用的一条也没有的也可能在这里。
    pub others: HashMap<ObjectId, Vec<Other>>,
    /// 读得出来，但是接入时落盘失败、说不准在不在盘上的：不能对再写它的说“已存在”。
    pub unsure: HashSet<ObjectId>,
    pub next_slot: u32,
    pub next_number: u64,
    pub next_seq: u64,
    /// 这次接入从这个记录号开始写。
    first_seq: u64,
}

/// 哪些删除记录还要留着：还可能在盘上的段文件里，有它说的那条 object 记录的。
pub struct Needs {
    present: HashSet<SegmentId>,
    /// 写着它的删除记录说到的 object 记录，还可能在盘上的几个段文件里有。
    holders: HashMap<SegmentId, u32>,
    /// 有的段文件不知道里面是什么：全部留着。
    all: bool,
    /// 这几族里有不能丢的另一条，见 [`Index::uncertain`]。
    held_back: HashSet<u32>,
}

impl Needs {
    /// 里面有同一个 object 的另一条，而在用的那条可能是删掉了的：弄清楚之前不合并，也不删。
    pub fn holds_back(&self, s: &Segment) -> bool {
        self.held_back.contains(&s.held.family)
    }

    /// 还在盘上，或者说不准去掉了没有。
    pub fn present(&self, id: &SegmentId) -> bool {
        self.present.contains(id)
    }

    /// 要不要写下写着 `target` 的删除记录。
    pub fn wants(&self, target: &SegmentId) -> bool {
        self.all || self.holders.contains_key(target)
    }

    /// 段文件 `s` 里写着 `target` 的删除记录，`s` 没有了之后还要不要：别的段文件里还可能有它说的那条。只有
    /// `s` 自己里面有时不要：两条在同一个文件里，要么都在、要么都不在。
    pub fn keeps(&self, s: &Segment, target: &SegmentId) -> bool {
        let holders = self.holders.get(target).copied().unwrap_or(0);
        self.all || holders > u32::from(s.held.targets.contains(target))
    }
}

impl From<&Entry> for Deleted {
    /// 盘上已有的一条删除记录。
    fn from(e: &Entry) -> Self {
        Self {
            id: e.id,
            target: e.target(),
            seq: e.seq,
            _by_delete: (),
        }
    }
}

impl Default for Index {
    fn default() -> Self {
        let random = crate::util::random16();
        let first_seq = u64::from_le_bytes(random[..8].try_into().unwrap());
        Self {
            objects: HashMap::new(),
            segments: BTreeMap::new(),
            gone: Vec::new(),
            unreadable: Vec::new(),
            deleted: Vec::new(),
            others: HashMap::new(),
            unsure: HashSet::new(),
            next_slot: 0,
            next_number: 0,
            next_seq: first_seq,
            first_seq,
        }
    }
}

impl Index {
    /// 有的地方读不出来、认不出来：那里可能有删除记录，所以**接入时看到的 object 记录都可能是删掉了的**，什么
    /// 也不能指望它们还在。这次接入之后写下的不会：说到它们的删除记录都在索引里。
    pub fn uncertain(&self) -> bool {
        !self.unreadable.is_empty() || self.segments.values().any(|s| s.unknown)
    }

    /// 有它，在盘上，而且以后接入时也一定还在。
    pub fn stored(&self, id: &ObjectId) -> bool {
        let Some(p) = self.objects.get(id) else {
            return false;
        };
        let written = self.next_seq.wrapping_sub(self.first_seq);
        let ours = p.seq().wrapping_sub(self.first_seq) < written;
        !self.unsure.contains(id) && (ours || !self.uncertain())
    }

    pub fn add_segment(&mut self, mut s: Segment) -> u32 {
        let slot = self.next_slot;
        self.next_slot += 1;
        s.held.family = slot;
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
            match old.seq() == place.seq() {
                true => self.join(old.slot, slot),
                false => self.remember(e.id, old.slot, old.seq()),
            }
        }
        if !self.others.is_empty() {
            self.same_as_known(slot, e.id, e.seq);
        }
        if let Some(s) = self.segments.get_mut(&slot) {
            s.live += place.size();
            s.live_objects += 1;
        }
        old
    }

    /// `slot` 里的 `e` 没有在用（在用的是别的一份，或者它没有写成）：记着，删除时一起说到。
    pub fn skip(&mut self, slot: u32, e: &Entry) {
        match self.objects.get(&e.id) {
            Some(p) if p.seq() == e.seq => self.join(p.slot, slot),
            _ => self.remember(e.id, slot, e.seq),
        }
    }

    fn remember(&mut self, id: ObjectId, slot: u32, seq: u64) {
        self.same_as_known(slot, id, seq);
        let target = self.segments[&slot].id;
        self.others
            .entry(id)
            .or_default()
            .push(Other { target, seq });
    }

    /// `slot` 里也有 [`Self::others`] 记着的这一条：是一族，不再单独记着。
    fn same_as_known(&mut self, slot: u32, id: ObjectId, seq: u64) {
        let Some(list) = self.others.get_mut(&id) else {
            return;
        };
        let same: Vec<_> = list.extract_if(.., |o| o.seq == seq).collect();
        if list.is_empty() {
            self.others.remove(&id);
        }
        for o in same {
            if let Some(f) = self.family_of(&o.target) {
                self.join_family(f, slot);
            }
        }
    }

    fn family_of(&self, id: &SegmentId) -> Option<u32> {
        let segments = self.segments.values().map(|s| (&s.id, &s.held));
        let mut all = segments.chain(self.gone.iter().map(|g| (&g.id, &g.held)));
        Some(all.find(|(i, _)| *i == id)?.1.family)
    }

    fn all_held(&mut self) -> impl Iterator<Item = &mut Held> {
        let segments = self.segments.values_mut().map(|s| &mut s.held);
        segments.chain(self.gone.iter_mut().map(|g| &mut g.held))
    }

    /// 这两个里可能有同一条 object 记录。
    pub fn join(&mut self, a: u32, b: u32) {
        self.join_family(self.segments[&a].held.family, b);
    }

    fn join_family(&mut self, family: u32, slot: u32) {
        let old = self.segments[&slot].held.family;
        if old != family {
            for h in self.all_held().filter(|h| h.family == old) {
                h.family = family;
            }
        }
    }

    /// 要写一条删除记录。`target` 和它一族里的，都可能有这一条。
    fn record(&mut self, id: ObjectId, target: SegmentId, seq: u64) {
        if let Some(family) = self.family_of(&target) {
            for h in self.all_held().filter(|h| h.family == family) {
                h.targets.insert(target);
            }
        }
        self.deleted.push(Deleted {
            id,
            target,
            seq,
            _by_delete: (),
        });
    }

    /// 等着写的删除记录里，去掉不用写的：说的那条哪里都没有了。
    ///
    /// 最后一道防线：说的是在用的那一条的，不管怎么来的，都不写。[`Self::delete`] 先把它从索引里去掉，再写
    /// 的是另一个记录号，所以对的从不这样。
    pub fn drop_unneeded_deletes(&mut self) {
        if self.deleted.is_empty() {
            return;
        }
        let needs = self.needs();
        let objects = &self.objects;
        let in_use = |d: &Deleted| objects.get(&d.id).is_some_and(|p| p.seq() == d.seq);
        self.deleted
            .retain(|d| needs.wants(&d.target) && !in_use(d));
    }

    /// 这几个删掉了，名字也从盘上去掉了。
    pub fn forget(&mut self, removed: &HashSet<SegmentId>) {
        let gone = self.gone.extract_if(.., |g| removed.contains(&g.id));
        let families: HashMap<_, _> = gone.map(|g| (g.id, g.held.family)).collect();
        if self.others.is_empty() {
            return;
        }
        // 只在它们里面的那些另一条，跟着没有了；一族的还有时，改说那一个。
        let segments = self.segments.values().map(|s| (s.held.family, s.id));
        let left: HashMap<u32, SegmentId> = segments
            .chain(self.gone.iter().map(|g| (g.held.family, g.id)))
            .collect();
        self.others.retain(|_, list| {
            list.retain_mut(|o| match families.get(&o.target) {
                None => true,
                Some(family) => match left.get(family) {
                    Some(id) => {
                        o.target = *id;
                        true
                    }
                    None => false,
                },
            });
            !list.is_empty()
        });
    }

    fn unlive(&mut self, p: Place) {
        if let Some(s) = self.segments.get_mut(&p.slot) {
            s.live -= p.size();
            s.live_objects -= 1;
        }
    }

    /// 从索引里去掉，记着要写的删除记录：知道的每一条都要，不然没有说到的以后又冒出来。返回它原来所在的
    /// 段文件；没有这个 object 时没有，这时别的那些照样说到。
    pub fn delete(&mut self, id: ObjectId) -> Option<u32> {
        for o in self.others.remove(&id).unwrap_or_default() {
            self.record(id, o.target, o.seq);
        }
        let p = self.objects.remove(&id)?;
        self.unsure.remove(&id);
        self.unlive(p);
        self.record(id, self.segments[&p.slot].id, p.seq());
        Some(p.slot)
    }

    /// 有它的记录，在用的或者不在用的。
    pub fn knows(&self, id: &ObjectId) -> bool {
        self.objects.contains_key(id) || self.others.contains_key(id)
    }

    /// 哪些删除记录还要留着。
    pub fn needs(&self) -> Needs {
        let mut out = Needs {
            present: self.gone.iter().map(|g| g.id).collect(),
            holders: HashMap::new(),
            all: self.uncertain(),
            held_back: HashSet::new(),
        };
        if out.all && !self.others.is_empty() {
            let segments = self.segments.values().map(|s| (s.id, s.held.family));
            let families: HashMap<_, _> = segments
                .chain(self.gone.iter().map(|g| (g.id, g.held.family)))
                .collect();
            let others = self.others.values().flatten();
            let families = others.filter_map(|o| families.get(&o.target));
            out.held_back = families.copied().collect();
        }
        out.present.extend(self.segments.values().map(|s| s.id));
        let segments = self.segments.values().map(|s| &s.held);
        for held in segments.chain(self.gone.iter().map(|g| &g.held)) {
            for target in &held.targets {
                *out.holders.entry(*target).or_default() += 1;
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

    /// [`Self::uncertain`] 时，一处的说明。
    pub fn cause(&self) -> Option<String> {
        let unknown = self.segments.values().filter(|s| s.unknown);
        let mut unknown = unknown.filter_map(|s| Some((&s.name, s.kept.as_ref()?)));
        let whole = self.unreadable.first().map(|u| (&u.name, &u.why));
        let (name, why) = whole.or_else(|| unknown.next())?;
        Some(format!("段文件 {name} {why}"))
    }

    /// 有读不出来、认不出来的地方的几个。
    pub fn damaged(&self) -> usize {
        let part = self.segments.values().filter(|s| s.kept.is_some());
        self.unreadable.len() + part.count()
    }

    /// 合并一个段文件能腾出多少：删掉了的 object、没写完的尾巴、不用再留的删除记录、以前的目录。
    pub fn dead(&self, s: &Segment, needs: &Needs) -> u64 {
        if s.kept.is_some() || needs.holds_back(s) {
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
    pub fn unused(&self, s: &Segment, needs: &Needs) -> bool {
        !s.active
            && s.live == 0
            && s.kept.is_none()
            && !needs.holds_back(s)
            && !s.deletes.keys().any(|t| needs.keeps(s, t))
    }

    /// 有没有删掉了、还占着的 object，不算不能合并的段文件里的。
    pub fn holds_deleted(&self) -> bool {
        let needs = self.needs();
        let content =
            |s: &Segment| s.kept.is_none() && !needs.holds_back(s) && self.dead_content(s) > 0;
        !self.gone.is_empty() || self.segments.values().any(content)
    }

    /// 用不着的一共多少，连同以前的目录之类的。
    pub fn reclaimable(&self) -> u64 {
        let needs = self.needs();
        let segments = self.segments.values().map(|s| self.dead(s, &needs));
        segments.sum::<u64>() + self.gone.iter().map(|g| g.len).sum::<u64>()
    }
}
