# LightNix for NixOS. In configuration.nix:
#
#   imports = [ (import /path/to/lightnix/nix/nixos { toml = ./lightnix.toml; }) ];
#
# Several files may be given with `files = [ ... ]`; each one is a separate
# module, so their definitions merge like those of any other modules.
{
  toml ? null,
  files ? [ toml ],
}:
let
  readToml = file: builtins.fromTOML (builtins.readFile file);

  # Recipes shape the module's definitions, which must not depend on `config`,
  # so they are read from the files directly rather than from the option.
  userRecipes = builtins.foldl' (acc: file: acc // ((readToml file).lightnix.recipes or { })) { } files;

  tomlModule = file: {
    _file = file;
    imports = [
      (
        {
          lib,
          options,
          pkgs,
          ...
        }:
        let
          decode = import ../lib/decode.nix { inherit lib; };
        in
        {
          config = decode.decodeConfig (decode.context {
            inherit pkgs;
            baseDir = dirOf file;
          }) options (readToml file);
        }
      )
    ];
  };
in
{
  imports = [
    ./options.nix
    (import ./module.nix { inherit userRecipes; })
  ]
  ++ map tomlModule files;
}
