# Schema IR for NixOS options.
#   nix-instantiate --eval --strict --json nix/schema/nixos.nix --arg nixpkgs <path>
#   ... --arg deferredFile <file containing [<origin>, ...]>   to extract deferred submodules
#   ... --arg configuration /etc/nixos/configuration.nix       to include the
#       options its imports declare; it must import the LightNix library
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  deferredFile ? null,
  configuration ? null,
}:
let
  lib = import (nixpkgs + "/lib");
  eval = import (nixpkgs + "/nixos/lib/eval-config.nix") {
    inherit system;
    modules =
      if configuration == null then
        # The `[lightnix]` table, so that it is part of the schema.
        [ ../nixos/options.nix ]
      else
        [
          configuration
          # Option declarations do not depend on definitions being valid.
          { _module.check = lib.mkForce false; }
        ];
  };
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
