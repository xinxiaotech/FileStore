//! serve 和 mount：运行常驻进程，直到收到退出信号。

use std::path::PathBuf;
use std::sync::Arc;

use crate::cli::Failure;
use crate::daemon::start_daemon;
use crate::open::*;

pub(crate) fn serve(db: &Option<PathBuf>, listen: String, webdav: bool) -> Result<(), Failure> {
    crate::mounts::prepare();
    // 退出信号和“文件系统已创建”走同一个通道。
    enum Msg {
        Stop,
        Created,
        Opened(Box<Result<Opened, Failure>>),
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = tx.clone();
    ctrlc::set_handler(move || {
        let _ = stop.send(Msg::Stop);
    })
    .map_err(|e| e.to_string())?;
    // 数据库还不存在：先只提供一个创建页面，创建完成后换成正常的服务。
    let mut db = db.clone();
    if let Some(path) = db.clone().filter(|p| !p.exists()) {
        if crate::daemon::held(&path) {
            return Err(crate::daemon::still_held(&path));
        }
        // 旁边留着原来的 WAL：不是第一次用，是元数据库丢了，不能引导用户新建一个。
        filestore_core::recovery::refuse_leftovers(&path)?;
        let created = tx.clone();
        let chosen = Arc::new(std::sync::Mutex::new(path.clone()));
        let result = chosen.clone();
        let default = path.clone();
        let setup = filestore_web::serve_setup(
            &listen,
            path.display().to_string(),
            Arc::new(move |req: filestore_web::CreateRequest| {
                let target = match req.path {
                    Some(p) => {
                        let p = PathBuf::from(p);
                        if !p.is_absolute() {
                            return Err("路径要写成绝对路径".into());
                        }
                        p
                    }
                    None => default.clone(),
                };
                create_fs(&target, req.tile_size, req.owner, req.name.as_deref())?;
                *result.lock().unwrap() = target;
                let _ = created.send(Msg::Created);
                Ok(())
            }),
        )
        .map_err(|e| e.to_string())?;
        eprintln!(
            "还没有文件系统 {}：请在浏览器打开 http://{}/ 创建。如果原来有、是元数据库丢了，不要创建：停止这个进程，用 metadata recover 从存储位置里的快照恢复",
            path.display(),
            setup.addr
        );
        match rx.recv() {
            Ok(Msg::Created) => setup.stop(),
            _ => return Ok(()),
        }
        db = Some(chosen.lock().unwrap().clone());
    }
    // 接入存储位置可能要等很久（网络上的、驱动没有回应的）：在单独的线程里做，这期间也能停止。
    let opened = tx.clone();
    std::thread::spawn(move || opened.send(Msg::Opened(Box::new(open_all(&db, Need::Daemon)))));
    let opened = loop {
        match rx.recv() {
            Ok(Msg::Opened(o)) => break (*o)?,
            Ok(Msg::Created) => {}
            _ => {
                eprintln!("还在接入存储位置，不等了，停止");
                return Ok(());
            }
        }
    };
    let stop = tx.clone();
    let daemon = start_daemon(
        opened,
        Some(&listen),
        webdav,
        Arc::new(move || {
            let _ = stop.send(Msg::Stop);
        }),
    )?;
    let _ = rx.recv();
    daemon.stop()
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    all(windows, feature = "winfsp")
))]
pub(crate) fn mount(
    db: &Option<PathBuf>,
    mountpoint: PathBuf,
    allow_other: bool,
    web: Option<String>,
    webdav: bool,
    subtree: String,
    read_only: bool,
) -> Result<(), Failure> {
    crate::mounts::prepare();
    let opened = open_all(db, Need::Daemon)?;
    // 命令行给的这个挂载只在这次运行里有效，不记进本机配置。它的挂载点上已经有一条自动挂载的
    // 记录时：选项相同，就是那个自动挂载，启动时按记录挂上；不同的，什么也不挂就退出，
    // 免得悄悄换掉那条记录。本机配置读不了时这里不管，启动时会报告。
    let shown = mountpoint.display().to_string();
    let target = crate::mounts::normalize(&mountpoint)?;
    let recorded = crate::local_config::AutoMounts::for_db(&opened.db_path)
        .and_then(|c| c.load())
        .ok()
        .and_then(|list| list.into_iter().find(|m| m.mountpoint == target));
    if let Some(r) = &recorded
        && !crate::mounts::same_options(r, &subtree, read_only, allow_other)
    {
        return Err(format!(
            "{shown} 记在这台机器的自动挂载里，记下的选项和这次给的不同（记下的：{}），没有挂载任何东西。\
             要按这次的选项挂，先用 filestore mounts auto {shown} --off 去掉那条记录再运行；\
             要按记下的选项挂，就给同样的选项，或者用 serve 启动；也可以换一个目录",
            crate::mounts::line(
                &r.mountpoint,
                None,
                &r.subtree,
                r.read_only,
                r.allow_other,
                true,
                false
            )
        ));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = tx.clone();
    let daemon = start_daemon(
        opened,
        web.as_deref(),
        webdav,
        Arc::new(move || {
            let _ = stop.send(());
        }),
    )?;
    let mounted = if recorded.is_some() {
        // 就是那个自动挂载：启动时已经按记录挂过了。
        match daemon.mounts.status_of(&mountpoint) {
            Some(crate::mounts::Status::Mounted) => {
                eprintln!("{shown} 是这台机器记下的自动挂载，已经按记录挂上");
                Ok(())
            }
            _ => Err(format!(
                "{shown} 是这台机器记下的自动挂载，启动时没有挂上（原因见上面）"
            )),
        }
    } else {
        daemon
            .mounts
            .mount_this_run(&mountpoint, &subtree, read_only, allow_other)
    };
    if let Err(e) = mounted {
        let _ = daemon.stop();
        return Err(e);
    }
    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })
    .map_err(|e| e.to_string())?;
    eprintln!("已挂载 {}，Ctrl-C 卸载", mountpoint.display());
    // Ctrl-C，或者已经没有挂着的了（用户在外面把它卸载了），都结束。被外部卸载的挂载
    // 留在列表里，但不算挂着：只剩这样的记录时也结束。
    let any_mounted = || {
        let list = daemon.mounts.list();
        list.iter()
            .any(|m| m.status == crate::mounts::Status::Mounted)
    };
    loop {
        match rx.recv_timeout(std::time::Duration::from_secs(1)) {
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if any_mounted() => {}
            _ => break,
        }
    }
    daemon.stop()
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    all(windows, feature = "winfsp")
)))]
pub(crate) fn mount(
    _db: &Option<PathBuf>,
    _mountpoint: PathBuf,
    _allow_other: bool,
    _web: Option<String>,
    _webdav: bool,
    _subtree: String,
    _read_only: bool,
) -> Result<(), Failure> {
    Err("这个版本不带挂载；用 serve --webdav 启动后，在系统里连接 WebDAV 地址（/dav/）。Windows 上要挂载需要安装 WinFsp 并使用带 winfsp 特性的版本".into())
}
