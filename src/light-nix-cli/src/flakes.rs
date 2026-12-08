//! `lnix install <url>`: a flake installed as a whole, like a package. It
//! becomes an input of lightnix.toml (`nix/lib/inputs.nix`) and the entry
//! `<name>#` of `lightnix.packages`; the modules it is used with are
//! imported, and its recipe sets it up: the flake's own lightnix.recipes.toml,
//! else one lnix works out (`nix/lib/recipes.nix` forFlake). `lnix remove
//! <name>` takes all of it away again.

use anyhow::{Context as _, bail};
use light_nix::system::{FlakeInfo, Scope, System};
use light_nix_core::config::{Config, InputEntry, LIGHTNIX};
use light_nix_core::diagnostic::Diagnostic;
use light_nix_core::flakeref::{self, FlakeRef};
use light_nix_core::lock::Lock;
use light_nix_core::suggest;
use light_nix::versions::Refresh;

use crate::manage::{self, InstallHow, Rebuild};

/// A flake to install, as it will be written.
struct Plan {
    reference: FlakeRef,
    entry: String,
    info: FlakeInfo,
    pin: light_nix_core::lock::InputPin,
    description: Option<String>,
    /// Whether the input is new, or changes.
    input_changes: bool,
    imports: Vec<String>,
}

pub fn install(
    system: &System,
    mut config: Config,
    args: &[String],
    how: &InstallHow,
    rebuild: Rebuild,
    yes: bool,
) -> anyhow::Result<()> {
    if !how.with.is_empty() {
        bail!("`--with` is for packages of nixpkgs; a flake's package takes its arguments from the flake");
    }
    let cwd = std::env::current_dir()?;
    let mut lock = system.read_lock()?.unwrap_or_else(Lock::empty);
    let listed = config.packages()?;
    let inputs = config.inputs()?;
    let mut plans: Vec<Plan> = Vec::new();
    let mut problems: Vec<Diagnostic> = Vec::new();
    for arg in args {
        let Some(mut reference) = flakeref::parse(arg, &cwd) else {
            continue;
        };
        // The input of this flake, if there is one, keeps its name.
        if let Some(input) = inputs.iter().find(|i| i.url == reference.url) {
            reference.name = input.name.clone();
        } else if let Some(input) = inputs.iter().find(|i| i.name == reference.name) {
            problems.push(
                Diagnostic::error(format!("the input `{}` is {} already", input.name, input.url)).with_help(format!(
                    "give this flake another name: `lnix input add <name> {}`, then `lnix install <name>#`",
                    reference.url
                )),
            );
            continue;
        }
        let name = reference.name.clone();
        let entry = format!("{name}#{}", reference.package.as_deref().unwrap_or(""));
        if listed.iter().any(|p| p.name == entry || (reference.package.is_none() && p.name == format!("{name}#default"))) {
            say!("{} is installed already ({entry})", reference.url);
            continue;
        }
        if plans.iter().any(|p| p.entry == entry) {
            continue;
        }
        let existing = inputs.iter().find(|i| i.name == name);
        let (pin, description) = match lock.inputs.get(&name).filter(|pin| pin.url == reference.url) {
            Some(pin) => (pin.clone(), None),
            None => {
                say!("Fetching {}...", reference.url);
                let locked = light_nix::inputs::lock(&reference.url, false)
                    .with_context(|| format!("fetching the flake {}", reference.url))?;
                (locked.pin, locked.description)
            }
        };
        let info = system
            .inspect_flake(&pin.locked, &name, reference.package.as_deref())
            .with_context(|| format!("evaluating the flake {}", reference.url))?;
        if let Some(problem) = problem(system, &reference, &info) {
            problems.push(problem);
            continue;
        }
        let imports: Vec<String> = if how.no_recipe { Vec::new() } else { info.imports.clone() };
        let input_changes = existing.is_none_or(|i| imports.iter().any(|m| !i.modules.contains(m)));
        plans.push(Plan {
            reference,
            entry,
            info,
            pin,
            description,
            input_changes,
            imports,
        });
    }
    if !problems.is_empty() {
        return Err(manage::refusal(problems, "nothing was installed"));
    }
    if plans.is_empty() {
        return Ok(());
    }

    let needs_user = !how.no_recipe && plans.iter().any(|p| p.info.recipe.as_ref().is_some_and(|r| r.needs_user));
    let new_user = if needs_user && config.primary_user().is_none() {
        let Some(user) = manage::sudo_user() else {
            bail!(
                "a recipe needs to know the main user of this machine; \
                 set it with `lnix set lightnix.primaryUser <name>`"
            );
        };
        Some(user)
    } else {
        None
    };
    let user = new_user.as_deref().or(config.primary_user()).map(str::to_owned);

    say!("Installing:");
    for plan in &plans {
        print_plan(system, plan, how.no_recipe, user.as_deref());
    }
    if let Some(user) = &new_user {
        say!("Setting lightnix.primaryUser = \"{user}\" (used by the recipes above)");
    }
    // A flake that names binary caches is usually built there; without them
    // it would be built here, which can take hours. The caches are trusted
    // as the flake's code is: it is what they hold, built.
    let mut caches: Vec<&str> = Vec::new();
    for plan in plans.iter().filter(|p| !p.pin.substituters.is_empty()) {
        if system.scope != Scope::Nixos {
            say!(
                "  {} names binary caches ({}); add them to nix.conf to download it rather than build it",
                plan.reference.name,
                plan.pin.substituters.join(", ")
            );
            continue;
        }
        let input = inputs.iter().find(|i| i.name == plan.reference.name);
        if input.is_some_and(|i| i.caches) {
            continue;
        }
        say!(
            "  {} is built in the binary cache(s) {}",
            plan.reference.name,
            plan.pin.substituters.join(", ")
        );
        if !manage::asks(yes) || manage::ask("Download it from there rather than build it here?")? {
            caches.push(&plan.reference.name);
        }
    }
    if !manage::confirm_change(yes)? {
        return Ok(());
    }

    let mut modules_changed = false;
    for plan in &plans {
        let name = plan.reference.name.as_str();
        let existing: Option<&InputEntry> = inputs.iter().find(|i| i.name == name);
        if existing.is_none() {
            config.set(&[LIGHTNIX, "inputs", name, "url"], plan.reference.url.as_str().into())?;
        }
        if plan.input_changes && !plan.imports.is_empty() {
            let mut modules: Vec<String> = existing.map(|i| i.modules.clone()).unwrap_or_default();
            modules.extend(plan.imports.iter().filter(|m| !modules.contains(m)).cloned().collect::<Vec<_>>());
            let mut list = toml_edit::Array::new();
            for module in &modules {
                list.push(module.as_str());
            }
            config.set(&[LIGHTNIX, "inputs", name, "modules"], toml_edit::Value::Array(list))?;
            modules_changed = true;
        }
        if caches.contains(&name) {
            config.set(&[LIGHTNIX, "inputs", name, "caches"], true.into())?;
        }
        if how.no_recipe {
            config.put_package(&plan.entry, Some("plain"), &[])?;
        } else {
            config.add_package(&plan.entry)?;
        }
        lock.inputs.insert(name.to_owned(), plan.pin.clone());
    }
    if let Some(user) = &new_user {
        config.set(&[LIGHTNIX, "primaryUser"], user.as_str().into())?;
    }
    let (file, _) = manage::pin_versions(system, &config, Some(lock), None, Refresh::Stale)?;
    manage::apply_with_lock(system, &config, file, &rebuild)?;
    if modules_changed {
        // The modules declare options of their own.
        manage::write_schema(system);
    }
    Ok(())
}

