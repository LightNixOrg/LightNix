//! Moving the settings of a hand-written NixOS module (configuration.nix or
//! home.nix) to lightnix.toml (`lnix migrate`).
//!
//! Only definitions whose values are written out literally move: strings
//! (where `${pkgs.foo}` stays a store path, see `nix/lib/decode.nix`),
//! numbers, booleans, lists, attribute sets, relative paths and packages
//! (`pkgs.foo`, or `foo` under `with pkgs;`). Anything computed (function
//! calls, `lib.mkForce`, references to `config` or to `let` bindings) stays
//! in the Nix file. [`Analysis::rewrite`] takes the moved definitions out of
//! the Nix text, keeping everything else as written.

use std::collections::HashSet;

use rnix::ast::{self, AstToken as _, HasEntry, InterpolPart};
use rowan::ast::AstNode as _;
use rnix::TextRange;
use toml_edit::{Array, InlineTable, Value};

/// A package written in the Nix file: `pkgs.foo` or `foo` under
/// `with pkgs;`, maybe with `.override { ... }`.
#[derive(Debug, Clone)]
pub struct PackageRef {
    /// Attribute path in nixpkgs.
    pub name: String,
    pub overrides: Vec<(String, Value)>,
}

/// What a definition becomes in TOML.
#[derive(Debug, Clone)]
pub enum Converted {
    Value(Value),
    Package(PackageRef),
    /// A list of packages; of a list only partly written out literally, the
    /// packages that are.
    Packages(Vec<PackageRef>),
}

/// A definition that can move to lightnix.toml.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The option path, as TOML keys.
    pub path: Vec<String>,
    pub value: Converted,
    /// Comment lines written right above it, without `#`.
    pub comment: Vec<String>,
    /// 1-based line of the definition.
    pub line: usize,
}

/// A definition that stays in the Nix file, and why.
#[derive(Debug, Clone)]
pub struct Kept {
    pub path: Vec<String>,
    pub line: usize,
    pub reason: String,
}

#[derive(Debug)]
pub struct Analysis {
    pub candidates: Vec<Candidate>,
    pub kept: Vec<Kept>,
    source: String,
    bindings: Vec<Binding>,
}

#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error("the Nix file does not parse: {0}")]
    Syntax(String),
    #[error("the Nix file is not a module lnix can read: {0}")]
    Shape(&'static str),
}

/// A definition in the module's attribute set, as far as moving it goes.
#[derive(Debug)]
struct Binding {
    /// The `path = value;` node.
    range: TextRange,
    kind: BindingKind,
}

#[derive(Debug)]
enum BindingKind {
    /// Moves (the candidate) or stays (`None`).
    Leaf(Option<usize>),
    /// `path = { ... };`, whose definitions move or stay one by one.
    Set(Vec<Binding>),
    /// A list of which some elements move: the candidate and the elements.
    PartialList { candidate: usize, elements: Vec<TextRange> },
}

/// Names a module's top level declares rather than defines options with.
const STRUCTURE: &[&str] = &["imports", "options", "config", "disabledModules", "_module", "meta", "_file", "key"];

