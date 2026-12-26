//! 网页上的“自动启动”：看登记，和把正在运行的这个登记上。
//!
//! 登记只写给下次登录用的，不停止也不启动什么：正在运行的就是占着元数据库的这一个。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use filestore_web::{Registered, ServiceControl, ServiceState};

use super::{Installed, Login, os, plan};

pub(crate) struct FromWeb {
    db: PathBuf,
    /// 两个请求同时到时，一个一个来。
    turn: Mutex<()>,
}

impl FromWeb {
    pub(crate) fn new(db: &Path) -> Self {
        Self {
            db: std::path::absolute(db).unwrap_or_else(|_| db.into()),
            turn: Mutex::new(()),
        }
    }

    fn describe(&self, i: Installed) -> Result<Registered, String> {
        let listen = i.plan.value("--listen").unwrap_or_default();
        let db = i.plan.db().unwrap_or(Path::new(""));
        let other = (db != self.db).then(|| db.display().to_string());
        Ok(Registered {
            boot: i.boot,
            place: os::place()?,
            log: os::log_hint()?,
            boot_command: (os::can_boot() && !i.boot && other.is_none()).then(|| {
                format!(
                    "filestore --db {} service install --boot --listen {}",
                    shell(&db.display().to_string()),
                    shell(listen)
                )
            }),
            listen: listen.into(),
            missing_program: (!Path::new(&i.plan.program).exists()).then_some(i.plan.program),
            other_db: other,
        })
    }
}

/// 粘贴到 shell 里还是一个词。
fn shell(s: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "/._-:".contains(c);
    match !s.is_empty() && s.chars().all(plain) {
        true => s.into(),
        false => format!("'{}'", s.replace('\'', r"'\''")),
    }
}

impl ServiceControl for FromWeb {
    fn state(&self) -> Result<ServiceState, String> {
        if let Some(i) = os::read()? {
            return Ok(ServiceState::Registered(self.describe(i)?));
        }
        Ok(match os::check_here() {
            Ok(()) => ServiceState::NotRegistered,
            Err(why) => ServiceState::Unsupported(why),
        })
    }

    fn register(&self, listen: &str, webdav: bool, login: Option<String>) -> Result<(), String> {
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        if os::read()?.is_some() {
            return Err("已经登记过了".into());
        }
        os::check_here()?;
        let login = login.map_or(Login::None, Login::New);
        let new = Installed {
            plan: plan(&self.db, listen, webdav, &login)?,
            boot: false,
        };
        os::write(&new).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::shell;

    #[test]
    fn what_is_shown_can_be_pasted() {
        assert_eq!(shell("/home/user/数据.db"), "/home/user/数据.db");
        assert_eq!(shell("[::1]:8080"), "'[::1]:8080'");
        assert_eq!(shell("a b's"), r"'a b'\''s'");
    }
}
