//! `lnix migrate`: moves the settings of configuration.nix (or home.nix) that
//! are written out literally to lightnix.toml, and proves the configuration
//! stays the same before keeping the change.
//!
//! Each attempt writes both files, evaluates the system and the values of
//! every option it touches (and of the options the recipes of the moved
//! packages set), and puts the files back. When values differ, packages
//! with recipes are moved with `recipe = "plain"`, then the definitions
//! that still differ stay in the Nix file. Only a migration whose values all
//! match is offered.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context as _, bail};
use light_nix::system::{self, PackageInfo, PackageStatus, Scope, System};
use light_nix_core::config::Config;
use light_nix_core::migrate::{self, Analysis, Converted, PackageRef};
use light_nix_core::schema::hints::{HintKind, Hints};
use light_nix_core::schema::lookup::{Lookup, OptionSchema};
use serde_json::Value as Json;

use crate::manage::{self, Rebuild, Target};

/// How many times the migration is narrowed down before giving up.
pub(crate) const ATTEMPTS: usize = 5;

pub fn migrate(target: Target, rebuild: Rebuild, dry_run: bool, yes: bool) -> anyhow::Result<()> {
    let system = target.system()?;
    let install = match system.scope {
        Scope::Nixos => "environment.systemPackages",
        Scope::Home => "home.packages",
        Scope::Project => bail!("a project has no Nix configuration to migrate; its settings are in lightnix.toml"),
    };
    let (toml_text, config) = system.read_config()?;
    let nix_path = system.configuration_path();
    manage::refresh_bundle(&system)?;
    let moved = configuration(&system, &config, install)?;

    // Then what flake.nix adds: the modules of its inputs, and settings.
    let flake_nix = system.dir.join("flake.nix");
    let flake = if system.scope == Scope::Nixos && system.is_flake() && flake_nix.is_file() {
        let base: Vec<(PathBuf, String)> = match &moved {
            Some(moved) => vec![(system.config_path(), moved.toml.clone()), (nix_path.clone(), moved.nix.clone())],
            None => Vec::new(),
        };
        let toml = moved.as_ref().map_or(toml_text, |m| m.toml.clone());
        crate::migrate_flake::plan(&system, &toml, &base)?
    } else {
        None
    };
    if moved.is_none() && flake.is_none() {
        return Ok(());
    }
    if dry_run {
        say!("Nothing was changed (--dry-run).");
        return Ok(());
    }
    if !manage::confirm_change(yes)? {
        return Ok(());
    }
    let file = display_name(&nix_path);
    let mut names = vec!["lightnix.toml".to_owned()];
    let mut files = Vec::new();
    match (&moved, &flake) {
        (_, Some(flake)) => files.push((system.config_path(), flake.toml.clone())),
        (Some(moved), None) => files.push((system.config_path(), moved.toml.clone())),
        (None, None) => unreachable!(),
    }
    if let Some(moved) = &moved {
        files.push((nix_path, moved.nix.clone()));
        names.push(file);
    }
    if let Some(flake) = &flake {
        files.extend(flake.files.iter().cloned());
        names.extend(flake.files.iter().map(|(path, _)| display_name(path)));
    }
    let identical = flake.is_none() && moved.as_ref().is_some_and(|m| m.identical);
    let rebuild = if identical { Rebuild::none() } else { rebuild };
    let label = match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => names.concat(),
    };
    manage::write_files(&system, &files, &rebuild, &label)?;
    if identical {
        say!("Nothing to rebuild: the system is the same. `lnix rollback` undoes the migration.");
    }
    if flake.is_some_and(|f| f.modules) {
        manage::write_schema(&system);
    }
    Ok(())
}

/// What moves from configuration.nix (or home.nix), proven to keep the
/// configuration as it is.
struct Moved {
    toml: String,
    nix: String,
    /// Whether the system is the very same derivation.
    identical: bool,
}