pub fn analyze(source: &str) -> Result<Analysis, MigrateError> {
    let parse = rnix::Root::parse(source);
    if let Some(error) = parse.errors().first() {
        return Err(MigrateError::Syntax(error.to_string()));
    }
    let root = parse.tree();
    let mut scope = Scope::default();
    let mut expr = root.expr().ok_or(MigrateError::Shape("it is empty"))?;
    // `{ config, pkgs, ... }:`, `let ... in`, `with pkgs;` around the set.
    let set = loop {
        expr = match expr {
            ast::Expr::Paren(paren) => paren.expr().ok_or(MigrateError::Shape("empty parentheses"))?,
            ast::Expr::Lambda(lambda) => {
                scope.bind_param(lambda.param());
                lambda.body().ok_or(MigrateError::Shape("a function without a body"))?
            }
            ast::Expr::LetIn(let_in) => {
                scope.bind_entries(&let_in);
                let_in.body().ok_or(MigrateError::Shape("`let` without a body"))?
            }
            ast::Expr::With(with) => {
                if !is_pkgs(with.namespace()) {
                    return Err(MigrateError::Shape("its attribute set is inside a `with` of something other than pkgs"));
                }
                scope.with_pkgs = true;
                with.body().ok_or(MigrateError::Shape("`with` without a body"))?
            }
            ast::Expr::AttrSet(set) if set.rec_token().is_none() => break set,
            ast::Expr::AttrSet(_) => return Err(MigrateError::Shape("its attribute set is `rec`")),
            _ => return Err(MigrateError::Shape("it is not an attribute set or a function returning one")),
        };
    };
    let mut analysis = Analysis {
        candidates: Vec::new(),
        kept: Vec::new(),
        source: source.to_owned(),
        bindings: Vec::new(),
    };
    analysis.bindings = analysis.walk(&set, &[], &scope, true);
    Ok(analysis)
}

#[derive(Default, Clone)]
struct Scope {
    /// Names bound by the function's arguments and `let`: under `with pkgs;`
    /// they still mean those, not packages.
    bound: HashSet<String>,
    with_pkgs: bool,
}

impl Scope {
    fn bind_param(&mut self, param: Option<ast::Param>) {
        match param {
            Some(ast::Param::Pattern(pattern)) => {
                for entry in pattern.pat_entries() {
                    if let Some(name) = entry.ident().and_then(|i| ident_text(&i)) {
                        self.bound.insert(name);
                    }
                }
                if let Some(name) = pattern.pat_bind().and_then(|b| b.ident()).and_then(|i| ident_text(&i)) {
                    self.bound.insert(name);
                }
            }
            Some(ast::Param::IdentParam(param)) => {
                if let Some(name) = param.ident().and_then(|i| ident_text(&i)) {
                    self.bound.insert(name);
                }
            }
            None => {}
        }
    }

    fn bind_entries(&mut self, entries: &impl HasEntry) {
        for entry in entries.attrpath_values() {
            if let Some(first) = entry.attrpath().and_then(|p| p.attrs().next())
                && let Some(name) = static_attr(&first)
            {
                self.bound.insert(name);
            }
        }
        for inherit in entries.inherits() {
            for attr in inherit.attrs() {
                if let Some(name) = static_attr(&attr) {
                    self.bound.insert(name);
                }
            }
        }
    }
}

impl Analysis {
    fn line(&self, range: TextRange) -> usize {
        let start: usize = range.start().into();
        self.source[..start].matches('\n').count() + 1
    }

    fn keep(&mut self, path: Vec<String>, range: TextRange, reason: impl Into<String>) -> Binding {
        let line = self.line(range);
        self.kept.push(Kept {
            path,
            line,
            reason: reason.into(),
        });
        Binding {
            range,
            kind: BindingKind::Leaf(None),
        }
    }

    fn walk(&mut self, set: &ast::AttrSet, prefix: &[String], scope: &Scope, top: bool) -> Vec<Binding> {
        let mut bindings = Vec::new();
        for entry in set.entries() {
            let range = entry.syntax().text_range();
            let entry = match entry {
                ast::Entry::Inherit(_) => {
                    bindings.push(self.keep(prefix.to_vec(), range, "`inherit`"));
                    continue;
                }
                ast::Entry::AttrpathValue(entry) => entry,
            };
            let keys: Option<Vec<String>> = entry.attrpath().and_then(|p| p.attrs().map(|a| static_attr(&a)).collect());
            let Some(keys) = keys.filter(|k| !k.is_empty()) else {
                bindings.push(self.keep(prefix.to_vec(), range, "a name computed in Nix"));
                continue;
            };
            let path: Vec<String> = prefix.iter().cloned().chain(keys.iter().cloned()).collect();
            if top && STRUCTURE.contains(&keys[0].as_str()) {
                // Part of the module's structure, not a setting.
                bindings.push(Binding {
                    range,
                    kind: BindingKind::Leaf(None),
                });
                continue;
            }
            let Some(value) = entry.value() else { continue };
            let mut inner_scope = scope.clone();
            let value = unwrap_with(value, &mut inner_scope);
            match value {
                Ok(ast::Expr::AttrSet(inner)) if inner.rec_token().is_none() => {
                    let children = self.walk(&inner, &path, &inner_scope, false);
                    bindings.push(Binding {
                        range,
                        kind: BindingKind::Set(children),
                    });
                }
                Ok(value) => {
                    let binding = self.leaf(path, range, &value, &inner_scope);
                    bindings.push(binding);
                }
                Err(reason) => bindings.push(self.keep(path, range, reason)),
            }
        }
        bindings
    }

