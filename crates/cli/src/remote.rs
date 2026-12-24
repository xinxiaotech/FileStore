//! 命令行和常驻进程（serve、mount）之间的本地协议。
//!
//! 常驻进程在本机回环地址上监听，把地址和随机令牌写进元数据库旁边的 `<元数据库>.daemon.addr`
//! （仅本人可读）。命令行发现有常驻进程在运行，就把命令连同标准输入发过去，由它执行，
//! 再把输出和结果带回来。这个文件只是线索：有没有常驻进程以 `.daemon` 锁为准。
//!
//! 帧格式：
//! - 请求：一行 `FILESTORE-CLI 2 <令牌>`，命令行的当前目录（u32 长度加内容），参数个数（u32），每个参数（同样），
//!   随后是标准输入的若干块（u32 长度加内容），长度 0 表示结束。
//! - 回应：若干帧（1 字节类型、u32 长度、内容）：1 标准输出，2 标准错误，3 结束（内容 1 字节，
//!   0 成功、1 失败），4 进度（马上显示在标准错误上）。

use std::ffi::{OsStr, OsString};
use std::io::{self, BufWriter, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const MAGIC: &str = "FILESTORE-CLI 2";
const OUT: u8 = 1;
const ERR: u8 = 2;
const DONE: u8 = 3;
const NOTE: u8 = 4;
const MAX_ARGS: u32 = 1000;
const MAX_ARG_LEN: u32 = 1 << 20;
const CHUNK: usize = 1 << 20;

pub fn endpoint_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".daemon.addr");
    PathBuf::from(name)
}

#[derive(Clone)]
pub struct Endpoint {
    pub addr: String,
    pub token: String,
}

pub fn read_endpoint(db: &Path) -> Option<Endpoint> {
    let text = std::fs::read_to_string(endpoint_path(db)).ok()?;
    let (addr, token) = text.trim().split_once(' ')?;
    Some(Endpoint {
        addr: addr.into(),
        token: token.into(),
    })
}

fn publish(db: &Path, ep: &Endpoint) -> io::Result<()> {
    let path = endpoint_path(db);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 文件可能是以前留下的，权限不一定对。
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    write!(f, "{} {}", ep.addr, ep.token)
}

/// 常驻进程这一侧：收到命令后执行。参数是命令行参数（不含程序名）、标准输入和输出、发来命令的那一头。
pub type Handler = dyn Fn(Vec<OsString>, &mut dyn Read, &mut dyn Write, &Client<'_>) -> Result<(), String>
    + Send
    + Sync;

/// 发来命令、等着结果的命令行。
pub struct Client<'a> {
    stream: &'a TcpStream,
    /// 它的当前目录；不知道时是空的。
    dir: PathBuf,
}

impl Client<'_> {
    /// 命令行已经退出（比如按了 Ctrl-C）。标准输入读完之后才看得出来。
    pub fn gone(&self) -> bool {
        filestore_web::http::peer_gone(self.stream)
    }

    /// 它给的一个本机路径：相对的按它的当前目录算。
    pub fn path(&self, p: &Path) -> Result<PathBuf, String> {
        path_in(&self.dir, p)
    }

    /// 告诉它进行到哪里了。
    pub fn note(&self, text: &str) {
        let _ = write_frame(&mut &*self.stream, NOTE, text.as_bytes());
    }
}

/// `p` 按命令行的当前目录 `dir`（不知道时是空的）算是哪里。
fn path_in(dir: &Path, p: &Path) -> Result<PathBuf, String> {
    // Windows 的 `C:文件` 是 C 盘自己的当前目录里的，这里不知道那是哪个目录。只有盘符的是挂载点。
    let mut parts = p.components();
    let on_drive = matches!(parts.next(), Some(Component::Prefix(_))) && !p.has_root();
    if on_drive && parts.next().is_some() {
        return Err(format!(
            "{} 的盘符后面没有反斜杠，不知道是那个盘的哪个目录里的，请写完整的路径",
            p.display()
        ));
    }
    if dir.as_os_str().is_empty() && !p.has_root() {
        return Err(format!(
            "不知道现在在哪个目录，请写完整的路径：{}",
            p.display()
        ));
    }
    Ok(dir.join(p))
}

