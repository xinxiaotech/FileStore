# 给 agent 的工作约定

FileStore：把多个存储位置（外置盘、分区、网盘）合成一个逻辑文件系统；存储位置离线时目录结构仍可浏览。设计在 `docs/design/`（中文），先读那里的 README。

## 代码结构

- `crates/core`：命名层、数据层、存储层、存储位置管理、调和与回收。大的一块是一个目录：`data/`（`read.rs` 读、`upload.rs` 写成新的 object、`repair.rs` 修复、`reclaim.rs` 回收、`rows.rs` 元数据库里的行）、`locations/`（`records.rs` 记录和设置、`attach.rs` 接入、`live.rs` 运行中的、`removal.rs` 移除）、`snapshot/`（`name.rs` 名字、`state.rs` 设置和记着的结果、`recover.rs` 恢复）、`keys/`（主密钥、密钥文件）、`storage/segments/`（段文件驱动：`format.rs` 字节格式、`index.rs` 索引、`writer.rs` 写、`merge.rs` 合并、`recover.rs` 接入时重建、`simulated.rs` 测试用的模拟的盘）。`storage/root.rs` 是存储位置的根目录（身份标记、锁、快照区），本地目录和段文件两种驱动共用；`storage/sys.rs` 是平台相关的几件事。
- `crates/cli/src`：命令行。`cli.rs` 命令定义；`commands.rs` 分派命令，每组命令自己的在 `…_cmd.rs`（`location_cmd.rs`、`metadata_cmd.rs` 等）；`open.rs` 打开元数据库、按需接入存储位置；`daemon.rs`、`serve.rs` 常驻进程（`serve`、`mount`），`daemon_commands.rs` 执行转来的命令，`daemon_log.rs` 是它自己说的话，`daemon_lock.rs` 是它的锁；`client.rs`、`remote.rs` 把命令转给运行中的常驻进程；`mounts.rs` 挂载管理（每个平台一个后端）；`service/` 登记成系统服务（每个平台一个后端）；`local_config.rs` 本机配置（自动挂载的记录，不进元数据库）；`files.rs`、`blob.rs` 文件和 blob 命令。
- `crates/web`：HTTP 接口、WebDAV、内嵌的网页界面。`lib.rs` 的 `route` 只分派，每组接口自己的在 `…_api.rs`；`server.rs` 收发请求，`auth.rs` 登录，`params.rs`、`reply.rs` 是读参数和回答的共同部分，`setup.rs` 是还没有文件系统时的服务。
- `crates/fuse`、`crates/winfsp`：挂载前端。`crates/fuse` 里 `lib.rs` 是文件系统的各个操作，`mount.rs` 挂上和撤掉，`mount_table.rs` 读系统的挂载表。
- `flake.nix`、`nix/`：NixOS 用的包（`package.nix`）、模块（`module.nix`）和虚拟机里的测试（`test.nix`），教程是 `docs/guide/nixos.md`。编译时读的文件在 `crates/` 之外的，要加进 `package.nix` 的 `src`。
- 外部驱动（单独的程序，经标准输入输出通信，设计在 `docs/design/external-drivers.md`）：`crates/core/src/storage/external` 是说明文件、启用、进程和协议，`crates/core/src/storage/contract.rs` 是 `driver test` 逐项做的检查，`crates/cli/src/drivers_cmd.rs` 是命令；`crates/driver-rclone` 是 rclone 驱动，`drivers/example-dir` 是给写驱动的人看的 Python 例子（测试也用它）。改了协议要同时改这几处和设计文档。
- `web/ui/src`：网页前端源码（React + TypeScript）。构建产物 `crates/web/assets/index.html` 不提交（已被忽略），由 `sh web/build.sh` 生成；没有它 `crates/web` 无法编译，`build.rs` 会提示。
  - `views/`：各页面和对话框的视图，只收数据和回调，不取数据、不读时钟。`model/` 是界面用的数据形状（小驼峰），`fixtures/` 是示意数据，`showcase/` 是展示页，把各视图在各状态下摆出来看（`npm run dev` 后打开 `/showcase.html`，不进正式构建）：左边目录、右边一次一组，地址是 `#组/故事`（只写故事 id 也行）。故事在 `showcase/groups/` 里，一组一个文件，只给这一组用的部件也放在那个文件里；新的一组放一个新文件就会出现，不用登记；组和故事的 id 都不能重复。视图加展示页就是网页界面的预期样子。
  - `pages/`：一个页面一个容器，取数据、调接口、管对话框，把结果交给视图。`App.tsx` 判断要不要先创建文件系统、装外框、切换页面；`route.ts` 是地址里 `#` 后面的页面和路径；`app.ts` 是各页面共用的数据（状态、存储位置、时间、提示条）。
  - `api.ts` 是接口调用的底层（请求头、小写加下划线转小驼峰、连接状态），`api/` 按页面分文件，把接口的数据整理成 `model/` 的形状。`hooks.ts` 是加载和定时刷新用的钩子，`components/` 放容器共用的部件（遮罩层、服务端目录选择、“没有实现”的说明）。
  - 后端还没有的数据：`model/` 里对应的字段写成可选并注明“后端还没有时不给”，视图在那里用 `<Pending state="未实现" />` 标出来，不隐藏、不填示意数据；后端没有的操作调用 `notImplemented(功能, {原因, 可以改用什么})`。`fixtures/` 和展示页保留完整的示意数据。接上后端后去掉标记，并同步 `docs/design/status.md`。

