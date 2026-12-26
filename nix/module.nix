# NixOS 模块：开机启动 filestore serve。怎么用见 docs/guide/nixos.md。
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.filestore;
  inherit (lib) mkOption types;
in
{
  options.services.filestore = {
    enable = lib.mkEnableOption "FileStore，开机时启动 filestore serve";

    package = mkOption {
      type = types.package;
      description = "用哪个 FileStore 程序。";
    };

    user = mkOption {
      type = types.str;
      default = "filestore";
      example = "user";
      description = ''
        以哪个用户的身份运行。它要能读写存储位置；挂载出来的目录默认也只有它能用。
        自己用的电脑上写自己的用户名最省事。不改时新建一个专用的用户。
      '';
    };

    listen = mkOption {
      type = types.str;
      default = "127.0.0.1:8080";
      description = "网页界面监听的地址。没有设置 authFile 时，只接受这台机器上的连接。";
    };

    authFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/run/secrets/filestore";
      description = ''
        登录：这个文件的第一行写“用户名:密码”。写路径的字符串，不要写 Nix 的路径，
        否则密码会被复制到谁都能读的 /nix/store 里。只要 root 能读。
      '';
    };

    webdav = mkOption {
      type = types.bool;
      default = false;
      description = "在 /dav/ 下提供 WebDAV。也可以不写，在网页上开关。";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    # 挂载要用带 setuid 的 fusermount3。
    programs.fuse.enable = true;

    users = lib.mkIf (cfg.user == "filestore") {
      users.filestore = {
        isSystemUser = true;
        group = "filestore";
      };
      groups.filestore = { };
    };

    systemd.services.filestore = {
      description = "FileStore";
      wantedBy = [ "multi-user.target" ];
      after = [
        "local-fs.target"
        "network.target"
      ];
      path = [ "/run/wrappers" ];
      environment.FILESTORE_CONFIG_DIR = "/var/lib/filestore/config";
      # 不加 PrivateTmp、ProtectSystem 之类的：它们让服务有自己的一套挂载，它挂载的目录在外面就看不到了。
      serviceConfig = {
        User = cfg.user;
        ExecStart = lib.escapeShellArgs (
          [
            (lib.getExe cfg.package)
            "--db"
            "/var/lib/filestore/fs.db"
            "serve"
            "--listen"
            cfg.listen
          ]
          ++ lib.optional cfg.webdav "--webdav"
          ++ lib.optionals (cfg.authFile != null) [
            "--auth-file"
            "/run/credentials/filestore.service/auth"
          ]
        );
        LoadCredential = lib.mkIf (cfg.authFile != null) [ "auth:${cfg.authFile}" ];
        StateDirectory = "filestore";
        StateDirectoryMode = "0700";
        Restart = "on-failure";
        RestartSec = 5;
        # 让没落盘的数据写完。
        TimeoutStopSec = 120;
      };
    };
  };
}
