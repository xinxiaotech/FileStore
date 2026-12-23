//! 一个常驻的 rclone（`rclone rcd`），和经它的 HTTP 接口做的几件事。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::Refuse;

/// 查、删、读小东西最多等多久。rclone 自己有时限和重试，这里只防它卡住。
const SHORT: Duration = Duration::from_secs(3 * 60);
/// 传一个文件最多等多久。
const LONG: Duration = Duration::from_secs(25 * 60);
/// 启动最多等多久：机器很忙时要好些秒。比 FileStore 等驱动启动的时间短，好说出原因。
const START: Duration = Duration::from_secs(50);

/// 启动了的 rclone。只有一个，放在这里：不管从哪里退出都要结束它。
enum Running {
    No,
    Yes(Child),
    /// 正在退出：不再启动。
    Never,
}

static RUNNING: Mutex<Running> = Mutex::new(Running::No);

/// 结束 rclone，从此不再启动。可以重复调用。
pub fn kill() {
    let mut r = RUNNING.lock().unwrap();
    if let Running::Yes(c) = &mut *r {
        let _ = c.kill();
        let _ = c.wait();
    }
    *r = Running::Never;
}

/// 启动它，记在 [`RUNNING`] 里；返回它的标准错误。
fn spawn(cmd: &mut Command) -> std::io::Result<ChildStderr> {
    let mut r = RUNNING.lock().unwrap();
    if matches!(*r, Running::Never) {
        return Err(std::io::Error::other("正在退出"));
    }
    die_with_us(cmd);
    let mut child = cmd.spawn()?;
    let stderr = child.stderr.take();
    *r = Running::Yes(child);
    stderr.ok_or_else(|| std::io::Error::other("没有拿到它的标准错误"))
}

