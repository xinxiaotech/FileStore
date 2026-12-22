//! 一个驱动进程：启动、收发消息、时限、结束。协议见外部驱动设计。
//!
//! 每个进程三个线程：写请求、读回答、读标准错误。调用者只等自己的那个请求，有时限；任何一处不对
//! （没有回应、不合协议、退出了）都结束整个进程，进行中的调用一起失败，不会等到一个晚到的回答。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

/// 一行消息最长多少字节。
const MAX_LINE: u64 = 64 * 1024;

/// 各处等多久。初值，没有调优。
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// `open` 最多等多久。
    pub open: Duration,
    /// 一个请求多久没有任何回答（包括“还在做”）就算没有回应。
    pub silent: Duration,
    /// 一个请求总共最多多久。
    pub total: Duration,
    /// 接入之前读身份标记最多多久：启动时大家都在等它。这时没有别的调用，结束它不耽误什么。
    pub probe: Duration,
    /// 接入最多多久。
    pub claim: Duration,
    /// 停止时等它自己退出多久。
    pub stop: Duration,
    /// 意外退出之后，第一次隔多久再启动，每次加倍，最多到 `pause_max`。
    pub pause: Duration,
    pub pause_max: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            open: Duration::from_secs(60),
            silent: Duration::from_secs(60),
            total: Duration::from_secs(30 * 60),
            probe: Duration::from_secs(30),
            claim: Duration::from_secs(2 * 60),
            stop: Duration::from_secs(8),
            pause: Duration::from_secs(1),
            pause_max: Duration::from_secs(60),
        }
    }
}

