//! 有一个段文件这次启动读不出来，之后又好了：经数据层一样不丢，删掉的不回来；删不掉的说明原因。

use std::path::PathBuf;
use std::time::Duration;

use super::encryption::{World, files};
use super::merging::{SEGMENTS, world};
use crate::clock::Clock as _;
use crate::data::{BlobId, MergeAsk};
use crate::locations;
use crate::placement::DesiredState;

/// 读不出来的一个段文件（用什么用户运行都一样）：原处换成打不开的东西；Windows 上是别的程序独占着它。
struct Cut {
    #[cfg(unix)]
    at: PathBuf,
    #[cfg(unix)]
    away: PathBuf,
    #[cfg(windows)]
    held: std::fs::File,
}

#[cfg(unix)]
impl Cut {
    fn new(world: &World, at: PathBuf) -> Self {
        let away = world.dir.path().join("away.seg");
        std::fs::rename(&at, &away).unwrap();
        std::os::unix::fs::symlink(&at, &at).unwrap();
        Self { at, away }
    }
    fn heal(self) {
        std::fs::remove_file(&self.at).unwrap();
        std::fs::rename(&self.away, &self.at).unwrap();
    }
}

#[cfg(windows)]
impl Cut {
    fn new(_: &World, at: PathBuf) -> Self {
        use std::os::windows::fs::OpenOptionsExt as _;
        let mut o = std::fs::OpenOptions::new();
        let held = o.read(true).share_mode(0).open(at).unwrap();
        Self { held }
    }
    fn heal(self) {
        drop(self.held);
    }
}

impl World {
    fn segments(&self, name: &str) -> Vec<PathBuf> {
        let mut all = files(&self.location_dir(name).join("segment"));
        all.retain(|f| f.extension().is_some_and(|e| e == "seg"));
        all
    }

    /// 重新启动，这次 `at` 读不出来。
    fn restart_without(&mut self, at: PathBuf) -> Cut {
        self.stop();
        let cut = Cut::new(self, at);
        self.start();
        assert!(self.r().problems.is_empty());
        cut
    }

    /// 又读得出来了，重新启动。
    fn restart_with(&mut self, cut: Cut) {
        self.stop();
        cut.heal();
        self.start();
        assert!(self.r().problems.is_empty());
    }

    fn desire(&self, name: &str, to: DesiredState) {
        locations::set_desired(&self.r().meta, name, to).unwrap();
        self.r().live.invalidate();
    }

    /// 把一半副本从 `from` 搬到 `to`，搬走的删掉：没有搬的还在用，段文件都留着。
    fn move_half(&self, from: &str, to: &str) {
        self.desire(to, DesiredState::Enabled);
        self.desire(from, DesiredState::Drained);
        let l = &self.r().layer;
        l.reconcile_with(&mut |done, all| done * 2 < all).unwrap();
        self.desire(from, DesiredState::Enabled);
        assert!(self.reclaim() > 0);
        assert!(self.copies_on(from) > 0 && self.copies_on(to) > 0);
    }

    /// 把全部副本从 `from` 搬到 `to`，搬走的删掉。
    fn move_all(&self, from: &str, to: &str) {
        self.desire(to, DesiredState::Enabled);
        self.desire(from, DesiredState::Drained);
        for _ in 0..3 {
            self.r().layer.reconcile().unwrap();
            self.reclaim();
        }
    }

    fn merge_everything(&self) {
        self.look();
        let how = MergeAsk::Now(None);
        self.r().layer.merge_with(how, &mut |_, _| true).unwrap();
    }

    fn copies_on(&self, name: &str) -> i64 {
        let sql =
            "SELECT COUNT(*) FROM replica r JOIN location l USING(location_id) WHERE l.name=?1";
        let one = |c: &mut rusqlite::Connection| Ok(c.query_row(sql, [name], |r| r.get(0))?);
        self.r().meta.with(one).unwrap()
    }

    fn waiting(&self) -> u64 {
        self.r().layer.pending_delete_count().unwrap()
    }
}

type File = (BlobId, Vec<u8>);

fn two_locations() -> (World, Vec<File>) {
    let mut w = world(1);
    w.add_with("a", SEGMENTS, false);
    w.add_with("b", SEGMENTS, false);
    w.desire("b", DesiredState::Drained);
    let all: Vec<File> = (0..48).map(|i| w.write(i, 9000)).collect();
    assert!(w.copies_on("a") > 0 && w.copies_on("b") == 0);
    (w, all)
}

