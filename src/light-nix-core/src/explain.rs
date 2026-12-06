//! Turning Nix evaluation errors into diagnostics that point into
//! `lightnix.toml`.
//!
//! The module system reports problems with option definitions as messages
//! naming the option and the files that define it; LightNix's own errors
//! (`nix/lib/decode.nix`, `nix/nixos/module.nix`) name the option or package
//! in backticks. Both are matched here by their wording, and anything else
//! is shown as Nix wrote it, with the source line when Nix gives a position.

use std::ops::Range;
use std::path::Path;

use serde::Deserialize;

use crate::diagnostic::{Diagnostic, Report, display_name, offset_of, widen};
use crate::locate::{Location, Locator, Segment, parse_option_path};
use crate::nix_log::{Log, Message};
use crate::suggest;

pub struct Context<'a> {
    /// `lightnix.toml`, as evaluated.
    pub toml_path: &'a Path,
    pub toml_text: &'a str,
    /// Reads other files that errors point into, such as configuration.nix.
    pub read: &'a dyn Fn(&Path) -> Option<String>,
    /// nixpkgs attributes close to a missing one, for did-you-mean hints.
    pub similar_packages: &'a dyn Fn(&str) -> Vec<String>,
    /// Whose options lightnix.toml sets.
    pub options: Options,
}

/// The options lightnix.toml sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Options {
    Nixos,
    HomeManager,
    /// Those of a project's development shell: few enough to list.
    Shell,
}

impl Options {
    fn not_an_option(self) -> &'static str {
        match self {
            Options::Nixos => "not a NixOS option",
            Options::HomeManager => "not a home-manager option",
            Options::Shell => "not an option of the shell",
        }
    }

    /// Where to look for an option named `name`.
    fn search(self, name: &str) -> Option<String> {
        match self {
            Options::Nixos => Some(format!("https://search.nixos.org/options?query={name}")),
            Options::HomeManager => Some(format!("https://home-manager-options.extranix.com/?query={name}")),
            Options::Shell => None,
        }
    }
}

