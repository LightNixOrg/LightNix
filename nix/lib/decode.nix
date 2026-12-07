# Decodes TOML values into module definitions, guided by option types.
#
# TOML cannot express every Nix value, so a few conventions apply where the
# option type asks for them:
#   - "null" is null wherever the type accepts null
#   - a string where a package is expected is an attribute path into pkgs
#   - an integer where a float is expected becomes a float
#   - "./foo" or "../foo" where a path is expected is relative to the TOML file
#   - per-option hints (./hints.toml) cover types that say nothing useful,
#     e.g. `boot.kernelPackages` is `raw` but really a pkgs attribute
#   - "${pkgs.<attribute path>}" in a string is the store path of that
#     package: "${pkgs.openssl.dev}/lib/pkgconfig"
# A value that already fits the type as written is never converted.
#
# Only attribute *values* are inspected through `options`; attribute names are
# taken from the TOML as is. The module system needs those names to collect
# definitions, so they must not depend on `options` or `config`.
{ lib }:
let
  inherit (builtins)
    isAttrs
    isInt
    isList
    isString
    tryEval
    ;
  inherit (lib)
    elem
    hasPrefix
    isOption
    mapAttrs
    ;

  hints = (builtins.fromTOML (builtins.readFile ./hints.toml)).options or { };

  listTypes = [
    "listOf"
    "attrListOf"
    "loaOf"
    "unique"
  ];
  attrsTypes = [
    "attrsOf"
    "lazyAttrsOf"
  ];

  nestedOf = type: type.nestedTypes or { };

  showPath = ctx: lib.concatStringsSep "." ctx.path;

  child = ctx: name: ctx // { path = ctx.path ++ [ name ]; };

  isRelative = v: isString v && (hasPrefix "./" v || hasPrefix "../" v);

  acceptsNull =
    type:
    let
      nested = nestedOf type;
      # `{ values }`; older nixpkgs used the list itself.
      enumPayload = type.functor.payload or null;
    in
    elem type.name [
      "nullOr"
      "anything"
      "unspecified"
    ]
    || (type.name == "enum" && isAttrs enumPayload && elem null (enumPayload.values or [ ]))
    || (type.name == "either" && (acceptsNull nested.left || acceptsNull nested.right))
    || (
      type.name == "coercedTo" && (acceptsNull nested.coercedType || acceptsNull nested.finalType)
    );

  # Whether `value` is valid for `type` as written. Scalar checks are only run
  # where they cannot fail on a TOML value of the wrong kind (`path` coerces
  # its argument to a path, which aborts evaluation for non-strings).
  fits =
    type: value:
    let
      name = type.name;
      nested = nestedOf type;
    in
    if name == "nullOr" then
      fits nested.elemType value
    else if name == "either" then
      fits nested.left value || fits nested.right value
    else if name == "coercedTo" then
      fits nested.finalType value || fits nested.coercedType value
    else if name == "package" then
      false
    else if name == "path" then
      isString value && type.check value
    else if elem name listTypes then
      isList value
    else if
      elem name (
        attrsTypes
        ++ [
          "submodule"
          "attrs"
          "attrTag"
        ]
      )
    then
      isAttrs value
    else if
      elem name [
        "anything"
        "unspecified"
        "raw"
      ]
    then
      true
    else
      let
        checked = tryEval (type.check value);
      in
      checked.success && checked.value;

  # Whether one of the conventions above turns `value` into a valid one.
  convertible =
    type: value:
    let
      name = type.name;
      nested = nestedOf type;
    in
    (value == "null" && acceptsNull type)
    || (name == "nullOr" && convertible nested.elemType value)
    || (name == "either" && (convertible nested.left value || convertible nested.right value))
    || (
      name == "coercedTo"
      && (convertible nested.finalType value || convertible nested.coercedType value)
    )
    || (name == "package" && isString value)
    || (name == "float" && isInt value)
    || (name == "path" && isRelative value && (type.functor.payload.inStore or null) != false);

  pickBranch =
    left: right: value:
    if fits left value then
      left
    else if fits right value then
      right
    else if convertible left value then
      left
    else if convertible right value then
      right
    else
      left;

  # lnix matches this message to point at the value (light-nix-core
  # explain.rs); keep the wording in step.
  # `name@version` is a package pinned at a version (./versions.nix),
  # `input#name` a package of a flake of `lightnix.inputs` (./inputs.nix).
  lookup =
    ctx: name:
    if lib.hasInfix "#" name then
      inputPackage ctx name
    else if lib.hasInfix "@" name then
      ctx.versions (showPath ctx) name
    else
      lib.attrByPath (lib.splitString "." (lib.removePrefix "pkgs." name)) (throw
        "lightnix: `${showPath ctx}`: `${name}` is not an attribute of nixpkgs"
      ) ctx.pkgs;

  # `ags#agsFull`: packages.<system>.agsFull (or legacyPackages) of the input
  # `ags`; `ags#` is its default package.
  inputPackage =
    ctx: name:
    let
      parts = builtins.match "([^#]+)#(.*)" name;
      input = builtins.elemAt parts 0;
      attr = if builtins.elemAt parts 1 == "" then "default" else builtins.elemAt parts 1;
      path = lib.splitString "." attr;
      system = ctx.pkgs.stdenv.hostPlatform.system;
      flake =
        ctx.inputs.${input}
          or (throw "lightnix: `${showPath ctx}`: `${name}`: there is no input `${input}`; `lnix input add ${input} <url>` adds it");
      missing = throw "lightnix: `${showPath ctx}`: `${name}`: input `${input}` has no package `${attr}` for ${system}";
    in
    lib.attrByPath path (lib.attrByPath path missing (flake.legacyPackages.${system} or { })) (
      flake.packages.${system} or { }
    );

  # An entry of `lightnix.packages`: a name, or `{ name; override; }` for the
  # package with these arguments of `.override` (`lnix install --with`).
  packageEntry =
    ctx: entry:
    let
      name = if isString entry then entry else entry.name;
      package = lookup ctx name;
      override = if isString entry then { } else entry.override or { };
    in
    if override == { } then
      package
    else
      (package.override or (throw "lightnix: `${showPath ctx}`: `${name}` cannot be overridden: it has no `.override`"))
        override;

  # The attribute paths of `${pkgs.<path>}` in a string, which stand for
  # the store paths of those packages.
  storeReference = "[$][{]pkgs[.]([A-Za-z0-9_.+-]+)[}]";
  references = s: map builtins.head (builtins.filter isList (builtins.split storeReference s));
  interpolate =
    ctx: s:
    if !lib.hasInfix "\${pkgs." s then
      s
    else
      lib.concatMapStrings (part: if isString part then part else toString (lookup ctx (builtins.head part))) (
        builtins.split storeReference s
      );

  # A pkgs hint on a list option applies to its elements.
  decodeHint =
    ctx: hint: value:
    if hint.kind == "pkgs" then
      (
        if isString value then
          lookup ctx value
        else if isList value then
          map (v: if isString v then lookup (child ctx "*") v else v) value
        else
          value
      )
    else
      throw "lightnix: unknown hint kind `${hint.kind}` for `${showPath ctx}`";

  decodeValue =
    ctx: type: value:
    let
      name = type.name;
      nested = nestedOf type;
    in
    if value == "null" && acceptsNull type then
      null
    else if name == "nullOr" then
      decodeValue ctx nested.elemType value
    else if name == "either" then
      decodeValue ctx (pickBranch nested.left nested.right value) value
    else if name == "coercedTo" then
      decodeValue ctx (pickBranch nested.finalType nested.coercedType value) value
    else if name == "package" then
      (if isString value then lookup ctx value else value)
    else if name == "float" then
      (if isInt value then value * 1.0 else value)
    else if name == "path" then
      (if convertible type value then ctx.baseDir + "/${value}" else value)
    else if elem name listTypes then
      (if isList value then map (decodeValue (child ctx "*") nested.elemType) value else value)
    else if elem name attrsTypes then
      (if isAttrs value then mapAttrs (k: decodeValue (child ctx k) nested.elemType) value else value)
    else if name == "submodule" then
      (if isAttrs value then decodeSubmodule ctx type value else value)
    else if name == "attrTag" then
      (if isAttrs value then decodeOptions ctx (type.getSubOptions ctx.path) value else value)
    else
      (if isString value then interpolate ctx value else value);

  decodeSubmodule =
    ctx: type: value:
    let
      options = type.getSubOptions ctx.path;
      declared = lib.filterAttrs (k: _: options ? ${k}) value;
      rest = removeAttrs value (builtins.attrNames declared);
      nested = nestedOf type;
    in
    decodeOptions ctx options declared
    // (if nested ? freeformType && rest != { } then decodeValue ctx nested.freeformType rest else rest);

  # Walks `value` along the option tree and calls `f ctx option value` at each
  # option it reaches. Undeclared names are passed through untouched, so the
  # module system reports them with the TOML file as their location.
  mapOptions =
    f: ctx: options: value:
    mapAttrs (
      name: v:
      let
        c = child ctx name;
        option = options.${name} or null;
      in
      if option == null then
        v
      else if isOption option then
        f c option v
      else if isAttrs v && isAttrs option then
        mapOptions f c option v
      else
        v
    ) value;

  decodeOptionValue =
    ctx: option: value:
    let
      hint = hints.${showPath ctx} or null;
    in
    ctx.wrap option (
      if hint != null then decodeHint ctx hint value else decodeValue ctx option.type value
    );

  decodeOptions = mapOptions decodeOptionValue;
in
{
  inherit
    acceptsNull
    convertible
    decodeOptionValue
    decodeValue
    fits
    hints
    lookup
    mapOptions
    pickBranch
    packageEntry
    references
    ;

  # `wrap option value` post-processes every decoded option value, including
  # options inside submodules (used by recipes to lower priorities).
  # `versions` resolves `name@version` (./versions.nix, with lnix.lock),
  # `inputs` are the flakes of `lightnix.inputs` (./inputs.nix).
  context =
    {
      pkgs,
      baseDir,
      path ? [ ],
      wrap ? _: value: value,
      versions ? import ./versions.nix { inherit lib pkgs; },
      inputs ? { },
    }:
    {
      inherit
        pkgs
        baseDir
        path
        wrap
        versions
        inputs
        ;
    };

  decodeConfig =
    ctx: options: toml:
    decodeOptions ctx options toml;
}
