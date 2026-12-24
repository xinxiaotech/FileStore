//! 目录和文件的接口：列目录、算大小、新建目录、改名、删除。一个文件的详情在 `file_info_api`，上传下载在
//! `transfer_api`。

use filestore_core::data::{PlacementStatus, Readable};
use filestore_core::locations;
use filestore_core::naming::path::{parent_of, resolve};
use filestore_core::naming::{Attr, Ctx, Fs, FsError, Ino, Kind};
use filestore_core::placement::LocationNames;
use filestore_core::storage::LocationId;

use crate::file_info_api::{file_at, min_copies_json};
use crate::http::{Request, Response};
use crate::params::{flag, need_post, param};
use crate::reply::{R, bad, fs_err, ok};
use crate::{Services, json};

/// 存储位置 id 对应的名字；已经移除的存储位置没有名字，用 id 代替。
pub(crate) struct Names(pub(crate) LocationNames);

impl Names {
    pub(crate) fn load(svc: &Services) -> Self {
        Names(locations::names(&svc.meta).unwrap_or_default())
    }

    pub(crate) fn of(&self, id: LocationId) -> String {
        self.0
            .get(id)
            .map_or_else(|| id.to_string(), str::to_string)
    }
}

fn attr_fields(name: &str, a: &Attr) -> Vec<(&'static str, String)> {
    let kind = match a.kind {
        Kind::File => "file",
        Kind::Dir => "dir",
        Kind::Symlink => "symlink",
        Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => "special",
    };
    vec![
        ("name", json::string(name)),
        ("kind", json::string(kind)),
        ("length", a.length.to_string()),
        ("mode", a.mode.to_string()),
        ("uid", a.uid.to_string()),
        ("gid", a.gid.to_string()),
        ("mtime", a.mtime.0.to_string()),
        ("nlink", a.nlink.to_string()),
    ]
}

pub(crate) fn readable_name(r: Readable) -> &'static str {
    match r {
        Readable::All => "all",
        Readable::Partial => "partial",
        Readable::None => "none",
    }
}

/// 一个文件的副本状况，按它最差的 object 算。状态从重到轻：
/// `undecodable` 有 object 副本完好、却解不开，读不出来（等存储位置上线也没有用）；
/// `unreadable` 全都读不到；`partly-unreadable` 一部分读不到；`cache-only` 有数据还没有持久副本；
/// `partial` 持久副本要求没有达成（持久副本不够）；`ok` 已达成（`unavailable` 是其中暂时读不到的份数）。
/// `names_removed` 是有条目点名的存储位置已经移除，和达没达成分开说，要用户改掉。
/// `min_copies` 是保底份数：要求几份、按计数键算现在有几份、其中几份是缓存副本。
fn health_json(p: &PlacementStatus, names: &Names) -> String {
    let need: usize = p.clauses.iter().map(|c| c.needed).sum();
    let have: usize = p.clauses.iter().map(|c| c.have.min(c.needed)).sum();
    let unavailable: usize = p
        .clauses
        .iter()
        .map(|c| c.have.saturating_sub(c.available))
        .sum();
    let state = match p.readable {
        _ if p.undecodable_object_count > 0 => "undecodable",
        Readable::None if p.object_count > 0 => "unreadable",
        Readable::Partial => "partly-unreadable",
        _ if p.cache_only_object_count > 0 => "cache-only",
        _ if have < need => "partial",
        _ => "ok",
    };
    json::object(&[
        ("state", json::string(state)),
        ("need", need.to_string()),
        ("have", have.to_string()),
        ("unavailable", unavailable.to_string()),
        (
            "names_removed",
            (p.object_count > 0 && p.clauses.iter().any(|c| c.removed > 0)).to_string(),
        ),
        (
            "unreadable_at",
            json::array(
                p.unreadable_at
                    .iter()
                    .map(|l| json::string(&names.of(*l)))
                    .collect(),
            ),
        ),
        ("min_copies", min_copies_json(&p.min_copies, false)),
    ])
}

/// 普通文件的放置状态；不是普通文件、或查不出来时是 `None`。
pub(crate) fn placement_of(svc: &Services, ino: Ino) -> Option<PlacementStatus> {
    let blob = svc.fs.blob_of(ino).ok()??;
    svc.layer.placement_status(blob).ok()
}

pub(crate) fn entry_json(svc: &Services, names: &Names, name: &str, a: &Attr) -> String {
    let mut fields = attr_fields(name, a);
    let health = if a.kind == Kind::File {
        placement_of(svc, a.ino).map(|p| health_json(&p, names))
    } else {
        None
    };
    fields.push(("health", health.unwrap_or_else(|| "null".into())));
    json::object(&fields)
}

fn each_entry(fs: &Fs, ctx: &Ctx, dir: Ino, mut f: impl FnMut(&str, &Attr)) -> Result<(), FsError> {
    let mut after: Option<String> = None;
    loop {
        let page = fs.readdir(ctx, dir, after.as_deref(), 1000)?;
        if page.is_empty() {
            return Ok(());
        }
        for e in &page {
            if e.name == "." || e.name == ".." {
                continue;
            }
            if let Ok(a) = fs.getattr(e.ino) {
                f(&e.name, &a);
            }
        }
        after = page.last().map(|e| e.name.clone());
    }
}

