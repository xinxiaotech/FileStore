//! 命令行：只调用核心库，不含业务逻辑。
//!
//! - `cli`：命令的定义。`commands`：把命令分给各自的文件：`fs_cmd`、`location_cmd`、`metadata_cmd`、
//!   `maintain_cmd`、`waiting_cmd`、`quarantine_cmd`、`status_cmd`、`check_cmd`、`tasks_cmd`、`policy_cmd`、
//!   `rules_cmd`、`key_cmd`、`benchmark_cmd`、`drivers_cmd`。`open`：按需要打开元数据库和存储位置。
//! - `daemon`、`serve`：常驻进程（serve、mount）；`client`：发现常驻进程时把命令转给它；
//!   `remote`：两者之间的本地协议；`mounts`：挂载管理；`service`：登记成系统服务；`local_config`：本机配置（要自动挂载的挂载）。
//! - `files`、`blob`：文件和 blob 命令；`key_cmd`：主密钥和加密的命令；`benchmark_cmd`：测速的命令。`drivers_cmd`：外部驱动的命令，和
//!   这个进程用的驱动。

use std::process::ExitCode;

mod benchmark_cmd;
mod blob;
mod check_cmd;
mod cli;
mod client;
mod commands;
mod daemon;
mod daemon_commands;
mod daemon_lock;
mod daemon_log;
mod drivers_cmd;
mod files;
mod fs_cmd;
mod key_cmd;
mod local_config;
mod location_cmd;
mod maintain_cmd;
mod metadata_cmd;
mod mounts;
mod open;
mod policy_cmd;
mod quarantine_cmd;
mod remote;
mod rules_cmd;
mod serve;
mod service;
mod status_cmd;
mod tasks_cmd;
mod time_text;
mod waiting_cmd;

use clap::FromArgMatches;

use cli::Cli;
use commands::run;
use open::default_db_path;

fn main() -> ExitCode {
    let parsed = cli::command().get_matches();
    let mut cli = Cli::from_arg_matches(&parsed).unwrap_or_else(|e| e.exit());
    if cli.db.is_none() {
        cli.db = default_db_path();
    }
    let result = run(cli);
    // 外部驱动的进程：请它们放开资源、退出，不留下。
    filestore_core::storage::external::stop_all();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("错误：{msg}");
            ExitCode::FAILURE
        }
    }
}
