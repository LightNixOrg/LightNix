# lightnix.toml files as modules of NixOS or home-manager.
let
  read = file: builtins.fromTOML (builtins.readFile file);
in
{
  inherit read;

  # Recipes shape the module's definitions, which must not depend on `config`,
  # so they are read from the files directly rather than from the option.
  userRecipes =
    files: builtins.foldl' (acc: file: acc // ((read file).lightnix.recipes or { })) { } files;

  # The packages pinned at a version in `lock` (lnix.lock, or null), as the
  # module argument `lightnixVersions`, so that their nixpkgs revisions are
  # imported once.
  versions = lock: {
    _file = ./toml.nix;
    imports = [
      (
        { lib, pkgs, ... }:
        {
          _module.args.lightnixVersions = import ./versions.nix { inherit lib pkgs lock; };
        }
      )
    ];
  };

  # The definitions of one file; several files merge like any other modules.
  module = file: {
    _file = file;
    imports = [
      (
        {
          lib,
          options,
          pkgs,
          lightnixVersions,
          ...
        }:
        let
          decode = import ./decode.nix { inherit lib; };
        in
        {
          config = decode.decodeConfig (decode.context {
            inherit pkgs;
            baseDir = dirOf file;
            versions = lightnixVersions;
          }) options (read file);
        }
      )
    ];
  };
}
