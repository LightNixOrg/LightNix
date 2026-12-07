# LightNix for home-manager. In home.nix:
#
#   imports = [ (import /path/to/lightnix/nix/home { toml = ./lightnix.toml; }) ];
#
# Several files may be given with `files = [ ... ]`, as for NixOS.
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
        scope = "home";
        userRecipes = toml'.userRecipes files;
      }
      // toml'.flakeRecipes files lock "home"
    ))
    (toml'.versions lock)
    (toml'.inputs files lock [
      "homeManagerModules"
      "homeModules"
    ])
  ]
  ++ map toml'.module files;
}
