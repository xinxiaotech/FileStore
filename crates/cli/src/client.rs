//! 命令行这一侧：发现有常驻进程在运行，就把命令转给它。

use std::io::{Read, Write};
use std::path::PathBuf;

use crate::cli::*;
use crate::daemon_lock::held;
use crate::{files, remote};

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

/// 把这个进程收到的命令原样转给常驻进程执行。本地文件由这一侧读写，内容经标准输入输出传。
pub(crate) fn forward(command: &Command, ep: &remote::Endpoint) -> Result<(), Failure> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let open = |p: &PathBuf| std::fs::File::open(p).map_err(|x| format!("{}：{x}", p.display()));
    let mut local_file;
    let mut stdin_handle;
    let backup;
    let mut backup_bytes: &[u8];
    let stdin: Option<&mut dyn Read> = match command {
        Command::File(files::FileCommand::Put { source, .. }) if !files::is_stdin(source) => {
            local_file = open(source)?;
            Some(&mut local_file)
        }
        Command::File(files::FileCommand::Put { .. }) => {
            stdin_handle = std::io::stdin();
            Some(&mut stdin_handle)
        }
        Command::Debug(DebugCommand::Blob(BlobCommand::Write { file, .. })) => match file {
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
        Command::Debug(DebugCommand::Blob(BlobCommand::Read { out: Some(p), .. })) => {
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
