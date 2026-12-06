# The modules of home-manager with `modules`, for their options: unlike
# home-manager's own entry point, nothing here forces the assertions and
# warnings of the configuration, so options can be read even when its
# definitions are wrong.
{
  # home-manager source tree
  homeManager,
  pkgs,
  modules,
}:
let
  lib = import (homeManager + "/modules/lib/stdlib-extended.nix") pkgs.lib;
in
lib.evalModules {
  modules = modules ++ import (homeManager + "/modules/modules.nix") { inherit lib pkgs; };
  class = "homeManager";
  specialArgs.modulesPath = toString (homeManager + "/modules");
}
