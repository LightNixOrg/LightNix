//! What flake.nix adds to a NixOS configuration, for `lnix migrate`: the
//! modules of its inputs (`shojiwm.nixosModules.default`), which LightNix can
//! import from `lightnix.inputs` instead, and the settings written out in
//! modules of its own (`{ programs.shojiwm.enable = true; }`), which can move
//! to lightnix.toml like those of configuration.nix ([`crate::migrate`]).
//!
//! Only the `modules` list of the `nixpkgs.lib.nixosSystem` call of the
//! configuration is looked at. [`FlakeAnalysis::rewrite`] takes out of the
//! text what moved, and the inputs nothing uses any more.

use std::collections::{HashMap, HashSet};

use rnix::ast::{self, HasEntry};
use rnix::{SyntaxKind, SyntaxNode, TextRange};
use rowan::ast::AstNode as _;

use crate::migrate::{self, Analysis, MigrateError, collapse_blank_lines, removal_span, static_attr, strip_parens};

/// An input of the flake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlakeInput {
    pub name: String,
    /// `url = "..."`, when written out.
    pub url: Option<String>,
    /// Whether it has `inputs.<x>.follows`: its own inputs are those of
    /// another, not those of its flake.lock.
    pub follows: bool,
    /// `flake = false`: a source, not a flake.
    pub is_flake: bool,
}

/// `<input>.nixosModules.<module>` in the `modules` list.
#[derive(Debug, Clone)]
pub struct ModuleImport {
    pub input: String,
    pub module: String,
    /// 1-based line.
    pub line: usize,
    range: TextRange,
}

/// A module written in the `modules` list (`{ ... }` or `{ pkgs, ... }: { ... }`).
#[derive(Debug)]
pub struct InlineModule {
    /// 1-based line where it starts; lines of its analysis count from it.
    pub line: usize,
    pub analysis: Analysis,
    range: TextRange,
}

impl InlineModule {
    /// The line in flake.nix of a line of [`Self::analysis`].
    pub fn line_of(&self, line: usize) -> usize {
        self.line + line - 1
    }
}

#[derive(Debug)]
pub struct FlakeAnalysis {
    /// The configuration found: `nixosConfigurations.<host>`.
    pub host: Option<String>,
    pub inputs: Vec<FlakeInput>,
    pub imports: Vec<ModuleImport>,
    pub modules: Vec<InlineModule>,
    source: String,
}

/// flake.nix after [`FlakeAnalysis::rewrite`].
#[derive(Debug)]
pub struct Rewritten {
    pub text: String,
    /// The inputs taken out, as nothing uses them any more.
    pub removed_inputs: Vec<String>,
}

