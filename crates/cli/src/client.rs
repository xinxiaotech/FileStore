//! 命令行这一侧：发现有常驻进程在运行，就把命令转给它。

use std::io::{Read, Write};
use std::path::PathBuf;

use crate::cli::*;
use crate::daemon::held;
use crate::{files, mounts, remote};

/// 常驻进程在运行时，返回它的连接信息。靠 `.daemon` 锁判断有没有，连接信息只是线索。元数据库的文件
/// 被删掉了、常驻进程还开着它的也算。
pub(crate) fn running_daemon(db: &std::path::Path) -> Result<Option<remote::Endpoint>, Failure> {
    if !held(db) {
        return Ok(None);
    }
    // 常驻进程刚启动时连接信息可能还没写好，等一会儿。
    for _ in 0..30 {
        if let Some(ep) = remote::read_endpoint(db) {
            return Ok(Some(ep));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err("serve 或 mount 正在使用这个元数据库，但找不到它的命令行接口（它可能是旧版本）".into())
}

/// 把文件或 blob 命令转给运行中的常驻进程执行。
pub(crate) fn forward(command: &Command, ep: &remote::Endpoint) -> Result<(), Failure> {
    // 挂载点要换成绝对路径：常驻进程的当前目录和这里不一样。
    let abs = |p: &PathBuf| mounts::normalize(p).map(|x| x.display().to_string());
    let args: Vec<String> = match command {
        Command::Mount {
            mountpoint,
            allow_other,
            fresh_contents,
            subtree,
            read_only,
            auto_mount,
            ..
        } => {
            let mut v = vec![
                "mount".to_string(),
                abs(mountpoint)?,
                "--subtree".into(),
                subtree.clone(),
            ];
            if *allow_other {
                v.push("--allow-other".into());
            }
            if *fresh_contents {
                v.push("--fresh-contents".into());
            }
            if *read_only {
                v.push("--read-only".into());
            }
            if *auto_mount {
                v.push("--auto-mount".into());
            }
            v
        }
        Command::Umount { mountpoint } => vec!["umount".to_string(), abs(mountpoint)?],
        Command::Location(LocationCommand::Remove { name, .. }) => {
            let v = ["location", "remove", "--dry-run", "--", name];
            v.map(String::from).to_vec()
        }
        Command::Location(LocationCommand::Set {
            name,
            tags,
            clear_tags,
            desired,
            no_fallback,
            ..
        }) => {
            let mut v: Vec<String> = ["location", "set", "--dry-run"].map(String::from).to_vec();
            v.extend(tags.iter().map(|t| format!("--tag={t}")));
            if *clear_tags {
                v.push("--clear-tags".into());
            }
            v.extend(desired.iter().map(|d| format!("--desired={d}")));
            if *no_fallback {
                v.push("--no-fallback".into());
            }
            v.extend(["--".into(), name.clone()]);
            v
        }
        Command::Location(LocationCommand::Online { name }) => {
            vec!["location".into(), "online".into(), name.clone()]
        }
        Command::Location(LocationCommand::SpeedTest {
            name, yes, wait, ..
        }) => {
            let mut v = vec!["location".to_string(), "speed-test".into()];
            if *yes {
                v.push("--yes".into());
            }
            if wait.no_wait {
                v.push("--no-wait".into());
            }
            v.extend(["--".into(), name.clone()]);
            v
        }
        Command::File(files::FileCommand::SpeedTest { dir, yes, .. }) => {
            let mut v = vec!["file".to_string(), "speed-test".into()];
            if *yes {
                v.push("--yes".into());
            }
            v.extend(["--".into(), dir.clone()]);
            v
        }
        Command::Location(LocationCommand::Status) => vec!["location".into(), "status".into()],
        Command::Maintain(MaintainCommand::Status) => vec!["maintain".into(), "status".into()],
        Command::Maintain(MaintainCommand::Tasks) => vec!["maintain".into(), "tasks".into()],
        Command::Maintain(
            c @ (MaintainCommand::Check { wait }
            | MaintainCommand::Reconcile { wait }
            | MaintainCommand::Reclaim { wait, .. }
            | MaintainCommand::Rewrite { wait }
            | MaintainCommand::Compact { wait }),
        ) => {
            let name = match c {
                MaintainCommand::Check { .. } => "check",
                MaintainCommand::Reconcile { .. } => "reconcile",
                MaintainCommand::Compact { .. } => "compact",
                MaintainCommand::Rewrite { .. } => "rewrite",
                _ => "reclaim",
            };
            let mut v = vec!["maintain".to_string(), name.into()];
            if let MaintainCommand::Reclaim {
                now,
                location,
                yes,
                until,
                ..
            } = c
            {
                v.extend(now.then(|| "--now".into()));
                v.extend(yes.then(|| "--yes".into()));
                v.extend(until.iter().map(|t| format!("--until={t}")));
                v.extend(location.iter().map(|l| format!("--location={l}")));
            }
            if wait.no_wait {
                v.push("--no-wait".into());
            }
            v
        }
        Command::Maintain(MaintainCommand::Waiting) => vec!["maintain".into(), "waiting".into()],
        Command::Maintain(MaintainCommand::DropWaiting {
            location,
            surplus,
            no_cache,
            confirm,
        }) => {
            let mut v = vec!["maintain".to_string(), "drop-waiting".into()];
            if *surplus {
                v.push("--surplus".into());
            }
            if *no_cache {
                v.push("--no-cache".into());
            }
            v.extend(confirm.iter().map(|c| format!("--confirm={c}")));
            v.extend(["--".into(), location.clone()]);
            v
        }
        Command::Metadata(MetadataCommand::Snapshot { wait }) => {
            let mut v = vec!["metadata".to_string(), "snapshot".into()];
            if wait.no_wait {
                v.push("--no-wait".into());
            }
            v
        }
        Command::Metadata(MetadataCommand::Backup { dest, plain }) => {
            let dest = std::path::absolute(dest).map_err(|e| format!("{}：{e}", dest.display()))?;
            let mut v = vec!["metadata".to_string(), "backup".into()];
            if *plain {
                v.push("--plain".into());
            }
            v.extend(["--".into(), dest.display().to_string()]);
            v
        }
        Command::Location(LocationCommand::Encrypt { name, to, yes }) => {
            let to = match to {
                EncryptTo::On => "on",
                EncryptTo::Off => "off",
                EncryptTo::Renew => "renew",
            };
            let mut v = vec!["location".to_string(), "encrypt".into()];
            if *yes {
                v.push("--yes".into());
            }
            v.extend(["--".into(), name.clone(), to.into()]);
            v
        }
        // 主密钥经标准输入传过去，不放在参数里。
        Command::Key(KeyCommand::Import { .. }) => vec!["key".into(), "import".into()],
        Command::Key(KeyCommand::Change { leaked, lost, yes }) => {
            let mut v = vec!["key".to_string(), "change".into()];
            for (on, name) in [(leaked, "--leaked"), (lost, "--lost"), (yes, "--yes")] {
                if *on {
                    v.push(name.into());
                }
            }
            v
        }
        Command::Metadata(MetadataCommand::Snapshots) => {
            vec!["metadata".into(), "snapshots".into()]
        }
        Command::Mounts { action } => {
            let mut v = vec!["mounts".to_string()];
            match action {
                None => {}
                Some(MountsCommand::Remount { mountpoint }) => {
                    v.extend(["remount".to_string(), abs(mountpoint)?]);
                }
                Some(MountsCommand::Forget { mountpoint }) => {
                    v.extend(["forget".to_string(), abs(mountpoint)?]);
                }
                Some(MountsCommand::Auto { mountpoint, off }) => {
                    v.extend(["auto".to_string(), abs(mountpoint)?]);
                    if *off {
                        v.push("--off".into());
                    }
                }
            }
            v
        }
        _ => std::env::args().skip(1).collect(),
    };
    let open = |p: &PathBuf| std::fs::File::open(p).map_err(|x| format!("{}：{x}", p.display()));
    let mut local_file;
    let mut stdin_handle;
    let backup;
    let mut backup_bytes: &[u8];
    let stdin: Option<&mut dyn Read> = match command {
        Command::File(files::FileCommand::Put { file, .. })
        | Command::Blob(BlobCommand::Write { file, .. }) => match file {
            Some(p) => {
                local_file = open(p)?;
                Some(&mut local_file)
            }
            None => {
                stdin_handle = std::io::stdin();
                Some(&mut stdin_handle)
            }
        },
        Command::Key(KeyCommand::Import { file }) => {
            backup = crate::key_cmd::read_backup(file.as_deref())?;
            backup_bytes = backup.as_bytes();
            Some(&mut backup_bytes)
        }
        _ => None,
    };
    let mut out_file;
    let mut out_std;
    let out: &mut dyn Write = match command {
        Command::Blob(BlobCommand::Read { out: Some(p), .. }) => {
            out_file = std::fs::File::create(p).map_err(|x| format!("{}：{x}", p.display()))?;
            &mut out_file
        }
        _ => {
            out_std = std::io::stdout().lock();
            &mut out_std
        }
    };
    remote::call(ep, &args, stdin, out)?;
    out.flush().map_err(|e| e.to_string())
}
