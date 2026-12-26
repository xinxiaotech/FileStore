//! 驱动对文件系统做的几件事。测试里换成模拟的盘，在任何一步断开。

use std::fs::{File, OpenOptions};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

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
    /// 做成了名字也可能还在，见 [`Self::is_gone`]。
    fn remove(&self, name: &str) -> io::Result<()>;
    /// 名字是不是真的没有了。Windows 上删掉一个别处还打开着的文件，有的文件系统要等都关掉了才去掉它的名字：在那
    /// 之前打不开、不能再建同名的，这时断电它还在。
    fn is_gone(&self, name: &str) -> io::Result<bool>;
    /// 这样的错误多半过一会儿就没有了：文件正被别人删掉，或者被别的程序占着。
    fn is_passing(&self, e: &io::Error) -> bool;
    /// 等一会儿再试。
    fn pause(&self, how_long: Duration) {
        std::thread::sleep(how_long);
    }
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

/// 关掉之后谁也不能再动盘的那道闸。每一步（写一段、落盘、新建、改名、删除）之前都要过它，所以不管谁做到
/// 哪里，都停在下一步，盘上和断电时一样。读不经过它。
#[derive(Default)]
pub struct Gate {
    shut: AtomicBool,
    /// 做着一步时拿着读锁。
    steps: RwLock<()>,
}

impl Gate {
    /// 从这时起不能再开始新的一步。不等做到一半的那一步，它可能卡在盘上。
    pub fn shut(&self) {
        self.shut.store(true, Ordering::SeqCst);
    }

    /// 关上之后，等做到一半的那一步结束。
    pub fn wait(&self) {
        drop(self.steps.write().unwrap());
    }

    fn step<T>(&self, step: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        // 归为“不可用”。
        let refuse = || match self.shut.load(Ordering::SeqCst) {
            true => Err(io::Error::from(io::ErrorKind::NotFound)),
            false => Ok(()),
        };
        // 先看一次：有人在等着的时候，拿读锁也要等卡住的那一步。
        refuse()?;
        let _going = self.steps.read().unwrap();
        refuse()?;
        step()
    }
}

/// 过这道闸的文件。
pub struct Gated {
    pub files: Arc<dyn Files>,
    pub gate: Arc<Gate>,
}

struct GatedFile {
    file: Arc<dyn SegmentFile>,
    gate: Arc<Gate>,
}

impl Gated {
    fn file(&self, file: Arc<dyn SegmentFile>) -> Arc<dyn SegmentFile> {
        let gate = self.gate.clone();
        Arc::new(GatedFile { file, gate })
    }
}

impl Gated {
    fn patiently<T>(&self, op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        sys::patiently_if(|e| self.files.is_passing(e), |d| self.files.pause(d), op)
    }
}

impl Files for Gated {
    fn create(&self, name: &str) -> io::Result<Arc<dyn SegmentFile>> {
        let file = self.patiently(|| self.gate.step(|| self.files.create(name)))?;
        Ok(self.file(file))
    }
    fn open(&self, name: &str, write: bool) -> io::Result<Arc<dyn SegmentFile>> {
        let file = self.patiently(|| self.files.open(name, write))?;
        Ok(if write { self.file(file) } else { file })
    }
    fn list(&self) -> io::Result<Vec<String>> {
        self.files.list()
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.patiently(|| self.gate.step(|| self.files.rename(from, to)))
    }
    fn remove(&self, name: &str) -> io::Result<()> {
        self.gate.step(|| self.files.remove(name))
    }
    fn is_gone(&self, name: &str) -> io::Result<bool> {
        self.files.is_gone(name)
    }
    fn is_passing(&self, e: &io::Error) -> bool {
        self.files.is_passing(e)
    }
    fn pause(&self, how_long: Duration) {
        self.files.pause(how_long);
    }
    fn sync_dir(&self) -> io::Result<()> {
        self.gate.step(|| self.files.sync_dir())
    }
    fn free(&self) -> io::Result<u64> {
        self.files.free()
    }
}

impl SegmentFile for GatedFile {
    fn read_at(&self, buf: &mut [u8], at: u64) -> io::Result<usize> {
        self.file.read_at(buf, at)
    }
    fn write_at(&self, buf: &[u8], at: u64) -> io::Result<usize> {
        self.gate.step(|| self.file.write_at(buf, at))
    }
    fn sync(&self) -> io::Result<()> {
        self.gate.step(|| self.file.sync())
    }
    fn len(&self) -> io::Result<u64> {
        self.file.len()
    }
    fn skip_cache(&self, at: u64, len: u64) -> bool {
        self.file.skip_cache(at, len)
    }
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
        let to = self.0.path().join(to);
        std::fs::rename(self.0.path().join(from), &to)?;
        // 那里目录没有办法落盘：把改了名的文件再落一次盘，旧的才能删。
        if cfg!(windows) {
            let file = sys::patiently(|| OpenOptions::new().write(true).open(&to))?;
            file.sync_all()?;
        }
        Ok(())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        std::fs::remove_file(self.0.path().join(name))
    }

    fn is_gone(&self, name: &str) -> io::Result<bool> {
        match self.0.path().join(name).symlink_metadata() {
            Ok(_) => Ok(false),
            // 路径上是别的盘时，没有不等于删掉了。
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.guard().map(|()| true),
            // 正在删掉的，问它也被拒绝。
            Err(e) if sys::is_passing(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn is_passing(&self, e: &io::Error) -> bool {
        sys::is_passing(e)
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
