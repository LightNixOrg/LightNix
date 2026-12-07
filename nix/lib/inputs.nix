# The flakes of `lightnix.inputs` (`lnix input add`), at the revisions
# lnix.lock pins them at (light-nix-core lock.rs):
#
#   [lightnix.inputs.ags]          lightnix.toml
#   url = "github:aylur/ags"
#   modules = ["default"]          modules of the flake to import
#   caches = true                  use the binary caches its nixConfig names
#
#   [inputs.ags]                   lnix.lock
#   url = "github:aylur/ags"
#   locked = "github:aylur/ags/<rev>?narHash=sha256-..."
#   substituters = [...]           from the nixConfig of its flake.nix
#   trustedPublicKeys = [...]
#
# Packages of an input are written `ags#agsFull` (../lib/decode.nix); the
# flake itself, as `lnix install <url>` installs it, `ags#`.
#
# Their names, and so which modules to import, are read from the files
# directly: imports must not depend on `config`.
{
  files,
  # lnix.lock, or null
  lock ? null,
}:
let
  read = file: builtins.fromTOML (builtins.readFile file);
  declared = builtins.foldl' (acc: file: acc // ((read file).lightnix.inputs or { })) { } files;
  pins = if lock == null then { } else (read lock).inputs or { };

  # lnix matches these messages to point at the input (light-nix-core
  # explain.rs); keep the wording in step.
  flake =
    name: input:
    let
      pin = pins.${name} or null;
    in
    if pin == null || pin.url != input.url then
      throw "lightnix: input `${name}` is not locked in lnix.lock; `lnix rebuild` locks it"
    else
      builtins.getFlake pin.locked;

  flakes = builtins.mapAttrs flake declared;

  # The entries of `lightnix.packages`, read from the files like the inputs.
  entries = builtins.concatMap (
    file: map (e: if builtins.isString e then e else e.name) ((read file).lightnix.packages or [ ])
  ) files;
  inputOf =
    entry:
    let
      parts = builtins.match "([^#]+)#.*" entry;
    in
    if parts == null then null else builtins.head parts;
  # Inputs some package of which is installed.
  used = builtins.filter (name: builtins.any (e: inputOf e == name) entries) (builtins.attrNames declared);

  # The recipes of the flake `name` for `scope`, from its
  # lightnix.recipes.toml, as recipes of LightNix (./recipes.nix): named
  # `<input>#<recipe>`, matching `<input>#<package>` for the packages of
  # their `match`; "default", and a recipe without `match`, is the flake
  # itself (`shojiwm#`). `modules` is for `lnix install`, which imports them.
  recipesOf =
    scope: name:
    let
      file = flakes.${name}.outPath + "/lightnix.recipes.toml";
      own = if builtins.pathExists file then (read file).${scope} or { } else { };
      matches = builtins.concatMap (
        m:
        if m == "default" then
          [
            "${name}#"
            "${name}#default"
          ]
        else
          [ "${name}#${m}" ]
      );
    in
    builtins.listToAttrs (
      map (key: {
        name = "${name}#${key}";
        value = removeAttrs own.${key} [
          "modules"
          "matchRegex"
        ]
        // {
          match = matches (own.${key}.match or [ "default" ]);
        };
      }) (builtins.attrNames own)
    );
in
rec {
  inherit flakes;

  # The recipes the inputs of installed packages bring (see recipesOf).
  recipes = scope: builtins.foldl' (acc: name: acc // recipesOf scope name) { } used;

  # The inputs installed as a whole (`shojiwm#`, by `lnix install <url>`),
  # with the modules they import: ./install.nix works out a recipe for those
  # that bring none.
  whole = map (name: {
    inherit name;
    modules = declared.${name}.modules or [ ];
  }) (builtins.filter (name: builtins.elem "${name}#" entries || builtins.elem "${name}#default" entries) used);

  # The binary caches of the inputs with `caches = true` (`lnix install`
  # asks), as lnix.lock records them from the nixConfig of their flake.nix.
  caches =
    let
      trusted = builtins.filter (name: declared.${name}.caches or false) (builtins.attrNames declared);
      pinned = map (name: pins.${name} or { }) trusted;
    in
    {
      substituters = builtins.concatMap (pin: pin.substituters or [ ]) pinned;
      trustedPublicKeys = builtins.concatMap (pin: pin.trustedPublicKeys or [ ]) pinned;
    };

  # The modules the inputs are to add, from the first of `sets` a flake has
  # (e.g. [ "homeManagerModules" "homeModules" ]).
  modules =
    sets:
    builtins.concatLists (
      builtins.attrValues (
        builtins.mapAttrs (
          name: input:
          map (
            module:
            let
              found = builtins.filter (set: flakes.${name} ? ${set}.${module}) sets;
            in
            if found == [ ] then
              throw "lightnix: input `${name}` has no module `${module}` (${builtins.concatStringsSep ", " sets})"
            else
              flakes.${name}.${builtins.head found}.${module}
          ) (input.modules or [ ])
        ) declared
      )
    );
}
