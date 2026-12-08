{
  description = "LightNix: NixOS configured with lightnix.toml and the lnix command";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      lib = nixpkgs.lib;
      forAllSystems = lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
      ];
    in
    {
      # `nix run github:LightNixOrg/LightNix -- init` sets up a configuration;
      # `lnix init` installs lnix into it from here (`lightnix#` in
      # lightnix.packages), so that `lnix update` updates it.
      packages = forAllSystems (system: rec {
        lnix = nixpkgs.legacyPackages.${system}.callPackage ./package.nix { };
        default = lnix;
      });

      apps = forAllSystems (system: {
        default = {
          type = "app";
          program = lib.getExe self.packages.${system}.lnix;
          meta.description = "lnix, the command of LightNix";
        };
      });

      overlays.default = final: _: {
        lnix = final.callPackage ./package.nix { };
      };
    };
}
