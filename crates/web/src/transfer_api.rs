//! 上传和下载。

use std::io::{Read, Write};

use filestore_core::data::Readable;
use filestore_core::naming::path::parent_of;
use filestore_core::naming::{Attr, Kind, RenameFlags};

use crate::file_info_api::file_at;
use crate::files_api::{Names, placement_of};
use crate::http::{Request, Response};
use crate::params::{flag, need_post, param};
use crate::reply::{R, bad, fs_err, ok};
use crate::{Services, json};

fn encode_name(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// 这个文件现在读得全吗；读不全时是哪些存储位置不可用。
fn unreadable(svc: &Services, attr: &Attr) -> Option<(String, Vec<String>)> {
    let p = placement_of(svc, attr.ino)?;
    if p.undecodable_object_count > 0 {
        let why =
            "它有一部分内容解不开：副本是完好的，每份都一样，不是存储位置的问题。原因见文件详情";
        return Some((why.into(), Vec::new()));
    }
    if p.readable == Readable::All {
        return None;
    }
    let names = Names::load(svc);
    let at: Vec<String> = p.unreadable_at.iter().map(|l| names.of(*l)).collect();
    Some((unreadable_reason(p.readable, &at), at))
}

fn unreadable_reason(r: Readable, locations: &[String]) -> String {
    let part = if r == Readable::None {
        "数据"
    } else {
        "一部分数据"
    };
    if locations.is_empty() {
        format!("它的{part}没有任何副本，已经读不到")
    } else {
        format!(
            "它的{part}只在现在不可用的存储位置上（{}）",
            locations.join("、")
        )
    }
}

/// 下载之前先问一下读不读得到，读不到时说明原因，免得浏览器存下一个错误页。
pub(crate) fn download_check(svc: &Services, req: &Request) -> R {
    let (_, attr) = file_at(svc, req)?;
    if attr.kind != Kind::File {
        return Err(bad("不是普通文件"));
    }
    let body = match unreadable(svc, &attr) {
        None => json::object(&[("readable", "true".into())]),
        Some((why, locations)) => json::object(&[
            ("readable", "false".into()),
            ("reason", json::string(&why)),
            (
                "locations",
                json::array(locations.iter().map(|l| json::string(l)).collect()),
            ),
        ]),
    };
    Ok(Response::json(200, body))
}

/// 下载：边读边发，不把整个文件放进内存。开始之前确认数据读得到。
pub(crate) fn download(svc: &Services, req: &Request) -> R {
    let ctx = svc.fs.admin_ctx();
    let (path, attr) = file_at(svc, req)?;
    if attr.kind != Kind::File {
        return Err(bad("不是普通文件"));
    }
    if let Some((why, _)) = unreadable(svc, &attr) {
        return Err((409, why));
    }
    svc.fs.open(&ctx, attr.ino, true, false).map_err(fs_err)?;
    let name = path.rsplit('/').next().unwrap_or("file");
    let (fs, ino, length) = (svc.fs.clone(), attr.ino, attr.length);
    Ok(Response {
        status: 200,
        content_type: "application/octet-stream".into(),
        extra: vec![(
            "Content-Disposition".into(),
            format!("attachment; filename*=UTF-8''{}", encode_name(name)),
        )],
        body: Vec::new(),
        stream: Some((
            length,
            Box::new(move |w: &mut dyn Write| {
                let result = (|| {
                    let mut off = 0;
                    while off < length {
                        let chunk = fs
                            .read(ino, off, (length - off).min(1 << 20))
                            .map_err(|e| std::io::Error::other(e.to_string()))?;
                        if chunk.is_empty() {
                            break;
                        }
                        w.write_all(&chunk)?;
                        off += chunk.len() as u64;
                    }
                    Ok(())
                })();
                let _ = fs.close(ino);
                result
            }),
        )),
    })
}

/// 上传：先写成临时名，传完再改名。中断不留半个文件；覆盖时旧文件在新内容传完之前保持原样。
pub(crate) fn upload(svc: &Services, req: &mut Request) -> R {
    need_post(req)?;
    let ctx = svc.fs.admin_ctx();
    let fs = &svc.fs;
    let path = param(req, "path")?.to_string();
    let overwrite = flag(req, "overwrite")?;
    let (dir, name) = parent_of(fs, &ctx, &path).map_err(fs_err)?;
    match fs.lookup(&ctx, dir, &name) {
        Ok(a) if a.kind == Kind::Dir => return Err((409, "已存在同名的目录".into())),
        Ok(_) if !overwrite => return Err((409, "已存在；覆盖需要确认".into())),
        _ => {}
    }
    let tmp = format!(".upload-{:016x}", crate::dav::rand_u64());
    // 新文件规则按最终的名字算；覆盖时改名留下原文件的标签。
    let a = fs
        .create_as(&ctx, dir, &tmp, &name, 0o644, 0o022)
        .map_err(fs_err)?;
    let written = fs
        .open(&ctx, a.ino, false, true)
        .map_err(fs_err)
        .and_then(|()| {
            let r = (|| -> Result<(), (u16, String)> {
                let mut off = 0u64;
                let mut buf = vec![0u8; 1 << 20];
                loop {
                    let n = req.body.read(&mut buf).map_err(bad)?;
                    if n == 0 {
                        break;
                    }
                    fs.write(&ctx, a.ino, off, &buf[..n]).map_err(fs_err)?;
                    off += n as u64;
                }
                if off != req.body_len {
                    return Err(bad("上传中断了，没有收全"));
                }
                fs.flush(a.ino).map_err(fs_err)
            })();
            let _ = fs.close(a.ino);
            r
        });
    let renamed = written.and_then(|()| {
        // 不覆盖时，如果这期间有别人建了同名的，改名会失败，不会悄悄盖掉它。
        let flags = RenameFlags {
            no_replace: !overwrite,
            exchange: false,
        };
        fs.rename(&ctx, dir, &tmp, dir, &name, flags)
            .map_err(fs_err)
    });
    if let Err(e) = renamed {
        let _ = fs.unlink(&ctx, dir, &tmp);
        return Err(e);
    }
    Ok(ok())
}
