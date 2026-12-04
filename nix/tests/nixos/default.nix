# Evaluation tests for the NixOS integration. Evaluates to the list of failed
# checks, so an empty list means success:
#   nix-instantiate --eval --strict nix/tests/nixos --arg nixpkgs <path>
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
}:
let
  lib = import (nixpkgs + "/lib");

  eval =
    toml:
    import (nixpkgs + "/nixos/lib/eval-config.nix") {
      inherit system;
      modules = [ (import ../../nixos { inherit toml; }) ];
    };

  basic = eval ./basic.toml;
  override = eval ./override.toml;

  names = map lib.getName;
  has = name: packages: lib.elem name (names packages);
  lightnixWarnings = config: lib.filter (lib.hasPrefix "lightnix:") config.warnings;

  b = basic.config;
  o = override.config;

  check = description: ok: lib.optional (!ok) description;
in
check "steam recipe enables programs.steam" b.programs.steam.enable
++ check "steam is not also installed as a plain package" (
  !lib.elem basic.pkgs.steam b.environment.systemPackages
)
++ check "packages without a recipe go to systemPackages" (
  has "firefox" b.environment.systemPackages && has "hello" b.environment.systemPackages
)
++ check "fonts go to fonts.packages" (
  has "noto-fonts-cjk-sans" b.fonts.packages
  && lib.elem basic.pkgs.nerd-fonts.fira-code b.fonts.packages
  && !has "noto-fonts-cjk-sans" b.environment.systemPackages
)
++ check "an explicit recipe is used" (
  has "jetbrains-mono" b.fonts.packages && !has "jetbrains-mono" b.environment.systemPackages
)
++ check "generated recipes apply" b.programs.git.enable
++ check "docker recipe enables the daemon" b.virtualisation.docker.enable
++ check "recipe list values merge with the user's" (
  lib.all (g: lib.elem g b.users.users.alice.extraGroups) [
    "wheel"
    "docker"
    "wireshark"
  ]
)
++ check "\${package} is substituted" (b.programs.wireshark.package == basic.pkgs.wireshark)
++ check "\"null\" decodes to null" (b.boot.loader.timeout == null)
++ check "integers decode to floats" (builtins.isFloat b.location.latitude && b.location.latitude == 35.0)
++ check "kernelPackages hint" (
  b.boot.kernelPackages.kernel.version == basic.pkgs.linuxPackages_latest.kernel.version
)
++ check "relative paths resolve against the TOML file" (
  b.users.users.alice.openssh.authorizedKeys.keyFiles == [ ./keys/alice.pub ]
)
++ check "allowUnfree includes the recipe's extra names" (
  b.nixpkgs.config.allowUnfreePredicate basic.pkgs.steam-unwrapped
  && !(b.nixpkgs.config.allowUnfreePredicate basic.pkgs.vscode)
)
++ check "no lightnix warnings" (lightnixWarnings basic.config == [ ])
++ check "the system builds" ((builtins.tryEval b.system.build.toplevel.drvPath).success)
++ check "explicit settings win over recipes" (!o.programs.steam.enable)
++ check "recipe = \"plain\" skips the recipe" (
  !o.programs.zsh.enable && has "zsh" o.environment.systemPackages
)
++ check "user recipes apply" (o.environment.variables.LIGHTNIX_GREETING == "hello")
++ check "user recipes keep plain installation by default" (has "hello" o.environment.systemPackages)
++ check "allowUnfree = true" o.nixpkgs.config.allowUnfree
