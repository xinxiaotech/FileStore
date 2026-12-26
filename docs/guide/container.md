# 用容器运行 FileStore

适合 NAS 和已经用 Docker 管理其他服务的 Linux 机器：开机启动、意外退出后重启都由 Docker 负责，不往系统里装别的东西。macOS 和 Windows 上请直接运行程序：那里的 Docker 在虚拟机里，挂载出来的目录宿主机用不了，读写宿主机的盘也绕远。

每一步后面标着有没有试过。**试过**是指在 Ubuntu 24.04 和 26.04 的虚拟机上用 Docker 29 试过，插盘是用挂载一个新的文件系统代替的；没有在真的 NAS 系统上试过。

## 1. 取得镜像和配置

镜像是 `ghcr.io/xinxiaotech/filestore:edge`，有 x86-64 和 ARM64 两种，启动时会自动下载。`edge` 是最新的开发版，随 `main` 分支更新；现在还没有正式版本。

配置文件在仓库的 `container` 目录里，把仓库取下来：

```sh
git clone https://github.com/xinxiaotech/FileStore.git
cd FileStore
```

想自己构建（试过）：在仓库根目录运行 `docker build -f container/Dockerfile -t filestore .`，再在下一步的 `.env` 里写 `FILESTORE_IMAGE=filestore`。

## 2. 准备目录和设置

```sh
sudo install -d -o "$(id -u)" -g "$(id -g)" /srv/filestore   # 放元数据库
cd container
cp .env.example .env
chmod 600 .env
```

打开 `.env`，照里面的说明填：用哪个用户运行、登录的用户名和密码、元数据库放在哪、各块盘在哪个目录下面。**不能**把元数据库放在存储位置里。

运行容器的用户要能读写这些目录。盘是 root 的时，先建一个归它的子目录当存储位置：

```sh
sudo install -d -o "$(id -u)" -g "$(id -g)" /mnt/disk1/filestore
```

## 3. 启动

在 `container` 目录里（试过）：

```sh
docker compose up -d
```

在浏览器打开 <http://127.0.0.1:8080>，用 `.env` 里的用户名和密码登录，创建文件系统，再添加存储位置。盘的路径在容器里和宿主机上一样，照写就行，例如 `/mnt/disk1/filestore`。

- 默认只有这台机器能打开网页。要让别的机器连，把 `.env` 里的 `FILESTORE_LISTEN` 设成 `8080`。用户名和密码是明文传输的，只适合可信的网络，或者放在加密的代理后面。
- 容器启动之后才插上、挂到这个目录下面的盘，容器里也看得到（试过）。
- 命令行在容器里运行，例如 `docker compose exec filestore filestore status`（试过）。
- 宿主机的 `/etc/passwd` 和 `/etc/group` 只读映射进了容器（里面没有密码），所以网页上能显示、填写宿主机的用户名。宿主机上新加了用户，要重新启动容器才看得到。
- 镜像里没有 rclone 驱动，暂时不能用网盘。

## 4. 挂载成宿主机上的目录（可选）

只用网页和 WebDAV 就不需要这一步。它要给容器 `SYS_ADMIN` 权限，并去掉 AppArmor 的限制，**接近宿主机的 root**，不需要就不要加。

先建放挂载点的目录，和里面当挂载点的空目录。挂载点必须是它里面的子目录，不能是它自己：

```sh
sudo install -d -o "$(id -u)" -g "$(id -g)" /media/filestore /media/filestore/files
```

运行容器的用户要在宿主机的 `/etc/passwd` 里，随便写的 uid 不能挂载。路径不一样的话，改 `.env` 里的 `FILESTORE_MOUNTS`。较新的 Ubuntu 用 AppArmor 限制 `fusermount3`，只能挂载到家目录、`/mnt`、`/media`、`/tmp` 下面；放在 `/srv` 这样的地方会报 `Permission denied`（在 Ubuntu 26.04 上试过）。然后启动，并挂载一次（试过）：

```sh
docker compose -f compose.yaml -f compose.mount.yaml up -d
docker compose exec filestore filestore mount /media/filestore/files --auto-mount
```

也可以在网页的“访问方式”页挂载。`--auto-mount` 让它以后随容器启动自动挂载；容器被强杀之后重新启动，也会自己恢复（试过）。要让别的用户也能用，加上 `--allow-other`（试过）。

启动时提示 `not a shared mount`，是宿主机的这个目录不支持把挂载传出来，多数用 systemd 的系统没有这个问题，有的 NAS 系统有。可以先运行 `sudo mount --make-rshared /`（没有试过，重启后失效）。

## 5. 升级

更新仓库（`git pull`），在 `container` 目录里运行 `docker compose pull` 下载新的镜像（自己构建的就重新构建），再运行第 3 步或第 4 步的 `docker compose … up -d`。元数据库和数据都不在容器里，换容器不影响它们（试过）。第一个 release 之前，新版本可能打不开旧版本的元数据库。

## 6. 卸载

```sh
docker compose -f compose.yaml -f compose.mount.yaml down
docker image rm ghcr.io/xinxiaotech/filestore:edge
```

没有用过第 4 步的，去掉 `-f compose.mount.yaml`；自己构建的，镜像名是 `filestore`。到这里程序就没有了，留下的只有你自己建的目录：

- `FILESTORE_DATA`：元数据库、本机配置，用了加密的话还有主密钥。
- 各存储位置的目录：文件的内容。

**删掉它们，FileStore 里的文件就没了。** 要留的文件先取出来，再删这两样。
