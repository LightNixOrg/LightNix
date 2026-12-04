# Schema IR for NixOS options.
#   nix-instantiate --eval --strict --json nix/schema/nixos.nix --arg nixpkgs <path>
#   ... --arg deferredFile <file containing [<origin>, ...]>   to extract deferred submodules
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  deferredFile ? null,
}:
let
  eval = import (nixpkgs + "/nixos/lib/eval-config.nix") {
    inherit system;
    # The `[lightnix]` table, so that it is part of the schema.
    modules = [ ../nixos/options.nix ];
  };
  inherit (eval.pkgs) lib;
  extractor = import ./extract.nix { inherit lib; };
in
if deferredFile == null then
  extractor.extract {
    inherit (eval) options;
    meta = {
      scope = "nixos";
      inherit system;
      nixpkgsVersion = lib.version;
      nixpkgsRevision = lib.trivial.revisionWithDefault null;
    };
  }
else
  map (
    origin:
    extractor.extractDeferred {
      inherit (eval) options;
      inherit origin;
    }
  ) (builtins.fromJSON (builtins.readFile deferredFile))
