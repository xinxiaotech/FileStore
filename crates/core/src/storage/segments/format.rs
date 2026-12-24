//! 段文件里的字节：文件开头、记录的开头、目录记录。只在字节和值之间换，不碰文件。
//!
//! 数都是小端序。记录都从 [`UNIT`] 的倍数开始，后面用 0 补齐。

use super::super::{LocationId, ObjectId};
use crate::util::{hex, random16};

/// 记录从它的倍数开始；文件开头、记录的开头也各这么长。
pub const UNIT: u64 = 64;
const HEAD: usize = UNIT as usize;

pub const VERSION: u32 = 1;

/// 一个 object 最大多少字节：连同开头、目录放在一个文件里不到 4 GiB，FAT32 也放得下。
pub const MAX_OBJECT: u64 = (4 << 30) - (64 << 20);

const FILE_MAGIC: &[u8; 8] = b"FSsegmnt";
const RECORD_MAGIC: &[u8; 3] = b"FSr";

/// 段文件的编号。带随机数：一块盘的几份拷贝各自往下写，序号会一样。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SegmentId {
    pub number: u64,
    pub nonce: [u8; 8],
}

impl SegmentId {
    pub fn new(number: u64) -> Self {
        let random = random16();
        Self {
            number,
            nonce: random[..8].try_into().unwrap(),
        }
    }

    pub fn bytes(&self) -> [u8; 16] {
        let mut b = [0; 16];
        b[..8].copy_from_slice(&self.number.to_le_bytes());
        b[8..].copy_from_slice(&self.nonce);
        b
    }

    pub fn from_bytes(b: &[u8; 16]) -> Self {
        Self {
            number: u64::from_le_bytes(b[..8].try_into().unwrap()),
            nonce: b[8..].try_into().unwrap(),
        }
    }

    pub fn file_name(&self) -> String {
        format!("{:08}-{}.seg", self.number, hex(&self.nonce))
    }

    /// 从文件名读回来；不是 [`Self::file_name`] 起的名字时没有。
    pub fn parse(name: &str) -> Option<Self> {
        let (number, nonce) = name.strip_suffix(".seg")?.split_once('-')?;
        if nonce.len() != 16 || !nonce.is_ascii() {
            return None;
        }
        let byte = |i: usize| u8::from_str_radix(&nonce[i * 2..i * 2 + 2], 16).ok();
        let mut id = Self {
            number: number.parse().ok()?,
            nonce: [0; 8],
        };
        for (i, b) in id.nonce.iter_mut().enumerate() {
            *b = byte(i)?;
        }
        (id.file_name() == name).then_some(id)
    }
}

/// 占多少字节，补齐之后。
pub fn aligned(len: u64) -> u64 {
    len.next_multiple_of(UNIT)
}

pub fn sum16(data: &[u8]) -> [u8; 16] {
    blake3::hash(data).as_bytes()[..16].try_into().unwrap()
}

/// 段文件开头的 64 字节。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileHead {
    pub location: LocationId,
    pub id: SegmentId,
    /// 合并出来的：紧接着的一条记录是来源。
    pub merged: bool,
}

/// 读段文件开头的结果。
#[derive(Debug, PartialEq, Eq)]
pub enum FileHeadRead {
    Ok(FileHead),
    /// 比这个程序新的版本写的。
    Newer(u32),
    Bad,
}

impl FileHead {
    pub fn encode(&self) -> [u8; HEAD] {
        let mut b = [0; HEAD];
        b[..8].copy_from_slice(FILE_MAGIC);
        b[8..12].copy_from_slice(&VERSION.to_le_bytes());
        b[12..16].copy_from_slice(&u32::from(self.merged).to_le_bytes());
        b[16..32].copy_from_slice(&self.location.0);
        b[32..48].copy_from_slice(&self.id.bytes());
        let sum = sum16(&b[..48]);
        b[48..].copy_from_slice(&sum);
        b
    }

