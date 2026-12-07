# Evaluates the modules of a project's development shell with the TOML files
# `files`. Arguments as in ../project.nix; `modules` are added as they are.
{
  files,
  nixpkgs ? null,
  lock ? null,
  pkgs ? null,
  system ? builtins.currentSystem,
  modules ? [ ],
}:
let
  readToml = file: builtins.fromTOML (builtins.readFile file);

  source =
    if nixpkgs != null then
      nixpkgs
    else if lock != null && readToml lock ? nixpkgs then
      builtins.fetchTarball { inherit ((readToml lock).nixpkgs) url sha256; }
    else
      <nixpkgs>;
  lib = if pkgs != null then pkgs.lib else import (source + "/lib");

  # nixpkgs is imported before the modules are evaluated, so its config
  # comes from the files directly.
  allowUnfree = map (file: (readToml file).lightnix.allowUnfree or [ ]) files;
  unfreeNames = map (name: lib.last (lib.splitString "." name)) (
    lib.concatLists (builtins.filter builtins.isList allowUnfree)
  );
  config =
    if lib.elem true allowUnfree then
      { allowUnfree = true; }
    else
      {
        # A wrapper and the package it wraps are one package to allow, as
        # in ../lib/install.nix.
        allowUnfreePredicate =
          pkg:
          let
            name = lib.getName pkg;
          in
          lib.elem name unfreeNames || lib.elem (lib.removeSuffix "-unwrapped" name) unfreeNames;
      };
  wantsUnfree = lib.elem true allowUnfree || unfreeNames != [ ];
  imported =
    if pkgs == null then
      import source {
        inherit system config;
        overlays = [ ];
      }
    else if wantsUnfree then
      # The given nixpkgs again, with the unfree packages allowed.
      import pkgs.path {
        inherit (pkgs) overlays;
        localSystem = pkgs.stdenv.hostPlatform;
        config = pkgs.config // config;
      }
    else
      pkgs;
  versions = import ../lib/versions.nix {
    inherit lib lock;
    pkgs = imported;
  };
  inputs = (import ../lib/inputs.nix { inherit files lock; }).flakes;

  tomlModule = file: {
    _file = file;
    imports = [
      (
        { lib, options, ... }:
        let
          decode = import ../lib/decode.nix { inherit lib; };
        in
        {
          config = decode.decodeConfig (decode.context {
            inherit versions inputs;
            pkgs = imported;
            baseDir = dirOf file;
          }) options (readToml file);
        }
      )
    ];
  };
in
lib.evalModules {
  modules = [
    ./options.nix
    ./module.nix
    {
      _module.args = {
        pkgs = imported;
        lightnixVersions = versions;
        lightnixInputs = inputs;
      };
    }
  ]
  ++ map tomlModule files
  ++ modules;
}
