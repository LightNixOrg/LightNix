# The home-manager configuration of home.nix, built with the nixpkgs and
# home-manager pinned in lnix.lock, as `lnix rebuild --user` builds it:
#
#   nix-build lightnix/home/eval.nix -A activationPackage
{
  configuration ? ../../home.nix,
  lock ? if builtins.pathExists ../../lnix.lock then ../../lnix.lock else null,
  # Source trees; otherwise the ones pinned in `lock`, or <nixpkgs> and
  # <home-manager>
  nixpkgs ? null,
  homeManager ? null,
  system ? builtins.currentSystem,
}:
let
  pins = if lock == null then { } else builtins.fromTOML (builtins.readFile lock);
  fetch = pin: builtins.fetchTarball { inherit (pin) url sha256; };
  source =
    given: name: fallback:
    if given != null then
      given
    else if pins ? ${name} then
      fetch pins.${name}
    else
      fallback;
in
import (source homeManager "home-manager" <home-manager> + "/modules") {
  # `nixpkgs.config` of the configuration applies, not ~/.config/nixpkgs.
  pkgs = import (source nixpkgs "nixpkgs" <nixpkgs>) {
    inherit system;
    overlays = [ ];
    config = { };
  };
  inherit configuration;
}
