//! 几组端到端测试共用的：运行命令、起一个常驻进程、发网页请求。
//!
//! 只放各组用起来完全一样的。要记下常驻进程说过的话、能停止再起、按信号退出这类各有不同的，留在
//! 用它的那一组里。

// 每组测试是单独编译的程序，用不到其中几个时不算没用的代码。
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// 运行一个命令，要求它成功；失败时带出它写到标准错误的。
pub fn cli(db: &Path, args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}：{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// 创建文件系统，并把整个文件系统的保留空间设成 0。测试的存储位置都在临时目录里，内置默认的
/// 保留空间比较的是那里真实的可用空间：不设成 0，测试过不过就取决于机器上还剩多少空间。
pub fn create_fs(db: &Path, args: &[&str]) {
    cli(db, &[&["fs", "create"], args].concat());
    cli(db, &["fs", "set", "--reserve", "0"]);
}

/// 测试起的常驻进程，丢掉时强行结束。
pub struct Server(pub Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 对已有的文件系统启动服务，返回它和网页的地址。
pub fn serve(db: &Path, extra: &[&str]) -> (Server, String) {
    let child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .args(extra)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Server(child);
    let addr = web_address(&mut server.0);
    (server, addr)
}

/// 等常驻进程说出网页界面的地址，返回它。标准错误要接在管道上；之后写的在别的线程里读掉：
/// 读端不能提前关掉，也不能写满，否则服务写日志会失败或者堵住。
pub fn web_address(child: &mut Child) -> String {
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let mut said = String::new();
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动：{said}");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
        said.push_str(&l);
    };
    std::thread::spawn(move || for _ in lines.lines() {});
    addr
}

/// 网页接口的写请求要带的请求头。
pub const X: (&str, &str) = ("X-Requested-With", "filestore");

/// 发一次请求，返回状态码、回应的头和正文。
pub fn request(
    addr: &str,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    let mut req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)
        .unwrap_or_else(|e| panic!("{method} {target}: {e}"));
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, head, raw[split + 4..].to_vec())
}

/// 同 [`request`]，不要回应的头。
pub fn http(
    addr: &str,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let (code, _, body) = request(addr, method, target, headers, body);
    (code, body)
}
