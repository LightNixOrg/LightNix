//! Generating recipes (`nix/recipes/<scope>/generated.toml`) from the schema IR.
//!
//! A module with both `<module>.enable` and `<module>.package`, whose package
//! defaults to `pkgs.<attr>`, is a candidate recipe for `<attr>`. Only
//! `programs.*` modules are applied automatically: they exist to install a
//! program properly, whereas installing a package does not mean its service
//! should run. Everything else becomes a suggestion for the CLI.
//!
//! home-manager's `programs.*` modules write the configuration files of their
//! programs, and fail to activate where the user has one already, so for
//! home-manager every candidate is a suggestion ([`suggestions`]).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::schema::raw::{RawDocument, RawOption, Visibility};

/// A module that could install the package `attr`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Candidate {
    pub attr: String,
    pub module: Vec<String>,
}

impl Candidate {
    fn enable_path(&self) -> String {
        let mut path = self.module.join(".");
        path.push_str(".enable");
        path
    }

    fn is_program(&self) -> bool {
        self.module.first().is_some_and(|ns| ns == "programs")
    }
}

/// Result of enabling a candidate's module on its own (`nix/recipes/verify.nix`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Verification {
    pub evaluates: bool,
    #[serde(default)]
    pub builds: bool,
    #[serde(default)]
    pub failed_assertions: Vec<String>,
    /// The module puts the package into `environment.systemPackages`.
    #[serde(default)]
    pub installs: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Recipe {
    pub name: String,
    pub matches: Vec<String>,
    /// `None` keeps the default (`environment.systemPackages`).
    pub install: Option<bool>,
    /// Options set to `true`.
    pub enable: Vec<String>,
    pub suggest: Vec<String>,
    /// Why a candidate was not applied automatically.
    pub note: Option<String>,
}

pub fn candidates(document: &RawDocument) -> Vec<Candidate> {
    let options: HashMap<&[String], &RawOption> = document
        .options
        .iter()
        .map(|option| (option.path.as_slice(), option))
        .collect();
    let mut found: Vec<Candidate> = document
        .options
        .iter()
        .filter_map(|package| {
            let (last, module) = package.path.split_last()?;
            if last != "package" || module.len() < 2 || !user_facing(package) {
                return None;
            }
            let mut enable_path = module.to_vec();
            enable_path.push("enable".to_owned());
            let enable = options.get(enable_path.as_slice())?;
            let is_bool = enable.ty.as_ref().is_some_and(|ty| ty.name == "bool");
            if !is_bool || !user_facing(enable) {
                return None;
            }
            Some(Candidate {
                attr: default_attr(package.default.as_ref()?)?,
                module: module.to_vec(),
            })
        })
        .collect();
    found.sort_by(|a, b| (&a.attr, &a.module).cmp(&(&b.attr, &b.module)));
    found
}

/// The candidates that would be applied automatically, i.e. that need
/// verifying: the only `programs.*` module for their package.
pub fn to_verify(candidates: &[Candidate]) -> Vec<Candidate> {
    by_attr(candidates)
        .into_values()
        .filter_map(|group| match programs(&group).as_slice() {
            [only] => Some((*only).clone()),
            _ => None,
        })
        .collect()
}

