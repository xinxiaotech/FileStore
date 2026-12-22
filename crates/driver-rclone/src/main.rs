//! FileStore 的外部驱动：经用户自己装的 rclone，把 object 存到网盘和对象存储上。
//!
//! 标准输入上是请求，标准输出上是回答，协议见外部驱动设计。每个请求一个线程（FileStore 自己限制
//! 同时有几个），请求在做的时候定期说一声“还在做”。
//!
//! - `rclone`：常驻的 rclone 和经它做的几件事。`place`：一个存储位置：目录布局、只创建、租约。

mod place;
mod rclone;

use std::collections::BTreeSet;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};

use place::Place;

const PROTOCOL: u64 = 1;

/// 隔多久说一声还在做。
const TICK: Duration = Duration::from_secs(10);

/// 回答一个错误：协议里的类别，和给用户看的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refuse {
    pub class: &'static str,
    pub message: String,
}

impl Refuse {
    fn new(class: &'static str, message: String) -> Self {
        Self { class, message }
    }
    pub fn not_found() -> Self {
        Self::new("not-found", String::new())
    }
    pub fn exists() -> Self {
        Self::new("already-exists", String::new())
    }
    pub fn mismatch() -> Self {
        Self::new("identity-mismatch", String::new())
    }
    /// 这台机器上另一个进程在用。
    pub fn busy() -> Self {
        Self::new("busy", String::new())
    }
    pub fn transient(message: String) -> Self {
        Self::new("transient", message)
    }
    pub fn attention(message: String) -> Self {
        Self::new("needs-attention", message)
    }
    pub fn unavailable(message: String) -> Self {
        Self::new("unavailable", message)
    }
}

/// 回答里的字段和内容。
type Answer = Result<(Map<String, Value>, Option<Vec<u8>>), Refuse>;

/// 标准输出，和还没有回答的请求。一把锁：回答之后就不会再对同一个请求说“还在做”。
struct Output {
    waiting: BTreeSet<u64>,
    /// 不再回答：写不进去了（FileStore 不在了），或者正在离开。
    broken: bool,
}

impl Output {
    fn send(&mut self, line: &Value, body: &[u8]) {
        if self.broken {
            return;
        }
        let mut out = std::io::stdout().lock();
        let sent = writeln!(out, "{line}")
            .and_then(|()| out.write_all(body))
            .and_then(|()| out.flush());
        self.broken = sent.is_err();
    }
}

static OUTPUT: Mutex<Output> = Mutex::new(Output {
    waiting: BTreeSet::new(),
    broken: false,
});

static PLACE: Mutex<Option<Arc<Place>>> = Mutex::new(None);

/// 用标准输出做一件事；写不进去了就离开。
fn output(f: impl FnOnce(&mut Output)) {
    let broken = {
        let mut o = OUTPUT.lock().unwrap();
        f(&mut o);
        o.broken
    };
    if broken {
        leave(1);
    }
}

/// 离开这个进程：放开存储位置（有时限），结束 rclone。所有的出口都走这里，不能留下 rclone。只做
/// 一次，别的线程走到这里就等着进程结束。
fn leave(code: i32) -> ! {
    static LEAVING: AtomicBool = AtomicBool::new(false);
    if LEAVING.swap(true, Ordering::SeqCst) {
        loop {
            std::thread::park();
        }
    }
    let place = PLACE.lock().unwrap().take();
    if let Some(p) = place {
        p.close();
    }
    rclone::kill();
    std::process::exit(code)
}

/// 不能再存取这个存储位置了（租约被别人拿走）：进行中的请求都回答原因，再离开。FileStore 会重新启动
/// 驱动，那时接入不上，存储位置就离线了；对方放开之后又接入得上。
fn abandon(why: &Refuse) -> ! {
    eprintln!("{}", why.message);
    {
        let mut o = OUTPUT.lock().unwrap();
        for id in std::mem::take(&mut o.waiting) {
            let line = json!({"id": id, "error": why.class, "message": why.message});
            o.send(&line, &[]);
        }
        // 这之后做完的不再回答：不能算数。
        o.broken = true;
    }
    leave(1)
}

fn answer(id: u64, answer: Answer) {
    let (mut line, body) = match answer {
        Ok((mut fields, body)) => {
            fields.insert("ok".into(), json!(true));
            if let Some(b) = &body {
                fields.insert("body".into(), json!(b.len()));
            }
            (fields, body)
        }
        Err(e) => {
            let mut m = Map::new();
            m.insert("error".into(), json!(e.class));
            m.insert("message".into(), json!(e.message));
            (m, None)
        }
    };
    line.insert("id".into(), json!(id));
    output(|o| {
        o.waiting.remove(&id);
        o.send(&Value::Object(line), body.as_deref().unwrap_or_default());
    });
}

