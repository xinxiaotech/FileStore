//! 加密：真的目录、真的元数据库文件和本机配置目录，能像重新启动程序那样重新打开。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::clock::{ManualClock, SystemClock, Timestamp};
use crate::data::{BlobId, DataLayer, Options};
use crate::encryption;
use crate::keys::{self, KeyId, Secret};
use crate::locations::{self, LiveLocations};
use crate::meta::Meta;
use crate::placement::{
    DesiredState, FixedPolicy, MinCopies, Policy, ReplicaRequirementClause, Selector,
};
use crate::storage::{Config, LocationId, builtin_drivers};

/// 写进去的内容里都有的一段：在存储位置上不该找得到。
pub const PLAINTEXT: &[u8] = b"KNOWN-PLAINTEXT-MARKER";

pub struct World {
    pub dir: tempfile::TempDir,
    pub config: PathBuf,
    pub clock: ManualClock,
    pub copies: usize,
    pub on: Option<Running>,
}

pub struct Running {
    pub meta: Arc<Meta>,
    pub layer: Arc<DataLayer>,
    pub live: Arc<LiveLocations>,
    /// 没有接入的存储位置和原因。
    pub problems: Vec<(String, String)>,
}

impl World {
    /// `copies` 份副本，还没有存储位置。
    pub fn new(copies: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut w = Self {
            config: dir.path().join("config"),
            dir,
            clock: ManualClock::new(Timestamp(1_000_000)),
            copies,
            on: None,
        };
        let meta = w.open_meta();
        meta.init_tile_size(1 << 16).unwrap();
        // 测试的机器上还剩多少空间不该有影响。
        crate::reserve::set_global(&meta, Some(crate::reserve::Reserve::parse("0").unwrap()))
            .unwrap();
        drop(meta);
        w.start();
        w
    }

    pub fn db(&self) -> PathBuf {
        self.dir.path().join("fs.db")
    }