/// `verified` is `None` when verification was skipped; candidates are then
/// applied but still installed explicitly, which is always safe.
pub fn build(
    candidates: &[Candidate],
    verified: Option<&HashMap<Candidate, Result<Verification, String>>>,
) -> Vec<Recipe> {
    by_attr(candidates)
        .into_iter()
        .map(|(attr, group)| {
            let programs = programs(&group);
            let mut recipe = Recipe {
                name: attr.to_owned(),
                matches: vec![attr.to_owned()],
                install: None,
                enable: Vec::new(),
                suggest: Vec::new(),
                note: None,
            };
            let applied = match programs.as_slice() {
                [only] => match verified.map(|v| v.get(*only)) {
                    None => Some((*only, None)),
                    Some(Some(Ok(verification))) => match rejection(verification) {
                        None => Some((*only, Some(verification.installs))),
                        Some(reason) => {
                            recipe.note = Some(format!("{}: {reason}", only.enable_path()));
                            None
                        }
                    },
                    Some(Some(Err(error))) => {
                        recipe.note = Some(format!("{}: {}", only.enable_path(), first_line(error)));
                        None
                    }
                    Some(None) => {
                        recipe.note = Some(format!("{}: not verified", only.enable_path()));
                        None
                    }
                },
                [] => None,
                _ => {
                    recipe.note = Some("several programs.* modules use this package".to_owned());
                    None
                }
            };
            if let Some((candidate, installs)) = applied {
                recipe.enable.push(candidate.enable_path());
                if installs == Some(true) {
                    recipe.install = Some(false);
                }
            }
            recipe.suggest = group
                .iter()
                .filter(|c| applied.is_none_or(|(applied, _)| applied != **c))
                .map(|c| c.enable_path())
                .collect();
            recipe
        })
        .collect()
}

/// Recipes that only suggest the modules of their package.
pub fn suggestions(candidates: &[Candidate]) -> Vec<Recipe> {
    by_attr(candidates)
        .into_iter()
        .map(|(attr, group)| Recipe {
            name: attr.to_owned(),
            matches: vec![attr.to_owned()],
            install: None,
            enable: Vec::new(),
            suggest: group.iter().map(|c| c.enable_path()).collect(),
            note: None,
        })
        .collect()
}

fn rejection(verification: &Verification) -> Option<String> {
    if let Some(message) = verification.failed_assertions.first() {
        Some(format!("fails an assertion: {}", first_line(message)))
    } else if !verification.evaluates || !verification.builds {
        Some("does not evaluate on its own".to_owned())
    } else {
        None
    }
}

/// Renders recipes in the format read by `nix/lib/recipes.nix`.
pub fn to_toml(recipes: &[Recipe], header: &str) -> String {
    let mut out = String::new();
    for line in header.lines() {
        let _ = writeln!(out, "# {line}");
    }
    for recipe in recipes {
        out.push('\n');
        if let Some(note) = &recipe.note {
            let _ = writeln!(out, "# not applied automatically: {note}");
        }
        let _ = writeln!(out, "[{}]", key(&recipe.name));
        let _ = writeln!(out, "match = {}", string_array(&recipe.matches));
        if let Some(install) = recipe.install {
            let _ = writeln!(out, "install = {install}");
        }
        for path in &recipe.enable {
            let dotted: Vec<String> = path.split('.').map(key).collect();
            let _ = writeln!(out, "set.{} = true", dotted.join("."));
        }
        if !recipe.suggest.is_empty() {
            let _ = writeln!(out, "suggest = {}", string_array(&recipe.suggest));
        }
    }
    out
}

fn by_attr(candidates: &[Candidate]) -> BTreeMap<&str, Vec<&Candidate>> {
    let mut groups: BTreeMap<&str, Vec<&Candidate>> = BTreeMap::new();
    for candidate in candidates {
        groups.entry(&candidate.attr).or_default().push(candidate);
    }
    groups
}

fn programs<'a>(group: &[&'a Candidate]) -> Vec<&'a Candidate> {
    group.iter().copied().filter(|c| c.is_program()).collect()
}

fn user_facing(option: &RawOption) -> bool {
    !option.internal && !option.read_only && option.visible == Visibility::Visible
}

/// `pkgs.foo.bar` from a `defaultText` such as `literalExpression "pkgs.foo.bar"`.
fn default_attr(default: &Value) -> Option<String> {
    if default.get("_lnix")?.as_str()? != "expr" {
        return None;
    }
    let attr = default.get("text")?.as_str()?.trim().strip_prefix("pkgs.")?;
    let valid = !attr.is_empty()
        && !attr.starts_with('.')
        && !attr.ends_with('.')
        && !attr.contains("..")
        && attr
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.'+".contains(c));
    valid.then(|| attr.to_owned())
}

