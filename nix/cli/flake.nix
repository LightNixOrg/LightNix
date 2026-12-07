# What `lnix install <url>` needs to know about a flake to install it: its
# packages and modules, the modules to import and the recipe that sets it up
# (the flake's own lightnix.recipes.toml, else ../lib/recipes.nix forFlake).
#   nix-instantiate --eval --strict --json --read-write-mode nix/cli/flake.nix \
#     --arg toml ./lightnix.toml --argstr name shojiwm \
#     --argstr locked 'github:bea4dev/ShojiWM/<rev>?narHash=...'
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  # "nixos", "home" or "project"; see ../lib/scopes.nix
  scope ? "nixos",
  # home-manager's source, for the options of home-manager modules
  homeManager ? null,
  toml,
  # The locked flake reference (light-nix inputs.rs)
  locked,
  # The input name it gets
  name,
  # The package asked for (`<url>#<package>`), or "" for the flake itself
  package ? "",
}:
let
  lib = import (nixpkgs + "/lib");
  inherit (builtins)
    attrNames
    elem
    filter
    head
    length
    tryEval
    ;
  read = file: builtins.fromTOML (builtins.readFile file);
  safe =
    default: value:
    let
      r = tryEval value;
    in
    if r.success then r.value else default;
  names = set: if builtins.isAttrs set then attrNames set else [ ];

  flake = builtins.getFlake locked;
  packageSet = flake.packages.${system} or flake.legacyPackages.${system} or { };
  moduleSet =
    if scope == "nixos" then
      flake.nixosModules or { }
    else if scope == "home" then
      flake.homeManagerModules or flake.homeModules or { }
    else
      { };
  modules = names moduleSet;
  wanted = if package == "" then "default" else package;

  # The flake's own recipe for what is installed.
  file = flake.outPath + "/lightnix.recipes.toml";
  own = if scope != "project" && builtins.pathExists file then (read file).${scope} or { } else { };
  ownName = lib.findFirst (key: elem wanted (own.${key}.match or [ "default" ])) null (attrNames own);
  ownRecipe = if ownName == null then null else own.${ownName};

  # The modules to import: those the recipe names, else the one a flake
  # installed as a whole is most likely meant to be used with.
  imports =
    if ownRecipe != null && ownRecipe ? modules then
      ownRecipe.modules
    else if package != "" then
      [ ]
    else if elem "default" modules then
      [ "default" ]
    else if elem name modules then
      [ name ]
    else if length modules == 1 then
      modules
    else
      [ ];

  inherit ((import ../lib/scopes.nix).${scope}) defaultInstall recipeDir;
  recipeLib = import ../lib/recipes.nix { inherit lib defaultInstall; };

  # The options with those modules, for the recipe worked out below.
  imported = map (m: moduleSet.${m}) imports;
  options =
    if scope == "nixos" then
      (import (nixpkgs + "/nixos/lib/eval-config.nix") {
        inherit system;
        modules = imported;
      }).options
    else if homeManager != null then
      (import (homeManager + "/modules") {
        pkgs = import nixpkgs { inherit system; };
        configuration = {
          imports = imported;
          home.username = "lnix";
          home.homeDirectory = "/home/lnix";
          home.stateVersion = "25.05";
        };
      }).options
    else
      (lib.evalModules { modules = imported; }).options;

  recipe =
    if ownRecipe != null then
      {
        source = "flake";
        name = ownName;
        description = ownRecipe.description or null;
        install = ownRecipe.install or defaultInstall;
        set = ownRecipe.set or { };
        suggest = ownRecipe.suggest or [ ];
      }
    else if package != "" || recipeDir == null then
      null
    else
      let
        table = recipeLib.table [
          (read (recipeDir + "/generated.toml"))
          (read (recipeDir + "/curated.toml"))
          ((read toml).lightnix.recipes or { })
        ];
        usable = lib.filterAttrs (_: recipeLib.available options) table;
        auto = recipeLib.forFlake {
          inherit options name;
          modules = imports;
          find = recipeLib.find usable;
        };
      in
      safe null (
        if auto == null then
          null
        else
          {
            source = "auto";
            inherit (auto)
              name
              description
              install
              set
              suggest
              ;
          }
      );
  version = safe null (packageSet.${wanted}.version or null);
  description = safe null (packageSet.${wanted}.meta.description or null);

  # Where the options of the imported modules are, for a flake without a
  # recipe: `environment.persistence`. The modules are evaluated on their
  # own, which most allow for their declarations.
  declared = safe [ ] (
    let
      options =
        (lib.evalModules {
          modules = imported ++ [
            {
              _module.args.pkgs = import nixpkgs { inherit system; };
              _module.check = false;
            }
          ];
        }).options;
      walk =
        prefix: set:
        lib.concatMap (
          n:
          let
            v = set.${n};
            path = prefix ++ [ n ];
          in
          if lib.isOption v || length path == 3 then
            [ (lib.concatStringsSep "." path) ]
          else if builtins.isAttrs v then
            walk path v
          else
            [ ]
        ) (filter (n: n != "_module") (attrNames set));
      paths = lib.take 8 (walk [ ] options);
    in
    builtins.deepSeq paths paths
  );
  recipe' = safe null (builtins.deepSeq recipe recipe);
in
{
  packages = safe [ ] (
    let
      all = names packageSet;
    in
    if length all > 200 then [ ] else all
  );
  hasPackage = safe false (packageSet ? ${wanted});
  inherit
    modules
    imports
    version
    description
    declared
    ;
  recipe =
    if recipe' == null then
      null
    else
      recipe'
      // {
        unfree = [ ];
        needsUser = scope != "home" && lib.hasInfix "\${user}" (builtins.toJSON recipe'.set);
      };
  overlays = names (flake.overlays or { });
}
