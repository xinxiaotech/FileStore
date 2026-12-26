{
  description = "FileStore：把多个存储位置合成一个文件系统";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      each = nixpkgs.lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
      ];
      pkgs = system: nixpkgs.legacyPackages.${system};
    in
    {
      packages = each (system: {
        default = (pkgs system).callPackage ./nix/package.nix { };
      });

      nixosModules.default =
        { pkgs, lib, ... }:
        {
          imports = [ ./nix/module.nix ];
          services.filestore.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };

      # 在虚拟机里真的启动、重启一遍。
      checks = each (system: {
        module = (pkgs system).testers.runNixOSTest (import ./nix/test.nix self.nixosModules.default);
      });

      formatter = each (system: (pkgs system).nixfmt-tree);
    };
}
