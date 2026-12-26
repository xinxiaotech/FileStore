# FileStore

把多个存储位置（外置硬盘、分区、网盘）合成一个逻辑文件系统。文件放在哪些存储位置上，由放置策略决定；存储位置离线时，目录结构依然可以浏览。

> **状态：密集开发中。** 元数据库等数据结构尚不稳定，不保证向后兼容；没有发布 release。**不建议存放测试数据之外的数据。**

## 能做什么

- 多个存储位置合成一个目录树，可以随时添加、排空、移除存储位置。
- 副本和缓存：每个 object 存几份，按标签分散放置；可设读缓存、写缓存。
- 加密：每个存储位置可以选要不要加密，拿到那块盘或那个网盘账号的人看不到内容和文件名。怎么用、机器坏了怎么恢复见 [docs/guide/encryption.md](docs/guide/encryption.md)。
- 目录结构和文件属性存在元数据库里，不依赖存储位置在线。
- 访问方式：命令行、网页界面、WebDAV（需要时开启），以及挂载成普通目录（Linux、macOS 用 FUSE，Windows 用 WinFsp）。
- 一个服务（`serve` 或 `mount`）可以同时提供网页界面和多个挂载（不同子树挂到不同目录）。

还没做的内容见 [docs/design/status.md](docs/design/status.md)，例如加密本机的元数据库。

## 构建

需要 Rust 1.85 或更新（edition 2024）。

```sh
cargo build --release
```

得到 `target/release/filestore`。网页界面内嵌在程序里，它的构建产物不在仓库里：新克隆的仓库要先运行 `sh web/build.sh`（需要 Docker）。用 Nix 的见[在 NixOS 上使用](docs/guide/nixos.md)，不用这一步。

挂载需要系统装有对应组件：Linux 装 `fuse3`，macOS 装 macFUSE，Windows 装 WinFsp（并用 `--features winfsp` 构建）。不挂载、只用命令行、网页和 WebDAV 则都不需要。

## 快速开始

```sh
filestore serve
```

然后在浏览器打开 <http://127.0.0.1:8080>：

1. 第一次会进入创建页面，创建文件系统（元数据库放在各平台的默认位置）。
2. 在“存储位置”页添加存储位置：一个本地目录、外置盘或分区。
3. 在“文件”页上传文件。想让每份数据存两份，再添加一个存储位置，并在“放置策略”页编辑默认策略：给持久副本要求新建一个存 2 份的副本要求。
4. 在“访问方式”页可以把文件系统（或其中一个子目录）挂载成普通目录。

WebDAV 默认不开。需要时在网页的“访问方式”页打开（记在这台机器上，重启后不变），或者用 `filestore serve --webdav` 启动，它就在同一个地址的 `/dav/` 下（<http://127.0.0.1:8080/dav/>）：系统自带的“连接到服务器”或“映射网络驱动器”、`rclone` 等都能连。

不想开浏览器的话，全部操作也都有命令行：

```sh
filestore fs create
filestore location add disk1 --driver local-dir -c path=/mnt/disk1 --enable   # 不带 --enable 时先停在“待启用”
filestore file put 照片.jpg /a.jpg   # 本地文件在前；写 - 是从标准输入读
filestore mount /mnt/filestore       # 挂载成普通目录（挂载点是一个空目录）
filestore policy set --copies 2      # 每个 object 存两份，要有两个存储位置
```

机械硬盘上要存大量小文件时，可以把 `--driver local-dir` 换成 `--driver local-segments`：内容不再一个 object 一个文件，而是依次写进少数几个大文件（段文件）。代价是坏一个文件丢得更多，删除之后也要等后台合并才腾出空间。同一个目录添加之后不能换驱动。怎么选、怎么把已有的换过来见[教程](docs/guide/segment-files.md)。各驱动的配置项见 `filestore driver list`。

想让局域网里别的电脑、或 k3s 的 Pod 用它的空间，见[经 NFS 共享的教程](docs/guide/nfs.md)。

元数据库的位置可以用 `--db` 或环境变量 `FILESTORE_DB` 指定。`file` 子命令还有 `ls`、`cat`、`mkdir`、`rm`、`mv` 等。

想知道一块盘大约有多快、适合放什么：在网页的存储位置详情里点“测速”，或者运行 `filestore location benchmark disk1`。觉得写文件慢、想看慢在盘还是慢在系统：`filestore file benchmark /目录`。都是写一些临时数据再读出来，测完删掉；不会自己测。

