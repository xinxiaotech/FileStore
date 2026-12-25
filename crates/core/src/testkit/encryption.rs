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
use crate::snapshot::{self, Form, RecoverError, SnapshotName, Source, Unlock};
use crate::storage::local::LocalStore;
use crate::storage::{Config, Driver, LocationId, builtin_drivers};

/// 写进去的内容里都有的一段：在存储位置上不该找得到。
pub const PLAINTEXT: &[u8] = b"KNOWN-PLAINTEXT-MARKER";

pub struct World {
    pub dir: tempfile::TempDir,
    pub config: PathBuf,
    pub clock: ManualClock,
    pub copies: usize,
    pub drivers: Vec<Arc<dyn Driver>>,
    /// 没有时是要 `copies` 份、哪里都行。
    pub policy: Option<Policy>,
    pub on: Option<Running>,
}

pub struct Running {
    pub meta: Arc<Meta>,
    pub layer: Arc<DataLayer>,
    pub live: Arc<LiveLocations>,
    /// 没有接入的存储位置和原因。
    pub problems: Vec<(String, crate::locations::Problem)>,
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
            drivers: builtin_drivers(),
            policy: None,
            on: None,
        };
        let meta = w.open_meta();
        meta.init(1 << 16, 0).unwrap();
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
        let attached = locations::attach_all(&meta, &self.drivers).unwrap();
        let live = Arc::new(LiveLocations::new(meta.clone(), &attached));
        let mut policy = Policy::new(vec![ReplicaRequirementClause::n_of(
            self.copies,
            Selector::any(),
        )]);
        policy.min_copies = MinCopies::of(1);
        let policy = self.policy.clone().unwrap_or(policy);
        let options = Options {
            max_object_size: 4096,
            memory_cache_bytes: 0,
            reclaim_grace: Duration::from_secs(60),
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
        self.add_with(name, "local-dir", encrypt)
    }

    pub fn add_with(&mut self, name: &str, driver: &str, encrypt: bool) -> LocationId {
        let path = self.location_dir(name);
        // 段文件的会在用着的时候拔下来。
        match driver == super::merging::SEGMENTS && !path.exists() {
            true => drop(super::plug::Plug::new(&path)),
            false => std::fs::create_dir_all(&path).unwrap(),
        }
        let config = Config::new().with("path", path.to_str().unwrap());
        let rec = locations::add_with(
            &self.r().meta,
            &self.drivers,
            &SystemClock,
            name,
            driver,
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

/// 从这些目录恢复用的来源。
pub fn sources(dirs: &[PathBuf]) -> Vec<Source> {
    let open = |d: &PathBuf| Source {
        label: d.display().to_string(),
        store: Arc::new(LocalStore::read_only(d).unwrap()),
    };
    dirs.iter().map(open).collect()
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
    assert!(e.to_string().contains("备份"), "{e}");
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
        // 锁着的文件在 Windows 上读不了；它是空的。
        .filter(|f| !f.ends_with(".lock"))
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

    // 换数据密钥：旧的那把一直留着，不再用来写。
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
    w.assert_reads(&all);
    w.reclaim();
    assert!(encryption::upkeep(&w.r().layer).is_empty());
    assert_eq!(count(&w), 2);
    let files_there = files(&w.location_dir("a").join("metadata"));
    assert_eq!(files_there.len(), 1, "换过之后只留最新的密钥文件");
    w.start();
    w.assert_reads(&all);

    // 停用：换回不加密的，密钥和密钥文件留着。
    assert!(encryption::set_encrypted(&w.r().layer, "a", false).unwrap());
    all.push(w.write(11, 5000));
    w.assert_reads(&all);
    w.rewrite();
    w.reclaim();
    encryption::upkeep(&w.r().layer);
    assert_eq!(count(&w), 2);
    assert_eq!(files(&w.location_dir("a").join("metadata")).len(), 1);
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

/// 做 `f`，在第 `at` 步停下。
fn crash_at(w: &World, at: u8, f: impl Fn(&DataLayer)) {
    let stop = (w.r().meta.fs_id().unwrap(), at);
    encryption::STOP_AT.lock().unwrap().push(stop.clone());
    let layer = w.r().layer.clone();
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&layer)));
    encryption::STOP_AT.lock().unwrap().retain(|s| *s != stop);
    assert!(died.is_err(), "没有做到第 {at} 步");
}

