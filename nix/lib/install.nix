# Installs `lightnix.packages` of NixOS or home-manager (`scope`, see
# ./scopes.nix), applying recipes.
#
# The module system collects definitions by attribute name before any option
# value is known, so the shape of `config` here must not depend on `config`.
# Every available recipe therefore contributes a definition guarded by
# `mkIf`; which packages it applies to is decided inside the option values.
{
  scope,
  userRecipes ? { },
  # What the inputs of installed packages bring (inputs.nix): their recipes,
  # and those installed as a whole (`shojiwm#`).
  flakeRecipes ? { },
  wholeFlakes ? [ ],
}:
{
  config,
  options,
  lib,
  pkgs,
  lightnixVersions,
  lightnixInputs,
  ...
}:
let
  inherit (lib)
    filter
    isList
    isString
    mkIf
    mkMerge
    splitString
    ;

  cfg = config.lightnix;
  inherit ((import ./scopes.nix).${scope}) defaultInstall recipeDir;
  decode = import ./decode.nix { inherit lib; };
  recipeLib = import ./recipes.nix { inherit lib defaultInstall; };

  readToml = file: builtins.fromTOML (builtins.readFile file);

  table = recipeLib.table [
    (readToml (recipeDir + "/generated.toml"))
    (readToml (recipeDir + "/curated.toml"))
    flakeRecipes
    userRecipes
  ];

  usable = lib.filterAttrs (_: recipeLib.available options) table;
  # Recipes worked out for the flakes installed as a whole that bring none
  # (recipes.nix forFlake). Their `install` is a fixed one, so they stay out
  # of the install targets below.
  auto = builtins.listToAttrs (
    lib.concatMap (
      flake:
      let
        recipe = recipeLib.forFlake {
          inherit options;
          inherit (flake) name modules;
          find = recipeLib.find usable;
        };
        own = recipeLib.find usable "${flake.name}#" != null || recipeLib.find usable "${flake.name}#default" != null;
      in
      lib.optional (!own && recipe != null) (lib.nameValuePair recipe.name recipe)
    ) wholeFlakes
  );
  applicable = usable // auto;
  # A package pinned at a version (`nodejs@22`) has the recipe of its name,
  # if the recipe installs that package rather than one of its own.
  recipeOf =
    find: name:
    let
      recipe = find (builtins.head (splitString "@" name));
    in
    if recipe != null && lib.hasInfix "@" name && !recipeLib.keepsVersion recipe then null else recipe;
  findUsable = recipeOf (recipeLib.find applicable);
  findAny = recipeOf (recipeLib.find table);

  # lnix matches the messages thrown here to point at the package in
  # lightnix.toml (light-nix-core explain.rs); keep the wording in step.
  entries = map (
    entry:
    let
      e =
        if isString entry then
          {
            name = entry;
            recipe = null;
          }
        else
          entry;
    in
    e
    // {
      resolved =
        if e.recipe == "plain" then
          null
        else if e.recipe != null then
          applicable.${e.recipe}
            or (throw "lightnix: recipe `${e.recipe}` for package `${e.name}` does not exist or does not apply to this nixpkgs")
        else
          findUsable e.name;
    }
  ) cfg.packages;

  packagesOf = recipeName: map (e: e.name) (filter (e: e.resolved != null && e.resolved.name == recipeName) entries);

  installTarget = e: if e.resolved == null then defaultInstall else e.resolved.install;

  # A flake installed as a whole (`impermanence#`) may only bring modules.
  hasPackage =
    e:
    let
      parts = builtins.match "([^#]+)#(default)?" e.name;
      flake = lightnixInputs.${builtins.head parts} or { };
      system = pkgs.stdenv.hostPlatform.system;
    in
    parts == null || (flake.packages.${system} or { }) ? default || (flake.legacyPackages.${system} or { }) ? default;

  packageCtx = decode.context {
    inherit pkgs;
    baseDir = recipeDir;
    versions = lightnixVersions;
    inputs = lightnixInputs;
    path = [
      "lightnix"
      "packages"
    ];
  };

  installs =
    let
      targets = lib.unique (
        [ defaultInstall ] ++ filter isString (map (r: r.install) (builtins.attrValues usable))
      );
    in
    map (
      target:
      lib.setAttrByPath (splitString "." target) (
        map (decode.packageEntry packageCtx) (filter (e: installTarget e == target && hasPackage e) entries)
      )
    ) targets;

  # Recipe values are defaults, so the user's own settings win. Values that
  # merge (lists, submodules) keep normal priority: a default would be
  # discarded entirely as soon as the user defines the option too. An
  # attribute set of attrsOf merges by name, so the default goes on each of
  # its values instead: the user's RUST_SRC_PATH replaces the recipe's, and
  # their FOO leaves the recipe's other variables in place.
  mergeable =
    type:
    lib.elem type.name [
      "listOf"
      "attrsOf"
      "lazyAttrsOf"
      "submodule"
      "attrs"
    ]
    || (type.name == "nullOr" && mergeable type.nestedTypes.elemType);
  plainAttrs = v: builtins.isAttrs v && !lib.isDerivation v && !(v ? _type);
  asDefault =
    type: value:
    let
      nested = type.nestedTypes or { };
    in
    if lib.elem type.name [ "attrsOf" "lazyAttrsOf" ] && plainAttrs value then
      lib.mapAttrs (_: asDefault nested.elemType) value
    else if type.name == "nullOr" && value != null then
      asDefault nested.elemType value
    else if type.name == "either" then
      asDefault (decode.pickBranch nested.left nested.right value) value
    else if type.name == "coercedTo" then
      asDefault (decode.pickBranch nested.finalType nested.coercedType value) value
    else if mergeable type then
      value
    else
      lib.mkDefault value;
  priority = option: asDefault option.type;

  substitute =
    package:
    let
      user =
        if scope == "home" then
          config.home.username
        else if cfg.primaryUser != null then
          cfg.primaryUser
        else
          throw "lightnix: installing `${package}` needs `lightnix.primaryUser` to be set";
      str =
        s:
        if lib.hasInfix "\${" s then
          builtins.replaceStrings [ "\${package}" "\${user}" ] [
            package
            (if lib.hasInfix "\${user}" s then user else "")
          ] s
        else
          s;
      go =
        v:
        if isString v then
          str v
        else if isList v then
          map go v
        else if builtins.isAttrs v then
          lib.mapAttrs' (name: value: lib.nameValuePair (str name) (go value)) v
        else
          v;
    in
    go;

  recipeDefs = lib.mapAttrsToList (
    name: recipe:
    let
      packages = packagesOf name;
      ctx = decode.context {
        inherit pkgs;
        baseDir = recipeDir;
        versions = lightnixVersions;
        inputs = lightnixInputs;
        wrap = priority;
      };
    in
    mkIf (packages != [ ]) (
      decode.mapOptions (
        c: option: value:
        mkMerge (map (p: decode.decodeOptionValue c option (substitute p value)) packages)
      ) ctx options recipe.set
    )
  ) (lib.filterAttrs (_: r: r.set != { }) applicable);

  unfreeNames = lib.concatMap (
    name:
    let
      recipe = findAny name;
    in
    [ (lib.last (splitString "." name)) ] ++ (if recipe == null then [ ] else recipe.unfree)
  ) (if isList cfg.allowUnfree then cfg.allowUnfree else [ ]);
in
{
  config = mkMerge (
    [
      {
        nixpkgs.config =
          if cfg.allowUnfree == true then
            { allowUnfree = true; }
          else
            mkIf (unfreeNames != [ ]) {
              # A wrapper and the package it wraps (`discord` and
              # `discord-unwrapped`) are one package to allow.
              allowUnfreePredicate =
                pkg:
                let
                  name = lib.getName pkg;
                in
                lib.elem name unfreeNames || lib.elem (lib.removeSuffix "-unwrapped" name) unfreeNames;
            };

        warnings = map (
          e: "lightnix: the recipe for `${e.name}` does not apply to this nixpkgs; installing it as a plain package"
        ) (filter (e: e.recipe == null && e.resolved == null && findAny e.name != null) entries);
      }
    ]
    ++ installs
    ++ recipeDefs
  );
}
