//! 听端口、一个连接一个线程地读请求、发响应。

use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use filestore_core::util::caught;

use crate::auth::auth_configured;
use crate::http;
use crate::http::{Request, Response};

pub struct Server {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Server {
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 监听地址是不是本机：只有本机的页面才允许改元数据库的路径。
pub(crate) fn listen_is_loopback(addr: &str) -> bool {
    let host = addr.rsplit_once(':').map_or(addr, |(h, _)| h);
    let host = host.trim_matches(['[', ']']);
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// 处理一个请求时崩溃了，只这个请求失败：回答 500（响应还没开始发时），并用 `crashed` 告诉用户。
pub(crate) fn spawn(
    addr: &str,
    handler: Arc<dyn Fn(Request) -> Response + Send + Sync>,
    crashed: Arc<dyn Fn(String) + Send + Sync>,
) -> std::io::Result<Server> {
    let listener = TcpListener::bind(addr)?;
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() && !auth_configured() {
        eprintln!(
            "注意：界面监听在 {addr}，但没有设置登录，只接受这台机器上的连接；要让别的机器连，请设置环境变量 FILESTORE_AUTH=用户名:密码"
        );
    }
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    let (handler, crashed) = (handler.clone(), crashed.clone());
                    std::thread::spawn(move || {
                        let crashed = |why| {
                            let line = format!("处理网页请求时遇到程序错误：{why}");
                            crashed(line.clone());
                            Response::error(500, &line)
                        };
                        let resp = match http::read_request(&stream) {
                            Ok(req) => caught(|| handler(req)).unwrap_or_else(crashed),
                            Err(code) => Response::error(code, "bad request"),
                        };
                        // 发到一半崩溃的，连接就这样断开，对方收到的比说好的短。
                        if let Err(why) = caught(|| http::write_response(&stream, resp)) {
                            crashed(why);
                        }
                        // 请求体没读完就关连接，系统会发 RST，客户端可能读不到响应：
                        // 先关写端，再把对方还在发的内容有限地读掉。
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = std::io::copy(&mut (&stream).take(1 << 20), &mut std::io::sink());
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    Ok(Server {
        addr,
        stop,
        handle: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    /// 一个请求崩溃了：它得到 500，用户被告知，之后的请求照常。
    #[test]
    fn a_request_that_panics_is_answered_reported_and_does_not_stop_the_server() {
        let said = Arc::new(Mutex::new(Vec::new()));
        let log = said.clone();
        let server = spawn(
            "127.0.0.1:0",
            Arc::new(|req| {
                assert!(req.path != "/bad", "测试");
                Response::json(200, "{}".into())
            }),
            Arc::new(move |line| log.lock().unwrap().push(line)),
        )
        .unwrap();
        let get = |path: &str| {
            let mut c = std::net::TcpStream::connect(server.addr).unwrap();
            write!(c, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut answer = String::new();
            c.read_to_string(&mut answer).unwrap();
            answer
        };
        let bad = get("/bad");
        assert!(
            bad.starts_with("HTTP/1.1 500") && bad.contains("程序错误：测试"),
            "{bad}"
        );
        assert!(get("/ok").starts_with("HTTP/1.1 200"));
        assert_eq!(*said.lock().unwrap(), ["处理网页请求时遇到程序错误：测试"]);
    }
}
