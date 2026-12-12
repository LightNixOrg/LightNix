# Builds the development shell from the options of ./options.nix.
{
  config,
  lib,
  pkgs,
  lightnixVersions,
  lightnixInputs,
  ...
}:
let
  decode = import ../lib/decode.nix { inherit lib; };
  # lnix matches the message `lookup` throws to point at the package in
  # lightnix.toml, as for NixOS (light-nix-core explain.rs).
  packageCtx = decode.context {
    inherit pkgs;
    baseDir = ./.;
    versions = lightnixVersions;
    inputs = lightnixInputs;
    path = [
      "lightnix"
      "packages"
    ];
  };
  # rustc of nixpkgs has no rust-src in its sysroot; RUST_SRC_PATH lets
  # rust-analyzer find the standard library (as the rustc recipe of NixOS
  # and home-manager does). A setting in [env] wins.
  packageName =
    entry: lib.head (lib.splitString "@" (if lib.isString entry then entry else entry.name));
  hasRustc = lib.elem "rustc" (map packageName config.lightnix.packages);
  exports = lib.concatStrings (
    lib.mapAttrsToList (
      name: value: "export ${name}=${lib.escapeShellArg (toString value)}\n"
    ) config.env
  );
in
{
  config.env = lib.mkIf hasRustc {
    RUST_SRC_PATH = lib.mkDefault "${pkgs.rustPlatform.rustLibSrc}";
  };

  config.shell = pkgs.mkShell {
    inherit (config) name inputsFrom;
    packages = map (decode.packageEntry packageCtx) config.lightnix.packages;
    shellHook = exports + config.shellHook;
  };
}