#[test]
fn a_crash_while_a_key_is_being_stored_leaves_nothing_that_cannot_be_read() {
    for at in 1..=2u8 {
        let mut w = World::new(1);
        w.master();
        w.add("a", false);
        let mut all = vec![w.write(1, 9000)];
        crash_at(&w, at, |l| {
            let _ = encryption::set_encrypted(l, "a", true);
        });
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
        why.text.contains("主密钥") && why.text.contains(&master.master_id().short()),
        "{why:?}"
    );
    let r = w.r().layer.check().unwrap();
    assert!(
        r.missing.is_empty() && r.corrupt.is_empty() && r.lost.is_empty(),
        "{r:?}"
    );
    assert!(r.unreachable > 0 && r.quarantined_count == 0);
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
    super::plug::rename(&a[0], &tmp).unwrap();
    super::plug::rename(&a[1], &a[0]).unwrap();
    super::plug::rename(&tmp, &a[1]).unwrap();
    let mut bytes = std::fs::read(&a[2]).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 1;
    std::fs::write(&a[2], &bytes).unwrap();
    let bytes = std::fs::read(&a[3]).unwrap();
    std::fs::write(&a[3], &bytes[..20]).unwrap();
    w.assert_reads(&all);
    let r = w.r().layer.check().unwrap();
    assert_eq!((r.corrupt.len(), r.lost.len()), (4, 0), "{r:?}");
    assert_eq!(r.quarantined_count, 4);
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
            r.missing.is_empty() && r.lost.is_empty() && r.quarantined_count == 0,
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
    super::plug::rename(&b, &away).unwrap();
    w.start();
    let next = keys::prepare_master(&w.r().meta, false).unwrap();
    let e = encryption::change_master(&w.r().layer, false).unwrap_err();
    assert!(e.to_string().contains("备份"), "{e}");
    let second = confirm(&w.r().meta, next);
    encryption::change_master(&w.r().layer, false).unwrap();
    use encryption::StillOld;
    assert_eq!(w.status("b").behind, [StillOld::Keys]);
    assert!(w.status("a").behind.is_empty());
    w.assert_reads(&all);
    // 旧的还留在这台机器上，新的在后面。
    let here = |w: &World| -> BTreeSet<KeyId> {
        let stored = w.r().meta.stored_masters().unwrap();
        stored.iter().map(|m| m.id).collect()
    };
    assert_eq!(here(&w), BTreeSet::from([first.master_id(), next]));
    w.start();
    w.assert_reads(&all);
    w.stop();
    super::plug::rename(&away, &b).unwrap();
    w.start();
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
    assert!(encryption::upkeep(&w.r().layer).is_empty());
    assert!(w.status("b").behind.is_empty());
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

/// 只剩主密钥的备份和一块存着数据的盘：在一台新机器上恢复，全部读得到。
#[test]
fn a_new_machine_recovers_from_one_location_and_the_master_key_alone() {
    let mut w = World::new(1);
    let master = w.master();
    w.add("a", true);
    let mut all: Vec<_> = (0..3).map(|i| w.write(i, 9000)).collect();
    let r = snapshot::take(&w.r().layer, &mut |_, _| true).unwrap();
    assert_eq!(SnapshotName::parse(&r.name).unwrap().form, Form::Encrypted);
    w.stop();
    let (a, fresh) = (w.location_dir("a"), w.dir.path().join("fresh-config"));
    std::fs::remove_dir_all(&w.config).unwrap();
    for s in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{s}", w.db().display()));
    }
    let from = || sources(std::slice::from_ref(&a));
    let recover = |given: Vec<Secret>| {
        let unlock = Unlock {
            dir: Some(fresh.clone()),
            given,
        };
        snapshot::recover(&from(), None, None, &w.db(), &unlock)
    };
    // 没有给、给错了：说得清要哪一把，什么也不留下。
    let e = recover(vec![]).unwrap_err();
    assert!(
        matches!(&e, RecoverError::NeedsMaster(id, _) if *id == master.master_id()),
        "{e}"
    );
    let e = recover(vec![Secret::random()]).unwrap_err();
    assert!(e.to_string().contains("不是这一把"), "{e}");
    assert!(!w.db().exists() && !fresh.exists());
    recover(vec![master.clone()]).unwrap();
    w.config = fresh;
    w.start();
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
    w.assert_reads(&all);
    let r = w.r().layer.check().unwrap();
    assert!(r.lost.is_empty() && r.missing.is_empty(), "{r:?}");
    all.push(w.write(8, 5000));
    w.start();
    w.assert_reads(&all);
    assert!(!found_in(&w.location_dir("a"), PLAINTEXT));
}