/// 一个成功的回答。
#[derive(Debug)]
pub struct Reply {
    pub fields: Map<String, Value>,
    /// 回答里写了 `body`（可以是 0 个字节）；没有写是 `None`。
    pub body: Option<Vec<u8>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CallError {
    /// 驱动回答的错误：类别和说明。
    Refused { class: String, message: String },
    /// 进程没了：退出了、没有回应、不合协议。
    Gone(String),
}

/// 一个请求各处最多等多久。
#[derive(Clone, Copy, Debug)]
pub struct Wait {
    /// 排队等前面的请求做完：不算没有回应。`None` 是不限，前面的各自有时限，总会轮到；有时限时下面
    /// 两个也从开始排队算起。
    pub turn: Option<Duration>,
    /// 发出之后多久没有消息就算没有回应。
    pub silent: Duration,
    /// 发出之后总共多久。
    pub total: Duration,
}

struct Slot {
    /// 最近一次听到它的消息。
    heard: Instant,
    /// 回答里的内容最多多少字节。
    max_body: u64,
    done: Option<Result<Reply, CallError>>,
}

#[derive(Default)]
struct State {
    next: u64,
    slots: HashMap<u64, Slot>,
    /// 正在排队的核对一类的请求（见 [`urgent`]）：先让它们做。
    urgent: usize,
    /// 其中读身份标记的。
    markers: usize,
    /// 不能再用了，和原因。
    dead: Option<String>,
    died_at: Option<Instant>,
    /// 正在停止：不再接受新的请求。
    stopping: bool,
}

/// 排队时先做的：核对存储位置还在不在、接入、停止。不能让一个接一个的大文件挡着它们。
fn urgent(op: &str) -> bool {
    matches!(op, "open" | "identity" | "claim" | "stat" | "close")
}

type Message = (Vec<u8>, Option<Vec<u8>>);

pub struct Process {
    label: String,
    state: Mutex<State>,
    changed: Condvar,
    /// 去掉它，写请求的线程就关掉驱动的标准输入。
    outbox: Mutex<Option<mpsc::Sender<Message>>>,
    /// 收走之后是 `None`。
    child: Mutex<Option<sys::Group>>,
    secrets: Vec<String>,
    /// 最多同时有几个没有回答的请求。
    concurrency: usize,
    last_stderr: Mutex<String>,
    pub started: Instant,
}

/// 还没有结束的全部驱动进程：退出之前要停掉它们。
static RUNNING: Mutex<Vec<Arc<Process>>> = Mutex::new(Vec::new());

/// 正在退出：不再启动新的。
static EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 停掉全部驱动进程，等它们自己退出一会儿，再不退的结束掉。程序退出之前调用。
pub fn stop_all() {
    EXITING.store(true, std::sync::atomic::Ordering::SeqCst);
    let all: Vec<_> = RUNNING.lock().unwrap().clone();
    std::thread::scope(|s| {
        for p in &all {
            s.spawn(|| p.stop(Timing::default().stop));
        }
    });
}

/// 马上结束全部驱动进程。
pub fn kill_all() {
    EXITING.store(true, std::sync::atomic::Ordering::SeqCst);
    let all: Vec<_> = RUNNING.lock().unwrap().clone();
    for p in all {
        p.fail("系统要退出了".into());
    }
}

/// 环境里系统自己的变量不给驱动：其中有登录密码。
fn own_variable(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy()
        .to_ascii_uppercase()
        .starts_with("FILESTORE_")
}

impl Process {
    /// 启动程序。`label` 是日志里的名字；`secrets` 是要遮住的值，`concurrency` 是它最多同时做几个
    /// 请求。
    pub fn spawn(
        label: &str,
        program: &Path,
        args: &[String],
        dir: &Path,
        secrets: Vec<String>,
        concurrency: usize,
    ) -> Result<Arc<Self>, String> {
        if EXITING.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("系统正在退出，不再启动驱动".into());
        }
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(dir)
            // Python 会把编译好的模块写在程序旁边，也就是驱动目录里：下次启动就算程序变了。
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, _) in std::env::vars_os() {
            if own_variable(&k) {
                cmd.env_remove(k);
            }
        }
        let mut secrets: Vec<String> = secrets.iter().flat_map(|s| spellings(s)).collect();
        // 一个密钥是另一个的一部分时，先遮长的。
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut child =
            sys::spawn(&mut cmd).map_err(|e| format!("启动不了 {}：{e}", program.display()))?;
        let pipes = child.pipes();
        let (tx, rx) = mpsc::channel::<Message>();
        let me = Arc::new(Self {
            label: label.to_string(),
            state: Mutex::default(),
            changed: Condvar::new(),
            outbox: Mutex::new(Some(tx)),
            child: Mutex::new(Some(child)),
            secrets,
            concurrency: concurrency.max(1),
            last_stderr: Mutex::default(),
            started: Instant::now(),
        });
        RUNNING.lock().unwrap().push(me.clone());
        let Some((mut stdin, stdout, stderr)) = pipes else {
            me.fail("没有拿到它的标准输入输出".into());
            return Err("没有拿到驱动的标准输入输出".into());
        };
        let threads = [
            {
                let me = me.clone();
                thread(move || {
                    for (line, body) in rx {
                        let sent = stdin
                            .write_all(&line)
                            .and_then(|()| stdin.write_all(body.as_deref().unwrap_or_default()))
                            .and_then(|()| stdin.flush());
                        // 它退出了：读回答的线程会说明原因，这里不抢着说。
                        if sent.is_err() {
                            std::thread::sleep(Duration::from_millis(200));
                            me.fail("它不再读请求".into());
                            return;
                        }
                    }
                })
            },
            {
                let me = me.clone();
                thread(move || {
                    let why = me.read_replies(BufReader::new(stdout));
                    me.fail(why);
                })
            },
            {
                let me = me.clone();
                thread(move || me.read_stderr(BufReader::new(stderr)))
            },
        ];
        if let Some(e) = threads.into_iter().find_map(Result::err) {
            me.fail("开不了线程".into());
            return Err(format!("开不了线程：{e}"));
        }
        Ok(me)
    }

    /// 等到驱动能再做一件事。返回时已经拿着状态的锁。
    fn turn(
        &self,
        op: &str,
        limit: Option<Duration>,
    ) -> Result<std::sync::MutexGuard<'_, State>, CallError> {
        let begun = Instant::now();
        let (urgent, marker) = (urgent(op), op == "identity");
        let mut s = self.state.lock().unwrap();
        s.urgent += usize::from(urgent);
        s.markers += usize::from(marker);
        let result = loop {
            if let Some(why) = &s.dead {
                break Err(CallError::Gone(why.clone()));
            }
            if s.stopping && op != "close" {
                break Err(CallError::Gone("正在停止".into()));
            }
            if s.slots.len() < self.concurrency && (urgent || s.urgent == 0) {
                break Ok(());
            }
            s = match limit.map(|l| l.checked_sub(begun.elapsed())) {
                None => self.changed.wait(s).unwrap(),
                Some(Some(left)) => self.changed.wait_timeout(s, left).unwrap().0,
                Some(None) => break Err(CallError::Gone("它一直忙着别的".into())),
            };
        };
        s.urgent -= usize::from(urgent);
        s.markers -= usize::from(marker);
        if urgent {
            // 让着它的可以接着看了。
            self.changed.notify_all();
        }
        result.map(|()| s)
    }

    /// 有读身份标记的请求在排队：前面的还在做，都没有超过时限。
    pub fn marker_queued(&self) -> bool {
        self.state.lock().unwrap().markers > 0
    }

    /// 发一个请求，等它的回答。同时没有回答的请求不超过说明文件里写的那么多，多的在这里排队。
    pub fn call(
        &self,
        op: &str,
        mut fields: Map<String, Value>,
        body: Option<Vec<u8>>,
        max_body: u64,
        Wait {
            turn,
            silent,
            total,
        }: Wait,
    ) -> Result<Reply, CallError> {
        let asked = Instant::now();
        let mut s = self.turn(op, turn)?;
        // 排队有时限的，几个时限都从开始排队算起。
        let begun = turn.map_or_else(Instant::now, |_| asked);
        s.next += 1;
        let id = s.next;
        s.slots.insert(
            id,
            Slot {
                heard: begun,
                max_body,
                done: None,
            },
        );
        drop(s);
        fields.insert("id".into(), json!(id));
        fields.insert("op".into(), json!(op));
        if let Some(b) = &body {
            fields.insert("body".into(), json!(b.len()));
        }
        let mut line = Value::Object(fields).to_string().into_bytes();
        line.push(b'\n');
        // 进程没了时发不出去：下面会看到。
        if let Some(tx) = self.outbox.lock().unwrap().as_ref() {
            let _ = tx.send((line, body));
        }
        let mut s = self.state.lock().unwrap();
        loop {
            let slot = s.slots.get(&id).expect("自己的请求");
            if slot.done.is_some() {
                let slot = s.slots.remove(&id).expect("自己的请求");
                // 空出来了：叫醒排队的。
                self.changed.notify_all();
                return slot.done.expect("刚看过");
            }
            if let Some(why) = s.dead.clone() {
                s.slots.remove(&id);
                return Err(CallError::Gone(why));
            }
            let now = Instant::now();
            let deadline = (slot.heard + silent).min(begun + total);
            if now >= deadline {
                let heard = slot.heard > begun;
                s.slots.remove(&id);
                drop(s);
                let after = now.duration_since(begun).as_secs_f32().ceil();
                let why = if heard && now >= begun + total {
                    format!("{op} 用了 {after} 秒还没有做完")
                } else {
                    format!("{op} 过了 {after} 秒没有回应")
                };
                self.fail(why.clone());
                return Err(CallError::Gone(why));
            }
            s = self.changed.wait_timeout(s, deadline - now).unwrap().0;
        }
    }

    /// 读回答，直到读不下去；返回原因。
    fn read_replies(&self, mut r: impl BufRead) -> String {
        loop {
            let mut line = Vec::new();
            match r.by_ref().take(MAX_LINE + 1).read_until(b'\n', &mut line) {
                Ok(0) => return "它退出了".into(),
                Ok(_) => {}
                Err(e) => return format!("读不到它的回答：{e}"),
            }
            if line.last() != Some(&b'\n') {
                return if line.len() as u64 > MAX_LINE {
                    "它的回答不合协议：一行太长".into()
                } else {
                    "它退出了，回答只写了一半".into()
                };
            }
            if let Err(why) = self.reply(&line, &mut r) {
                return why;
            }
        }
    }

    fn reply(&self, line: &[u8], r: &mut impl Read) -> Result<(), String> {
        let bad = |why: &str| {
            let text = String::from_utf8_lossy(line);
            format!("它的回答不合协议：{why}：{}", self.shown(&text, 120))
        };
        let Ok(Value::Object(mut m)) = serde_json::from_slice::<Value>(line) else {
            return Err(bad("不是一个 JSON 对象"));
        };
        let id = m
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("没有 id"))?;
        let max = {
            let mut s = self.state.lock().unwrap();
            let slot = s
                .slots
                .get_mut(&id)
                .filter(|s| s.done.is_none())
                .ok_or_else(|| bad("没有这个请求"))?;
            slot.heard = Instant::now();
            slot.max_body
        };
        let len = match m.get("body") {
            None => None,
            Some(v) => Some(v.as_u64().ok_or_else(|| bad("body 不是整数"))?),
        };
        if m.get("progress") == Some(&Value::Bool(true)) && m.get("ok").is_none() {
            return match len {
                None => Ok(()),
                Some(_) => Err(bad("progress 不能带内容")),
            };
        }
        let result = if m.get("ok") == Some(&Value::Bool(true)) {
            if len.unwrap_or(0) > max {
                return Err(bad("内容太长"));
            }
            let body = match len {
                Some(n) => Some(self.body(id, r, n)?),
                None => None,
            };
            Ok(Reply { fields: m, body })
        } else {
            if len.is_some() {
                return Err(bad("失败的回答不能带内容"));
            }
            let Some(Value::String(class)) = m.remove("error") else {
                return Err(bad("没有 ok，也没有 error"));
            };
            let message = m.get("message").and_then(Value::as_str).unwrap_or("");
            Err(CallError::Refused {
                class: self.shown(&class, 40),
                message: self.shown(message, 500),
            })
        };
        let mut s = self.state.lock().unwrap();
        // 等的人可能刚好等够了时间、走了。
        if let Some(slot) = s.slots.get_mut(&id) {
            slot.done = Some(result);
        }
        self.changed.notify_all();
        Ok(())
    }

    /// 一段段地读，不按它声称的长度先占内存；每读到一段都算听到了消息。
    fn body(&self, id: u64, r: &mut impl Read, len: u64) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        while (out.len() as u64) < len {
            let n = (len - out.len() as u64).min(256 * 1024);
            let got = r
                .by_ref()
                .take(n)
                .read_to_end(&mut out)
                .map_err(|e| format!("读不到它的回答：{e}"))?;
            if (got as u64) < n {
                return Err("它退出了，内容只写了一半".into());
            }
            if let Some(slot) = self.state.lock().unwrap().slots.get_mut(&id) {
                slot.heard = Instant::now();
            }
        }
        Ok(out)
    }

    /// 把标准错误按行记进日志；写得太多的省略。
    fn read_stderr(&self, mut r: impl BufRead) {
        const LINES: u32 = 50;
        const WINDOW: Duration = Duration::from_secs(10);
        let (mut since, mut lines, mut skipped) = (Instant::now(), 0, 0u64);
        loop {
            let mut line = Vec::new();
            match r.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            if line.len() as u64 == MAX_LINE && line.last() != Some(&b'\n') {
                // 太长：后面的不要。结尾可能正好断在密钥中间，去掉这么长。
                if r.skip_until(b'\n').is_err() {
                    break;
                }
                let longest = self.secrets.iter().map(String::len).max().unwrap_or(0);
                line.truncate(line.len().saturating_sub(longest));
            }
            let text = self.shown(&String::from_utf8_lossy(&line), 1000);
            if text.is_empty() {
                continue;
            }
            if since.elapsed() > WINDOW {
                if skipped > 0 {
                    eprintln!("[驱动 {}] （省略了 {skipped} 行）", self.label);
                }
                (since, lines, skipped) = (Instant::now(), 0, 0);
            }
            *self.last_stderr.lock().unwrap() = text.clone();
            if lines < LINES {
                lines += 1;
                eprintln!("[驱动 {}] {text}", self.label);
            } else {
                skipped += 1;
            }
        }
        if skipped > 0 {
            eprintln!("[驱动 {}] （省略了 {skipped} 行）", self.label);
        }
    }

    /// 驱动说的话，可以给人看的：遮住密钥的值，变成一行，太长的截断。先遮再截，不然截剩的半个密钥
    /// 认不出来。
    fn shown(&self, text: &str, max: usize) -> String {
        let mut out = text.to_string();
        for s in &self.secrets {
            out = out.replace(s.as_str(), "***");
        }
        one_line(&out, max)
    }

    pub fn alive(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.dead.is_none() && !s.stopping
    }

    pub fn died_at(&self) -> Option<Instant> {
        self.state.lock().unwrap().died_at
    }

    /// 为什么没了。自己退出的，标准错误里最后说的话多半是真正的原因。
    pub fn why(&self) -> Option<String> {
        let why = self.state.lock().unwrap().dead.clone()?;
        let said = self.last_stderr.lock().unwrap().clone();
        Some(if said.is_empty() || !why.starts_with("它退出了") {
            why
        } else {
            format!("{why}（它最后说：{said}）")
        })
    }

    /// 不再用它：记下第一个原因，进行中的调用都失败，结束整个进程组。
    pub fn fail(&self, why: String) {
        {
            let mut s = self.state.lock().unwrap();
            if s.dead.is_none() {
                s.dead = Some(why);
                s.died_at = Some(Instant::now());
            }
            self.changed.notify_all();
        }
        *self.outbox.lock().unwrap() = None;
        if let Some(mut child) = self.child.lock().unwrap().take() {
            child.kill();
        }
        RUNNING
            .lock()
            .unwrap()
            .retain(|p| !std::ptr::eq(p.as_ref(), self));
    }

    /// 请它放开资源、退出；`limit` 之内没有退出就结束它。可以重复调用。
    pub fn stop(&self, limit: Duration) {
        let begun = Instant::now();
        let first = {
            let mut s = self.state.lock().unwrap();
            if s.dead.is_some() {
                return;
            }
            !std::mem::replace(&mut s.stopping, true)
        };
        // 排着队的不再发了。
        self.changed.notify_all();
        if first {
            // 给它一大半的时间放开资源，留一点给退出。正忙着、轮不到的也只等这么久。
            let most = limit * 3 / 4;
            let wait = Wait {
                turn: Some(most),
                silent: most,
                total: most,
            };
            let _ = self.call("close", Map::new(), None, 0, wait);
            // 关掉它的标准输入。
            *self.outbox.lock().unwrap() = None;
        }
        let s = self.state.lock().unwrap();
        let left = limit.saturating_sub(begun.elapsed());
        let (s, _) = self
            .changed
            .wait_timeout_while(s, left, |s| s.dead.is_none())
            .unwrap();
        drop(s);
        self.fail("已经停止".into());
    }

    /// 有没有还没回答的请求。
    #[cfg(test)]
    pub fn waiting(&self) -> bool {
        !self.state.lock().unwrap().slots.is_empty()
    }

    #[cfg(test)]
    pub fn pid(&self) -> Option<u32> {
        self.child.lock().unwrap().as_ref().map(|c| c.pid())
    }
}

