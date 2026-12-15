# 给 agent 的工作约定

FileStore：把多个存储位置（外置盘、分区、网盘）合成一个逻辑文件系统；存储位置离线时目录结构仍可浏览。设计在 `docs/design/`（中文），先读那里的 README。

## 代码结构

- `crates/core`：命名层、数据层、存储层、位置管理、调和与回收。
- `crates/cli`：命令行、常驻进程（`serve`、`mount`）、命令转发、挂载管理。
- `crates/web`：HTTP 接口、WebDAV、内嵌的网页界面。`crates/fuse`、`crates/winfsp`：挂载前端。
- `web/ui`：网页前端源码（React + TypeScript），构建产物提交在 `crates/web/assets/index.html`。

## 文档

- 设计文档只写意图，不写完成情况。哪些没做、哪些与设计不一致，记在 `docs/design/status.md`，只列部分完成和未做的。改动功能的提交要同步改它。
- 代码和文档不一致时，同步文档。
- 每份设计文档独立、简洁：不引用其他项目、其他文档或仓库之外的路径；术语在文档内自己定义；不写讨论过程；不写实现用的语言。README 和 `status.md` 是索引，不受“互不引用”约束。
- 用户看得见的文字暂一律用中文，“存储位置”不要简写成“位置”。

## 构建与检查

提交前都要通过：

- `cargo fmt`、`cargo clippy --all-targets -- -D warnings`、`cargo test`。
- 改了 `web/ui`：运行 `sh web/build.sh`（在容器里构建），把生成的 `crates/web/assets/index.html` 一起提交；CI 会核对它与源码一致。
- 改了 Windows 或 macOS 相关代码：在本机用交叉检查确认能编译，例如 `env CC_x86_64_pc_windows_gnu=true AR_x86_64_pc_windows_gnu=true cargo check --target x86_64-pc-windows-gnu -p filestore-cli [--features winfsp]`。macOS 的挂载前端需要临时把 `crates/fuse/Cargo.toml` 里 fuser 的特性设为 `["macos-no-mount"]` 才能交叉检查，检查完必须还原。
- CI（`.github/workflows/ci.yml`）有 Linux、macOS、Windows 的测试，网页前端核对，Windows 上用真实 WinFsp 的挂载冒烟测试。

## 进程与测试注意

- 同一时刻只有一个进程能改元数据库：常驻进程持有 `<元数据库>.daemon` 的独占锁，会改动数据的命令持有共享锁。写测试和手工试验时用独立的临时目录和元数据库。
- 挂载测试需要系统装有 FUSE。只停止你自己启动的进程，用 SIGINT 让它们自行卸载，不要强杀。
- 不要往仓库里提交 `target/`、临时文件和仓库之外的参考项目。

## 提交

- 仓库使用 SHA-256 对象格式。
- 提交信息用 `feat:`、`fix:`、`refactor:`、`docs:` 等前缀，一个提交只做一件事，信息说明做了什么和为什么。
- 不要强制推送，也不要改写已经推送的历史。需要改写时由仓库所有者来推送。

## 需要仓库所有者决定的事

记在 `docs/design/status.md` 的“待所有者决定”和各设计文档的“待设计”“未决”里。遇到这类事先提出来，不要自行决定。
