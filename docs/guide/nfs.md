# 把 FileStore 共享给局域网里的电脑和 k3s

FileStore 装在一台 Linux 机器上，别的机器经 NFS 使用它的空间。NFS 是 Linux 自带的网络共享，客户端不用装 FileStore。

每一步后面标着有没有试过。**试过**是指在 Ubuntu 24.04（内核 6.8）的虚拟机上当服务器、用另外的容器当客户端试过，不是真的多台机器。

## 先看看适不适合

**适合**：照片、文档、媒体、下载、笔记、配置。

**不要放**：

- 写得很多的数据库。经 FileStore 比普通目录慢好几倍。数据库放在本地盘，备份放这里。
- SQLite 的 WAL 模式。它不能用在任何网络文件系统上。
- k3s 自己的数据（`/var/lib/rancher`）。
- 唯一的一份重要数据。FileStore 还在开发，没有正式版本。

**要知道的**：

- 装 FileStore 的机器停了，所有用它的机器都要等它回来。
- 下面的设置让客户端的 root 在共享里也是 root，连接也不加密。**只在信得过的局域网里用。**
- 装 FileStore 的机器自己不要再经 NFS 挂载这个共享，见“同一台机器”。

## 一、在装 FileStore 的机器上

以 root 运行。例子里 FileStore 的数据在 `/data`，盘在 `/data/disk1`，挂载点是 `/srv/fs`，换成自己的。

### 1. 安装，创建文件系统（试过）

```sh
apt install fuse3 nfs-kernel-server
cp target/release/filestore /usr/local/bin/

mkdir -p /srv/fs /data/config /data/disk1
chmod 700 /data
export FILESTORE_DB=/data/fs.db FILESTORE_CONFIG_DIR=/data/config
filestore fs create
filestore location add d1 --driver local-dir -c path=/data/disk1 --enable
```

`chmod 700` 让这台机器上别的用户看不到里面：文件的内容在 `disk1` 里，不受共享里的权限约束。

**这台机器上还有别的用户时**，要给网页界面设密码：它只监听本机，但没有密码时本机的任何用户都能打开它，用管理员的权限读写全部文件。写入 `/etc/filestore.env`（名字和密码换成自己的），再 `chmod 600 /etc/filestore.env`：

```
FILESTORE_AUTH=admin:换成自己的密码
```

然后在第 3 步的 `filestore.service` 的 `[Service]` 里加一行 `EnvironmentFile=/etc/filestore.env`。不要直接写成 `Environment=`，那样别的用户用 `systemctl show` 就看得到。设好之前先不要让服务运行着；第 2 步那一次是自己启动的，之前先让它也读到密码：

```sh
set -a; . /etc/filestore.env; set +a
```

（试过：没有密码打不开网页界面，`systemctl show` 里看不到，命令行照常能用。）

### 2. 记下要自动挂载（试过）

```sh
filestore serve &
sleep 5
filestore mount /srv/fs --allow-other --fresh-contents --auto-mount
kill %1; wait
```

`--allow-other` 让 NFS 服务能访问它，`--fresh-contents` 见“在别处改了的文件”，`--auto-mount` 让 FileStore 以后每次启动都自己挂上。最后一行停掉它，下一步交给系统启动。

### 3. 让它随系统启动，并排在 NFS 前面（试过，包括重启机器）

写入 `/etc/systemd/system/filestore.service`：

```ini
[Unit]
Description=FileStore
Wants=nfs-server.service
Before=nfs-server.service

[Service]
Environment=FILESTORE_DB=/data/fs.db
Environment=FILESTORE_CONFIG_DIR=/data/config
ExecStart=/usr/local/bin/filestore serve
ExecStartPost=/bin/sh -c 'until mountpoint -q /srv/fs; do sleep 0.5; done'
TimeoutStopSec=120
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
```

再写入 `/etc/systemd/system/nfs-server.service.d/filestore.conf`（目录要先建）：

```ini
[Unit]
BindsTo=filestore.service
After=filestore.service
```

