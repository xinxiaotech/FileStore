//! 远端上的一个存储位置。目录布局和本地目录驱动一样，多一个租约文件：
//!
//! ```text
//! .location                 身份标记，内容是 location_id
//! .lease                    租约：谁在用、用到什么时候
//! object/ab/<object_id>     object
//! metadata/<名字>           元数据库快照
//! ```
//!
//! 本机的工作目录里，每个存储位置一个子目录：`lock`（同一台机器上只能有一个实例）、`owner`（租约里
//! 代表这台机器的随机 id）、`upload/`（正在上传的内容；崩溃后留下的说明哪些没有传完）、`made-root`（有它
//! 说明远端的目录是新建这个存储位置时建的，撤销新建时才能删）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::Refuse;
use crate::rclone::Rclone;

const MARKER: &str = ".location";
const LEASE: &str = ".lease";
const MADE_ROOT: &str = "made-root";

/// 租约多久到期，秒。到期前会续三次。测试里用环境变量改短。
const LEASE_SECONDS: u64 = 600;

/// 第一次写下租约之后隔多久读回来看还是不是自己的。
const SETTLE: Duration = Duration::from_secs(2);

struct Claimed {
    location: String,
    /// 本机上这个存储位置的工作目录。
    dir: PathBuf,
    /// 持有着就占着；进程没了系统会放开。
    _lock: std::fs::File,
    owner: String,
    /// 租约到什么时候，自 UNIX 纪元起的秒数。
    until: u64,
}

pub struct Place {
    rclone: Rclone,
    /// rclone 的写法：`远端:目录`。
    fs: String,
    /// FileStore 给这种驱动的本机工作目录。
    state_dir: PathBuf,
    lease_seconds: u64,
    claimed: Mutex<Option<Claimed>>,
    renewing: Mutex<()>,
    /// 正在写的名字：同一个名字一个一个来。
    writing: Mutex<HashSet<String>>,
    written: Condvar,
    closed: Mutex<bool>,
    closing: Condvar,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn local(e: std::io::Error) -> Refuse {
    Refuse::transient(format!("本机的工作目录：{e}"))
}

/// 配置里的远端和目录，合成 rclone 的写法。
fn fs_of(remote: &str, path: &str) -> Result<String, Refuse> {
    let remote = remote.trim().trim_end_matches(':');
    // 只要配好的远端的名字。rclone 的连接串（带逗号、冒号）能带任意选项，有的选项会运行别的程序。
    let ok = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '@' | ' ');
    if remote.is_empty() || remote.starts_with('-') || !remote.chars().all(ok) {
        return Err(Refuse::attention(format!(
            "远端名称不对：{remote}。填 rclone listremotes 列出的名字"
        )));
    }
    let path = path.trim().trim_end_matches('/');
    // “.”“./”“//”也是整个远端。
    let mut parts = path.split(['/', '\\']);
    let whole = parts.all(|p| matches!(p.trim(), "" | "."));
    if whole || path.contains(['[', ']']) || path.chars().any(char::is_control) {
        return Err(Refuse::attention(
            "要写远端里的一个目录，不能是整个远端，也不能有方括号".into(),
        ));
    }
    if path.split(['/', '\\']).any(|p| p == "..") {
        return Err(Refuse::attention("目录里不能有 ..".into()));
    }
    Ok(format!("{remote}:{path}"))
}

fn object_path(id: &str) -> String {
    format!("object/{}/{id}", &id[..2])
}

/// `object/` 下面的全部名字里，按 id 的头两个字符分的目录中空的那些。
fn unused_shards(all: &[String]) -> Vec<&str> {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let used: HashSet<&str> = all
        .iter()
        .filter_map(|n| Some(n.split_once('/')?.0))
        .collect();
    all.iter()
        .map(String::as_str)
        .filter(|n| n.len() == 2 && n.bytes().all(hex) && !used.contains(n))
        .collect()
}

fn snapshot_path(name: &str) -> Result<String, Refuse> {
    let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_');
    if name.is_empty() || name.starts_with('.') || !name.bytes().all(ok) {
        return Err(Refuse::transient("快照的名字不对".into()));
    }
    Ok(format!("metadata/{name}"))
}

/// 本机上的一个文件，写成 rclone 的（目录，名字）。
fn split(file: &Path) -> Result<(&str, &str), Refuse> {
    file.parent()
        .and_then(Path::to_str)
        .zip(file.file_name().and_then(|n| n.to_str()))
        .ok_or_else(|| Refuse::transient("本机的路径不是有效的 UTF-8".into()))
}

