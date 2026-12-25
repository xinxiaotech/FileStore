//! 驱动对文件系统做的几件事。测试里换成模拟的盘，在任何一步断开。

use std::fs::{File, OpenOptions};
use std::io;
use std::sync::Arc;

use super::super::StorageError;
use super::super::root::Root;
use super::super::sys::{self, Private};

/// 存储位置里放段文件的目录，和放没写完的文件的目录。名字都从根目录算起，用 `/` 分开。
pub const SEGMENT: &str = "segment";
pub const INCOMING: &str = "incoming";

pub trait Files: Send + Sync {
    /// 新建一个文件，已经有了就失败。
    fn create(&self, name: &str) -> io::Result<Arc<dyn SegmentFile>>;
    /// 打开已有的；`write` 时能接着写。
    fn open(&self, name: &str, write: bool) -> io::Result<Arc<dyn SegmentFile>>;
    /// `segment/` 里全部文件的名字，不带目录。
    fn list(&self) -> io::Result<Vec<String>>;
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    fn remove(&self, name: &str) -> io::Result<()>;
    /// 把 `segment/` 目录落盘。
    fn sync_dir(&self) -> io::Result<()>;
    /// 可用空间。
    fn free(&self) -> io::Result<u64>;
}

pub trait SegmentFile: Send + Sync {
    /// 读到的可以比要的少；到了末尾是 0。
    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize>;
    /// 写下的可以比给的少。
    fn write_at(&self, buf: &[u8], at: u64) -> io::Result<usize>;
    fn sync(&self) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    /// 从这个打开的文件读这一段来自设备，不是系统的缓存。返回真时，不管从哪个打开的文件读都是。
    fn skip_cache(&self, _at: u64, _len: u64) -> bool {
        false
    }
}

/// 读满 `buf`，或者读到文件末尾为止；返回读到多少。
pub fn read_up_to(f: &dyn SegmentFile, buf: &mut [u8], at: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match f.read_at(&mut buf[done..], at + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

pub fn read_exact(f: &dyn SegmentFile, buf: &mut [u8], at: u64) -> io::Result<()> {
    match read_up_to(f, buf, at)? {
        n if n < buf.len() => Err(io::ErrorKind::UnexpectedEof.into()),
        _ => Ok(()),
    }
}

pub fn write_all(f: &dyn SegmentFile, mut buf: &[u8], mut at: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match f.write_at(buf, at) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// 真的文件系统，在根目录 `0` 里。
///
/// 路径上可能已经不是这个存储位置了（盘没了，只剩空的挂载点）：新建之前核对，`segment/` 不在时不建；落盘
/// 之后再核对，在别处落的盘不算。
pub struct Disk(pub Arc<Root>);

impl Disk {
    fn guard(&self) -> io::Result<()> {
        self.0.guard_marker().map_err(|e| match e {
            StorageError::Unavailable | StorageError::IdentityMismatch => {
                io::ErrorKind::NotFound.into()
            }
            e => io::Error::other(e.to_string()),
        })
    }
}

impl Files for Disk {
    fn create(&self, name: &str) -> io::Result<Arc<dyn SegmentFile>> {
        self.guard()?;
        let mut o = OpenOptions::new();
        o.read(true).write(true).create_new(true);
        Ok(Arc::new(o.private().open(self.0.path().join(name))?))
    }

    /// Windows 上标准库打开时就允许别人删除：合并可以删掉正在读的。
    fn open(&self, name: &str, write: bool) -> io::Result<Arc<dyn SegmentFile>> {
        let f = OpenOptions::new()
            .read(true)
            .write(write)
            .open(self.0.path().join(name))?;
        Ok(Arc::new(f))
    }

    fn list(&self) -> io::Result<Vec<String>> {
        let entries = match std::fs::read_dir(self.0.path().join(SEGMENT)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.0.path().is_dir() => {
                return Ok(Vec::new());
            }
            r => r?,
        };
        let mut names = Vec::new();
        for e in entries {
            // 名字不是 UTF-8 的不是驱动建的。
            names.extend(e?.file_name().into_string());
        }
        Ok(names)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        std::fs::rename(self.0.path().join(from), self.0.path().join(to))
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        std::fs::remove_file(self.0.path().join(name))
    }

    fn sync_dir(&self) -> io::Result<()> {
        sys::sync_dir(&self.0.path().join(SEGMENT))?;
        self.guard()
    }

    fn free(&self) -> io::Result<u64> {
        sys::disk_free(self.0.path())
    }
}

impl SegmentFile for File {
    #[cfg(unix)]
    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(self, buf, at)
    }
    #[cfg(windows)]
    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(self, buf, at)
    }

    #[cfg(unix)]
    fn write_at(&self, buf: &[u8], at: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::write_at(self, buf, at)
    }
    #[cfg(windows)]
    fn write_at(&self, buf: &[u8], at: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_write(self, buf, at)
    }

    fn sync(&self) -> io::Result<()> {
        self.sync_data()
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn skip_cache(&self, at: u64, len: u64) -> bool {
        sys::skip_cache_of(self, at, len)
    }
}
