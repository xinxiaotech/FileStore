//! 挂上和撤掉：起会话、卸载、撤掉断开的旧挂载。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use filestore_core::naming::Fs;
#[cfg(target_os = "linux")]
use filestore_core::naming::Watch;
#[cfg(target_os = "linux")]
use fuser::INodeNo;
use fuser::{Config, MountOption, SessionACL};

use crate::FuseFs;
use crate::mount_table::{Below, is_ours, mount_id, mounts_below};

/// 挂载选项。
#[derive(Clone, Default)]
pub struct MountOptions {
    /// 让其他用户也能访问（需要 /etc/fuse.conf 里启用 user_allow_other，除非以超级用户运行）。
    pub allow_other: bool,
    pub read_only: bool,
    /// 文件一直打开着时，在别处改了的内容也马上读得到；只读的挂载总是这样。只在 Linux 上有。
    ///
    /// 平常不开：内核只看修改时间变没变，不分是谁改的，自己每写一次，这个文件缓存着的内容也全部作废。
    pub fresh_contents: bool,
    /// 挂载文件系统里的哪个目录（inode 号）；0 表示整个文件系统。
    pub root: u64,
}

fn config(o: &MountOptions) -> Config {
    let mut cfg = Config::default();
    cfg.mount_options = vec![
        MountOption::FSName("filestore".into()),
        MountOption::Subtype("filestore".into()),
        // 权限由内核查，不能去掉：见 [`CHECKED_BY_KERNEL`]。
        MountOption::DefaultPermissions,
        // 网页和命令行能把文件的属主改成 root、设上 setuid 位：不能让它在这台机器上起作用。
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    if o.read_only {
        cfg.mount_options.push(MountOption::RO);
    }
    if o.allow_other {
        cfg.acl = SessionACL::All;
    }
    cfg.n_threads = Some(4);
    cfg
}

/// 挂载并阻塞，直到被卸载（例如 `fusermount3 -u`）。
pub fn mount(fs: Arc<Fs>, mountpoint: &Path, allow_other: bool) -> std::io::Result<()> {
    let opts = MountOptions {
        allow_other,
        ..Default::default()
    };
    fuser::mount(FuseFs::new(fs.clone()), mountpoint, &config(&opts))?;
    fs.flush_all();
    Ok(())
}

/// 一个在后台运行的挂载。
pub struct Mounted {
    session: Option<fuser::BackgroundSession>,
    fs: Arc<Fs>,
    mountpoint: std::path::PathBuf,
    detacher: Detacher,
}

/// 只撤挂载点、别的什么也不管的句柄：进程马上要直接退出时用。见 [`Detacher::detach`]。
#[derive(Clone)]
pub struct Detacher(Arc<Detach>);

struct Detach {
    /// 挂载之前就解析好的挂载点：之后不用再去访问它，它的会话可能已经没有线程能回答了。
    path: std::path::PathBuf,
    /// 系统给这个挂载的标识，认出同一个目录上现在的是不是它；看不到时是 `None`。
    id: Option<String>,
    /// 已经卸载、放手，或者会话已经结束（在外面被卸载了）。标识会马上被系统给下一个挂载用，所以光看
    /// 标识不够。
    gone: Arc<AtomicBool>,
}

impl Detacher {
    /// 挂载点，挂载时解析好的。
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// 会话结束了：挂载已经不在，这个目录上再有什么都不是它。
    pub fn ended(&self) -> bool {
        self.0.gone.load(Ordering::SeqCst)
    }

    /// 请系统撤掉挂载点，不等会话结束，不写出数据；正被使用的，让它先从目录树上消失（macOS 上
    /// 强制卸载）。挂载点上现在的不是这个挂载时什么也不做。最多等 `limit`。
    ///
    /// 正被使用、里面又挂着别的文件系统时不撤，返回它们的挂载点：撤掉会把它们一起撤掉。`siblings` 是
    /// 同一个进程的全部挂载，它们反正都要没了，挂在里面不算。
    pub fn detach(
        &self,
        limit: Duration,
        siblings: &[Detacher],
    ) -> std::io::Result<Vec<std::path::PathBuf>> {
        let d = &*self.0;
        let ours = || !d.gone.load(Ordering::SeqCst) && mount_id(&d.path) == d.id && d.id.is_some();
        if !ours() {
            return Ok(vec![]);
        }
        #[cfg(target_os = "linux")]
        let busy = ["-u", "-z"].as_slice();
        #[cfg(target_os = "macos")]
        let busy = ["-f"].as_slice();
        if umount_command(&d.path, UNMOUNT, limit / 2).is_ok() || !ours() {
            return Ok(vec![]);
        }
        let sibling = |m: &Below| {
            let same = |s: &Detacher| s.0.path == m.path && s.0.id.as_ref() == Some(&m.id);
            siblings.iter().any(same)
        };
        let mut below = mounts_below(&d.path);
        below.retain(|m| !sibling(m));
        if below.is_empty() {
            umount_command(&d.path, busy, limit / 2)?;
        }
        Ok(below.into_iter().map(|m| m.path).collect())
    }
}

/// 挂载并立即返回；同一个进程里可以同时有多个挂载，共用同一个文件系统。
pub fn spawn(fs: Arc<Fs>, mountpoint: &Path, opts: &MountOptions) -> std::io::Result<Mounted> {
    let root = if opts.root == 0 { 1 } else { opts.root };
    let path = std::fs::canonicalize(mountpoint)?;
    let mut front = FuseFs::with_root(fs.clone(), root);
    front.fresh_contents = opts.fresh_contents || opts.read_only;
    let gone = front.gone.clone();
    #[cfg(target_os = "linux")]
    let watch = front.watch.clone();
    let session = fuser::spawn_mount(front, mountpoint, &config(opts))?;
    #[cfg(target_os = "linux")]
    tell_kernel(session.notifier(), watch, root)?;
    Ok(Mounted {
        session: Some(session),
        fs,
        mountpoint: mountpoint.to_path_buf(),
        detacher: Detacher(Arc::new(Detach {
            id: mount_id(&path),
            path,
            gone,
        })),
    })
}

/// 起一个线程，把在别处改了的 inode 告诉这个挂载的内核，让它丢掉缓存的属性，下次用到时重新来取；挂载
/// 结束时线程也结束。
///
/// 不在处理请求的线程里做：内核处理通知时可能要等正在进行的请求。
///
/// 只丢属性，这不用等任何请求。改了的名字不通知（最多过 [`TTL`] 看得到），因为没有稳妥的办法：
/// 单独作废一个名字，内核要先拿目录的锁，锁可能正被等着本进程答复的程序拿着，这个等待打断不了，这时
/// 本进程被强杀就收不走，挂载断不开，那个程序也一直等下去；让全部名字一起过期的，会把挂在里面的别的
/// 文件系统撤掉。
///
/// 文件内容也不在这里作废：内核要先拿到缓存着的每一页的锁，正在读的页要等本进程答复才放开，等待同样
/// 打断不了。答复不了的时候（存储位置没有回应、还没轮到）本进程被强杀，这个线程收不走，挂载断不开，
/// 等着的程序也一直等下去（试过）。[`MountOptions::fresh_contents`] 换一头来做：这里照常只丢属性，
/// 读文件的程序读之前重新取，看到修改时间变了，由它自己丢掉旧的内容；本进程从不等，没了也只是它收到错误。
///
/// 只在 Linux 上做：macFUSE 没有核对过，那里命名层自己再查一遍权限。
#[cfg(target_os = "linux")]
fn tell_kernel(notifier: fuser::Notifier, watch: Arc<Watch>, root: u64) -> std::io::Result<()> {
    std::thread::Builder::new().spawn(move || {
        while let Some(changed) = watch.wait() {
            for ino in changed {
                let ino = match ino {
                    i if i == root => 1,
                    // 整个文件系统的根不在这个挂载里，它的编号在这里是别的目录。
                    1 => continue,
                    i => i,
                };
                // 失败了也没有关系：缓存很快自己过期。
                let _ = notifier.inval_inode(INodeNo(ino), -1, 0);
            }
        }
    })?;
    Ok(())
}

impl Mounted {
    pub fn detacher(&self) -> Detacher {
        self.detacher.clone()
    }

    /// 卸载，并把没刷出的数据写出去。挂载点正忙（有程序在里面）时返回错误，挂载保持原样，
    /// 之后可以再试。
    pub fn unmount(&mut self) -> std::io::Result<()> {
        // 先让系统卸载：失败时挂载和这个句柄都还在，不会丢掉对它的控制。
        system_unmount(&self.mountpoint)?;
        self.detacher.0.gone.store(true, Ordering::SeqCst);
        // 内核那边已经断开，会话线程随之结束；丢掉句柄时它会再试一次卸载，那次会失败，无妨。
        self.session.take();
        self.fs.flush_all();
        Ok(())
    }

    /// 挂载已经被外部卸载了：放手，不再卸载。丢掉句柄会按路径再卸载一次，可那时挂在这个
    /// 目录上的可能已经是别的文件系统（macOS 上总会卸；Linux 上懒卸载后还有程序开着里面的
    /// 东西时也会卸）。所以这里不让它运行收尾：会话线程等内核连接断开后自己结束，结束时把
    /// 没刷出的数据写出去；留下的只有一个设备句柄和一点内存，到进程退出为止。
    pub fn abandon(mut self) {
        self.detacher.0.gone.store(true, Ordering::SeqCst);
        std::mem::forget(self.session.take());
    }
}

/// 系统的卸载命令，和平常卸载时的参数。
#[cfg(target_os = "linux")]
const PROG: &str = "fusermount3";

#[cfg(target_os = "linux")]
const UNMOUNT: &[&str] = &["-u"];

#[cfg(target_os = "macos")]
const PROG: &str = "umount";

#[cfg(target_os = "macos")]
const UNMOUNT: &[&str] = &[];

/// 在专门的线程里运行外部命令，等它做完，返回它的结果。
///
/// 存储位置里打开着的文件（例如锁文件）会跟着文件描述符表复制给子进程，子进程开始运行程序之前要把
/// 它们关掉；所在的用户态文件系统或网络文件系统没有回应时，这一步就卡住，卸载命令根本没有运行。
/// 所以运行命令的线程用自己的描述符表，里面只有标准输入输出。
fn run_clean<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let job: Job = Box::new(move || {
        let _ = tx.send(f());
    });
    clean_threads()
        .lock()
        .unwrap()
        .send(job)
        .expect("专门的线程不会退出");
    rx.recv().expect("命令的线程没有正常结束")
}

