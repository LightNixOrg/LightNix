# Options of a project's lightnix.toml: what its development shell provides.
{ lib, ... }:
let
  inherit (lib) mkOption types;
in
{
  options = {
    lightnix = {
      packages = mkOption {
        type = types.listOf (
          types.either types.str (
            types.submodule {
              options.name = mkOption {
                type = types.str;
                description = "Attribute path of the package in nixpkgs.";
              };
              options.override = mkOption {
                type = types.attrsOf types.anything;
                default = { };
                description = ''
                  Arguments of the package's `.override`, as
                  `lnix install --with variant=mocha` sets them.
                '';
              };
            }
          )
        );
        default = [ ];
        example = [
          "nodejs"
          "python3"
          "python3Packages.requests"
        ];
        description = ''
          Packages available in the shell, as attribute paths into nixpkgs.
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
            };
          }
        );
        default = { };
        description = ''
          Flakes to take packages from, added with
          `lnix input add <name> <url>`. Their packages are written
          `<name>#<package>`, e.g. `ags#agsFull`.
        '';
      };

      allowUnfree = mkOption {
        type = types.either types.bool (types.listOf types.str);
        default = [ ];
        example = [ "terraform" ];
        description = ''
          Unfree packages to allow, as attribute paths into nixpkgs, or `true`
          to allow all of them.
        '';
      };
    };

    name = mkOption {
      type = types.str;
      default = "lightnix-shell";
      description = "Name of the shell, shown by nix-shell in the prompt of `--pure` shells.";
    };

    env = mkOption {
      type = types.attrsOf (
        types.oneOf [
          types.str
          types.int
          types.bool
        ]
      );
      default = { };
      example = {
        RUST_LOG = "debug";
        DATABASE_URL = "postgres://localhost/app";
      };
      description = ''
        Environment variables of the shell. `true` becomes `1` and `false`
        an empty value.
      '';
    };

    shellHook = mkOption {
      type = types.lines;
      default = "";
      example = "echo 'Welcome to the project'";
      description = "Bash commands run when entering the shell, after the variables of {option}`env` are set.";
    };

    inputsFrom = mkOption {
      type = types.listOf types.package;
      default = [ ];
      example = [ "hello" ];
      description = ''
        Packages whose build dependencies the shell provides, to work on
        them or on projects built the same way.
      '';
    };

    shell = mkOption {
      type = types.package;
      readOnly = true;
      internal = true;
      description = "The development shell.";
    };
  };
}
