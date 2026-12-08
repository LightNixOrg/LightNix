//! `lnix migrate` for what flake.nix adds to a NixOS configuration
//! ([`light_nix_core::flake_migrate`]): the modules of its inputs are
//! imported from `lightnix.inputs` instead, pinned where flake.lock has them;
//! as `<input>#` when the flake has a recipe that sets it up as the settings
//! of flake.nix did, which then need not be written out. The settings written
//! out in modules of flake.nix move to lightnix.toml. Inputs nothing uses any
//! more leave flake.nix.
//!
//! As for configuration.nix, a migration is offered only when every option
//! the moved modules and settings define has the same value as before; when
//! not, the inputs are moved without their recipes, then settings that
//! differ stay, then the inputs stay.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::bail;
use light_nix::system::{self, FlakeInfo, System};
use light_nix_core::config::{Config, InputEntry, LIGHTNIX};
use light_nix_core::flake_migrate::{self, FlakeAnalysis};
use light_nix_core::lock::{InputPin, Lock};
use light_nix_core::migrate::Converted;

use crate::manage;
use crate::migrate::{ATTEMPTS, print_kept, recipe_paths, same, show_value, with_files};

/// What moves from flake.nix.
pub(crate) struct FlakeMoved {
    /// lightnix.toml, with what moved from configuration.nix before.
    pub toml: String,
    /// flake.nix, and lnix.lock when inputs move.
    pub files: Vec<(PathBuf, String)>,
    /// Whether LightNix imports modules now, which changes the option schema.
    pub modules: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum How {
    /// `<input>#`, set up by its recipe.
    Recipe,
    /// Its modules, without a recipe.
    Modules,
    /// It stays in flake.nix.
    Stays,
}

struct Input {
    name: String,
    url: String,
    modules: Vec<String>,
    /// 1-based line of its first import.
    line: usize,
    pin: InputPin,
    info: Option<FlakeInfo>,
    how: How,
    /// The options its recipe sets.
    recipe_paths: Vec<Vec<String>>,
}

/// A setting of a module of flake.nix that can move.
struct Setting {
    /// Index of the module in [`FlakeAnalysis::modules`], and of the
    /// candidate in its analysis.
    module: usize,
    candidate: usize,
    path: Vec<String>,
    value: toml_edit::Value,
    comment: Vec<String>,
    line: usize,
}

/// lightnix.toml, flake.nix and lnix.lock with what was chosen moved.
struct Built {
    toml: String,
    flake: String,
    lock: Option<(PathBuf, String)>,
    removed_inputs: Vec<String>,
    /// Settings that are not written out, as the recipe of their input sets them.
    by_recipe: HashSet<usize>,
    new_user: Option<String>,
}

/// Works out what of flake.nix moves (on top of `base`, the files as the
/// migration of configuration.nix has them, and `toml`, its lightnix.toml),
/// and says so; `None` when nothing does.
pub(crate) fn plan(system: &System, toml: &str, base: &[(PathBuf, String)]) -> anyhow::Result<Option<FlakeMoved>> {
    let flake_path = system.dir.join("flake.nix");
    let source = system::read(&flake_path)?;
    let Some((_, host)) = system.flake_configuration()? else { return Ok(None) };
    let analysis = match flake_migrate::analyze(&source, &host) {
        Ok(Some(analysis)) => analysis,
        Ok(None) => {
            say!("flake.nix stays as it is: lnix finds no `nixosSystem {{ modules = [ ... ]; }}` for {host} in it");
            return Ok(None);
        }
        Err(error) => {
            say!("flake.nix stays as it is: {error}");
            return Ok(None);
        }
    };
    let config = Config::parse(toml)?;
    let declared = config.inputs()?;
    let user = config.primary_user().map(str::to_owned).or_else(manage::sudo_user);
    let mut kept: Vec<(String, usize, String)> = Vec::new();

    // The inputs whose modules move.
    let mut inputs: Vec<Input> = Vec::new();
    let mut refused: HashSet<String> = HashSet::new();
    for import in &analysis.imports {
        if let Some(input) = inputs.iter_mut().find(|i| i.name == import.input) {
            if !input.modules.contains(&import.module) {
                input.modules.push(import.module.clone());
            }
            continue;
        }
        let shown = format!("{}.nixosModules.{}", import.input, import.module);
        if refused.contains(&import.input) {
            kept.push((shown, import.line, "as the import above".to_owned()));
            continue;
        }
        match prepare(system, &analysis, &import.input, &declared) {
            Ok((url, pin, info)) => inputs.push(Input {
                name: import.input.clone(),
                url,
                modules: vec![import.module.clone()],
                line: import.line,
                pin,
                info,
                how: How::Modules,
                recipe_paths: Vec::new(),
            }),
            Err(reason) => {
                refused.insert(import.input.clone());
                kept.push((shown, import.line, reason));
            }
        }
    }
    // Set up by its recipe, when it imports the same modules.
    for input in &mut inputs {
        let Some(info) = &input.info else { continue };
        let Some(recipe) = &info.recipe else { continue };
        let mut imports = info.imports.clone();
        let mut modules = input.modules.clone();
        imports.sort();
        modules.sort();
        if manage::applies(recipe) && imports == modules && (!recipe.needs_user || user.is_some()) {
            input.how = How::Recipe;
            input.recipe_paths = recipe_paths(&recipe.set, user.as_deref());
        }
    }

    // The settings written out in its modules.
    let mut settings: Vec<Setting> = Vec::new();
    for (index, module) in analysis.modules.iter().enumerate() {
        for k in &module.analysis.kept {
            kept.push((k.path.join("."), module.line_of(k.line), k.reason.clone()));
        }
        for (candidate, c) in module.analysis.candidates.iter().enumerate() {
            let line = module.line_of(c.line);
            let path: Vec<&str> = c.path.iter().map(String::as_str).collect();
            let reason = match &c.value {
                Converted::Value(_) if config.get(&path).is_some() => "set in lightnix.toml too",
                Converted::Value(value) => {
                    settings.push(Setting {
                        module: index,
                        candidate,
                        path: c.path.clone(),
                        value: value.clone(),
                        comment: c.comment.clone(),
                        line,
                    });
                    continue;
                }
                _ => "packages, which `lnix install` installs",
            };
            kept.push((c.path.join("."), line, reason.to_owned()));
        }
    }
    if inputs.is_empty() && settings.is_empty() {
        if !kept.is_empty() {
            say!("Nothing in flake.nix can move to lightnix.toml:");
            print_kept(&kept);
        }
        return Ok(None);
    }

    let mut selected: HashSet<usize> = (0..settings.len()).collect();
    let mut outcome: Option<Built> = None;
    let mut failure: Option<String> = None;
    for attempt in 1..=ATTEMPTS {
        if inputs.iter().all(|i| i.how == How::Stays) && selected.is_empty() {
            break;
        }
        let built = build(system, &analysis, &config, &inputs, &settings, &selected, user.as_deref(), base)?;
        say!("Evaluating the configuration with flake.nix migrated{}...", if attempt > 1 { " again" } else { "" });
        let mut files: Vec<(PathBuf, String)> = base.iter().filter(|(p, _)| *p != system.config_path()).cloned().collect();
        files.push((system.config_path(), built.toml.clone()));
        files.push((flake_path.clone(), built.flake.clone()));
        files.extend(built.lock.clone());
        // Nix writes flake.lock for the new flake.nix (without the inputs
        // that left it); it is put back with the rest.
        let flake_lock = system.flake_lock_path();
        if let Ok(text) = std::fs::read_to_string(&flake_lock) {
            files.push((flake_lock, text));
        }

        // What the moved modules define, the moved settings, what the
        // recipes set, and the packages.
        let active: Vec<&Input> = inputs.iter().filter(|i| i.how != How::Stays).collect();
        let modules: Vec<(String, String)> = active
            .iter()
            .flat_map(|i| i.modules.iter().map(|m| (i.pin.locked.clone(), m.clone())))
            .collect();
        let mut extra: Vec<Vec<String>> = vec![vec!["environment".to_owned(), "systemPackages".to_owned()]];
        let mut add = |path: &Vec<String>| {
            if !extra.contains(path) {
                extra.push(path.clone());
            }
        };
        for &i in &selected {
            add(&settings[i].path);
        }
        for input in active.iter().filter(|i| i.how == How::Recipe) {
            input.recipe_paths.iter().for_each(&mut add);
        }
        let after = with_files(system, &files, || {
            // It builds (its assertions hold), and the values.
            system.evaluate()?;
            system.defined_fingerprint(&modules, &extra)
        })?;
        let differ: Option<Vec<Vec<String>>> = match after {
            Ok((paths, after)) => {
                let before = if base.is_empty() {
                    system.fingerprint(&paths)?
                } else {
                    with_files(system, base, || system.fingerprint(&paths))??
                };
                Some(
                    paths
                        .into_iter()
                        .zip(before.iter().zip(&after))
                        .filter(|(_, (b, a))| !same(b, a))
                        .map(|(path, _)| path)
                        .collect(),
                )
            }
            // It does not evaluate: narrowed down as when values differ.
            Err(error) => {
                failure = Some(error.to_string());
                None
            }
        };
        if differ.as_ref().is_some_and(Vec::is_empty) {
            outcome = Some(built);
            break;
        }
        // Without recipes, then without the settings that differ, then
        // without the inputs.
        if inputs.iter().any(|i| i.how == How::Recipe) {
            for input in inputs.iter_mut().filter(|i| i.how == How::Recipe) {
                input.how = How::Modules;
            }
            continue;
        }
        if let Some(differ) = &differ {
            let before = selected.len();
            for &i in selected.clone().iter() {
                if differ.contains(&settings[i].path) {
                    selected.remove(&i);
                    let s = &settings[i];
                    kept.push((s.path.join("."), s.line, "its value would not be the same from lightnix.toml".to_owned()));
                }
            }
            if selected.len() != before {
                continue;
            }
        }
        if inputs.iter().any(|i| i.how == How::Modules) {
            let why = match &differ {
                Some(differ) => {
                    let shown: Vec<String> = differ.iter().take(3).map(|p| p.join(".")).collect();
                    format!("imported by LightNix, it would change {}", shown.join(", "))
                }
                None => format!(
                    "imported by LightNix, the configuration does not evaluate: {}",
                    failure.as_deref().unwrap_or("?").lines().last().unwrap_or("?")
                ),
            };
            for input in inputs.iter_mut().filter(|i| i.how == How::Modules) {
                input.how = How::Stays;
                kept.push((format!("{}.nixosModules", input.name), input.line, why.clone()));
            }
            continue;
        }
        if differ.is_none() {
            selected.clear();
            continue;
        }
        break;
    }
    let Some(built) = outcome else {
        say!("flake.nix stays as it is: lnix could not move anything of it without changing the configuration");
        if !kept.is_empty() {
            print_kept(&kept);
        }
        return Ok(None);
    };

    // The plan.
    say!("Moves from flake.nix to lightnix.toml:");
    for input in inputs.iter().filter(|i| i.how != How::Stays) {
        let rev = input.pin.rev.as_deref().map_or("?", |r| &r[..r.len().min(12)]);
        let modules = input.modules.join(", ");
        match input.how {
            How::Recipe => {
                let source = input
                    .info
                    .as_ref()
                    .and_then(|i| i.recipe.as_ref())
                    .and_then(|r| r.source.as_deref())
                    .map_or("", |s| if s == "flake" { " (the flake's own)" } else { " (worked out by lnix)" });
                say!("  lightnix.packages += {}#: its module(s) {modules} and its recipe{source}", input.name);
            }
            _ => say!("  lightnix.inputs.{}.modules = [{modules}]", input.name),
        }
        say!("      the input {} ({}) at {rev}, as flake.lock has it", input.name, input.url);
    }
    let mut order: Vec<usize> = selected.iter().copied().collect();
    order.sort_unstable();
    for i in order {
        let s = &settings[i];
        let by = if built.by_recipe.contains(&i) { "  (its recipe sets it)" } else { "" };
        say!("  {} = {}{by}", s.path.join("."), show_value(&s.value));
    }
    if let Some(user) = &built.new_user {
        say!("  lightnix.primaryUser = {user:?}");
    }
    if !built.removed_inputs.is_empty() {
        say!(
            "  flake.nix no longer has the input(s) {}: nothing else uses them",
            built.removed_inputs.join(", ")
        );
    }
    if !kept.is_empty() {
        say!("Stays in flake.nix:");
        print_kept(&kept);
    }
    say!(
        "Checked: every option the moved modules and settings define has the same value as before; \
         the system differs only in the order of definitions."
    );
    let modules = inputs.iter().any(|i| i.how != How::Stays);
    let mut files = vec![(flake_path, built.flake)];
    files.extend(built.lock);
    Ok(Some(FlakeMoved {
        toml: built.toml,
        files,
        modules,
    }))
}

/// The URL, the pin (where flake.lock has it) and what lnix knows of the
/// flake, for the input `name`; or why it cannot move.
fn prepare(
    system: &System,
    analysis: &FlakeAnalysis,
    name: &str,
    declared: &[InputEntry],
) -> Result<(String, InputPin, Option<FlakeInfo>), String> {
    let input = analysis.inputs.iter().find(|i| i.name == name).ok_or("not an input of flake.nix")?;
    if declared.iter().any(|i| i.name == name) {
        return Err(format!("lightnix.inputs has an input `{name}` already"));
    }
    let url = input.url.clone().ok_or("its URL is not written out in flake.nix")?;
    let locked = match system.read_flake_input(name) {
        Ok(Some(locked)) => locked,
        _ => return Err("flake.lock does not have it (`nix flake lock` first)".to_owned()),
    };
    say!("Pinning the input {name} at {}, as flake.lock has it...", locked.short());
    let pin = light_nix::inputs::lock_at(&url, &locked.attrs)
        .map_err(|e| format!("lnix could not pin it: {e}"))?
        .pin;
    let info = system.inspect_flake(&pin.locked, name, None).ok();
    Ok((url, pin, info))
}

#[allow(clippy::too_many_arguments)]
fn build(
    system: &System,
    analysis: &FlakeAnalysis,
    config: &Config,
    inputs: &[Input],
    settings: &[Setting],
    selected: &HashSet<usize>,
    user: Option<&str>,
    base: &[(PathBuf, String)],
) -> anyhow::Result<Built> {
    let mut config = config.clone();
    let mut lock = system.read_lock()?.unwrap_or_else(Lock::empty);
    let mut by_recipe: HashSet<usize> = HashSet::new();
    let mut moved: HashSet<String> = HashSet::new();
    let mut needs_user = false;
    for input in inputs.iter().filter(|i| i.how != How::Stays) {
        let name = input.name.as_str();
        moved.insert(input.name.clone());
        config.set(&[LIGHTNIX, "inputs", name, "url"], input.url.as_str().into())?;
        let list = toml_edit::Array::from_iter(input.modules.iter().map(String::as_str));
        config.set(&[LIGHTNIX, "inputs", name, "modules"], toml_edit::Value::Array(list))?;
        lock.inputs.insert(input.name.clone(), input.pin.clone());
        if input.how == How::Recipe {
            config.add_package(&format!("{name}#"))?;
            needs_user |= input.info.as_ref().and_then(|i| i.recipe.as_ref()).is_some_and(|r| r.needs_user);
            for &i in selected {
                if input.recipe_paths.contains(&settings[i].path) {
                    by_recipe.insert(i);
                }
            }
        }
    }
    let new_user = match user {
        Some(user) if needs_user && config.primary_user().is_none() => {
            config.set(&[LIGHTNIX, "primaryUser"], user.into())?;
            Some(user.to_owned())
        }
        _ => None,
    };
    let mut by_module: HashMap<usize, HashSet<usize>> = HashMap::new();
    let mut order: Vec<usize> = selected.iter().copied().collect();
    order.sort_unstable();
    for i in order {
        let s = &settings[i];
        by_module.entry(s.module).or_default().insert(s.candidate);
        if by_recipe.contains(&i) {
            continue;
        }
        let path: Vec<&str> = s.path.iter().map(String::as_str).collect();
        config.set(&path, s.value.clone())?;
        if !s.comment.is_empty() {
            config.comment(&path, &s.comment);
        }
    }
    let rewritten = analysis.rewrite(&moved, &by_module, |name| used_elsewhere(system, base, name));
    let lock = if moved.is_empty() { None } else { Some((system.lock_path(), lock.to_toml())) };
    if rewritten.text.trim().is_empty() {
        bail!("flake.nix would be empty");
    }
    Ok(Built {
        toml: config.to_string(),
        flake: rewritten.text,
        lock,
        removed_inputs: rewritten.removed_inputs,
        by_recipe,
        new_user,
    })
}

/// Whether a Nix file of the configuration other than flake.nix uses the
/// input `name` (`inputs.<name>`, or an argument of that name, as
/// `specialArgs` give them); `base` has the files as the migration has them.
fn used_elsewhere(system: &System, base: &[(PathBuf, String)], name: &str) -> bool {
    let bundle = system.bundle_dir();
    let flake = system.dir.join("flake.nix");
    let mut files = Vec::new();
    nix_files(&system.dir, &bundle, 4, &mut files);
    files.into_iter().filter(|path| *path != flake).any(|path| {
        let text = match base.iter().find(|(p, _)| *p == path) {
            Some((_, text)) => text.clone(),
            None => match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(_) => return false,
            },
        };
        flake_migrate::uses(&text, name, true) != Some(false)
    })
}

/// The .nix files under `dir`, but not in `skip` or hidden directories.
fn nix_files(dir: &Path, skip: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        if path.is_dir() {
            if depth > 0 && !hidden && path != skip {
                nix_files(&path, skip, depth - 1, out);
            }
        } else if path.extension().is_some_and(|e| e == "nix") {
            out.push(path);
        }
    }
}