/// 告诉内核：别的程序写的数据要靠这个进程才能落盘，它要内存时不要让它反过来等那些数据写完。
///
/// 内核腾内存时会让要内存的进程等脏数据写出去。同一台机器上又挂着经 NFS 导出的这个文件系统时，
/// 那些脏数据正等着本进程处理，就互相等住了。只对调用它的线程和它之后起的线程有效，所以要最先做。
/// 需要 `CAP_SYS_RESOURCE`（root 有）；没有时做不成，照常运行，不提示：只有上面那种用法才需要它。
#[cfg(target_os = "linux")]
fn declare_io_flusher() {
    // `linux/prctl.h` 里的 PR_SET_IO_FLUSHER，Linux 5.6 起有；更早的内核返回错误。
    const PR_SET_IO_FLUSHER: libc::c_int = 57;
    // SAFETY: 只改本线程的一个标志，没有指针参数。
    unsafe { libc::prctl(PR_SET_IO_FLUSHER, 1, 0, 0, 0) };
}

/// 常驻进程一启动就调用，在起别的线程、接入存储位置之前：声明自己替别人写数据（见
/// [`declare_io_flusher`]），准备好运行卸载命令的线程（见 [`run_clean`]；接入存储位置之后再准备，
/// 已经打开的文件要先从新的描述符表里关掉，照样会卡住）。
pub fn prepare() {
    #[cfg(target_os = "linux")]
    declare_io_flusher();
    run_clean(|| ());
}

