module: {
  name = "filestore";
  nodes.machine = {
    imports = [ module ];
    # 默认的盘比内置的保留空间还小，写不进去。
    virtualisation.diskSize = 4096;
    users.users.user = {
      isNormalUser = true;
      uid = 1000;
    };
    environment.etc."filestore-login" = {
      text = "me:secret";
      mode = "0400";
    };
    services.filestore = {
      enable = true;
      user = "user";
      authFile = "/etc/filestore-login";
    };
  };
  testScript = ''
    api = "http://127.0.0.1:8080/api"
    ask = "curl -sf -u me:secret -H 'X-Requested-With: filestore'"
    fs = "sudo -u user filestore --db /var/lib/filestore/fs.db"

    machine.wait_for_unit("filestore")
    machine.wait_for_open_port(8080)

    with subtest("没有登录的进不来，登录了可以创建文件系统"):
        machine.fail(f"curl -sf {api}/setup")
        machine.succeed(f"{ask} {api}/setup | grep '\"needed\":true'")
        machine.succeed(f"{ask} -X POST '{api}/setup/create?tile_size=4194304'")
        machine.wait_until_succeeds(f"{ask} {api}/status")

    with subtest("存储位置和自动挂载"):
        machine.succeed("install -d -o user /srv/disk /srv/files")
        machine.succeed(f"{fs} location add disk --driver local-dir -c path=/srv/disk --enable")
        machine.succeed(f"{fs} mount /srv/files --auto-mount")
        machine.succeed("sudo -u user sh -c 'echo hello > /srv/files/a.txt && sync /srv/files/a.txt'")

    with subtest("重启之后不登录也在，挂载和数据都还在"):
        machine.shutdown()
        machine.start()
        machine.wait_until_succeeds("sudo -u user grep hello /srv/files/a.txt")

    with subtest("登记系统服务用升级之后还在的路径"):
        machine.succeed("systemctl stop filestore")
        machine.fail("mountpoint -q /srv/files")
        machine.succeed("loginctl enable-linger user")
        user = "sudo -u user XDG_RUNTIME_DIR=/run/user/1000"
        machine.wait_until_succeeds(f"{user} systemctl --user is-active default.target")
        machine.succeed(f"{user} filestore fs create")
        machine.succeed(f"{user} filestore service install")
        machine.succeed(
            "grep '\"/run/current-system/sw/bin/filestore\"' ~user/.config/systemd/user/filestore.service"
        )
        machine.succeed(f"{user} filestore service uninstall")
  '';
}