/// A problem in lightnix.toml found by `nix/cli/check.nix`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Problem {
    /// Not an option.
    Unknown { path: Vec<PathPart>, siblings: Vec<String> },
    /// A group of options set to a value.
    Group { path: Vec<PathPart>, examples: Vec<String> },
    Type { path: Vec<PathPart>, expected: String },
    /// Not an attribute of nixpkgs.
    Package {
        path: Vec<PathPart>,
        name: String,
        siblings: Vec<String>,
    },
    Recipe {
        path: Vec<PathPart>,
        package: String,
        recipe: String,
    },
    /// The package's recipe needs `lightnix.primaryUser`.
    User { path: Vec<PathPart>, package: String },
    /// A single value that other files set too.
    Conflict {
        path: Vec<PathPart>,
        others: Vec<OtherDefinition>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OtherDefinition {
    pub file: String,
    /// The value, as Nix prints it.
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum PathPart {
    Name(String),
    Index(usize),
}

/// The diagnostics for an evaluation: its warnings, then its errors in the
/// order of the file. `problems` (from `nix/cli/check.nix`) and the error
/// that stopped the evaluation often overlap; each place is reported once.
pub fn explain(log: &Log, problems: &[Problem], cx: &Context) -> Report {
    let mut explainer = Explainer {
        cx,
        locator: Locator::new(cx.toml_text).ok(),
        report: Report::new(),
    };
    for warning in log.warnings() {
        explainer.warning(warning);
    }
    let mut errors: Vec<Diagnostic> = problems.iter().map(|p| explainer.problem(p)).collect();
    if let Some(error) = log.error() {
        let found = errors.len();
        for diagnostic in explainer.error(error) {
            if !errors[..found].iter().any(|e| same_place(e, &diagnostic)) {
                errors.push(diagnostic);
            }
        }
    }
    // Errors in lightnix.toml by position, then the others.
    errors.sort_by_key(|d| match d.labels.first() {
        Some(label) if label.file == cx.toml_path => (0, label.span.start),
        Some(_) => (1, 0),
        None => (2, 0),
    });
    for error in errors {
        explainer.report.push(error);
    }
    explainer.report
}

fn same_place(a: &Diagnostic, b: &Diagnostic) -> bool {
    match (a.labels.first(), b.labels.first()) {
        (Some(a), Some(b)) => a.file == b.file && a.span == b.span,
        _ => false,
    }
}

struct Explainer<'a> {
    cx: &'a Context<'a>,
    locator: Option<Locator>,
    report: Report,
}

/// One `- In `file': value` line of a module system message.
#[derive(Debug, PartialEq, Eq)]
struct Definition {
    file: String,
    value: String,
}

impl Explainer<'_> {
    fn warning(&mut self, message: &Message) {
        let text = message.raw.strip_prefix("trace: ").unwrap_or(&message.raw);
        // home-manager traces its warnings as `warning: ...`.
        let text = text.strip_prefix("warning: ").unwrap_or(text);
        self.report.push(Diagnostic::warning(requote(text)));
    }

    fn error(&mut self, message: &Message) -> Vec<Diagnostic> {
        let raw = message.raw.trim_start();
        let headline = raw.lines().next().unwrap_or("");
        if let Some(option) = option_in(headline, "The option `", "' does not exist") {
            vec![self.no_such_option(option, raw)]
        } else if let Some(option) = option_in(headline, "A definition for option `", "' is not of type `") {
            vec![self.wrong_type(option, headline, raw)]
        } else if let Some(option) = option_in(headline, "The option `", "' has conflicting definition values")
            .or_else(|| option_in(headline, "The unique option `", "' is defined multiple times"))
        {
            vec![self.conflict(option, raw)]
        } else if let Some(option) = option_in(headline, "The option `", "' is used but not defined") {
            vec![self.undefined(option)]
        } else if let Some(assertions) = raw.strip_prefix("Failed assertions:") {
            self.assertions(assertions)
        } else if let Some(refusal) = raw.strip_prefix("Refusing to evaluate package '") {
            vec![self.refused(refusal)]
        } else if let Some(own) = raw.strip_prefix("lightnix: ") {
            vec![self.lightnix(own).unwrap_or_else(|| self.generic(message))]
        } else {
            vec![self.generic(message)]
        }
    }

    fn problem(&mut self, problem: &Problem) -> Diagnostic {
        let (Problem::Unknown { path, .. }
        | Problem::Group { path, .. }
        | Problem::Type { path, .. }
        | Problem::Package { path, .. }
        | Problem::Recipe { path, .. }
        | Problem::User { path, .. }
        | Problem::Conflict { path, .. }) = problem;
        let segments: Vec<Segment> = path
            .iter()
            .map(|part| match part {
                PathPart::Name(name) => Segment::Key(name.clone()),
                PathPart::Index(index) => Segment::Index(*index),
            })
            .collect();
        let shown = show_path(path);
        let location = self.locate(&segments, None).filter(|l| l.matched == segments.len());
        let key = location.as_ref().and_then(Location::key_or_value);
        let value = location.as_ref().and_then(Location::value_or_key);
        let mut elsewhere = Vec::new();
        let (diagnostic, span, label) = match problem {
            Problem::Unknown { siblings, .. } => {
                let name = shown.rsplit('.').next().unwrap_or(&shown);
                let parent = shown.strip_suffix(name).unwrap_or("");
                let close: Vec<String> = suggest::closest(name, siblings.iter().map(String::as_str), 3)
                    .into_iter()
                    .map(|c| format!("{parent}{c}"))
                    .collect();
                let diagnostic = Diagnostic::error(format!("the option `{shown}` does not exist"));
                let diagnostic = if !close.is_empty() {
                    diagnostic.with_help(format!("did you mean {}?", backticked(&close)))
                } else if let Some(search) = self.cx.options.search(name) {
                    diagnostic.with_help(format!("search the options at {search}"))
                } else {
                    let options: Vec<String> = siblings
                        .iter()
                        .filter(|s| !s.starts_with('_'))
                        .map(|s| format!("{parent}{s}"))
                        .collect();
                    diagnostic.with_help(format!("the options here are {}", backticked(&options)))
                };
                (diagnostic, key, self.not_an_option())
            }
            Problem::Group { examples, .. } => {
                let examples: Vec<String> = examples.iter().take(3).map(|e| format!("{shown}.{e}")).collect();
                let diagnostic = Diagnostic::error(format!("`{shown}` is a group of options, not an option"))
                    .with_help(format!("set the options in it, such as {}", backticked(&examples)));
                (diagnostic, value, "expected a table of options".to_owned())
            }
            Problem::Type { expected, .. } => {
                let message = match path.iter().rposition(|p| matches!(p, PathPart::Name(_))) {
                    Some(last) if last + 1 < path.len() => {
                        format!("an element of `{}` has the wrong type", show_path(&path[..=last]))
                    }
                    _ => format!("`{shown}` has a value of the wrong type"),
                };
                let mut diagnostic = Diagnostic::error(message);
                let written = location.as_ref().and_then(|l| l.value.clone());
                if let Some(help) = written.and_then(|span| type_hint(expected, &self.cx.toml_text[span])) {
                    diagnostic = diagnostic.with_help(help);
                }
                (diagnostic, value, format!("expected {expected}"))
            }
            Problem::Package { name, siblings, .. } => {
                let close = suggest::closest(name, siblings.iter().map(String::as_str), 3);
                let diagnostic = Diagnostic::error(format!("`{name}` is not a package in nixpkgs"));
                let diagnostic = if close.is_empty() {
                    diagnostic
                        .with_help(format!("search for it at https://search.nixos.org/packages?query={name}"))
                } else {
                    diagnostic.with_help(format!("did you mean {}?", backticked(&close)))
                };
                (diagnostic, value, "not in nixpkgs".to_owned())
            }
            Problem::Recipe { package, recipe, .. } => (
                Diagnostic::error(format!("there is no recipe `{recipe}` for `{package}`"))
                    .with_help("`recipe = \"plain\"` installs the package without a recipe"),
                value,
                "no such recipe in this nixpkgs".to_owned(),
            ),
            Problem::Conflict { others, .. } => {
                let mut diagnostic = Diagnostic::error(format!("`{shown}` is set to different values"))
                    .with_help("it holds a single value, so set it in one place only and remove the other");
                for other in others {
                    let file = Path::new(&other.file);
                    match self.source(file).and_then(|text| find_in_nix(&text, &shown)) {
                        Some(span) => elsewhere.push((file.to_owned(), span, format!("set to {} here", other.value))),
                        None => {
                            diagnostic = diagnostic
                                .with_note(format!("{} sets it to {}", display_name(file), other.value));
                        }
                    }
                }
                let files: Vec<String> = others.iter().map(|o| display_name(Path::new(&o.file))).collect();
                (diagnostic, value, format!("also set in {}", files.join(", ")))
            }
            Problem::User { package, .. } => (
                Diagnostic::error(format!("installing `{package}` needs lightnix.primaryUser"))
                    .with_help("name the main user: `lnix set lightnix.primaryUser <user>`"),
                value,
                "its recipe sets things up for a user".to_owned(),
            ),
        };
        let Some(span) = span else {
            return diagnostic;
        };
        self.add_toml_source();
        let mut diagnostic = diagnostic.with_label(self.cx.toml_path, span, label);
        for (file, span, label) in elsewhere {
            diagnostic = diagnostic.with_label(&file, span, label);
        }
        diagnostic
    }

    fn not_an_option(&self) -> String {
        self.cx.options.not_an_option().to_owned()
    }

    fn no_such_option(&mut self, option: &str, raw: &str) -> Diagnostic {
        let shown = show_option(option);
        let mut diagnostic = Diagnostic::error(format!("the option `{shown}` does not exist"));
        let label = self.not_an_option();
        diagnostic = self.label_definitions(diagnostic, option, raw, |location| {
            (location.key_or_value(), label.clone())
        });
        let suggestions = raw
            .lines()
            .find(|line| line.starts_with("Did you mean "))
            .map(nix_quoted)
            .unwrap_or_default();
        match suggestions.as_slice() {
            [] => {
                let name = shown.rsplit('.').next().unwrap_or(&shown);
                match self.cx.options.search(name) {
                    Some(search) => diagnostic.with_help(format!("search the options at {search}")),
                    None => diagnostic,
                }
            }
            [one] => diagnostic.with_help(format!("did you mean `{one}`?")),
            many => diagnostic.with_help(format!("did you mean one of {}?", backticked(many))),
        }
    }

    fn wrong_type(&mut self, option: &str, headline: &str, raw: &str) -> Diagnostic {
        let expected = headline
            .split_once("' is not of type `")
            .and_then(|(_, rest)| rest.rsplit_once("'."))
            .map_or("", |(ty, _)| ty);
        let shown = show_option(option);
        let mut written = None;
        let mut diagnostic = Diagnostic::error(format!("`{shown}` has a value of the wrong type"));
        diagnostic = self.label_definitions(diagnostic, option, raw, |location| {
            written = location.value.clone();
            (location.value_or_key(), format!("expected {expected}"))
        });
        if diagnostic.labels.is_empty() {
            diagnostic = diagnostic.with_note(format!("expected {expected}"));
        }
        if let Some(help) = written.and_then(|span| type_hint(expected, &self.cx.toml_text[span])) {
            diagnostic = diagnostic.with_help(help);
        }
        diagnostic
    }

    fn conflict(&mut self, option: &str, raw: &str) -> Diagnostic {
        let shown = show_option(option);
        let definitions = definitions(raw);
        let others: Vec<&Definition> = definitions.iter().filter(|d| !self.is_toml(&d.file)).collect();
        let elsewhere: Vec<String> = others.iter().map(|d| display_name(Path::new(&d.file))).collect();
        let mut diagnostic = Diagnostic::error(format!("`{shown}` is set to different values"));
        diagnostic = self.label_definitions(diagnostic, option, raw, |location| {
            let message = match elsewhere.as_slice() {
                [] => "set here".to_owned(),
                files => format!("also set in {}", files.join(", ")),
            };
            (location.value_or_key(), message)
        });
        for other in &others {
            let file = Path::new(&other.file);
            let span = self.source(file).and_then(|text| find_in_nix(&text, &shown));
            diagnostic = match span {
                Some(span) if !diagnostic.labels.is_empty() => {
                    diagnostic.with_label(file, span, format!("set to {} here", other.value))
                }
                _ => diagnostic.with_note(format!("{} sets it to {}", display_name(file), other.value)),
            };
        }
        diagnostic.with_help("it holds a single value, so set it in one place only and remove the other")
    }

    fn undefined(&mut self, option: &str) -> Diagnostic {
        let shown = show_option(option);
        let mut diagnostic = Diagnostic::error(format!("`{shown}` must be set"));
        if let Some(location) = self.locate(&parse_option_path(option), None)
            && let Some(span) = location.key_or_value()
        {
            diagnostic = diagnostic.with_label(self.cx.toml_path, span, format!("`{shown}` is missing here"));
            self.add_toml_source();
        }
        diagnostic.with_help(format!("set it, e.g. `lnix set {shown} <value>`"))
    }

    fn assertions(&mut self, text: &str) -> Vec<Diagnostic> {
        let mut items: Vec<String> = Vec::new();
        for line in text.trim().lines() {
            match line.strip_prefix("- ") {
                Some(first) => items.push(first.to_owned()),
                None => match items.last_mut() {
                    Some(item) => {
                        item.push('\n');
                        item.push_str(line);
                    }
                    None if !line.trim().is_empty() => items.push(line.to_owned()),
                    None => {}
                },
            }
        }
        items
            .iter()
            .map(|item| {
                let item = requote(item.trim());
                let (headline, rest) = first_sentence(&item);
                let mut diagnostic = Diagnostic::error(headline);
                if let Some(span) = self.related_setting(&item) {
                    diagnostic = diagnostic.with_label(self.cx.toml_path, span, "related setting");
                    self.add_toml_source();
                }
                if !rest.is_empty() {
                    diagnostic = diagnostic.with_note(rest);
                }
                diagnostic
            })
            .collect()
    }

    fn refused(&mut self, text: &str) -> Diagnostic {
        let (name, rest) = text.split_once('\'').unwrap_or((text, ""));
        let reason = rest
            .split_once("because ")
            .map_or(rest, |(_, reason)| reason)
            .lines()
            .next()
            .unwrap_or("")
            .replace(['‘', '’'], "");
        let package = package_name(name);
        let mut diagnostic = Diagnostic::error(format!("nixpkgs refuses to evaluate `{name}`: {reason}"));
        let path = [Segment::Key("lightnix".into()), Segment::Key("packages".into())];
        if let Some(location) = self.locate(&path, Some(package))
            && location.key.is_none()
            && let Some(span) = location.value
        {
            diagnostic = diagnostic.with_label(self.cx.toml_path, span, "installed here");
            self.add_toml_source();
        }
        if reason.contains("unfree") {
            diagnostic.with_help(format!(
                "to allow it, add \"{package}\" to lightnix.allowUnfree (`lnix install` does this for the packages it installs)"
            ))
        } else if reason.contains("insecure") {
            diagnostic.with_help(format!(
                "to accept the risk, add \"{name}\" to nixpkgs.config.permittedInsecurePackages"
            ))
        } else {
            diagnostic
        }
    }

    /// LightNix's own errors; see the throws in nix/lib and nix/nixos.
    fn lightnix(&mut self, text: &str) -> Option<Diagnostic> {
        let names = backtick_quoted(text);
        if text.contains("is not an attribute of nixpkgs") {
            let [option, attribute, ..] = names.as_slice() else {
                return None;
            };
            let mut diagnostic = Diagnostic::error(format!("`{attribute}` is not a package in nixpkgs"));
            if let Some(location) = self.locate(&parse_option_path(option), Some(attribute))
                && let Some(span) = location.value_or_key()
            {
                diagnostic = diagnostic.with_label(self.cx.toml_path, span, "not in nixpkgs");
                self.add_toml_source();
            }
            let similar = (self.cx.similar_packages)(attribute);
            if !similar.is_empty() {
                diagnostic = diagnostic.with_help(format!("did you mean {}?", backticked(&similar)));
            }
            return Some(diagnostic);
        }
        // nix/lib/versions.nix
        if text.contains("`lnix rebuild` pins it") {
            let [option, spec, ..] = names.as_slice() else {
                return None;
            };
            let rest = text.split_once(&format!("`{spec}` ")).map_or("", |(_, rest)| rest);
            let (what, help) = rest.split_once("; ").unwrap_or((rest, ""));
            let mut diagnostic = Diagnostic::error(format!("`{spec}` {what}"));
            if let Some(location) = self.locate(&parse_option_path(option), Some(spec))
                && let Some(span) = location.value_or_key()
            {
                diagnostic = diagnostic.with_label(self.cx.toml_path, span, "this version");
                self.add_toml_source();
            }
            if !help.is_empty() {
                diagnostic = diagnostic.with_help(help.trim().to_owned());
            }
            return Some(diagnostic);
        }
        if text.starts_with("recipe `") {
            let [recipe, package, ..] = names.as_slice() else {
                return None;
            };
            let mut diagnostic = Diagnostic::error(format!("there is no recipe `{recipe}` for `{package}`"));
            let path = parse_option_path("lightnix.packages.*.recipe");
            if let Some(location) = self.locate(&path, Some(package))
                && let Some(span) = location.value_or_key()
            {
                diagnostic = diagnostic.with_label(self.cx.toml_path, span, "no such recipe in this nixpkgs");
                self.add_toml_source();
            }
            return Some(diagnostic.with_help("`recipe = \"plain\"` installs the package without a recipe"));
        }
        if text.contains("needs `lightnix.primaryUser` to be set") {
            let package = names.first()?;
            let mut diagnostic = Diagnostic::error(format!("installing `{package}` needs lightnix.primaryUser"));
            if let Some(location) = self.locate(&parse_option_path("lightnix.packages"), Some(package))
                && location.key.is_none()
                && let Some(span) = location.value
            {
                diagnostic = diagnostic.with_label(self.cx.toml_path, span, "its recipe sets things up for a user");
                self.add_toml_source();
            }
            return Some(diagnostic.with_help("name the main user: `lnix set lightnix.primaryUser <user>`"));
        }
        None
    }

    fn generic(&mut self, message: &Message) -> Diagnostic {
        let raw = requote(message.raw.trim());
        let (headline, rest) = raw.split_once('\n').unwrap_or((&raw, ""));
        let mut diagnostic = Diagnostic::error(headline);
        if !rest.trim().is_empty() {
            diagnostic = diagnostic.with_note(rest.trim());
        }
        if let Some(position) = &message.position
            && let Some(text) = self.source(&position.file)
            && let Some(offset) = offset_of(&text, position.line, position.column)
        {
            let span = token_at(&text, offset);
            return diagnostic.with_label(&position.file, span, "here");
        }
        // The innermost option being evaluated, if the user set it.
        let option = message
            .text
            .lines()
            .rev()
            .find_map(|line| option_in(line.trim(), "… while evaluating the option `", "'"));
        if let Some(option) = option {
            let path = parse_option_path(option);
            if let Some(location) = self.locate(&path, None)
                && location.matched == path.len()
                && let Some(span) = location.value_or_key()
            {
                diagnostic = diagnostic.with_label(
                    self.cx.toml_path,
                    span,
                    format!("while evaluating `{}`", show_option(option)),
                );
                self.add_toml_source();
            }
        }
        diagnostic
    }

    /// Labels the definitions in lightnix.toml listed in `raw`, and notes
    /// the files with other definitions when none is in lightnix.toml.
    fn label_definitions(
        &mut self,
        mut diagnostic: Diagnostic,
        option: &str,
        raw: &str,
        mut label: impl FnMut(&Location) -> (Option<Range<usize>>, String),
    ) -> Diagnostic {
        let definitions = definitions(raw);
        let in_toml = definitions.is_empty() || definitions.iter().any(|d| self.is_toml(&d.file));
        let path = parse_option_path(option);
        if in_toml
            && let Some(location) = self.locate(&path, None)
            && let (Some(span), message) = label(&location)
        {
            diagnostic = diagnostic.with_label(self.cx.toml_path, span, message);
            self.add_toml_source();
        } else {
            let others: Vec<&Definition> = definitions.iter().filter(|d| !self.is_toml(&d.file)).collect();
            for definition in others {
                let file = Path::new(&definition.file);
                let span = self.source(file).and_then(|text| find_in_nix(&text, &show_option(option)));
                diagnostic = match span {
                    Some(span) => diagnostic.with_label(file, span, "set here"),
                    None => diagnostic.with_note(format!("set in {}", definition.file)),
                };
            }
        }
        diagnostic
    }

    fn locate(&self, path: &[Segment], element: Option<&str>) -> Option<Location> {
        self.locator.as_ref()?.locate(path, element)
    }

    /// The deepest setting in lightnix.toml named in free text, such as an
    /// assertion message mentioning `users.users.bob.isNormalUser`.
    fn related_setting(&self, text: &str) -> Option<Range<usize>> {
        text.split(|c: char| c.is_whitespace() || "`',;:()=?".contains(c))
            .map(|word| word.trim_end_matches('.'))
            .filter(|word| word.contains('.') && !word.starts_with('.'))
            .filter_map(|word| self.locate(&parse_option_path(word), None))
            .filter(|location| location.matched >= 2)
            .max_by_key(|location| location.matched)
            .and_then(|location| location.key_or_value())
    }

    fn is_toml(&self, file: &str) -> bool {
        let file = Path::new(file);
        file == self.cx.toml_path
            || std::fs::canonicalize(file).ok() == std::fs::canonicalize(self.cx.toml_path).ok()
                && file.exists()
            // Flakes evaluate a copy in the store.
            || (file.starts_with("/nix/store") && file.file_name() == self.cx.toml_path.file_name())
    }

    fn add_toml_source(&mut self) {
        self.report.add_source(self.cx.toml_path, self.cx.toml_text.to_owned());
    }

    fn source(&mut self, file: &Path) -> Option<String> {
        if let Some(text) = self.report.sources.get(file) {
            return Some(text.clone());
        }
        let text = if file == self.cx.toml_path {
            self.cx.toml_text.to_owned()
        } else {
            (self.cx.read)(file)?
        };
        self.report.add_source(file, text.clone());
        Some(text)
    }
}