    pub fn location_dir(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn open_meta(&self) -> Meta {
        let meta = Meta::open(&self.db()).unwrap();
        meta.keep_master_keys_in(self.config.clone());
        meta
    }

    /// 像程序启动时那样打开元数据库、接入存储位置。
    pub fn start(&mut self) {
        self.on = None;
        let meta = Arc::new(self.open_meta());
        let attached = locations::attach_all(&meta, &builtin_drivers()).unwrap();
        let live = Arc::new(LiveLocations::new(meta.clone(), &attached));
        let mut policy = Policy::new(vec![ReplicaRequirementClause::n_of(
            self.copies,
            Selector::any(),
        )]);
        policy.min_copies = MinCopies::of(1);
        let options = Options {
            max_object_size: 4096,
            memory_cache_bytes: 0,
            gc_grace: Duration::from_secs(60),
            ..Options::default()
        };
        let layer = DataLayer::new(
            meta.clone(),
            attached.stores.clone(),
            Arc::new(self.clock.clone()),
            options,
        )
        .unwrap()
        .with_policy(Arc::new(FixedPolicy(policy)))
        .with_locations(live.clone());
        self.on = Some(Running {
            meta,
            layer: Arc::new(layer),
            live,
            problems: attached.problems,
        });
    }

    pub fn stop(&mut self) {
        self.on = None;
    }

    pub fn r(&self) -> &Running {
        self.on.as_ref().unwrap()
    }

    /// 添加并启用一个存储位置，重新启动。
    pub fn add(&mut self, name: &str, encrypt: bool) -> LocationId {
        let path = self.location_dir(name);
        std::fs::create_dir_all(&path).unwrap();
        let config = Config::new().with("path", path.to_str().unwrap());
        let drivers = builtin_drivers();
        let rec = locations::add_with(
            &self.r().meta,
            &drivers,
            &SystemClock,
            name,
            "local-dir",
            config,
            encrypt,
        )
        .unwrap();
        locations::set_desired(&self.r().meta, name, DesiredState::Enabled).unwrap();
        self.start();
        rec.id
    }

    /// 准备好主密钥并确认备份，返回它。
    pub fn master(&self) -> Secret {
        let meta = &self.r().meta;
        let id = keys::prepare_master(meta, false).unwrap();
        confirm(meta, id)
    }

    /// 写一个内容带着 [`PLAINTEXT`] 的 blob，大到要拆成几个 object。
    pub fn write(&self, seed: u8, len: usize) -> (BlobId, Vec<u8>) {
        let l = &self.r().layer;
        let data = content(seed, len);
        let id = l.create().unwrap();
        l.write_at(id, 0, &data).unwrap();
        l.flush(id).unwrap();
        l.wait_background_writes();
        (id, data)
    }

    pub fn assert_reads(&self, files: &[(BlobId, Vec<u8>)]) {
        for (id, data) in files {
            let got = self.r().layer.read_at(*id, 0, u64::MAX).unwrap();
            assert!(got == *data, "{id} 的内容变了");
        }
    }

    /// 过了宽限期再回收，返回删了几个。
    pub fn reclaim(&self) -> usize {
        self.clock.advance(Duration::from_secs(3600));
        self.r().layer.reclaim().unwrap()
    }

    pub fn rewrite(&self) -> crate::data::RewriteReport {
        self.r()
            .layer
            .rewrite_copies_with(&mut |_, _| true)
            .unwrap()
    }

    pub fn status(&self, name: &str) -> encryption::LocationEncryption {
        let s = encryption::status(&self.r().meta).unwrap();
        s.locations.into_iter().find(|l| l.name == name).unwrap()
    }

    pub fn object_files(&self, name: &str) -> Vec<PathBuf> {
        files(&self.location_dir(name).join("object"))
    }

    /// 这个存储位置上每份副本正好一个文件，待删除的都删了。
    pub fn assert_one_file_per_copy(&self, name: &str) {
        let n: i64 = self
            .r()
            .meta
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM replica r JOIN location l USING(location_id) WHERE l.name=?1",
                    [name],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(self.object_files(name).len() as i64, n, "{name}");
    }

    /// 全部副本读一遍，都是好的。
    pub fn assert_check_is_clean(&self) {
        let r = self.r().layer.check().unwrap();
        assert!(
            r.missing.is_empty() && r.corrupt.is_empty() && r.lost.is_empty() && r.unreachable == 0,
            "{r:?}"
        );
    }
}

/// 确认备份，返回主密钥。
pub fn confirm(meta: &Meta, id: KeyId) -> Secret {
    let s = keys::export_master(meta, id).unwrap();
    let g = keys::groups(&s);
    let typed = [(2, g[1].clone()), (9, g[8].clone())];
    keys::confirm_backup(meta, id, &typed).unwrap();
    s
}

pub fn content(seed: u8, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 64);
    let mut x = u64::from(seed) + 1;
    while out.len() < len {
        out.extend_from_slice(PLAINTEXT);
        // 夹着看着随机的，免得全都压没了。
        for _ in 0..40 {
            x = x.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
            out.push((x >> 56) as u8);
        }
    }
    out.truncate(len);
    out
}

/// 一个目录下的全部文件。
pub fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        if e.path().is_dir() {
            out.extend(files(&e.path()));
        } else {
            out.push(e.path());
        }
    }
    out.sort();
    out
}

/// 目录下的文件里找得到这一串字节吗。
pub fn found_in(dir: &Path, needle: &[u8]) -> bool {
    files(dir).iter().any(|f| {
        let bytes = std::fs::read(f).unwrap_or_default();
        bytes.windows(needle.len()).any(|w| w == needle)
    })
}

#[test]
fn an_encrypted_location_never_holds_the_content() {
    let mut w = World::new(1);
    // 没有确认过备份不能启用。
    let e = locations::add_with(
        &w.r().meta,
        &builtin_drivers(),
        &SystemClock,
        "x",
        "local-dir",
        Config::new().with("path", w.dir.path().to_str().unwrap()),
        true,
    )
    .unwrap_err();
    assert!(e.0.contains("备份"), "{e}");
    let master = w.master();
    w.add("a", true);
    let files: Vec<_> = (0..4).map(|i| w.write(i, 9000)).collect();
    w.assert_reads(&files);
    assert!(!w.object_files("a").is_empty());
    assert!(!found_in(&w.location_dir("a"), PLAINTEXT));
    // 密钥本身哪里都没有明文的，只有本机配置里有主密钥。
    let raw = keys::text(&master);
    let hex = crate::util::hex(&master.bytes());
    for dir in [w.location_dir("a"), w.db()] {
        let everywhere = if dir.is_dir() {
            files_of(&dir)
        } else {
            vec![std::fs::read(&dir).unwrap()]
        };
        for bytes in everywhere {
            for secret in [&master.bytes()[..], hex.as_bytes(), &raw.as_bytes()[..20]] {
                assert!(!bytes.windows(secret.len()).any(|x| x == secret));
            }
        }
    }
    w.assert_check_is_clean();
    // 重新启动之后照样读得到。
    w.start();
    assert!(w.r().problems.is_empty());
    w.assert_reads(&files);
    w.assert_one_file_per_copy("a");
}