这样 FileStore 挂好了 NFS 才开始共享；FileStore 停了，NFS 先停；FileStore 出错退出，两个一起重新启动。这台机器上如果还有别的 NFS 共享，它们也会跟着停和启动。

数据在单独的盘上时，在 `filestore.service` 的 `[Unit]` 里加一行 `RequiresMountsFor=/data`，等盘挂好再启动（没有试过）。

### 4. 设置共享（试过）

在 `/etc/exports` 里加一行，网段换成自己的：

```
/srv/fs 192.168.1.0/24(rw,no_root_squash,no_subtree_check,fsid=1,mp)
```

| 选项 | 作用 |
|---|---|
| `fsid=1` | 必须写。给这个共享一个固定的编号，重启之后客户端才认得它。有几个 FileStore 共享时各用一个数 |
| `mp` | `/srv/fs` 没有挂上时不共享，免得客户端写进下面的空目录 |
| `no_root_squash` | 客户端的 root 在共享里也是 root。k3s 需要它；只给普通电脑用时可以去掉，更安全：客户端的 root 就当作没有特权的用户，不能新建顶层目录、不能改属主，这些到服务器上做 |
| `no_subtree_check` | 常规写法，少一些出错的可能 |

**只共享其中一个目录**时，不要把 `/srv/fs/photos` 这样的子目录写进 `/etc/exports`：配 `no_subtree_check` 时服务器不核对客户端要的文件是不是在这个目录里，客户端编造文件的编号，就能读写整个 FileStore 的文件。应当另外挂载那个目录，共享这个挂载，FileStore 自己会拒绝外面的编号：

```sh
filestore file mkdir /photos          # 还没有时
mkdir -p /srv/photos
filestore mount /srv/photos --subtree /photos --allow-other --fresh-contents --auto-mount
```

`/etc/exports` 里写 `/srv/photos`，`fsid` 用另一个数，并在 `filestore.service` 的 `ExecStartPost` 后面照样加一行等 `/srv/photos` 挂上（试过：客户端编造外面的文件的编号会被拒绝，同样的办法在共享全部的那个上能读到）。

再写入 `/etc/nfs.conf.d/filestore.conf`：

```ini
[mountd]
manage-gids=n
```

Debian 和 Ubuntu 默认是 `y`：服务器不理会客户端说的用户组，只查自己的 `/etc/group`。k3s 的 `fsGroup` 和客户端上才有的组就都不起作用，写入时报 `Permission denied`。

### 5. 启动（试过）

```sh
systemctl daemon-reload
systemctl enable --now filestore
systemctl restart nfs-server
exportfs -v          # 看到 /srv/fs 就好了
```

有防火墙时放行 TCP 2049 端口（没有试过）。

## 二、在 Linux 电脑上用（试过）

```sh
apt install nfs-common
mkdir -p /mnt/fs
mount -t nfs4 -o vers=4.2,hard 192.168.1.10:/srv/fs /mnt/fs
```

把地址换成装 FileStore 的机器的。**要用 `hard`**：服务器暂时不在时程序会等着，回来之后接着做；`soft` 会让程序直接收到错误。

开机自动挂载，在 `/etc/fstab` 里加（没有试过）：

```
192.168.1.10:/srv/fs /mnt/fs nfs4 vers=4.2,hard,_netdev,nofail 0 0
```

几个人共用的电脑，挂载选项里再加上 `nosuid,nodev`（没有试过）：能管理 FileStore 的人、和共享里有 root 权限的人，可以放一个属于 root、带 setuid 位的程序进来；不加的话，在这台电脑上运行它就成了 root。

**文件归谁**：NFS 只传用户和组的编号，不传名字。两台电脑上同一个人的编号要一样（用 `id` 看）。刚建好的共享只有 root 能写，先**在装 FileStore 的机器上**给自己建一个目录，编号换成自己的（在客户端上做，去掉了 `no_root_squash` 时会报 `Permission denied`）：

