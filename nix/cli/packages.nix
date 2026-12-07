# What `lnix install` needs to know about package attribute paths: whether
# they exist, their metadata, and the recipe that would install them.
#   nix-instantiate --eval --strict --json nix/cli/packages.nix \
#     --arg toml ./lightnix.toml --argstr names '["firefox"]'
{
  nixpkgs ? <nixpkgs>,
  system ? builtins.currentSystem,
  # "nixos", "home" or "project"; see ../lib/scopes.nix
  scope ? "nixos",
  toml,
  # lnix.lock, for the flakes of lightnix.inputs (`ags#agsFull`)
  lock ? null,
  # JSON list of attribute paths
  names,
}:
let
  inherit (builtins) tryEval;

  # Metadata of unfree, broken or insecure packages is still readable; this
  # only keeps evaluation from refusing them.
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

  readToml = file: builtins.fromTOML (builtins.readFile file);
  inherit ((import ../lib/scopes.nix).${scope}) defaultInstall recipeDir;
  recipeLib = import ../lib/recipes.nix { inherit lib defaultInstall; };
  findRecipe =
    if recipeDir == null then
      (_: null)
    else
      recipeLib.find (
        recipeLib.table [
          (readToml (recipeDir + "/generated.toml"))
          (readToml (recipeDir + "/curated.toml"))
          ((readToml toml).lightnix.recipes or { })
        ]
      );

  safe =
    default: value:
    let
      r = tryEval value;
    in
    if r.success then r.value else default;

  decode = import ../lib/decode.nix { inherit lib; };
  inputsCtx = decode.context {
    inherit pkgs;
    baseDir = ./.;
    inputs = (import ../lib/inputs.nix { inherit lock; files = [ toml ]; }).flakes;
  };
  # Attribute access can throw (removed packages are aliases to `throw`).
  # `input#name` is a package of an input, which is missing if it throws.
  resolve =
    path:
    let
      name = lib.concatStringsSep "." path;
      r =
        if lib.hasInfix "#" name then
          let
            found = tryEval (decode.lookup inputsCtx name);
          in
          if found.success then found else { success = true; value = null; }
        else
          tryEval (lib.attrByPath path null pkgs);
    in
    if !r.success then
      {
        status = "error";
      }
    else if r.value == null then
      {
        status = "missing";
      }
    else
      {
        status = if lib.isDerivation r.value then "package" else "set";
        value = r.value;
      };

  # Names next to a missing one, for "did you mean": for `input#name`, the
  # packages of the input.
  siblings =
    path:
    let
      name = lib.concatStringsSep "." path;
      input = lib.head (lib.splitString "#" name);
      flake = inputsCtx.inputs.${input} or { };
      ofInput = safe [ ] (
        map (n: "${input}#${n}") (builtins.attrNames (flake.packages.${pkgs.stdenv.hostPlatform.system} or { }))
      );
      parent = lib.init path;
      set = if parent == [ ] then pkgs else (resolve parent).value or null;
    in
    if lib.hasInfix "#" name then
      ofInput
    else if builtins.isAttrs set && !lib.isDerivation set then
      map (n: lib.concatStringsSep "." (parent ++ [ n ])) (builtins.attrNames set)
    else
      [ ];

  recipeInfo =
    recipe:
    if recipe == null then
      null
    else
      {
        inherit (recipe)
          name
          description
          install
          set
          suggest
          unfree
          ;
        # home-manager's recipes are for home.username.
        needsUser = scope != "home" && recipeLib.needsUser recipe;
      };

  info =
    name:
    let
      path = lib.splitString "." (lib.removePrefix "pkgs." name);
      resolved = resolve path;
      v = resolved.value;
      meta = safe { } (v.meta or { });
    in
    {
      inherit name;
      inherit (resolved) status;
    }
    // lib.optionalAttrs (resolved.status == "missing") { siblings = siblings path; }
    // lib.optionalAttrs (resolved.status == "set") {
      children = lib.take 20 (builtins.attrNames v);
    }
    // lib.optionalAttrs (resolved.status == "package") {
      pname = safe name (lib.getName v);
      version = safe null (v.version or null);
      description = safe null (meta.description or null);
      unfree = safe false (meta.unfree or false);
      broken = safe false (meta.broken or false);
      insecure = safe false ((meta.knownVulnerabilities or [ ]) != [ ]);
      available = safe true (meta.available or true);
      homepage = safe null (
        let
          h = meta.homepage or null;
        in
        if builtins.isList h then lib.head h else h
      );
      license = safe null (
        let
          l = meta.license or null;
          one = x: if builtins.isAttrs x then x.spdxId or x.shortName or x.fullName or null else x;
        in
        if builtins.isList l then lib.concatStringsSep ", " (builtins.filter builtins.isString (map one l)) else one l
      );
      mainProgram = safe null (meta.mainProgram or null);
      # What `lnix install --with` may set: the arguments of `.override`.
      overrides = safe [ ] (if v ? override then builtins.attrNames (lib.functionArgs v.override) else [ ]);
      recipe = recipeInfo (findRecipe name);
    };
in
map info (builtins.fromJSON names)