/// 从 a 搬走、删掉了的，记着删除的那个段文件读不出来时又搬回 a；之后它又读得出来，删除不能算到新的
/// 那份上。哪个段文件读不出来都试；那次启动里合并过也一样。
#[test]
fn what_is_placed_again_while_a_segment_is_unreadable_is_not_lost_when_it_is_back() {
    let mut tried = 0;
    for merge in [false, true] {
        for k in 0..40 {
            let (mut w, all) = two_locations();
            w.move_half("a", "b");
            w.start();
            let Some(at) = w.segments("a").get(k).cloned() else {
                break;
            };
            let cut = w.restart_without(at);
            w.move_all("b", "a");
            if merge {
                w.merge_everything();
            }
            w.restart_with(cut);
            tried += 1;
            w.reclaim();
            w.assert_reads(&all);
            w.assert_check_is_clean();
            w.merge_everything();
            w.start();
            w.assert_reads(&all);
        }
    }
    assert!(tried >= 8, "{tried}");
}

/// 读不出来的时候删掉的：待删除的记录留着，又读得出来之后删得掉，内容不留在盘上。
#[test]
fn what_is_deleted_while_a_segment_is_unreadable_does_not_come_back() {
    let mut kept = 0;
    for k in 0..40 {
        let (mut w, all) = two_locations();
        w.start();
        let Some(at) = w.segments("a").get(k).cloned() else {
            break;
        };
        let cut = w.restart_without(at);
        let (gone, stay) = all.split_at(all.len() / 2);
        gone.iter().for_each(|(id, _)| w.remove(*id));
        w.reclaim();
        let left = w.waiting();
        kept += u32::from(left > 0);
        w.merge_everything();
        w.restart_with(cut);
        w.reclaim();
        assert_eq!(w.waiting(), 0);
        w.assert_reads(stay);
        stay.iter().for_each(|(id, _)| w.remove(*id));
        w.reclaim();
        w.merge_everything();
        assert!(!w.shows_plaintext("a"), "第 {k} 个：删掉的内容还在");
    }
    assert!(kept >= 3, "{kept}");
}

/// 一直删不掉的说明原因、从什么时候起；一次没有删成不说。别的照常删，又读得出来之后删掉，不再说。
#[test]
fn why_old_files_stay_is_told_until_they_can_be_deleted() {
    let (mut w, all) = two_locations();
    w.start();
    let at = w.segments("a")[1].clone();
    let file = at.file_name().unwrap().to_str().unwrap().to_string();
    let cut = w.restart_without(at);
    all.iter().for_each(|(id, _)| w.remove(*id));
    let before = w.waiting();
    let a = locations::by_name(&w.r().meta, "a").unwrap().id;
    let problem = |w: &World| {
        let all = w.r().layer.pending_deletes().unwrap();
        all.get(&a).and_then(|p| p.problem.clone())
    };
    w.clock.advance(Duration::from_secs(3600));
    let since = w.clock.now().0;
    let r = w.r().layer.reclaim_with(&mut |_, _| true).unwrap();
    let left = w.waiting();
    assert!(r.removed > 0 && left > 0 && r.removed as u64 + left == before);
    let failed = &r.failed[0];
    assert_eq!((r.failed.len(), failed.count as u64), (1, left));
    assert!(
        failed.location == "a" && failed.why.contains(&file),
        "{r:?}"
    );
    assert_eq!(problem(&w), None, "只有一次");
    // 马上再来一次也不算“一直”。
    w.r().layer.retry_deletes();
    w.r().layer.reclaim().unwrap();
    assert_eq!(problem(&w), None);
    assert_eq!(w.reclaim(), 0);
    let p = problem(&w).unwrap();
    assert!(p.why.contains(&file), "{p:?}");
    assert_eq!(p.since_ms, since);
    let said = p.text(w.clock.now().0);
    assert!(
        said.contains("1 小时") && said.contains(&file) && said.contains("强制移除"),
        "{said}"
    );
    // 移除时说的是同一句。
    w.desire("a", DesiredState::Drained);
    let e = locations::remove(&w.r().meta, "a", false);
    let e = e.unwrap_err().to_string();
    assert!(e.contains(&p.why) && e.contains("强制移除"), "{e}");
    // 重新启动之后还记得，从什么时候起也没有变。
    w.start();
    assert_eq!(problem(&w).unwrap(), p);
    w.restart_with(cut);
    assert_eq!(w.reclaim() as u64, left);
    assert_eq!((w.waiting(), problem(&w)), (0, None));
}
