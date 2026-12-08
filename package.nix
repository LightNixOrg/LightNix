# lnix, the command of LightNix. The Nix library it writes next to
# lightnix.toml (nix/) is part of the binary.
{
  lib,
  rustPlatform,
  pkg-config,
  aws-lc,
}:
let
  cargo = builtins.fromTOML (builtins.readFile ./Cargo.toml);
in
rustPlatform.buildRustPackage {
  pname = "lnix";
  inherit (cargo.workspace.package) version;

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./nix
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;

  # The cryptography of rustls (HTTPS of ureq), which nixpkgs links from
  # its own package.
  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ aws-lc ];

  # lnix runs nix, nixos-rebuild and git of the system it manages, so that
  # they are the versions the system has: they are not part of the package.

  meta = {
    description = "NixOS configured with lightnix.toml and pacman-like commands";
    homepage = "https://github.com/LightNixOrg/LightNix";
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "lnix";
    platforms = lib.platforms.linux;
  };
}
