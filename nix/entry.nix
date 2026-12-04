# Managed by lnix: this directory is rewritten by `lnix`, do not edit it.
# Settings go in ../lightnix.toml; configuration.nix imports this directory.
{
  lib,
  pkgs,
  ...
}:
let
  lockFile = ../lnix.lock;
  lock = if builtins.pathExists lockFile then builtins.fromTOML (builtins.readFile lockFile) else null;
  pinned = builtins.fetchTarball { inherit (lock.nixpkgs) url sha256; };
  isPinned = toString pkgs.path == toString pinned;
in
{
  imports = [ (import ./nixos { toml = ../lightnix.toml; }) ];

  # Without a lock (flakes), nixpkgs is pinned by flake.lock instead.
  config = lib.mkIf (lock != null) {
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
