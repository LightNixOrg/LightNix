# A flake without a recipe whose module is named after it: installed as a
# whole (`auto#`), lnix enables programs.auto.
{
  outputs =
    { self }:
    {
      packages.x86_64-linux.default = derivation {
        system = "x86_64-linux";
        name = "auto-from-flake";
        builder = "/bin/sh";
        args = [
          "-c"
          "echo auto > $out"
        ];
      };
      nixosModules.default =
        { config, lib, ... }:
        {
          options.programs.auto.enable = lib.mkEnableOption "auto";
          config = lib.mkIf config.programs.auto.enable {
            environment.etc."auto".text = "enabled";
            environment.systemPackages = [ self.packages.x86_64-linux.default ];
          };
        };
    };
}
