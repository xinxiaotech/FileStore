//! 命名层的参照模型：一棵内存目录树。随机生成目录树操作，同时作用于真实的命名层和模型，
//! 比较每一步的结果（包括错误）和之后的整棵树。

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use proptest::prelude::*;

use crate::clock::{ManualClock, Timestamp};
use crate::data::{DataLayer, Options};
use crate::meta::Meta;
use crate::naming::{Ctx, Entry, Fs, FsError, Ino, Kind, ROOT, RenameFlags};
use crate::storage::memory::MemoryStore;
use crate::storage::{LocationId, ObjectStore};

struct World {
    meta: Arc<Meta>,
    store: Arc<MemoryStore>,
    clock: ManualClock,
    fs: Fs,
}

impl World {
    fn new() -> Self {
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.init(16, 0).unwrap();
        super::record_locations(&meta, [(LocationId([1; 16]), "l")]);
        let (store, _control) = MemoryStore::standalone(None);
        let store = Arc::new(store);
        let clock = ManualClock::new(Timestamp(1_000_000));
        let fs = Self::open(&meta, &store, &clock);
        World {
            meta,
            store,
            clock,
            fs,
        }
    }

    fn open(meta: &Arc<Meta>, store: &Arc<MemoryStore>, clock: &ManualClock) -> Fs {
        let stores: Vec<(LocationId, Arc<dyn ObjectStore>)> =
            vec![(LocationId([1; 16]), store.clone() as Arc<dyn ObjectStore>)];
        let options = Options {
            max_object_size: 6,
            max_dirty_per_blob: u64::MAX,
            max_dirty_total: u64::MAX,
            ..Options::default()
        };
        let data = Arc::new(
            DataLayer::new(meta.clone(), stores, Arc::new(clock.clone()), options).unwrap(),
        );
        Fs::new(meta.clone(), data, Arc::new(clock.clone())).unwrap()
    }

    /// 丢掉所有内存状态（打开的句柄、没刷出的数据）重新打开。
    fn restart(&mut self) {
        self.fs = Self::open(&self.meta, &self.store, &self.clock);
    }
}

#[derive(Clone, Debug)]
enum MNode {
    File { content: Vec<u8>, durable: Vec<u8> },
    Dir { children: BTreeMap<String, Ino> },
    Symlink(String),
}

/// 模型：inode 编号用真实命名层返回的编号。
#[derive(Default)]
struct Model {
    nodes: HashMap<Ino, MNode>,
    parent: HashMap<Ino, Ino>,
    open: HashMap<Ino, usize>,
    /// 各 inode 的文件标签：键 → 值。
    tags: HashMap<Ino, BTreeMap<String, String>>,
}

impl Model {
    fn new() -> Self {
        let mut m = Model::default();
        m.nodes.insert(
            ROOT,
            MNode::Dir {
                children: BTreeMap::new(),
            },
        );
        m.parent.insert(ROOT, ROOT);
        m
    }

    fn children(&self, d: Ino) -> &BTreeMap<String, Ino> {
        match &self.nodes[&d] {
            MNode::Dir { children } => children,
            _ => panic!("not a dir"),
        }
    }

    fn children_mut(&mut self, d: Ino) -> &mut BTreeMap<String, Ino> {
        match self.nodes.get_mut(&d).unwrap() {
            MNode::Dir { children } => children,
            _ => panic!("not a dir"),
        }
    }

    fn is_dir(&self, i: Ino) -> bool {
        matches!(self.nodes.get(&i), Some(MNode::Dir { .. }))
    }

    fn links(&self, i: Ino) -> u32 {
        if self.is_dir(i) {
            2 + self
                .children(i)
                .values()
                .filter(|c| self.is_dir(**c))
                .count() as u32
        } else {
            self.nodes
                .values()
                .filter_map(|n| match n {
                    MNode::Dir { children } => {
                        Some(children.values().filter(|c| **c == i).count() as u32)
                    }
                    _ => None,
                })
                .sum()
        }
    }

    /// 没有名字、也没有句柄的 inode 消失。
    fn collect(&mut self) {
        loop {
            let dead: Vec<Ino> = self
                .nodes
                .keys()
                .copied()
                .filter(|i| *i != ROOT && self.links(*i) == if self.is_dir(*i) { 2 } else { 0 })
                .filter(|i| !self.open.contains_key(i))
                // 目录的“没有名字”要看它是否还挂在某个目录下
                .filter(|i| !self.is_dir(*i) || !self.attached(*i))
                .collect();
            if dead.is_empty() {
                return;
            }
            for i in dead {
                self.nodes.remove(&i);
                self.parent.remove(&i);
                self.tags.remove(&i);
            }
        }
    }

    fn attached(&self, i: Ino) -> bool {
        self.nodes
            .values()
            .any(|n| matches!(n, MNode::Dir { children } if children.values().any(|c| *c == i)))
    }

    fn within(&self, mut node: Ino, ancestor: Ino) -> bool {
        loop {
            if node == ancestor {
                return true;
            }
            if node == ROOT {
                return false;
            }
            node = self.parent[&node];
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Mkdir {
        dir: usize,
        name: u8,
    },
    Create {
        dir: usize,
        name: u8,
    },
    Symlink {
        dir: usize,
        name: u8,
    },
    Link {
        node: usize,
        dir: usize,
        name: u8,
    },
    Unlink {
        dir: usize,
        name: u8,
    },
    Rmdir {
        dir: usize,
        name: u8,
    },
    Rename {
        sd: usize,
        sn: u8,
        dd: usize,
        dn: u8,
        no_replace: bool,
        exchange: bool,
    },
    Write {
        node: usize,
        off: u64,
        data: Vec<u8>,
    },
    Truncate {
        node: usize,
        len: u64,
    },
    Flush {
        node: usize,
    },
    Open {
        node: usize,
    },
    Close {
        node: usize,
    },
    /// 给任意一个 inode 打标签（`value` 为 `None` 时去掉这个键）。
    Tag {
        node: usize,
        key: u8,
        value: Option<u8>,
    },
    Restart,
}

fn arb_op() -> impl Strategy<Value = Op> {
    let d = 0usize..6;
    let n = 0u8..4;
    prop_oneof![
        3 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Mkdir { dir, name }),
        4 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Create { dir, name }),
        1 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Symlink { dir, name }),
        2 => (0usize..12, d.clone(), n.clone()).prop_map(|(node, dir, name)| Op::Link { node, dir, name }),
        3 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Unlink { dir, name }),
        2 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Rmdir { dir, name }),
        5 => (d.clone(), n.clone(), d.clone(), n.clone(), any::<bool>(), prop::bool::weighted(0.15))
            .prop_map(|(sd, sn, dd, dn, no_replace, exchange)| Op::Rename { sd, sn, dd, dn, no_replace: no_replace && !exchange, exchange }),
        4 => (0usize..12, 0u64..40, prop::collection::vec(any::<u8>(), 1..12))
            .prop_map(|(node, off, data)| Op::Write { node, off, data }),
        1 => (0usize..12, 0u64..50).prop_map(|(node, len)| Op::Truncate { node, len }),
        2 => (0usize..12).prop_map(|node| Op::Flush { node }),
        2 => (0usize..12).prop_map(|node| Op::Open { node }),
        2 => (0usize..12).prop_map(|node| Op::Close { node }),
        3 => (0usize..12, 0u8..3, prop::option::of(0u8..3)).prop_map(|(node, key, value)| Op::Tag { node, key, value }),
        1 => Just(Op::Restart),
    ]
}

fn name(n: u8) -> String {
    ["a", "b", "c", "d"][n as usize % 4].to_string()
}

fn sorted(m: &Model, pick: impl Fn(&MNode) -> bool) -> Vec<Ino> {
    let mut v: Vec<Ino> = m
        .nodes
        .iter()
        .filter(|(_, n)| pick(n))
        .map(|(i, _)| *i)
        .collect();
    v.sort();
    v
}

