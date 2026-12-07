# The flakes of `lightnix.inputs` (`lnix input add`), at the revisions
# lnix.lock pins them at (light-nix-core lock.rs):
#
#   [lightnix.inputs.ags]          lightnix.toml
#   url = "github:aylur/ags"
#   modules = ["default"]          modules of the flake to import
#
#   [inputs.ags]                   lnix.lock
#   url = "github:aylur/ags"
#   locked = "github:aylur/ags/<rev>?narHash=sha256-..."
#
# Packages of an input are written `ags#agsFull` (../lib/decode.nix).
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
in
rec {
  flakes = builtins.mapAttrs flake declared;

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