/// 这个驱动被强行结束、来不及结束 rclone 时，由系统结束它。只有 Linux 能这样（而且要由活得和进程
/// 一样久的线程启动它，这里是主线程）；别的系统上 FileStore 结束驱动时连同它的子进程一起结束。
#[cfg(target_os = "linux")]
fn die_with_us(cmd: &mut Command) {
    use rustix::process::{Signal, getpid, getppid, set_parent_process_death_signal};
    use std::os::unix::process::CommandExt;
    let me = getpid();
    // SAFETY: 分叉之后、换成新程序之前只做两个系统调用，不分配内存，不拿锁。
    unsafe {
        cmd.pre_exec(move || {
            set_parent_process_death_signal(Some(Signal::KILL))?;
            // 设好之前驱动就没了：不会再有信号来。
            if getppid() == Some(me) {
                Ok(())
            } else {
                Err(std::io::ErrorKind::NotFound.into())
            }
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn die_with_us(_: &mut Command) {}

pub struct Rclone {
    address: String,
    /// 请求头里的登录。
    login: String,
    /// 问过了，这种远端给不出空间：不再问。
    no_space: AtomicBool,
}

fn random_hex() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("系统随机数不可用");
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// 找 rclone：驱动自己的目录里有就用那个，再到程序搜索路径和几个常见的地方找（从桌面、随登录启动的
/// 程序，搜索路径里常常没有后面这些）。
fn find() -> PathBuf {
    let name = format!("rclone{}", std::env::consts::EXE_SUFFIX);
    let own = std::env::current_exe()
        .ok()
        .and_then(|p| Some(p.parent()?.join(&name)));
    let on_path = std::env::var_os("PATH").unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    own.into_iter()
        .chain(std::env::split_paths(&on_path).map(|d| d.join(&name)))
        .chain(["/usr/local/bin", "/opt/homebrew/bin"].map(|d| Path::new(d).join(&name)))
        .chain(
            home.iter()
                .flat_map(|h| [".local/bin", "bin"].map(|d| h.join(d).join(&name))),
        )
        .find(|p| p.is_absolute() && p.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

impl Rclone {
    pub fn start() -> Result<Self, Refuse> {
        let (user, pass) = (random_hex(), random_hex());
        let stderr = spawn(
            Command::new(find())
                .args([
                    "rcd",
                    "--rc-addr=127.0.0.1:0",
                    "--rc-serve",
                    "--ask-password=false",
                    "--contimeout=15s",
                    "--timeout=2m",
                    "--low-level-retries=5",
                    "--log-level=NOTICE",
                ])
                // 不放在参数里：别的用户看得到参数。
                .env("RCLONE_RC_USER", &user)
                .env("RCLONE_RC_PASS", &pass)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped()),
        )
        .map_err(|e| {
            Refuse::attention(format!(
                "启动不了 rclone（{e}）：先装上它，让 FileStore 找得到，再用 rclone config 配好远端"
            ))
        })?;
        let (tx, rx) = mpsc::channel();
        let said = Arc::new(Mutex::new(String::new()));
        let last = said.clone();
        std::thread::spawn(move || {
            let mut tx = Some(tx);
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let found = line
                    .split("http://")
                    .nth(1)
                    .filter(|_| line.contains("remote control"))
                    .map(|a| a.trim_end().trim_end_matches('/').to_string());
                match (found, &tx) {
                    (Some(a), Some(t)) => {
                        let _ = t.send(a);
                        tx = None;
                    }
                    // “没有这个文件”“给不出空间”是平常的回答，不是出错。
                    _ if ["object not found", "directory not found", "support about"]
                        .iter()
                        .any(|w| line.contains(w)) => {}
                    // 别的都转进 FileStore 的日志。
                    _ => {
                        eprintln!("rclone: {line}");
                        *last.lock().unwrap() = line;
                    }
                }
            }
        });
        // 没有启动好的，驱动退出时结束它：打不开的驱动 FileStore 会停掉。
        let address = rx.recv_timeout(START).map_err(|e| match e {
            // 它自己退出了：配置文件读不了、参数不认识（太旧）之类的。
            mpsc::RecvTimeoutError::Disconnected => {
                Refuse::attention(format!("rclone 启动之后就退出了：{}", said.lock().unwrap()))
            }
            mpsc::RecvTimeoutError::Timeout => {
                Refuse::transient(format!("rclone 过了 {} 秒还没有启动好", START.as_secs()))
            }
        })?;
        Ok(Self {
            address,
            login: base64(format!("{user}:{pass}").as_bytes()),
            no_space: AtomicBool::new(false),
        })
    }

    /// 发一个请求，返回状态码、内容和内容确定是不是完整的。
    fn http(
        &self,
        head: &str,
        body: &[u8],
        wait: Duration,
    ) -> Result<(u16, Vec<u8>, bool), Refuse> {
        let lost = |e: std::io::Error| Refuse::transient(format!("和 rclone 的连接断了：{e}"));
        let mut s = match TcpStream::connect(&self.address) {
            Ok(s) => s,
            // 它没了：驱动跟着退出，由 FileStore 过一会儿重新启动两个。
            Err(e) => {
                let alive = match &mut *RUNNING.lock().unwrap() {
                    Running::Yes(c) => matches!(c.try_wait(), Ok(None)),
                    // 正在退出。
                    _ => true,
                };
                if alive {
                    return Err(lost(e));
                }
                eprintln!("rclone 自己退出了");
                crate::leave(1);
            }
        };
        s.set_read_timeout(Some(wait)).map_err(lost)?;
        s.set_write_timeout(Some(SHORT)).map_err(lost)?;
        // HTTP/1.0：回答不分块，读到连接关掉为止。
        let head = format!(
            "{head} HTTP/1.0\r\nHost: 127.0.0.1\r\nAuthorization: Basic {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            self.login,
            body.len()
        );
        s.write_all(head.as_bytes())
            .and_then(|()| s.write_all(body))
            .map_err(lost)?;
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).map_err(lost)?;
        let status = line
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| Refuse::transient("看不懂 rclone 的回答".into()))?;
        let mut length = None;
        loop {
            line.clear();
            if r.read_line(&mut line).map_err(lost)? == 0 || line.trim_end().is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                length = v.trim().parse::<u64>().ok();
            }
        }
        let mut out = Vec::new();
        r.take(length.unwrap_or(u64::MAX))
            .read_to_end(&mut out)
            .map_err(lost)?;
        if length.is_some_and(|n| n != out.len() as u64) {
            return Err(Refuse::transient("rclone 的回答断在了半路".into()));
        }
        Ok((status, out, length.is_some()))
    }

    /// 调用一个接口。`Ok(None)` 是没有这个文件或目录。
    fn rc(&self, command: &str, input: &Value, wait: Duration) -> Result<Option<Value>, Refuse> {
        // 长一些的列表它不写长度；断在半路的 JSON 看不懂，不会当成完整的。
        let (status, body, _) = self.http(
            &format!("POST /{command}"),
            input.to_string().as_bytes(),
            wait,
        )?;
        if status == 200 {
            return serde_json::from_slice(&body)
                .map(Some)
                .map_err(|e| Refuse::transient(format!("看不懂 rclone 的回答：{e}")));
        }
        missing_or_error(status, &body)
    }

    /// 文件的大小；没有这个文件是 `None`。
    pub fn size(&self, fs: &str, remote: &str) -> Result<Option<i64>, Refuse> {
        let input = json!({"fs": fs, "remote": remote,
            "opt": {"filesOnly": true, "noModTime": true, "noMimeType": true}});
        let Some(v) = self.rc("operations/stat", &input, SHORT)? else {
            return Ok(None);
        };
        match &v["item"] {
            Value::Null => Ok(None),
            item => Ok(Some(item["Size"].as_i64().unwrap_or(-1))),
        }
    }

    /// 读出整个文件；没有是 `None`。
    pub fn read(&self, fs: &str, remote: &str) -> Result<Option<Vec<u8>>, Refuse> {
        let path = escape(&format!("[{fs}]/{remote}"));
        let (status, body, whole) = self.http(&format!("GET /{path}"), &[], SHORT)?;
        if status == 200 {
            // 没有长度就分不清是读完了还是断在半路。
            if !whole {
                return Err(Refuse::transient("rclone 的回答没有写长度".into()));
            }
            return Ok(Some(body));
        }
        missing_or_error(status, &body)
    }

    /// 复制一个文件，两边都可以在本机。`replace`：目标已有时换掉；假时目标已有、内容不同就失败。
    pub fn copy(&self, from: (&str, &str), to: (&str, &str), replace: bool) -> Result<(), Refuse> {
        let config = if replace {
            json!({"IgnoreTimes": true})
        } else {
            json!({"Immutable": true})
        };
        let input = json!({"srcFs": from.0, "srcRemote": from.1,
            "dstFs": to.0, "dstRemote": to.1, "_config": config});
        match self.rc("operations/copyfile", &input, LONG)? {
            Some(_) => Ok(()),
            None => Err(Refuse::not_found()),
        }
    }

    /// 删掉一个文件；本来就没有时返回假。
    pub fn delete(&self, fs: &str, remote: &str) -> Result<bool, Refuse> {
        let input = json!({"fs": fs, "remote": remote});
        Ok(self.rc("operations/deletefile", &input, SHORT)?.is_some())
    }

    /// 一个目录里的文件名；没有这个目录时是空的。
    pub fn list(&self, fs: &str, remote: &str) -> Result<Vec<String>, Refuse> {
        let input = json!({"fs": fs, "remote": remote,
            "opt": {"filesOnly": true, "noModTime": true, "noMimeType": true}});
        let v = self
            .rc("operations/list", &input, SHORT)?
            .unwrap_or(Value::Null);
        let list = v["list"].as_array().cloned().unwrap_or_default();
        Ok(list
            .iter()
            .filter_map(|i| i["Name"].as_str().map(str::to_string))
            .collect())
    }

    /// 总空间和可用空间；这种远端给不出时都是空的。
    pub fn space(&self, fs: &str) -> Result<(Option<u64>, Option<u64>), Refuse> {
        if self.no_space.load(Ordering::Relaxed) {
            return Ok((None, None));
        }
        match self.rc("operations/about", &json!({"fs": fs}), SHORT) {
            Ok(v) => {
                let v = v.unwrap_or(Value::Null);
                Ok((v["total"].as_u64(), v["free"].as_u64()))
            }
            Err(e) if e.message.contains("about") && e.message.contains("support") => {
                self.no_space.store(true, Ordering::Relaxed);
                Ok((None, None))
            }
            Err(e) => Err(e),
        }
    }

    /// 一个目录里的文件和目录，名字相对于它；`deep`：连同下面各层的。没有这个目录是 `None`。
    pub fn names(&self, fs: &str, dir: &str, deep: bool) -> Result<Option<Vec<String>>, Refuse> {
        let input = json!({"fs": fs, "remote": dir,
            "opt": {"recurse": deep, "noModTime": true, "noMimeType": true}});
        let Some(v) = self.rc("operations/list", &input, SHORT)? else {
            return Ok(None);
        };
        let list = v["list"].as_array().cloned().unwrap_or_default();
        let name = |i: &Value| {
            let path = i["Path"].as_str()?;
            let rest = path.strip_prefix(dir).unwrap_or(path);
            Some(rest.trim_start_matches('/').to_string())
        };
        Ok(Some(list.iter().filter_map(name).collect()))
    }

    /// 删掉一个目录。先看过它是空的：不是空的时，有的远端会报错，有的不会。
    pub fn remove_dir(&self, fs: &str, dir: &str) -> Result<(), Refuse> {
        let input = json!({"fs": fs, "remote": dir});
        self.rc("operations/rmdir", &input, SHORT).map(drop)
    }
}

fn missing_or_error<T>(status: u16, body: &[u8]) -> Result<Option<T>, Refuse> {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let text = v["error"].as_str().unwrap_or("没有说明原因");
    // 状态是 404 的还有“没有这个接口”，说法不一样。
    if status == 404 && (text.contains("object not found") || text.contains("directory not found"))
    {
        return Ok(None);
    }
    Err(classify(text))
}

/// rclone 只给出文字：按里面的字眼归类。认不出的当作临时错误。
fn classify(text: &str) -> Refuse {
    let t = text.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    let class = if has(&[
        "no space left",
        "not enough space",
        "insufficient storage",
        "quota exceeded",
        "quotaexceeded",
        "storagequota",
        "disk full",
    ]) {
        "no-space"
    } else if has(&["read-only file system"]) {
        "read-only"
    } else if has(&[
        "didn't find section in config",
        "couldn't decrypt configuration",
        "unauthorized",
        "invalid_grant",
        "couldn't fetch token",
        "access denied",
        "accessdenied",
        "permission denied",
        "invalidaccesskeyid",
        "signaturedoesnotmatch",
        "unable to authenticate",
        "status code: 401",
        "status code: 403",
        "statuscode: 401",
        "statuscode: 403",
        "forbidden",
    ]) {
        "needs-attention"
    } else if has(&[
        "connection refused",
        "connection reset",
        "no such host",
        "network is unreachable",
        "no route to host",
        "i/o timeout",
        "dial tcp",
        "context deadline exceeded",
    ]) {
        "unavailable"
    } else {
        "transient"
    };
    Refuse {
        class,
        message: text.to_string(),
    }
}

fn escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn base64(data: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = u32::from(c[0]) << 16
            | u32::from(*c.get(1).unwrap_or(&0)) << 8
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(char::from(SET[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_encodings() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(escape("[r:a b]/é"), "%5Br%3Aa%20b%5D/%C3%A9");
    }

    #[test]
    fn errors_are_told_apart_by_what_rclone_says() {
        let class = |t: &str| classify(t).class;
        assert_eq!(
            class("dial tcp 10.0.0.1:22: connect: connection refused"),
            "unavailable"
        );
        assert_eq!(
            class("didn't find section in config file (\"x\")"),
            "needs-attention"
        );
        assert_eq!(class("write: no space left on device"), "no-space");
        assert_eq!(class("something else"), "transient");
        let none = br#"{"error":"object not found"}"#;
        assert!(missing_or_error::<()>(404, none).unwrap().is_none());
        // 远端没有配好不能说成“没有这个文件”。
        let e = br#"{"error":"didn't find section in config file (\"x\")"}"#;
        assert!(missing_or_error::<()>(404, e).is_err());
    }
}
