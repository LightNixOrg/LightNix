# Managed by lnix: this directory is rewritten by `lnix`, do not edit it.
# The development shell of a project's lightnix.toml; ../shell.nix calls it:
#
#   import ./.lightnix { toml = ./lightnix.toml; lock = ./lnix.lock; }
{
  toml ? null,
  files ? [ toml ],
  # nixpkgs source tree; otherwise the one pinned in `lock`, or <nixpkgs>
  nixpkgs ? null,
  # lnix.lock
  lock ? null,
  # An imported nixpkgs, e.g. a flake's
  pkgs ? null,
  system ? builtins.currentSystem,
}:
(import ./project/eval.nix {
  inherit
    files
    nixpkgs
    lock
    pkgs
    system
    ;
}).config.shell
