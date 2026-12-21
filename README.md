# FileStore

把多个存储位置（外置硬盘、分区、网盘）合成一个逻辑文件系统。文件放在哪些存储位置上，由放置策略决定；存储位置离线时，目录结构依然可以浏览。

> **状态：密集开发中。** 元数据库等数据结构尚不稳定，不保证向后兼容；没有发布 release。**不建议存放测试数据之外的数据。**

## 能做什么

- 多个存储位置合成一个目录树，可以随时添加、排空、移除存储位置。
- 副本和缓存：每个对象存几份，按标签分散放置；可设读缓存、写缓存。
- 目录结构和文件属性存在元数据库里，不依赖存储位置在线。
- 访问方式：命令行、网页界面、WebDAV（需要时开启），以及挂载成普通目录（Linux、macOS 用 FUSE，Windows 用 WinFsp）。
- 一个常驻进程可以同时提供网页界面和多个挂载（不同子树挂到不同目录）。

还没做的内容见 [docs/design/status.md](docs/design/status.md)，例如放置规则引擎、网盘驱动、压缩和加密。

## 构建

需要 Rust 1.85 或更新（edition 2024）。

```sh
cargo build --release
```

得到 `target/release/filestore`。网页界面已内嵌在程序里，构建不需要前端工具。

挂载需要系统装有对应组件：Linux 装 `fuse3`，macOS 装 macFUSE，Windows 装 WinFsp（并用 `--features winfsp` 构建）。不挂载、只用命令行、网页和 WebDAV 则都不需要。

## 快速开始

```sh
filestore serve
```

然后在浏览器打开 <http://127.0.0.1:8080>：

1. 第一次会进入创建页面，创建文件系统（元数据库放在各平台的默认位置）。
2. 在“存储位置”页添加存储位置：一个本地目录、外置盘或分区。
3. 在“文件”页上传文件。想让每份数据存两份，再添加一个存储位置，并在“存储位置”页把“每个 object 存几份”设成 2。
4. 在“挂载”页可以把文件系统（或其中一个子目录）挂载成普通目录。

WebDAV 默认不开。需要时用 `filestore serve --webdav` 启动，它就在同一个地址的 `/dav/` 下（<http://127.0.0.1:8080/dav/>）：系统自带的“连接到服务器”或“映射网络驱动器”、`rclone` 等都能连。

不想开浏览器的话，全部操作也都有命令行：

```sh
filestore fs create
filestore location add disk1 --driver local-dir -c path=/mnt/disk1
filestore file put /a.txt            # 从标准输入写入，或用 --file 指定本地文件
filestore mount /mnt/filestore       # 挂载成普通目录（挂载点是一个空目录）
filestore fs policy --copies 2       # 每个 object 存两份
```

元数据库的位置可以用 `--db` 或环境变量 `FILESTORE_DB` 指定。`file` 子命令还有 `ls`、`cat`、`mkdir`、`rm`、`mv` 等。

## 自动挂载与随系统启动

挂载时勾上“常驻进程启动时自动挂载”（命令行是 `filestore mount <目录> --auto-mount`，要先有运行中的 `serve`），这个挂载就记在这台机器的用户配置目录里（Linux `~/.config/filestore`，macOS `~/Library/Application Support/FileStore`，Windows `%LOCALAPPDATA%\FileStore`），不进元数据库；以后 `serve` 每次启动时自动挂上。`filestore mounts` 列出挂载和自动挂载的记录。

FileStore 不会自己随系统启动。要开机或登录后就有网页界面和挂载，用系统自带的办法让 `filestore serve` 随登录启动，例如（把路径换成自己的；元数据库不在默认位置时加上 `--db`）：

Linux（systemd 用户服务）：写入 `~/.config/systemd/user/filestore.service`，再运行 `systemctl --user enable --now filestore`。要在登录之前就启动，再运行一次 `loginctl enable-linger`。

```ini
[Unit]
Description=FileStore

[Service]
ExecStart=/usr/local/bin/filestore serve
Restart=on-failure

[Install]
WantedBy=default.target
```

macOS（launchd）：写入 `~/Library/LaunchAgents/filestore.plist`，再运行 `launchctl load ~/Library/LaunchAgents/filestore.plist`。

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>filestore</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/local/bin/filestore</string>
    <string>serve</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
```

Windows（任务计划程序）：在命令提示符里运行下面这一行，登录后启动。

```bat
schtasks /Create /TN FileStore /SC ONLOGON /TR "\"C:\Program Files\FileStore\filestore.exe\" serve"
```

这几个例子没有在真机上逐一试过；Windows 上这样启动的进程在注销、关机时能不能把没落盘的数据写完，也还没有核对过，停止之前可以先在网页的设置页里停止常驻进程。

**请定期备份元数据库**：没有它就还原不出目录结构和文件名。用 `filestore metadata backup <文件>`。

## 安全

网页界面默认只监听本机地址，没有登录。要让别的机器访问，设置环境变量 `FILESTORE_AUTH=用户名:密码`（HTTP Basic，明文传输，只适合本机或可信网络，或放在加密的代理后面）。

## 文档

设计文档在 [docs/design](docs/design/README.md)，实现状态在 [docs/design/status.md](docs/design/status.md)。给 agent 的工作约定见 [AGENTS.md](AGENTS.md)。

## 许可证

[MIT](LICENSE)