fn files_of(dir: &Path) -> Vec<Vec<u8>> {
    files(dir)
        .iter()
        .map(|f| std::fs::read(f).unwrap())
        .collect()
}

#[test]
fn turning_on_and_off_rewrites_what_is_there_while_everything_stays_readable() {
    let mut w = World::new(2);
    w.add("a", false);
    w.add("b", false);
    let mut all: Vec<_> = (0..5).map(|i| w.write(i, 9000)).collect();
    assert!(found_in(&w.location_dir("a"), PLAINTEXT));
    w.master();
    assert!(encryption::set_encrypted(&w.r().layer, "a", true).unwrap());
    assert!(!encryption::set_encrypted(&w.r().layer, "a", true).unwrap());
    // 新写的马上加密，旧的还没有换；混着照常读。
    all.push(w.write(9, 5000));
    let st = w.status("a");
    assert!(st.encrypted && st.left_count > 0);
    assert_eq!(w.status("b").left_count, 0);
    w.assert_reads(&all);
    w.assert_check_is_clean();

    // 做一份就停下，再接着做。
    let mut calls = 0;
    let r = w
        .r()
        .layer
        .rewrite_copies_with(&mut |_, _| {
            calls += 1;
            calls < 3
        })
        .unwrap();
    assert!(r.cancelled && r.rewritten == 2, "{r:?}");
    w.assert_reads(&all);
    let r = w.rewrite();
    assert_eq!((r.failed, r.damaged), (0, 0), "{r:?}");
    assert_eq!(w.status("a").left_count, 0);
    // 旧的过了宽限期才删。
    w.assert_reads(&all);
    assert!(w.reclaim() > 0);
    assert!(!found_in(&w.location_dir("a"), PLAINTEXT));
    assert!(found_in(&w.location_dir("b"), PLAINTEXT));
    w.assert_one_file_per_copy("a");
    w.assert_check_is_clean();

    // 换数据密钥：旧的那把用完之后销毁。
    encryption::change_data_key(&w.r().layer, "a").unwrap();
    let count = |w: &World| -> i64 {
        w.r()
            .meta
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM data_key", [], |r| r.get(0))?))
            .unwrap()
    };
    encryption::upkeep(&w.r().layer);
    assert_eq!(count(&w), 2);
    all.push(w.write(10, 5000));
    w.rewrite();
    encryption::upkeep(&w.r().layer);
    assert_eq!(count(&w), 2, "旧的文件还等着回收，它的密钥还在");
    w.assert_reads(&all);
    w.reclaim();
    assert!(encryption::upkeep(&w.r().layer).is_empty());
    assert_eq!(count(&w), 1);
    w.start();
    w.assert_reads(&all);

    // 停用：换回不加密的，密钥和密钥文件都没有了。
    assert!(encryption::set_encrypted(&w.r().layer, "a", false).unwrap());
    all.push(w.write(11, 5000));
    w.assert_reads(&all);
    w.rewrite();
    w.reclaim();
    encryption::upkeep(&w.r().layer);
    assert_eq!(count(&w), 0);
    assert!(files(&w.location_dir("a").join("metadata")).is_empty());
    w.start();
    w.assert_reads(&all);
    w.assert_check_is_clean();
    w.assert_one_file_per_copy("a");
}