    fn leaf(&mut self, path: Vec<String>, range: TextRange, value: &ast::Expr, scope: &Scope) -> Binding {
        let line = self.line(range);
        let comment = self.comment_above(range);
        // A list of packages may move in part.
        if let ast::Expr::List(list) = strip_parens(value.clone()) {
            let items: Vec<ast::Expr> = list.items().collect();
            let converted: Vec<Result<Conv, String>> = items.iter().map(|i| convert(i, scope)).collect();
            let packages = converted.iter().any(|c| matches!(c, Ok(Conv::Package(_))));
            if packages {
                let mut refs = Vec::new();
                let mut elements = Vec::new();
                let mut reasons = Vec::new();
                for (item, conv) in items.iter().zip(converted) {
                    match conv {
                        Ok(Conv::Package(package)) => {
                            refs.push(package);
                            elements.push(item.syntax().text_range());
                        }
                        Ok(_) => reasons.push("a value that is not a package".to_owned()),
                        Err(reason) => reasons.push(reason),
                    }
                }
                let candidate = self.candidates.len();
                self.candidates.push(Candidate {
                    path: path.clone(),
                    value: Converted::Packages(refs),
                    comment,
                    line,
                });
                if reasons.is_empty() {
                    return Binding {
                        range,
                        kind: BindingKind::Leaf(Some(candidate)),
                    };
                }
                reasons.dedup();
                self.kept.push(Kept {
                    path,
                    line,
                    reason: format!("elements that are not packages written out: {}", reasons.join("; ")),
                });
                return Binding {
                    range,
                    kind: BindingKind::PartialList { candidate, elements },
                };
            }
        }
        match convert(value, scope) {
            Ok(conv) => {
                let value = match conv {
                    Conv::Value(value) => Converted::Value(value),
                    Conv::Package(package) => Converted::Package(package),
                };
                let candidate = self.candidates.len();
                self.candidates.push(Candidate {
                    path,
                    value,
                    comment,
                    line,
                });
                Binding {
                    range,
                    kind: BindingKind::Leaf(Some(candidate)),
                }
            }
            Err(reason) => self.keep(path, range, reason),
        }
    }

    /// The comment lines right above `range`, if it starts its line.
    fn comment_above(&self, range: TextRange) -> Vec<String> {
        let start: usize = range.start().into();
        let line_start = self.source[..start].rfind('\n').map_or(0, |i| i + 1);
        if !self.source[line_start..start].trim().is_empty() {
            return Vec::new();
        }
        let mut comment = Vec::new();
        let mut lines = self.source[..line_start].lines().rev();
        for line in lines.by_ref() {
            match line.trim().strip_prefix('#') {
                Some(text) => comment.push(text.strip_prefix(' ').unwrap_or(text).to_owned()),
                None => break,
            }
        }
        comment.reverse();
        comment
    }