/// The option named between `prefix` and `suffix` at the start of `line`.
fn option_in<'a>(line: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(prefix)?;
    let end = rest.find(suffix)?;
    Some(&rest[..end])
}

/// An option path for people: without the list-element segments the module
/// system adds (`"[definition 1-entry 2]"`).
fn show_option(option: &str) -> String {
    match option.find(".\"[definition ") {
        Some(end) => option[..end].to_owned(),
        None => option.to_owned(),
    }
}

/// A path from check.nix for people: `a.b."c.d"[2].e`.
fn show_path(path: &[PathPart]) -> String {
    let mut shown = String::new();
    for part in path {
        match part {
            PathPart::Name(name) => {
                if !shown.is_empty() {
                    shown.push('.');
                }
                if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || "_-'".contains(c)) {
                    shown.push_str(name);
                } else {
                    shown.push_str(&format!("{name:?}"));
                }
            }
            PathPart::Index(index) => shown.push_str(&format!("[{index}]")),
        }
    }
    shown
}

/// The `- In `file': value` lines of a module system message.
fn definitions(raw: &str) -> Vec<Definition> {
    let mut definitions: Vec<Definition> = Vec::new();
    let mut open = false;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("- In `")
            && let Some((file, value)) = rest.split_once("': ")
        {
            definitions.push(Definition {
                file: file.to_owned(),
                value: value.to_owned(),
            });
            open = true;
        } else if line.trim().is_empty() || !line.starts_with(' ') {
            open = false;
        } else if open && let Some(last) = definitions.last_mut() {
            last.value.push('\n');
            last.value.push_str(line);
        }
    }
    definitions
}