fn first_line(text: &str) -> &str {
    text.trim().lines().next().unwrap_or_default()
}

fn key(name: &str) -> String {
    let bare = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare { name.to_owned() } else { quote(name) }
}

fn quote(s: &str) -> String {
    // JSON string escapes are a subset of TOML basic string escapes.
    serde_json::to_string(s).expect("strings always serialize")
}

fn string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|s| quote(s)).collect();
    format!("[{}]", quoted.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(attr: &str, module: &str) -> Candidate {
        Candidate {
            attr: attr.to_owned(),
            module: module.split('.').map(str::to_owned).collect(),
        }
    }

    fn verified(installs: bool) -> Result<Verification, String> {
        Ok(Verification {
            evaluates: true,
            builds: true,
            failed_assertions: Vec::new(),
            installs,
        })
    }

    #[test]
    fn parses_default_attrs() {
        let expr = |text: &str| serde_json::json!({ "_lnix": "expr", "text": text });
        assert_eq!(default_attr(&expr("pkgs.steam")).as_deref(), Some("steam"));
        assert_eq!(
            default_attr(&expr("pkgs.kdePackages.kdeconnect-kde")).as_deref(),
            Some("kdePackages.kdeconnect-kde")
        );
        assert_eq!(default_attr(&expr("pkgs.steam.override { }")), None);
        assert_eq!(default_attr(&expr("config.boot.kernelPackages.foo")), None);
    }

    #[test]
    fn applies_programs_and_suggests_the_rest() {
        let git = candidate("git", "programs.git");
        let daemon = candidate("git", "services.gitDaemon");
        let nginx = candidate("nginx", "services.nginx");
        let all = [git.clone(), daemon, nginx];
        assert_eq!(to_verify(&all), vec![git.clone()]);

        let results = HashMap::from([(git, verified(true))]);
        let recipes = build(&all, Some(&results));
        assert_eq!(recipes[0].enable, ["programs.git.enable"]);
        assert_eq!(recipes[0].install, Some(false));
        assert_eq!(recipes[0].suggest, ["services.gitDaemon.enable"]);
        assert!(recipes[1].enable.is_empty());
        assert_eq!(recipes[1].suggest, ["services.nginx.enable"]);
    }

    #[test]
    fn rejected_candidates_become_suggestions() {
        let foo = candidate("foo", "programs.foo");
        let results = HashMap::from([(
            foo.clone(),
            Ok(Verification {
                evaluates: true,
                builds: false,
                failed_assertions: vec!["foo needs an interface".to_owned()],
                installs: true,
            }),
        )]);
        let recipe = &build(&[foo], Some(&results))[0];
        assert!(recipe.enable.is_empty());
        assert_eq!(recipe.suggest, ["programs.foo.enable"]);
        assert!(recipe.note.as_deref().unwrap().contains("foo needs an interface"));
    }

    #[test]
    fn suggestions_apply_nothing() {
        let candidates = [candidate("git", "programs.git"), candidate("git", "services.git-sync")];
        let recipes = suggestions(&candidates);
        assert_eq!(recipes.len(), 1);
        assert!(recipes[0].enable.is_empty());
        assert_eq!(recipes[0].suggest, ["programs.git.enable", "services.git-sync.enable"]);
    }

    #[test]
    fn renders_toml() {
        let recipe = Recipe {
            name: "kdePackages.kdeconnect-kde".to_owned(),
            matches: vec!["kdePackages.kdeconnect-kde".to_owned()],
            install: Some(false),
            enable: vec!["programs._1password-gui.enable".to_owned()],
            suggest: vec![],
            note: None,
        };
        assert_eq!(
            to_toml(&[recipe], "header"),
            "# header\n\n[\"kdePackages.kdeconnect-kde\"]\nmatch = [\"kdePackages.kdeconnect-kde\"]\ninstall = false\nset.programs._1password-gui.enable = true\n"
        );
    }
}