## 文档

- `docs/guide/` 是给用户的教程，用普通的话写；每一步注明有没有试过。
- 设计文档只写意图，不写完成情况。哪些没做、哪些与设计不一致，记在 `docs/design/status.md`，只列部分完成和未做的。改动功能的提交要同步改它。
- 代码和文档不一致时，同步文档。
- 网页界面的预期样子是 `web/ui/src/views` 加展示页（见上）。改了界面的预期行为要同步改它和 `fixtures`；它和实现不一致的地方记在 `status.md`。
- 每份设计文档独立、简洁：不引用其他项目、其他文档或仓库之外的路径；术语在文档内自己定义；不写讨论过程；不写实现用的语言。README、`status.md` 和 `terms.md` 是索引，不受“互不引用”约束。
- 术语在文档、界面、代码、数据库里用同一个名字，对照在 `docs/design/terms.md`。新的术语先在那里定名字；改名时同步改它和用到的地方。
- 用词以准确、专业、地道为先：网页界面和教程用中文；命令名、参数、代码和设计文档可以直接用通行的英文术语，不硬翻译。命令行的说明和输出暂用中文。“存储位置”不要简写成“位置”。
- 准确显示实际情况，直接说，少绕：用系统真正的单位和状态（例如 object），不换算成看起来好懂的说法；可以在旁边补充大小和受影响的文件，术语第一次出现时解释一次。还不确定的、正在进行的照实写。

## 构建与检查

提交前都要通过：

- `cargo fmt`、`cargo clippy --all-targets -- -D warnings`、`cargo test`。
- 新克隆的仓库、或改了 `web/ui` 之后：先运行 `sh web/build.sh`（在容器里构建，需要 Docker），再用 cargo 编译和检查；没有 `crates/web/assets/index.html` 时 cargo 会报错。CI 先构建界面，其余任务下载它再编译。
- 改了 Windows 或 macOS 相关代码：在本机用交叉检查确认能编译，**带和不带 `--features winfsp` 两种都要查**（不带时用的是“不支持挂载”的桩函数，改了挂载相关函数的参数要同步改它）。例如 `env CC_x86_64_pc_windows_gnu=true AR_x86_64_pc_windows_gnu=true cargo check --target x86_64-pc-windows-gnu -p filestore-cli [--features winfsp]`。macOS 的挂载前端需要临时把 `crates/fuse/Cargo.toml` 里 fuser 的特性设为 `["macos-no-mount"]` 才能交叉检查，检查完必须还原。
- 改了依赖（`Cargo.lock`、`web/ui` 的包）：构建界面之后运行 `python3 licenses/generate.py`，提交它生成的 `licenses/THIRD-PARTY-LICENSES.txt`。它停下来说有没确认过的许可时，先弄清能不能随 MIT 的程序分发。升级 rustc 之后加 `--rust` 运行。
- CI（`.github/workflows/ci.yml`）有 Linux、macOS、Windows 的测试，网页前端核对，Windows 上用真实 WinFsp 的挂载冒烟测试。

- 一条命令在哪里做（转给常驻进程、只在这个进程里、要不要独占），只写在 `cli.rs` 的 `Command::way`。命令行把参数和当前目录原样转过去，由 `daemon_commands.rs` 的 `Service::run` 执行；加命令时这两处不补，编译不过。参数里有本机路径的，在那里用 `client.path` 按命令行的当前目录算。
- 改元数据库的表结构：改 `crates/core/src/meta.rs` 里的 `SCHEMA`，并把 `SCHEMA_VERSION` 加一（只加不减，改了里面存的内容的写法也要加）。第一个 release 之前不写升级步骤：别的版本的元数据库、备份、快照都拒绝打开，也不改动它们。第一个 release 之后，`OLDEST_VERSION` 停在那时的版本，每次改表在 `upgrade` 里加一步，并配一个从上一版升上来的测试。

## 其他测试