/// Why the flake cannot be installed as asked, if it cannot.
fn problem(system: &System, reference: &FlakeRef, info: &FlakeInfo) -> Option<Diagnostic> {
    let url = &reference.url;
    if let Some(package) = &reference.package {
        if info.has_package {
            return None;
        }
        let diagnostic = Diagnostic::error(format!("{url} has no package `{package}`"));
        return Some(match suggest::closest(package, info.packages.iter().map(String::as_str), 1).first() {
            Some(close) => diagnostic.with_help(format!("did you mean `{url}#{close}`?")),
            None => diagnostic,
        });
    }
    if info.has_package || !info.imports.is_empty() || info.recipe.is_some() {
        return None;
    }
    let kind = match system.scope {
        Scope::Home => "home-manager modules",
        Scope::Nixos => "NixOS modules",
        Scope::Project => "packages",
    };
    let diagnostic = Diagnostic::error(format!("{url} has no default package, nor a module to use it with"));
    Some(if !info.modules.is_empty() {
        diagnostic
            .with_note(format!("its {kind}: {}", info.modules.join(", ")))
            .with_help(format!("import one: `lnix input add {} {url} --module <name>`", reference.name))
    } else if !info.packages.is_empty() {
        let shown: Vec<&str> = info.packages.iter().take(8).map(String::as_str).collect();
        diagnostic
            .with_note(format!("its packages: {}", shown.join(", ")))
            .with_help(format!("install one of them: `lnix install {url}#<package>`"))
    } else if !info.overlays.is_empty() {
        diagnostic.with_note(format!(
            "it only has overlays ({}), which change nixpkgs rather than install something",
            info.overlays.join(", ")
        ))
    } else {
        diagnostic.with_note(format!("it has neither packages nor {kind} for this system"))
    })
}

