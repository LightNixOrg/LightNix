# Schema IR for home-manager options; arguments as in ./nixos.nix, and
#   ... --arg homeManager <path>   the home-manager source tree
#   ... --arg configuration ~/.config/home-manager/home.nix
#   ... --arg flake <dir> --argstr attr <name>   `homeConfigurations.<name>`
{
  nixpkgs ? <nixpkgs>,
  homeManager ? <home-manager>,
  system ? builtins.currentSystem,
  deferredFile ? null,
  configuration ? null,
  flake ? null,
  attr ? null,
}:
let
  lib = import (nixpkgs + "/lib");
  pkgs = import nixpkgs {
    inherit system;
    overlays = [ ];
    config = { };
  };
  inherit (lib.importJSON (homeManager + "/release.json")) release;
  # Option declarations do not depend on definitions being valid.
  noCheck = {
    _module.check = lib.mkForce false;
  };
  eval =
    if flake != null then
      (builtins.getFlake (toString flake)).homeConfigurations.${attr}.extendModules {
        modules = [ noCheck ];
      }
    else
      import ../home/modules.nix {
        inherit homeManager pkgs;
        modules = [
          # Defaults of other options are computed from these, and fail without them.
          {
            home = {
              username = lib.mkDefault "user";
              homeDirectory = lib.mkDefault "/home/user";
              stateVersion = lib.mkDefault release;
            };
          }
        ]
        ++ (
          if configuration == null then
            # The `[lightnix]` table, so that it is part of the schema.
            [ ../home/options.nix ]
          else
            [
              configuration
              noCheck
            ]
        );
      };
  extractor = import ./extract.nix { inherit lib; };
in
if deferredFile == null then
  extractor.extract {
    inherit (eval) options;
    meta = {
      scope = "home";
      inherit system;
      nixpkgsVersion = lib.version;
      nixpkgsRevision = lib.trivial.revisionWithDefault null;
      homeManagerRelease = release;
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
