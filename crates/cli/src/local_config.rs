//! 本机配置：这台机器自己的设置，不进元数据库（元数据库会被备份、恢复到别的机器）。
//! 现在有要自动挂载的挂载和 WebDAV 的开关：每个文件系统一个文件，按元数据库的路径对应。
//!
//! 位置是各平台放用户配置的目录，可以用环境变量 `FILESTORE_CONFIG_DIR` 换掉（测试用它
//! 指到临时目录）。文件是几行文字：
//!
//! ```text
//! filestore-mounts 1
//! db /home/user/.local/share/filestore/fs.db
//! webdav on
//! mount /mnt/filestore / read_only=no allow_other=no fresh_contents=no
//! ```
//!
//! 没有 `webdav on` 这一行就是没有打开。
//! 路径里的 `%`、空白和控制字符写成 `%XX`。写入先写临时文件再改名，中途出错不会留下半个文件；
//! 读不了或看不懂的文件只报告，不覆盖。

use std::path::{Path, PathBuf};

use filestore_web::MountFlags;

/// 指定本机配置目录的环境变量。
pub const DIR_VAR: &str = "FILESTORE_CONFIG_DIR";

const HEADER: &str = "filestore-mounts";
const VERSION: u32 = 1;

/// 一个要自动挂载的挂载：挂载点和挂载时的选项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoMount {
    pub mountpoint: PathBuf,
    pub subtree: String,
    pub flags: MountFlags,
}

/// 一个文件里记着的全部内容。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Saved {
    pub mounts: Vec<AutoMount>,
    /// 常驻进程启动时打开 WebDAV。
    pub webdav: bool,
}

/// 一个文件系统在这台机器上的记录：自动挂载和 WebDAV 的开关。
pub struct AutoMounts {
    /// 记录所在的文件。
    pub file: PathBuf,
    /// 元数据库的规范路径，写在文件里，读的时候核对。
    db: String,
}

/// 本机配置目录。
pub fn dir() -> Result<PathBuf, String> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(d) = var(DIR_VAR) {
        return std::path::absolute(&d).map_err(|e| format!("{DIR_VAR}={}：{e}", d.display()));
    }
    #[cfg(windows)]
    let dir = var("LOCALAPPDATA").map(|d| d.join("FileStore"));
    #[cfg(target_os = "macos")]
    let dir = var("HOME").map(|h| h.join("Library/Application Support/FileStore"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let dir = var("XDG_CONFIG_HOME")
        .filter(|d| d.is_absolute())
        .or_else(|| var("HOME").map(|h| h.join(".config")))
        .map(|d| d.join("filestore"));
    dir.ok_or_else(|| {
        format!("找不到放本机配置的目录（没有设置 HOME 一类的环境变量），可以用 {DIR_VAR} 指定")
    })
}

/// FNV-1a：文件名要在不同版本的程序之间保持不变，不用标准库的散列。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub(crate) fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '%' || c.is_whitespace() || c.is_control() {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn unescape(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn yes_no(v: bool) -> &'static str {
    if v { "yes" } else { "no" }
}

impl AutoMounts {
    /// 元数据库 `db`（要已经存在）在这台机器上的自动挂载记录。同一个元数据库不管写成相对路径、
    /// 绝对路径还是经过符号链接，都对应同一个文件。
    pub fn for_db(db: &Path) -> Result<Self, String> {
        Self::in_dir(&dir()?, db)
    }

    pub(crate) fn in_dir(dir: &Path, db: &Path) -> Result<Self, String> {
        let canonical = std::fs::canonicalize(db).map_err(|e| format!("{}：{e}", db.display()))?;
        let db = canonical
            .to_str()
            .ok_or_else(|| format!("元数据库的路径不是有效的 UTF-8：{}", canonical.display()))?
            .to_string();
        // 文件名：元数据库的文件名（方便认出来）加整个路径的散列。
        let stem: String = canonical
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(32)
            .collect();
        let name = format!("{stem}-{:016x}.txt", fnv1a(db.as_bytes()));
        Ok(Self {
            file: dir.join("mounts").join(name),
            db,
        })
    }

