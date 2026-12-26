# 在 NixOS 上使用

仓库里有 `flake.nix`：程序的包、一个 NixOS 模块。模块让 FileStore 开机启动，不用登录。

> 现在（2026 年 12 月）发布的 Nix（2.36）还读不了 `github:xinxiaotech/FileStore` 和 `git+https://…` 这两种写法，因为这个仓库用的是 SHA-256 的 Git 对象。下面用的是源码压缩包的地址，不受影响。

## 先试一下

```sh
nix run https://github.com/xinxiaotech/FileStore/archive/refs/heads/main.tar.gz -- serve
```

第一次要在本机编译，几分钟到十几分钟。然后打开 <http://127.0.0.1:8080>。

## 装进系统配置

在系统配置的 `flake.nix` 里加上：

```nix
{
  inputs.filestore.url = "https://github.com/xinxiaotech/FileStore/archive/<提交号>.tar.gz";

  outputs = { nixpkgs, filestore, ... }: {
    nixosConfigurations.你的主机名 = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        ./configuration.nix
        filestore.nixosModules.default
        {
          services.filestore = {
            enable = true;
            user = "user";   # 换成你的用户名
          };
        }
      ];
    };
  };
}
```

`<提交号>` 是要用的那个提交的完整编号，在 GitHub 的提交列表里能复制。换成新版本就是改它，再 `nixos-rebuild switch`。不要写成 `refs/heads/main.tar.gz`：分支有新提交之后，锁文件里记的哈希就对不上，换一台机器会取不下来。

`nixos-rebuild switch` 之后打开 <http://127.0.0.1:8080>，在网页上创建文件系统。

## 可以设置的

| 选项 | 默认 | 说明 |
|---|---|---|
| `user` | 新建一个 `filestore` 用户 | 以谁的身份运行。它要能读写存储位置，挂载出来的目录默认也只有它能用，所以自己的电脑上写自己的用户名最省事 |
| `listen` | `127.0.0.1:8080` | 网页界面监听的地址 |
| `authFile` | 无 | 第一行写着 `用户名:密码` 的文件，只要 root 能读，例如 agenix、sops-nix 解出来的。没有设置时只接受这台机器上的连接 |
| `webdav` | 关 | 也可以在网页上开关 |
| `package` | 这个仓库构建的 | 用别的程序 |

要从别的机器访问，另外在防火墙里放行端口（`networking.firewall.allowedTCPPorts`），并设置 `authFile`。

## 平时怎么用

- **命令行**：元数据库在 `/var/lib/filestore/fs.db`，不是默认的位置，要写出来：`filestore --db /var/lib/filestore/fs.db status`。用运行服务的那个用户运行。
- **挂载**：在网页上挂载时勾“服务启动时自动挂载”，重启之后还在。要让别的用户也能用挂载的目录，在系统配置里加 `programs.fuse.userAllowOther = true;`，挂载时勾“允许其他用户访问”。
- **启动、停止、日志**：`systemctl status filestore`、`journalctl -u filestore`。在网页上停止之后，到下次开机才再启动。
- **不要用 `filestore service install`**：它登记的是另一份，用你自己的默认元数据库。用了模块就不需要它。
- **不用了**：去掉 `enable`。`/var/lib/filestore` 会留下，里面有元数据库；没有它，存储位置里的数据就读不出文件来，删之前想清楚。
- **rclone 驱动**在包的 `share/filestore/drivers/rclone` 里，要复制到 `/var/lib/filestore/config/drivers/` 再启用；服务还要找得到 rclone：`systemd.services.filestore.path = [ pkgs.rclone ];`。

## 有没有试过

- 试过：在 NixOS 的虚拟机里（`nix/test.nix`，nixos-unstable，x86-64）用模块启动、带登录创建文件系统、添加存储位置、自动挂载，重启之后不登录也在运行，文件还在。
- 没有试过：真的 NixOS 电脑；ARM64；agenix、sops-nix；上面的 rclone 驱动；换成新版本之后再 `nixos-rebuild switch`。