/// 名字在快照里：一启用加密，哪里的快照都加密，以前没有加密的换掉；换完之前一直有一份能用的。
#[test]
fn once_one_location_is_encrypted_no_location_keeps_a_readable_snapshot() {
    let mut w = World::new(1);
    w.add("a", false);
    w.add("b", false);
    let take = |w: &World| snapshot::take(&w.r().layer, &mut |_, _| true).unwrap();
    let names = |w: &World, at: &str| -> Vec<SnapshotName> {
        files(&w.location_dir(at).join("metadata"))
            .iter()
            .filter_map(|f| SnapshotName::parse(f.file_name()?.to_str()?))
            .collect()
    };
    let secret_name = b"a-very-secret-file-name";
    w.r()
        .meta
        .with(|c| {
            Ok(c.execute(
                "INSERT INTO dentry(parent, name, ino, pos) VALUES(1, ?1, 2, 1)",
                [std::str::from_utf8(secret_name).unwrap()],
            )?)
        })
        .unwrap();
    // 没有加密时压缩着放；没有改动就不再放。
    let r = take(&w);
    assert_eq!(r.written.len(), 2);
    assert_eq!(names(&w, "a").len(), 1);
    let r = take(&w);
    assert!(
        r.written.is_empty() && r.unchanged.len() == 2 && r.ok(),
        "{r:?}"
    );
    w.r().layer.check().unwrap();
    assert_eq!(take(&w).unchanged.len(), 2, "检查不算改动");

    w.master();
    encryption::set_encrypted(&w.r().layer, "a", true).unwrap();
    assert_eq!(
        snapshot::next_at(&w.r().meta).unwrap(),
        Some(0),
        "马上再做一次"
    );
    // b 这次写不进去：旧的留着。
    #[cfg(unix)]
    {
        let b = w.location_dir("b").join("metadata");
        use std::os::unix::fs::PermissionsExt;
        let mode = |m| std::fs::set_permissions(&b, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        let r = take(&w);
        // 以管理员身份运行时权限拦不住。
        if !r.failed.is_empty() {
            assert_eq!(names(&w, "b").len(), 1);
        }
        mode(0o700);
    }
    take(&w);
    for at in ["a", "b"] {
        let left = names(&w, at);
        assert!(
            !left.is_empty() && left.iter().all(|n| n.form == Form::Encrypted),
            "{at}：{left:?}"
        );
        assert!(!found_in(&w.location_dir(at), secret_name));
    }
    // 没有主密钥时一份也不放，更不会放没有加密的。
    w.stop();
    let away = w.dir.path().join("config-away");
    super::plug::rename(&w.config, &away).unwrap();
    w.start();
    w.r().meta.put_param("test", Some("changed")).unwrap();
    let e = snapshot::take(&w.r().layer, &mut |_, _| true).unwrap_err();
    assert!(e.to_string().contains("主密钥"), "{e}");
    assert!(names(&w, "b").iter().all(|n| n.form == Form::Encrypted));
}

/// 备份默认加密，可以选不加密；恢复要主密钥。
#[test]
fn backups_are_encrypted_like_snapshots_unless_asked_otherwise() {
    let mut w = World::new(1);
    let at = |n: &str| w.dir.path().join(n);
    assert!(!snapshot::backup(&w.r().meta, &at("before.db"), false).unwrap());
    Meta::check(&at("before.db")).unwrap();
    let master = w.master();
    w.add("a", true);
    let all = vec![w.write(1, 5000)];
    let at = |n: &str| w.dir.path().join(n);
    assert!(snapshot::backup(&w.r().meta, &at("sealed"), false).unwrap());
    assert!(!snapshot::backup(&w.r().meta, &at("plain.db"), true).unwrap());
    assert!(snapshot::backup(&w.r().meta, &at("sealed"), false).is_err());
    Meta::check(&at("plain.db")).unwrap();
    assert!(snapshot::is_encrypted_backup(&at("sealed")).unwrap());
    let none = Unlock::default();
    let mine = Unlock {
        dir: Some(at("other-config")),
        given: vec![master],
    };
    let e = snapshot::restore_backup(&at("sealed"), &at("r.db"), &none).unwrap_err();
    assert!(matches!(e, RecoverError::NeedsMaster(..)), "{e}");
    snapshot::check_backup(&at("sealed"), &at("sealed"), &mine).unwrap();
    // 现在的元数据库是别的版本的程序的：不用它，也不动它，还没写回的 WAL 也留着。
    let version = |v: i64| {
        let set = format!("PRAGMA user_version={v}");
        w.r().meta.with(|c| Ok(c.execute_batch(&set)?)).unwrap();
    };
    version(crate::meta::SCHEMA_VERSION - 1);
    let old = [at("old.db"), at("old.db-wal")];
    let wal = crate::recovery::beside(&w.db(), "-wal");
    std::fs::copy(w.db(), &old[0]).unwrap();
    std::fs::copy(wal, &old[1]).unwrap();
    version(crate::meta::SCHEMA_VERSION);
    let read = || old.clone().map(|f| std::fs::read(f).ok());
    let before = read();
    snapshot::check_backup(&at("sealed"), &old[0], &mine).unwrap();
    assert!(read() == before);
    // 改过一个字节就不能用。
    let mut bytes = std::fs::read(at("sealed")).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 1;
    std::fs::write(at("bad"), bytes).unwrap();
    let e = snapshot::check_backup(&at("bad"), &at("bad"), &mine).unwrap_err();
    assert!(matches!(e, RecoverError::Other(_)), "{e}");
    snapshot::restore_backup(&at("sealed"), &w.dir.path().join("fs2.db"), &mine).unwrap();
    w.stop();
    for s in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{s}", w.db().display()));
    }
    super::plug::rename(w.dir.path().join("fs2.db"), w.db()).unwrap();
    w.config = w.dir.path().join("other-config");
    w.start();
    w.assert_reads(&all);
}

