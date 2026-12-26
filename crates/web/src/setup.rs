//! 还没有文件系统时的服务：只有一个创建页面。

use std::sync::Arc;

use crate::accounts_api::{account, owner_json};
use crate::auth::guard;
use crate::http::{Request, Response};
use crate::params::param;
use crate::reply::ok;
use crate::server::{Server, listen_is_loopback, spawn};
use crate::{index_page, json};

/// 创建页提交的内容。
pub struct CreateRequest {
    /// tile 大小（字节）。
    pub tile_size: u64,
    /// 用户在页面上改过的元数据库路径；没改时是 `None`，用默认的。
    pub path: Option<String>,
    /// 文件系统名称；没填时是 `None`。
    pub name: Option<String>,
    /// 根目录的 uid、gid；没填时是 `None`，用运行服务的用户。
    pub owner: Option<(u32, u32)>,
}

/// 创建文件系统的回调。
pub type CreateFn = Arc<dyn Fn(CreateRequest) -> Result<(), String> + Send + Sync>;

/// 还没有文件系统时的服务：只有一个创建页面。`create` 成功后由调用方停掉它，
/// 换成正常的服务；页面会一直等到正常的服务起来再刷新。
/// `db_path` 是默认的元数据库路径，页面上显示它。
pub fn serve_setup(addr: &str, db_path: String, create: CreateFn) -> std::io::Result<Server> {
    let can_choose = listen_is_loopback(addr);
    spawn(
        addr,
        Arc::new(move |req| handle_setup(&create, &db_path, can_choose, req)),
        Arc::new(|_| {}),
    )
}

fn handle_setup(create: &CreateFn, db_path: &str, can_choose: bool, req: Request) -> Response {
    if let Some(r) = guard(&req) {
        return r;
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => index_page(),
        ("GET", "/api/setup") => Response::json(
            200,
            json::object(&[
                ("needed", "true".into()),
                (
                    "default_tile_size",
                    filestore_core::meta::DEFAULT_TILE_SIZE.to_string(),
                ),
                ("db_path", json::string(db_path)),
                // 没填时用的；Windows 上没有 uid，是 null。
                (
                    "default_owner",
                    filestore_core::accounts::current().map_or("null".into(), owner_json),
                ),
                ("can_choose_path", can_choose.to_string()),
            ]),
        ),
        ("GET", "/api/account") => account(&req).unwrap_or_else(|(c, m)| Response::error(c, &m)),
        ("POST", "/api/setup/create") => {
            if req.headers.get("x-requested-with").map(String::as_str) != Some("filestore") {
                return Response::error(403, "missing X-Requested-With");
            }
            let tile = match param(&req, "tile_size").map(|s| s.parse::<u64>()) {
                Ok(Ok(n)) if n > 0 => n,
                Ok(_) => return Response::error(400, "tile 大小必须是正整数"),
                Err((c, m)) => return Response::error(c, &m),
            };
            let path = param(&req, "path").ok().filter(|p| !p.is_empty());
            if path.is_some() && !can_choose {
                return Response::error(403, "服务没有监听在本机地址，不能在页面上改路径");
            }
            let name = param(&req, "name")
                .ok()
                .map(str::trim)
                .filter(|n| !n.is_empty());
            let owner = match param(&req, "owner").ok().map(str::trim) {
                None | Some("") => None,
                Some(o) => match filestore_core::accounts::parse_with_group(o) {
                    Ok(o) => Some(o),
                    Err(e) => return Response::error(400, &e),
                },
            };
            match create(CreateRequest {
                tile_size: tile,
                path: path.map(str::to_string),
                name: name.map(str::to_string),
                owner,
            }) {
                Ok(()) => ok(),
                Err(e) => Response::error(500, &e),
            }
        }
        _ => Response::error(503, "还没有创建文件系统"),
    }
}
