//! 设置页用的接口：检查和备份元数据库、改文件系统名称、停止常驻进程。

use std::path::Path;

use filestore_core::meta::Meta;

use crate::http::{Request, Response};
use crate::{R, Services, bad, fs_err, json, need_post, ok, param};

/// 一次元数据库检查的结果。
pub struct DbCheck {
    /// 检查的时间（毫秒）。
    pub at: u64,
    pub ok: bool,
    /// 有问题时的说明；完好时为空。
    pub message: String,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// 上次备份：没有备份过时 `last` 和 `target` 是 null。
pub(crate) fn backup_json(svc: &Services) -> String {
    let last = svc.meta.last_backup().ok().flatten();
    json::object(&[
        ("last", json::opt_u64(last.as_ref().map(|(at, _)| *at))),
        (
            "target",
            last.as_ref()
                .map_or("null".into(), |(_, target)| json::string(target)),
        ),
    ])
}

/// 这次启动以来最近一次检查的结果；没检查过是 null。
pub(crate) fn db_check_json(svc: &Services) -> String {
    match &*svc.db_check.lock().unwrap() {
        Some(c) => json::object(&[
            ("at", c.at.to_string()),
            ("ok", c.ok.to_string()),
            ("message", json::string(&c.message)),
        ]),
        None => "null".into(),
    }
}

/// 检查元数据库的完整性。另开一个只读连接来查，不挡住正在进行的读写。
/// 检查出问题不算请求失败：结果在回应里，也记在状态里。
pub(crate) fn metadata_verify(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let result = Meta::verify(Path::new(&svc.db_path));
    let check = DbCheck {
        at: now_ms(),
        ok: result.is_ok(),
        message: result.err().map(|e| e.to_string()).unwrap_or_default(),
    };
    *svc.db_check.lock().unwrap() = Some(check);
    Ok(Response::json(200, db_check_json(svc)))
}

/// 把元数据库备份到运行服务的机器上的一个文件（一致的快照，写完后检查完整性）。
/// 目标已经存在时拒绝，不覆盖。有存储位置启用了加密时备份也加密，`plain=1` 是不加密。
pub(crate) fn metadata_backup(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let dest = param(req, "path")?;
    let path = Path::new(dest);
    if !path.is_absolute() {
        return Err(bad("路径要写成绝对路径"));
    }
    if path.exists() {
        return Err((409, format!("{dest} 已存在，不覆盖；换一个文件名")));
    }
    if let Some(dir) = path.parent().filter(|d| !d.is_dir()) {
        return Err(bad(format!("目录 {} 不存在", dir.display())));
    }
    let plain = crate::flag(req, "plain")?;
    filestore_core::snapshot::backup(&svc.meta, path, plain).map_err(fs_err)?;
    svc.meta.record_backup(now_ms(), dest).map_err(fs_err)?;
    Ok(Response::json(200, backup_json(svc)))
}

/// 给文件系统起名或改名；空串是去掉名字。
pub(crate) fn fs_name(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    svc.meta.set_fs_name(param(req, "name")?).map_err(fs_err)?;
    Ok(ok())
}

/// 停止常驻进程：和收到退出信号一样，先把没写完的数据写完、卸载全部挂载，再退出。
/// 回应发出之后才开始停。
pub(crate) fn stop(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let Some(stop) = svc.stop.clone() else {
        return Err((501, "这个进程不能从网页停止".into()));
    };
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        stop();
    });
    Ok(ok())
}
