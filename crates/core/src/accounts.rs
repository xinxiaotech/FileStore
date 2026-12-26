//! 这台机器上的用户和组：名字和数字互相查。元数据库里只存数字。

/// 不能当 uid、gid 的数：系统调用里它表示“不改”。
const RESERVED: u32 = u32::MAX;

/// 一对 uid、gid，和它们在这台机器上的名字（没有这个用户或组时是 `None`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub uid: u32,
    pub gid: u32,
    pub user: Option<String>,
    pub group: Option<String>,
}

impl Named {
    pub fn of((uid, gid): (u32, u32)) -> Self {
        Named {
            uid,
            gid,
            user: os::user_name(uid),
            group: os::group_name(gid),
        }
    }
}

impl std::fmt::Display for Named {
    /// `1000:1000（user:user）`；查不到的名字写成问号，两个都查不到就只写数字。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.uid, self.gid)?;
        if self.user.is_some() || self.group.is_some() {
            let name = |n: &Option<String>| n.clone().unwrap_or_else(|| "?".into());
            write!(f, "（{}:{}）", name(&self.user), name(&self.group))?;
        }
        Ok(())
    }
}

/// 运行这个进程的用户；Windows 上没有 uid，是 `None`。
pub fn current() -> Option<(u32, u32)> {
    os::current()
}

/// `用户` 或 `用户:组`，各写成数字或名字。没有写组时第二个是 `None`。
pub fn parse(s: &str) -> Result<(u32, Option<u32>), String> {
    let s = s.trim();
    let (user, group) = match s.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (s, None),
    };
    let uid = match number(user)? {
        Some(n) => n,
        None => os::user(user)?.0,
    };
    let gid = match group {
        None => None,
        Some(g) => Some(match number(g)? {
            Some(n) => n,
            None => os::group(g)?,
        }),
    };
    Ok((uid, gid))
}

/// 同 [`parse`]，没有写组时补上：写的是用户名就用这个用户的主要组，写的是数字就用同一个数字。
pub fn parse_with_group(s: &str) -> Result<(u32, u32), String> {
    let (uid, gid) = parse(s)?;
    let gid = match gid {
        Some(g) => g,
        None if number(s.trim())?.is_some() => uid,
        None => os::user(s.trim())?.1,
    };
    Ok((uid, gid))
}

/// 全是数字的当数字，不当名字；太大的报错。
fn number(s: &str) -> Result<Option<u32>, String> {
    if s.is_empty() {
        return Err("要写成 UID:GID，或者用户名、用户名:组名".into());
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    match s.parse() {
        Ok(n) if n != RESERVED => Ok(Some(n)),
        _ => Err(format!("{s} 太大，不能当 uid 或 gid")),
    }
}

#[cfg(unix)]
mod os {
    use std::ffi::{CStr, CString};

    pub fn current() -> Option<(u32, u32)> {
        Some((
            rustix::process::geteuid().as_raw(),
            rustix::process::getegid().as_raw(),
        ))
    }

    /// 反复调用 `get…_r`，缓冲不够就加大；没有这一项或者查不了时是 `None`。
    fn look_up<T, R>(
        call: impl Fn(*mut T, *mut libc::c_char, usize, *mut *mut T) -> libc::c_int,
        read: impl Fn(&T) -> R,
    ) -> Option<R> {
        let mut buffer: Vec<libc::c_char> = vec![0; 1024];
        loop {
            let mut entry = std::mem::MaybeUninit::<T>::uninit();
            let mut found = std::ptr::null_mut();
            let code = call(
                entry.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            );
            if code == libc::ERANGE && buffer.len() < 1 << 20 {
                let doubled = buffer.len() * 2;
                buffer.resize(doubled, 0);
                continue;
            }
            // SAFETY: 成功并且找到时 `found` 指向上面填好的 `entry`，里面的指针指向还在的 `buffer`。
            return (code == 0 && !found.is_null()).then(|| read(unsafe { &*found }));
        }
    }

    fn text(p: *const libc::c_char) -> String {
        // SAFETY: 只用在 `look_up` 刚填好的项的名字上，以零结尾。
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }

    // SAFETY（下面四处）：各指针来自 `look_up`，长度就是缓冲的长度；名字以零结尾。
    pub fn user_name(uid: u32) -> Option<String> {
        look_up(
            |e, b, n, f| unsafe { libc::getpwuid_r(uid, e, b, n, f) },
            |e: &libc::passwd| text(e.pw_name),
        )
    }

    pub fn group_name(gid: u32) -> Option<String> {
        look_up(
            |e, b, n, f| unsafe { libc::getgrgid_r(gid, e, b, n, f) },
            |e: &libc::group| text(e.gr_name),
        )
    }

    /// 用户的 uid 和主要组的 gid。
    pub fn user(name: &str) -> Result<(u32, u32), String> {
        let missing = || format!("这台机器上没有用户 {name}");
        let c = CString::new(name).map_err(|_| missing())?;
        look_up(
            |e, b, n, f| unsafe { libc::getpwnam_r(c.as_ptr(), e, b, n, f) },
            |e: &libc::passwd| (e.pw_uid, e.pw_gid),
        )
        .ok_or_else(missing)
    }

    pub fn group(name: &str) -> Result<u32, String> {
        let missing = || format!("这台机器上没有组 {name}");
        let c = CString::new(name).map_err(|_| missing())?;
        look_up(
            |e, b, n, f| unsafe { libc::getgrnam_r(c.as_ptr(), e, b, n, f) },
            |e: &libc::group| e.gr_gid,
        )
        .ok_or_else(missing)
    }
}

#[cfg(not(unix))]
mod os {
    const ONLY_NUMBERS: &str = "Windows 上没有 uid、gid，这里只能写数字，例如 1000:1000";

    pub fn current() -> Option<(u32, u32)> {
        None
    }
    pub fn user_name(_: u32) -> Option<String> {
        None
    }
    pub fn group_name(_: u32) -> Option<String> {
        None
    }
    pub fn user(_: &str) -> Result<(u32, u32), String> {
        Err(ONLY_NUMBERS.into())
    }
    pub fn group(_: &str) -> Result<u32, String> {
        Err(ONLY_NUMBERS.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_need_no_account() {
        assert_eq!(parse("1234:5678"), Ok((1234, Some(5678))));
        assert_eq!(parse(" 42 "), Ok((42, None)));
        assert_eq!(parse_with_group("42"), Ok((42, 42)));
        assert_eq!(parse_with_group("42:7"), Ok((42, 7)));
        for bad in ["", ":", "1:", ":1", "4294967295", "99999999999", "1:2:3"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn names_are_looked_up_on_this_machine() {
        // uid 0 哪里都叫 root；它的组在 Linux 上叫 root，在 macOS 上叫 wheel。
        let root = Named::of((0, 0));
        assert_eq!(root.user.as_deref(), Some("root"));
        let group = root.group.clone().unwrap();
        assert_eq!(parse("root"), Ok((0, None)));
        assert_eq!(parse_with_group("root"), Ok((0, 0)));
        assert_eq!(parse(&format!("7:{group}")), Ok((7, Some(0))));
        assert_eq!(root.to_string(), format!("0:0（root:{group}）"));

        let nobody = Named::of((3_999_999_999, 3_999_999_998));
        assert_eq!(nobody.to_string(), "3999999999:3999999998");
        assert!(parse("no-such-user-here").unwrap_err().contains("没有用户"));
        assert!(parse("0:no-such-group").unwrap_err().contains("没有组"));
        assert!(parse("a\0b").is_err());
    }
}