    pub fn decode(b: &[u8; HEAD]) -> FileHeadRead {
        // 标记、版本和校验和的地方各个版本都一样，才认得出更新的。
        if &b[..8] != FILE_MAGIC || b[48..] != sum16(&b[..48]) {
            return FileHeadRead::Bad;
        }
        let version = u32_at(b, 8);
        if version > VERSION {
            return FileHeadRead::Newer(version);
        }
        FileHeadRead::Ok(Self {
            location: LocationId(array(b, 16)),
            id: SegmentId::from_bytes(&array(b, 32)),
            merged: u32_at(b, 12) & 1 == 1,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Object = 1,
    /// 某一条 object 记录删掉了。
    Delete = 2,
    /// 这个段文件里全部 object 和删除记录的列表。
    Directory = 3,
    /// 这个段文件由哪几个合并来。
    Sources = 4,
    /// 写在目录记录后面，或者正常停下时单独写在末尾：最近的一条目录记录从哪里开始。
    End = 5,
}

/// [`Kind::End`] 的一项：正常停下时写的，以后还接着往这个文件里写。
const CONTINUES: u32 = 1;
/// [`Kind::End`] 的一项：目录记录紧挨在它前面。
const ADJACENT: u32 = 2;

/// 读出来的 [`Kind::End`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct End {
    /// 最近的一条目录记录从哪里开始；之后写的还没有列进目录。还没有写过目录时没有。
    pub directory: Option<u64>,
    /// 目录紧挨在前面：全部列在里面。
    pub adjacent: bool,
    pub continues: bool,
    /// 哪里之前的都落过盘。
    pub settled: u64,
}

impl Kind {
    fn from(n: u8) -> Option<Self> {
        [
            Self::Object,
            Self::Delete,
            Self::Directory,
            Self::Sources,
            Self::End,
        ]
        .into_iter()
        .find(|k| *k as u8 == n)
    }
}

/// 一条记录的开头。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordHead {
    pub kind: Kind,
    /// object id；[`Kind::End`] 的是段文件的编号，其余的是 0。
    pub id: [u8; 16],
    /// 后面的内容多少字节。[`Kind::End`] 没有内容，这里是 [`CONTINUES`]、[`ADJACENT`]。
    pub value: u32,
    /// 这一批从哪里开始，以 [`UNIT`] 计：写它的时候，这之前的都已经落盘。
    pub since: u32,
    /// 这条 object 记录的号，合并抄的时候不变；删除记录的是它删掉的那一条的号。
    ///
    /// 每次接入从一个随机数开始，写一个 object 加一：几份拷贝各自往下写的不会有一样的，所以 id 和号都对得上
    /// 就是同一次写下的。
    pub seq: u64,
    /// 内容的校验和。删除记录的是删掉的那条所在的段文件；[`Kind::End`] 的前 8 字节是目录记录从哪里开始。
    pub sum: [u8; 16],
}

impl RecordHead {
    /// 校验和连段文件的编号和这条的位置一起算：object 的内容里可能有别的、甚至这个存储位置的段文件，
    /// 从中间往后找时不能把里面的记录当真。
    fn check(segment: &SegmentId, at: u64, b: &[u8]) -> [u8; 12] {
        let mut h = blake3::Hasher::new();
        h.update(&segment.bytes());
        h.update(&at.to_le_bytes());
        h.update(b);
        h.finalize().as_bytes()[..12].try_into().unwrap()
    }

    pub fn encode(&self, segment: &SegmentId, at: u64) -> [u8; HEAD] {
        let mut b = [0; HEAD];
        b[..3].copy_from_slice(RECORD_MAGIC);
        b[3] = self.kind as u8;
        b[4..20].copy_from_slice(&self.id);
        b[20..24].copy_from_slice(&self.value.to_le_bytes());
        b[24..28].copy_from_slice(&self.since.to_le_bytes());
        b[28..36].copy_from_slice(&self.seq.to_le_bytes());
        b[36..52].copy_from_slice(&self.sum);
        let check = Self::check(segment, at, &b[..52]);
        b[52..].copy_from_slice(&check);
        b
    }