/// 用完就删的本机文件。
struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Place {
    pub fn open(remote: &str, path: &str, state_dir: PathBuf) -> Result<Self, Refuse> {
        let fs = fs_of(remote, path)?;
        let lease_seconds = std::env::var("DRIVER_RCLONE_LEASE_SECONDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(LEASE_SECONDS)
            .max(1);
        Ok(Self {
            rclone: Rclone::start()?,
            fs,
            state_dir,
            lease_seconds,
            claimed: Mutex::default(),
            renewing: Mutex::default(),
            writing: Mutex::default(),
            written: Condvar::new(),
            closed: Mutex::new(false),
            closing: Condvar::new(),
        })
    }

    /// 身份标记；没有（包括目录还没有）是 `None`。访问不到是错误。
    pub fn identity(&self) -> Result<Option<String>, Refuse> {
        Ok(self
            .rclone
            .read(&self.fs, MARKER)?
            .map(|b| String::from_utf8_lossy(&b).trim().to_string()))
    }

    pub fn init(me: &Arc<Self>, location: &str) -> Result<(), Refuse> {
        if me.rclone.size(&me.fs, MARKER)?.is_some() {
            return Err(Refuse::exists());
        }
        let dir = me.work_dir(location)?;
        // 目录是不是这次建的，先记下再建：撤销新建的可能是下一个进程。
        if me.rclone.names(&me.fs, "", false)?.is_none() {
            std::fs::write(dir.join(MADE_ROOT), b"").map_err(local)?;
        }
        let file = Temporary(dir.join("marker"));
        std::fs::write(&file.0, location).map_err(local)?;
        me.create(&file.0, MARKER)?;
        // 没有接入成功就不算新建了：标记是刚写的，撤掉，不然再添加时会说已经被用了。
        me.claim(location).inspect_err(|_| {
            if matches!(me.identity(), Ok(Some(l)) if l == location) {
                let _ = me.rclone.delete(&me.fs, MARKER);
            }
        })
    }

    /// 接入：核对身份标记，占住本机的锁和远端的租约，清掉上次没有传完的。
    pub fn claim(self: &Arc<Self>, location: &str) -> Result<(), Refuse> {
        if self.identity()?.as_deref() != Some(location) {
            return Err(Refuse::mismatch());
        }
        if let Some(c) = &*self.claimed.lock().unwrap() {
            return if c.location == location {
                Ok(())
            } else {
                Err(Refuse::mismatch())
            };
        }
        let dir = self.work_dir(location)?;
        let lock = std::fs::File::create(dir.join("lock")).map_err(local)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(Refuse::busy()),
            Err(std::fs::TryLockError::Error(e)) => return Err(local(e)),
        }
        let owner = owner(&dir)?;
        let until = self.take_lease(&dir, &owner)?;
        *self.claimed.lock().unwrap() = Some(Claimed {
            location: location.into(),
            dir: dir.clone(),
            _lock: lock,
            owner,
            until,
        });
        self.clean(&dir)?;
        let me = self.clone();
        std::thread::spawn(move || me.keep_lease());
        Ok(())
    }

    fn work_dir(&self, location: &str) -> Result<PathBuf, Refuse> {
        let dir = self.state_dir.join(location);
        std::fs::create_dir_all(dir.join("upload")).map_err(local)?;
        Ok(dir)
    }

    /// 上次崩溃时正在上传的：远端上可能有没改名的半个文件，删掉。放在最终名字上的不动，FileStore
    /// 自己登记着，会回收。
    fn clean(&self, dir: &Path) -> Result<(), Refuse> {
        for e in std::fs::read_dir(dir.join("upload")).map_err(local)? {
            let path = e.map_err(local)?.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            // 名字是 object 的 id，或者带前缀的快照名。
            let target = match name.strip_prefix("snapshot-") {
                Some(n) => format!("metadata/{n}"),
                None if name.len() == 32 && name.is_ascii() => object_path(name),
                None => continue,
            };
            let (parent, file) = target.rsplit_once('/').unwrap_or(("", &target));
            for n in self.rclone.list(&self.fs, parent)? {
                if n.starts_with(&format!("{file}.")) && n.ends_with(".partial") {
                    self.rclone.delete(&self.fs, &format!("{parent}/{n}"))?;
                }
            }
            std::fs::remove_file(&path).map_err(local)?;
        }
        Ok(())
    }

    // ---- 租约 ----

    fn read_lease(&self) -> Result<Option<(String, u64)>, Refuse> {
        let Some(b) = self.rclone.read(&self.fs, LEASE)? else {
            return Ok(None);
        };
        // 看不懂的当作没有：多半是写坏了，不能让它一直挡着。
        let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        Ok(v["owner"]
            .as_str()
            .map(str::to_string)
            .zip(v["until"].as_u64()))
    }

    fn write_lease(&self, dir: &Path, owner: &str) -> Result<u64, Refuse> {
        let until = now() + self.lease_seconds;
        let file = Temporary(dir.join("lease"));
        let text = json!({"owner": owner, "until": until}).to_string();
        std::fs::write(&file.0, text).map_err(local)?;
        self.rclone.copy(split(&file.0)?, (&self.fs, LEASE), true)?;
        Ok(until)
    }

    fn take_lease(&self, dir: &Path, owner: &str) -> Result<u64, Refuse> {
        let held = self.read_lease()?;
        if let Some((other, until)) = &held
            && other != owner
            && *until > now()
        {
            return Err(Refuse::attention(format!(
                "另一台机器上的 FileStore 正在用这个存储位置（它的租约约 {} 分钟后到期）。那边不再用了的话，\
                 等它到期，或者停掉那边之后删掉远端目录里的 {LEASE}",
                (*until - now()).div_ceil(60)
            )));
        }
        let until = self.write_lease(dir, owner)?;
        // 原来就是自己的（上次没有正常退出）：不会有别人在抢。
        if held.is_none_or(|(o, _)| o != owner) {
            std::thread::sleep(SETTLE);
            if self.read_lease()?.is_none_or(|(o, _)| o != owner) {
                return Err(Refuse::attention(
                    "另一台机器上的 FileStore 同时在接入这个存储位置，让给它了".into(),
                ));
            }
        }
        Ok(until)
    }

    /// 续租一次。发现已经被别人拿走时不再返回：这个进程不能再存取，说明原因、退出。
    fn renew(&self) -> Result<(), Refuse> {
        // 一次只有一个在续；关的时候也要拿着它，免得删掉之后又写上。
        let turn = self.renewing.lock().unwrap();
        let Some((dir, owner)) = self.claim_info() else {
            return Ok(());
        };
        if *self.closed.lock().unwrap() {
            return Ok(());
        }
        if let Some((o, until)) = self.read_lease()?
            && o != owner
            && until > now()
        {
            drop(turn);
            crate::abandon(&Refuse::attention(
                "另一台机器上的 FileStore 接手了这个存储位置，这里不再存取；停掉其中一边".into(),
            ));
        }
        let until = self.write_lease(&dir, &owner)?;
        if let Some(c) = &mut *self.claimed.lock().unwrap() {
            c.until = until;
        }
        Ok(())
    }

    fn keep_lease(&self) {
        let every = Duration::from_millis((self.lease_seconds * 300).max(100));
        loop {
            let g = self.closed.lock().unwrap();
            let (closed, _) = self
                .closing
                .wait_timeout_while(g, every, |closed| !*closed)
                .unwrap();
            if *closed {
                return;
            }
            drop(closed);
            if let Err(e) = self.renew() {
                eprintln!("续租没有成功，过一会儿再试：{}", e.message);
            }
        }
    }

    fn claim_info(&self) -> Option<(PathBuf, String)> {
        let g = self.claimed.lock().unwrap();
        g.as_ref().map(|c| (c.dir.clone(), c.owner.clone()))
    }

    /// 可以读：接入了。返回存储位置的 id 和本机的工作目录。
    fn readable(&self) -> Result<(String, PathBuf), Refuse> {
        let g = self.claimed.lock().unwrap();
        let c = g
            .as_ref()
            .ok_or_else(|| Refuse::transient("还没有接入".into()))?;
        Ok((c.location.clone(), c.dir.clone()))
    }

    /// 可以写：租约也没有到期。到期了的（断过网、机器睡眠过）当场续一次。
    fn writable(&self) -> Result<PathBuf, Refuse> {
        let (_, dir) = self.readable()?;
        let expired = || (self.claimed.lock().unwrap().as_ref()).is_some_and(|c| c.until <= now());
        if expired() {
            self.renew()
                .map_err(|e| Refuse::unavailable(format!("租约到期了，续不上：{}", e.message)))?;
        }
        Ok(dir)
    }

    // ---- 存取 ----

    /// 把本机的一个文件放成远端的 `to`，只创建不覆盖。成功时远端上读得到、大小对得上。
    fn create(&self, file: &Path, to: &str) -> Result<(), Refuse> {
        let _turn = self.turn(to);
        if self.rclone.size(&self.fs, to)?.is_some() {
            return Err(Refuse::exists());
        }
        let len = std::fs::metadata(file).map_err(local)?.len();
        self.rclone.copy(split(file)?, (&self.fs, to), false)?;
        // 有的远端过一会儿才查得到刚写的。
        for wait in [0, 1, 2, 4] {
            std::thread::sleep(Duration::from_secs(wait));
            match self.rclone.size(&self.fs, to)? {
                Some(n) if n == len as i64 => return Ok(()),
                Some(n) if n < 0 => {
                    return Err(Refuse::attention(
                        "这种远端说不出文件的大小，没法确认写完整了，不能用".into(),
                    ));
                }
                Some(n) => {
                    return Err(Refuse::transient(format!(
                        "上传之后大小不对：应当是 {len}，远端说是 {n}"
                    )));
                }
                None => {}
            }
        }
        Err(Refuse::transient("上传之后在远端查不到".into()))
    }

    /// 等同一个名字的上一个写完。
    fn turn(&self, name: &str) -> Turn<'_> {
        let mut g = self.writing.lock().unwrap();
        while g.contains(name) {
            g = self.written.wait(g).unwrap();
        }
        g.insert(name.into());
        Turn(self, name.into())
    }

    pub fn put(&self, id: &str, data: &[u8]) -> Result<(), Refuse> {
        let upload = self.writable()?.join("upload");
        // 同一个 id 同时写两次时，本机的文件也只能有一个。
        let _turn = self.turn(id);
        let file = Temporary(upload.join(id));
        std::fs::write(&file.0, data).map_err(local)?;
        self.create(&file.0, &object_path(id))
    }

    /// 说“没有”之前，确认远端还是这个存储位置：整个目录不见了，不是这一个不见了。
    fn really_missing(&self, location: &str) -> Refuse {
        match self.identity() {
            Ok(Some(l)) if l == location => Refuse::not_found(),
            Ok(_) => Refuse::mismatch(),
            Err(e) => e,
        }
    }

    pub fn get(&self, id: &str) -> Result<Vec<u8>, Refuse> {
        let (location, _) = self.readable()?;
        self.rclone
            .read(&self.fs, &object_path(id))?
            .ok_or_else(|| self.really_missing(&location))
    }

    pub fn delete(&self, id: &str) -> Result<(), Refuse> {
        self.writable()?;
        let (location, _) = self.readable()?;
        if self.rclone.delete(&self.fs, &object_path(id))? {
            Ok(())
        } else {
            Err(self.really_missing(&location))
        }
    }

    pub fn space(&self) -> Result<(Option<u64>, Option<u64>), Refuse> {
        self.rclone.space(&self.fs)
    }

    pub fn put_snapshot(&self, name: &str, file: &Path) -> Result<(), Refuse> {
        let to = snapshot_path(name)?;
        // 记下正在传它：崩溃之后靠它清理。
        let note = Temporary(
            self.writable()?
                .join("upload")
                .join(format!("snapshot-{name}")),
        );
        std::fs::write(&note.0, b"").map_err(local)?;
        self.create(file, &to)
    }

    pub fn get_snapshot(&self, name: &str, file: &Path) -> Result<(), Refuse> {
        let (location, _) = self.readable()?;
        let from = snapshot_path(name)?;
        if self.rclone.size(&self.fs, &from)?.is_none() {
            return Err(self.really_missing(&location));
        }
        self.rclone.copy((&self.fs, &from), split(file)?, true)
    }

    pub fn list_snapshots(&self) -> Result<Vec<String>, Refuse> {
        self.readable()?;
        let mut names = self.rclone.list(&self.fs, "metadata")?;
        names.retain(|n| !n.ends_with(".partial"));
        Ok(names)
    }

    pub fn delete_snapshot(&self, name: &str) -> Result<(), Refuse> {
        self.writable()?;
        let (location, _) = self.readable()?;
        if self.rclone.delete(&self.fs, &snapshot_path(name)?)? {
            Ok(())
        } else {
            Err(self.really_missing(&location))
        }
    }

    /// 删掉驱动建的目录里空的。用户自己放在里面的，空的也不动。
    fn remove_own_dirs(&self) -> Result<(), Refuse> {
        let all = self.rclone.names(&self.fs, "object", true)?;
        for name in unused_shards(&all.unwrap_or_default()) {
            self.rclone
                .remove_dir(&self.fs, &format!("object/{name}"))?;
        }
        for name in ["object", "metadata"] {
            if matches!(self.rclone.names(&self.fs, name, false)?, Some(l) if l.is_empty()) {
                self.rclone.remove_dir(&self.fs, name)?;
            }
        }
        Ok(())
    }

    /// 撤销 `init`：删掉租约、身份标记和驱动自己建的空目录；根目录只在是 `init` 建的时候删。
    pub fn uninit(&self, location: &str) -> Result<(), Refuse> {
        if self.identity()?.as_deref() != Some(location) {
            return Err(Refuse::mismatch());
        }
        self.writable()?;
        let dir = self.claimed.lock().unwrap().take().map(|c| c.dir);
        // 标记最后删：前面的没有做成时还能再来一次。
        self.remove_own_dirs()?;
        self.rclone.delete(&self.fs, LEASE)?;
        self.rclone.delete(&self.fs, MARKER)?;
        if let Some(d) = dir {
            let made = d.join(MADE_ROOT).exists();
            if made && matches!(self.rclone.names(&self.fs, "", false)?, Some(l) if l.is_empty()) {
                self.rclone.remove_dir(&self.fs, "")?;
            }
            let _ = std::fs::remove_dir_all(d);
        }
        Ok(())
    }

    /// 放开：租约还是自己的就删掉。有时限：FileStore 等不了太久，rclone 也要在那之前结束。
    pub fn close(self: Arc<Self>) {
        *self.closed.lock().unwrap() = true;
        self.closing.notify_all();
        let (tx, rx) = std::sync::mpsc::channel();
        let me = self.clone();
        std::thread::spawn(move || {
            let _turn = me.renewing.lock().unwrap();
            if let Some((_, owner)) = me.claim_info()
                && matches!(me.read_lease(), Ok(Some((o, _))) if o == owner)
            {
                let _ = me.rclone.delete(&me.fs, LEASE);
            }
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_secs(4));
    }
}