fn run(ops: &[Op]) -> Result<(), String> {
    let mut w = World::new();
    let mut m = Model::new();
    let root = Ctx::root();
    for (step, op) in ops.iter().enumerate() {
        let dirs = sorted(&m, |n| matches!(n, MNode::Dir { .. }));
        let files = sorted(&m, |n| matches!(n, MNode::File { .. }));
        let all = sorted(&m, |_| true);
        let dir = |i: usize| dirs[i % dirs.len()];
        let mismatch = |what: &str, got: String, want: String| {
            Err(format!(
                "第 {step} 步 {op:?} {what}：实际 {got}，模型 {want}"
            ))
        };
        match op {
            Op::Mkdir { dir: d, name: n }
            | Op::Create { dir: d, name: n }
            | Op::Symlink { dir: d, name: n } => {
                let (d, n) = (dir(*d), name(*n));
                let exists = m.children(d).contains_key(&n);
                let r = match op {
                    Op::Mkdir { .. } => w.fs.mkdir(&root, d, &n, 0o755, 0o022),
                    Op::Create { .. } => w.fs.create(&root, d, &n, 0o644, 0o022),
                    _ => w.fs.symlink(&root, d, &n, "target"),
                };
                match (r, exists) {
                    (Ok(_), true) => return mismatch("结果", "成功".into(), "已存在".into()),
                    (Err(FsError::Exists), true) => {}
                    (Err(e), _) => {
                        return mismatch("结果", format!("{e:?}"), format!("exists={exists}"));
                    }
                    (Ok(a), false) => {
                        let node = match op {
                            Op::Mkdir { .. } => {
                                m.parent.insert(a.ino, d);
                                MNode::Dir {
                                    children: BTreeMap::new(),
                                }
                            }
                            Op::Create { .. } => MNode::File {
                                content: vec![],
                                durable: vec![],
                            },
                            _ => MNode::Symlink("target".into()),
                        };
                        m.nodes.insert(a.ino, node);
                        m.children_mut(d).insert(n, a.ino);
                    }
                }
            }
            Op::Link {
                node,
                dir: d,
                name: n,
            } => {
                let (target, d, n) = (all[node % all.len()], dir(*d), name(*n));
                let r = w.fs.link(&root, target, d, &n);
                let want = if m.is_dir(target) {
                    Err(FsError::Perm)
                } else if m.links(target) == 0 {
                    // 只靠打开的句柄活着的孤儿不能复活。
                    Err(FsError::NotFound)
                } else if m.children(d).contains_key(&n) {
                    Err(FsError::Exists)
                } else {
                    Ok(())
                };
                if r.as_ref().err() != want.as_ref().err() {
                    return mismatch("结果", format!("{r:?}"), format!("{want:?}"));
                }
                if r.is_ok() {
                    m.children_mut(d).insert(n, target);
                }
            }
            Op::Unlink { dir: d, name: n } | Op::Rmdir { dir: d, name: n } => {
                let (d, n) = (dir(*d), name(*n));
                let is_unlink = matches!(op, Op::Unlink { .. });
                let r = if is_unlink {
                    w.fs.unlink(&root, d, &n)
                } else {
                    w.fs.rmdir(&root, d, &n)
                };
                let want = match m.children(d).get(&n) {
                    None => Err(FsError::NotFound),
                    Some(c) if is_unlink && m.is_dir(*c) => Err(FsError::IsDir),
                    Some(c) if !is_unlink && !m.is_dir(*c) => Err(FsError::NotDir),
                    Some(c) if !is_unlink && !m.children(*c).is_empty() => Err(FsError::NotEmpty),
                    Some(_) => Ok(()),
                };
                if r != want {
                    return mismatch("结果", format!("{r:?}"), format!("{want:?}"));
                }
                if r.is_ok() {
                    m.children_mut(d).remove(&n);
                }
            }
            Op::Rename {
                sd,
                sn,
                dd,
                dn,
                no_replace,
                exchange,
            } => {
                let (sd, sn, dd, dn) = (dir(*sd), name(*sn), dir(*dd), name(*dn));
                let flags = RenameFlags {
                    no_replace: *no_replace,
                    exchange: *exchange,
                };
                // 覆盖已存在的目标之前，源文件的数据先被刷出（不论之后改名是否成功）。
                if !flags.exchange && !flags.no_replace {
                    let src = m.children(sd).get(&sn).copied();
                    if let (Some(src), true) = (src, m.children(dd).contains_key(&dn))
                        && let Some(MNode::File { content, durable }) = m.nodes.get_mut(&src)
                    {
                        *durable = content.clone();
                    }
                }
                let r = w.fs.rename(&root, sd, &sn, dd, &dn, flags);
                let want = model_rename(&mut m, sd, &sn, dd, &dn, flags);
                if r != want {
                    return mismatch("结果", format!("{r:?}"), format!("{want:?}"));
                }
            }
            Op::Write { node, off, data } => {
                if files.is_empty() {
                    continue;
                }
                let f = files[node % files.len()];
                w.fs.write(&root, f, *off, data)
                    .map_err(|e| format!("第 {step} 步 write {e:?}"))?;
                if let MNode::File { content, .. } = m.nodes.get_mut(&f).unwrap() {
                    let end = *off as usize + data.len();
                    if content.len() < end {
                        content.resize(end, 0);
                    }
                    content[*off as usize..end].copy_from_slice(data);
                }
            }
            Op::Truncate { node, len } => {
                if files.is_empty() {
                    continue;
                }
                let f = files[node % files.len()];
                let set = crate::naming::SetAttr {
                    size: Some(*len),
                    ..Default::default()
                };
                w.fs.setattr(&root, f, &set)
                    .map_err(|e| format!("第 {step} 步 truncate {e:?}"))?;
                if let MNode::File { content, durable } = m.nodes.get_mut(&f).unwrap() {
                    content.resize(*len as usize, 0);
                    // 持久的内容也被截断（或补零），但不包含还没刷出的写入。
                    durable.resize(*len as usize, 0);
                }
            }
            Op::Flush { node } => {
                if files.is_empty() {
                    continue;
                }
                let f = files[node % files.len()];
                w.fs.flush(f)
                    .map_err(|e| format!("第 {step} 步 flush {e:?}"))?;
                if let MNode::File { content, durable } = m.nodes.get_mut(&f).unwrap() {
                    *durable = content.clone();
                }
            }
            Op::Open { node } => {
                if files.is_empty() {
                    continue;
                }
                let f = files[node % files.len()];
                w.fs.open(&root, f, true, true)
                    .map_err(|e| format!("第 {step} 步 open {e:?}"))?;
                *m.open.entry(f).or_default() += 1;
            }
            Op::Close { node } => {
                let opened = sorted_open(&m);
                if opened.is_empty() {
                    continue;
                }
                let f = opened[node % opened.len()];
                w.fs.close(f)
                    .map_err(|e| format!("第 {step} 步 close {e:?}"))?;
                let c = m.open.get_mut(&f).unwrap();
                *c -= 1;
                if *c == 0 {
                    m.open.remove(&f);
                }
                m.collect();
            }
            Op::Tag { node, key, value } => {
                let i = all[node % all.len()];
                let key = ["类型", "重要度", "k"][*key as usize % 3].to_string();
                let origin = crate::naming::TagOrigin::new(crate::naming::Entry::Cli);
                let had = m.tags.get(&i).is_some_and(|t| t.contains_key(&key));
                match value {
                    Some(v) => {
                        let v = ["", "高", "x"][*v as usize % 3].to_string();
                        w.fs.set_tag(&root, i, &key, &v, crate::naming::XattrFlag::Any, &origin)
                            .map_err(|e| format!("第 {step} 步 set_tag {e:?}"))?;
                        m.tags.entry(i).or_default().insert(key, v);
                    }
                    None => {
                        let r = w.fs.remove_tag(&root, i, &key);
                        if r.is_ok() != had {
                            return mismatch(
                                "去掉标签",
                                format!("{r:?}"),
                                format!("有这个键 {had}"),
                            );
                        }
                        if let Some(t) = m.tags.get_mut(&i) {
                            t.remove(&key);
                        }
                    }
                }
            }
            Op::Restart => {
                w.restart();
                m.open.clear();
                // 没刷出的写入丢失。
                for n in m.nodes.values_mut() {
                    if let MNode::File { content, durable } = n {
                        *content = durable.clone();
                    }
                }
            }
        }
        m.collect();
        compare(&w, &m).map_err(|e| format!("第 {step} 步 {op:?} 之后：{e}"))?;
    }
    Ok(())
}

