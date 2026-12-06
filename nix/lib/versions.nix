# Packages named `name@version` in lightnix.toml (`nodejs@20.15.1`,
# `python3@3.14`), as lnix pinned them in lnix.lock (light-nix-core lock.rs):
#
#   [packages."python3@3.14"]      in the nixpkgs the configuration is built
#   version = "3.14.6"             with
#   attr = "python314"
#
#   [packages."nodejs@20.15.1"]    in another revision of nixpkgs
#   version = "20.15.1"
#   systems.x86_64-linux = { attr = "nodejs_20", rev = "0cb2fd7c..." }
#
#   [[sources]]                    those revisions, as fetchTarball takes them
#   rev = "0cb2fd7c..."
#   url = "https://github.com/NixOS/nixpkgs/archive/0cb2fd7c....tar.gz"
#   sha256 = "..."
#
# A version is a series that newer versions within it match: "20" matches
# "20.15.1" (and "20" itself), not "200.1" (light-nix-core version.rs).
{
  lib,
  pkgs,
  # lnix.lock, or null
  lock ? null,
}:
let
  pins = if lock == null then { } else builtins.fromTOML (builtins.readFile lock);
  entries = pins.packages or { };
  sources = builtins.listToAttrs (map (s: lib.nameValuePair s.rev s) (pins.sources or [ ]));
  system = pkgs.stdenv.hostPlatform.system;

  # The configuration's nixpkgs settings that decide what may be evaluated
  # apply to the other revisions too; only those every revision knows.
  config = lib.filterAttrs (
    name: _:
    lib.elem name [
      "allowUnfree"
      "allowUnfreePredicate"
      "allowBroken"
      "permittedInsecurePackages"
      "allowInsecurePredicate"
    ]
  ) pkgs.config;

  # Each revision is imported once, however many packages come from it.
  revisions =
    lib.genAttrs
      (lib.unique (
        lib.concatMap (e: lib.optional (e ? systems.${system}) e.systems.${system}.rev) (
          builtins.attrValues entries
        )
      ))
      (
        rev:
        import
          (builtins.fetchTarball (
            if sources ? ${rev} then
              { inherit (sources.${rev}) url sha256; }
            else
              # Pinned on another system only: not locked, but the same revision.
              { url = "https://github.com/NixOS/nixpkgs/archive/${rev}.tar.gz"; }
          ))
          {
            inherit system config;
            overlays = [ ];
          }
      );

  boundary = c: builtins.match "[A-Za-z0-9]" c == null;
  matches =
    want: version:
    version == want
    || (
      lib.hasPrefix want version && boundary (builtins.substring (builtins.stringLength want) 1 version)
    );

  attrOf = set: attr: lib.getAttrFromPath (lib.splitString "." attr) set;
in
# The package of `spec`; `where` is the option it is given to, for errors.
# lnix matches these messages to point at the package (light-nix-core
# explain.rs); keep the wording in step.
where: spec:
let
  version = builtins.elemAt (builtins.match "[^@]+@(.+)" spec) 0;
  entry =
    entries.${spec}
      or (throw "lightnix: `${where}`: `${spec}` is not pinned in lnix.lock; `lnix rebuild` pins it");
  pin = entry.systems.${system} or null;
  package = attrOf pkgs entry.attr;
  actual = package.version or "unknown";
in
if entry ? attr then
  if matches version actual then
    package
  else
    throw "lightnix: `${where}`: `${spec}` is ${actual} in this nixpkgs; `lnix rebuild` pins it again"
else if pin != null then
  attrOf revisions.${pin.rev} pin.attr
else
  throw "lightnix: `${where}`: `${spec}` is not pinned for ${system} in lnix.lock; `lnix rebuild` pins it"