/// Where a Nix file sets `option`, when that is clear: the only place it
/// is written in full, or else the only `name =` of its last component.
fn find_in_nix(text: &str, option: &str) -> Option<Range<usize>> {
    fn only(mut matches: impl Iterator<Item = Range<usize>>) -> Option<Range<usize>> {
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }
    let word = |c: char| c.is_alphanumeric() || "_-'".contains(c);
    let assigned = |end: usize| text[end..].trim_start_matches([' ', '\t']).starts_with('=')
        && !text[end..].trim_start_matches([' ', '\t']).starts_with("==");
    let bounded = |start: usize, end: usize| {
        !text[..start].ends_with(|c: char| word(c) || c == '.') && !text[end..].starts_with(word)
    };
    let full = text
        .match_indices(option)
        .map(|(i, _)| i..i + option.len())
        .filter(|r| bounded(r.start, r.end) && assigned(r.end));
    if let Some(span) = only(full) {
        return Some(span);
    }
    let name = option.rsplit('.').next()?;
    let short = text
        .match_indices(name)
        .map(|(i, _)| i..i + name.len())
        .filter(|r| !text[..r.start].ends_with(|c: char| word(c)) && !text[r.end..].starts_with(word))
        .filter(|r| assigned(r.end));
    only(short)
}

