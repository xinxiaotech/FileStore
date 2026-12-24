//! 系统的挂载表：一个路径是不是挂载点，是不是本程序挂的，里面又挂着什么。

use std::path::Path;

/// 这个路径现在是不是一个 FUSE 挂载点。以系统的实际状态为准：用户在外面卸载了，
/// 这里就变成 false。
#[cfg(target_os = "linux")]
pub fn is_mounted(mountpoint: &Path) -> bool {
    let Ok(want) = std::fs::canonicalize(mountpoint) else {
        // 路径已经访问不了：挂载点失效（例如进程被杀后留下的断开连接）也算没挂着。
        return false;
    };
    mounted_paths().contains(&want)
}

/// macOS：问系统这个路径所在文件系统的类型和挂载点，不去解析 `mount` 命令的文本。
/// macFUSE 的文件系统类型名里带 `fuse`（`macfuse` 或旧版的 `osxfuse`）。
#[cfg(target_os = "macos")]
pub fn is_mounted(mountpoint: &Path) -> bool {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    let Ok(want) = std::fs::canonicalize(mountpoint) else {
        return false;
    };
    let Ok(c) = CString::new(want.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `st` 是全零的普通结构体，`statfs` 只往里写；两个名字字段由系统保证以 NUL 结尾。
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(c.as_ptr(), &mut st) != 0 {
            return false;
        }
        let ty = CStr::from_ptr(st.f_fstypename.as_ptr()).to_string_lossy();
        let on = CStr::from_ptr(st.f_mntonname.as_ptr()).to_string_lossy();
        ty.contains("fuse") && std::path::Path::new(&*on) == want
    }
}

/// 挂在一个挂载里面的另一个挂载，`id` 和 [`mount_id`] 给的是同一种标识。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Below {
    pub(crate) path: std::path::PathBuf,
    pub(crate) id: String,
}

/// 挂在这个路径最上面的那个挂载里面的（包括更深的）。
#[cfg(target_os = "linux")]
pub(crate) fn mounts_below(path: &Path) -> Vec<Below> {
    std::fs::read_to_string("/proc/self/mountinfo").map_or(vec![], |t| below_in(&t, path))
}

/// 从 mountinfo 的内容里找，按“挂在哪个挂载里”找，不按路径：被盖在下面的不算。
#[cfg(target_os = "linux")]
fn below_in(mountinfo: &str, path: &Path) -> Vec<Below> {
    // 编号，上一级的编号，设备号，挂载点。
    let all: Vec<(&str, &str, &str, std::path::PathBuf)> = mountinfo
        .lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            let (id, parent, device) = (f.next()?, f.next()?, f.next()?);
            Some((id, parent, device, unescape(f.nth(1)?).into()))
        })
        .collect();
    let Some(top) = all.iter().rfind(|m| m.3 == path) else {
        return vec![];
    };
    let mut inside = vec![top.0];
    let mut out = Vec::new();
    let mut next = 0;
    while let Some(&id) = inside.get(next) {
        next += 1;
        for m in all.iter().filter(|m| m.1 == id && m.0 != id) {
            inside.push(m.0);
            out.push(Below {
                path: m.3.clone(),
                id: m.2.into(),
            });
        }
    }
    out
}

/// macOS：系统记着的挂载列表里，挂载点在这个路径下面的。
#[cfg(target_os = "macos")]
pub(crate) fn mounts_below(path: &Path) -> Vec<Below> {
    let all = mount_table().into_iter();
    all.filter(|(p, ..)| p != path && p.starts_with(path))
        .map(|(path, _, id)| Below { path, id })
        .collect()
}

/// 这个路径上最上面的是不是本程序的挂载。不访问这个路径本身。
pub(crate) fn is_ours(path: &Path) -> bool {
    let id = mount_id(path);
    // macOS 上的标识就是挂载的来源，任何 FUSE 文件系统都有。
    if cfg!(target_os = "macos") {
        id.as_deref() == Some("filestore")
    } else {
        id.is_some()
    }
}

/// 这个路径上现在最上面的挂载的标识；不是本程序的挂载时是 `None`。不访问这个路径本身。
#[cfg(target_os = "linux")]
pub(crate) fn mount_id(path: &Path) -> Option<String> {
    top_mount(&std::fs::read_to_string("/proc/self/mountinfo").ok()?, path)
}

/// macOS：列表按挂载的先后排，最后一个是最上面的。
#[cfg(target_os = "macos")]
pub(crate) fn mount_id(path: &Path) -> Option<String> {
    let (_, kind, from) = mount_table().into_iter().rfind(|m| m.0 == path)?;
    kind.contains("fuse").then_some(from)
}