## 把网盘或对象存储当作存储位置（rclone）

存储位置除了本地目录，还可以由**外部驱动**提供：一个单独的程序加一份说明文件。仓库里带了一个 rclone 驱动，[rclone](https://rclone.org) 支持的网盘、对象存储、SFTP、WebDAV 都能用。现在是初版。装好之后（下面第 1、2 步），启用、添加存储位置也可以在网页的“驱动”和“存储位置”页里做；启用只能在运行服务的那台机器的浏览器里做。

1. 装 rclone（1.64 或更新），用 `rclone config` 配好一个远端。经过网络的存储位置默认加密，网盘服务商看不到文件内容和文件名；第一次用之前要先备份主密钥（`filestore key backup`，见 [加密的教程](docs/guide/encryption.md)）。
2. 构建驱动，放进驱动目录（`filestore driver list` 最后一行写着它在哪里；Linux 上是 `~/.config/filestore/drivers`）：

   ```sh
   cargo build --release -p filestore-driver-rclone
   mkdir -p ~/.config/filestore/drivers/rclone
   cp target/release/filestore-driver-rclone crates/driver-rclone/driver.json ~/.config/filestore/drivers/rclone/
   ```

3. 启用。没有启用的驱动一次也不会运行；启用之后它以你的权限运行，看得到交给它的、没有加密的数据，所以只启用信得过的。更新了驱动的文件之后要重新启用。

   ```sh
   filestore driver enable rclone
   ```

4. 先试一下通不通（在那个目录下另起一个子目录，做完删掉；要传一两百 MB，按流量计费的用 `--big 100000` 改小），再添加存储位置：

   ```sh
   filestore driver test rclone -c remote=我的远端 -c path=filestore
   filestore location add cloud --driver rclone -c remote=我的远端 -c path=filestore --enable
   ```

   对象存储的 `path` 要带上桶名，例如 `我的桶/filestore`。

要知道的：同一个目录同时只能有一个 FileStore 在用，靠远端目录里的租约文件 `.lease` 看着，不是真的锁，不要在两台机器上故意同时用。上一次没有正常退出的机器不再用了、要换一台机器接手时，要等最多 10 分钟租约到期。很多网盘给不出剩余空间，这时保留空间对它不起作用。元数据库丢了要从网盘上的快照恢复时，先用 rclone 把那个目录里的 `.location` 和 `metadata/` 复制到本机的一个目录，再把这个目录给 `metadata snapshot restore --from`。

### 自己写一个驱动

任何语言都行：从标准输入读请求，往标准输出写回答，每条消息是一行 JSON，后面跟着要传的字节。[drivers/example-dir](drivers/example-dir) 是一个完整的例子，用两百多行 Python 把数据存成目录里的文件；协议和各个操作的约定在[外部驱动设计](docs/design/external-drivers.md)。读 object 时要读存着的内容，选得了的话不要用本机的缓存来回答：系统靠读回来的内容断定那里的副本完好，才删别的副本。

1. 在驱动目录里建一个子目录，名字就是驱动的 id，放进 `driver.json`（id、名称、版本、怎么启动、有哪些配置项；网页上添加存储位置的表单按它生成）和程序。可以从例子改起。默认一次只收到一个请求，能同时做几件事的在 `driver.json` 里写 `concurrency`。
2. `filestore driver enable <id> --yes`，每次改了文件都要重新启用；目录里多出一个文件也算改了，所以驱动不要往自己的目录里写东西。用户给的目录里可能原来就有东西：清理和撤销（`uninit`）时只删驱动自己建的，别人的空目录也不能删。启动时的当前目录是系统给它的工作目录，不是驱动目录：`command` 里要用自己目录里的文件写成 `{dir}/driver.py`。
3. `filestore driver test <id> -c 键=值`：逐项检查只创建不覆盖、并发、独占、关掉重开、写到一半被强行结束、撤销新建时不动用户原来的目录等，不对的写明哪里不对；按 Ctrl-C 会先删掉测试写下的东西再退出。写到标准错误的内容会带着驱动的名字显示出来。

## 自动挂载与自动启动

挂载时勾上“服务启动时自动挂载”（命令行是 `filestore mount <目录> --auto-mount`，要先有运行中的 `serve`），这个挂载就记在这台机器的用户配置目录里（Linux `~/.config/filestore`，macOS `~/Library/Application Support/FileStore`，Windows `%LOCALAPPDATA%\FileStore`），不进元数据库；以后 `serve` 每次启动时自动挂上。`filestore mounts` 列出挂载和自动挂载的记录。

要登录后就有网页界面和挂载，把它登记成系统服务。先创建好文件系统（`filestore fs create`，或者运行 `filestore serve` 在网页上创建，再停掉它），然后运行：

```sh
filestore service install
```

它马上启动，以后每次登录后自动启动 `serve`，不需要管理员权限。

`serve` 已经在运行的，也可以在网页的设置页点“登录后自动启动”：只登记，正在运行的不受影响，从下次登录起生效。那里还看得到登记在哪里、日志在哪里。

- **改监听地址、登录**：`FILESTORE_AUTH=用户名:密码 filestore service install --listen 0.0.0.0:8080`。已经登记过的，再运行一次就按新的来。登录记在本机配置目录里只有你能读的文件 `service-auth`，以后重新登记时不写也沿用；要去掉它，先卸载再登记。
- **开机就启动，不等登录**（只有 Linux）：加 `--boot`。退出登录之后也继续运行。它打开 systemd 的 linger，这对你的**全部**用户服务都生效，不只是 FileStore；命令会列出别的受影响的，卸载时关掉。
- **查看、停止、启动**：`filestore service status`（在不在运行、日志在哪里）、`filestore service stop`、`filestore service start`。
- **卸载**：`filestore service uninstall`。只去掉登记和记下的登录，文件系统和数据不动。
- **NixOS**：不用这条命令，用 flake 里的模块，见[在 NixOS 上使用](docs/guide/nixos.md)。
- **换了程序的位置**：再运行一次 `filestore service install`。

| 系统 | 用的是 | 出错退出后 | 有没有试过 |
|---|---|---|---|
| Linux | systemd 用户服务 `filestore.service` | 5 秒后再启动 | 在 Ubuntu 24.04 的容器里试过，包括重启 |
| macOS | launchd，`~/Library/LaunchAgents/filestore.plist` | 自动再启动 | 没有在真机上试过 |
| Windows | 当前用户的登录启动项 `FileStore` | 下次登录才再启动 | 没有在真机上试过；登录时可能闪一下黑色窗口 |

一个用户只能登记一个文件系统。Windows 注销、关机时能不能把没落盘的数据写完，还没有核对过；关机之前可以先运行 `filestore service stop`。没有 systemd 的 Linux，用它自己的办法运行 `filestore serve`；用 Docker 的见[用容器运行](docs/guide/container.md)。

## 元数据库的快照与恢复

元数据库记着目录结构、文件名和文件在哪些存储位置，没有它就还原不出文件。`serve` 或 `mount` 运行时每 6 小时取一份元数据库快照，放到每个能接收新数据的存储位置里（本地目录的 `metadata/` 下），读回核对，每个存储位置留最新的 8 份：

- 查看：`filestore metadata snapshot list`（设置、最近一次的结果、下一次的时间、各存储位置上有几份），网页的设置页也有。
- 现在做一份：`filestore metadata snapshot create`。
- 改间隔和份数：`filestore fs set --snapshot-every 12h --snapshot-keep 20`（`--snapshot-every off` 是只在手动时做）。

另外也可以把元数据库备份到别处：`filestore metadata backup <文件>`，用 `filestore --db <新路径> metadata restore <文件>` 恢复。

元数据库丢了（盘坏了、误删了）或者损坏了时，从存储位置里的快照恢复：

先看 `serve` 或 `mount` 是不是还在运行：如果是在它运行时误删了 `fs.db`，它还拿着完整的元数据库，**先不要停止它**，用 `filestore metadata backup <别处的新文件>` 经它保存一份（网页的设置页也行），这样什么都不丢；保存好再停止它，按第 0 步挪开旁边留下的文件，用 `filestore metadata restore <那个文件>` 恢复，接着做第 5 步。否则：

0. 停掉 `serve` 和 `mount`，先不要对损坏的元数据库运行别的 `filestore` 命令（打开它就可能用掉旁边的 WAL）。原来的元数据库不要删，连同它旁边的文件一起挪到别的目录里留着：`fs.db`（如果还在）、`fs.db-wal`、`fs.db-shm`、`fs.db-journal`（有哪个挪哪个，名字不要改）。WAL 里可能有快照还没有的最新改动；它们留在原处时恢复会拒绝，因为它们会弄坏新的元数据库。`filestore metadata path` 显示元数据库的路径。
1. 接上存储位置的盘，找到它们的目录（目录里有 `.location` 和 `metadata/`）。把能接上的都接上、都用 `--from` 给出：有一个放着快照的就能恢复，但很久没接的盘上只有旧的快照，用它恢复会丢掉更多。
2. 先列出找到的快照：`filestore metadata snapshot list --from /mnt/disk1 --from /mnt/disk2`。目录里有几个文件系统的快照时，记下要恢复的那个文件系统 id。
3. 恢复成一个新的元数据库（这个路径不能已有文件）：`filestore --db ~/.local/share/filestore/fs.db metadata snapshot restore --from /mnt/disk1 --from /mnt/disk2`，有几个文件系统时加 `--fs <id>`。它从新到旧逐份核对（大小、校验和、完整性、文件系统 id），用第一份通过的（最新的一份是别的版本的程序取的、打不开时会停下；是更新的版本取的，请升级程序，或者用 `--snapshot` 指定更早的）；要用别的一份，加 `--snapshot <名字>`（名字在列表里）。新旧看序号，不看时间：时钟可能不准。
   以前从旧的快照或备份恢复过的话，存储位置里会有两段历史的快照：恢复之前的序号可能更大，恢复之后的时间更晚。这时不加 `--snapshot` 会停下，什么也不写，列出两边的快照。看时间和在哪个盘上选：要的多半是时间更晚的那一段里最新的一份；只是时钟走错过、没有恢复过的话，选序号最大的。
   看到“已从……恢复到……”才算恢复成了：这时新的元数据库已经打开、核对过；没成时不会留下写了一半的文件。
   会丢失的：取快照之后写入的数据；之后删除的文件会重新出现，但内容多半已经回收、读不出来；之后被**整理**过的部分（反复小块改写的文件，系统会把它的碎片合并成新的存储、回收旧的），哪怕文件内容没有变，也读不出来。所以快照隔得越久，丢得越多。
4. 看输出：恢复出的元数据库里记着哪些存储位置、给出的目录各是哪一个、哪些没有给出（那里可能有更新的快照）。快照之后才添加的存储位置不在里面，现在还不能认回来，请留着它、不要清空。记录里的路径和现在的不一样时，把盘挂到记录里的路径上（或建一个链接）。
5. 接上**所有**的存储位置，启动 `filestore serve`。它会自己做一次完整性检查（不启动服务的话运行 `filestore check`）：认回快照之后搬过家的副本，找出读不出来的数据。数据很多时检查要很久，可以中途停掉 `serve`，下次启动接着查，已经核对过的不重读。检查查过全部存储位置之前是**恢复后保护**：不删除任何 object 文件、不移除任何副本。`filestore status` 显示它还在等哪些存储位置：接上它们再上线（`filestore location online 名字`，或在网页上点“上线”；重新启动 `serve` 也会接入），会自己再检查一次；确定有的再也接不上了，用 `filestore maintain release-recovery-hold` 解除。

`metadata restore` 从备份恢复之后同样有恢复后保护，步骤 0 和 5 一样要做。

## 安全

能打开网页的人就是管理员：能读、改、删全部文件，不受文件属主和权限位的限制。

网页界面默认没有登录，只接受这台机器上的连接，但**这台机器上的每个用户都能用**；几个人共用的机器请设置登录。要让别的机器访问，监听对外的地址（`--listen 0.0.0.0:8080`），并设置环境变量 `FILESTORE_AUTH=用户名:密码`（HTTP Basic，明文传输，只适合本机或可信网络，或放在加密的代理后面）。

细节见[访问控制与安全](docs/design/access-control.md)。

## 文档

教程：[用容器运行](docs/guide/container.md)、[把 FileStore 共享给局域网里的电脑和 k3s](docs/guide/nfs.md)、[加密和主密钥](docs/guide/encryption.md)、[机械硬盘上小文件很多：段文件（试验性）](docs/guide/segment-files.md)。

设计文档在 [docs/design](docs/design/README.md)，实现状态在 [docs/design/status.md](docs/design/status.md)。给 agent 的工作约定见 [AGENTS.md](AGENTS.md)。

## 许可证

FileStore 按 [MIT](LICENSE) 许可发布。编进程序的第三方组件和它们的许可在 [licenses/THIRD-PARTY-LICENSES.txt](licenses/THIRD-PARTY-LICENSES.txt)，随下载的程序附上；`filestore licenses` 和网页的设置页也能看。

Windows 上的挂载使用 [WinFsp](https://github.com/winfsp/winfsp)：WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos。它不包含在 FileStore 里，要另外安装。
