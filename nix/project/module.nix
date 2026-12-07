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
  exports = lib.concatStrings (
    lib.mapAttrsToList (
      name: value: "export ${name}=${lib.escapeShellArg (toString value)}\n"
    ) config.env
  );
in
{
  config.shell = pkgs.mkShell {
    inherit (config) name inputsFrom;
    packages = map (decode.packageEntry packageCtx) config.lightnix.packages;
    shellHook = exports + config.shellHook;
  };
}
