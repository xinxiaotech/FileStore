//! 能拔下来、插回去的盘。存储位置的路径是一个链接，指到真的目录；拔下来就是去掉链接。里面的文件还打开着时，
//! Windows 不让给目录改名，去掉指到它的链接却可以。

use std::fs;
use std::path::{Path, PathBuf};

/// 改名。Windows 上别的程序（杀毒软件、索引）刚好开着里面的文件时会拒绝，过一会儿再试；一直不行的（我们
/// 自己没有放开）几秒后照样报错。
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> std::io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    for _ in 0..50 {
        match fs::rename(from, to) {
            Err(e) if crate::storage::sys::is_passing(&e) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            r => return r,
        }
    }
    fs::rename(from, to)
}

#[derive(Clone)]
pub struct Plug {
    /// 存储位置的路径。
    pub at: PathBuf,
    /// 真的目录，拔下来之后还在。
    pub disk: PathBuf,
}

impl Plug {
    /// 路径是 `at` 的那一个，不管现在插没插着。
    pub fn of(at: &Path) -> Self {
        let mut disk = at.as_os_str().to_owned();
        disk.push(".disk");
        Self {
            at: at.into(),
            disk: disk.into(),
        }
    }

    /// 一块空的盘，插上。
    pub fn new(at: &Path) -> Self {
        let plug = Self::of(at);
        fs::create_dir(&plug.disk).unwrap();
        plug.insert();
        plug
    }

    pub fn insert(&self) {
        if let Err(e) = link(&self.disk, &self.at) {
            // 临时目录所在的文件系统没有链接（FAT）：就用目录本身，里面有打开着的文件时在 Windows 上拔不下来。
            println!("建不了链接：{e}");
            fs::rename(&self.disk, &self.at).unwrap();
        }
    }

    pub fn pull(&self) {
        if !self.disk.exists() {
            return fs::rename(&self.at, &self.disk).unwrap();
        }
        #[cfg(unix)]
        fs::remove_file(&self.at).unwrap();
        #[cfg(windows)]
        fs::remove_dir(&self.at).unwrap();
    }

    /// 拔下来，原处只剩一个空的挂载点。
    pub fn leave_bare(&self) {
        self.pull();
        fs::create_dir(&self.at).unwrap();
    }

    /// 去掉原处的东西，插回来。
    pub fn put_back(&self) {
        fs::remove_dir_all(&self.at).unwrap();
        self.insert();
    }
}

#[cfg(unix)]
fn link(to: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(to, at)
}

/// 目录联接（junction）：和符号链接不同，不要特别的权限。标准库里没有稳定的办法建它。
#[cfg(windows)]
fn link(to: &Path, at: &Path) -> std::io::Result<()> {
    let mut mklink = std::process::Command::new("cmd");
    mklink.args(["/D", "/C", "mklink", "/J"]);
    let out = mklink.arg(at).arg(to).output()?;
    match out.status.success() {
        true => Ok(()),
        false => Err(std::io::Error::other(format!("{out:?}"))),
    }
}