struct Turn<'a>(&'a Place, String);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.writing.lock().unwrap().remove(&self.1);
        self.0.written.notify_all();
    }
}

/// 租约里代表这台机器上这个存储位置的 id：第一次时随机生成，记在本机。带上机器自己的标识的散列：本机
/// 配置整个复制到另一台机器时，随机的那部分两边一样，靠它分开。
fn owner(dir: &Path) -> Result<String, Refuse> {
    let path = dir.join("owner");
    let id = match std::fs::read_to_string(&path) {
        Ok(s) if s.len() == 32 => s,
        _ => {
            let mut b = [0u8; 16];
            getrandom::fill(&mut b).expect("系统随机数不可用");
            let s: String = b.iter().map(|b| format!("{b:02x}")).collect();
            std::fs::write(&path, &s).map_err(local)?;
            s
        }
    };
    // FNV-1a。
    let hash = machine()
        .trim()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    Ok(format!("{id}-{hash:016x}"))
}

/// 这台机器自己的标识；找不到时是空的。macOS 的机器名会随所在的网络变，用硬件的 UUID。
#[cfg(target_os = "macos")]
fn machine() -> String {
    let mut id = [0u8; 16];
    let wait = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    // SAFETY: 指针指向够大的缓冲区和一个有效的时间。
    match unsafe { libc::gethostuuid(id.as_mut_ptr(), &wait) } {
        0 => id.iter().map(|b| format!("{b:02x}")).collect(),
        _ => String::new(),
    }
}

#[cfg(not(target_os = "macos"))]
fn machine() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_empty_directories_named_after_ids_are_the_drivers_own() {
        let all = ["0a", "1b", "1b/x", "photos", "ZZ", "abc", "cd"].map(String::from);
        assert_eq!(unused_shards(&all), ["0a", "cd"]);
    }

    #[test]
    fn only_the_name_of_a_configured_remote_and_a_directory_in_it() {
        assert_eq!(fs_of("my drive:", "a/b/").unwrap(), "my drive:a/b");
        assert_eq!(fs_of("box", "/srv/x").unwrap(), "box:/srv/x");
        // 连接串能带任意选项，包括要运行的程序。
        for bad in [":sftp,ssh=sh", "a,b=c", "", "-x", "a/b"] {
            assert!(fs_of(bad, "x").is_err(), "{bad}");
        }
        for bad in [
            "", "/", ".", "./", " ./. ", "//", "/.", ".\\", "a/../b", "a]b",
        ] {
            assert!(fs_of("r", bad).is_err(), "{bad}");
        }
    }
}