    /// `at`：这 64 字节在 `segment` 里的位置。不是在那里写下的一条完好的开头时没有。
    pub fn decode(segment: &SegmentId, at: u64, b: &[u8; HEAD]) -> Option<Self> {
        if &b[..3] != RECORD_MAGIC {
            return None;
        }
        let kind = Kind::from(b[3])?;
        (b[52..] == Self::check(segment, at, &b[..52])).then(|| Self {
            kind,
            id: array(b, 4),
            value: u32_at(b, 20),
            since: u32_at(b, 24),
            seq: u64_at(b, 28),
            sum: array(b, 36),
        })
    }

    pub fn end(segment: &SegmentId, e: &End) -> Self {
        let mut sum = [0; 16];
        sum[..8].copy_from_slice(&e.directory.unwrap_or(0).to_le_bytes());
        let flag = |on: bool, bit| if on { bit } else { 0 };
        Self {
            kind: Kind::End,
            id: segment.bytes(),
            value: flag(e.continues, CONTINUES) | flag(e.adjacent, ADJACENT),
            since: units(e.settled),
            seq: 0,
            sum,
        }
    }

    /// [`Self::end`] 写下的是什么；`self` 不是 [`Kind::End`] 时没有。
    pub fn as_end(&self) -> Option<End> {
        let directory = u64_at(&self.sum, 0);
        (self.kind == Kind::End).then(|| End {
            directory: Some(directory).filter(|d| *d != 0),
            adjacent: self.value & ADJACENT != 0,
            continues: self.value & CONTINUES != 0,
            settled: u64::from(self.since) * UNIT,
        })
    }

    /// 文件最后 64 字节。不必先知道段文件的编号，里面写着。
    pub fn decode_end(at: u64, b: &[u8; HEAD]) -> Option<(SegmentId, End)> {
        let id = SegmentId::from_bytes(&array(b, 4));
        Some((id, Self::decode(&id, at, b)?.as_end()?))
    }

    /// 后面的内容多长。
    pub fn content(&self) -> u64 {
        match self.kind {
            Kind::Delete | Kind::End => 0,
            Kind::Object | Kind::Directory | Kind::Sources => self.value.into(),
        }
    }

    /// 整条占多少，连同开头和补齐。
    pub fn size(&self) -> u64 {
        UNIT + aligned(self.content())
    }
}

/// 换成以 [`UNIT`] 计；段文件不到 4 GiB，放得下。
pub fn units(at: u64) -> u32 {
    debug_assert!(at.is_multiple_of(UNIT) && at / UNIT < 1 << KIND_SHIFT);
    (at / UNIT) as u32
}

/// 目录里位置和种类放在一个数里：高 4 位是种类。
const KIND_SHIFT: u32 = 28;

/// 目录里的一条：一个 object 或者一条删除记录，和它的开头写着的一样。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: ObjectId,
    /// 以 [`UNIT`] 计的位置。
    pub at: u32,
    /// 是删除记录。
    pub delete: bool,
    pub value: u32,
    pub seq: u64,
    pub sum: [u8; 16],
}

pub const ENTRY: usize = 48;

impl Entry {
    pub fn offset(&self) -> u64 {
        u64::from(self.at) * UNIT
    }

    pub fn size(&self) -> u64 {
        match self.delete {
            true => UNIT,
            false => UNIT + aligned(self.value.into()),
        }
    }

    /// 删除记录说的是哪个段文件里的那一条。
    pub fn target(&self) -> SegmentId {
        SegmentId::from_bytes(&self.sum)
    }