/// Works out what of the Nix file moves to lightnix.toml, and says so;
/// `None` when nothing does.
fn configuration(system: &System, config: &Config, install: &str) -> anyhow::Result<Option<Moved>> {
    let nix_path = system.configuration_path();
    let nix_text = system::read(&nix_path)?;
    let file = display_name(&nix_path);
    let analysis = migrate::analyze(&nix_text).with_context(|| format!("reading {file}"))?;

    // Packages are checked, and their recipes found, before anything moves.
    let mut names: Vec<String> = Vec::new();
    for candidate in &analysis.candidates {
        for package in packages(&candidate.value) {
            if !names.contains(&package.name) {
                names.push(package.name.clone());
            }
        }
    }
    let infos: HashMap<String, PackageInfo> = if names.is_empty() {
        HashMap::new()
    } else {
        say!("Looking up {} package(s)...", names.len());
        system.query(&names)?.into_iter().map(|i| (i.name.clone(), i)).collect()
    };
    let schema = crate::options::load_schema(system);
    let hints = Hints::builtin();

    let mut kept: Vec<(String, usize, String)> =
        analysis.kept.iter().map(|k| (k.path.join("."), k.line, k.reason.clone())).collect();
    let mut selected: HashSet<usize> = HashSet::new();
    // Lists of packages that move to lightnix.packages: those of `install`,
    // and those a recipe of each of their packages installs into (fonts).
    let mut listed: HashSet<usize> = HashSet::new();
    let recipe_installs = |package: &PackageRef, path: &str| {
        infos
            .get(&package.name)
            .and_then(|i| i.recipe.as_ref())
            .is_some_and(|r| r.install.as_str() == Some(path))
    };
    for (i, candidate) in analysis.candidates.iter().enumerate() {
        let path: Vec<&str> = candidate.path.iter().map(String::as_str).collect();
        let shown = candidate.path.join(".");
        let into_packages = matches!(candidate.value, Converted::Packages(_))
            && (shown == install || packages(&candidate.value).all(|p| recipe_installs(p, &shown)));
        let reason = if config.get(&path).is_some() {
            Some("set in lightnix.toml too".to_owned())
        } else if let Some(missing) = packages(&candidate.value).find(|p| {
            infos.get(&p.name).is_none_or(|info| info.status != PackageStatus::Package)
        }) {
            Some(format!("`{}` is not a package lnix finds in nixpkgs", missing.name))
        } else if !into_packages && !matches!(candidate.value, Converted::Value(_)) {
            if packages(&candidate.value).any(|p| !p.overrides.is_empty()) {
                Some("a package with `.override`, which lightnix.toml has only in lightnix.packages".to_owned())
            } else if !takes_packages(schema.as_ref(), &hints, &candidate.path) {
                Some("packages given to an option that lnix does not know to take them".to_owned())
            } else {
                None
            }
        } else {
            None
        };
        match reason {
            Some(reason) => match kept.iter_mut().find(|(p, line, _)| *p == shown && *line == candidate.line) {
                Some(entry) => entry.2 = format!("{}; {reason}", entry.2),
                None => kept.push((shown, candidate.line, reason)),
            },
            None => {
                selected.insert(i);
                if into_packages {
                    listed.insert(i);
                }
            }
        }
    }
    if selected.is_empty() {
        say!("Nothing in {file} can move to lightnix.toml:");
        print_kept(&kept);
        return Ok(None);
    }

    // What to compare: every option a moved definition sets, and those the
    // recipes of moved packages set.
    let user = config.primary_user().map(str::to_owned).or_else(|| home_user(system));
    let mut paths: Vec<Vec<String>> = Vec::new();
    let mut add = |path: Vec<String>| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    for &i in &selected {
        add(analysis.candidates[i].path.clone());
    }
    // The options each package's recipe touches; a recipe that installs
    // a package of its own (`install = false`) touches `install`, where the
    // package itself is looked for (`_module.args.pkgs.<name>`).
    let install_path: Vec<String> = install.split('.').map(str::to_owned).collect();
    let mut touched: HashMap<String, Vec<Vec<String>>> = HashMap::new();
    let mut own: HashMap<String, Vec<String>> = HashMap::new();
    for &i in &listed {
        for package in packages(&analysis.candidates[i].value) {
            let Some(recipe) = infos.get(&package.name).and_then(|i| i.recipe.as_ref()) else { continue };
            if !manage::applies(recipe) {
                continue;
            }
            let mut paths = recipe_paths(&recipe.set, user.as_deref());
            match recipe.install.as_str() {
                Some(target) => paths.push(target.split('.').map(str::to_owned).collect()),
                None => {
                    paths.push(install_path.clone());
                    let path: Vec<String> = ["_module", "args", "pkgs"]
                        .into_iter()
                        .map(str::to_owned)
                        .chain(package.name.split('.').map(str::to_owned))
                        .collect();
                    own.insert(package.name.clone(), path.clone());
                    add(path);
                }
            }
            for path in &paths {
                add(path.clone());
            }
            touched.insert(package.name.clone(), paths);
        }
    }

    say!("Evaluating the configuration as it is...");
    let before_drv = system.evaluate().context("the configuration does not evaluate as it is; fix it first")?;
    let before = system.fingerprint(&paths)?;

    let mut plain: BTreeSet<String> = BTreeSet::new();
    let all_recipes: BTreeSet<String> = touched.keys().cloned().collect();
    let mut outcome = None;
    for attempt in 1..=ATTEMPTS {
        let (toml_text, nix_new) = build(&analysis, &selected, &listed, config, &plain)?;
        say!("Evaluating the migrated configuration{}...", if attempt > 1 { " again" } else { "" });
        let files = [(system.config_path(), toml_text.clone()), (nix_path.clone(), nix_new.clone())];
        let result = with_files(system, &files, || {
            let drv = system.evaluate()?;
            let after = system.fingerprint(&paths)?;
            Ok((drv, after))
        })?;
        let (after_drv, after) = match result {
            Ok(result) => result,
            Err(error) => {
                bail!(
                    "the migrated configuration does not evaluate: {error}\n\
                     (this is a bug of lnix; {file} and lightnix.toml are unchanged)"
                );
            }
        };
        let differ: Vec<&Vec<String>> = paths
            .iter()
            .zip(before.iter().zip(&after))
            .filter(|(_, (b, a))| !same(b, a))
            .map(|(path, _)| path)
            .collect();
        if differ.is_empty() {
            outcome = Some((toml_text, nix_new, after_drv.drv_path == before_drv.drv_path));
            break;
        }
        // Recipes that would change the system install as before: those
        // that touch an option that differs, unless only `install` does,
        // where the packages that went missing tell which.
        let index = |path: &Vec<String>| paths.iter().position(|p| p == path);
        let gone: HashSet<String> = match index(&install_path) {
            Some(i) if differ.contains(&&install_path) => {
                let outs = |v: &Json| -> HashSet<String> {
                    v.as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|p| p.get("_drv").and_then(Json::as_str).map(str::to_owned))
                        .collect()
                };
                outs(&before[i]).difference(&outs(&after[i])).cloned().collect()
            }
            _ => HashSet::new(),
        };
        let targeted: BTreeSet<String> = touched
            .iter()
            .filter(|(name, paths)| {
                let theirs = own.get(*name).and_then(index).and_then(|i| before[i].get("_drv")?.as_str().map(str::to_owned));
                paths.iter().any(|p| *p != install_path && differ.contains(&p))
                    || theirs.is_some_and(|out| gone.contains(&out))
            })
            .map(|(name, _)| name.clone())
            .collect();
        let next: BTreeSet<String> = if targeted.is_subset(&plain) { all_recipes.clone() } else { &plain | &targeted };
        if next != plain {
            plain = next;
            continue;
        }
        let mut excluded = false;
        for &i in selected.clone().iter() {
            let candidate = &analysis.candidates[i];
            if differ.iter().any(|d| **d == candidate.path) {
                selected.remove(&i);
                kept.push((
                    candidate.path.join("."),
                    candidate.line,
                    "its value would not be the same from lightnix.toml".to_owned(),
                ));
                excluded = true;
            }
        }
        if !excluded || selected.is_empty() {
            let shown: Vec<String> = differ.iter().map(|p| p.join(".")).collect();
            bail!(
                "moving the settings would change {}; nothing was changed",
                shown.join(", ")
            );
        }
    }
    let Some((toml_text, nix_new, identical)) = outcome else {
        bail!("lnix could not find settings to move without changing the configuration; nothing was changed");
    };

    // The plan.
    let mut order: Vec<usize> = selected.iter().copied().collect();
    order.sort_unstable();
    say!("Moves to lightnix.toml:");
    for &i in &order {
        let candidate = &analysis.candidates[i];
        let shown = candidate.path.join(".");
        match &candidate.value {
            Converted::Packages(packages) if listed.contains(&i) => {
                let names: Vec<String> = packages
                    .iter()
                    .map(|p| {
                        let mut name = p.name.clone();
                        if !p.overrides.is_empty() {
                            name += " (with .override)";
                        }
                        if plain.contains(&p.name) {
                            name += " (without its recipe)";
                        }
                        name
                    })
                    .collect();
                say!("  lightnix.packages += {}", names.join(", "));
            }
            Converted::Packages(packages) => {
                let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
                say!("  {shown} = {names:?}");
            }
            Converted::Package(package) => say!("  {shown} = {:?}", package.name),
            Converted::Value(value) => say!("  {shown} = {}", show_value(value)),
        }
    }
    if !kept.is_empty() {
        say!("Stays in {file}:");
        print_kept(&kept);
    }
    if !plain.is_empty() {
        say!(
            "Packages with a recipe are installed as before, without it (`recipe = \"plain\"`): {}",
            plain.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    if identical {
        say!("Checked: the system is the same as before (the same derivation).");
    } else {
        say!(
            "Checked: every option these settings and recipes touch has the same value as before; \
             the system differs only in the order of packages."
        );
    }
    Ok(Some(Moved {
        toml: toml_text,
        nix: nix_new,
        identical,
    }))
}

/// The packages of a converted definition.
fn packages(value: &Converted) -> Box<dyn Iterator<Item = &PackageRef> + '_> {
    match value {
        Converted::Package(package) => Box::new(std::iter::once(package)),
        Converted::Packages(packages) => Box::new(packages.iter()),
        Converted::Value(_) => Box::new(std::iter::empty()),
    }
}