- `crates/cli/tests` 是用真实的程序做的端到端测试。几组都用、完全一样的（运行命令、起常驻进程、发请求）在 `common/mod.rs`；网页接口的在 `web/`，按说的是什么分文件，是同一个测试程序。
- 挂载相关的测试（`crates/cli/tests/mount.rs` 等）需要系统装有 FUSE 和 `/dev/fuse`。
- `tests/pjdfstest/run.sh`：在容器里挂载并跑 POSIX 一致性测试（需要 Docker 和 `/dev/fuse`，先 `cargo build --release -p filestore-cli`）。改了命名层或挂载前端要跑。
- `tests/container/run.sh`：构建好镜像后（`docker build -f container/Dockerfile -t filestore .`），用 `container/` 里的 compose 文件运行一遍：创建、后插的盘、换容器、挂载到宿主机、强杀后恢复。改了 `container/` 或挂载管理要跑。
- `tests/service/run.sh`：在一个运行着 systemd 的容器里真的登记系统服务、重启（需要 Docker）。改了 `crates/cli/src/service` 要跑；macOS 和 Windows 的在 CI 里跑，不要在自己的机器上跑 `--test service -- --ignored`，它会改用户的系统设置。
- `nix build path:.#checks.x86_64-linux.module`：在 NixOS 虚拟机里试模块，要有 Nix，最好有 `/dev/kvm`；平时由 CI 的 `nix` 任务跑。写 `path:.`：发布的 Nix 还读不了 SHA-256 的 Git 仓库。`path:.` 会复制整个目录，本机有 `target/` 时在一份干净的拷贝里运行。
- `tests/winfsp/smoke.ps1`：Windows 上真实 WinFsp 的冒烟测试，只在 CI 的 `windows-mount` 任务里跑。
- 外部驱动的测试要用 Python 3.8 以上，rclone 驱动的（`crates/driver-rclone/tests/rclone.rs`）要在搜索路径里有 rclone 1.64 以上；没有时跳过并在输出里说明，`cargo test` 照样通过。改了 rclone 驱动要在有 rclone 的环境里跑一遍。
- 崩溃测试（`crates/cli/tests/crash.rs`）：持续上传时强杀服务进程，重启后核对数据。

## 验证网页界面

改了界面不要只看构建通过，要在真实浏览器里点一遍（打开对话框、进入目录、提交表单）。本机没有浏览器时，可以在一个干净的 Linux 环境里克隆仓库、编译，用无头 Chromium 的调试接口（CDP）打开页面、点击并截图。各页面在各种状态下的样子集中在展示页（`/showcase.html`）。`sh web/check.sh [输出目录] [组或故事 id…]` 在容器里起开发服务器，用无头 Chromium 一组一组地给展示页的故事截图，并检查脚本错误和窄屏（480、390 像素）横向溢出；不写 id 就是全部，改界面时写上改到的组，提交前跑一次全部。第一次会构建本地镜像 `filestore-ui-check`（`web/check/Dockerfile`），之后复用。全部（两百多个故事）约一分半，一组约十几秒，机器忙时慢一倍。它只检查展示页能渲染、没有报错，看版面要自己看截图，点击之类的交互要另外试。向这类环境上传大文件可能很慢，克隆仓库再只传补丁更快。

网页接口的约定：写操作（非 GET）要带请求头 `X-Requested-With: filestore`；参数放在查询串里，不是 JSON 请求体。例外：整组一起保存的放置设置和一个文件的全部标签放在表单编码的请求体里（同一个键可以出现几次），其余参数仍在查询串里。没有设置 `FILESTORE_AUTH` 时只接受本机的 `Host` 和 `Origin`。完整的接口见 `crates/web/src/lib.rs` 的 `route` 和各个 `…_api.rs`，没有单独的文档。

## 进程与测试注意

- 同一时刻只有一个进程能改元数据库：常驻进程持有 `<元数据库>.daemon` 的独占锁，会改动数据的命令持有共享锁。写测试和手工试验时用独立的临时目录和元数据库。
- 本机配置（自动挂载的记录）默认在用户配置目录里。经 cargo 运行的（`cargo run`、`cargo test`）由 `.cargo/config.toml` 指到 `target/dev-config`；不经 cargo 直接运行程序做手工试验时（例如 `target/release/filestore`），要把环境变量 `FILESTORE_CONFIG_DIR` 设成临时目录（`tests/pjdfstest/run.sh` 在容器里运行，不受影响）。
- 挂载测试需要系统装有 FUSE。只停止你自己启动的进程，用 SIGINT 让它们自行卸载，不要强杀。
- 不要往仓库里提交 `target/`、临时文件和仓库之外的参考项目。
- 不要把使用者的个人信息（姓名、登录名、真实家目录路径等）写进仓库里的文件、示意数据和提交信息；示意数据用 `user`、`/home/user/` 这类通用值。提交作者来自 git 配置，不在此列。

## 提交

- 仓库使用 SHA-256 对象格式。
- 提交信息用 `feat:`、`fix:`、`refactor:`、`docs:` 等前缀，一个提交只做一件事，信息说明做了什么和为什么。
- 不要强制推送，也不要改写已经推送的历史。需要改写时，请有权限的人（仓库所有者）来做。

## 协作方式

- 先说结论，再说依据。不确定的地方如实说“没有验证”“没有核对”，不要把推测当结论；给建议要有依据，没有数据就说明是推测。汇报时写清验证了什么、没有验证什么。
- 一个提交只做一件事。使用者说“先别提交”时，等确认再提交。
- 有多种做法、会改变用户看得见的行为时，先说清各自的取舍并给出建议；使用者已经表明倾向的，按它做。
- 只停止自己启动的进程；不修改仓库之外的文件。

## 需要项目所有者决定的事

记在 `docs/design/status.md` 的“待所有者决定”和各设计文档的“待设计”“未决”里。这些由项目所有者决定，遇到时先向使用者提出，不要自行选择。
