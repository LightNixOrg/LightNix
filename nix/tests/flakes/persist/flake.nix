# A flake of a module only (like impermanence): installed as a whole
# (`persist#`), it imports the module and installs nothing.
{
  outputs =
    { self }:
    {
      nixosModules.default =
        { lib, ... }:
        {
          options.environment.persist = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
          };
        };
    };
}
