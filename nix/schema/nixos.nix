# Schema IR for NixOS options.
#   nix-instantiate --eval --strict --json nix/schema/nixos.nix --arg nixpkgs <path>
#   ... --arg deferredFile <file containing [<origin>, ...]>   to extract deferred submodules
#   ... --arg configuration /etc/nixos/configuration.nix       to include the
#       options its imports declare; it must import the LightNix library
#   ... --arg flake /etc/nixos --argstr attr <host>            the same for
#       `nixosConfigurations.<host>` of a flake, with the modules flake.nix adds
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  deferredFile ? null,
  configuration ? null,
  flake ? null,
  attr ? null,
}:
let
  lib = import (nixpkgs + "/lib");
  # Option declarations do not depend on definitions being valid.
  noCheck = {
    _module.check = lib.mkForce false;
  };
  eval =
    if flake != null then
      (builtins.getFlake (toString flake)).nixosConfigurations.${attr}.extendModules {
        modules = [ noCheck ];
      }
    else
      import (nixpkgs + "/nixos/lib/eval-config.nix") {
        inherit system;
        modules =
          if configuration == null then
            # The `[lightnix]` table, so that it is part of the schema.
            [ ../nixos/options.nix ]
          else
            [
              configuration
              noCheck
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
