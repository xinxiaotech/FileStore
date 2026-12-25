//! 等着真正删除的文件：各存储位置上有多少、什么时候删，和“现在就删”（取消宽限期）。

use std::collections::BTreeMap;
use std::time::Duration;

use rusqlite::{OptionalExtension, params};

use super::replica_stream::id_at;
use super::{DataError, DataLayer, ts};
use crate::storage::LocationId;

/// 恢复后保护期间要“现在就删”时的回答。
pub const NOTHING_DELETED_WHILE_HELD: &str =
    "恢复后保护期间不删除任何文件：检查做完、保护解除之后再删";

/// 一个存储位置上等着删除的文件。进行中的写入和复制的登记不算：它们做成了就是副本，不会删。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingDeletes {
    pub count: usize,
    /// 其中说得出大小的一共多大。
    pub bytes: u64,
    /// 说不出大小的份数：没有删掉的测速数据。
    pub unsized_count: usize,
    /// 最早、最晚的什么时候可以删（毫秒）。已经过了的在等下一次回收，或者等存储位置上线。
    pub first_due_ms: u64,
    pub last_due_ms: u64,
    /// 其中有一直删不掉的：原因，从什么时候起。
    pub problem: Option<DeleteProblem>,
}

/// 一个存储位置上有旧数据一直删不掉。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteProblem {
    /// 最近一次为什么没有删成：驱动说的。
    pub why: String,
    /// 第一次没有删成是什么时候（毫秒），之后没有全都删成过。
    pub since_ms: u64,
}

impl DeleteProblem {
    /// 给人看的一句，说明可以做什么。命令行、网页、不能移除的原因里都是这一句。
    pub fn text(&self, now_ms: u64) -> String {
        format!(
            "有的删不掉，已经 {}：{}。把它说的文件或者盘弄好，之后自己会删掉；弄不好就先排空这个存储位置，再强制移除",
            crate::util::elapsed(self.since_ms, now_ms),
            self.why
        )
    }
}

/// `loc` 上有没有一直删不掉的。只记着、已经没有要删的了的不算。
pub(crate) fn delete_problem(
    c: &rusqlite::Connection,
    loc: LocationId,
) -> Result<Option<DeleteProblem>, DataError> {
    let sql = "SELECT delete_problem, delete_problem_since FROM location l
               WHERE location_id=?1 AND delete_problem IS NOT NULL AND delete_problem_again=1
                 AND EXISTS (SELECT 1 FROM reclaim_queue g
                             WHERE g.location_id=l.location_id AND g.claimed=1)";
    let found = c.query_row(sql, params![loc.0.as_slice()], |r| {
        Ok(DeleteProblem {
            why: r.get(0)?,
            since_ms: r.get::<_, i64>(1)?.max(0) as u64,
        })
    });
    Ok(found.optional()?)
}

impl DataLayer {
    /// 不再用的数据留多久才删（宽限期），让正在读它们的读完。
    pub fn reclaim_grace(&self) -> Duration {
        self.options.reclaim_grace
    }

