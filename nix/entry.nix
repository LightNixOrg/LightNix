# Managed by lnix: this directory is rewritten by `lnix`, do not edit it.
# Settings go in ../lightnix.toml; configuration.nix imports this directory.
{
  lib,
  pkgs,
  ...
}:
let
  lockFile = if builtins.pathExists ../lnix.lock then ../lnix.lock else null;
  lock = if lockFile != null then builtins.fromTOML (builtins.readFile lockFile) else { };
  pinned = builtins.fetchTarball { inherit (lock.nixpkgs) url sha256; };
  isPinned = toString pkgs.path == toString pinned;
in
{
  imports = [
    (import ./nixos {
      toml = ../lightnix.toml;
      lock = lockFile;
    })
  ];

  # With flakes, nixpkgs is pinned by flake.lock instead, and lnix.lock only
  # pins packages at versions.
  config = lib.mkIf (lock ? nixpkgs) {
    # `nix-shell -p` and plain `nixos-rebuild` use the pinned nixpkgs too.
    nix.nixPath = [
      "nixpkgs=${pinned}"
      "nixos-config=${toString ../configuration.nix}"
    ];
    # GitHub tarballs lack .git-revision, which `nixos-version` reads.
    system.nixos.revision = lib.mkIf isPinned (lib.mkDefault lock.nixpkgs.rev);
    warnings = lib.optional (!isPinned) ''
      lightnix: this system is built with nixpkgs from ${toString pkgs.path},
      not the revision ${lock.nixpkgs.rev} pinned in lnix.lock. Use `lnix rebuild`.'';
  };
}
