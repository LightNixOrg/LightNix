# What a nixpkgs has of the packages lnix is asked for at a version
# (`lnix install python3@3.14`): the package itself and the top-level
# packages of the same name with a version after it, such as python314 for
# python3 or nodejs_22 for nodejs, newest first.
#   nix-instantiate --eval --strict --json nix/cli/versions.nix --argstr names '["python3"]'
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  # JSON list of attribute paths
  names,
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
    };
  };
  inherit (pkgs) lib;

  safe =
    value:
    let
      r = tryEval value;
    in
    if r.success then r.value else null;

  # Attribute access can throw (removed packages are aliases to `throw`).
  package =
    path:
    let
      v = safe (lib.attrByPath path null pkgs);
    in
    if v != null && safe (lib.isDerivation v) == true then v else null;

  # Type errors are not caught by tryEval, so packages are checked first.
  nameOf = p: if p == null then null else safe (lib.getName p);
  versionOf = p: if p == null then null else safe (p.version or null);

  topLevel = builtins.attrNames pkgs;

  candidates =
    name:
    let
      path = lib.splitString "." name;
      self = package path;
      pname = nameOf self;
      # python3 -> python, nodejs_22 -> nodejs
      stem = builtins.match "(.*[^0-9_.])[0-9_.]*" name;
      siblings =
        if self == null || pname == null || builtins.length path != 1 || stem == null then
          [ ]
        else
          builtins.filter (
            n:
            n != name
            && builtins.match "${lib.escapeRegex (builtins.head stem)}[0-9_]+" n != null
            && nameOf (package [ n ]) == pname
          ) topLevel;
      described = map (attr: {
        inherit attr;
        version = versionOf (package (lib.splitString "." attr));
      }) (lib.optional (self != null) name ++ siblings);
    in
    # On a tie, the sibling named after its version comes first: python314
    # stays 3.14 when python3 moves on.
    builtins.sort (
      a: b:
      let
        c = builtins.compareVersions a.version b.version;
      in
      c > 0 || (c == 0 && b.attr == name && a.attr != name)
    ) (builtins.filter (c: builtins.isString c.version) described);
in
{
  inherit system;
  packages = map (name: {
    inherit name;
    candidates = candidates name;
  }) (builtins.fromJSON names);
}