type Job = Box<dyn FnOnce() + Send>;

fn clean_threads() -> &'static Mutex<std::sync::mpsc::Sender<Job>> {
    static THREADS: std::sync::OnceLock<Mutex<std::sync::mpsc::Sender<Job>>> =
        std::sync::OnceLock::new();
    THREADS.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::spawn(move || {
            #[cfg(target_os = "linux")]
            // SAFETY: 只让这个线程换用一张自己的描述符表，关掉新表里 3 以上的；它和它起的线程不用
            // 别处打开的描述符。做不成（旧内核）时照旧共用。
            unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    libc::CLOSE_RANGE_UNSHARE,
                );
            }
            // 每件事一个线程，用的是和这里同一张表。
            for job in rx {
                std::thread::spawn(job);
            }
        });
        Mutex::new(tx)
    })
}

/// 运行卸载命令，最多等 `limit`；等不到就结束它，算失败。
fn umount_command(path: &Path, args: &[&str], limit: Duration) -> std::io::Result<()> {
    let path = path.to_path_buf();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    run_clean(move || run_umount(&path, &args, limit))
}

fn run_umount(path: &Path, args: &[String], limit: Duration) -> std::io::Result<()> {
    let mut child = std::process::Command::new(PROG)
        .args(args)
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let deadline = std::time::Instant::now() + limit;
    loop {
        if let Some(st) = child.try_wait()? {
            return if st.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!("{PROG} 失败：{st}")))
            };
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            return Err(std::io::Error::other(format!("{PROG} 没有回应")));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn system_unmount(path: &Path) -> std::io::Result<()> {
    let mut command = std::process::Command::new(PROG);
    command.args(UNMOUNT).arg(path);
    let out = run_clean(move || command.output())
        .map_err(|e| std::io::Error::new(e.kind(), format!("{PROG}：{e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ))
    }
}

/// [`detach_dead`] 做了什么。
#[derive(Debug, PartialEq, Eq)]
pub enum Dead {
    /// 没有断开的旧挂载。
    None,
    /// 有，撤掉了。
    Detached,
    /// 有，但它下面还挂着这些：撤掉它会把它们一起撤掉，所以没有动。
    Covered(Vec<std::path::PathBuf>),
}

/// 挂载它的进程已经没了（被强杀、断电之外的崩溃），挂载点还留着、访问它只会报“没有连接”的，撤掉它。
/// 只撤本程序的：系统的挂载表里这个路径最上面的是本程序的挂载，**并且**已经断开；别的程序的、还有进程
/// 在服务的，都不动。里面又挂着别的文件系统的也不动：它们自己还好好的，可能正有程序在用。
pub fn detach_dead(mountpoint: &Path) -> std::io::Result<Dead> {
    // 断开的挂载点自己可能解析不了，上一级可以。
    let path = std::fs::canonicalize(mountpoint).or_else(|e| {
        match (mountpoint.parent(), mountpoint.file_name()) {
            (Some(dir), Some(name)) => Ok(std::fs::canonicalize(dir)?.join(name)),
            _ => Err(e),
        }
    })?;
    #[cfg(target_os = "linux")]
    let (dead, lazily) = ([libc::ENOTCONN].as_slice(), ["-u", "-z"].as_slice());
    #[cfg(target_os = "macos")]
    let (dead, lazily) = ([libc::ENOTCONN, libc::ENXIO].as_slice(), ["-f"].as_slice());
    let is_dead = || {
        std::fs::read_dir(&path)
            .err()
            .and_then(|e| e.raw_os_error())
            .is_some_and(|n| dead.contains(&n))
    };
    // 上几次都没有正常退出时可能叠着几层。
    let mut done = Dead::None;
    for _ in 0..16 {
        if !(is_dead() && is_ours(&path)) {
            break;
        }
        let below = mounts_below(&path);
        if !below.is_empty() {
            return Ok(Dead::Covered(below.into_iter().map(|m| m.path).collect()));
        }
        umount_command(&path, lazily, Duration::from_secs(5))?;
        done = Dead::Detached;
    }
    Ok(done)
}
