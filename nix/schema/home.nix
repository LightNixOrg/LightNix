# Schema IR for home-manager options; arguments as in ./nixos.nix, and
#   ... --arg homeManager <path>   the home-manager source tree
#   ... --arg configuration ~/.config/home-manager/home.nix
{
  nixpkgs ? <nixpkgs>,
  homeManager ? <home-manager>,
  system ? builtins.currentSystem,
  deferredFile ? null,
  configuration ? null,
}:
let
  lib = import (nixpkgs + "/lib");
  pkgs = import nixpkgs {
    inherit system;
    overlays = [ ];
    config = { };
  };
  inherit (lib.importJSON (homeManager + "/release.json")) release;
  eval = import ../home/modules.nix {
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
          # Option declarations do not depend on definitions being valid.
          { _module.check = lib.mkForce false; }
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