fn sorted_open(m: &Model) -> Vec<Ino> {
    let mut v: Vec<Ino> = m.open.keys().copied().collect();
    v.sort();
    v
}

fn model_rename(
    m: &mut Model,
    sd: Ino,
    sn: &str,
    dd: Ino,
    dn: &str,
    flags: RenameFlags,
) -> Result<(), FsError> {
    let Some(&src) = m.children(sd).get(sn) else {
        return Err(FsError::NotFound);
    };
    if sd == dd && sn == dn {
        return Ok(());
    }
    let dst = m.children(dd).get(dn).copied();
    if flags.exchange {
        let dst = dst.ok_or(FsError::NotFound)?;
        if m.is_dir(src) && m.within(dd, src) {
            return Err(FsError::Invalid);
        }
        if m.is_dir(dst) && m.within(sd, dst) {
            return Err(FsError::Invalid);
        }
        m.children_mut(sd).insert(sn.to_string(), dst);
        m.children_mut(dd).insert(dn.to_string(), src);
        if m.is_dir(src) {
            m.parent.insert(src, dd);
        }
        if m.is_dir(dst) {
            m.parent.insert(dst, sd);
        }
        return Ok(());
    }
    if m.is_dir(src) && m.within(dd, src) {
        return Err(FsError::Invalid);
    }
    if let Some(d) = dst {
        if flags.no_replace {
            return Err(FsError::Exists);
        }
        if d == src {
            return Ok(());
        }
        match (m.is_dir(src), m.is_dir(d)) {
            (true, false) => return Err(FsError::NotDir),
            (false, true) => return Err(FsError::IsDir),
            (true, true) if !m.children(d).is_empty() => return Err(FsError::NotEmpty),
            _ => {}
        }
        // 普通文件改名覆盖普通文件：被覆盖的文件的标签留给改过来的文件，改过来的文件自己的
        // （这里都是非规则的）标签同一个键以它为准。
        let is_file = |i: Ino| matches!(m.nodes.get(&i), Some(MNode::File { .. }));
        if is_file(src) && is_file(d) {
            let mut merged = m.tags.get(&d).cloned().unwrap_or_default();
            merged.extend(m.tags.get(&src).cloned().unwrap_or_default());
            if merged.is_empty() {
                m.tags.remove(&src);
            } else {
                m.tags.insert(src, merged);
            }
        }
        m.children_mut(dd).remove(dn);
    }
    m.children_mut(sd).remove(sn);
    m.children_mut(dd).insert(dn.to_string(), src);
    if m.is_dir(src) {
        m.parent.insert(src, dd);
    }
    Ok(())
}

/// 整棵树必须一致：目录项、类型、链接数、文件内容和长度、符号链接目标；
/// 数据层里的 blob 恰好是还存在的文件的 blob。
fn compare(w: &World, m: &Model) -> Result<(), String> {
    let root = Ctx::root();
    for (ino, node) in &m.nodes {
        let attr =
            w.fs.getattr(*ino)
                .map_err(|e| format!("getattr {ino} {e:?}"))?;
        // 标签属于 inode：改名、移动、互换、硬链接都不改变它。
        let got: BTreeMap<String, String> =
            w.fs.tags(&root, *ino)
                .map_err(|e| format!("tags {ino} {e:?}"))?
                .into_iter()
                .map(|t| (t.key, t.value))
                .collect();
        if got != m.tags.get(ino).cloned().unwrap_or_default() {
            return Err(format!(
                "inode {ino} 的标签 {got:?}，模型 {:?}",
                m.tags.get(ino)
            ));
        }
        if attr.nlink != m.links(*ino) {
            return Err(format!(
                "inode {ino} 链接数 {}，模型 {}",
                attr.nlink,
                m.links(*ino)
            ));
        }
        match node {
            MNode::Dir { children } => {
                if attr.kind != Kind::Dir {
                    return Err(format!("inode {ino} 应是目录"));
                }
                let listed =
                    w.fs.readdir(&root, *ino, None, 1000)
                        .map_err(|e| format!("{e:?}"))?;
                let got: Vec<(String, Ino)> =
                    listed.iter().map(|e| (e.name.clone(), e.ino)).collect();
                let want: Vec<(String, Ino)> =
                    children.iter().map(|(k, v)| (k.clone(), *v)).collect();
                if got != want {
                    return Err(format!("目录 {ino} 内容 {got:?}，模型 {want:?}"));
                }
                for (name, child) in children {
                    let a =
                        w.fs.lookup(&root, *ino, name)
                            .map_err(|e| format!("lookup {e:?}"))?;
                    if a.ino != *child {
                        return Err(format!("lookup {name} 得到 {}，模型 {child}", a.ino));
                    }
                }
            }
            MNode::File { content, .. } => {
                if attr.kind != Kind::File || attr.length != content.len() as u64 {
                    return Err(format!(
                        "文件 {ino} 长度 {}，模型 {}",
                        attr.length,
                        content.len()
                    ));
                }
                let got =
                    w.fs.read(*ino, 0, content.len() as u64 + 3)
                        .map_err(|e| format!("{e:?}"))?;
                if &got != content {
                    return Err(format!("文件 {ino} 内容不同"));
                }
            }
            MNode::Symlink(t) => {
                if &w.fs.readlink(*ino).map_err(|e| format!("{e:?}"))? != t {
                    return Err(format!("符号链接 {ino} 目标不同"));
                }
            }
        }
    }
    // 不该存在的 inode 确实没了，blob 数量对得上。
    let inodes: i64 = w
        .meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM inode", [], |r| r.get(0))?))
        .unwrap();
    if inodes as usize != m.nodes.len() {
        return Err(format!("inode 表有 {inodes} 行，模型 {}", m.nodes.len()));
    }
    // 标签随 inode 删除，不留下没有 inode 的标签。
    let tags: i64 = w
        .meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM file_tag", [], |r| r.get(0))?))
        .unwrap();
    let want: usize = m.tags.values().map(|t| t.len()).sum();
    if tags as usize != want {
        return Err(format!("标签表有 {tags} 行，模型 {want}"));
    }
    let blobs = w.fs.data.list().unwrap().len();
    let files = m
        .nodes
        .values()
        .filter(|n| matches!(n, MNode::File { .. }))
        .count();
    if blobs != files {
        return Err(format!("数据层有 {blobs} 个 blob，模型有 {files} 个文件"));
    }
    Ok(())
}

proptest! {
    #[test]
    fn random_tree_operations_match_the_model(ops in prop::collection::vec(arb_op(), 1..60)) {
        run(&ops).map_err(TestCaseError::fail)?;
    }
}

use crate::naming::{SetAttr, XattrFlag};

fn alice() -> Ctx {
    Ctx::user(1000, 1000)
}

fn bob() -> Ctx {
    Ctx::user(1001, 1001)
}

