# Every problem in lightnix.toml that can be found without building, so that
# lnix reports them together instead of one per rebuild (Nix stops at the
# first error). Walks the TOML against the declared options the way
# ../lib/decode.nix does, and returns problems as data:
#   { kind = "unknown";  path; siblings; }   not an option
#   { kind = "group";    path; examples; }   a group of options set to a value
#   { kind = "type";     path; expected; }   value of the wrong type
#   { kind = "package";  path; name; siblings; }   not an attribute of nixpkgs
#   { kind = "recipe";   path; package; recipe; }  no such recipe
#   { kind = "user";     path; package; }    recipe needs lightnix.primaryUser
#   { kind = "conflict"; path; others; }     a single value set elsewhere too;
#                                            others = [ { file; value; } ]
# `path` is a list of names and list indices.
#
#   nix-instantiate --eval --strict --json nix/cli/check.nix \
#     --arg configuration /etc/nixos/configuration.nix --arg toml /etc/nixos/lightnix.toml
#
# Option types are only checked as far as they can be without evaluating the
# configuration: values that fit the type as written or after LightNix's
# conversions pass, and checks that throw are skipped.
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  # "nixos", "home" (home-manager) or "project" (the development shell of
  # a project); see ../lib/scopes.nix
  scope ? "nixos",
  # configuration.nix or home.nix, for options declared by its imports
  configuration ? null,
  # home-manager source tree (home)
  homeManager ? null,
  # A flake (its directory) to take the configuration from instead, with
  # the modules flake.nix adds: `nixosConfigurations.<attr>` (nixos) or
  # `homeConfigurations.<attr>` (home)
  flake ? null,
  attr ? null,
  toml,
}:
let
  inherit (builtins)
    attrNames
    isAttrs
    isList
    isString
    tryEval
    ;

  lib = import (nixpkgs + "/lib");
  # Without the check for undeclared definitions, which would throw the
  # first of the problems this file is about.
  noCheck = {
    _module.check = lib.mkForce false;
  };
  flakeSource = if flake == null then null else builtins.getFlake (toString flake);
  # Files of a flake are evaluated from its copy in the store; their
  # locations are shown in the flake's own directory.
  localFile =
    file:
    let
      s = toString file;
      store = toString flakeSource.outPath;
    in
    if flakeSource != null && lib.hasPrefix (store + "/") s then
      toString flake + lib.removePrefix store s
    else
      s;
  eval =
    if flakeSource != null && scope == "nixos" then
      flakeSource.nixosConfigurations.${attr}.extendModules { modules = [ noCheck ]; }
    else if flakeSource != null && scope == "home" then
      flakeSource.homeConfigurations.${attr}.extendModules { modules = [ noCheck ]; }
    else if scope == "project" then
      import ../project/eval.nix {
        inherit nixpkgs system;
        files = [ toml ];
        modules = [ noCheck ];
      }
    else if scope == "home" then
      import ../home/modules.nix {
        inherit homeManager pkgs;
        modules = [
          configuration
          noCheck
        ];
      }
    else
      import (nixpkgs + "/nixos/lib/eval-config.nix") {
        inherit system;
        modules = [
          configuration
          noCheck
        ];
      };
  inherit (eval) options;

  # Attribute existence does not depend on the configuration, and this keeps
  # problems in it (such as a bad allowUnfree) out of the way.
  pkgs = import nixpkgs {
    inherit system;
    overlays = [ ];
    config = {
      allowUnfree = true;
      allowBroken = true;
      allowUnsupportedSystem = true;
      allowInsecurePredicate = _: true;
    };
  };

  inherit ((import ../lib/scopes.nix).${scope}) defaultInstall recipeDir;
  decode = import ../lib/decode.nix { inherit lib; };
  recipeLib = import ../lib/recipes.nix { inherit lib defaultInstall; };
  readToml = file: builtins.fromTOML (builtins.readFile file);
  settings = readToml toml;

  # A check that throws finds nothing rather than failing the whole run.
  safely =
    problems:
    let
      r = tryEval (builtins.deepSeq problems problems);
    in
    if r.success then r.value else [ ];

  problem = kind: path: attrs: [ ({ inherit kind path; } // attrs) ];

  typeProblem =
    path: type:
    let
      description = tryEval type.description;
    in
    problem "type" path { expected = if description.success then description.value else type.name; };

  # Attribute access can throw (removed packages are aliases to `throw`).
  resolve =
    attrPath:
    let
      r = tryEval (lib.attrByPath attrPath null pkgs);
    in
    if r.success then r.value else null;

  checkPackage =
    path: name:
    let
      attrPath = lib.splitString "." (lib.removePrefix "pkgs." name);
      parent = lib.init attrPath;
      set = if parent == [ ] then pkgs else resolve parent;
      siblings =
        if isAttrs set && !lib.isDerivation set then
          map (n: lib.concatStringsSep "." (parent ++ [ n ])) (attrNames set)
        else
          [ ];
    in
    # Packages pinned at a version (`nodejs@22`) are lnix's to check, against
    # lnix.lock, and so are packages of inputs (`ags#agsFull`).
    if lib.hasInfix "@" name || lib.hasInfix "#" name || resolve attrPath != null then
      [ ]
    else
      problem "package" path { inherit name siblings; };

  # Definitions `value` for the options in `options`; names that are not
  # options are problems unless the options take free-form settings.
  checkOptions =
    path: options: freeform: value:
    lib.concatLists (
      lib.mapAttrsToList (
        name: v:
        let
          p = path ++ [ name ];
          option = options.${name} or null;
        in
        if option == null then
          (if freeform then [ ] else problem "unknown" p { siblings = attrNames options; })
        else if lib.isOption option then
          safely (checkOption p option v)
        else if isAttrs option then
          (
            if isAttrs v then
              checkOptions p option false v
            else
              problem "group" p { examples = lib.take 5 (attrNames option); }
          )
        else
          [ ]
      ) value
    );

  checkOption =
    path: option: value:
    let
      hint = decode.hints.${lib.concatStringsSep "." (map toString path)} or null;
    in
    if hint != null && hint.kind == "pkgs" && isString value then
      checkPackage path value
    else if hint != null && hint.kind == "pkgs" && isList value then
      lib.concatLists (lib.imap0 (i: v: if isString v then checkPackage (path ++ [ i ]) v else [ ]) value)
    else
      let
        problems = checkValue path option.type value;
      in
      if problems == [ ] then checkConflict path option else problems;

  # An option holding one value, defined in another file too, whose
  # definitions cannot be merged. Only options of the configuration itself
  # carry definitions (not those of submodules, which are declarations).
  checkConflict =
    path: option:
    let
      single =
        !lib.elem option.type.name [
          "listOf"
          "attrsOf"
          "lazyAttrsOf"
          "submodule"
          "attrs"
        ];
      definitions = tryEval (option.definitionsWithLocations or [ ]);
      defs = if definitions.success then definitions.value else [ ];
      others = builtins.filter (d: localFile d.file != toString toml) defs;
      show =
        value:
        let
          r = tryEval (lib.generators.toPretty { multiline = false; } value);
        in
        if r.success then r.value else "…";
    in
    if single && others != [ ] && lib.length defs > 1 && !(tryEval option.value).success then
      problem "conflict" path {
        others = map (d: {
          file = localFile d.file;
          value = show d.value;
        }) others;
      }
    else
      [ ];

  checkValue =
    path: type: value:
    let
      name = type.name;
      nested = type.nestedTypes or { };
      branches =
        if name == "either" then
          [
            nested.left
            nested.right
          ]
        else
          [
            nested.finalType
            nested.coercedType
          ];
      valid =
        t: v:
        decode.fits t v || decode.convertible t v;
    in
    if value == "null" && decode.acceptsNull type then
      [ ]
    else if name == "nullOr" then
      checkValue path nested.elemType value
    else if name == "either" || name == "coercedTo" then
      (
        if lib.any (t: valid t value) branches then
          checkValue path (decode.pickBranch (lib.head branches) (lib.last branches) value) value
        else
          typeProblem path type
      )
    else if name == "package" then
      (if isString value then checkPackage path value else typeProblem path type)
    else if
      lib.elem name [
        "listOf"
        "attrListOf"
        "loaOf"
        "unique"
      ]
    then
      (
        if isList value then
          lib.concatLists (lib.imap0 (i: v: checkValue (path ++ [ i ]) nested.elemType v) value)
        else
          typeProblem path type
      )
    else if
      lib.elem name [
        "attrsOf"
        "lazyAttrsOf"
      ]
    then
      (
        if isAttrs value then
          lib.concatLists (lib.mapAttrsToList (k: v: checkValue (path ++ [ k ]) nested.elemType v) value)
        else
          typeProblem path type
      )
    else if name == "submodule" then
      (if isAttrs value then checkSubmodule path type value else typeProblem path type)
    else if valid type value then
      (if isString value then lib.concatMap (checkPackage path) (decode.references value) else [ ])
    else
      typeProblem path type;

  checkSubmodule =
    path: type: value:
    let
      options = type.getSubOptions (map toString path);
      freeformType = (type.nestedTypes or { }).freeformType or null;
      declared = lib.filterAttrs (k: _: options ? ${k}) value;
      rest = removeAttrs value (attrNames declared);
    in
    checkOptions path options false declared
    ++ (
      if rest == { } then
        [ ]
      else if freeformType != null then
        safely (checkValue path freeformType rest)
      else
        lib.concatMap (k: problem "unknown" (path ++ [ k ]) { siblings = attrNames options; }) (attrNames rest)
    );

  # lightnix.packages: names must exist, recipes must apply.
  table =
    if recipeDir == null then
      { }
    else
      recipeLib.table [
        (readToml (recipeDir + "/generated.toml"))
        (readToml (recipeDir + "/curated.toml"))
        (settings.lightnix.recipes or { })
      ];
  usable = lib.filterAttrs (_: recipeLib.available options) table;
  findUsable = recipeLib.find usable;
  # Recipes of home-manager are for home.username, which is always set.
  primaryUser =
    let
      r = tryEval (eval.config.lightnix.primaryUser or null);
    in
    if scope == "home" then
      "home"
    else if r.success then
      r.value
    else
      "unknown";

  checkPackageEntry =
    i: entry:
    let
      path = [
        "lightnix"
        "packages"
        i
      ];
      name = if isString entry then entry else entry.name or null;
      explicit = if isAttrs entry then entry.recipe or null else null;
      recipe =
        if explicit == "plain" then
          null
        else if explicit != null then
          usable.${explicit} or null
        else
          let
            found = findUsable (builtins.head (lib.splitString "@" name));
          in
          # As ../lib/install.nix chooses for a package at a version.
          if found != null && lib.hasInfix "@" name && !recipeLib.keepsVersion found then null else found;
    in
    if !isString name then
      [ ]
    else
      checkPackage path name
      ++ lib.optionals (explicit != null && explicit != "plain" && recipe == null) (
        problem "recipe" (path ++ [ "recipe" ]) {
          package = name;
          recipe = explicit;
        }
      )
      ++ lib.optionals (recipe != null && primaryUser == null && recipeLib.needsUser recipe) (
        problem "user" path { package = name; }
      );

  packages = settings.lightnix.packages or [ ];
in
checkOptions [ ] options false settings
++ lib.optionals (isList packages) (lib.concatLists (lib.imap0 (i: e: safely (checkPackageEntry i e)) packages))