fn field<'a>(request: &'a Value, name: &str) -> Result<&'a str, Refuse> {
    request[name]
        .as_str()
        .ok_or_else(|| Refuse::transient(format!("请求里没有 {name}")))
}

/// 32 个十六进制字符的 id。
fn id_field<'a>(request: &'a Value, name: &str) -> Result<&'a str, Refuse> {
    let v = field(request, name)?;
    if v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(v)
    } else {
        Err(Refuse::transient(format!("{name} 不对")))
    }
}

fn open(request: &Value) -> Result<Place, Refuse> {
    if request["protocol"].as_u64() != Some(PROTOCOL) {
        return Err(Refuse::attention(format!(
            "这个驱动只认协议版本 {PROTOCOL}"
        )));
    }
    let settings = &request["settings"];
    Place::open(
        field(settings, "remote")?,
        field(settings, "path")?,
        PathBuf::from(field(request, "state_dir")?),
    )
}

fn perform(place: &Arc<Place>, op: &str, request: &Value, body: Vec<u8>) -> Answer {
    let mut out = Map::new();
    let mut content = None;
    match op {
        "identity" => {
            out.insert("location".into(), json!(place.identity()?));
        }
        "init" => Place::init(place, id_field(request, "location")?)?,
        "claim" => Place::claim(place, id_field(request, "location")?)?,
        "put" => place.put(id_field(request, "object")?, &body)?,
        "get" => content = Some(place.get(id_field(request, "object")?)?),
        "delete" => place.delete(id_field(request, "object")?)?,
        "stat" => {
            let (total, free) = place.space()?;
            out.extend(total.map(|v| ("total".to_string(), json!(v))));
            out.extend(free.map(|v| ("free".to_string(), json!(v))));
        }
        "snapshot-put" => {
            place.put_snapshot(field(request, "name")?, field(request, "file")?.as_ref())?;
        }
        "snapshot-get" => {
            place.get_snapshot(field(request, "name")?, field(request, "file")?.as_ref())?;
        }
        "snapshot-list" => {
            out.insert("names".into(), json!(place.list_snapshots()?));
        }
        "snapshot-delete" => place.delete_snapshot(field(request, "name")?)?,
        "uninit" => place.uninit(id_field(request, "location")?)?,
        _ => return Err(Refuse::new("unsupported", String::new())),
    }
    Ok((out, content))
}

/// 主线程出了错也不留下 rclone。
struct Last;

impl Drop for Last {
    fn drop(&mut self) {
        rclone::kill();
    }
}

fn main() {
    let _last = Last;
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(TICK);
            output(|o| {
                for id in o.waiting.clone() {
                    o.send(&json!({"id": id, "progress": true}), &[]);
                }
            });
        }
    });
    let mut input = std::io::stdin().lock();
    loop {
        let mut line = Vec::new();
        // 读到结尾：FileStore 不在了。
        if input.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
            break;
        }
        let Ok(request) = serde_json::from_slice::<Value>(&line) else {
            eprintln!("看不懂的请求，退出");
            break;
        };
        let mut body = Vec::new();
        let len = request["body"].as_u64().unwrap_or(0);
        if !matches!(input.by_ref().take(len).read_to_end(&mut body), Ok(n) if n as u64 == len) {
            break;
        }
        let (Some(id), Some(op)) = (request["id"].as_u64(), request["op"].as_str()) else {
            eprintln!("请求里没有 id 或 op，退出");
            break;
        };
        output(|o| {
            o.waiting.insert(id);
        });
        let place = PLACE.lock().unwrap().clone();
        match (op, place) {
            ("open", None) => {
                let r = open(&request).map(|p| {
                    *PLACE.lock().unwrap() = Some(Arc::new(p));
                    let mut m = Map::new();
                    m.insert("protocol".into(), json!(PROTOCOL));
                    m.insert("snapshots".into(), json!(true));
                    (m, None)
                });
                answer(id, r);
            }
            ("close", _) => {
                let place = PLACE.lock().unwrap().take();
                if let Some(p) = place {
                    p.close();
                }
                answer(id, Ok((Map::new(), None)));
                leave(0);
            }
            (_, None) => answer(id, Err(Refuse::transient("还没有打开".into()))),
            (_, Some(p)) => {
                let op = op.to_string();
                std::thread::spawn(move || answer(id, perform(&p, &op, &request, body)));
            }
        }
    }
    leave(0);
}