#[test]
fn permission_bits_gate_lookup_create_and_data_access() {
    let w = World::new();
    let root = Ctx::root();
    let home = w.fs.mkdir(&root, ROOT, "home", 0o755, 0).unwrap();
    w.fs.setattr(
        &root,
        home.ino,
        &SetAttr {
            uid: Some(1000),
            gid: Some(1000),
            ..Default::default()
        },
    )
    .unwrap();
    let f =
        w.fs.create(&alice(), home.ino, "secret", 0o600, 0o077)
            .unwrap();
    assert_eq!((f.uid, f.mode), (1000, 0o600));
    // bob 能进目录看见文件，但不能读写，也不能在目录里创建。
    assert!(w.fs.lookup(&bob(), home.ino, "secret").is_ok());
    assert_eq!(w.fs.open(&bob(), f.ino, true, false), Err(FsError::Access));
    assert_eq!(
        w.fs.create(&bob(), home.ino, "x", 0o644, 0).unwrap_err(),
        FsError::Access
    );
    // 关掉目录的执行位，bob 连查找都不行。
    w.fs.setattr(
        &alice(),
        home.ino,
        &SetAttr {
            mode: Some(0o700),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        w.fs.lookup(&bob(), home.ino, "secret").unwrap_err(),
        FsError::Access
    );
    // 超级用户不受限。
    assert!(w.fs.open(&root, f.ino, true, true).is_ok());
    w.fs.close(f.ino).unwrap();
    // 只有属主能改权限，只有超级用户能改属主。
    assert_eq!(
        w.fs.setattr(
            &bob(),
            f.ino,
            &SetAttr {
                mode: Some(0o777),
                ..Default::default()
            }
        )
        .unwrap_err(),
        FsError::Perm
    );
    assert_eq!(
        w.fs.setattr(
            &alice(),
            f.ino,
            &SetAttr {
                uid: Some(1001),
                ..Default::default()
            }
        )
        .unwrap_err(),
        FsError::Perm
    );
}

#[test]
fn sticky_directories_protect_other_peoples_files() {
    let w = World::new();
    let root = Ctx::root();
    let tmp = w.fs.mkdir(&root, ROOT, "tmp", 0o1777, 0).unwrap();
    assert_eq!(tmp.mode, 0o1777);
    w.fs.create(&alice(), tmp.ino, "a", 0o644, 0).unwrap();
    assert_eq!(w.fs.unlink(&bob(), tmp.ino, "a"), Err(FsError::Perm));
    assert_eq!(
        w.fs.rename(&bob(), tmp.ino, "a", tmp.ino, "b", RenameFlags::default()),
        Err(FsError::Perm)
    );
    w.fs.unlink(&alice(), tmp.ino, "a").unwrap();
}

#[test]
fn setgid_directories_pass_their_group_and_bit_to_new_entries() {
    let w = World::new();
    let root = Ctx::root();
    let d = w.fs.mkdir(&root, ROOT, "shared", 0o777, 0).unwrap();
    w.fs.setattr(
        &root,
        d.ino,
        &SetAttr {
            gid: Some(50),
            mode: Some(0o2777),
            ..Default::default()
        },
    )
    .unwrap();
    let f = w.fs.create(&alice(), d.ino, "f", 0o644, 0).unwrap();
    let sub = w.fs.mkdir(&alice(), d.ino, "sub", 0o755, 0).unwrap();
    assert_eq!(f.gid, 50);
    assert_eq!((sub.gid, sub.mode & 0o2000), (50, 0o2000));
}

#[test]
fn writing_clears_setuid_for_ordinary_users_and_chown_too() {
    let w = World::new();
    let f = w.fs.create(&alice(), ROOT, "bin", 0o4755, 0).unwrap_err();
    assert_eq!(f, FsError::Access); // 根目录只有超级用户可写
    let root = Ctx::root();
    w.fs.setattr(
        &root,
        ROOT,
        &SetAttr {
            mode: Some(0o777),
            ..Default::default()
        },
    )
    .unwrap();
    let f = w.fs.create(&alice(), ROOT, "bin", 0o4755, 0).unwrap();
    assert_eq!(f.mode, 0o4755);
    w.fs.write(&alice(), f.ino, 9, b"").unwrap();
    let same = w.fs.getattr(f.ino).unwrap();
    assert_eq!((same.mode, same.length), (0o4755, 0), "没有内容的写不改");
    w.fs.write(&alice(), f.ino, 0, b"x").unwrap();
    assert_eq!(w.fs.getattr(f.ino).unwrap().mode, 0o755);
    w.fs.setattr(
        &alice(),
        f.ino,
        &SetAttr {
            mode: Some(0o6755),
            ..Default::default()
        },
    )
    .unwrap();
    w.fs.write(&root, f.ino, 0, b"y").unwrap();
    assert_eq!(
        w.fs.getattr(f.ino).unwrap().mode,
        0o6755,
        "超级用户写入不清除"
    );
}

#[test]
fn an_unlinked_file_lives_until_the_last_handle_closes() {
    let w = World::new();
    let root = Ctx::root();
    let f = w.fs.create(&root, ROOT, "tmp", 0o644, 0).unwrap();
    w.fs.open(&root, f.ino, true, true).unwrap();
    w.fs.write(&root, f.ino, 0, b"still here").unwrap();
    w.fs.unlink(&root, ROOT, "tmp").unwrap();
    assert_eq!(
        w.fs.lookup(&root, ROOT, "tmp").unwrap_err(),
        FsError::NotFound
    );
    assert_eq!(w.fs.read(f.ino, 0, 20).unwrap(), b"still here");
    assert_eq!(w.fs.getattr(f.ino).unwrap().nlink, 0);
    assert_eq!(w.fs.data.list().unwrap().len(), 1);
    w.fs.close(f.ino).unwrap();
    assert_eq!(w.fs.getattr(f.ino).unwrap_err(), FsError::NotFound);
    assert!(w.fs.data.list().unwrap().is_empty());
}

#[test]
fn the_files_of_a_blob_are_found_by_walking_up_from_its_inode() {
    use crate::naming::path::files_of_blobs;
    let w = World::new();
    let root = Ctx::root();
    let dir = w.fs.mkdir(&root, ROOT, "照片", 0o755, 0).unwrap();
    let sub = w.fs.mkdir(&root, dir.ino, "2024", 0o755, 0).unwrap();
    let a = w.fs.create(&root, sub.ino, "a.jpg", 0o644, 0).unwrap();
    let b = w.fs.create(&root, ROOT, "b.txt", 0o644, 0).unwrap();
    let gone = w.fs.create(&root, ROOT, "tmp", 0o644, 0).unwrap();
    // a 另有一个硬链接；tmp 删掉了但还开着。
    w.fs.link(&root, a.ino, ROOT, "a 的硬链接").unwrap();
    w.fs.open(&root, gone.ino, true, true).unwrap();
    w.fs.unlink(&root, ROOT, "tmp").unwrap();
    let blob = |ino| w.fs.blob_of(ino).unwrap().unwrap();
    let (ba, bb, bgone) = (blob(a.ino), blob(b.ino), blob(gone.ino));
    let unknown = crate::data::BlobId([9; 16]);

    let found = files_of_blobs(&w.meta, &[ba, bb, bgone, unknown, ba]).unwrap();
    assert_eq!(found.len(), 2);
    // 有硬链接时给其中一条路径（按所在目录和名字排最前的），并报一共几条。
    assert_eq!(
        (found[&ba].path.as_str(), found[&ba].count),
        ("/a 的硬链接", 2)
    );
    assert_eq!((found[&bb].path.as_str(), found[&bb].count), ("/b.txt", 1));

    // 去掉硬链接、把目录改名之后，路径跟着变。
    w.fs.unlink(&root, ROOT, "a 的硬链接").unwrap();
    w.fs.rename(&root, ROOT, "照片", ROOT, "相册", Default::default())
        .unwrap();
    let found = files_of_blobs(&w.meta, &[ba]).unwrap();
    assert_eq!(
        (found[&ba].path.as_str(), found[&ba].count),
        ("/相册/2024/a.jpg", 1)
    );
    assert!(files_of_blobs(&w.meta, &[]).unwrap().is_empty());
    w.fs.close(gone.ino).unwrap();
}

#[test]
fn orphans_left_by_a_crash_are_collected_at_startup() {
    let mut w = World::new();
    let root = Ctx::root();
    let f = w.fs.create(&root, ROOT, "tmp", 0o644, 0).unwrap();
    w.fs.open(&root, f.ino, true, true).unwrap();
    w.fs.unlink(&root, ROOT, "tmp").unwrap();
    assert_eq!(w.fs.data.list().unwrap().len(), 1);
    w.restart(); // 句柄随进程消失
    assert!(w.fs.data.list().unwrap().is_empty());
    assert_eq!(w.fs.getattr(f.ino).unwrap_err(), FsError::NotFound);
}

#[test]
fn replacing_a_file_by_rename_flushes_the_source_first() {
    let mut w = World::new();
    let root = Ctx::root();
    let new = w.fs.create(&root, ROOT, "new", 0o644, 0).unwrap();
    w.fs.write(&root, new.ino, 0, b"fresh contents").unwrap();
    w.fs.create(&root, ROOT, "target", 0o644, 0).unwrap();
    w.fs.rename(&root, ROOT, "new", ROOT, "target", RenameFlags::default())
        .unwrap();
    w.restart(); // 没有显式刷出就“崩溃”
    let t = w.fs.lookup(&root, ROOT, "target").unwrap();
    assert_eq!(w.fs.read(t.ino, 0, 100).unwrap(), b"fresh contents");
}

#[test]
fn xattrs_follow_their_flags_and_die_with_the_inode() {
    let w = World::new();
    let root = Ctx::root();
    let f = w.fs.create(&root, ROOT, "f", 0o644, 0).unwrap();
    assert_eq!(
        w.fs.get_xattr(&root, f.ino, "user.a").unwrap_err(),
        FsError::NoAttr
    );
    w.fs.set_xattr(
        &root,
        f.ino,
        "user.a",
        b"1",
        XattrFlag::Create,
        Entry::Mount,
    )
    .unwrap();
    assert_eq!(
        w.fs.set_xattr(
            &root,
            f.ino,
            "user.a",
            b"2",
            XattrFlag::Create,
            Entry::Mount
        ),
        Err(FsError::Exists)
    );
    assert_eq!(
        w.fs.set_xattr(
            &root,
            f.ino,
            "user.b",
            b"2",
            XattrFlag::Replace,
            Entry::Mount
        ),
        Err(FsError::NoAttr)
    );
    w.fs.set_xattr(
        &root,
        f.ino,
        "user.a",
        b"3",
        XattrFlag::Replace,
        Entry::Mount,
    )
    .unwrap();
    w.fs.set_xattr(&root, f.ino, "user.b", b"x", XattrFlag::Any, Entry::Mount)
        .unwrap();
    assert_eq!(w.fs.get_xattr(&root, f.ino, "user.a").unwrap(), b"3");
    assert_eq!(w.fs.list_xattr(f.ino).unwrap(), vec!["user.a", "user.b"]);
    w.fs.remove_xattr(&root, f.ino, "user.a").unwrap();
    assert_eq!(
        w.fs.remove_xattr(&root, f.ino, "user.a"),
        Err(FsError::NoAttr)
    );
    w.fs.unlink(&root, ROOT, "f").unwrap();
    let left: i64 = w
        .meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM xattr", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn file_tags_are_extended_attributes_with_a_prefix() {
    let w = World::new();
    let root = Ctx::root();
    let f = w.fs.create(&root, ROOT, "f", 0o644, 0).unwrap().ino;
    let tag = "user.filestore.tag.类型";
    w.fs.set_xattr(
        &root,
        f,
        tag,
        "照片".as_bytes(),
        XattrFlag::Create,
        Entry::Mount,
    )
    .unwrap();
    w.fs.set_xattr(&root, f, "user.z", b"1", XattrFlag::Any, Entry::Mount)
        .unwrap();
    let t = w.fs.tag(&root, f, "类型").unwrap();
    assert_eq!((t.value.as_str(), t.source.entry), ("照片", Entry::Mount));
    assert_eq!(w.fs.get_xattr(&root, f, tag).unwrap(), "照片".as_bytes());
    assert_eq!(w.fs.list_xattr(f).unwrap(), vec![tag, "user.z"]);
    assert_eq!(
        w.fs.set_xattr(&root, f, tag, b"x", XattrFlag::Create, Entry::Mount),
        Err(FsError::Exists)
    );
    // 标签的值是文本，键和值的写法和别的入口一样。
    for (name, value) in [
        (tag, &b"\xff"[..]),
        (tag, b"a,b"),
        ("user.filestore.tag.", b"x"),
        ("user.filestore.tag.a=b", b"x"),
    ] {
        assert_eq!(
            w.fs.set_xattr(&root, f, name, value, XattrFlag::Any, Entry::Mount),
            Err(FsError::Invalid)
        );
    }
    // 标签不进普通的扩展属性表。
    let plain: i64 = w
        .meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM xattr", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(plain, 1);
    // 权限和别的扩展属性一样。
    assert_eq!(
        w.fs.set_xattr(&alice(), f, tag, b"x", XattrFlag::Any, Entry::Mount),
        Err(FsError::Access)
    );
    w.fs.remove_xattr(&root, f, tag).unwrap();
    assert_eq!(w.fs.get_xattr(&root, f, tag), Err(FsError::NoAttr));
    assert_eq!(w.fs.remove_xattr(&root, f, tag), Err(FsError::NoAttr));
    assert_eq!(w.fs.list_xattr(f).unwrap(), vec!["user.z"]);
}

#[test]
fn names_and_dot_entries_are_validated() {
    let w = World::new();
    let root = Ctx::root();
    for bad in ["", ".", "..", "a/b", "a\0b"] {
        assert_eq!(
            w.fs.create(&root, ROOT, bad, 0o644, 0).unwrap_err(),
            FsError::Invalid,
            "{bad:?}"
        );
    }
    assert_eq!(
        w.fs.create(&root, ROOT, &"x".repeat(256), 0o644, 0)
            .unwrap_err(),
        FsError::NameTooLong
    );
    assert!(w.fs.create(&root, ROOT, &"x".repeat(255), 0o644, 0).is_ok());
    let d = w.fs.mkdir(&root, ROOT, "d", 0o755, 0).unwrap();
    assert_eq!(w.fs.lookup(&root, d.ino, ".").unwrap().ino, d.ino);
    assert_eq!(w.fs.lookup(&root, d.ino, "..").unwrap().ino, ROOT);
    assert_eq!(w.fs.lookup(&root, ROOT, "..").unwrap().ino, ROOT);
    // 目录不能移进自己的子树。
    let sub = w.fs.mkdir(&root, d.ino, "sub", 0o755, 0).unwrap();
    assert_eq!(
        w.fs.rename(&root, ROOT, "d", sub.ino, "d", RenameFlags::default()),
        Err(FsError::Invalid)
    );
}

#[test]
fn readdir_pages_in_name_order_and_times_move_with_changes() {
    let w = World::new();
    let root = Ctx::root();
    for n in ["c", "a", "b", "d"] {
        w.fs.create(&root, ROOT, n, 0o644, 0).unwrap();
    }
    let first = w.fs.readdir(&root, ROOT, None, 2).unwrap();
    assert_eq!(
        first.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    let rest = w.fs.readdir(&root, ROOT, Some("b"), 10).unwrap();
    assert_eq!(
        rest.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["c", "d"]
    );

    let before = w.fs.getattr(ROOT).unwrap();
    w.clock.advance(std::time::Duration::from_secs(5));
    w.fs.create(&root, ROOT, "e", 0o644, 0).unwrap();
    let after = w.fs.getattr(ROOT).unwrap();
    assert!(after.mtime > before.mtime && after.ctime > before.ctime);
    let f = w.fs.lookup(&root, ROOT, "a").unwrap();
    w.clock.advance(std::time::Duration::from_secs(5));
    w.fs.write(&root, f.ino, 0, b"x").unwrap();
    assert!(
        w.fs.getattr(f.ino).unwrap().mtime > f.mtime,
        "写入后立刻可见新的修改时间"
    );
}

#[test]
fn special_files_keep_type_and_device_number_and_follow_link_and_unlink_rules() {
    let w = World::new();
    let root = Ctx::root();
    let a =
        w.fs.mknod(&root, ROOT, "pipe", Kind::Fifo, 0o644, 0o022, 0)
            .unwrap();
    assert_eq!(
        (a.kind, a.mode, a.length, a.nlink),
        (Kind::Fifo, 0o644, 0, 1)
    );
    let d =
        w.fs.mknod(&root, ROOT, "dev", Kind::CharDev, 0o600, 0, 0x0102)
            .unwrap();
    assert_eq!((d.kind, d.rdev), (Kind::CharDev, 0x0102));
    let s =
        w.fs.mknod(&root, ROOT, "sock", Kind::Socket, 0o755, 0, 0)
            .unwrap();
    assert_eq!(s.kind, Kind::Socket);
    // 硬链接和改名都保持类型。
    w.fs.link(&root, a.ino, ROOT, "pipe2").unwrap();
    assert_eq!(w.fs.getattr(a.ino).unwrap().nlink, 2);
    w.fs.unlink(&root, ROOT, "pipe").unwrap();
    assert_eq!(w.fs.lookup(&root, ROOT, "pipe2").unwrap().kind, Kind::Fifo);
    // 普通用户不能创建设备文件，但可以创建管道。
    let u = alice();
    w.fs.setattr(
        &root,
        ROOT,
        &SetAttr {
            mode: Some(0o777),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        w.fs.mknod(&u, ROOT, "d2", Kind::BlockDev, 0o600, 0, 1),
        Err(FsError::Perm)
    );
    w.fs.mknod(&u, ROOT, "p3", Kind::Fifo, 0o600, 0, 0).unwrap();
    // 不能当普通文件打开读写。
    assert!(w.fs.open(&root, d.ino, true, false).is_err());
    // 目录不能用 mknod 创建。
    assert_eq!(
        w.fs.mknod(&root, ROOT, "x", Kind::Dir, 0o755, 0, 0),
        Err(FsError::Invalid)
    );
}

#[test]
fn an_administrator_creates_entries_owned_by_the_given_owner() {
    let w = World::new();
    let admin = Ctx::administrator(1234, 5678);
    let d = w.fs.mkdir(&admin, ROOT, "d", 0o755, 0).unwrap();
    let f = w.fs.create(&admin, ROOT, "f", 0o644, 0).unwrap();
    let s = w.fs.symlink(&admin, ROOT, "s", "f").unwrap();
    for a in [&d, &f, &s] {
        assert_eq!((a.uid, a.gid), (1234, 5678));
    }
    // 权限仍是超级用户的：别人的目录里照样能建。
    let other = w.fs.mkdir(&Ctx::root(), ROOT, "o", 0o700, 0).unwrap();
    let inner = w.fs.create(&admin, other.ino, "x", 0o644, 0).unwrap();
    assert_eq!((inner.uid, inner.gid), (1234, 5678));
    // 没有指定属主的身份，新建项归调用者自己（目录要对它开放）。
    let open = w.fs.mkdir(&Ctx::root(), ROOT, "open", 0o777, 0).unwrap();
    let mine =
        w.fs.create(&Ctx::user(7, 8), open.ino, "m", 0o644, 0)
            .unwrap();
    assert_eq!((mine.uid, mine.gid), (7, 8));
}

#[test]
fn the_admin_context_follows_the_owner_of_the_root_directory() {
    let w = World::new();
    w.meta
        .with(|c| {
            c.execute("UPDATE inode SET uid=1000, gid=100 WHERE ino=1", [])?;
            Ok(())
        })
        .unwrap();
    let a = w.fs.mkdir(&w.fs.admin_ctx(), ROOT, "d", 0o755, 0).unwrap();
    assert_eq!((a.uid, a.gid), (1000, 100));
    assert_eq!(
        crate::naming::root_owner(&w.meta).unwrap(),
        Some((1000, 100))
    );
}

#[test]
fn file_tags_keep_their_source_follow_the_flags_and_ask_for_replanning() {
    use crate::naming::{Entry, TagOrigin};
    let w = World::new();
    let root = Ctx::root();
    let f = w.fs.create(&root, ROOT, "f", 0o644, 0).unwrap().ino;
    let d = w.fs.mkdir(&root, ROOT, "d", 0o755, 0).unwrap().ino;
    let web = TagOrigin {
        entry: Entry::Web,
        name: "整理脚本".into(),
        note: "第一次".into(),
    };
    let cli = TagOrigin::new(Entry::Cli);
    w.fs.set_tag(&root, f, "类型", "照片", XattrFlag::Create, &web)
        .unwrap();
    assert!(w.fs.data.has_invalidated(), "普通文件的标签变了要重新规划");
    w.fs.data.persist_invalidated().unwrap();
    let t = w.fs.tag(&root, f, "类型").unwrap();
    assert_eq!((t.value.as_str(), t.source.entry), ("照片", Entry::Web));
    assert_eq!(
        (t.source.name.as_str(), t.source.note.as_str()),
        ("整理脚本", "第一次")
    );
    assert_eq!(
        w.fs.set_tag(&root, f, "类型", "x", XattrFlag::Create, &cli),
        Err(FsError::Exists)
    );
    assert_eq!(
        w.fs.set_tag(&root, f, "别的", "x", XattrFlag::Replace, &cli),
        Err(FsError::NoAttr)
    );
    // 后写的生效，来源换成后写的一方。
    w.clock.advance(std::time::Duration::from_secs(5));
    w.fs.set_tag(&root, f, "类型", "封面", XattrFlag::Replace, &cli)
        .unwrap();
    let t = w.fs.tag(&root, f, "类型").unwrap();
    assert_eq!((t.value.as_str(), t.source.entry), ("封面", Entry::Cli));
    assert_eq!(t.source.at, crate::clock::Clock::now(&w.clock));
    // 写法不对的键和值不收。
    for (k, v) in [
        ("", "x"),
        ("a=b", "x"),
        ("a", "x,y"),
        (" a", "x"),
        ("a", "x\n"),
    ] {
        assert!(matches!(
            w.fs.set_tag(&root, f, k, v, XattrFlag::Any, &cli),
            Err(FsError::Rejected(_))
        ));
    }
    // 目录也能打标签，但不影响放置。
    w.fs.data.persist_invalidated().unwrap();
    w.fs.set_tag(&root, d, "类型", "封面", XattrFlag::Any, &cli)
        .unwrap();
    assert!(!w.fs.data.has_invalidated());
    assert_eq!(w.fs.tags(&root, d).unwrap().len(), 1);
    // 整组替换：值没变的保持原来的来源，变了的和新的记这次的，没列出的去掉。
    w.fs.set_tag(&root, f, "重要度", "高", XattrFlag::Any, &cli)
        .unwrap();
    let before = w.fs.tag(&root, f, "重要度").unwrap();
    w.clock.advance(std::time::Duration::from_secs(5));
    let set = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    assert!(
        w.fs.replace_tags(&root, f, &set(&[("重要度", "高"), ("用途", "")]), &web)
            .unwrap()
    );
    let tags = w.fs.tags(&root, f).unwrap();
    assert_eq!(
        tags.iter().map(|t| t.key.as_str()).collect::<Vec<_>>(),
        ["用途", "重要度"]
    );
    assert_eq!(w.fs.tag(&root, f, "重要度").unwrap(), before);
    assert_eq!(w.fs.tag(&root, f, "用途").unwrap().source.entry, Entry::Web);
    w.fs.data.persist_invalidated().unwrap();
    assert!(
        !w.fs
            .replace_tags(&root, f, &set(&[("重要度", "高"), ("用途", "")]), &cli)
            .unwrap()
    );
    assert!(!w.fs.data.has_invalidated(), "什么都没变不用重新规划");
    // 一个键写两次、有一条不对：什么都不改。
    for bad in [
        set(&[("a", "1"), ("a", "2")]),
        set(&[("a", "1"), ("b", "x,y")]),
    ] {
        assert!(w.fs.replace_tags(&root, f, &bad, &cli).is_err());
    }
    assert_eq!(w.fs.tags(&root, f).unwrap(), tags);
    // 权限和扩展属性一样：有写权限才能改，有读权限才能看。
    let alice = Ctx::user(1000, 1000);
    let bob = Ctx::user(1001, 1001);
    let g =
        w.fs.create(&Ctx::administrator(1000, 1000), ROOT, "g", 0o640, 0)
            .unwrap()
            .ino;
    w.fs.set_tag(&alice, g, "k", "v", XattrFlag::Any, &cli)
        .unwrap();
    assert_eq!(
        w.fs.set_tag(&bob, g, "k", "w", XattrFlag::Any, &cli),
        Err(FsError::Access)
    );
    assert_eq!(w.fs.remove_tag(&bob, g, "k"), Err(FsError::Access));
    assert_eq!(w.fs.tags(&bob, g).unwrap_err(), FsError::Access);
    // 删掉文件，标签跟着没了。
    w.fs.unlink(&root, ROOT, "f").unwrap();
    let left = "SELECT COUNT(*) FROM file_tag WHERE key='重要度'";
    let left = w
        .meta
        .with(|c| Ok(c.query_row(left, [], |r| r.get::<_, i64>(0))?));
    assert_eq!(left.unwrap(), 0);
}

#[test]
fn an_inode_is_found_by_number_only_below_the_mounted_directory() {
    let w = World::new();
    let root = Ctx::root();
    let a = w.fs.mkdir(&root, ROOT, "a", 0o700, 0).unwrap();
    let sub = w.fs.mkdir(&root, a.ino, "sub", 0o700, 0).unwrap();
    let inside = w.fs.create(&root, sub.ino, "f", 0o600, 0).unwrap();
    let outside = w.fs.create(&root, ROOT, "g", 0o600, 0).unwrap();
    let find = |top, ino| w.fs.by_number(top, ino).map(|x| x.ino);
    let up = |top, ino| w.fs.parent_by_number(top, ino).map(|x| x.ino);

    for ino in [ROOT, a.ino, sub.ino, inside.ino, outside.ino] {
        assert_eq!(find(ROOT, ino), Ok(ino));
    }
    for ino in [a.ino, sub.ino, inside.ino] {
        assert_eq!(find(a.ino, ino), Ok(ino));
    }
    // 只挂载了 a 时，猜编号找不到外面的，也不能从它往上走。
    for ino in [ROOT, outside.ino, 9999] {
        assert_eq!(find(a.ino, ino), Err(FsError::NotFound));
    }
    assert_eq!(up(a.ino, sub.ino), Ok(a.ino));
    assert_eq!(up(a.ino, a.ino), Ok(a.ino));
    assert_eq!(up(ROOT, a.ino), Ok(ROOT));
    assert_eq!(up(ROOT, ROOT), Ok(ROOT));
    assert_eq!(up(ROOT, inside.ino), Err(FsError::NotDir));

    // 外面的文件在里面也有一个名字时，找得到；去掉那个名字就找不到了。
    w.fs.link(&root, outside.ino, sub.ino, "h").unwrap();
    assert_eq!(find(a.ino, outside.ino), Ok(outside.ino));
    w.fs.unlink(&root, sub.ino, "h").unwrap();
    assert_eq!(find(a.ino, outside.ino), Err(FsError::NotFound));

    // 删掉的找不到，还有程序开着的也一样；它的编号不会再给别的文件。
    w.fs.open(&root, inside.ino, true, false).unwrap();
    w.fs.unlink(&root, sub.ino, "f").unwrap();
    assert_eq!(find(ROOT, inside.ino), Err(FsError::NotFound));
    w.fs.close(inside.ino).unwrap();
    assert_eq!(find(ROOT, inside.ino), Err(FsError::NotFound));
    let again = w.fs.create(&root, sub.ino, "f", 0o600, 0).unwrap();
    assert!(again.ino > outside.ino);
}

#[test]
fn inode_numbers_given_out_after_a_snapshot_are_not_given_out_again_when_it_is_restored() {
    let w = World::new();
    let make = |name| {
        let a = w.fs.create(&Ctx::root(), ROOT, name, 0o644, 0);
        a.unwrap().ino
    };
    let last_in_snapshot = make("a");
    let origin = crate::recovery::Origin::Snapshot;
    crate::recovery::begin(&w.fs.meta, origin, Some(1)).unwrap();
    // 快照之后就算又新建过一百万个文件，它们的编号也不会再出现。
    assert!(make("b") > last_in_snapshot + 1_000_000);
}

/// 同一份备份恢复两次：两次恢复之间新建的文件，编号不会再给第二次恢复之后新建的。
#[test]
fn restoring_the_same_backup_twice_gives_out_different_inode_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let backup = dir.path().join("backup.db");
    {
        let meta = crate::meta::Meta::open(&backup).unwrap();
        meta.init(16, 0).unwrap();
        crate::naming::init_root(&meta, 0, 0, crate::clock::Timestamp(1)).unwrap();
    }
    let next = |name: &str| {
        let db = dir.path().join(name);
        crate::recovery::restore(&backup, &db).unwrap();
        let meta = crate::meta::Meta::open(&db).unwrap();
        // 新建一个 inode 分到的编号，和之后再新建一百个分到的。
        let make = || {
            meta.with(|c| {
                c.execute(
                    "INSERT INTO inode(kind, mode, uid, gid, atime, mtime, ctime, nlink)
                     VALUES(1, 0, 0, 0, 0, 0, 0, 1)",
                    [],
                )?;
                Ok(c.last_insert_rowid())
            })
            .unwrap()
        };
        let first = make();
        for _ in 0..100 {
            make();
        }
        (first, make())
    };
    let (first, second) = (next("a.db"), next("b.db"));
    assert!(second.0 > first.1, "{first:?} {second:?}");
    // 能精确地写成双精度浮点数：不少程序（例如 JavaScript 写的）这样存。
    assert!(second.1 < 1 << 53);
}

#[test]
fn access_checked_by_the_caller_is_not_checked_again_but_identity_still_counts() {
    let w = World::new();
    let root = Ctx::root();
    let d = w.fs.mkdir(&root, ROOT, "d", 0o1700, 0).unwrap();
    w.fs.create(&root, d.ino, "f", 0o600, 0).unwrap();
    let bob = bob();
    assert_eq!(
        w.fs.create(&bob, d.ino, "g", 0o644, 0),
        Err(FsError::Access)
    );
    let trusted = Ctx {
        access_checked: true,
        ..bob
    };
    let g = w.fs.create(&trusted, d.ino, "g", 0o6700, 0).unwrap();
    assert_eq!((g.uid, g.gid), (1001, 1001));
    let set = SetAttr {
        gid: Some(7),
        ..Default::default()
    };
    let a = w.fs.setattr(&trusted, g.ino, &set).unwrap();
    assert_eq!((a.gid, a.mode), (7, 0o700));
    w.fs.unlink(&trusted, d.ino, "f").unwrap();
}

/// 内核按它记着的属主判断，属主可能在别的入口已经改了：改属性的再对一遍现在的属主。
#[test]
fn a_former_owner_cannot_change_attributes_even_if_the_caller_checked() {
    let w = World::new();
    let f = w.fs.create(&alice(), ROOT, "f", 0o6750, 0);
    assert_eq!(f, Err(FsError::Access), "根目录归超级用户");
    let trusted = |c: Ctx| Ctx {
        access_checked: true,
        ..c
    };
    let (alice, bob) = (trusted(alice()), trusted(bob()));
    let f = w.fs.create(&alice, ROOT, "f", 0o6750, 0).unwrap().ino;
    let owner = SetAttr {
        uid: Some(1001),
        gid: Some(1001),
        ..Default::default()
    };
    w.fs.setattr(&Ctx::root(), f, &owner).unwrap();
    let before = w.fs.getattr(f).unwrap();
    assert_eq!(before.mode, 0o6750);
    let time = Some(crate::clock::Timestamp(5));
    let set = SetAttr::default;
    let refused = [
        SetAttr {
            mode: Some(0o777),
            ..set()
        },
        SetAttr {
            mode: Some(0o6777),
            ..set()
        },
        SetAttr {
            mode: Some(0o600),
            ..set()
        },
        SetAttr {
            uid: Some(1000),
            ..set()
        },
        SetAttr {
            uid: Some(1001),
            ..set()
        },
        SetAttr {
            gid: Some(1000),
            ..set()
        },
        SetAttr {
            mtime: time,
            ..set()
        },
        SetAttr {
            atime: time,
            ..set()
        },
        // 连着截断一起来的也一样，整个不做。
        SetAttr {
            mode: Some(0o777),
            size: Some(0),
            opened_for_write: true,
            ..set()
        },
    ];
    for s in &refused {
        assert_eq!(w.fs.setattr(&alice, f, s), Err(FsError::Perm), "{s:?}");
    }
    assert_eq!(w.fs.getattr(f).unwrap(), before);

    // 有写权限就能做的照常：截断（内核顺带清掉 setuid、setgid），把时间设成现在。
    let truncate = SetAttr {
        size: Some(3),
        mode: Some(0o750),
        ..set()
    };
    let a = w.fs.setattr(&alice, f, &truncate).unwrap();
    assert_eq!((a.length, a.mode), (3, 0o750));
    // 两个程序同时写，后到的那一次清理没有什么可清的。
    w.fs.setattr(&alice, f, &truncate).unwrap();
    let touch = SetAttr {
        times_now: true,
        mtime: time,
        atime: time,
        ..set()
    };
    w.fs.setattr(&alice, f, &touch).unwrap();
    // 现在的属主都可以。
    for s in &refused {
        w.fs.setattr(&Ctx::root(), f, &owner).unwrap();
        w.fs.setattr(&bob, f, s).unwrap();
    }
}

#[test]
fn reading_a_directory_by_position_misses_nothing_while_it_changes() {
    let w = World::new();
    let root = Ctx::root();
    let make = |n: &str| w.fs.create(&root, ROOT, n, 0o644, 0).unwrap();
    for i in 0..300 {
        make(&format!("old{i}"));
    }
    let mut seen = Vec::new();
    let mut after = 0;
    loop {
        let page = w.fs.readdir_from(&root, ROOT, after, 7).unwrap();
        let Some(last) = page.last() else { break };
        assert!(after < page[0].pos && page.is_sorted_by_key(|e| e.pos));
        after = last.pos;
        // 每读一批就删掉读到的一项、新建一项、用改名覆盖一项（编辑器保存文件的做法）。
        let first = page[0].name.clone();
        w.fs.unlink(&root, ROOT, &first).unwrap();
        make(&format!("new{after}"));
        make("tmp");
        let target = &page[page.len() - 1].name;
        let flags = RenameFlags::default();
        w.fs.rename(&root, ROOT, "tmp", ROOT, target, flags)
            .unwrap();
        seen.extend(page.into_iter().map(|e| e.name));
        assert!(seen.len() < 1000, "一边列一边建，列不完");
    }
    let mut old: Vec<_> = seen.iter().filter(|n| n.starts_with("old")).collect();
    old.sort();
    let n = old.len();
    old.dedup();
    assert_eq!((n, old.len()), (300, 300));
}

#[test]
fn a_replaced_name_keeps_its_place_in_the_directory() {
    let w = World::new();
    let root = Ctx::root();
    let place = |n: &str| {
        let all = w.fs.readdir(&root, ROOT, None, 100).unwrap();
        all.into_iter().find(|e| e.name == n).unwrap().pos
    };
    w.fs.create(&root, ROOT, "a", 0o644, 0).unwrap();
    let before = place("a");
    w.fs.create(&root, ROOT, "tmp", 0o644, 0).unwrap();
    w.fs.rename(&root, ROOT, "tmp", ROOT, "a", RenameFlags::default())
        .unwrap();
    assert_eq!(place("a"), before);
    w.fs.unlink(&root, ROOT, "a").unwrap();
    w.fs.create(&root, ROOT, "a", 0o644, 0).unwrap();
    assert_eq!(place("a"), before);
}

#[test]
fn a_mount_hears_of_every_change_made_elsewhere_and_not_of_its_own() {
    let w = World::new();
    let fs = &w.fs;
    let (here, there) = (fs.watch(), fs.watch());
    let own = Ctx {
        via: Some(here.id()),
        ..Ctx::root()
    };
    // `here` 自己做的：`there` 知道，它自己不知道。
    let heard = |want: &[u64]| {
        let mut got = there.wait().unwrap();
        got.sort();
        let mut want = want.to_vec();
        want.sort();
        assert_eq!(got, want);
    };
    let d = fs.mkdir(&own, ROOT, "d", 0o755, 0).unwrap().ino;
    heard(&[ROOT]);
    let f = fs.create(&own, d, "f", 0o644, 0).unwrap().ino;
    heard(&[d]);
    let g = fs.symlink(&own, ROOT, "g", "f").unwrap().ino;
    heard(&[ROOT]);
    fs.link(&own, f, ROOT, "h").unwrap();
    heard(&[ROOT, f]);
    fs.write(&own, f, 0, b"x").unwrap();
    heard(&[f]);
    let set = SetAttr {
        mode: Some(0o600),
        ..Default::default()
    };
    fs.setattr(&own, f, &set).unwrap();
    heard(&[f]);
    let entry = crate::naming::Entry::Mount;
    for name in ["user.a", "user.filestore.tag.k"] {
        fs.set_xattr(&own, f, name, b"v", XattrFlag::Any, entry)
            .unwrap();
        heard(&[f]);
        fs.remove_xattr(&own, f, name).unwrap();
        heard(&[f]);
    }
    let flags = RenameFlags::default();
    fs.rename(&own, ROOT, "g", d, "f", flags).unwrap();
    heard(&[ROOT, d, f, g]);
    fs.unlink(&own, ROOT, "h").unwrap();
    heard(&[ROOT, f]);
    fs.unlink(&own, d, "f").unwrap();
    heard(&[d, g]);
    fs.rmdir(&own, ROOT, "d").unwrap();
    heard(&[ROOT, d]);
    // 没有做成的不算；没有经挂载来的，都知道。
    fs.rmdir(&own, ROOT, "d").unwrap_err();
    let last = fs.create(&Ctx::root(), ROOT, "z", 0o644, 0).unwrap().ino;
    fs.setattr(&Ctx::root(), last, &set).unwrap();
    heard(&[ROOT, last]);
    let mut got = here.wait().unwrap();
    got.sort();
    assert_eq!(got, [ROOT, last]);

    fs.unwatch(&here);
    assert_eq!(here.wait(), None);
    fs.setattr(&own, last, &set).unwrap();
    heard(&[last]);
}

/// 时间只到毫秒，靠它认内容变没变的挂载看过之后，同一毫秒里的改动也要分得开；没有这样的挂载时不变。
#[test]
fn a_change_in_the_millisecond_a_mount_has_seen_still_moves_the_time() {
    let w = World::new();
    let (fs, root) = (&w.fs, Ctx::root());
    let f = fs.create(&root, ROOT, "f", 0o644, 0).unwrap().ino;
    fs.open(&root, f, true, true).unwrap();
    let time = || {
        let a = fs.getattr(f).unwrap();
        (a.mtime, a.time_nanos)
    };
    let write = |b: &[u8]| fs.write(&root, f, 0, b).unwrap();
    write(b"a");
    let first = time();
    write(b"b");
    assert_eq!(time(), first, "没有挂载看过");

    fs.shown(&fs.getattr(f).unwrap());
    write(b"c");
    let second = time();
    assert_eq!(second.0, first.0);
    assert_ne!(second, first);
    fs.flush(f).unwrap();
    assert_eq!(time(), second, "写进元数据库之后不变回去");

    // 写完再把时间设回看过的那个（保留原来时间的程序）。
    w.clock.advance(std::time::Duration::from_millis(5));
    write(b"d");
    let set = SetAttr {
        mtime: Some(first.0),
        ..Default::default()
    };
    fs.flush(f).unwrap();
    fs.setattr(&root, f, &set).unwrap();
    let third = time();
    assert_eq!(third.0, first.0);
    assert!(third != first && third != second);

    fs.close(f).unwrap();
    assert_eq!(time(), (first.0, 0), "都关掉之后就是原来的时间");
}