#[test]
fn a_crash_between_any_two_steps_of_rewriting_loses_nothing() {
    for on_first in [false, true] {
        for at in 1..=4u8 {
            let mut w = World::new(1);
            w.master();
            w.add("a", on_first);
            let all: Vec<_> = (0..3).map(|i| w.write(i, 9000)).collect();
            encryption::set_encrypted(&w.r().layer, "a", !on_first).unwrap();
            // 第二份做到这一步时停下。
            let n = std::sync::atomic::AtomicUsize::new(0);
            *w.r().layer.after_rewrite_step.lock().unwrap() = Some(Box::new(move |_, step| {
                if step == at && n.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                    panic!("停在这里");
                }
            }));
            let layer = w.r().layer.clone();
            let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = layer.rewrite_copies_with(&mut |_, _| true);
            }));
            assert!(died.is_err());
            drop(layer);
            w.start();
            w.assert_reads(&all);
            w.assert_check_is_clean();
            // 租约到期之后回收，再接着做完：每份副本正好一个文件，一个多的也没有。
            w.reclaim();
            w.assert_reads(&all);
            let r = w.rewrite();
            assert_eq!((r.failed, r.damaged), (0, 0), "{at}：{r:?}");
            w.reclaim();
            assert_eq!(w.status("a").left_count, 0);
            w.assert_reads(&all);
            w.assert_one_file_per_copy("a");
            assert_eq!(found_in(&w.location_dir("a"), PLAINTEXT), on_first);
        }
    }
}

#[test]
fn a_crash_while_a_key_is_being_stored_leaves_nothing_that_cannot_be_read() {
    for at in 1..=2u8 {
        let mut w = World::new(1);
        w.master();
        w.add("a", false);
        let mut all = vec![w.write(1, 9000)];
        let fs = w.r().meta.fs_id().unwrap();
        *encryption::AFTER_STEP
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((fs, at));
        let layer = w.r().layer.clone();
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            encryption::set_encrypted(&layer, "a", true)
        }));
        assert!(died.is_err());
        *encryption::AFTER_STEP
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        drop(layer);
        w.start();
        assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
        encryption::upkeep(&w.r().layer);
        all.push(w.write(2, 9000));
        w.assert_reads(&all);
        encryption::set_encrypted(&w.r().layer, "a", true).unwrap();
        all.push(w.write(3, 9000));
        w.rewrite();
        w.reclaim();
        encryption::upkeep(&w.r().layer);
        w.start();
        w.assert_reads(&all);
        assert!(!found_in(&w.location_dir("a"), PLAINTEXT));
    }
}

#[test]
fn without_the_master_key_a_location_waits_and_nothing_is_called_damaged() {
    let mut w = World::new(2);
    let master = w.master();
    w.add("a", true);
    w.add("b", false);
    let all: Vec<_> = (0..3).map(|i| w.write(i, 9000)).collect();
    // 换了一台机器：本机配置没有了。
    w.stop();
    std::fs::remove_dir_all(&w.config).unwrap();
    w.start();
    let (name, why) = w.r().problems[0].clone();
    assert_eq!(name, "a");
    assert!(
        why.contains("主密钥") && why.contains(&master.master_id().short()),
        "{why}"
    );
    let r = w.r().layer.check().unwrap();
    assert!(
        r.missing.is_empty() && r.corrupt.is_empty() && r.lost.is_empty(),
        "{r:?}"
    );
    assert!(r.unreachable > 0 && r.repaired == 0);
    // 另一份没有加密的照样读得到。
    w.assert_reads(&all);
    let id = w.r().meta.wanted_masters();
    assert_eq!(id, [master.master_id()]);
    // 别的主密钥不收，对的收下之后上线就能用。
    assert!(keys::import_master(&w.r().meta, &keys::text(&Secret::random())).is_err());
    keys::import_master(&w.r().meta, &keys::text(&master)).unwrap();
    w.r()
        .live
        .bring_online(&w.r().layer, &builtin_drivers(), "a")
        .unwrap();
    std::fs::remove_dir_all(w.location_dir("b").join("object")).unwrap();
    w.assert_reads(&all);
}

#[test]
fn swapped_changed_and_foreign_files_are_damaged_copies_and_get_repaired() {
    let mut w = World::new(2);
    w.master();
    w.add("a", true);
    w.add("b", true);
    let all: Vec<_> = (0..4).map(|i| w.write(i, 4000)).collect();
    let a = w.object_files("a");
    assert!(a.len() >= 4);
    // 两份换个位置；一份改掉一个字节；一份截短。
    let tmp = w.dir.path().join("swap");
    std::fs::rename(&a[0], &tmp).unwrap();
    std::fs::rename(&a[1], &a[0]).unwrap();
    std::fs::rename(&tmp, &a[1]).unwrap();
    let mut bytes = std::fs::read(&a[2]).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 1;
    std::fs::write(&a[2], &bytes).unwrap();
    let bytes = std::fs::read(&a[3]).unwrap();
    std::fs::write(&a[3], &bytes[..20]).unwrap();
    w.assert_reads(&all);
    let r = w.r().layer.check().unwrap();
    assert_eq!((r.corrupt.len(), r.lost.len()), (4, 0), "{r:?}");
    assert_eq!(r.repaired, 4);
}