    /// 各存储位置上等着删除的文件；没有的不在里面。
    pub fn pending_deletes(&self) -> Result<BTreeMap<LocationId, PendingDeletes>, DataError> {
        self.meta.read(|c| {
            let mut stmt = c.prepare(
                "SELECT g.location_id, COUNT(*), COALESCE(SUM(g.file_size), 0),
                        SUM(g.file_size IS NULL), MIN(g.due_at), MAX(g.due_at)
                 FROM reclaim_queue g WHERE g.lease = 0 GROUP BY g.location_id",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = BTreeMap::new();
            while let Some(r) = rows.next()? {
                let n = |i| Ok::<_, DataError>(r.get::<_, i64>(i)?.max(0) as u64);
                out.insert(
                    LocationId(id_at(r, 0)?),
                    PendingDeletes {
                        count: n(1)? as usize,
                        bytes: n(2)?,
                        unsized_count: n(3)? as usize,
                        first_due_ms: n(4)?,
                        last_due_ms: n(5)?,
                        problem: None,
                    },
                );
            }
            for (l, p) in &mut out {
                p.problem = delete_problem(c, *l)?;
            }
            Ok(out)
        })
    }

    /// 取消宽限期：把等着删除的都改成现在到期，返回改了几条，之后的一次回收就会删掉它们。正在读
    /// 它们的程序会读到错误。`only`：只改这个存储位置上的。`until`：只改到期不晚于这个时间（毫秒）
    /// 的，也就是调用方列出来过的那些（给列出时最晚的 [`PendingDeletes::last_due_ms`]），之后才删掉的
    /// 照常留够宽限期；不给就是现在等着的全部。进行中的写入和复制的登记不动；读不到的存储位置上的也
    /// 不动，删不了。恢复后保护期间一个文件也不能删，拒绝。
    pub fn end_grace_now(
        &self,
        only: Option<LocationId>,
        until: Option<u64>,
    ) -> Result<usize, DataError> {
        if self.recovery_hold()?.is_some() {
            return Err(DataError::NotNow(NOTHING_DELETED_WHILE_HELD.into()));
        }
        let absent = self.absent_locations();
        if only.is_some_and(|l| absent.contains(&l)) {
            return Err(DataError::NotNow(
                "这个存储位置现在离线，删不了：上线之后会自动删".into(),
            ));
        }
        let now = ts(self.clock.now());
        let until = until.map_or(i64::MAX, |t| i64::try_from(t).unwrap_or(i64::MAX));
        let at: Vec<LocationId> = match only {
            Some(l) => vec![l],
            None => self
                .view
                .locations()
                .into_iter()
                .map(|l| l.id)
                .filter(|l| !absent.contains(l))
                .collect(),
        };
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let mut changed = 0;
            for l in at {
                changed += tx.execute(
                    "UPDATE reclaim_queue SET due_at=?2
                     WHERE location_id=?1 AND lease=0 AND claimed=0 AND due_at > ?2 AND due_at <= ?3",
                    params![l.0.as_slice(), now, until],
                )?;
            }
            tx.commit()?;
            Ok(changed)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::storage::StorageError;
    use crate::storage::memory::Op;
    use crate::testkit::multi_location::{Multi, copies, copies_min, lid};

    /// 建一个 6 字节的 blob 再删掉：每份副本一条待删除的记录。
    fn write_and_delete(m: &Multi) {
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, b"abcdef").unwrap();
        m.flush(id).unwrap();
        m.layer.delete(id).unwrap();
    }

    #[test]
    fn deleted_files_wait_for_the_grace_period_unless_told_not_to() {
        let m = Multi::new(2, copies(2));
        write_and_delete(&m);
        let pending = m.layer.pending_deletes().unwrap();
        let p = &pending[&lid(0)];
        // object 的记录已经没有了，大小登记时记下了。
        assert_eq!((pending.len(), p.count), (2, 1));
        let there: u64 = m.controls[0]
            .object_ids()
            .iter()
            .map(|id| m.controls[0].read_directly(*id).unwrap().len() as u64)
            .sum();
        assert_eq!((p.bytes, p.unsized_count), (there, 0));
        assert_eq!(p.first_due_ms, p.last_due_ms);
        assert_eq!(m.layer.reclaim().unwrap(), 0, "宽限期还没有过");
        // 只要一个存储位置现在就删。
        assert_eq!(m.layer.end_grace_now(Some(lid(0)), None).unwrap(), 1);
        assert_eq!(m.layer.reclaim().unwrap(), 1);
        assert_eq!(m.controls[0].object_count(), 0);
        assert_eq!(m.controls[1].object_count(), 1);
        assert_eq!(m.layer.end_grace_now(None, None).unwrap(), 1);
        assert_eq!(
            m.layer.end_grace_now(None, None).unwrap(),
            0,
            "没有还要等的了"
        );
        assert_eq!(m.layer.reclaim().unwrap(), 1);
        assert!(m.layer.pending_deletes().unwrap().is_empty());
        m.check_consistent().unwrap();
    }

    #[test]
    fn a_write_in_progress_is_not_waiting_to_be_deleted_and_keeps_its_lease() {
        let m = Multi::new(2, copies_min(2, 1));
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, b"abcdef").unwrap();
        m.controls[1].hold(Op::Put);
        m.layer.flush(id).unwrap();
        m.controls[1].wait_held(1);
        assert_eq!(m.layer.pending_delete_count().unwrap(), 1);
        assert!(m.layer.pending_deletes().unwrap().is_empty());
        assert_eq!(m.layer.end_grace_now(None, None).unwrap(), 0);
        assert_eq!(m.layer.reclaim().unwrap(), 0);
        m.controls[1].release(Op::Put);
        m.layer.wait_background_writes();
        assert_eq!(m.controls[1].object_count(), 1);
        m.check_consistent().unwrap();
    }

    #[test]
    fn nothing_is_hurried_where_the_location_is_offline() {
        let m = Multi::new(2, copies(2));
        write_and_delete(&m);
        m.edit_location(1, |l| l.observed = crate::placement::ObservedState::Offline);
        assert!(m.layer.end_grace_now(Some(lid(1)), None).is_err());
        assert_eq!(m.layer.end_grace_now(None, None).unwrap(), 1);
        m.clock.advance(Duration::from_secs(1));
        let pending = m.layer.pending_deletes().unwrap();
        assert!(pending[&lid(0)].first_due_ms < pending[&lid(1)].first_due_ms);
    }