/// Names quoted Nix-style, as `name'.
fn nix_quoted(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let end = after
            .char_indices()
            .find(|&(i, c)| c == '\'' && !after[i + 1..].starts_with(|c: char| c.is_alphanumeric()))
            .map(|(i, _)| i);
        let Some(end) = end else { break };
        names.push(after[..end].to_owned());
        rest = &after[end + 1..];
    }
    names
}

/// Names quoted Markdown-style, as `name`.
fn backtick_quoted(text: &str) -> Vec<&str> {
    text.split('`').skip(1).step_by(2).collect()
}

/// Rewrites Nix-style `quotes' as `quotes`.
fn requote(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        out.push_str(&rest[..=start]);
        let after = &rest[start + 1..];
        let close = after
            .char_indices()
            .take_while(|&(_, c)| c != '`' && c != '\n')
            .find(|&(i, c)| c == '\'' && !after[i + 1..].starts_with(|c: char| c.is_alphanumeric()))
            .map(|(i, _)| i);
        match close {
            Some(end) => {
                out.push_str(&after[..end]);
                out.push('`');
                rest = &after[end + 1..];
            }
            None => {
                // Already Markdown-style, or unbalanced.
                let end = after.find('`').map_or(after.len(), |i| i + 1);
                out.push_str(&after[..end]);
                rest = &after[end..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn backticked(names: &[impl AsRef<str>]) -> String {
    let names: Vec<String> = names.iter().map(|n| format!("`{}`", n.as_ref())).collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

/// Splits off the first sentence of a message that NixOS wrapped by hand;
/// the rest keeps its lines.
fn first_sentence(text: &str) -> (String, &str) {
    let first_line = text.lines().next().unwrap_or("");
    if first_line.len() == text.len() {
        return (text.to_owned(), "");
    }
    match first_line.find(". ") {
        Some(end) => (text[..=end].to_owned(), text[end + 2..].trim_start()),
        None => {
            // The sentence goes on over the next lines.
            let end = text.find(". ").or_else(|| text.find(".\n")).map_or(text.len(), |i| i + 1);
            (text[..end].replace('\n', " "), text[end..].trim_start())
        }
    }
}

/// `lib.getName`: the name of `name-1.2.3`.
fn package_name(name: &str) -> &str {
    name.match_indices('-')
        .find(|(i, _)| name[i + 1..].starts_with(|c: char| c.is_ascii_digit()))
        .map_or(name, |(i, _)| &name[..i])
}

/// A hint for values that are almost right as TOML: quoted booleans and
/// numbers, and numbers where a string is expected.
fn type_hint(expected: &str, written: &str) -> Option<String> {
    let unquoted = written
        .strip_prefix('"')
        .and_then(|w| w.strip_suffix('"'))
        .or_else(|| written.strip_prefix('\'').and_then(|w| w.strip_suffix('\'')));
    match unquoted {
        Some(value @ ("true" | "false")) if expected.contains("boolean") => {
            Some(format!("write `{value}` without quotes"))
        }
        Some(value) if expected.contains("integer") && value.parse::<i64>().is_ok() => {
            Some(format!("write `{value}` without quotes"))
        }
        Some(value) if expected == "boolean" && matches!(value, "yes" | "on" | "no" | "off") => {
            Some("write `true` or `false`".to_owned())
        }
        None if expected.contains("string") && written.parse::<f64>().is_ok() => {
            Some(format!("quote it: `\"{written}\"`"))
        }
        _ => None,
    }
}

/// The identifier or symbol at `offset`, for labels at a Nix position.
fn token_at(text: &str, offset: usize) -> Range<usize> {
    let word = |c: char| c.is_alphanumeric() || "_-'".contains(c);
    let len = text[offset..].find(|c: char| !word(c)).unwrap_or(text.len() - offset);
    widen(text, offset..offset + len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nix_log::Message;

    const TOML_PATH: &str = "/etc/nixos/lightnix.toml";
    const TOML: &str = r#"[lightnix]
packages = [
  "firefox",
  { name = "steam", recipe = "nope" },
  "docker",
  "nodejs@20.15.1",
]

[networking]
hostname = "x"
hostName = "other"

[networking.firewall]
enable = "yes"
allowedTCPPorts = [22, "a"]

[programs.firefox]
package = "firefxo"

[users.users.bob]
extraGroups = ["x"]
"#;

    fn explain_raw(raw: &str) -> Report {
        explain_message(Message {
            level: 0,
            text: format!("error: {raw}"),
            raw: raw.to_owned(),
            position: None,
        })
    }

    fn explain_message(message: Message) -> Report {
        explain_all(Some(message), &[])
    }

    fn explain_all(message: Option<Message>, problems: &[Problem]) -> Report {
        let log = Log {
            messages: message.into_iter().collect(),
            other: Vec::new(),
        };
        let read = |path: &Path| (path == Path::new("/etc/nixos/configuration.nix")).then(|| NIX.to_owned());
        let similar = |name: &str| if name == "firefxo" { vec!["firefox".to_owned()] } else { Vec::new() };
        explain(
            &log,
            problems,
            &Context {
                toml_path: Path::new(TOML_PATH),
                toml_text: TOML,
                read: &read,
                similar_packages: &similar,
                options: Options::Nixos,
            },
        )
    }

    const NIX: &str = "{ ... }:\n{\n  networking.hostName = nixos;\n}\n";

    fn labelled(report: &Report) -> Vec<(&str, &str)> {
        report.diagnostics[0]
            .labels
            .iter()
            .map(|l| (&report.sources[&l.file][l.span.clone()], l.message.as_str()))
            .collect()
    }

    #[test]
    fn unknown_options() {
        let report = explain_raw(
            "The option `networking.hostname' does not exist. Definition values:\n\
             - In `/etc/nixos/lightnix.toml': \"x\"\n\n\
             Did you mean `networking.hostName', `networking.hostConf' or `networking.hostFiles'?",
        );
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.message, "the option `networking.hostname` does not exist");
        assert_eq!(labelled(&report), [("hostname", "not a NixOS option")]);
        assert_eq!(
            diagnostic.help,
            ["did you mean one of `networking.hostName`, `networking.hostConf` or `networking.hostFiles`?"]
        );
    }

    #[test]
    fn unknown_options_elsewhere_are_not_labelled_in_the_toml() {
        let report = explain_raw(
            "The option `networking.hostname' does not exist. Definition values:\n\
             - In `/etc/nixos/configuration.nix': \"x\"",
        );
        assert_eq!(report.diagnostics[0].notes, ["set in /etc/nixos/configuration.nix"]);
    }

    #[test]
    fn wrong_types() {
        let report = explain_raw(
            "A definition for option `networking.firewall.enable' is not of type `boolean'. Definition values:\n\
             - In `/etc/nixos/lightnix.toml': \"yes\"",
        );
        assert_eq!(labelled(&report), [("\"yes\"", "expected boolean")]);
        assert_eq!(report.diagnostics[0].help, ["write `true` or `false`"]);

        let report = explain_raw(
            "A definition for option `networking.firewall.allowedTCPPorts.\"[definition 1-entry 2]\"' is not of type \
             `16 bit unsigned integer; between 0 and 65535 (both inclusive)'. Definition values:\n\
             - In `/etc/nixos/lightnix.toml': \"a\"",
        );
        assert_eq!(
            report.diagnostics[0].message,
            "`networking.firewall.allowedTCPPorts` has a value of the wrong type"
        );
        assert_eq!(
            labelled(&report),
            [(
                "\"a\"",
                "expected 16 bit unsigned integer; between 0 and 65535 (both inclusive)"
            )]
        );
    }

    #[test]
    fn conflicts() {
        let report = explain_raw(
            "The option `networking.hostName' has conflicting definition values:\n\
             - In `/etc/nixos/lightnix.toml': \"other\"\n\
             - In `/etc/nixos/configuration.nix': \"nixos\"\n\
             Use `lib.mkForce value` or `lib.mkDefault value` to change the priority on any of these definitions.",
        );
        assert_eq!(
            labelled(&report),
            [
                ("\"other\"", "also set in configuration.nix"),
                ("networking.hostName", "set to \"nixos\" here")
            ]
        );
    }

    #[test]
    fn assertions() {
        let report = explain_raw(
            "\nFailed assertions:\n\
             - Exactly one of users.users.bob.isSystemUser and users.users.bob.isNormalUser must be set.\n\n\
             - users.users.bob.group is unset. This used to default to\n\
             nogroup, but this is unsafe.\n",
        );
        assert_eq!(report.diagnostics.len(), 2);
        assert_eq!(labelled(&report), [("bob", "related setting")]);
        assert_eq!(report.diagnostics[1].message, "users.users.bob.group is unset.");
        assert_eq!(
            report.diagnostics[1].notes,
            ["This used to default to\nnogroup, but this is unsafe."]
        );
    }

    #[test]
    fn refused_packages() {
        let report = explain_raw(
            "Refusing to evaluate package 'steam-1.0.0.87' in /nix/store/x/package.nix:47 because it has an \
             unfree license (‘unfreeRedistributable’)\na) To temporarily allow unfree packages...",
        );
        let diagnostic = &report.diagnostics[0];
        assert_eq!(
            diagnostic.message,
            "nixpkgs refuses to evaluate `steam-1.0.0.87`: it has an unfree license (unfreeRedistributable)"
        );
        assert_eq!(labelled(&report), [("{ name = \"steam\", recipe = \"nope\" }", "installed here")]);
        assert!(diagnostic.help[0].contains("add \"steam\" to lightnix.allowUnfree"));
    }

    #[test]
    fn lightnix_errors() {
        let report = explain_raw("lightnix: `programs.firefox.package`: `firefxo` is not an attribute of nixpkgs");
        assert_eq!(labelled(&report), [("\"firefxo\"", "not in nixpkgs")]);
        assert_eq!(report.diagnostics[0].help, ["did you mean `firefox`?"]);

        let report =
            explain_raw("lightnix: recipe `nope` for package `steam` does not exist or does not apply to this nixpkgs");
        assert_eq!(labelled(&report), [("\"nope\"", "no such recipe in this nixpkgs")]);

        let report = explain_raw("lightnix: installing `docker` needs `lightnix.primaryUser` to be set");
        assert_eq!(labelled(&report), [("\"docker\"", "its recipe sets things up for a user")]);

        let report = explain_raw(
            "lightnix: `lightnix.packages.*`: `nodejs@20.15.1` is not pinned in lnix.lock; `lnix rebuild` pins it",
        );
        assert_eq!(labelled(&report), [("\"nodejs@20.15.1\"", "this version")]);
        assert_eq!(report.diagnostics[0].message, "`nodejs@20.15.1` is not pinned in lnix.lock");
        assert_eq!(report.diagnostics[0].help, ["`lnix rebuild` pins it"]);
    }

    #[test]
    fn errors_with_a_position() {
        let report = explain_message(Message {
            level: 0,
            text: "error: undefined variable 'nixos'".into(),
            raw: "undefined variable 'nixos'".into(),
            position: Some(crate::nix_log::Position {
                file: "/etc/nixos/configuration.nix".into(),
                line: 3,
                column: 25,
            }),
        });
        assert_eq!(report.diagnostics[0].message, "undefined variable 'nixos'");
        assert_eq!(labelled(&report), [("nixos", "here")]);
    }

    #[test]
    fn other_errors_point_at_the_option_being_evaluated() {
        let report = explain_message(Message {
            level: 0,
            text: "error:\n       … while evaluating the option `networking.firewall.enable':\n\n       error: boom".into(),
            raw: "boom".into(),
            position: None,
        });
        assert_eq!(labelled(&report), [("\"yes\"", "while evaluating `networking.firewall.enable`")]);
    }

    fn problems(json: &str) -> Vec<Problem> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn problems_are_reported_in_file_order_once() {
        let problems = problems(
            r#"[
              {"kind": "type", "path": ["networking", "firewall", "allowedTCPPorts", 1], "expected": "16 bit unsigned integer"},
              {"kind": "unknown", "path": ["networking", "hostname"], "siblings": ["hostName", "domain"]},
              {"kind": "recipe", "path": ["lightnix", "packages", 1, "recipe"], "package": "steam", "recipe": "nope"}
            ]"#,
        );
        let error = Message {
            level: 0,
            text: String::new(),
            raw: "The option `networking.hostname' does not exist. Definition values:\n\
                  - In `/etc/nixos/lightnix.toml': \"x\""
                .into(),
            position: None,
        };
        let report = explain_all(Some(error), &problems);
        let messages: Vec<&str> = report.diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "there is no recipe `nope` for `steam`",
                "the option `networking.hostname` does not exist",
                "an element of `networking.firewall.allowedTCPPorts` has the wrong type",
            ]
        );
        assert_eq!(report.diagnostics[1].help, ["did you mean `networking.hostName`?"]);
        let spans: Vec<&str> = report.diagnostics.iter().map(|d| &TOML[d.labels[0].span.clone()]).collect();
        assert_eq!(spans, ["\"nope\"", "hostname", "\"a\""]);
    }

    #[test]
    fn conflicts_found_by_the_check_label_both_files() {
        let problems = problems(
            r#"[{"kind": "conflict", "path": ["networking", "hostName"],
                 "others": [{"file": "/etc/nixos/configuration.nix", "value": "\"nixos\""}]}]"#,
        );
        let report = explain_all(None, &problems);
        assert_eq!(
            labelled(&report),
            [("\"other\"", "also set in configuration.nix"), ("networking.hostName", "set to \"nixos\" here")]
        );
    }

    #[test]
    fn requotes_nix_quotes() {
        assert_eq!(requote("Did you mean `a.b', `c' or `d'?"), "Did you mean `a.b`, `c` or `d`?");
        assert_eq!(requote("use `lib.mkForce value` here"), "use `lib.mkForce value` here");
        assert_eq!(requote("the option `a.\"it's\"' x"), "the option `a.\"it's\"` x");
        assert_eq!(nix_quoted("Did you mean `a.b', `c' or `d'?"), ["a.b", "c", "d"]);
    }

    #[test]
    fn finds_options_in_nix_files() {
        let text = "{\n  networking.hostname = \"a\";\n  services.x = { enable = true; };\n}\n";
        assert_eq!(find_in_nix(text, "networking.hostname").map(|r| &text[r]), Some("networking.hostname"));
        assert_eq!(find_in_nix(text, "services.x.enable").map(|r| &text[r]), Some("enable"));
        assert_eq!(find_in_nix("{ a.enable = 1; b.enable = 2; }", "c.enable"), None);
        assert_eq!(find_in_nix("{ x = a.enable == 1; }", "c.enable"), None);
    }

    #[test]
    fn first_sentences() {
        assert_eq!(first_sentence("one line. Two."), ("one line. Two.".to_owned(), ""));
        assert_eq!(first_sentence("a b. c\nd"), ("a b.".to_owned(), "c\nd"));
        assert_eq!(first_sentence("a long\nsentence. Then\nmore"), ("a long sentence.".to_owned(), "Then\nmore"));
    }

    #[test]
    fn package_names() {
        assert_eq!(package_name("steam-1.0.0.87"), "steam");
        assert_eq!(package_name("nerd-fonts-fira-code-3.4"), "nerd-fonts-fira-code");
        assert_eq!(package_name("hello"), "hello");
    }
}
