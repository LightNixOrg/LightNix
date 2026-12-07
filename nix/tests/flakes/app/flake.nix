# A flake with a recipe of its own (lightnix.recipes.toml), for the tests of
# flakes installed as a whole (`app#`).
{
  outputs =
    { self }:
    {
      packages.x86_64-linux.default = derivation {
        system = "x86_64-linux";
        name = "app-from-flake";
        builder = "/bin/sh";
        args = [
          "-c"
          "echo app > $out"
        ];
      };
      nixosModules.default =
        { lib, ... }:
        {
          options.programs.app = {
            enable = lib.mkEnableOption "the app";
            users = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              default = [ ];
            };
          };
        };
    };
}
