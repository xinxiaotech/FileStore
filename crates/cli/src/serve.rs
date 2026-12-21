//! serve 和 mount：运行常驻进程，直到收到退出信号。

use std::path::PathBuf;
use std::sync::Arc;

use crate::cli::Failure;
use crate::daemon::start_daemon;
use crate::open::*;

pub(crate) fn serve(db: &Option<PathBuf>, listen: String, webdav: bool) -> Result<(), Failure> {
    // 退出信号和“文件系统已创建”走同一个通道。
    enum Msg {
        Stop,
        Created,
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
            "还没有文件系统 {}：请在浏览器打开 http://{}/ 创建",
            path.display(),
            setup.addr
        );
        match rx.recv() {
            Ok(Msg::Created) => setup.stop(),
            _ => return Ok(()),
        }
        db = Some(chosen.lock().unwrap().clone());
    }
    let stop = tx.clone();
    let daemon = start_daemon(
        open_all(&db, Need::Data)?,
        Some(&listen),
        webdav,
        Arc::new(move || {
            let _ = stop.send(Msg::Stop);
        }),
    )?;
    let _ = rx.recv();
    daemon.fs.flush_all();
    daemon.stop();
    Ok(())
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
    let (tx, rx) = std::sync::mpsc::channel();
    let stop = tx.clone();
    let daemon = start_daemon(
        open_all(db, Need::Data)?,
        web.as_deref(),
        webdav,
        Arc::new(move || {
            let _ = stop.send(());
        }),
    )?;
    // 命令行给的这个挂载只在这次运行里有效，不记进本机配置。它的挂载点上已经有一条
    // 自动挂载的记录时不挂：换掉那条记录就等于悄悄取消了它的自动挂载。
    let mounted = if daemon.mounts.listed(&mountpoint) {
        Err(format!(
            "{} 记在这台机器的自动挂载里，启动时已经按记录处理过（见上面）；要换选项，请用 serve 启动后先清除它的记录再挂载",
            mountpoint.display()
        ))
    } else {
        daemon
            .mounts
            .mount_this_run(&mountpoint, &subtree, read_only, allow_other)
    };
    if let Err(e) = mounted {
        daemon.stop();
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
    daemon.stop();
    Ok(())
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