/// 主密钥可能泄露了：全部换掉，旧的主密钥之后打不开留在存储位置上的任何东西；离线的上线之后接着换完。
#[test]
fn after_a_leak_the_old_master_key_opens_nothing_that_is_left() {
    let mut w = World::new(2);
    let leaked = w.master();
    w.add("a", true);
    w.add("b", true);
    w.add("c", false);
    let mut all: Vec<_> = (0..3).map(|i| w.write(i, 9000)).collect();
    let take = |w: &World| snapshot::take(&w.r().layer, &mut |_, _| true).unwrap();
    take(&w);
    w.stop();
    let (b, away) = (w.location_dir("b"), w.dir.path().join("away"));
    super::plug::rename(&b, &away).unwrap();
    w.start();
    let next = keys::prepare_master(&w.r().meta, true).unwrap();
    let fresh = confirm(&w.r().meta, next);
    encryption::change_master(&w.r().layer, true).unwrap();
    let finish = |w: &World| {
        encryption::upkeep(&w.r().layer);
        w.rewrite();
        w.reclaim();
        take(w);
        encryption::upkeep(&w.r().layer);
        encryption::upkeep(&w.r().layer);
    };
    finish(&w);
    let s = encryption::status(&w.r().meta).unwrap();
    assert_eq!(s.leak.unwrap().snapshots_left, ["b"]);
    all.push(w.write(9, 5000));
    w.assert_reads(&all);
    w.stop();
    super::plug::rename(&away, &b).unwrap();
    w.start();
    assert!(w.r().problems.is_empty(), "{:?}", w.r().problems);
    finish(&w);
    let s = encryption::status(&w.r().meta).unwrap();
    assert_eq!(s.leak, None, "{s:?}");
    // 去掉旧主密钥之后，密钥文件马上又写了一遍，不会还说等着更新。
    assert!(s.locations.iter().all(|l| l.behind.is_empty()), "{s:?}");
    assert_eq!(s.master.current.unwrap().id, next);
    assert!(s.master.pending.is_none());
    w.start();
    w.assert_reads(&all);
    w.assert_check_is_clean();
    // 哪里都没有它锁着的东西了，也没有一份快照能用它打开。
    let old = format!("\"locked_by\":\"{}\"", leaked.master_id());
    for at in ["a", "b", "c"] {
        assert!(!found_in(&w.location_dir(at), old.as_bytes()), "{at}");
        let from = sources(&[w.location_dir(at)]);
        let target = w.dir.path().join(format!("{at}.db"));
        let with = |s: &Secret| Unlock {
            dir: None,
            given: vec![s.clone()],
        };
        let e = snapshot::recover(&from, None, None, &target, &with(&leaked)).unwrap_err();
        assert!(matches!(e, RecoverError::NeedsMaster(..)), "{at}：{e}");
        snapshot::recover(&from, None, None, &target, &with(&fresh)).unwrap();
    }
}

