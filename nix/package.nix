# 网页界面和程序一起构建。依赖都按仓库里的锁文件取，换了依赖不用改这里。
{
  lib,
  buildNpmPackage,
  importNpmLock,
  rustPlatform,
}:
let
  version = "0-unstable";
  fs = lib.fileset;

  ui = buildNpmPackage {
    pname = "filestore-ui";
    inherit version;
    src = fs.toSource {
      root = ../web/ui;
      fileset = fs.difference ../web/ui (
        fs.unions [
          (fs.maybeMissing ../web/ui/node_modules)
          (fs.maybeMissing ../web/ui/dist)
        ]
      );
    };
    npmDeps = importNpmLock { npmRoot = ../web/ui; };
    npmConfigHook = importNpmLock.npmConfigHook;
    installPhase = "install -Dm644 dist/index.html $out/index.html";
  };
in
rustPlatform.buildRustPackage {
  pname = "filestore";
  inherit version;
  src = fs.toSource {
    root = ../.;
    fileset = fs.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../LICENSE
      ../licenses/THIRD-PARTY-LICENSES.txt
      (fs.difference ../crates (fs.maybeMissing ../crates/web/assets))
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  # nixpkgs 默认改用系统的 SQLite 和 zstd；这里用随源码带着的，和测试时是同一版。
  preBuild = ''
    install -Dm644 ${ui}/index.html crates/web/assets/index.html
    unset LIBSQLITE3_SYS_USE_PKG_CONFIG ZSTD_SYS_USE_PKG_CONFIG
  '';
  cargoBuildFlags = [
    "-p"
    "filestore-cli"
    "-p"
    "filestore-driver-rclone"
  ];
  # 测试在 CI 的别的任务里跑：它们要 FUSE、别的程序，构建的沙盒里没有。
  doCheck = false;

  # rclone 驱动要由用户放进自己的驱动目录并启用。
  postInstall = ''
    drivers=$out/share/filestore/drivers/rclone
    install -Dm644 -t $drivers crates/driver-rclone/driver.json
    mv $out/bin/filestore-driver-rclone $drivers/
    install -Dm644 -t $out/share/doc/filestore LICENSE licenses/THIRD-PARTY-LICENSES.txt
  '';

  meta = {
    description = "把多个存储位置合成一个文件系统";
    homepage = "https://github.com/xinxiaotech/FileStore";
    license = lib.licenses.mit;
    mainProgram = "filestore";
    platforms = lib.platforms.linux;
  };
}