    pub fn head(&self, since: u32) -> RecordHead {
        RecordHead {
            kind: match self.delete {
                true => Kind::Delete,
                false => Kind::Object,
            },
            id: self.id.0,
            value: self.value,
            since,
            seq: self.seq,
            sum: self.sum,
        }
    }

    pub fn from_head(at: u64, h: &RecordHead) -> Option<Self> {
        let delete = match h.kind {
            Kind::Object => false,
            Kind::Delete => true,
            Kind::Directory | Kind::Sources | Kind::End => return None,
        };
        Some(Self {
            id: ObjectId(h.id),
            at: units(at),
            delete,
            value: h.value,
            seq: h.seq,
            sum: h.sum,
        })
    }
}

/// 目录记录的内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Directory {
    pub location: LocationId,
    pub segment: SegmentId,
    /// 没写完的尾巴从哪里到哪里；没有时两个一样。
    pub tail: (u64, u64),
    pub entries: Vec<Entry>,
}

const DIRECTORY_HEAD: usize = 64;

impl Directory {
    /// 有 `count` 条时，内容多少字节。
    pub fn len_of(count: usize) -> u64 {
        (DIRECTORY_HEAD + count * ENTRY) as u64
    }

    /// 整条目录记录，连同后面的 64 字节，一共占多少。
    pub fn size_of(count: usize) -> u64 {
        2 * UNIT + aligned(Self::len_of(count))
    }

    pub fn encode(
        location: LocationId,
        segment: SegmentId,
        tail: (u64, u64),
        entries: &[Entry],
    ) -> Vec<u8> {
        let mut b = Vec::with_capacity(Self::len_of(entries.len()) as usize);
        b.extend_from_slice(&location.0);
        b.extend_from_slice(&segment.bytes());
        b.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        b.extend_from_slice(&tail.0.to_le_bytes());
        b.extend_from_slice(&tail.1.to_le_bytes());
        b.resize(DIRECTORY_HEAD, 0);
        for e in entries {
            let kind = if e.delete { Kind::Delete } else { Kind::Object };
            b.extend_from_slice(&e.id.0);
            b.extend_from_slice(&(e.at | (kind as u32) << KIND_SHIFT).to_le_bytes());
            b.extend_from_slice(&e.value.to_le_bytes());
            b.extend_from_slice(&e.seq.to_le_bytes());
            b.extend_from_slice(&e.sum);
        }
        b
    }

    /// 内容的校验和已经对过。
    pub fn decode(b: &[u8]) -> Option<Self> {
        let (head, rest) = b.split_at_checked(DIRECTORY_HEAD)?;
        if rest.len() as u64 != u64_at(head, 32).saturating_mul(ENTRY as u64) {
            return None;
        }
        let entry = |b: &[u8; ENTRY]| {
            let at = u32_at(b, 16);
            Some(Entry {
                id: ObjectId(array(b, 0)),
                at: at & ((1 << KIND_SHIFT) - 1),
                delete: match Kind::from((at >> KIND_SHIFT) as u8)? {
                    Kind::Object => false,
                    Kind::Delete => true,
                    _ => return None,
                },
                value: u32_at(b, 20),
                seq: u64_at(b, 24),
                sum: array(b, 32),
            })
        };
        Some(Self {
            location: LocationId(array(head, 0)),
            segment: SegmentId::from_bytes(&array(head, 16)),
            tail: (u64_at(head, 40), u64_at(head, 48)),
            entries: rest
                .as_chunks::<ENTRY>()
                .0
                .iter()
                .map(entry)
                .collect::<Option<_>>()?,
        })
    }
}

/// 合并来源记录的内容：由哪几个段文件合并来。
pub fn encode_sources(sources: &[SegmentId]) -> Vec<u8> {
    sources.iter().flat_map(SegmentId::bytes).collect()
}

pub fn decode_sources(b: &[u8]) -> Vec<SegmentId> {
    let ids = b.as_chunks::<16>().0.iter();
    ids.map(SegmentId::from_bytes).collect()
}

