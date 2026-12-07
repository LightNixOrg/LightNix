# Recipe tables: how a package listed in `lightnix.packages` is installed.
#
# A recipe is a TOML table:
#   match      = ["steam"]                 attribute paths it applies to
#   matchRegex = ["nerd-fonts\\..*"]       POSIX ERE, whole attribute path
#   install    = "fonts.packages"          option the package is added to;
#                                          false when `set` installs it already
#                                          (default: `defaultInstall`, e.g.
#                                          environment.systemPackages)
#   set.programs.steam.enable = true       option definitions, in lightnix TOML;
#                                          "${package}" and "${user}" are
#                                          substituted below option names
#   unfree     = ["steam-unwrapped"]       extra package names to allow when
#                                          the package is in lightnix.allowUnfree
#   suggest    = ["services.foo.enable"]   options to offer (CLI only)
#
# Tables are layered (generated < curated < flakes' own < user); a later
# layer replaces a recipe of the same name and wins when several recipes
# match a package. Flakes bring theirs in lightnix.recipes.toml (inputs.nix).
{
  lib,
  defaultInstall ? "environment.systemPackages",
}:
let
  inherit (builtins) match;
  inherit (lib)
    any
    attrValues
    findFirst
    sort
    ;

  normalize = layer: name: recipe: {
    inherit name layer;
    description = recipe.description or null;
    match = recipe.match or [ ];
    matchRegex = recipe.matchRegex or [ ];
    install = recipe.install or defaultInstall;
    set = recipe.set or { };
    unfree = recipe.unfree or [ ];
    suggest = recipe.suggest or [ ];
  };
in
rec {
  # Merges recipe layers, lowest priority first.
  table =
    layers:
    builtins.foldl' (acc: layer: acc // lib.mapAttrs (normalize layer.index) layer.recipes) { } (
      lib.imap0 (index: recipes: { inherit index recipes; }) layers
    );

  byPriority = recipes: sort (a: b: a.layer > b.layer) (attrValues recipes);

  # Whether every option a recipe touches exists in `options` (the recipe
  # applies to this nixpkgs).
  available =
    options: recipe:
    let
      declared = path: lib.hasAttrByPath path options && lib.isOption (lib.getAttrFromPath path options);
      setDeclared =
        opts: set:
        lib.all (
          name:
          opts ? ${name}
          && (lib.isOption opts.${name} || (builtins.isAttrs set.${name} && setDeclared opts.${name} set.${name}))
        ) (builtins.attrNames set);
    in
    setDeclared options recipe.set
    && (recipe.install == false || declared (lib.splitString "." recipe.install));

  # Whether `recipe` installs the very package it is given, as a package at a
  # version must be: it puts it somewhere or sets it as `${package}`, rather
  # than enabling a module that installs its own (light-nix-cli manage.rs).
  keepsVersion =
    recipe: recipe.install != false || lib.hasInfix "\${package}" (builtins.toJSON recipe.set);

  # Whether installing a package with `recipe` needs `lightnix.primaryUser`.
  needsUser = recipe: lib.hasInfix "\${user}" (builtins.toJSON recipe.set);

  # The recipe for a flake installed as a whole (`shojiwm#`, by `lnix install
  # <url>`) that brings none of its own (inputs.nix), or null:
  #   - with modules of it imported, the `enable` of the module named after
  #     it (programs.<name>, services.<name>, ...), which installs it;
  #   - without, nixpkgs' recipe of the name if that one installs the very
  #     package it is given (a font: fonts.packages).
  # `find` is that of the usable recipes.
  forFlake =
    {
      options,
      find,
      name,
      modules,
    }:
    let
      declared = path: lib.hasAttrByPath path options && lib.isOption (lib.getAttrFromPath path options);
      enable = lib.findFirst declared null [
        [ "programs" name "enable" ]
        [ "services" name "enable" ]
        [ "wayland" "windowManager" name "enable" ]
        [ name "enable" ]
      ];
      nixpkgs = find name;
      auto = recipe: {
        name = "${name}#~auto";
        layer = -1;
        description = null;
        match = [
          "${name}#"
          "${name}#default"
        ];
        matchRegex = [ ];
        unfree = [ ];
        suggest = [ ];
      } // recipe;
    in
    if modules != [ ] then
      if enable == null then
        null
      else
        auto {
          description = "enables ${lib.concatStringsSep "." (lib.init enable)}, the module of the flake";
          install = false;
          set = lib.setAttrByPath enable true;
        }
    else if nixpkgs != null && keepsVersion nixpkgs then
      auto { inherit (nixpkgs) description install set unfree suggest; }
    else
      null;

  # The recipe for a package attribute path, or null.
  find =
    recipes:
    let
      ordered = byPriority recipes;
      # listToAttrs keeps the first occurrence, i.e. the highest layer.
      exact = builtins.listToAttrs (
        lib.concatMap (r: map (m: lib.nameValuePair m r) r.match) ordered
      );
      patterned = builtins.filter (r: r.matchRegex != [ ]) ordered;
    in
    package:
    exact.${package}
      or (findFirst (r: any (re: match re package != null) r.matchRegex) null patterned);
}
