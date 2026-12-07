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

  # The flakes of `lightnix.inputs` (./inputs.nix), as the module argument
  # `lightnixInputs`, and the modules of theirs to import, found in the
  # first of the attributes `sets` a flake has.
  inputs =
    files: lock: sets:
    let
      inputs = import ./inputs.nix { inherit files lock; };
    in
    {
      _file = ./toml.nix;
      imports = inputs.modules sets;
      _module.args.lightnixInputs = inputs.flakes;
    };

  # The arguments of ./install.nix for what the inputs of installed packages
  # bring to `scope`: their recipes, and those installed as a whole.
  flakeRecipes =
    files: lock: scope:
    let
      inputs = import ./inputs.nix { inherit files lock; };
    in
    {
      flakeRecipes = inputs.recipes scope;
      wholeFlakes = inputs.whole;
    };

  # The binary caches of the inputs that may use theirs (NixOS).
  caches =
    files: lock:
    let
      inherit (import ./inputs.nix { inherit files lock; }) caches;
    in
    {
      _file = ./toml.nix;
      config =
        if caches.substituters == [ ] then
          { }
        else
          {
            nix.settings.substituters = caches.substituters;
            nix.settings.trusted-public-keys = caches.trustedPublicKeys;
          };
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
          lightnixInputs,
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
            inputs = lightnixInputs;
          }) options (read file);
        }
      )
    ];
  };
}
