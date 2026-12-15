{
  # 只用于本地看网页界面和展示页：`nix develop` 后在这个目录里
  #   npm ci && npm run dev -- --host
  # 然后打开 /showcase.html。正式构建仍用 `sh web/build.sh`（容器），不依赖这个文件。
  description = "FileStore web UI development shell";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = [ pkgs.nodejs ];
        };
      });
    };
}
