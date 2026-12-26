//! 根目录的 uid、gid，和查这台机器上的用户。

use filestore_core::accounts::{self, Named};
use filestore_core::naming::{ROOT, SetAttr};

use crate::http::{Request, Response};
use crate::params::{need_post, param};
use crate::reply::{R, fs_err, ok};
use crate::{Services, json};

/// 一对 uid、gid 和它们在这台机器上的名字；没有名字的是 null。
pub(crate) fn owner_json(owner: (u32, u32)) -> String {
    let n = Named::of(owner);
    json::object(&[
        ("uid", n.uid.to_string()),
        ("gid", n.gid.to_string()),
        ("user", json::opt_string(n.user.as_deref())),
        ("group", json::opt_string(n.group.as_deref())),
    ])
}

fn owner(req: &Request) -> Result<(u32, u32), (u16, String)> {
    accounts::parse_with_group(param(req, "owner")?).map_err(|e| (400, e))
}

/// `/api/account?owner=`：写的这个用户是谁，填表时显示。
pub(crate) fn account(req: &Request) -> R {
    Ok(Response::json(200, owner_json(owner(req)?)))
}

/// `/api/fs/root-owner`：改根目录的 uid、gid。
pub(crate) fn set_root_owner(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    let (uid, gid) = owner(req)?;
    let set = SetAttr {
        uid: Some(uid),
        gid: Some(gid),
        ..Default::default()
    };
    svc.fs
        .setattr(&svc.fs.admin_ctx(), ROOT, &set)
        .map_err(fs_err)?;
    Ok(ok())
}
