# LightNix for NixOS. In configuration.nix:
#
#   imports = [ (import /path/to/lightnix/nix/nixos { toml = ./lightnix.toml; }) ];
#
# Several files may be given with `files = [ ... ]`; each one is a separate
# module, so their definitions merge like those of any other modules.
{
  toml ? null,
  files ? [ toml ],
  # lnix.lock, for packages pinned at a version (`nodejs@22`)
  lock ? null,
}:
let
  toml' = import ../lib/toml.nix;
in
{
  imports = [
    ./options.nix
    (import ../lib/install.nix (
      {
        scope = "nixos";
        userRecipes = toml'.userRecipes files;
      }
      // toml'.flakeRecipes files lock "nixos"
    ))
    (toml'.versions lock)
    (toml'.inputs files lock [ "nixosModules" ])
    (toml'.caches files lock)
  ]
  ++ map toml'.module files;
}
