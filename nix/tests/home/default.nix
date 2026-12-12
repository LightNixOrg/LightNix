# Evaluation tests for the home-manager integration. Evaluates to the list
# of failed checks, so an empty list means success:
#   nix-instantiate --eval --strict nix/tests/home --arg nixpkgs <path> --arg homeManager <path>
{
  nixpkgs ? <nixpkgs>,
  homeManager ? <home-manager>,
  system ? builtins.currentSystem,
}:
let
  lib = import (nixpkgs + "/lib");

  evalWith =
    lock: toml:
    import ../../home/eval.nix {
      inherit nixpkgs homeManager system;
      configuration = import ../../home { inherit toml lock; };
    };
  eval = evalWith null;
  versions = (evalWith ../versions.lock ./versions.toml).config;

  basic = eval ./basic.toml;
  b = basic.config;

  problems = import ../../cli/check.nix {
    inherit nixpkgs homeManager system;
    scope = "home";
    configuration = import ../../home { toml = ./check.toml; };
    toml = ./check.toml;
  };
  found = kind: path: lib.any (p: p.kind == kind && p.path == path) problems;

  names = map lib.getName;
  has = name: packages: lib.elem name (names packages);
  vscode = lib.findFirst (p: lib.getName p == "vscode") null b.home.packages;

  check = description: ok: lib.optional (!ok) description;
in
check "packages without a recipe go to home.packages" (
  has "hello" b.home.packages && has "ripgrep" b.home.packages
)
# programs.git installs git itself.
++ check "a recipe with install = false does not add the package again" (
  lib.count (p: lib.getName p == "git") b.home.packages == 1
)
++ check "recipes set options" b.programs.git.enable
++ check "\${user} is home.username" (b.home.sessionVariables.GIT_OWNER == "alice")
++ check "settings of the file apply" (b.home.sessionVariables.EDITOR == "vim")
++ check "rustc recipe sets RUST_SRC_PATH" (
  b.home.sessionVariables.RUST_SRC_PATH == "${basic.pkgs.rustPlatform.rustLibSrc}"
  && has "rustc" b.home.packages
)
++ check "allowed unfree packages evaluate" (
  vscode != null && (builtins.tryEval vscode.drvPath).success
)
++ check "packages at versions are installed" (has "hello" versions.home.packages)
++ check "\${package} of a package at a version is the package" (
  versions.programs.git.enable && lib.getName versions.programs.git.package == "git"
)
++ check "the activation package evaluates" (builtins.tryEval basic.activationPackage.drvPath)
.success
++ check "check finds unknown options" (
  found "unknown" [
    "programs"
    "gti"
  ]
)
++ check "check finds missing packages" (
  found "package" [
    "lightnix"
    "packages"
    1
  ]
)