fn print_plan(system: &System, plan: &Plan, no_recipe: bool, user: Option<&str>) {
    let version = plan.info.version.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
    // The flake's description, else its package's, on one line.
    let description = plan
        .description
        .as_deref()
        .or(plan.info.description.as_deref())
        .and_then(|d| d.lines().next())
        .map(|d| format!(" - {}", d.trim()))
        .unwrap_or_default();
    say!("  + {}{version}{description}", plan.entry);
    let mut from = vec![plan.reference.url.clone()];
    from.extend(plan.pin.rev.as_deref().map(|r| r[..r.len().min(12)].to_owned()));
    from.extend(plan.pin.last_modified.map(crate::history::format_date));
    say!("      from {}", from.join(" "));
    if !plan.imports.is_empty() {
        let kind = if system.scope == Scope::Home { "home-manager" } else { "NixOS" };
        say!("      imports its {kind} module(s) {}", plan.imports.join(", "));
    }
    if no_recipe {
        say!("      without a recipe");
        return;
    }
    match &plan.info.recipe {
        Some(recipe) => {
            let from = match recipe.source.as_deref() {
                Some("flake") => " (the flake's own, lightnix.recipes.toml)",
                Some("auto") => " (worked out by lnix)",
                _ => "",
            };
            match &recipe.description {
                Some(description) => say!("      recipe{from}: {description}"),
                None => say!("      recipe{from}"),
            }
            let mut settings = Vec::new();
            manage::flatten(&recipe.set, String::new(), &mut settings);
            for (path, value) in settings {
                let path = path.replace("${user}", user.unwrap_or("<user>"));
                let value = value
                    .replace("${package}", &plan.entry)
                    .replace("${user}", user.unwrap_or("<user>"));
                say!("        {path} = {value}");
            }
            if let serde_json::Value::String(target) = &recipe.install
                && !manage::is_default_install(&recipe.install)
            {
                say!("        installed into {target}");
            }
        }
        None => {
            if !plan.info.has_package {
                say!("      (it brings no package of its own)");
            }
            if !plan.imports.is_empty() && !plan.info.declared.is_empty() {
                say!(
                    "      no recipe sets it up: its options ({}) are set with `lnix set`",
                    plan.info.declared.join(", ")
                );
            }
        }
    }
}

/// The entries of `lightnix.packages` and the input `lnix remove <arg>`
/// takes away for a flake: `arg` is its input's name or its URL. `None`
/// when `arg` names no input installed so.
pub fn removal(config: &Config, arg: &str) -> anyhow::Result<Option<(Vec<String>, String)>> {
    let inputs = config.inputs()?;
    let cwd = std::env::current_dir()?;
    let input = match flakeref::parse(arg, &cwd) {
        Some(reference) => inputs.into_iter().find(|i| i.url == reference.url),
        None if !arg.contains('#') => inputs.into_iter().find(|i| i.name == arg),
        None => None,
    };
    let Some(input) = input else {
        return Ok(None);
    };
    let prefix = format!("{}#", input.name);
    let entries: Vec<String> = config
        .packages()?
        .into_iter()
        .map(|p| p.name)
        .filter(|n| n.starts_with(&prefix))
        .collect();
    // An input of modules only (`lnix migrate` moves them so) goes too.
    Ok((!entries.is_empty() || !input.modules.is_empty()).then_some((entries, input.name)))
}

/// Where lnix installs itself from by default (`lnix init`).
pub(crate) const LNIX_FLAKE: &str = "github:LightNixOrg/LightNix";

/// lnix itself, to install into a NixOS configuration as the flake it comes
/// from (`lightnix#`), so that it is part of the system: `sudo lnix` finds
/// it, `lnix update` updates it and `lnix rollback` takes it back.
pub(crate) struct SelfInstall {
    pub name: String,
    pub url: String,
    pub pin: light_nix_core::lock::InputPin,
}

/// What [`add_self`] adds for lnix from the flake `url`, locked; `None` when
/// `config` has that flake already.
pub(crate) fn self_install(config: &Config, url: &str) -> anyhow::Result<Option<SelfInstall>> {
    let cwd = std::env::current_dir()?;
    let Some(reference) = flakeref::parse(url, &cwd) else {
        bail!("`{url}` is not a flake reference");
    };
    let inputs = config.inputs()?;
    if inputs.iter().any(|i| i.url == reference.url) {
        return Ok(None);
    }
    if let Some(other) = inputs.iter().find(|i| i.name == reference.name) {
        bail!("lightnix.inputs has `{}` already, for {}", other.name, other.url);
    }
    say!("Locking lnix's flake ({})...", reference.url);
    // Its latest revision, not what Nix cached of the flake an hour ago.
    let locked = light_nix::inputs::lock(&reference.url, true)?;
    Ok(Some(SelfInstall {
        name: reference.name,
        url: reference.url,
        pin: locked.pin,
    }))
}

/// Adds lnix to `config` and `lock`.
pub(crate) fn add_self(config: &mut Config, lock: &mut Lock, lnix: &SelfInstall) -> anyhow::Result<()> {
    config.set(&[LIGHTNIX, "inputs", lnix.name.as_str(), "url"], lnix.url.as_str().into())?;
    config.add_package(&format!("{}#", lnix.name))?;
    lock.inputs.insert(lnix.name.clone(), lnix.pin.clone());
    Ok(())
}
