# Option declarations of the `[lightnix]` table of NixOS or home-manager
# (`scope`, see ./scopes.nix). Kept separate from the implementation so that
# the schema extractor can include them on their own.
{ scope }:
{ lib, ... }:
let
  inherit (lib) mkOption types;
  inherit ((import ./scopes.nix).${scope}) defaultInstall;
  nixos = scope == "nixos";
in
{
  options.lightnix = {
    packages = mkOption {
      type = types.listOf (
        types.either types.str (
          types.submodule {
            options = {
              name = mkOption {
                type = types.str;
                description = "Attribute path of the package in nixpkgs.";
              };
              recipe = mkOption {
                type = types.nullOr types.str;
                default = null;
                description = ''
                  Recipe to install the package with, instead of the one chosen
                  automatically. `"plain"` adds it to
                  {option}`${defaultInstall}` without a recipe.
                '';
              };
              override = mkOption {
                type = types.attrsOf types.anything;
                default = { };
                example = {
                  variant = "mocha";
                  accents = [ "blue" ];
                };
                description = ''
                  Arguments of the package's `.override`, as
                  `lnix install --with variant=mocha` sets them.
                '';
              };
            };
          }
        )
      );
      default = [ ];
      example =
        if nixos then
          [
            "firefox"
            "steam"
            "nerd-fonts.fira-code"
          ]
        else
          [
            "ripgrep"
            "nerd-fonts.fira-code"
          ];
      description =
        if nixos then
          ''
            Packages to install, as attribute paths into nixpkgs. Packages with a
            recipe are installed the way it says (e.g. `steam` enables
            {option}`programs.steam.enable`, fonts go to
            {option}`fonts.packages`); everything else is added to
            {option}`environment.systemPackages`. Settings a recipe makes are
            defaults: setting the same option yourself takes precedence.
          ''
        else
          ''
            Packages to install, as attribute paths into nixpkgs; they are added
            to {option}`home.packages` unless a recipe of
            {option}`lightnix.recipes` says otherwise.
          '';
    };

    inputs = mkOption {
      type = types.attrsOf (
        types.submodule {
          options = {
            url = mkOption {
              type = types.str;
              example = "github:aylur/ags";
              description = "Flake reference of the input; lnix.lock pins its revision.";
            };
            modules = mkOption {
              type = types.listOf types.str;
              default = [ ];
              example = [ "default" ];
              description = ''
                Modules of the flake to import, by their names in its
                `nixosModules` (NixOS) or `homeManagerModules` / `homeModules`
                (home-manager).
              '';
            };
            caches = mkOption {
              type = types.bool;
              default = false;
              description = ''
                Whether to use the binary caches the `nixConfig` of the
                flake names (NixOS), as lnix.lock records them; `lnix
                install <url>` asks.
              '';
            };
          };
        }
      );
      default = { };
      description = ''
        Flakes to take packages (and modules) from, added with
        `lnix input add <name> <url>` or `lnix install <url>`. Their packages
        are written `<name>#<package>`, e.g. `ags#agsFull`; the flake itself
        `<name>#`.
      '';
    };

    allowUnfree = mkOption {
      type = types.either types.bool (types.listOf types.str);
      default = [ ];
      example = [ "steam" ];
      description = ''
        Unfree packages to allow, as attribute paths into nixpkgs, or `true`
        to allow all of them.
      '';
    };

    recipes = mkOption {
      type = types.attrsOf (
        types.submodule {
          options = {
            description = mkOption {
              type = types.nullOr types.str;
              default = null;
              description = "What the recipe does, shown before installing.";
            };
            match = mkOption {
              type = types.listOf types.str;
              default = [ ];
              description = "Package attribute paths the recipe applies to.";
            };
            matchRegex = mkOption {
              type = types.listOf types.str;
              default = [ ];
              description = "POSIX extended regular expressions matched against the whole attribute path.";
            };
            install = mkOption {
              type = types.either (types.enum [ false ]) types.str;
              default = defaultInstall;
              description = ''
                Option the package is added to, or `false` when the settings
                in `set` install it already.
              '';
            };
            set = mkOption {
              type = types.attrsOf types.anything;
              default = { };
              description = ''
                Option settings, written like the rest of this file. In
                values and attribute names below an option, `''${package}` is
                replaced by the package and `''${user}` by
                ${if nixos then "{option}`lightnix.primaryUser`" else "{option}`home.username`"}.
              '';
            };
            unfree = mkOption {
              type = types.listOf types.str;
              default = [ ];
              description = "Additional package names to allow when the package is in {option}`lightnix.allowUnfree`.";
            };
            suggest = mkOption {
              type = types.listOf types.str;
              default = [ ];
              description = "Options to suggest when installing the package.";
            };
          };
        }
      );
      default = { };
      description = ''
        Additional recipes, taking precedence over the built-in ones. They are
        read from the TOML file directly, so definitions made in Nix modules
        have no effect.
      '';
    };
  }
  // lib.optionalAttrs nixos {
    primaryUser = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "alice";
      description = ''
        The main user of this machine. Recipes use it for per-user settings,
        such as adding the user to the `docker` group.
      '';
    };
  };
}
