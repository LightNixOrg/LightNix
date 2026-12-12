# Evaluation tests for the NixOS integration. Evaluates to the list of failed
# checks, so an empty list means success:
#   nix-instantiate --eval --strict --read-write-mode --extra-experimental-features "nix-command flakes" \
#     nix/tests/nixos --arg nixpkgs <path>
# (read-write: the tests of lightnix.inputs write files and a flake to the store)
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
}:
let
  lib = import (nixpkgs + "/lib");

  evalWith =
    lock: toml:
    import (nixpkgs + "/nixos/lib/eval-config.nix") {
      inherit system;
      modules = [ (import ../../nixos { inherit toml lock; }) ];
    };
  eval = evalWith null;
  versions = (evalWith ../versions.lock ./versions.toml).config;
  evaluates =
    toml:
    (builtins.tryEval (evalWith ../versions.lock toml).config.system.build.toplevel.drvPath).success;

  basic = eval ./basic.toml;
  desktop = (eval ./desktop.toml).config;

  # lightnix.inputs with ../input as the flake, locked in a generated lnix.lock.
  # (without its context: fromTOML takes no strings that refer to the store)
  inputUrl = "path:" + builtins.unsafeDiscardStringContext "${../input}";
  inputsToml = builtins.toFile "lightnix.toml" ''
    system.stateVersion = "26.05"
    boot.isContainer = true
    fromInput.enable = true
    environment.sessionVariables.TOOL = "''${pkgs.hello}"

    [lightnix]
    packages = ["test#", "test#tool"]

    [lightnix.inputs.test]
    url = "${inputUrl}"
    modules = ["default"]
  '';
  inputsLock = builtins.toFile "lnix.lock" ''
    version = 1
    [inputs.test]
    url = "${inputUrl}"
    locked = "${inputUrl}"
  '';
  withInputs = (evalWith inputsLock inputsToml).config;
  unlocked = (evalWith null inputsToml).config;

  # Flakes installed as a whole (`lnix install <url>`): with a recipe of
  # their own, with one worked out, and of a module only.
  flakeUrl = name: "path:" + builtins.unsafeDiscardStringContext "${../flakes + "/${name}"}";
  flakesToml = builtins.toFile "lightnix.toml" ''
    system.stateVersion = "26.05"
    boot.isContainer = true
    users.users.alice.isNormalUser = true
    environment.persist = ["/var/lib"]

    [lightnix]
    packages = ["app#", "auto#", "persist#"]
    primaryUser = "alice"
    inputs.app = { url = "${flakeUrl "app"}", modules = ["default"] }
    inputs.auto = { url = "${flakeUrl "auto"}", modules = ["default"], caches = true }
    inputs.persist = { url = "${flakeUrl "persist"}", modules = ["default"] }
  '';
  flakesLock = builtins.toFile "lnix.lock" ''
    version = 1
    [inputs.app]
    url = "${flakeUrl "app"}"
    locked = "${flakeUrl "app"}"
    [inputs.auto]
    url = "${flakeUrl "auto"}"
    locked = "${flakeUrl "auto"}"
    substituters = ["https://auto.cachix.org"]
    trustedPublicKeys = ["auto.cachix.org-1:key="]
    [inputs.persist]
    url = "${flakeUrl "persist"}"
    locked = "${flakeUrl "persist"}"
  '';
  withFlakes = (evalWith flakesLock flakesToml).config;
  flakePackages = map (p: p.name) withFlakes.environment.systemPackages;
  ibus = (eval ./ibus.toml).config;

  problems = import ../../cli/check.nix {
    inherit nixpkgs system;
    configuration = {
      imports = [ (import ../../nixos { toml = ./check.toml; }) ];
      networking.hostName = "from-nix";
    };
    toml = ./check.toml;
  };
  found =
    kind: path:
    lib.any (p: p.kind == kind && p.path == path) problems;
  override = eval ./override.toml;
  defaults = (eval ./defaults.toml).config;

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
++ check "allowUnfree allows what a package wraps" (
  b.nixpkgs.config.allowUnfreePredicate { pname = "discord-unwrapped"; }
  && !(b.nixpkgs.config.allowUnfreePredicate { pname = "vscode-unwrapped"; })
)
++ check "packages at versions are installed" (
  lib.elem basic.pkgs.hello versions.environment.systemPackages
)
++ check "packages at versions skip recipes that install a package of their own" (
  !versions.programs.git.enable
)
++ check "packages at versions have the recipe of their name" (
  versions.programs.wireshark.enable && versions.programs.wireshark.package == basic.pkgs.wireshark
)
++ check "a system with packages at versions builds" (evaluates ./versions.toml)
++ check "packages at versions must be in lnix.lock" (!evaluates ./unpinned.toml)
++ check "packages at versions must still be that version" (!evaluates ./drifted.toml)
++ check "no lightnix warnings" (lightnixWarnings basic.config == [ ])
++ check "the system builds" ((builtins.tryEval b.system.build.toplevel.drvPath).success)
++ check "explicit settings win over recipes" (!o.programs.steam.enable)
++ check "recipe = \"plain\" skips the recipe" (
  !o.programs.zsh.enable && has "zsh" o.environment.systemPackages
)
++ check "user recipes apply" (o.environment.variables.LIGHTNIX_GREETING == "hello")
++ check "user recipes keep plain installation by default" (has "hello" o.environment.systemPackages)
++ check "allowUnfree = true" o.nixpkgs.config.allowUnfree
++ check "a value of attrsOf set by the user wins over the recipe's" (
  o.environment.variables.RUST_SRC_PATH == "/custom/src"
)
++ check "a list in attrsOf merges with the recipe's" (
  lib.all (d: lib.elem d (lib.splitString ":" o.environment.variables.LIGHTNIX_DIRS)) [
    "/user"
    "/recipe"
  ]
)
++ check "rustc recipe sets RUST_SRC_PATH, other variables stay" (
  defaults.environment.variables.RUST_SRC_PATH == "${basic.pkgs.rustPlatform.rustLibSrc}"
  && defaults.environment.variables.LIGHTNIX_OWN == "mine"
  && has "rustc" defaults.environment.systemPackages
)
++ check "vscode is a plain package, its extensions writable" (
  !defaults.programs.vscode.enable && has "vscode" defaults.environment.systemPackages
)
++ check "vscode runs the programs its extensions download, natively on Wayland" (
  defaults.programs.nix-ld.enable && defaults.environment.sessionVariables.NIXOS_OZONE_WL == "1"
)
++ check "input methods set NIXOS_OZONE_WL" (desktop.environment.sessionVariables.NIXOS_OZONE_WL == "1")
++ check "nodejs: npm global commands in ~/.local/bin" (
  defaults.programs.npm.enable
  && defaults.programs.npm.package == basic.pkgs.nodejs_22
  && lib.hasInfix "prefix = \${HOME}/.local" defaults.programs.npm.npmrc
  && defaults.environment.localBinInPath
)
++ check "virtualbox: kernel modules and vboxusers" (
  defaults.virtualisation.virtualbox.host.enable && lib.elem "vboxusers" defaults.users.users.alice.extraGroups
)
++ check "openrgb, sunshine and coolercontrol run their services" (
  defaults.services.hardware.openrgb.enable
  && defaults.services.sunshine.enable
  && defaults.services.sunshine.capSysAdmin
  && defaults.services.sunshine.openFirewall
  && defaults.programs.coolercontrol.enable
)
++ check "obs-studio has its virtual camera" (
  defaults.programs.obs-studio.enable && defaults.programs.obs-studio.enableVirtualCamera
)
++ check "AppImages run directly" (defaults.programs.appimage.enable && defaults.programs.appimage.binfmt)
++ check "these recipes install each package once" (
  lib.all (n: lib.count (p: lib.getName p == n) defaults.environment.systemPackages <= 1) [
    "vscode"
    "nodejs"
    "virtualbox"
    "openrgb"
    "sunshine"
    "appimage-run"
  ]
)
++ check "no lightnix warnings with these recipes" (lightnixWarnings defaults == [ ])
++ check "a system with these recipes builds" (
  (builtins.tryEval defaults.system.build.toplevel.drvPath).success
)
++ check "check: unknown options" (
  found "unknown" [
    "networking"
    "hostname"
  ]
  && found "unknown" [
    "users"
    "users"
    "alice"
    "shel"
  ]
)
++ check "check: wrong types, also in lists" (
  found "type" [
    "networking"
    "firewall"
    "enable"
  ]
  && found "type" [
    "networking"
    "firewall"
    "allowedTCPPorts"
    1
  ]
)
++ check "check: missing packages" (
  found "package" [
    "programs"
    "firefox"
    "package"
  ]
  && found "package" [
    "lightnix"
    "packages"
    1
  ]
)
++ check "check: missing recipes" (
  found "recipe" [
    "lightnix"
    "packages"
    2
    "recipe"
  ]
)
++ check "check: recipes that need primaryUser" (
  found "user" [
    "lightnix"
    "packages"
    3
  ]
)
++ check "check: conflicts with other modules" (
  found "conflict" [
    "networking"
    "hostName"
  ]
)
++ check "check: store paths in strings" (
  found "package" [
    "environment"
    "sessionVariables"
    "BAD"
  ]
)
++ check "check: nothing else" (lib.length problems == 10)
++ check "fcitx5 engines set up fcitx5" (
  desktop.i18n.inputMethod.enable
  && desktop.i18n.inputMethod.type == "fcitx5"
  && has "fcitx5-mozc" desktop.i18n.inputMethod.fcitx5.addons
  && has "fcitx5-configtool" desktop.i18n.inputMethod.fcitx5.addons
  && !has "fcitx5-mozc" desktop.environment.systemPackages
)
++ check "ibus engines set up ibus" (
  ibus.i18n.inputMethod.type == "ibus" && has "ibus-mozc" ibus.i18n.inputMethod.ibus.engines
)
++ check "pipewire recipe" (
  desktop.services.pipewire.pulse.enable
  && desktop.services.pipewire.alsa.support32Bit
  && desktop.security.rtkit.enable
)
++ check "zsh plugin recipes" (
  desktop.programs.zsh.autosuggestions.enable
  && lib.hasInfix (builtins.unsafeDiscardStringContext "${basic.pkgs.zsh-powerlevel10k}/share/zsh-powerlevel10k") (
    builtins.unsafeDiscardStringContext desktop.programs.zsh.promptInit
  )
)
++ check "a system with the desktop recipes builds" (
  (builtins.tryEval desktop.system.build.toplevel.drvPath).success
)
++ check "packages with override arguments" (
  lib.elem
    (basic.pkgs.catppuccin-gtk.override {
      accents = [ "blue" ];
      variant = "mocha";
    }).outPath
    (map (p: p.outPath) desktop.environment.systemPackages)
)
++ check "packages of inputs" (
  has "from-input" withInputs.environment.systemPackages
  && has "tool-from-input" withInputs.environment.systemPackages
)
++ check "modules of inputs are imported" withInputs.fromInput.enable
++ check "a flake's own recipe" (
  withFlakes.programs.app.enable
  && withFlakes.programs.app.users == [ "alice" ]
  && !lib.elem "app-from-flake" flakePackages
)
++ check "a recipe worked out for a flake: its module enabled, its package installed" (
  withFlakes.environment.etc.auto.text == "enabled" && lib.elem "auto-from-flake" flakePackages
)
++ check "a flake of a module only installs nothing" (
  withFlakes.environment.persist == [ "/var/lib" ]
  && (builtins.tryEval (builtins.deepSeq flakePackages true)).success
)
++ check "binary caches of flakes" (
  lib.elem "https://auto.cachix.org" withFlakes.nix.settings.substituters
  && lib.elem "auto.cachix.org-1:key=" withFlakes.nix.settings.trusted-public-keys
)
++ check "inputs must be locked" (
  !(builtins.tryEval (builtins.deepSeq unlocked.environment.systemPackages true)).success
)
++ check "service recipes" (
  desktop.services.displayManager.ly.enable
  && desktop.services.udisks2.enable
  && desktop.networking.networkmanager.enable
  && lib.elem "networkmanager" desktop.users.users.alice.extraGroups
)
++ check "\${pkgs.<path>} in strings is a store path, other \${...} are kept" (
  desktop.environment.sessionVariables.PKG_CONFIG_PATH == "${basic.pkgs.openssl.dev}/lib/pkgconfig"
  && desktop.environment.sessionVariables.PLAIN == "$HOME/bin:\${HOME}"
)
