# Option declarations of the `[lightnix]` table. Kept separate from the
# implementation so that the schema extractor can include them on their own.
{ lib, ... }:
let
  inherit (lib) mkOption types;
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
                  {option}`environment.systemPackages` without a recipe.
                '';
              };
            };
          }
        )
      );
      default = [ ];
      example = [
        "firefox"
        "steam"
        "nerd-fonts.fira-code"
      ];
      description = ''
        Packages to install, as attribute paths into nixpkgs. Packages with a
        recipe are installed the way it says (e.g. `steam` enables
        {option}`programs.steam.enable`, fonts go to
        {option}`fonts.packages`); everything else is added to
        {option}`environment.systemPackages`. Settings a recipe makes are
        defaults: setting the same option yourself takes precedence.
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

    primaryUser = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "alice";
      description = ''
        The main user of this machine. Recipes use it for per-user settings,
        such as adding the user to the `docker` group.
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
              default = "environment.systemPackages";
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
                {option}`lightnix.primaryUser`.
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
  };
}
