# A flake for the tests of `lightnix.inputs`, without inputs of its own.
{
  outputs =
    { self }:
    let
      package =
        system: name:
        derivation {
          inherit system name;
          builder = "/bin/sh";
          args = [
            "-c"
            "echo ${name} > $out"
          ];
        };
    in
    {
      packages.x86_64-linux = {
        default = package "x86_64-linux" "from-input";
        tool = package "x86_64-linux" "tool-from-input";
      };
      nixosModules.default =
        { lib, ... }:
        {
          options.fromInput.enable = lib.mkEnableOption "an option of a module of an input";
        };
    };
}
