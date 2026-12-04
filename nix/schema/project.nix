# Schema IR for the options of a project's development shell; arguments as
# in ./nixos.nix.
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  deferredFile ? null,
}:
let
  lib = import (nixpkgs + "/lib");
  eval = import ../project/eval.nix {
    inherit nixpkgs system;
    files = [ ];
  };
  extractor = import ./extract.nix { inherit lib; };
in
if deferredFile == null then
  extractor.extract {
    inherit (eval) options;
    meta = {
      scope = "project";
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