/// macOS：问系统记着的挂载列表，不去访问它们。每一项是挂载点、类型和来源。
#[cfg(target_os = "macos")]
fn mount_table() -> Vec<(std::path::PathBuf, String, String)> {
    use std::ffi::CStr;
    // SAFETY: 第一次只问个数；第二次如实传入缓冲区的大小，系统只往里写，返回写了几项。
    unsafe {
        let n = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
        let room = usize::try_from(n).unwrap_or(0) + 8;
        let mut all: Vec<libc::statfs> = vec![std::mem::zeroed(); room];
        let size = (all.len() * size_of::<libc::statfs>()) as libc::c_int;
        let n = libc::getfsstat(all.as_mut_ptr(), size, libc::MNT_NOWAIT);
        all.truncate(usize::try_from(n).unwrap_or(0));
        let text = |s: *const libc::c_char| CStr::from_ptr(s).to_string_lossy().into_owned();
        all.iter()
            .map(|m| {
                (
                    text(m.f_mntonname.as_ptr()).into(),
                    text(m.f_fstypename.as_ptr()),
                    text(m.f_mntfromname.as_ptr()),
                )
            })
            .collect()
    }
}

/// mountinfo 里 `path` 上最后一个（最上面的）挂载的设备号；它不是本程序的挂载时是 `None`。
#[cfg(target_os = "linux")]
fn top_mount(mountinfo: &str, path: &Path) -> Option<String> {
    let at = |l: &&str| {
        l.split(' ')
            .nth(4)
            .is_some_and(|p| Path::new(&unescape(p)) == path)
    };
    let top = mountinfo.lines().rfind(at)?;
    if filestore_mounts(top).is_empty() {
        return None;
    }
    top.split(' ').nth(2).map(str::to_string)
}

#[cfg(target_os = "linux")]
fn mounted_paths() -> Vec<std::path::PathBuf> {
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return vec![];
    };
    filestore_mounts(&text)
}

/// 从 mountinfo 的内容里挑出本程序的挂载点。经 `fusermount` 挂载时文件系统类型是
/// `fuse.filestore`；有权限直接挂载时（例如 root）类型只是 `fuse`，要看来源是不是 `filestore`。
#[cfg(target_os = "linux")]
fn filestore_mounts(mountinfo: &str) -> Vec<std::path::PathBuf> {
    mountinfo
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            let dash = f.iter().position(|x| *x == "-")?;
            let fstype = *f.get(dash + 1)?;
            let source = *f.get(dash + 2)?;
            if !(fstype.starts_with("fuse.filestore") || fstype == "fuse" && source == "filestore")
            {
                return None;
            }
            Some(std::path::PathBuf::from(unescape(f.get(4)?)))
        })
        .collect()
}

/// mountinfo 里的空格、制表符等写成 `\040` 这样的八进制。
#[cfg(target_os = "linux")]
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8)
        {
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{Below, below_in, filestore_mounts, top_mount};
    use std::path::{Path, PathBuf};

    #[test]
    fn only_the_topmost_mount_on_a_path_counts_as_ours() {
        let ours = "87 29 0:45 / /mnt/a\\040b rw - fuse.filestore filestore rw\n";
        let other = "88 87 0:46 / /mnt/a\\040b rw - fuse.sshfs host: rw\n";
        let path = Path::new("/mnt/a b");
        assert_eq!(top_mount(ours, path).as_deref(), Some("0:45"));
        assert_eq!(top_mount(&format!("{ours}{other}"), path), None);
        assert_eq!(
            top_mount(&format!("{other}{ours}"), path).as_deref(),
            Some("0:45")
        );
        assert_eq!(top_mount(ours, Path::new("/mnt/a")), None);
    }

    #[test]
    fn only_what_is_mounted_inside_the_topmost_mount_counts_as_below() {
        let mountinfo = "\
20 1 0:1 / / rw - ext4 /dev/sda1 rw
30 20 0:2 / /mnt/a\\040b/hidden rw - tmpfs t rw
31 20 0:3 / /mnt/a\\040b rw - fuse filestore rw
32 31 0:4 / /mnt/a\\040b/in rw - tmpfs t rw
33 32 0:5 / /mnt/a\\040b/in/deep rw - tmpfs t rw
34 20 0:6 / /mnt/a\\040bc rw - tmpfs t rw
";
        let below = |p: &str| below_in(mountinfo, Path::new(p));
        let inside = [("/mnt/a b/in", "0:4"), ("/mnt/a b/in/deep", "0:5")].map(|(p, id)| Below {
            path: p.into(),
            id: id.into(),
        });
        assert_eq!(below("/mnt/a b"), inside);
        assert_eq!(below("/mnt/a bc"), vec![]);
        assert_eq!(below("/mnt"), vec![]);
    }

    #[test]
    fn finds_our_mounts_however_they_were_mounted() {
        let mountinfo = "\
36 29 0:31 / /home rw,relatime - ext4 /dev/sda2 rw
86 199 0:44 / /mnt/direct rw,nosuid,nodev,relatime - fuse filestore rw,user_id=0,group_id=0
87 29 0:45 / /mnt/via\\040helper rw,nosuid,nodev,relatime - fuse.filestore filestore rw,user_id=1000
88 29 0:46 / /mnt/other rw,nosuid,nodev,relatime - fuse sshfs#host: rw,user_id=1000
89 29 0:47 / /mnt/other2 rw,nosuid,nodev,relatime - fuse.sshfs host: rw,user_id=1000
";
        assert_eq!(
            filestore_mounts(mountinfo),
            vec![
                PathBuf::from("/mnt/direct"),
                PathBuf::from("/mnt/via helper")
            ]
        );
    }
}