    /// 正在读的时候内容被换掉、旧的 object 不等宽限期就删了：读到换过之后的内容，不是错误。
    #[test]
    fn a_read_in_progress_survives_when_what_it_reads_is_replaced_and_deleted_now() {
        let m = Multi::new(1, copies(1));
        let id = m.layer.create().unwrap();
        m.layer.write_at(id, 0, b"abcdef").unwrap();
        m.flush(id).unwrap();
        let held = m.controls[0].hold_until_dropped(Op::Get);
        let read = std::thread::scope(|s| {
            let reader = s.spawn(|| m.layer.read_at(id, 0, 6));
            m.controls[0].wait_held(1);
            m.layer.truncate(id, 0).unwrap();
            m.layer.write_at(id, 0, b"ghijkl").unwrap();
            m.flush(id).unwrap();
            m.layer.end_grace_now(None, None).unwrap();
            assert_eq!(m.layer.reclaim().unwrap(), 1);
            drop(held);
            reader.join().unwrap()
        });
        assert_eq!(read.unwrap(), b"ghijkl");
        m.check_consistent().unwrap();
    }

    /// 看过列出的再确认：这期间才删掉的不在列出的里面，照常留够宽限期。
    #[test]
    fn only_what_was_listed_is_hurried() {
        let m = Multi::new(1, copies(1));
        write_and_delete(&m);
        let listed = m.layer.pending_deletes().unwrap()[&lid(0)].clone();
        m.clock.advance(Duration::from_secs(1));
        write_and_delete(&m);
        let until = Some(listed.last_due_ms);
        assert_eq!(m.layer.end_grace_now(None, until).unwrap(), 1);
        assert_eq!(m.layer.reclaim().unwrap(), 1);
        let left = m.layer.pending_deletes().unwrap()[&lid(0)].clone();
        assert_eq!(left.count, 1);
        assert!(left.first_due_ms > listed.last_due_ms);
        assert_eq!(m.layer.end_grace_now(Some(lid(0)), until).unwrap(), 0);
        assert_eq!(m.controls[0].object_count(), 1);
        m.layer.end_grace_now(None, None).unwrap();
        assert_eq!(m.layer.reclaim().unwrap(), 1);
        m.check_consistent().unwrap();
    }

    /// 一直删不掉的歇得越来越久，别的照常删；用户要求回收、重新接入时马上再试；删掉了就不再说。
    #[test]
    fn what_cannot_be_deleted_is_tried_less_and_less_often_and_the_rest_is_deleted() {
        let m = Multi::new(1, copies(1));
        write_and_delete(&m);
        let stuck = m.controls[0].object_ids()[0];
        let wrong = || Some(StorageError::Transient("读不出来".into()));
        m.controls[0].fail_deleting(stuck, wrong());
        let reclaim = || m.layer.reclaim_with(&mut |_, _| true).unwrap();
        let problem = || {
            let all = m.layer.pending_deletes().unwrap();
            all.get(&lid(0)).and_then(|p| p.problem.clone())
        };
        m.clock.advance(Duration::from_secs(3600));
        // 和常驻进程一样每分钟一次，一天：试了几次。
        let (mut tried, mut last_hour) = (0, 0);
        for minute in 0..24 * 60 {
            let n = reclaim().failed.iter().map(|f| f.count).sum::<usize>();
            tried += n;
            last_hour += if minute >= 23 * 60 { n } else { 0 };
            assert_eq!(problem().is_some(), tried >= 2, "第 {minute} 分钟");
            m.clock.advance(Duration::from_secs(60));
        }
        assert!((24..40).contains(&tried) && last_hour == 1, "{tried}");
        // 新来的不跟着歇。
        write_and_delete(&m);
        m.clock.advance(Duration::from_secs(600));
        m.layer.retry_deletes();
        assert_eq!(reclaim().removed, 1);
        assert_eq!(reclaim().failed, [], "歇着");
        write_and_delete(&m);
        m.layer.end_grace_now(None, None).unwrap();
        assert_eq!(reclaim().removed, 1, "歇着的时候也删别的");
        assert!(problem().is_some(), "删掉了别的，它还在");
        // 好了，用户要求回收。
        m.controls[0].fail_deleting(stuck, None);
        assert_eq!(reclaim().removed, 0);
        m.layer.retry_deletes();
        assert_eq!((reclaim().removed, problem()), (1, None));
        // 之后又有一次没有删成，是新的一回事。
        write_and_delete(&m);
        let again = m.controls[0].object_ids()[0];
        m.controls[0].fail_deleting(again, wrong());
        m.clock.advance(Duration::from_secs(3600));
        assert_eq!((reclaim().failed.len(), problem()), (1, None));
        m.controls[0].fail_deleting(again, None);
        m.clock.advance(Duration::from_secs(60));
        assert_eq!((reclaim().removed, problem()), (1, None));
    }
}