/// Reads flake.nix; `None` when it has no `nixosSystem { modules = [ ... ]; }`
/// for `hostname` (or a single one).
pub fn analyze(source: &str, hostname: &str) -> Result<Option<FlakeAnalysis>, MigrateError> {
    let parse = rnix::Root::parse(source);
    if let Some(error) = parse.errors().first() {
        return Err(MigrateError::Syntax(error.to_string()));
    }
    let root = parse.tree();
    let Some(ast::Expr::AttrSet(top)) = root.expr().map(strip_parens) else {
        return Err(MigrateError::Shape("flake.nix is not an attribute set"));
    };
    let inputs = read_inputs(&top);

    // The `nixosSystem` calls, by the configuration they are.
    let mut calls: Vec<(Option<String>, ast::List)> = Vec::new();
    for node in root.syntax().descendants() {
        let Some(apply) = ast::Apply::cast(node) else { continue };
        let is_nixos_system = match apply.lambda().map(strip_parens) {
            Some(ast::Expr::Select(select)) => last_attr(&select).as_deref() == Some("nixosSystem"),
            Some(ast::Expr::Ident(ident)) => migrate::ident_text(&ident).as_deref() == Some("nixosSystem"),
            _ => false,
        };
        let Some(ast::Expr::AttrSet(args)) = apply.argument().map(strip_parens) else { continue };
        if !is_nixos_system {
            continue;
        }
        let modules = args.attrpath_values().find_map(|entry| {
            let keys = keys_of(&entry)?;
            (keys == ["modules"]).then(|| entry.value().map(strip_parens)).flatten()
        });
        if let Some(ast::Expr::List(list)) = modules {
            calls.push((host_of(apply.syntax()), list));
        }
    }
    let chosen = match calls.iter().position(|(host, _)| host.as_deref() == Some(hostname)) {
        Some(i) => calls.swap_remove(i),
        None if calls.len() == 1 => calls.remove(0),
        None => return Ok(None),
    };
    let (host, list) = chosen;

    let names: HashSet<&str> = inputs.iter().map(|i| i.name.as_str()).collect();
    let mut analysis = FlakeAnalysis {
        host,
        inputs: inputs.clone(),
        imports: Vec::new(),
        modules: Vec::new(),
        source: source.to_owned(),
    };
    for item in list.items() {
        let range = item.syntax().text_range();
        let line = line_of(source, range);
        match strip_parens(item) {
            ast::Expr::Select(select) => {
                let Some(base) = select.expr().map(strip_parens) else { continue };
                let ast::Expr::Ident(base) = base else { continue };
                let Some(base) = migrate::ident_text(&base) else { continue };
                let Some(attrs) = select_attrs(&select) else { continue };
                // `shojiwm.nixosModules.default`, `inputs.shojiwm.nixosModules.default`
                let found = match attrs.as_slice() {
                    [set, module] if set == "nixosModules" && names.contains(base.as_str()) => Some((base, module.clone())),
                    [input, set, module] if set == "nixosModules" && names.contains(input.as_str()) => {
                        Some((input.clone(), module.clone()))
                    }
                    _ => None,
                };
                if let Some((input, module)) = found {
                    analysis.imports.push(ModuleImport { input, module, line, range });
                }
            }
            ast::Expr::AttrSet(_) | ast::Expr::Lambda(_) => {
                let start: usize = range.start().into();
                let end: usize = range.end().into();
                if let Ok(module) = migrate::analyze(&source[start..end]) {
                    analysis.modules.push(InlineModule {
                        line,
                        analysis: module,
                        range,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(Some(analysis))
}

impl FlakeAnalysis {
    /// flake.nix without the imports of the inputs `moved`, and without the
    /// settings `settings` (by index into [`Self::modules`], the candidates
    /// of its analysis); modules left empty go too. Inputs of `moved` that
    /// nothing uses then, in flake.nix or as `used_elsewhere` tells, go
    /// from `inputs` and the arguments of `outputs`.
    pub fn rewrite(
        &self,
        moved: &HashSet<String>,
        settings: &HashMap<usize, HashSet<usize>>,
        used_elsewhere: impl Fn(&str) -> bool,
    ) -> Rewritten {
        let source = &self.source;
        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        for import in self.imports.iter().filter(|i| moved.contains(&i.input)) {
            let (start, end) = removal_span(source, import.range);
            edits.push((start, end, String::new()));
        }
        for (index, module) in self.modules.iter().enumerate() {
            let Some(chosen) = settings.get(&index).filter(|c| !c.is_empty()) else { continue };
            let text = module.analysis.rewrite(chosen);
            if is_empty_module(&text) {
                let (start, end) = removal_span(source, module.range);
                edits.push((start, end, String::new()));
            } else {
                edits.push((module.range.start().into(), module.range.end().into(), text.trim_end().to_owned()));
            }
        }
        let text = collapse_blank_lines(&apply_edits(source, edits));

        // The inputs nothing uses any more.
        let mut removed_inputs = Vec::new();
        let mut names: Vec<&String> = moved.iter().collect();
        names.sort();
        let mut text = text;
        for name in names {
            if uses(&text, name, false) != Some(false) || used_elsewhere(name) {
                continue;
            }
            if let Some(without) = without_input(&text, name) {
                text = without;
                removed_inputs.push(name.clone());
            }
        }
        Rewritten {
            text: collapse_blank_lines(&text),
            removed_inputs,
        }
    }
}

/// Whether the Nix `source` uses the input `name`: refers to `name` (other
/// than as an attribute name) or to `inputs.<name>`. Arguments named so
/// count with `arguments` (`{ shojiwm, ... }:` in a module given it by
/// `specialArgs`). `None` when it does not parse.
pub fn uses(source: &str, name: &str, arguments: bool) -> Option<bool> {
    let parse = rnix::Root::parse(source);
    if !parse.errors().is_empty() {
        return None;
    }
    let root = parse.tree();
    for node in root.syntax().descendants() {
        if node.kind() != SyntaxKind::NODE_IDENT || node.text() != name {
            continue;
        }
        let Some(parent) = node.parent() else { continue };
        let used = match parent.kind() {
            SyntaxKind::NODE_PAT_ENTRY => arguments,
            SyntaxKind::NODE_ATTRPATH => {
                // `inputs.<name>`, but not `programs.<name>` or a definition.
                let first = parent.children().next().is_some_and(|c| c == node);
                let select = parent.parent().and_then(ast::Select::cast);
                first
                    && select
                        .and_then(|s| s.expr())
                        .is_some_and(|e| matches!(strip_parens(e), ast::Expr::Ident(i) if migrate::ident_text(&i).as_deref() == Some("inputs")))
            }
            _ => true,
        };
        if used {
            return Some(true);
        }
    }
    Some(false)
}

/// The inputs declared: `inputs = { x.url = "..."; y = { url = ...; }; }`
/// or `inputs.x.url = "..."`.
fn read_inputs(top: &ast::AttrSet) -> Vec<FlakeInput> {
    let mut inputs: Vec<FlakeInput> = Vec::new();
    for entry in top.attrpath_values() {
        let Some(keys) = keys_of(&entry) else { continue };
        let Some(value) = entry.value() else { continue };
        match keys.as_slice() {
            [first] if first == "inputs" => {
                if let ast::Expr::AttrSet(set) = strip_parens(value) {
                    for entry in set.attrpath_values() {
                        let (Some(keys), Some(value)) = (keys_of(&entry), entry.value()) else { continue };
                        input_definition(&mut inputs, &keys, value);
                    }
                }
            }
            [first, rest @ ..] if first == "inputs" => input_definition(&mut inputs, rest, value),
            _ => {}
        }
    }
    inputs
}

/// `<name>.<rest> = value` in `inputs`.
fn input_definition(inputs: &mut Vec<FlakeInput>, keys: &[String], value: ast::Expr) {
    let Some((name, rest)) = keys.split_first() else { return };
    let index = match inputs.iter().position(|i| &i.name == name) {
        Some(i) => i,
        None => {
            inputs.push(FlakeInput {
                name: name.clone(),
                url: None,
                follows: false,
                is_flake: true,
            });
            inputs.len() - 1
        }
    };
    let value = strip_parens(value);
    match (rest, &value) {
        ([], ast::Expr::AttrSet(set)) => {
            for entry in set.attrpath_values() {
                let (Some(keys), Some(value)) = (keys_of(&entry), entry.value()) else { continue };
                let keys: Vec<String> = std::iter::once(name.clone()).chain(keys).collect();
                input_definition(inputs, &keys, value);
            }
        }
        ([key], ast::Expr::Str(string)) if key == "url" => inputs[index].url = migrate::static_string(string),
        ([key], ast::Expr::Ident(ident)) if key == "flake" => {
            inputs[index].is_flake = migrate::ident_text(ident).as_deref() != Some("false");
        }
        ([first, .., last], _) if first == "inputs" && last == "follows" => inputs[index].follows = true,
        ([first, _], ast::Expr::AttrSet(set)) if first == "inputs" => {
            if set.attrpath_values().any(|e| keys_of(&e).is_some_and(|k| k.last().map(String::as_str) == Some("follows"))) {
                inputs[index].follows = true;
            }
        }
        ([first], ast::Expr::AttrSet(set)) if first == "inputs" => {
            for entry in set.attrpath_values() {
                let (Some(keys), Some(value)) = (keys_of(&entry), entry.value()) else { continue };
                let keys: Vec<String> = [name.clone(), "inputs".to_owned()].into_iter().chain(keys).collect();
                input_definition(inputs, &keys, value);
            }
        }
        _ => {}
    }
}

/// flake.nix without the input `name`: its definitions in `inputs` and its
/// argument of `outputs`.
fn without_input(source: &str, name: &str) -> Option<String> {
    let root = rnix::Root::parse(source).ok().ok()?;
    let ast::Expr::AttrSet(top) = strip_parens(root.expr()?) else { return None };
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for entry in top.attrpath_values() {
        let Some(keys) = keys_of(&entry) else { continue };
        match keys.as_slice() {
            [first] if first == "inputs" => {
                if let Some(ast::Expr::AttrSet(set)) = entry.value().map(strip_parens) {
                    for inner in set.attrpath_values() {
                        if keys_of(&inner).is_some_and(|k| k.first() == Some(&name.to_owned())) {
                            spans.push(removal_span(source, inner.syntax().text_range()));
                        }
                    }
                }
            }
            [first, second, ..] if first == "inputs" && second == name => {
                spans.push(removal_span(source, entry.syntax().text_range()));
            }
            [first] if first == "outputs" => {
                let Some(ast::Expr::Lambda(lambda)) = entry.value().map(strip_parens) else { continue };
                let Some(ast::Param::Pattern(pattern)) = lambda.param() else { continue };
                for pat in pattern.pat_entries() {
                    if pat.ident().and_then(|i| migrate::ident_text(&i)).as_deref() == Some(name) {
                        spans.push(argument_span(source, pat.syntax().text_range()));
                    }
                }
            }
            _ => {}
        }
    }
    if spans.is_empty() {
        return None;
    }
    let edits = spans.into_iter().map(|(start, end)| (start, end, String::new())).collect();
    Some(apply_edits(source, edits))
}

/// What to cut for an argument of a pattern (`{ a, shojiwm, b }:`): it and
/// the comma after it, or before it when it is the last.
fn argument_span(source: &str, range: TextRange) -> (usize, usize) {
    let start: usize = range.start().into();
    let end: usize = range.end().into();
    let rest = &source[end..];
    let space = rest.len() - rest.trim_start().len();
    if rest[space..].starts_with(',') {
        let after = &source[end + space + 1..];
        let line_start = source[..start].rfind('\n').map_or(0, |i| i + 1);
        let alone = source[line_start..start].trim().is_empty();
        let spaces = after.len() - after.trim_start_matches([' ', '\t']).len();
        if alone && after[spaces..].starts_with('\n') {
            return (line_start, end + space + 1 + spaces + 1);
        }
        return (start, end + space + 1 + spaces);
    }
    let before = source[..start].trim_end();
    match before.strip_suffix(',') {
        Some(kept) => (kept.len(), end),
        None => (start, end),
    }
}

/// `edits` (start, end, replacement) applied, last first.
fn apply_edits(source: &str, mut edits: Vec<(usize, usize, String)>) -> String {
    edits.sort_by_key(|(start, end, _)| (*start, *end));
    edits.dedup_by_key(|(start, end, _)| (*start, *end));
    let mut out = source.to_owned();
    for (start, end, text) in edits.into_iter().rev() {
        out.replace_range(start..end, &text);
    }
    out
}

/// Whether a module's text sets nothing: `{ }`, `{ ... }: { }`.
fn is_empty_module(text: &str) -> bool {
    let Ok(root) = rnix::Root::parse(text).ok() else { return false };
    let mut expr = root.expr().map(strip_parens);
    loop {
        expr = match expr {
            Some(ast::Expr::Lambda(lambda)) => lambda.body().map(strip_parens),
            Some(ast::Expr::AttrSet(set)) => return set.entries().next().is_none(),
            _ => return false,
        };
    }
}

/// The configuration a node is in: `nixosConfigurations.<host> = ...`.
fn host_of(node: &SyntaxNode) -> Option<String> {
    let mut path: Vec<String> = Vec::new();
    for ancestor in node.ancestors() {
        if let Some(entry) = ast::AttrpathValue::cast(ancestor) {
            let mut keys = keys_of(&entry).unwrap_or_default();
            keys.append(&mut path);
            path = keys;
        }
    }
    let i = path.iter().position(|k| k == "nixosConfigurations")?;
    path.get(i + 1).cloned()
}

fn keys_of(entry: &ast::AttrpathValue) -> Option<Vec<String>> {
    entry.attrpath()?.attrs().map(|a| static_attr(&a)).collect()
}

fn select_attrs(select: &ast::Select) -> Option<Vec<String>> {
    if select.default_expr().is_some() {
        return None;
    }
    select.attrpath()?.attrs().map(|a| static_attr(&a)).collect()
}

fn last_attr(select: &ast::Select) -> Option<String> {
    select.attrpath()?.attrs().last().and_then(|a| static_attr(&a))
}

fn line_of(source: &str, range: TextRange) -> usize {
    let start: usize = range.start().into();
    source[..start].matches('\n').count() + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAKE: &str = r#"{
  description = "NixOS Configuration";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    shojiwm.url = "github:bea4dev/ShojiWM";
    ags.url = "github:aylur/ags";
    quickshell = {
      url = "github:quickshell-mirror/quickshell";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };
  inputs.other.url = "github:o/other";

  outputs = { nixpkgs, shojiwm, ags, quickshell, ... }@inputs:
    let
      system = "x86_64-linux";
    in
    {
      nixosConfigurations.nixos = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = { inherit inputs quickshell; };
        modules = [
          ./configuration.nix
          shojiwm.nixosModules.default
          inputs.other.nixosModules.foo

          {
            programs.shojiwm = {
              enable = true;
              initConfig = {
                enable = true;
                users = [ "bea4dev" ];
              };
            };
          }
          ({ pkgs, ... }: {
            networking.hostName = "nixos";
            environment.systemPackages = [ pkgs.hello ];
            nix.settings.max-jobs = system;
          })
        ];
      };
    };
}
"#;

    #[test]
    fn finds_inputs_imports_and_settings() {
        let analysis = analyze(FLAKE, "nixos").unwrap().unwrap();
        assert_eq!(analysis.host.as_deref(), Some("nixos"));
        let names: Vec<&str> = analysis.inputs.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["nixpkgs", "shojiwm", "ags", "quickshell", "other"]);
        assert_eq!(analysis.inputs[1].url.as_deref(), Some("github:bea4dev/ShojiWM"));
        assert!(!analysis.inputs[1].follows);
        assert!(analysis.inputs[3].follows);
        assert_eq!(analysis.inputs[3].url.as_deref(), Some("github:quickshell-mirror/quickshell"));
        let imports: Vec<(&str, &str, usize)> =
            analysis.imports.iter().map(|i| (i.input.as_str(), i.module.as_str(), i.line)).collect();
        assert_eq!(imports, [("shojiwm", "default", 25), ("other", "foo", 26)]);
        assert_eq!(analysis.modules.len(), 2);
        let paths: Vec<String> = analysis.modules[0].analysis.candidates.iter().map(|c| c.path.join(".")).collect();
        assert_eq!(
            paths,
            ["programs.shojiwm.enable", "programs.shojiwm.initConfig.enable", "programs.shojiwm.initConfig.users"]
        );
        assert_eq!(analysis.modules[0].line_of(analysis.modules[0].analysis.candidates[0].line), 30);
        let second: Vec<String> = analysis.modules[1].analysis.kept.iter().map(|k| k.path.join(".")).collect();
        assert_eq!(second, ["nix.settings.max-jobs"]);
    }

    #[test]
    fn rewrites_without_what_moved() {
        let analysis = analyze(FLAKE, "nixos").unwrap().unwrap();
        let moved: HashSet<String> = ["shojiwm".to_owned()].into();
        let all = |m: usize| (0..analysis.modules[m].analysis.candidates.len()).collect::<HashSet<usize>>();
        let settings: HashMap<usize, HashSet<usize>> = [(0, all(0)), (1, all(1))].into();
        let rewritten = analysis.rewrite(&moved, &settings, |_| false);
        assert_eq!(rewritten.removed_inputs, ["shojiwm"]);
        assert_eq!(
            rewritten.text,
            r#"{
  description = "NixOS Configuration";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    ags.url = "github:aylur/ags";
    quickshell = {
      url = "github:quickshell-mirror/quickshell";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };
  inputs.other.url = "github:o/other";

  outputs = { nixpkgs, ags, quickshell, ... }@inputs:
    let
      system = "x86_64-linux";
    in
    {
      nixosConfigurations.nixos = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = { inherit inputs quickshell; };
        modules = [
          ./configuration.nix
          inputs.other.nixosModules.foo

          ({ pkgs, ... }: {
            nix.settings.max-jobs = system;
          })
        ];
      };
    };
}
"#
        );

        // An input used elsewhere stays.
        let moved: HashSet<String> = ["other".to_owned(), "shojiwm".to_owned()].into();
        let rewritten = analysis.rewrite(&moved, &HashMap::new(), |name| name == "other");
        assert_eq!(rewritten.removed_inputs, ["shojiwm"]);
        assert!(rewritten.text.contains("inputs.other.url"));
        assert!(rewritten.text.contains("programs.shojiwm"));
        assert!(!rewritten.text.contains("nixosModules"));
    }

    #[test]
    fn uses_of_inputs() {
        assert_eq!(uses("{ inputs, ... }: { x = inputs.ags.packages; }", "ags", false), Some(true));
        assert_eq!(uses("{ config, ... }: { x = config.programs.ags.enable; }", "ags", false), Some(false));
        assert_eq!(uses("{ ags, ... }: { }", "ags", false), Some(false));
        assert_eq!(uses("{ ags, ... }: { }", "ags", true), Some(true));
        assert_eq!(uses("{ x = { inherit ags; }; }", "ags", false), Some(true));
        assert_eq!(uses("{ ags.enable = true; }", "ags", false), Some(false));
        assert_eq!(uses("{", "ags", false), None);
    }

    #[test]
    fn arguments() {
        let cut = |s: &str, name: &str| {
            let at = s.find(name).unwrap();
            let range = TextRange::new((at as u32).into(), ((at + name.len()) as u32).into());
            let (a, b) = argument_span(s, range);
            format!("{}{}", &s[..a], &s[b..])
        };
        assert_eq!(cut("{ a, b, c }:", "b"), "{ a, c }:");
        assert_eq!(cut("{ a, b }:", "b"), "{ a }:");
        assert_eq!(cut("{\n  a,\n  b,\n  c\n}:", "b"), "{\n  a,\n  c\n}:");
    }
}
