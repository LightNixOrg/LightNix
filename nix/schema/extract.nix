# Dumps the `options` tree of any `lib.evalModules` result (NixOS, home-manager,
# nix-darwin, devenv, ...) into a JSON-serializable schema IR.
#
# This side stays deliberately "dumb": it records the structure of option types
# (name, description, nestedTypes, a whitelisted payload) and leaves the
# interpretation of type names to the Rust side, so that differences between
# nixpkgs revisions can be absorbed in one place.
#
# Evaluation errors such as undefined variables or infinite recursion cannot be
# caught by `tryEval`, and one of them aborts the whole run. We therefore only
# force what the nixpkgs manual build already forces (visible, non-internal
# options and the submodules reachable through `getSubOptions`). Submodules
# found anywhere else are emitted as `deferred` with a route, and the driver
# extracts each of them in an isolated process via `extractDeferred`.
{ lib }:
let
  inherit (builtins)
    tryEval
    deepSeq
    isFunction
    isPath
    isAttrs
    isList
    isString
    isBool
    elem
    match
    foldl'
    unsafeDiscardStringContext
    ;
  inherit (lib)
    isOption
    isDerivation
    mapAttrs
    mapAttrsToList
    concatLists
    optionalAttrs
    getAttrFromPath
    ;

  irVersion = 1;

  maxSubmoduleDepth = 6;
  maxTypeDepth = 24;
  maxValueDepth = 8;
  maxSameContainerNesting = 2;

  # Evaluates `x` fully; on a catchable failure returns `fallback` instead.
  safely =
    fallback: x:
    let
      r = tryEval (deepSeq x x);
    in
    if r.success then r.value else fallback;

  # Nix value -> JSON value without forcing derivation outputs.
  # Non-data values are tagged with `_lnix`.
  valueToIR =
    depth: v:
    if depth > maxValueDepth then
      { _lnix = "truncated"; }
    else if isDerivation v then
      {
        _lnix = "package";
        name = v.name or null;
      }
    else if isFunction v then
      { _lnix = "function"; }
    else if isPath v then
      {
        _lnix = "path";
        value = toString v;
      }
    else if isAttrs v then
      if v ? _type then
        if v._type == "literalExpression" then
          {
            _lnix = "expr";
            text = v.text;
          }
        else if v._type == "literalMD" then
          {
            _lnix = "md";
            text = v.text;
          }
        else
          {
            _lnix = "special";
            type = v._type;
          }
      else
        mapAttrs (_: valueToIR (depth + 1)) v
    else if isList v then
      map (valueToIR (depth + 1)) v
    else if isString v then
      unsafeDiscardStringContext v
    else
      v;

  safeValue = v: safely { _lnix = "error"; } (valueToIR 0 v);

  textOf =
    d:
    if d == null then
      null
    else if isString d then
      d
    else if isAttrs d && d ? text then
      d.text
    else
      null;

  declarationOf =
    d:
    if isString d || isPath d then
      let
        s = toString d;
        m = match "/nix/store/[^/]+/(.*)" s;
      in
      if m == null then s else builtins.head m
    else if isAttrs d then
      d.name or d.url or null
    else
      null;

  # Payload fields are only exported for types known to carry plain data there.
  # (e.g. submodule payloads contain whole modules and must never be dumped.)
  # The name is checked before touching `functor`, which custom types sometimes
  # define in a broken way.
  payloadOf = t: if hasPayload t.name then payloadOf' t (t.functor.payload or null) else null;

  hasPayload =
    name:
    elem name [
      "enum"
      "attrsOf"
      "lazyAttrsOf"
      "separatedString"
      "path"
    ]
    || lib.hasPrefix "strMatching" name;

  payloadOf' =
    t: p:
    if p == null then
      null
    else if t.name == "enum" then
      # Older nixpkgs stored the value list directly as the payload.
      { values = map (valueToIR 0) (if isList p then p else p.values or [ ]); }
    else if elem t.name [
      "attrsOf"
      "lazyAttrsOf"
    ] then
      { placeholder = p.placeholder or "name"; }
    else if t.name == "separatedString" then
      { sep = if isString p then p else p.sep or null; }
    else if t.name == "path" then
      {
        absolute = p.absolute or null;
        inStore = p.inStore or null;
      }
    else if lib.hasPrefix "strMatching" t.name then
      { pattern = p.pattern or null; }
    else
      null;

  # Extra location segment that the module system appends when descending into
  # a container type (mirrors each type's getSubOptions).
  subPrefixOf =
    t:
    if
      elem t.name [
        "attrsOf"
        "lazyAttrsOf"
      ]
    then
      [ "<${(t.functor.payload or { }).placeholder or "name"}>" ]
    else if
      elem t.name [
        "listOf"
        "attrListOf"
        "loaOf"
      ]
    then
      [ "*" ]
    else if t.name == "functionTo" then
      [ "<function body>" ]
    else
      [ ];

  # nestedTypes through which a type forwards `getSubOptions`, i.e. the paths
  # the manual build follows. Anything else is not guaranteed to evaluate.
  forwardsSubOptions =
    t: key:
    if
      elem t.name [
        "attrsOf"
        "lazyAttrsOf"
        "listOf"
        "attrListOf"
        "loaOf"
        "unique"
        "nullOr"
        "functionTo"
      ]
    then
      key == "elemType"
    else if t.name == "coercedTo" then
      key == "finalType"
    else if t.name == "submodule" then
      key == "freeformType"
    else
      false;

  # Container types through which a type can refer to itself.
  containerNames = [
    "attrsOf"
    "lazyAttrsOf"
    "listOf"
    "attrListOf"
    "loaOf"
    "functionTo"
  ];

  # ctx:
  #   hidden    - inside an undocumented option or invisible sub-options
  #   forwarded - reached only through getSubOptions-forwarding nestedTypes
  #   (both together mean the manual build forces everything up to here)
  #   depth     - type nesting depth within the current option
  #   subDepth  - submodule nesting depth (entering a freeform type counts too)
  #   stack     - names of container ancestors (recursion detection)
  #   prefix    - option location, used for getSubOptions
  #   origin    - { path; route; } locating the current type from a top-level option
  typeToIR =
    ctx: t:
    let
      name = t.name or "<unnamed>";
      nested = t.nestedTypes or { };
      # Self-referential types (e.g. `t = nullOr (attrsOf t)`) can have a
      # description that never terminates, so descriptions are only read at
      # the option's top level and on leaves.
      description = if ctx.depth == 0 || nested == { } then t.description or null else null;
      # Types have no usable identity, so recursion is detected by counting how
      # often the same container appears among the ancestors.
      isContainer = elem name containerNames;
      seen = lib.count (n: n == name) ctx.stack;
      common = {
        inherit name description;
      };
      child =
        key: t':
        typeToIR (
          ctx
          // {
            forwarded = ctx.forwarded && forwardsSubOptions t key;
            depth = ctx.depth + 1;
            subDepth = ctx.subDepth + (if name == "submodule" then 1 else 0);
            prefix = ctx.prefix ++ subPrefixOf t;
            stack = if isContainer then ctx.stack ++ [ name ] else ctx.stack;
            origin = ctx.origin // {
              route = ctx.origin.route ++ [ { nested = key; } ];
            };
          }
        ) t';
      subCtx = ctx // {
        subDepth = ctx.subDepth + 1;
      };
    in
    if isContainer && seen >= maxSameContainerNesting then
      common // { recursive = true; }
    else if ctx.depth > maxTypeDepth then
      common // { truncated = true; }
    else if name == "submodule" || name == "attrTag" then
      # Hidden submodules are not meant to be set by users and are left
      # unresolved; unforwarded ones are resolved later in isolation.
      if ctx.hidden then
        common // { unresolved = "hidden"; }
      else if ctx.subDepth >= maxSubmoduleDepth then
        common // { truncated = true; }
      else if !ctx.forwarded then
        common // { deferred = ctx.origin; }
      else
        common
        // (
          if name == "submodule" then
            {
              options = walk subCtx ctx.prefix (t.getSubOptions ctx.prefix);
            }
            // optionalAttrs (nested ? freeformType) {
              freeform = child "freeformType" nested.freeformType;
            }
          else
            {
              tags = walk subCtx ctx.prefix (t.getSubOptions ctx.prefix);
            }
        )
    else
      common
      // optionalAttrs (payloadOf t != null) { payload = payloadOf t; }
      // optionalAttrs (nested != { }) {
        nested = mapAttrs child nested;
      };

  optionToIR =
    ctx: path: opt:
    let
      visible = opt.visible or true;
      internal = opt.internal or false;
      # `walk` only runs where the manual build reaches, so this is exactly
      # the set of options whose fields the manual forces.
      documented = visible != false && !internal;
      subOptionsVisible = if isBool visible then visible else visible == "transparent";
    in
    {
      inherit path internal visible;
      description = textOf (opt.description or null);
      type = typeToIR (
        ctx
        // {
          hidden = !(documented && subOptionsVisible);
          forwarded = true;
          prefix = opt.loc or path;
          depth = 0;
          stack = [ ];
        }
      ) opt.type;
      readOnly = opt.readOnly or false;
      declarations = map declarationOf (opt.declarations or [ ]);
    }
    # Defaults and examples of undocumented options are never forced by the
    # manual and are frequently broken, so they are left out.
    // optionalAttrs (!documented) { unverified = true; }
    // optionalAttrs (documented && opt ? defaultText) {
      default =
        if isString opt.defaultText then
          {
            _lnix = "expr";
            text = opt.defaultText;
          }
        else
          safeValue opt.defaultText;
    }
    // optionalAttrs (documented && !(opt ? defaultText) && opt ? default) {
      default = safeValue opt.default;
    }
    // optionalAttrs (documented && opt ? example) {
      example = safeValue opt.example;
    };

  # Flattens an options attrset into a list of option IRs. `path` is relative
  # to the enclosing options set; `_module` and freeform shadows are skipped.
  walk =
    ctx: prefix: opts:
    let
      go =
        path: node:
        concatLists (
          mapAttrsToList (
            n: v:
            if n == "_module" || n == "_freeformOptions" then
              [ ]
            else
              let
                p = path ++ [ n ];
                isOpt = tryEval (isOption v);
                # Top-level options start a new origin; options inside a
                # submodule extend the route of the submodule's type.
                origin =
                  if ctx.subDepth == 0 then
                    {
                      path = p;
                      route = [ ];
                    }
                  else
                    ctx.origin
                    // {
                      route = ctx.origin.route ++ [ { option = p; } ];
                    };
              in
              if !isOpt.success then
                [
                  {
                    path = p;
                    error = "evaluation failed";
                  }
                ]
              else if isOpt.value then
                [
                  (safely {
                    path = p;
                    error = "evaluation failed";
                  } (optionToIR (ctx // { inherit origin; }) p v))
                ]
              else if isAttrs v then
                go p v
              else
                [ ]
          ) node
        );
    in
    go [ ] opts;

  rootCtx = {
    hidden = false;
    forwarded = true;
    subDepth = 0;
    depth = 0;
    stack = [ ];
    prefix = [ ];
    origin = {
      path = [ ];
      route = [ ];
    };
  };

  # Follows an origin { path; route; } from the root options to a type,
  # rebuilding the parts of ctx that bound recursion the same way typeToIR and
  # optionToIR do. Returns { type; prefix; depth; subDepth; stack; }.
  resolveOrigin =
    options: origin:
    let
      opt = getAttrFromPath origin.path options;
      start = {
        type = opt.type;
        prefix = opt.loc or origin.path;
        depth = 0;
        subDepth = 0;
        stack = [ ];
      };
      step =
        st: s:
        if s ? nested then
          {
            type = st.type.nestedTypes.${s.nested};
            prefix = st.prefix ++ subPrefixOf st.type;
            depth = st.depth + 1;
            subDepth = st.subDepth + (if st.type.name == "submodule" then 1 else 0);
            stack = if elem st.type.name containerNames then st.stack ++ [ st.type.name ] else st.stack;
          }
        else
          let
            o = getAttrFromPath s.option (st.type.getSubOptions st.prefix);
          in
          {
            type = o.type;
            prefix = o.loc or (st.prefix ++ s.option);
            depth = 0;
            subDepth = st.subDepth + 1;
            stack = [ ];
          };
    in
    foldl' step start origin.route;

in
{
  extract =
    {
      options,
      meta ? { },
    }:
    {
      inherit irVersion meta;
      options = walk rootCtx [ ] options;
    };

  # Extracts one deferred submodule (or attrTag) in isolation. Its own fields
  # are treated as documented; deeper unforwarded submodules are deferred again.
  extractDeferred =
    { options, origin }:
    let
      r = resolveOrigin options origin;
    in
    {
      inherit irVersion origin;
      type = typeToIR (
        rootCtx
        // {
          inherit origin;
          inherit (r)
            prefix
            depth
            subDepth
            stack
            ;
        }
      ) r.type;
    };
}
