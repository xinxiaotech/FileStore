//! 后台事件：常驻进程记下的一句句话（调和改动了什么、检查发现了什么、哪里出错了），带着记下的
//! 时间。打开时给了元数据库的，记在元数据库里，常驻进程重启后还在；只留最近的 [`KEEP`] 条。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use rusqlite::params;

use crate::meta::Meta;

/// 留多少条后台事件。
pub const KEEP: usize = 500;

/// 一条后台事件：记下的时间（毫秒）和那句话。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub at_ms: u64,
    pub text: String,
}

#[derive(Default)]
pub struct Events {
    list: Mutex<VecDeque<Event>>,
    store: Option<Arc<Meta>>,
}

impl Events {
    /// 记在元数据库里的后台事件：读出之前留下的。
    pub fn open(meta: Arc<Meta>) -> Result<Self, crate::data::DataError> {
        let list = meta.with(|c| {
            let mut stmt = c.prepare("SELECT at, text FROM event ORDER BY id DESC LIMIT ?1")?;
            let rows = stmt.query_map(params![KEEP as i64], |r| {
                Ok(Event {
                    at_ms: r.get::<_, i64>(0)? as u64,
                    text: r.get(1)?,
                })
            })?;
            let mut v = rows.collect::<Result<VecDeque<_>, _>>()?;
            v.make_contiguous().reverse();
            Ok(v)
        })?;
        Ok(Self {
            list: Mutex::new(list),
            store: Some(meta),
        })
    }

    /// 记下一条。记不进元数据库时只留在内存里，并在标准错误上说一句。
    pub fn push(&self, text: String) {
        let at_ms = crate::util::now_ms();
        if let Some(meta) = &self.store {
            let saved = meta.with(|c| {
                let tx = c.transaction()?;
                tx.execute(
                    "INSERT INTO event(at, text) VALUES (?1, ?2)",
                    params![at_ms as i64, text],
                )?;
                tx.execute(
                    "DELETE FROM event WHERE id <= (SELECT MAX(id) FROM event) - ?1",
                    params![KEEP as i64],
                )?;
                tx.commit()?;
                Ok(())
            });
            if let Err(e) = saved {
                eprintln!("后台事件没能记进元数据库：{e}");
            }
        }
        let mut list = self.list.lock().unwrap_or_else(|e| e.into_inner());
        list.push_back(Event { at_ms, text });
        while list.len() > KEEP {
            list.pop_front();
        }
    }

    /// 程序错误这类可能一直重复的（页面隔几秒取一次数据）：一小时内记过同样的就不再记。
    /// 返回这次记了没有。
    pub fn push_crash(&self, text: String) -> bool {
        let since = crate::util::now_ms().saturating_sub(crate::util::HOUR_MS);
        let said = |e: &Event| e.at_ms >= since && e.text == text;
        let new = !self.list().iter().any(said);
        if new {
            self.push(text);
        }
        new
    }

    /// 留着的事件，旧的在前。
    pub fn list(&self) -> Vec<Event> {
        let list = self.list.lock().unwrap_or_else(|e| e.into_inner());
        list.iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_crash_is_recorded_once_an_hour() {
        let events = Events::open(Arc::new(Meta::open_memory().unwrap())).unwrap();
        assert!(events.push_crash("调和".into()));
        assert!(!events.push_crash("调和".into()));
        assert!(events.push_crash("回收".into()));
        events.list.lock().unwrap()[0].at_ms -= crate::util::HOUR_MS + 1;
        assert!(events.push_crash("调和".into()));
        assert_eq!(events.list().len(), 3);
    }

    #[test]
    fn events_survive_reopening_and_only_the_latest_are_kept() {
        let meta = Arc::new(Meta::open_memory().unwrap());
        let events = Events::open(meta.clone()).unwrap();
        for i in 0..KEEP + 3 {
            events.push(format!("第 {i} 条"));
        }
        assert_eq!(events.list().len(), KEEP);
        let again = Events::open(meta.clone()).unwrap();
        let list = again.list();
        assert_eq!(list.len(), KEEP);
        assert_eq!(list[0].text, "第 3 条");
        assert_eq!(list.last().unwrap().text, format!("第 {} 条", KEEP + 2));
        let rows: i64 = meta
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM event", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(rows, KEEP as i64);
        // 不给元数据库的只在内存里。
        let mem = Events::default();
        mem.push("只在内存里".into());
        assert_eq!(mem.list().len(), 1);
    }
}