/// 怀疑泄露之后换主密钥，停在任何一步：什么都读得到，重新启动之后接着换完，没有旧的锁着的。
#[test]
fn a_crash_between_any_two_steps_of_changing_a_leaked_master_key_loses_nothing() {
    for at in 1..=3u8 {
        let mut w = World::new(2);
        let leaked = w.master();
        w.add("a", true);
        w.add("b", true);
        let mut all: Vec<_> = (0..3).map(|i| w.write(i, 9000)).collect();
        snapshot::take(&w.r().layer, &mut |_, _| true).unwrap();
        let next = keys::prepare_master(&w.r().meta, true).unwrap();
        let fresh = confirm(&w.r().meta, next);
        let finish = |l: &DataLayer| {
            encryption::upkeep(l);
            l.rewrite_copies_with(&mut |_, _| true).unwrap();
            w.clock.advance(Duration::from_secs(3600));
            l.reclaim().unwrap();
            snapshot::take(l, &mut |_, _| true).unwrap();
            encryption::upkeep(l);
            encryption::upkeep(l);
        };
        crash_at(&w, at, |l| {
            encryption::change_master(l, true).unwrap();
            finish(l);
        });
        w.start();
        assert!(w.r().problems.is_empty(), "{at}：{:?}", w.r().problems);
        w.assert_reads(&all);
        // 停下时两把里至少有一把在这台机器上打得开全部；接着做完。
        all.push(w.write(9, 5000));
        for _ in 0..2 {
            encryption::upkeep(&w.r().layer);
            w.rewrite();
            w.reclaim();
            snapshot::take(&w.r().layer, &mut |_, _| true).unwrap();
        }
        encryption::upkeep(&w.r().layer);
        let s = encryption::status(&w.r().meta).unwrap();
        assert_eq!(s.leak, None, "{at}：{s:?}");
        assert_eq!(s.master.current.unwrap().id, next, "{at}");
        assert!(s.master.pending.is_none(), "{at}");
        assert!(
            s.locations.iter().all(|l| l.behind.is_empty() && !l.leaked),
            "{at}"
        );
        let old = format!("\"locked_by\":\"{}\"", leaked.master_id());
        for name in ["a", "b"] {
            assert!(!found_in(&w.location_dir(name), old.as_bytes()), "{at}");
        }
        // 换一台机器，只有新的那把，全部读得到。
        w.stop();
        std::fs::remove_dir_all(&w.config).unwrap();
        w.start();
        assert_eq!(w.r().problems.len(), 2, "{at}");
        keys::import_master(&w.r().meta, &keys::text(&fresh)).unwrap();
        w.start();
        w.assert_reads(&all);
        w.assert_check_is_clean();
    }
}