fn thread(f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new().spawn(f).map(drop)
}

/// 一个密钥在驱动的话里可能的写法：原样，和写在 JSON 字符串里的（引号、反斜线转义，别的语言还会把
/// 不是 ASCII 的写成 `\uXXXX`）。
fn spellings(secret: &str) -> Vec<String> {
    let quoted = Value::from(secret).to_string();
    let json = quoted[1..quoted.len() - 1].to_string();
    let mut ascii = String::new();
    for c in json.chars() {
        if c.is_ascii() {
            ascii.push(c);
        } else {
            for u in c.encode_utf16(&mut [0; 2]) {
                ascii.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    let mut out = vec![secret.to_string(), json, ascii];
    out.dedup();
    out
}

/// 变成一行，控制字符去掉，太长的截断。
fn one_line(s: &str, max: usize) -> String {
    let mut out: String = s
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect();
    if s.trim().chars().nth(max).is_some() {
        out.push('…');
    }
    out
}

type Pipes = (
    std::process::ChildStdin,
    std::process::ChildStdout,
    std::process::ChildStderr,
);

fn take_pipes(c: &mut Child) -> Option<Pipes> {
    Some((c.stdin.take()?, c.stdout.take()?, c.stderr.take()?))
}

/// 一个进程和它启动的子进程，一起结束。
#[cfg(unix)]
mod sys {
    use super::*;
    use std::os::unix::process::CommandExt;

    pub struct Group(Child);

    /// 自己的进程组：终端里的 Ctrl-C 不会先于系统停掉它，结束时连同它的子进程。
    pub fn spawn(cmd: &mut Command) -> std::io::Result<Group> {
        cmd.process_group(0).spawn().map(Group)
    }

    impl Group {
        pub fn pipes(&mut self) -> Option<Pipes> {
            take_pipes(&mut self.0)
        }

        #[cfg(test)]
        pub fn pid(&self) -> u32 {
            self.0.id()
        }

        /// 只调用一次，而且在收走它之前：这时进程组的编号一定还是它的。它已经退出时，组里可能还
        /// 留着它的子进程，也结束。
        pub fn kill(&mut self) {
            use rustix::process::{Pid, Signal, kill_process_group};
            if let Some(pid) = i32::try_from(self.0.id()).ok().and_then(Pid::from_raw) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            reap(&mut self.0);
        }
    }
}

#[cfg(windows)]
mod sys {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};

    /// 作业对象的句柄：关掉它（包括系统自己退出时）就结束里面的全部进程。
    struct Job(HANDLE);

    // SAFETY: 作业对象的句柄可以在任何线程里用。
    unsafe impl Send for Job {}

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: 句柄是自己建的，只关一次。
            unsafe { CloseHandle(self.0) };
        }
    }

    pub struct Group(Child, Option<Job>);

    /// 新的进程组不收终端的 Ctrl-C；放进作业对象，结束时连同它的子进程。
    pub fn spawn(cmd: &mut Command) -> std::io::Result<Group> {
        let child = cmd
            .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()?;
        let job = job_of(&child);
        Ok(Group(child, job))
    }

    fn job_of(child: &Child) -> Option<Job> {
        // SAFETY: 不要名字和安全描述符，传空指针；失败时返回空句柄。
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        let job = Job(handle);
        // SAFETY: 这个结构全零是有效的。
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: 指针指向上面的局部变量，长度如实传入；两个句柄都有效。
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of_val(&info) as u32,
            ) != 0
                && AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) != 0
        };
        ok.then_some(job)
    }

    impl Group {
        pub fn pipes(&mut self) -> Option<Pipes> {
            take_pipes(&mut self.0)
        }

        #[cfg(test)]
        pub fn pid(&self) -> u32 {
            self.0.id()
        }

        pub fn kill(&mut self) {
            if let Some(job) = &self.1 {
                // SAFETY: 句柄有效。
                unsafe { TerminateJobObject(job.0, 1) };
            }
            let _ = self.0.kill();
            reap(&mut self.0);
        }
    }
}

/// 收走结束了的进程。卡在内核里的收不走，等一会儿就算了：系统自己退出之后由 init 收走。
fn reap(child: &mut Child) {
    for _ in 0..100 {
        match child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            _ => return,
        }
    }
}