```sh
mkdir /srv/fs/me && chown 1000:1000 /srv/fs/me      # 以 root 运行
```

## 三、在 k3s 里用（以前的版本试过，加上 `--fresh-contents` 之后没有再试；单节点的 k3s，csi-driver-nfs v4.13.6）

用现成的 csi-driver-nfs，每个 PVC 是共享里的一个子目录，Pod 换到别的节点，数据还在。

每个节点要能挂载 NFS：`apt install nfs-common`（容器里的 k3s 没有装也能用，真的机器上要不要装没有试过）。

安装驱动：

```sh
git clone --depth 1 -b v4.13.6 https://github.com/kubernetes-csi/csi-driver-nfs
cd csi-driver-nfs/deploy/v4.13.6
kubectl apply -f rbac-csi-nfs.yaml -f csi-nfs-driverinfo.yaml \
  -f csi-nfs-controller.yaml -f csi-nfs-node.yaml -f crd-csi-snapshot.yaml
```

告诉它共享在哪里：

```yaml
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: filestore
provisioner: nfs.csi.k8s.io
parameters:
  server: 192.168.1.10
  share: /srv/fs
  subDir: k3s/${pvc.metadata.namespace}-${pvc.metadata.name}
  onDelete: retain
mountOptions:
  - nfsvers=4.2
  - hard
```

`onDelete: retain` 是删掉 PVC 时留下数据（来自驱动的文档，没有等到删除做完、没有核对）；不写就一起删掉。

应用里照常用：

```yaml
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: notes
spec:
  accessModes: [ReadWriteMany]
  storageClassName: filestore
  resources:
    requests:
      storage: 1Gi
```

- 申请的大小不起作用，Pod 能用到整个文件系统的空间。
- 不用 root 运行的 Pod，在 `securityContext` 里写 `fsGroup`，就能写自己的目录。
- 换节点、几个节点同时写，用另一种 NFS 服务（Ganesha）试过，用这里的配置没有试过。k0s 没有试过，它的目录和 k3s 不同，装驱动时要改路径。

## 在别处改了的文件

在服务器上用 `filestore file put` 换掉内容、或者经另一个 FileStore 挂载改文件时，改的是原来那个文件，NFS 服务可能正替客户端开着它。挂载时没有加 `--fresh-contents`、文件长度又没变，NFS 服务读到的还是旧的内容，客户端把它当成新的存下来，**在客户端上关掉重新打开也还是旧的**（等了一分多钟仍然是）。加了之后，正开着这个文件的客户端几秒内读到新的（用 `filestore` 命令改，加和不加都试过；加了之后等了 4 秒）。

网页和 WebDAV 上传是换成一个新文件，不受这个影响：重新打开就是新的，已经开着的一直是原来那个。

代价是边写边读同一个大文件会慢：直接在 `/srv/fs` 上用时慢得很明显；经 NFS 本来就慢，加不加没有量出差别（4 MB 和 64 MB 的文件，8 KB 随机读写）。

已经按以前的写法挂载了的，换成新的：

```sh
systemctl stop nfs-server
filestore umount /srv/fs
filestore mount /srv/fs --allow-other --fresh-contents --auto-mount
systemctl start nfs-server
```

客户端会等着，NFS 服务启动之后最多再等约一分半钟才接着做。

## 重启时会怎样（都试过）

| 情况 | 客户端和 Pod |
|---|---|
| `systemctl restart filestore`，或停一会儿再启动 | 等着，回来之后接着做，没有错误。停了 30 秒的那次，最长等了 43 秒 |
| 重启整台机器 | 同上 |
| FileStore 崩溃或被强杀 | 那几秒里的操作报 I/O 错误，之后恢复正常，不用重新挂载。确认写好（`fsync` 成功）的数据都在；程序不管错误接着往后写的，没写成的那一段可能是一段零 |

