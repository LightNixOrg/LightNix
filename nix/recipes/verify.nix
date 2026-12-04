# Checks recipe candidates by enabling each module on its own: does the
# system still evaluate, and does the module install the package itself?
#   nix-instantiate --eval --strict --json nix/recipes/verify.nix \
#     --arg candidatesFile <file containing [{ attr, module }, ...]>
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  candidatesFile,
}:
let
  lib = import (nixpkgs + "/lib");

  verify =
    candidate:
    let
      eval = import (nixpkgs + "/nixos/lib/eval-config.nix") {
        inherit system;
        modules = [
          {
            boot.isContainer = true;
            system.stateVersion = lib.trivial.release;
            nixpkgs.config.allowUnfree = true;
          }
          (lib.setAttrByPath (candidate.module ++ [ "enable" ]) true)
        ];
      };
      inherit (eval) config pkgs;
      package = lib.getAttrFromPath (lib.splitString "." candidate.attr) pkgs;
      result = {
        failedAssertions = map (a: a.message) (lib.filter (a: !a.assertion) config.assertions);
        installs = lib.elem (lib.getName package) (map lib.getName config.environment.systemPackages);
        builds = (builtins.tryEval config.system.build.toplevel.drvPath).success;
      };
      checked = builtins.tryEval (builtins.deepSeq result result);
    in
    if checked.success then checked.value // { evaluates = true; } else { evaluates = false; };
in
map verify (builtins.fromJSON (builtins.readFile candidatesFile))