    /// The Nix text without the definitions of `moved` (indices into
    /// [`Analysis::candidates`]); sets left empty go too.
    pub fn rewrite(&self, moved: &HashSet<usize>) -> String {
        let mut ranges = Vec::new();
        collect_removals(&self.bindings, moved, &mut ranges);
        let mut out = self.source.clone();
        let mut spans: Vec<(usize, usize)> = ranges.iter().map(|r| self.removal_span(*r)).collect();
        spans.sort_unstable();
        spans.dedup();
        for (start, end) in spans.into_iter().rev() {
            out.replace_range(start..end, "");
        }
        collapse_blank_lines(&out)
    }

    /// What to cut for `range`: whole lines, with the comment above, when it
    /// has its lines to itself; otherwise it and the space after it.
    fn removal_span(&self, range: TextRange) -> (usize, usize) {
        removal_span(&self.source, range)
    }
}

/// What to cut of `source` for `range`: whole lines, with the comment above,
/// when it has its lines to itself; otherwise it and the space after it.
pub(crate) fn removal_span(source: &str, range: TextRange) -> (usize, usize) {
    let start: usize = range.start().into();
    let end: usize = range.end().into();
    let line_start = source[..start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = source[end..].find('\n').map_or(source.len(), |i| end + i + 1);
    let before = &source[line_start..start];
    let after = source[end..line_end].trim();
    if before.trim().is_empty() && (after.is_empty() || after.starts_with('#')) {
        let mut first = line_start;
        // The comment lines right above belong to it.
        while first > 0 {
            let previous_start = source[..first - 1].rfind('\n').map_or(0, |i| i + 1);
            if source[previous_start..first].trim().starts_with('#') {
                first = previous_start;
            } else {
                break;
            }
        }
        (first, line_end)
    } else {
        let rest = &source[end..];
        let space = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        (start, end + space)
    }
}

fn collect_removals(bindings: &[Binding], moved: &HashSet<usize>, out: &mut Vec<TextRange>) {
    for binding in bindings {
        if removed(binding, moved) {
            out.push(binding.range);
            continue;
        }
        match &binding.kind {
            BindingKind::Set(children) => collect_removals(children, moved, out),
            BindingKind::PartialList { candidate, elements } if moved.contains(candidate) => {
                out.extend(elements.iter().copied());
            }
            _ => {}
        }
    }
}

/// Whether nothing of `binding` stays.
fn removed(binding: &Binding, moved: &HashSet<usize>) -> bool {
    match &binding.kind {
        BindingKind::Leaf(Some(candidate)) => moved.contains(candidate),
        BindingKind::Leaf(None) | BindingKind::PartialList { .. } => false,
        BindingKind::Set(children) => !children.is_empty() && children.iter().all(|c| removed(c, moved)),
    }
}

/// At most one blank line in a row, and none right inside brackets, as
/// removing lines can leave them.
pub(crate) fn collapse_blank_lines(text: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        let previous_blank = lines.last().is_some_and(|l| l.trim().is_empty());
        let after_opening = lines.last().is_some_and(|l| l.trim_end().ends_with(['{', '[']));
        if trimmed.is_empty() && (previous_blank || after_opening) {
            continue;
        }
        if trimmed.starts_with(['}', ']']) {
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
        }
        lines.push(line);
    }
    lines.concat()
}

enum Conv {
    Value(Value),
    Package(PackageRef),
}

pub(crate) fn strip_parens(mut expr: ast::Expr) -> ast::Expr {
    while let ast::Expr::Paren(paren) = &expr {
        match paren.expr() {
            Some(inner) => expr = inner,
            None => break,
        }
    }
    expr
}

/// `with pkgs; x` is x with packages in scope.
fn unwrap_with(expr: ast::Expr, scope: &mut Scope) -> Result<ast::Expr, String> {
    let mut expr = strip_parens(expr);
    while let ast::Expr::With(with) = &expr {
        if !is_pkgs(with.namespace()) {
            return Err("`with` of something other than pkgs".to_owned());
        }
        scope.with_pkgs = true;
        expr = strip_parens(with.body().ok_or("`with` without a body")?);
    }
    Ok(expr)
}