/// Whether the option at `path` takes packages written as attribute paths.
fn takes_packages(schema: Option<&OptionSchema>, hints: &Hints, path: &[String]) -> bool {
    if hints.get(&path.join(".")) == Some(HintKind::Pkgs) {
        return true;
    }
    let Some(schema) = schema else { return false };
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    match schema.lookup(&path) {
        Lookup::Option(found) => found
            .option
            .and_then(|doc| doc.type_description().map(|t| t.contains("package")))
            .unwrap_or(false),
        _ => false,
    }
}

/// The option paths a recipe's `set` touches, with `${user}` filled in.
pub(crate) fn recipe_paths(set: &Json, user: Option<&str>) -> Vec<Vec<String>> {
    fn walk(value: &Json, prefix: &mut Vec<String>, user: Option<&str>, out: &mut Vec<Vec<String>>) {
        match value {
            Json::Object(map) if !map.is_empty() => {
                for (key, value) in map {
                    let key = key.replace("${user}", user.unwrap_or("<user>"));
                    prefix.push(key);
                    walk(value, prefix, user, out);
                    prefix.pop();
                }
            }
            _ if !prefix.is_empty() => out.push(prefix.clone()),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(set, &mut Vec::new(), user, &mut out);
    out
}

/// The user of a home-manager configuration, for its recipes.
fn home_user(system: &System) -> Option<String> {
    (system.scope == Scope::Home).then(|| std::env::var("USER").ok()).flatten()
}

/// lightnix.toml and the Nix file with the `selected` candidates moved.
fn build(
    analysis: &Analysis,
    selected: &HashSet<usize>,
    listed: &HashSet<usize>,
    config: &Config,
    plain: &BTreeSet<String>,
) -> anyhow::Result<(String, String)> {
    let mut config = config.clone();
    let mut order: Vec<usize> = selected.iter().copied().collect();
    order.sort_unstable();
    for i in order {
        let candidate = &analysis.candidates[i];
        let path: Vec<&str> = candidate.path.iter().map(String::as_str).collect();
        match &candidate.value {
            Converted::Packages(packages) if listed.contains(&i) => {
                let listed = config.packages()?;
                for package in packages {
                    if listed.iter().any(|p| p.name == package.name) {
                        continue;
                    }
                    let recipe = plain.contains(&package.name).then_some("plain");
                    config.put_package(&package.name, recipe, &package.overrides)?;
                }
                continue;
            }
            Converted::Packages(packages) => {
                let names = toml_edit::Array::from_iter(packages.iter().map(|p| p.name.as_str()));
                config.set(&path, toml_edit::Value::Array(names))?;
            }
            Converted::Package(package) => config.set(&path, package.name.as_str().into())?,
            Converted::Value(value) => config.set(&path, value.clone())?,
        }
        if !candidate.comment.is_empty() {
            config.comment(&path, &candidate.comment);
        }
    }
    Ok((config.to_string(), analysis.rewrite(selected)))
}

/// Runs `f` with `files` written, then puts them back as they were (files
/// that were not there go again).
pub(crate) fn with_files<T>(
    system: &System,
    files: &[(PathBuf, String)],
    f: impl FnOnce() -> Result<T, light_nix::system::SystemError>,
) -> anyhow::Result<Result<T, light_nix::system::SystemError>> {
    let mut originals: Vec<(PathBuf, Option<String>)> = Vec::new();
    let restore = |originals: &[(PathBuf, Option<String>)]| -> anyhow::Result<()> {
        for (path, original) in originals {
            match original {
                Some(text) => system::write_atomic(path, text)
                    .with_context(|| format!("putting {} back; it has the migrated text now", path.display()))?,
                None => std::fs::remove_file(path)
                    .with_context(|| format!("removing {} again", path.display()))?,
            }
        }
        Ok(())
    };
    for (path, text) in files {
        let original = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
        };
        originals.push((path.clone(), original));
        if let Err(error) = system::write_atomic(path, text) {
            restore(&originals)?;
            return Err(error.into());
        }
    }
    // A flake sees only the files git knows.
    let new: Vec<PathBuf> = originals.iter().filter(|(_, o)| o.is_none()).map(|(p, _)| p.clone()).collect();
    let tracked = system.track(&new);
    let result = f();
    restore(&originals)?;
    if tracked {
        let _ = std::process::Command::new("git")
            .arg("-C")
            .arg(&system.dir)
            .args(["reset", "-q", "--"])
            .args(&new)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    Ok(result)
}

/// Whether two fingerprints are the same; lists of packages are compared
/// without their order.
pub(crate) fn same(a: &Json, b: &Json) -> bool {
    if a == b {
        return true;
    }
    let packages = |v: &Json| -> Option<Vec<String>> {
        let list = v.as_array()?;
        let mut outs: Vec<String> = list
            .iter()
            .map(|p| p.get("_drv").and_then(Json::as_str).map(str::to_owned))
            .collect::<Option<_>>()?;
        outs.sort();
        outs.dedup();
        Some(outs)
    };
    matches!((packages(a), packages(b)), (Some(a), Some(b)) if a == b)
}

pub(crate) fn print_kept(kept: &[(String, usize, String)]) {
    let mut kept = kept.to_vec();
    kept.sort_by_key(|(_, line, _)| *line);
    for (path, line, reason) in kept {
        let path = if path.is_empty() { "(definitions)".to_owned() } else { path };
        say!("  line {line:>3}  {path}: {reason}");
    }
}

pub(crate) fn display_name(path: &std::path::Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// A TOML value for a line of a plan, cut short.
pub(crate) fn show_value(value: &toml_edit::Value) -> String {
    let text = value.to_string();
    let text = text.trim();
    if text.contains('\n') || text.chars().count() > 70 {
        format!("{}…", text.chars().take(60).collect::<String>().replace('\n', "\\n"))
    } else {
        text.to_owned()
    }
}
