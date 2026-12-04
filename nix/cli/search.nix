# The package index of `lnix search`: name, version and description of every
# package in nixpkgs, including package sets that nix-env would show
# (`recurseForDerivations`, such as kdePackages).
#
# Without `names`, returns the top-level attribute names; with `names` (a
# JSON file listing some of them), returns for each name the list of
# packages under it, so that lnix can split the work into processes small
# enough for the memory at hand.
#   nix-instantiate --eval --strict --json nix/cli/search.nix --arg names ./names.json
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  names ? null,
}:
let
  inherit (builtins) tryEval;

  pkgs = import nixpkgs {
    inherit system;
    overlays = [ ];
    config = {
      allowUnfree = true;
      allowBroken = true;
      allowUnsupportedSystem = true;
      allowInsecurePredicate = _: true;
      # Aliases are other names for packages found anyway, or throws.
      allowAliases = false;
    };
  };
  inherit (pkgs) lib;

  safe =
    default: value:
    let
      r = tryEval value;
    in
    if r.success then r.value else default;

  package =
    path: v:
    let
      meta = safe { } (v.meta or { });
      text = value: if builtins.isString value then value else "";
    in
    {
      attr = lib.concatStringsSep "." path;
      pname = text (safe "" (v.pname or (lib.getName v)));
      version = text (safe "" (v.version or ""));
      description = text (safe "" (meta.description or ""));
      program = text (safe "" (meta.mainProgram or ""));
      unfree = safe false (meta.unfree or false) == true;
    };

  # Package sets are searched two levels deep (`linuxPackages.nvidiaPackages`),
  # like search.nixos.org; anything that throws is left out.
  under =
    depth: path: v:
    let
      r = tryEval (
        if lib.isDerivation v then
          [ (package path v) ]
        else if depth < 2 && builtins.isAttrs v && (v.recurseForDerivations or false) == true then
          lib.concatLists (lib.mapAttrsToList (name: under (depth + 1) (path ++ [ name ])) v)
        else
          [ ]
      );
      forced = tryEval (builtins.deepSeq r.value r.value);
    in
    if r.success && forced.success then forced.value else [ ];

  # Test derivations, not packages.
  skipped = [ "tests" ];
in
if names == null then
  lib.subtractLists skipped (builtins.attrNames pkgs)
else
  map (name: under 0 [ name ] (pkgs.${name} or null)) (lib.importJSON names)