/// 平常地换主密钥之后，只有新的那把，也打得开以前用旧的锁着的快照。
#[test]
fn an_older_snapshot_opens_with_the_newer_master_key() {
    let mut w = World::new(1);
    w.master();
    w.add("a", true);
    w.add("plain", false);
    w.write(1, 5000);
    let first = snapshot::take(&w.r().layer, &mut |_, _| true).unwrap();
    let next = keys::prepare_master(&w.r().meta, false).unwrap();
    let new = confirm(&w.r().meta, next);
    encryption::change_master(&w.r().layer, false).unwrap();
    snapshot::take(&w.r().layer, &mut |_, _| true).unwrap();
    // 有密钥文件的存储位置，和只有快照的。
    for at in ["a", "plain"] {
        let target = w.dir.path().join(format!("{at}.db"));
        let unlock = Unlock {
            dir: None,
            given: vec![new.clone()],
        };
        let from = sources(&[w.location_dir(at)]);
        snapshot::recover(&from, None, Some(&first.name), &target, &unlock).unwrap();
    }
}

/// 说出来的大小就是文件占的：加密的副本比内容多 64 字节，等着删除的、object 的记录已经没有了的也说得出。
#[test]
fn the_sizes_told_are_those_of_the_files_on_the_location() {
    let mut w = World::new(1);
    w.master();
    let a = w.add("a", true);
    let kept = w.write(1, 5000).0;
    let gone = w.write(2, 7000).0;
    let there = |w: &World| -> u64 {
        let files = w.object_files("a");
        files.iter().map(|f| f.metadata().unwrap().len()).sum()
    };
    let layer = w.r().layer.clone();
    let here = layer.survey().unwrap().locations[&a].clone();
    assert_eq!(here.replica_bytes, there(&w));
    layer.delete(gone).unwrap();
    let p = layer.pending_deletes().unwrap()[&a].clone();
    let left = layer.survey().unwrap().locations[&a].replica_bytes;
    assert_eq!(p.unsized_count, 0);
    assert!(p.bytes > 0);
    assert_eq!(left + p.bytes, there(&w));
    // 停用之后重写：换下来的那份是加密的，记的是它的大小。
    encryption::set_encrypted(&layer, "a", false).unwrap();
    w.rewrite();
    let p = layer.pending_deletes().unwrap()[&a].clone();
    let left = layer.survey().unwrap().locations[&a].replica_bytes;
    assert_eq!(p.unsized_count, 0);
    assert_eq!(left + p.bytes, there(&w));
    layer.delete(kept).unwrap();
    let p = layer.pending_deletes().unwrap()[&a].clone();
    assert_eq!((p.unsized_count, p.bytes), (0, there(&w)));
}