/// 旧的元数据库（启用加密之前、换密钥之前的）说的名字下已经没有文件了：靠存储位置上的密钥文件和别的
/// 名字找回来，不当成丢失，也不会往后写成不加密的。
#[test]
fn an_old_database_finds_copies_that_were_rewritten_after_it() {
    for encrypted_before in [false, true] {
        let mut w = World::new(1);
        w.master();
        w.add("a", encrypted_before);
        let mut all: Vec<_> = (0..3).map(|i| w.write(i, 9000)).collect();
        let old = w.dir.path().join("old.db");
        w.r().meta.backup_to(&old).unwrap();
        if encrypted_before {
            encryption::change_data_key(&w.r().layer, "a").unwrap();
        } else {
            encryption::set_encrypted(&w.r().layer, "a", true).unwrap();
        }
        w.rewrite();
        w.reclaim();
        encryption::upkeep(&w.r().layer);
        w.stop();
        for s in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{s}", w.db().display()));
        }
        crate::recovery::restore(&old, &w.db()).unwrap();
        w.start();
        assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
        assert!(w.status("a").encrypted);
        // 检查之前就读得到。
        w.assert_reads(&all);
        let r = w.r().layer.check().unwrap();
        assert!(
            r.missing.is_empty() && r.lost.is_empty() && r.repaired == 0,
            "{r:?}"
        );
        assert!(w.r().layer.recovery_hold().unwrap().is_none());
        all.push(w.write(7, 5000));
        w.rewrite();
        w.reclaim();
        assert!(encryption::upkeep(&w.r().layer).is_empty());
        w.start();
        w.assert_reads(&all);
        assert_eq!(w.status("a").left_count, 0);
        assert!(!found_in(&w.location_dir("a"), PLAINTEXT));
        w.assert_one_file_per_copy("a");
    }
}

#[test]
fn a_new_master_key_reaches_every_location_and_an_absent_one_later() {
    let mut w = World::new(2);
    let first = w.master();
    w.add("a", true);
    w.add("b", true);
    let all: Vec<_> = (0..3).map(|i| w.write(i, 9000)).collect();
    // b 拔走了。
    w.stop();
    let (b, away) = (w.location_dir("b"), w.dir.path().join("away"));
    std::fs::rename(&b, &away).unwrap();
    w.start();
    let next = keys::prepare_master(&w.r().meta, false).unwrap();
    let e = encryption::change_master(&w.r().layer, false).unwrap_err();
    assert!(e.to_string().contains("备份"), "{e}");
    let second = confirm(&w.r().meta, next);
    assert_eq!(
        encryption::change_master(&w.r().layer, false).unwrap(),
        ["b"]
    );
    assert!(w.status("b").behind && !w.status("a").behind);
    w.assert_reads(&all);
    // 旧的还留在这台机器上，直到 b 更新。
    let here = |w: &World| -> BTreeSet<KeyId> {
        let stored = w.r().meta.stored_masters().unwrap();
        stored.iter().map(|m| m.id).collect()
    };
    assert_eq!(here(&w), BTreeSet::from([first.master_id(), next]));
    w.start();
    w.assert_reads(&all);
    w.stop();
    std::fs::rename(&away, &b).unwrap();
    w.start();
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
    assert!(encryption::upkeep(&w.r().layer).is_empty());
    assert!(!w.status("b").behind);
    assert_eq!(here(&w), BTreeSet::from([next]));
    // 只有新的那把，换一台机器也都打得开。
    w.stop();
    std::fs::remove_dir_all(&w.config).unwrap();
    w.start();
    assert_eq!(w.r().problems.len(), 2);
    keys::import_master(&w.r().meta, &keys::text(&second)).unwrap();
    w.start();
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
    w.assert_reads(&all);
    w.assert_check_is_clean();
}