fn is_pkgs(expr: Option<ast::Expr>) -> bool {
    matches!(expr.map(strip_parens), Some(ast::Expr::Ident(ident)) if ident_text(&ident).as_deref() == Some("pkgs"))
}

pub(crate) fn ident_text(ident: &ast::Ident) -> Option<String> {
    ident.ident_token().map(|t| t.text().to_owned())
}

/// A name written out: `foo`, `"foo"`.
pub(crate) fn static_attr(attr: &ast::Attr) -> Option<String> {
    match attr {
        ast::Attr::Ident(ident) => ident_text(ident),
        ast::Attr::Str(string) => static_string(string),
        ast::Attr::Dynamic(_) => None,
    }
}

pub(crate) fn static_string(string: &ast::Str) -> Option<String> {
    let mut text = String::new();
    for part in string.normalized_parts() {
        match part {
            InterpolPart::Literal(literal) => text.push_str(&literal),
            InterpolPart::Interpolation(_) => return None,
        }
    }
    Some(text)
}

/// A package reference: `pkgs.a.b`, or `a.b` under `with pkgs;` where `a`
/// is not bound otherwise.
fn package_name(expr: &ast::Expr, scope: &Scope) -> Option<String> {
    match expr {
        ast::Expr::Select(select) if select.default_expr().is_none() => {
            let attrs: Option<Vec<String>> = select.attrpath()?.attrs().map(|a| static_attr(&a)).collect();
            let attrs = attrs?;
            match strip_parens(select.expr()?) {
                ast::Expr::Ident(ident) => {
                    let base = ident_text(&ident)?;
                    if base == "pkgs" {
                        Some(attrs.join("."))
                    } else if scope.with_pkgs && !scope.bound.contains(&base) {
                        Some(std::iter::once(base).chain(attrs).collect::<Vec<_>>().join("."))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        ast::Expr::Ident(ident) => {
            let name = ident_text(ident)?;
            (scope.with_pkgs && !scope.bound.contains(&name) && !matches!(name.as_str(), "true" | "false" | "null"))
                .then_some(name)
        }
        _ => None,
    }
}

fn convert(expr: &ast::Expr, scope: &Scope) -> Result<Conv, String> {
    let expr = strip_parens(expr.clone());
    if let Some(name) = package_name(&expr, scope) {
        return Ok(Conv::Package(PackageRef {
            name,
            overrides: Vec::new(),
        }));
    }
    match &expr {
        ast::Expr::Str(string) => convert_string(string, scope).map(Conv::Value),
        ast::Expr::Literal(literal) => match literal.kind() {
            ast::LiteralKind::Integer(int) => int.value().map(|v| Conv::Value(v.into())).map_err(|e| e.to_string()),
            ast::LiteralKind::Float(float) => float.value().map(|v| Conv::Value(v.into())).map_err(|e| e.to_string()),
            ast::LiteralKind::Uri(uri) => Ok(Conv::Value(uri.syntax().text().into())),
        },
        ast::Expr::Ident(ident) => match ident_text(ident).as_deref() {
            Some("true") => Ok(Conv::Value(true.into())),
            Some("false") => Ok(Conv::Value(false.into())),
            Some("null") => Err("null".to_owned()),
            Some(name) => Err(format!("refers to `{name}`")),
            None => Err("an expression".to_owned()),
        },
        ast::Expr::UnaryOp(op) if op.operator() == Some(ast::UnaryOpKind::Negate) => {
            match op.expr().map(|e| convert(&e, scope)) {
                Some(Ok(Conv::Value(Value::Integer(i)))) => Ok(Conv::Value((-*i.value()).into())),
                Some(Ok(Conv::Value(Value::Float(f)))) => Ok(Conv::Value((-*f.value()).into())),
                _ => Err("an expression".to_owned()),
            }
        }
        ast::Expr::PathRel(path) => {
            let text = path.syntax().text().to_string();
            if path.parts().iter().any(|p| matches!(p, InterpolPart::Interpolation(_))) {
                Err("a path computed in Nix".to_owned())
            } else if text.starts_with("./") || text.starts_with("../") {
                Ok(Conv::Value(text.into()))
            } else {
                Ok(Conv::Value(format!("./{text}").into()))
            }
        }
        ast::Expr::PathAbs(_) | ast::Expr::PathHome(_) | ast::Expr::PathSearch(_) => {
            Err("an absolute path, which Nix copies to the store".to_owned())
        }
        ast::Expr::List(list) => {
            let mut array = Array::new();
            for item in list.items() {
                match convert(&item, scope)? {
                    Conv::Value(value) => array.push(value),
                    Conv::Package(_) => return Err("a list mixing packages and other values".to_owned()),
                }
            }
            Ok(Conv::Value(Value::Array(array)))
        }
        ast::Expr::AttrSet(set) if set.rec_token().is_none() && set.inherits().next().is_none() => {
            let mut table = InlineTable::new();
            for entry in set.attrpath_values() {
                let keys: Option<Vec<String>> = entry.attrpath().and_then(|p| p.attrs().map(|a| static_attr(&a)).collect());
                let keys = keys.ok_or("a name computed in Nix")?;
                let value = match convert(&entry.value().ok_or("a definition without a value")?, scope)? {
                    Conv::Value(value) => value,
                    Conv::Package(_) => return Err("packages inside an attribute set".to_owned()),
                };
                insert_dotted(&mut table, &keys, value)?;
            }
            Ok(Conv::Value(Value::InlineTable(table)))
        }
        ast::Expr::Apply(apply) => {
            // `pkgs.foo.override { ... }`
            let lambda = apply.lambda().map(strip_parens);
            if let Some(ast::Expr::Select(select)) = &lambda
                && let Some(attrs) = select.attrpath().map(|p| p.attrs().map(|a| static_attr(&a)).collect::<Option<Vec<_>>>())
                && let Some(attrs) = attrs
                && attrs.last().map(String::as_str) == Some("override")
                && let Some(name) = package_reference(select, &attrs[..attrs.len() - 1], scope)
                && let Some(ast::Expr::AttrSet(args)) = apply.argument().map(strip_parens)
            {
                let Conv::Value(Value::InlineTable(table)) = convert(&ast::Expr::AttrSet(args), scope)? else {
                    return Err("`.override` with arguments computed in Nix".to_owned());
                };
                let overrides = table.iter().map(|(k, v)| (k.to_owned(), v.clone())).collect();
                return Ok(Conv::Package(PackageRef { name, overrides }));
            }
            Err("a function call".to_owned())
        }
        ast::Expr::LetIn(_) | ast::Expr::LegacyLet(_) => Err("`let`".to_owned()),
        ast::Expr::IfElse(_) => Err("`if`".to_owned()),
        ast::Expr::Lambda(_) => Err("a function".to_owned()),
        ast::Expr::With(_) => Err("`with`".to_owned()),
        ast::Expr::BinOp(_) => Err("an operation (`++`, `//`, ...)".to_owned()),
        ast::Expr::Select(_) => Err("refers to another value".to_owned()),
        ast::Expr::AttrSet(_) => Err("a `rec` set or `inherit`".to_owned()),
        _ => Err("an expression".to_owned()),
    }
}

/// The package that `select` without its last `attrs` (`.override`) names.
fn package_reference(select: &ast::Select, attrs: &[String], scope: &Scope) -> Option<String> {
    if attrs.is_empty() {
        let ast::Expr::Ident(ident) = strip_parens(select.expr()?) else { return None };
        let name = ident_text(&ident)?;
        return (scope.with_pkgs && !scope.bound.contains(&name)).then_some(name);
    }
    match strip_parens(select.expr()?) {
        ast::Expr::Ident(ident) => {
            let base = ident_text(&ident)?;
            if base == "pkgs" {
                Some(attrs.join("."))
            } else if scope.with_pkgs && !scope.bound.contains(&base) {
                Some(std::iter::once(base).chain(attrs.iter().cloned()).collect::<Vec<_>>().join("."))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn insert_dotted(table: &mut InlineTable, keys: &[String], value: Value) -> Result<(), String> {
    let (first, rest) = keys.split_first().ok_or("an empty name")?;
    if rest.is_empty() {
        if table.contains_key(first) {
            return Err(format!("`{first}` defined twice"));
        }
        table.insert(first, value);
        return Ok(());
    }
    if !table.contains_key(first) {
        table.insert(first, Value::InlineTable(InlineTable::new()));
    }
    match table.get_mut(first) {
        Some(Value::InlineTable(inner)) => insert_dotted(inner, rest, value),
        _ => Err(format!("`{first}` defined twice")),
    }
}

/// A string written out; `${pkgs.foo}` (or `${foo}` under `with pkgs;`)
/// stays as `${pkgs.foo}`, which lnix reads as that package's store path.
fn convert_string(string: &ast::Str, scope: &Scope) -> Result<Value, String> {
    let mut text = String::new();
    for part in string.normalized_parts() {
        match part {
            InterpolPart::Literal(literal) => {
                if literal.contains("${pkgs.") {
                    return Err("a string with `${pkgs.` written in it".to_owned());
                }
                text.push_str(&literal);
            }
            InterpolPart::Interpolation(interpol) => {
                let expr = interpol.expr().map(strip_parens).ok_or("an empty `${}`")?;
                let name = package_name(&expr, scope).ok_or("a string with values computed in Nix")?;
                if !name.chars().all(|c| c.is_ascii_alphanumeric() || "_.+-".contains(c)) {
                    return Err("a string with values computed in Nix".to_owned());
                }
                text.push_str(&format!("${{pkgs.{name}}}"));
            }
        }
    }
    Ok(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"# Edit this configuration file to define what should be installed on
# your system.
{ config, pkgs, lib, ... }:
let
  myScript = pkgs.writeShellScriptBin "hi" "echo hi";
in
{
  imports = [ ./hardware-configuration.nix ];

  # Use the systemd-boot EFI boot loader.
  boot.loader.systemd-boot.enable = true;
  boot.kernelPackages = pkgs.linuxPackages_latest;

  networking.hostName = "nixos"; # Define your hostname.
  time.timeZone = "Asia/Tokyo";

  services.pipewire = {
    enable = true;
    alsa.enable = true;
    jack.enable = lib.mkDefault true;
  };

  services.openssh = {
    enable = true;
    ports = [ 22 2222 ];
  };

  users.users.alice = {
    isNormalUser = true;
    extraGroups = [ "wheel" ];
    shell = pkgs.zsh;
  };

  environment.systemPackages = with pkgs; [
    vim
    git # version control
    myScript
    (catppuccin-gtk.override { variant = "mocha"; accents = [ "blue" ]; })
    (pkgs.hello.overrideAttrs (old: { }))
  ];

  programs.zsh.promptInit = ''
    source ${pkgs.zsh-powerlevel10k}/share/zsh-powerlevel10k/powerlevel10k.zsh-theme
    [[ ! -f ~/.p10k.zsh ]] || source ~/.p10k.zsh
  '';
  environment.sessionVariables.OPENSSL_DIR = "${pkgs.openssl.dev}";
  environment.variables.EDITOR = config.programs.neovim.package;
  hardware.display.edid.packages = [ ./edid.bin ];

  system.stateVersion = "26.05"; # Did you read the comment?
}
"#;

    fn moved(analysis: &Analysis, path: &str) -> Option<usize> {
        analysis.candidates.iter().position(|c| c.path.join(".") == path)
    }

    #[test]
    fn finds_what_moves() {
        let analysis = analyze(CONFIG).unwrap();
        let paths: Vec<String> = analysis.candidates.iter().map(|c| c.path.join(".")).collect();
        assert_eq!(
            paths,
            [
                "boot.loader.systemd-boot.enable",
                "boot.kernelPackages",
                "networking.hostName",
                "time.timeZone",
                "services.pipewire.enable",
                "services.pipewire.alsa.enable",
                "services.openssh.enable",
                "services.openssh.ports",
                "users.users.alice.isNormalUser",
                "users.users.alice.extraGroups",
                "users.users.alice.shell",
                "environment.systemPackages",
                "programs.zsh.promptInit",
                "environment.sessionVariables.OPENSSL_DIR",
                "hardware.display.edid.packages",
                "system.stateVersion",
            ]
        );
        let kept: Vec<String> = analysis.kept.iter().map(|k| k.path.join(".")).collect();
        assert_eq!(
            kept,
            ["services.pipewire.jack.enable", "environment.systemPackages", "environment.variables.EDITOR"]
        );

        let c = |path| &analysis.candidates[moved(&analysis, path).unwrap()];
        assert_eq!(c("boot.loader.systemd-boot.enable").comment, ["Use the systemd-boot EFI boot loader."]);
        let Converted::Package(kernel) = &c("boot.kernelPackages").value else { panic!() };
        assert_eq!(kernel.name, "linuxPackages_latest");
        assert!(kernel.overrides.is_empty());
        let Converted::Packages(packages) = &c("environment.systemPackages").value else { panic!() };
        let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["vim", "git", "catppuccin-gtk"]);
        assert_eq!(packages[2].overrides[0].0, "variant");
        let Converted::Value(prompt) = &c("programs.zsh.promptInit").value else { panic!() };
        assert_eq!(
            prompt.as_str().unwrap(),
            "source ${pkgs.zsh-powerlevel10k}/share/zsh-powerlevel10k/powerlevel10k.zsh-theme\n\
             [[ ! -f ~/.p10k.zsh ]] || source ~/.p10k.zsh\n"
        );
        let Converted::Value(dir) = &c("environment.sessionVariables.OPENSSL_DIR").value else { panic!() };
        assert_eq!(dir.as_str(), Some("${pkgs.openssl.dev}"));
        let Converted::Value(edid) = &c("hardware.display.edid.packages").value else { panic!() };
        assert_eq!(edid.to_string(), r#"["./edid.bin"]"#);
    }

    #[test]
    fn rewrites_without_what_moved() {
        let analysis = analyze(CONFIG).unwrap();
        let all: HashSet<usize> = (0..analysis.candidates.len()).collect();
        let rewritten = analysis.rewrite(&all);
        assert_eq!(
            rewritten,
            r#"# Edit this configuration file to define what should be installed on
# your system.
{ config, pkgs, lib, ... }:
let
  myScript = pkgs.writeShellScriptBin "hi" "echo hi";
in
{
  imports = [ ./hardware-configuration.nix ];

  services.pipewire = {
    jack.enable = lib.mkDefault true;
  };

  environment.systemPackages = with pkgs; [
    myScript
    (pkgs.hello.overrideAttrs (old: { }))
  ];

  environment.variables.EDITOR = config.programs.neovim.package;
}
"#
        );
        rnix::Root::parse(&rewritten).ok().unwrap();

        // Only some.
        let some: HashSet<usize> = [moved(&analysis, "time.timeZone").unwrap()].into();
        let rewritten = analysis.rewrite(&some);
        assert!(!rewritten.contains("timeZone"));
        assert!(rewritten.contains("networking.hostName = \"nixos\"; # Define your hostname.\n\n  services.pipewire"));
    }

    #[test]
    fn let_bindings_are_not_packages() {
        let analysis = analyze("{ pkgs, ... }: let vim = 1; in { environment.systemPackages = with pkgs; [ vim ]; }").unwrap();
        assert!(analysis.candidates.is_empty());
        assert_eq!(analysis.kept.len(), 1);
    }
}