fn array<const N: usize>(b: &[u8], at: usize) -> [u8; N] {
    b[at..at + N].try_into().unwrap()
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(array(b, at))
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(array(b, at))
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: SegmentId = SegmentId {
        number: 7,
        nonce: *b"nonce678",
    };

    fn head() -> RecordHead {
        RecordHead {
            kind: Kind::Object,
            id: [3; 16],
            value: 100,
            since: 2,
            seq: 1 << 40,
            sum: [9; 16],
        }
    }

    #[test]
    fn a_name_is_read_back_and_other_names_are_not_ours() {
        assert_eq!(SegmentId::parse(&S.file_name()), Some(S));
        let big = SegmentId {
            number: 123_456_789_012,
            ..S
        };
        assert_eq!(SegmentId::parse(&big.file_name()), Some(big));
        for other in [
            "spare",
            "7-6e6f6e6365363738.seg",
            "00000007-6E6F6E6365363738.seg",
            "00000007-6e6f6e6365363738 (1).seg",
            "+0000007-6e6f6e6365363738.seg",
        ] {
            assert_eq!(SegmentId::parse(other), None, "{other}");
        }
    }

    /// 同样的字节放在别的文件里、别的位置上都不算数；改了哪一位都认得出。
    #[test]
    fn a_record_counts_only_where_it_was_written_and_unchanged() {
        let b = head().encode(&S, 640);
        assert_eq!(RecordHead::decode(&S, 640, &b), Some(head()));
        assert_eq!(RecordHead::decode(&S, 704, &b), None);
        let other = SegmentId {
            nonce: *b"nonce679",
            ..S
        };
        assert_eq!(RecordHead::decode(&other, 640, &b), None);
        for bit in 0..512 {
            let mut c = b;
            c[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(RecordHead::decode(&S, 640, &c), None, "第 {bit} 位");
        }
    }

    #[test]
    fn a_file_head_tells_a_newer_version_from_damage() {
        let h = FileHead {
            location: LocationId([1; 16]),
            id: S,
            merged: true,
        };
        let b = h.encode();
        assert_eq!(FileHead::decode(&b), FileHeadRead::Ok(h));
        for bit in 0..512 {
            let mut c = b;
            c[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(FileHead::decode(&c), FileHeadRead::Bad, "第 {bit} 位");
        }
        let mut c = b;
        c[8] = 2;
        let sum = sum16(&c[..48]);
        c[48..].copy_from_slice(&sum);
        assert_eq!(FileHead::decode(&c), FileHeadRead::Newer(2));
    }

    #[test]
    fn a_directory_and_its_end_are_read_back() {
        let e = Entry::from_head(640, &head()).unwrap();
        let d = Entry {
            delete: true,
            at: 40,
            sum: S.bytes(),
            ..e
        };
        assert_eq!((e.offset(), e.size(), d.size()), (640, 192, 64));
        assert_eq!(d.target(), S);
        let location = LocationId([1; 16]);
        let b = Directory::encode(location, S, (64, 128), &[e, d]);
        assert_eq!(b.len() as u64, Directory::len_of(2));
        let back = Directory::decode(&b).unwrap();
        assert_eq!(back.entries, [e, d]);
        assert!(back.segment == S && back.tail == (64, 128));
        assert_eq!(Directory::decode(&b[..b.len() - 1]), None);

        for (directory, adjacent, continues) in [(Some(4096), true, false), (None, false, true)] {
            let end = End {
                directory,
                adjacent,
                continues,
                settled: 640,
            };
            let b = RecordHead::end(&S, &end).encode(&S, 8192);
            assert_eq!(RecordHead::decode_end(8192, &b), Some((S, end)));
            assert_eq!(RecordHead::decode_end(8256, &b), None);
        }
        let other = SegmentId { number: 8, ..S };
        assert_eq!(decode_sources(&encode_sources(&[S, other])), [S, other]);
    }
}