/// 列目录。每个普通文件带上副本状况（`health`）；目录和其他类型没有，是 null。
pub(crate) fn ls(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    let path = param(req, "path")?;
    let ino = resolve(&svc.fs, &ctx, path).map_err(fs_err)?;
    let attr = svc.fs.getattr(ino).map_err(fs_err)?;
    let names = Names::load(svc);
    let mut out = Vec::new();
    if attr.kind == Kind::Dir {
        each_entry(&svc.fs, &ctx, ino, |name, a| {
            out.push(entry_json(svc, &names, name, a));
        })
        .map_err(fs_err)?;
    }
    Ok(Response::json(
        200,
        json::object(&[
            ("entry", entry_json(svc, &names, path, &attr)),
            ("entries", json::array(out)),
        ]),
    ))
}

/// 一个目录里（含各层子目录）有多少东西：删除之前给用户看。文件本身则是它自己的大小。
pub(crate) fn du(svc: &Services, req: &Request) -> R {
    fn walk(fs: &Fs, ctx: &Ctx, dir: Ino, total: &mut (u64, u64, u64)) -> Result<(), FsError> {
        let mut dirs = Vec::new();
        each_entry(fs, ctx, dir, |_, a| {
            if a.kind == Kind::Dir {
                total.1 += 1;
                dirs.push(a.ino);
            } else {
                total.0 += 1;
                if a.kind == Kind::File {
                    total.2 += a.length;
                }
            }
        })?;
        for d in dirs {
            walk(fs, ctx, d, total)?;
        }
        Ok(())
    }
    let (_, attr) = file_at(svc, req)?;
    // （文件数，目录数，字节数）
    let mut total = (0u64, 0u64, 0u64);
    if attr.kind == Kind::Dir {
        walk(&svc.fs, &svc.fs.admin_ctx(), attr.ino, &mut total).map_err(fs_err)?;
    } else if attr.kind == Kind::File {
        total.2 = attr.length;
    }
    Ok(Response::json(
        200,
        json::object(&[
            ("file_count", total.0.to_string()),
            ("dir_count", total.1.to_string()),
            ("bytes", total.2.to_string()),
        ]),
    ))
}

fn remove_tree(fs: &Fs, ctx: &Ctx, dir: Ino, name: &str, ino: Ino) -> Result<(), FsError> {
    let mut after: Option<String> = None;
    loop {
        let page = fs.readdir(ctx, ino, after.as_deref(), 1000)?;
        if page.is_empty() {
            break;
        }
        for e in &page {
            if e.name == "." || e.name == ".." {
                continue;
            }
            if e.kind == Kind::Dir {
                remove_tree(fs, ctx, ino, &e.name, e.ino)?;
            } else {
                fs.unlink(ctx, ino, &e.name)?;
            }
        }
        // 删掉的条目已不在目录里，从头再读。
        after = None;
        if page.iter().all(|e| e.name == "." || e.name == "..") {
            break;
        }
    }
    fs.rmdir(ctx, dir, name)
}

/// `POST /api/mkdir`：新建目录。
pub(crate) fn mkdir(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    need_post(req)?;
    let (dir, name) = parent_of(&svc.fs, &ctx, param(req, "path")?).map_err(fs_err)?;
    svc.fs
        .mkdir(&ctx, dir, &name, 0o755, 0o022)
        .map_err(fs_err)?;
    Ok(ok())
}

/// `POST /api/delete`：删除文件或目录；非空的目录要带 `recursive=1`。
pub(crate) fn delete(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    need_post(req)?;
    let path = param(req, "path")?;
    if path.trim_matches('/').is_empty() {
        return Err(bad("不能删除根目录"));
    }
    let (dir, name) = parent_of(&svc.fs, &ctx, path).map_err(fs_err)?;
    let attr = svc.fs.lookup(&ctx, dir, &name).map_err(fs_err)?;
    if attr.kind == Kind::Dir {
        if !flag(req, "recursive")? {
            svc.fs.rmdir(&ctx, dir, &name).map_err(fs_err)?;
        } else {
            remove_tree(&svc.fs, &ctx, dir, &name, attr.ino).map_err(fs_err)?;
        }
    } else {
        svc.fs.unlink(&ctx, dir, &name).map_err(fs_err)?;
    }
    Ok(ok())
}

/// `POST /api/rename`：改名或移动，不覆盖已有的。
pub(crate) fn rename(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    need_post(req)?;
    let (sd, sn) = parent_of(&svc.fs, &ctx, param(req, "from")?).map_err(fs_err)?;
    let (dd, dn) = parent_of(&svc.fs, &ctx, param(req, "to")?).map_err(fs_err)?;
    svc.fs
        .rename(
            &ctx,
            sd,
            &sn,
            dd,
            &dn,
            filestore_core::naming::RenameFlags {
                no_replace: true,
                exchange: false,
            },
        )
        .map_err(fs_err)?;
    Ok(ok())
}