    /// 读出自动挂载的记录。文件还没有就是没有记录。
    pub fn load(&self) -> Result<Vec<AutoMount>, String> {
        Ok(self.load_all()?.mounts)
    }

    /// 读出全部记录。
    pub fn load_all(&self) -> Result<Saved, String> {
        let text = match std::fs::read(&self.file) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Saved::default()),
            Err(e) => return Err(format!("读不了本机配置 {}：{e}", self.file.display())),
        };
        self.parse(&text).map_err(|e| {
            format!(
                "本机配置 {} 看不懂（{e}）；没有改动它，修好或移走它之后重启服务（serve 或 mount）",
                self.file.display()
            )
        })
    }

    fn parse(&self, text: &[u8]) -> Result<Saved, String> {
        let text = std::str::from_utf8(text).map_err(|_| "不是有效的 UTF-8".to_string())?;
        let mut lines = text
            .lines()
            .enumerate()
            .map(|(i, l)| (i + 1, l.trim_end_matches('\r')))
            .filter(|(_, l)| !l.is_empty() && !l.starts_with('#'));
        match lines.next().map(|(_, l)| l.split(' ').collect::<Vec<_>>()) {
            Some(h) if h.len() == 2 && h[0] == HEADER => {
                let v: u32 = h[1].parse().map_err(|_| "第一行的版本号不对".to_string())?;
                if v != VERSION {
                    return Err(format!("格式版本 {v}，这个版本的程序只认 {VERSION}"));
                }
            }
            _ => return Err(format!("第一行应当是“{HEADER} {VERSION}”")),
        }
        let mut db = None;
        let mut webdav = false;
        let mut mounts: Vec<AutoMount> = Vec::new();
        for (n, line) in lines {
            let bad = |why: &str| format!("第 {n} 行{why}");
            let f: Vec<&str> = line.split(' ').collect();
            match f[0] {
                "db" if f.len() == 2 && db.is_none() => {
                    db = Some(unescape(f[1]).ok_or_else(|| bad("的路径写法不对"))?);
                }
                "webdav" if f.len() == 2 && f[1] == "on" => webdav = true,
                "mount" if f.len() >= 5 => {
                    let mut m = AutoMount {
                        mountpoint: PathBuf::from(
                            unescape(f[1]).ok_or_else(|| bad("的挂载点写法不对"))?,
                        ),
                        subtree: unescape(f[2]).ok_or_else(|| bad("的子目录写法不对"))?,
                        flags: MountFlags::default(),
                    };
                    for opt in &f[3..] {
                        let (k, v) = opt.split_once('=').ok_or_else(|| bad("的选项写法不对"))?;
                        let v = match v {
                            "yes" => true,
                            "no" => false,
                            _ => return Err(bad("的选项只能是 yes 或 no")),
                        };
                        match k {
                            "read_only" => m.flags.read_only = v,
                            "allow_other" => m.flags.allow_other = v,
                            "fresh_contents" => m.flags.fresh_contents = v,
                            _ => return Err(bad(&format!("有不认识的选项 {k}"))),
                        }
                    }
                    if mounts.iter().any(|x| x.mountpoint == m.mountpoint) {
                        return Err(bad("的挂载点重复了"));
                    }
                    mounts.push(m);
                }
                _ => return Err(bad("看不懂")),
            }
        }
        match db {
            Some(d) if d == self.db => Ok(Saved { mounts, webdav }),
            Some(d) => Err(format!("记的是另一个元数据库 {d}")),
            None => Err("没有写是哪个元数据库".into()),
        }
    }

    fn render(&self, saved: &Saved) -> Result<String, String> {
        let mut s = format!(
            "# FileStore 的本机配置：服务（serve 或 mount）启动时要自动挂载的挂载，和 WebDAV 开不开。由 filestore 写入，服务运行时不要手工修改。\n{HEADER} {VERSION}\ndb {}\n",
            escape(&self.db)
        );
        if saved.webdav {
            s.push_str("webdav on\n");
        }
        for m in &saved.mounts {
            let mp = m.mountpoint.to_str().ok_or_else(|| {
                format!(
                    "挂载点的路径不是有效的 UTF-8，记不进本机配置：{}",
                    m.mountpoint.display()
                )
            })?;
            s.push_str(&format!(
                "mount {} {} read_only={} allow_other={} fresh_contents={}\n",
                escape(mp),
                escape(&m.subtree),
                yes_no(m.flags.read_only),
                yes_no(m.flags.allow_other),
                yes_no(m.flags.fresh_contents)
            ));
        }
        Ok(s)
    }

    /// 改记录：读出现在的，交给 `change` 改，再整个写回。读不了或看不懂时不写。
    /// 一条也不剩时删掉文件。
    fn update(&self, change: impl FnOnce(&mut Saved)) -> Result<(), String> {
        let mut saved = self.load_all()?;
        change(&mut saved);
        if saved == Saved::default() {
            return match std::fs::remove_file(&self.file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(format!("{}：{e}", self.file.display()))
                }
                _ => Ok(()),
            };
        }
        let text = self.render(&saved)?;
        let fail = |e: std::io::Error| format!("写本机配置 {} 失败：{e}", self.file.display());
        let dir = self.file.parent().expect("配置文件在一个目录里");
        std::fs::create_dir_all(dir).map_err(fail)?;
        // 先写临时文件，写完、落盘之后再改名替换：中途出错时原来的文件不受影响。
        let mut tmp = self.file.as_os_str().to_owned();
        tmp.push(format!(".tmp{}", std::process::id()));
        let tmp = PathBuf::from(tmp);
        let written = (|| {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.file)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        // 改名记在目录里：目录也落盘，断电后才不会回到原来的文件。做不到不算失败。
        #[cfg(unix)]
        if written.is_ok() {
            let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
        }
        written.map_err(fail)
    }

    /// 记下或换掉一个挂载点的记录。
    pub fn set(&self, m: AutoMount) -> Result<(), String> {
        self.update(
            |s| match s.mounts.iter_mut().find(|x| x.mountpoint == m.mountpoint) {
                Some(x) => *x = m,
                None => s.mounts.push(m),
            },
        )
    }

    /// 去掉一个挂载点的记录；本来就没有时什么也不做（也不创建文件）。
    pub fn remove(&self, mountpoint: &Path) -> Result<(), String> {
        if !self.load()?.iter().any(|x| x.mountpoint == mountpoint) {
            return Ok(());
        }
        self.update(|s| s.mounts.retain(|x| x.mountpoint != mountpoint))
    }

    /// 记下 WebDAV 开不开；和记着的一样时什么也不做（也不创建文件）。
    pub fn set_webdav(&self, on: bool) -> Result<(), String> {
        if self.load_all()?.webdav == on {
            return Ok(());
        }
        self.update(|s| s.webdav = on)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(dir: &Path, db: &Path) -> AutoMounts {
        let canonical = std::fs::canonicalize(db).unwrap();
        AutoMounts {
            file: dir.join("m.txt"),
            db: canonical.to_str().unwrap().to_string(),
        }
    }

    fn sample(mp: &str) -> AutoMount {
        AutoMount {
            mountpoint: PathBuf::from(mp),
            subtree: "/照片 2024".into(),
            flags: MountFlags {
                read_only: true,
                ..MountFlags::default()
            },
        }
    }

    #[test]
    fn records_survive_a_round_trip_with_spaces_and_chinese() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("fs.db");
        std::fs::write(&db, b"").unwrap();
        let c = at(d.path(), &db);
        assert!(c.load().unwrap().is_empty());
        let a = sample("/mnt/a b%c\t挂载");
        let mut b = sample("/mnt/b");
        b.flags.read_only = false;
        b.flags.allow_other = true;
        b.flags.fresh_contents = true;
        c.set(a.clone()).unwrap();
        c.set(b.clone()).unwrap();
        assert_eq!(c.load().unwrap(), vec![a.clone(), b.clone()]);
        // 换掉同一个挂载点的记录，去掉一条。
        let mut a2 = a.clone();
        a2.flags.read_only = false;
        c.set(a2.clone()).unwrap();
        c.remove(&b.mountpoint).unwrap();
        assert_eq!(c.load().unwrap(), vec![a2]);
        // 一条也不剩时文件删掉。
        c.remove(&a.mountpoint).unwrap();
        assert!(!c.file.exists());
        // 没有记录时去掉一条不创建文件。
        c.remove(&a.mountpoint).unwrap();
        assert!(!c.file.exists());
        assert!(
            std::fs::read_dir(d.path()).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp")),
            "临时文件没有留下"
        );
    }

    #[test]
    fn the_webdav_switch_and_the_mounts_do_not_disturb_each_other() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("fs.db");
        std::fs::write(&db, b"").unwrap();
        let c = at(d.path(), &db);
        // 本来就没有开时去关，不创建文件。
        c.set_webdav(false).unwrap();
        assert!(!c.file.exists());
        c.set_webdav(true).unwrap();
        assert_eq!(
            c.load_all().unwrap(),
            Saved {
                mounts: vec![],
                webdav: true
            }
        );
        let m = sample("/mnt/a");
        c.set(m.clone()).unwrap();
        assert!(c.load_all().unwrap().webdav);
        // 最后一个挂载去掉了，开关还在。
        c.remove(&m.mountpoint).unwrap();
        assert!(c.load_all().unwrap().webdav);
        c.set(m.clone()).unwrap();
        c.set_webdav(false).unwrap();
        assert_eq!(
            c.load_all().unwrap(),
            Saved {
                mounts: vec![m.clone()],
                webdav: false
            }
        );
        c.remove(&m.mountpoint).unwrap();
        assert!(!c.file.exists());
    }

    #[test]
    fn a_file_that_cannot_be_understood_is_reported_and_left_alone() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("fs.db");
        std::fs::write(&db, b"").unwrap();
        let c = at(d.path(), &db);
        let cases: [&[u8]; 7] = [
            b"filestore-mounts 1\ndb X\nwebdav maybe\n",
            b"garbage\n",
            b"filestore-mounts 2\n",
            b"filestore-mounts 1\nmount /a / read_only=no allow_other=no\n",
            b"filestore-mounts 1\ndb /elsewhere/fs.db\n",
            b"\xff\xfe",
            b"filestore-mounts 1\ndb X\nmount /a / read_only=maybe allow_other=no\n",
        ];
        for bytes in cases {
            std::fs::write(&c.file, bytes).unwrap();
            let e = c.load().unwrap_err();
            assert!(e.contains("看不懂"), "{e}");
            assert!(c.set(sample("/mnt/x")).is_err());
            assert!(c.remove(Path::new("/mnt/x")).is_err());
            assert_eq!(std::fs::read(&c.file).unwrap(), bytes, "没有被覆盖");
        }
    }

    #[test]
    fn the_same_database_reached_by_different_paths_has_one_file() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("fs.db");
        std::fs::write(&db, b"").unwrap();
        let other = d.path().join("other.db");
        std::fs::write(&other, b"").unwrap();
        let sub = d.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let conf = d.path().join("conf");
        let a = AutoMounts::in_dir(&conf, &db).unwrap();
        let b = AutoMounts::in_dir(&conf, &sub.join("../fs.db")).unwrap();
        assert_eq!(a.file, b.file);
        assert!(a.file.starts_with(conf.join("mounts")));
        assert!(
            a.file
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("fs-")
        );
        assert_ne!(a.file, AutoMounts::in_dir(&conf, &other).unwrap().file);
        #[cfg(unix)]
        {
            let link = d.path().join("link.db");
            std::os::unix::fs::symlink(&db, &link).unwrap();
            assert_eq!(AutoMounts::in_dir(&conf, &link).unwrap().file, a.file);
        }
    }
}
