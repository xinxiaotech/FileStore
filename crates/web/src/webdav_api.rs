//! WebDAV 的开关：运行中就能开关，记在这台机器的本机配置里，不进元数据库。

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::http::{Request, Response};
use crate::mounts_api::need_trusted;
use crate::params::need_post;
use crate::reply::R;
use crate::{Services, json};

/// 把开关记进本机配置。
type Record = Box<dyn Fn(bool) -> Result<(), String> + Send + Sync>;

/// `/dav/` 下的 WebDAV 现在开不开，和怎样记下来。
pub struct Webdav {
    on: AtomicBool,
    by_flag: bool,
    /// 本机配置里记着打开。
    recorded: AtomicBool,
    /// 拿着它改开关：两个请求同时到时，运行中的状态和记下的不会一个开一个关。
    record: Mutex<Record>,
}

impl Webdav {
    /// `by_flag`：启动参数里要求打开；`recorded`：本机配置里记着打开。有一个就打开。
    pub fn new(by_flag: bool, recorded: bool, record: Record) -> Self {
        Self {
            on: AtomicBool::new(by_flag || recorded),
            by_flag,
            recorded: AtomicBool::new(recorded),
            record: Mutex::new(record),
        }
    }

    pub fn on(&self) -> bool {
        self.on.load(Ordering::SeqCst)
    }

    pub fn by_flag(&self) -> bool {
        self.by_flag
    }

    /// 本机配置里记着打开：不带启动参数启动也会打开。
    pub fn recorded(&self) -> bool {
        self.recorded.load(Ordering::SeqCst)
    }

    /// 开或关。打开要先记得下来才打开；关闭总是立即生效，记不下来时返回原因。
    fn set(&self, on: bool) -> Result<(), String> {
        let record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        if !on {
            self.on.store(false, Ordering::SeqCst);
        }
        record(on)?;
        self.recorded.store(on, Ordering::SeqCst);
        self.on.store(on, Ordering::SeqCst);
        Ok(())
    }
}

/// 打开（`on=1`）或关闭（不给 `on`）WebDAV。关闭只管之后的请求，正在传的会传完。`not_recorded`：关掉了，但没能记下来的原因。
pub fn switch(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    let on = crate::params::flag(req, "on")?;
    let result = svc.webdav.set(on);
    if on {
        result.clone().map_err(|e| (409, e))?;
    }
    Ok(Response::json(
        200,
        json::object(&[
            ("on", svc.webdav.on().to_string()),
            ("not_recorded", json::opt_string(result.err().as_deref())),
        ]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turning_on_needs_the_record_and_turning_off_does_not() {
        let w = Webdav::new(false, false, Box::new(|_| Err("记不下来".into())));
        assert!(w.set(true).is_err());
        assert_eq!((w.on(), w.recorded()), (false, false));
        let w = Webdav::new(true, true, Box::new(|_| Err("记不下来".into())));
        assert!(w.set(false).is_err());
        assert!(!w.on(), "记不下来也要关掉");
        assert!(w.recorded(), "没有记下关掉，下次启动还会打开");
    }
    #[test]
    fn started_with_the_option_it_is_recorded_only_once_switched_on_here() {
        let w = Webdav::new(true, false, Box::new(|_| Ok(())));
        assert_eq!((w.on(), w.recorded()), (true, false));
        w.set(false).unwrap();
        assert_eq!((w.on(), w.recorded()), (false, false));
        w.set(true).unwrap();
        assert_eq!((w.on(), w.by_flag(), w.recorded()), (true, true, true));
    }
}
