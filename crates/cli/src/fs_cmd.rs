//! 文件系统本身的命令：`fs …`，新建它，看和改整个文件系统的设置。

use std::path::PathBuf;

use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::reserve::{self, Reserve, size_text};

use crate::cli::*;
use crate::location_cmd::check_cost;
use crate::open::*;

pub(crate) fn fs(db: &Option<PathBuf>, cmd: FsCommand) -> Result<(), Failure> {
    match cmd {
        FsCommand::Create {
            tile_size,
            owner,
            name,
        } => {
            if tile_size == 0 {
                return Err("tile 大小必须大于零".into());
            }
            create_fs(
                db.as_ref()
                    .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?,
                tile_size,
                owner,
                name.as_deref(),
            )?;
            println!("已创建，tile 大小 {}", size_text(tile_size));
        }
        FsCommand::Info => fs_info(&*open_meta(db, true)?)?,
        FsCommand::Set {
            name,
            reserve,
            check_every,
            compression,
            check_valid_for,
            snapshot_every,
            snapshot_keep,
        } => {
            use filestore_core::{check_valid_for as valid_for, compression as compress};
            use filestore_core::{periodic, snapshot};
            // 先核对全部参数再改：有一项不对时什么都不写。
            let reserve = or_default(reserve, Reserve::parse)?;
            let check_every = or_default(check_every, periodic::CheckEvery::parse)?;
            let compression = or_default(compression, |v| match v {
                "on" => Ok(true),
                "off" => Ok(false),
                _ => Err("--compression 只能是 on、off 或 default".to_string()),
            })?;
            let check_valid_for = or_default(check_valid_for, valid_for::parse)?;
            let snapshot_every = or_default(snapshot_every, snapshot::Every::parse)?;
            let snapshot_keep = or_default(snapshot_keep, |v| {
                v.parse::<usize>()
                    .map_err(|_| "--snapshot-keep 要写成份数，或者 default".to_string())
            })?;
            let meta = open_meta(db, true)?;
            let err = |e: filestore_core::data::DataError| e.to_string();
            // 份数的范围在写的时候才核对：先写它。
            if let Some(v) = snapshot_keep {
                snapshot::set_keep(&meta, v).map_err(err)?;
                println!("{}", snapshot_keep_line(&meta)?);
            }
            if let Some(name) = name {
                meta.set_fs_name(&name).map_err(err)?;
                println!("{}", name_line(&meta)?);
            }
            if let Some(v) = reserve {
                reserve::set_global(&meta, v).map_err(err)?;
                println!("{}", reserve_line(&meta)?);
            }
            if let Some(v) = check_every {
                periodic::set_global(&meta, v).map_err(err)?;
                println!("{}", check_every_line(&meta)?);
                check_cost(&meta, None)?;
            }
            if let Some(v) = compression {
                compress::set(&meta, v).map_err(err)?;
                println!(
                    "{}。已有的数据不动，照样读得出来（以前写的用 maintain compact 压上）",
                    compression_line(&meta)?
                );
            }
            if let Some(v) = check_valid_for {
                valid_for::set(&meta, v).map_err(err)?;
                println!("{}", check_valid_for_line(&meta)?);
            }
            if let Some(v) = snapshot_every {
                snapshot::set_every(&meta, v).map_err(err)?;
                println!("{}", snapshot_every_line(&meta)?);
            }
        }
    }
    Ok(())
}

/// 一项设置的新值：`default` 是去掉设置（里面是 `None`），没有给是外面的 `None`。
pub(crate) fn or_default<T>(
    value: Option<String>,
    parse: impl Fn(&str) -> Result<T, String>,
) -> Result<Option<Option<T>>, Failure> {
    value
        .map(|v| match v.trim() {
            "default" => Ok(None),
            v => parse(v).map(Some),
        })
        .transpose()
}

/// 整个文件系统的一项设置写成的说法：没有设置时写明用的是内置默认。
fn or_builtin(own: Option<String>, builtin: String) -> String {
    own.unwrap_or_else(|| format!("{builtin}（内置默认）"))
}

fn name_line(meta: &Meta) -> Result<String, Failure> {
    let name = meta.fs_name().map_err(|e| e.to_string())?;
    Ok(format!(
        "名称：{}",
        name.unwrap_or_else(|| "（没有起名字）".into())
    ))
}

fn reserve_line(meta: &Meta) -> Result<String, Failure> {
    let own = reserve::global(meta).map_err(|e| e.to_string())?;
    let text = or_builtin(
        own.map(|r| r.describe()),
        reserve::BUILTIN_RESERVE.describe(),
    );
    Ok(format!("保留空间：{text}"))
}

fn check_every_line(meta: &Meta) -> Result<String, Failure> {
    use filestore_core::periodic;
    let own = periodic::global(meta).map_err(|e| e.to_string())?;
    let text = or_builtin(own.map(|c| c.describe()), periodic::BUILTIN.describe());
    Ok(format!("定期检查：{text}"))
}

fn compression_line(meta: &Meta) -> Result<String, Failure> {
    let now = filestore_core::compression::get(meta).map_err(|e| e.to_string())?;
    let on = if now.value { "开" } else { "关" };
    Ok(format!("压缩以后写入的数据：{on}{}", now.note()))
}

fn check_valid_for_line(meta: &Meta) -> Result<String, Failure> {
    use filestore_core::check_valid_for;
    let now = check_valid_for::get(meta).map_err(|e| e.to_string())?;
    Ok(format!(
        "核对有效期（删副本前，最近这么久内核对过的不再重读）：{}{}",
        check_valid_for::describe(now.value),
        now.note()
    ))
}

fn snapshot_every_line(meta: &Meta) -> Result<String, Failure> {
    let now = filestore_core::snapshot::every(meta).map_err(|e| e.to_string())?;
    Ok(format!(
        "元数据库快照：{}{}，serve 或 mount 运行时做",
        now.value.describe(),
        now.note()
    ))
}

fn snapshot_keep_line(meta: &Meta) -> Result<String, Failure> {
    let now = filestore_core::snapshot::keep(meta).map_err(|e| e.to_string())?;
    Ok(format!(
        "每个存储位置留几份元数据库快照：最新的 {} 份{}",
        now.value,
        now.note()
    ))
}

/// `fs info`：文件系统的信息和整个文件系统的各项设置。
fn fs_info(meta: &Meta) -> Result<(), Failure> {
    let err = |e: filestore_core::data::DataError| e.to_string();
    println!("{}", name_line(meta)?);
    let tile = meta.tile_size().map_err(err)?;
    println!(
        "tile 大小：{}（创建后不可改）",
        tile.map_or("未初始化".to_string(), size_text)
    );
    if let Some(owner) = filestore_core::naming::root_owner(meta).map_err(|e| e.to_string())? {
        println!(
            "根目录的 uid:gid：{}，从网页、WebDAV、命令行新建的文件也用它",
            filestore_core::accounts::Named::of(owner)
        );
    }
    let locs = locations::list(meta).map_err(|e| e.to_string())?;
    println!("存储位置：{} 个（见 location list）", locs.len());
    println!("设置（用 fs set 改；放置策略见 policy show）：");
    for line in [
        reserve_line(meta)?,
        check_every_line(meta)?,
        compression_line(meta)?,
        check_valid_for_line(meta)?,
        snapshot_every_line(meta)?,
        snapshot_keep_line(meta)?,
    ] {
        println!("  {line}");
    }
    for w in reserve::unreadable(meta).map_err(err)? {
        println!("注意：{w}");
    }
    Ok(())
}