pub struct Listener {
    db: PathBuf,
    addr: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Listener {
    pub fn start(db: &Path, handler: Arc<Handler>) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?.to_string();
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).map_err(|e| io::Error::other(e.to_string()))?;
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        publish(
            db,
            &Endpoint {
                addr: addr.clone(),
                token: token.clone(),
            },
        )?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let (handler, token) = (handler.clone(), token.clone());
                std::thread::spawn(move || {
                    let _ = serve_one(conn, &token, &*handler);
                });
            }
        });
        Ok(Self {
            db: db.to_path_buf(),
            addr,
            stop,
            thread: Some(thread),
        })
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 连一下自己，让阻塞的 accept 返回。
        let _ = TcpStream::connect(&self.addr);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(endpoint_path(&self.db));
    }
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn read_line(r: &mut impl Read) -> io::Result<String> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while line.len() < 256 {
        r.read_exact(&mut b)?;
        if b[0] == b'\n' {
            return Ok(String::from_utf8_lossy(&line).into_owned());
        }
        line.push(b[0]);
    }
    Err(io::Error::other("请求头太长"))
}

/// 一个参数或路径：在 Unix 上原样，在 Windows 上换成 UTF-8。
fn write_os(w: &mut impl Write, s: &OsStr) -> io::Result<()> {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(s);
    #[cfg(not(unix))]
    let text = s.to_string_lossy();
    #[cfg(not(unix))]
    let bytes = text.as_bytes();
    w.write_all(&(bytes.len() as u32).to_be_bytes())?;
    w.write_all(bytes)
}

fn read_os(r: &mut impl Read) -> io::Result<OsString> {
    let n = read_u32(r)?;
    if n > MAX_ARG_LEN {
        return Err(io::Error::other("参数太长"));
    }
    let mut b = vec![0u8; n as usize];
    r.read_exact(&mut b)?;
    #[cfg(unix)]
    return Ok(std::os::unix::ffi::OsStringExt::from_vec(b));
    #[cfg(not(unix))]
    return Ok(String::from_utf8_lossy(&b).into_owned().into());
}

fn write_frame(w: &mut impl Write, tag: u8, data: &[u8]) -> io::Result<()> {
    w.write_all(&[tag])?;
    w.write_all(&(data.len() as u32).to_be_bytes())?;
    w.write_all(data)
}

/// 把写入的内容切成回应帧。
struct FrameWriter<'a> {
    stream: &'a TcpStream,
    tag: u8,
}

impl Write for FrameWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(CHUNK);
        write_frame(&mut &*self.stream, self.tag, &buf[..n])?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self.stream).flush()
    }
}

/// 把请求里的标准输入块还原成一个字节流。
struct ChunkReader<'a> {
    stream: &'a TcpStream,
    left: usize,
    done: bool,
}

impl Read for ChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.left == 0 {
            if self.done {
                return Ok(0);
            }
            let n = read_u32(&mut &*self.stream)? as usize;
            if n == 0 {
                self.done = true;
            }
            self.left = n;
        }
        let want = buf.len().min(self.left);
        let got = (&*self.stream).read(&mut buf[..want])?;
        if got == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= got;
        Ok(got)
    }
}

