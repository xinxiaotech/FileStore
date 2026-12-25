//! 有一个段文件这次启动读不出来，之后又好了：经数据层一样不丢，删掉的不回来。

use std::path::PathBuf;

use super::encryption::{World, files};
use super::merging::{SEGMENTS, world};
use crate::data::{BlobId, MergeAsk};
use crate::locations;
use crate::placement::DesiredState;

/// 读不出来的一个段文件：原处换成打不开的东西（用什么用户运行都一样）。
struct Cut {
    at: PathBuf,
    away: PathBuf,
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
        let away = self.dir.path().join("away.seg");
        std::fs::rename(&at, &away).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&at, &at).unwrap();
        #[cfg(not(unix))]
        std::fs::create_dir(&at).unwrap();
        self.start();
        assert!(self.r().problems.is_empty());
        Cut { at, away }
    }

    /// 又读得出来了，重新启动。
    fn restart_with(&mut self, cut: Cut) {
        self.stop();
        #[cfg(unix)]
        std::fs::remove_file(&cut.at).unwrap();
        #[cfg(not(unix))]
        std::fs::remove_dir(&cut.at).unwrap();
        std::fs::rename(&cut.away, &cut.at).unwrap();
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