不用 `systemctl` 而是自己启动的，按这个顺序：停 NFS、停 FileStore、启动 FileStore、`mountpoint /srv/fs` 确认挂上、启动 NFS。NFS 还在运行时 `/srv/fs` 卸载不掉。不要把别的文件系统（例如另一块盘）挂载到 `/srv/fs` 里面：FileStore 停止时不会撤掉里面还挂着别的的挂载，下次启动要先手工运行 `umount -l /srv/fs` 才挂得上（`journalctl -u filestore` 里写着是哪些；试过）。

FileStore 重启了而 NFS 没有重启、客户端一直报错时，在服务器上运行一次 `exportfs -f`。

升级 FileStore 就是换掉程序再 `systemctl restart filestore`。

## 恢复旧的元数据库之后

用 `metadata restore` 或 `metadata snapshot restore` 恢复的，不用动客户端：备份之前就有的文件接着能读写；备份之后才有的已经不在元数据库里，正开着它的程序会收到“过期的文件句柄”（`Stale file handle`）。先 `systemctl stop filestore`，把 `/data/fs.db` 和旁边 `fs.db` 开头的文件挪到别处，恢复，再 `systemctl start filestore`（`metadata restore` 试过，`metadata snapshot restore` 没有经 NFS 试过）。

**直接把以前拷出来的 `fs.db` 拷回去，或者把整台虚拟机、整块盘回滚到以前的快照**，FileStore 不知道，会把用过的编号再分给新的文件，客户端手里的旧编号可能指到另一个文件，读错、写坏（试过：客户端上开着的程序把内容写进了别人后来新建的文件）。所以：

- 要退回以前的元数据库，用 `metadata restore`，不要拷文件。
- 要回滚虚拟机的，**回滚之前**先在所有客户端上卸载共享（k3s 上停掉用它的 Pod），这时 FileStore 和 NFS 要还在运行，停了之后客户端上的 `umount` 会一直等。然后回滚，启动，重新挂载。
- 已经回滚了的，马上 `systemctl stop filestore`（NFS 跟着停），在每个客户端上停掉用它的程序，运行 `umount -f /mnt/fs`；它会卡住，等几秒按 Ctrl-C，用 `mount | grep /mnt/fs` 确认已经没有了。都做完再 `systemctl start filestore`、重新挂载。没把握的客户端就重启它。

（拷回旧文件代替回滚试过，没有真的回滚过虚拟机。）

## 文件锁

两台客户端之间，`flock` 和 `fcntl` 锁都有效（试过）。装 FileStore 的机器上的程序和客户端之间，只有 `fcntl` 有效，`flock` 互相看不见。网页、WebDAV 和 `filestore` 命令不理会锁。

## 同一台机器

不要在装 FileStore 的机器上再挂载它自己的 NFS 共享，直接用 `/srv/fs`。只有一台机器、k3s 也在上面时，Pod 会这样用，内存紧张时整台机器可能卡住：FileStore 要内存，系统要先写完一批数据才腾得出来，那批数据又等着 FileStore 处理。

FileStore 以 root 运行时会告诉系统避免这种等待；用普通用户运行时，在 `filestore.service` 的 `[Service]` 里加 `AmbientCapabilities=CAP_SYS_RESOURCE`（没有试过）。但这**不保证**不卡住：内存够时，这样写 700 MB 没有问题；故意把内存占到只剩约 70 MB 时，还是卡住了，没有查清是同样的原因还是单纯内存不够。只有一台机器时，建议 Pod 用 k3s 自带的 local-path，或者直接用 `hostPath` 指到 `/srv/fs` 下面的目录（没有试过）。

FileStore 装在虚拟机里、宿主机（包括宿主机上的容器）挂载它的共享，也是同一台机器：宿主机要内存时，可能反过来等虚拟机里的 NFS 答复，虚拟机就整个停住（测试时遇到过一次，在宿主机上中断那个挂载才恢复）。共享给别的机器用不受影响。

## Windows 和 macOS

没有试过。Windows 建议在 `/srv/fs` 上另外架 Samba；macOS 自带 NFS 和 SMB 客户端。也可以用 FileStore 自己的 WebDAV。