fn serve_one(stream: TcpStream, token: &str, handler: &Handler) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut input = &stream;
    let header = read_line(&mut input)?;
    if header != format!("{MAGIC} {token}") {
        write_frame(&mut &stream, ERR, "令牌不对".as_bytes())?;
        return write_frame(&mut &stream, DONE, &[1]);
    }
    let dir = PathBuf::from(read_os(&mut input)?);
    let argc = read_u32(&mut input)?;
    if argc > MAX_ARGS {
        return Err(io::Error::other("参数太多"));
    }
    let args = (0..argc)
        .map(|_| read_os(&mut input))
        .collect::<io::Result<Vec<_>>>()?;
    // 标准输入可能很久才来，不再限时。
    stream.set_read_timeout(None)?;
    let mut stdin = ChunkReader {
        stream: &stream,
        left: 0,
        done: false,
    };
    let mut out = BufWriter::new(FrameWriter {
        stream: &stream,
        tag: OUT,
    });
    let result = handler(
        args,
        &mut stdin,
        &mut out,
        &Client {
            stream: &stream,
            dir,
        },
    );
    out.flush()?;
    drop(out);
    // 命令没读完的输入要读掉：带着没读的数据关闭连接会让对方收到“连接被重置”，丢掉已发出的输出。
    let _ = io::copy(&mut stdin, &mut io::sink());
    match result {
        Ok(()) => write_frame(&mut &stream, DONE, &[0])?,
        Err(msg) => {
            write_frame(&mut &stream, ERR, msg.as_bytes())?;
            write_frame(&mut &stream, DONE, &[1])?;
        }
    }
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

/// 命令行这一侧：把命令发给常驻进程执行。成功返回 `Ok(())`；常驻进程执行后报告的失败
/// 作为 `Err` 返回（已经是可以直接显示的说明）。
pub fn call(
    ep: &Endpoint,
    args: &[OsString],
    stdin: Option<&mut dyn Read>,
    stdout: &mut dyn Write,
) -> Result<(), String> {
    let stream = TcpStream::connect(&ep.addr).map_err(|e| {
        format!(
            "服务（serve 或 mount）在运行，但连不上它（{}）：{e}。它可能刚退出，稍后再试",
            ep.addr
        )
    })?;
    let io_err = |e: io::Error| format!("和运行中的服务通信失败：{e}");
    {
        let mut w = BufWriter::new(&stream);
        writeln!(w, "{MAGIC} {}", ep.token).map_err(io_err)?;
        let dir = std::env::current_dir().unwrap_or_default();
        write_os(&mut w, dir.as_os_str()).map_err(io_err)?;
        w.write_all(&(args.len() as u32).to_be_bytes())
            .map_err(io_err)?;
        for a in args {
            write_os(&mut w, a).map_err(io_err)?;
        }
        if let Some(src) = stdin {
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = src.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                w.write_all(&(n as u32).to_be_bytes()).map_err(io_err)?;
                w.write_all(&buf[..n]).map_err(io_err)?;
            }
        }
        w.write_all(&0u32.to_be_bytes()).map_err(io_err)?;
        w.flush().map_err(io_err)?;
    }
    let mut r = &stream;
    let mut message = String::new();
    loop {
        let mut tag = [0u8; 1];
        r.read_exact(&mut tag).map_err(io_err)?;
        let n = read_u32(&mut r).map_err(io_err)? as usize;
        let mut data = vec![0u8; n];
        r.read_exact(&mut data).map_err(io_err)?;
        match tag[0] {
            OUT => stdout.write_all(&data).map_err(|e| e.to_string())?,
            NOTE => eprintln!("{}", String::from_utf8_lossy(&data)),
            ERR => message.push_str(&String::from_utf8_lossy(&data)),
            DONE => {
                return if data.first() == Some(&0) {
                    Ok(())
                } else {
                    Err(message)
                };
            }
            _ => return Err("服务的回应无法理解".into()),
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_path_relative_to_a_drive_is_refused() {
        let at = |p: &str| path_in(Path::new(r"D:\work"), Path::new(p));
        assert!(at("C:foo").unwrap_err().contains("完整的路径"));
        assert_eq!(at("foo"), Ok(PathBuf::from(r"D:\work\foo")));
        assert_eq!(at(r"C:\foo"), Ok(PathBuf::from(r"C:\foo")));
        assert_eq!(at("Z:"), Ok(PathBuf::from("Z:")));
    }
}
