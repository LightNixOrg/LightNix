//! `lnix input`: flakes to take packages and modules from, without editing
//! flake.nix. They are listed in `lightnix.inputs` and locked in lnix.lock
//! (`nix/lib/inputs.nix`); their packages are installed as `ags#agsFull`.

use anyhow::{Context as _, bail};
use light_nix::nix::Nix;
use light_nix::system::{Scope, System};
use light_nix_core::config::{InputEntry, LIGHTNIX};
use light_nix_core::diagnostic::Diagnostic;
use light_nix_core::lock::{InputPin, Lock};
use light_nix_core::suggest;
use light_nix_core::version;
use light_nix::versions::Refresh;

use crate::manage::{self, Rebuild, Target};

/// `lnix input add`
pub fn add(
    target: Target,
    name: &str,
    url: &str,
    modules: Vec<String>,
    rebuild: Rebuild,
    yes: bool,
) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, mut config) = system.read_config()?;
    manage::announce_project(&system);
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("`{name}` cannot name an input: use letters, digits, `-` and `_`");
    }
    if !modules.is_empty() && system.scope == Scope::Project {
        bail!("a project's shell takes packages from inputs, not modules");
    }
    let existing = config.inputs()?.into_iter().find(|i| i.name == name);
    if let Some(input) = &existing
        && input.url == url
        && modules.iter().all(|m| input.modules.contains(m))
    {
        say!("The input {name} is {url} already");
        return Ok(());
    }

    say!("Fetching {url}...");
    let locked = light_nix::inputs::lock(url, false).with_context(|| format!("fetching the flake {url}"))?;
    let nix = Nix::new(None, None);
    let outputs = light_nix::inputs::outputs(&nix, &locked.pin.locked)
        .with_context(|| format!("evaluating the flake {url}"))?;
    let offered = match system.scope {
        Scope::Home => &outputs.home_modules,
        _ => &outputs.nixos_modules,
    };
    let problems: Vec<Diagnostic> = modules
        .iter()
        .filter(|m| !offered.contains(m))
        .map(|m| {
            let diagnostic = Diagnostic::error(format!("{url} has no module `{m}`"));
            match suggest::closest(m, offered.iter().map(String::as_str), 1).first() {
                Some(close) => diagnostic.with_help(format!("did you mean `{close}`?")),
                None if offered.is_empty() => diagnostic.with_note(format!("it has no modules for {}", kind(&system))),
                None => diagnostic.with_note(format!("it has {}", quoted(offered))),
            }
        })
        .collect();
    if !problems.is_empty() {
        return Err(manage::refusal(problems, "nothing was changed"));
    }

    let modules: Vec<String> = match &existing {
        // Modules are added to those imported already.
        Some(input) if input.url == url => {
            let mut all = input.modules.clone();
            all.extend(modules.into_iter().filter(|m| !input.modules.contains(m)));
            all
        }
        _ => modules,
    };
    match &existing {
        Some(input) if input.url != url => say!("Changing the input {name}: {} -> {url}", input.url),
        Some(_) => say!("Changing the input {name}:"),
        None => say!("Adding the input {name}:"),
    }
    describe(&locked.pin, locked.description.as_deref());
    let user = if system.scope == Scope::Home { " --user" } else { "" };
    if !outputs.packages.is_empty() {
        let shown: Vec<&str> = outputs.packages.iter().take(8).map(String::as_str).collect();
        let more = outputs.packages.len().saturating_sub(shown.len());
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        say!("  packages: {}{more}", shown.join(", "));
        let example = outputs.packages.iter().find(|p| *p != "default").unwrap_or(&outputs.packages[0]);
        say!("            (`lnix install{user} {name}#{example}`)");
    }
    if !modules.is_empty() {
        say!("  imports the module(s) {}", modules.join(", "));
    } else if !offered.is_empty() {
        say!("  modules: {} (`lnix input add{user} {name} {url} --module <name>`)", offered.join(", "));
    }
    if !manage::confirm_change(yes)? {
        return Ok(());
    }

    let prefix = [LIGHTNIX, "inputs", name];
    if existing.as_ref().is_some_and(|i| i.url != url) {
        config.unset(&prefix);
    }
    config.set(&[LIGHTNIX, "inputs", name, "url"], url.into())?;
    if !modules.is_empty() {
        let mut list = toml_edit::Array::new();
        for module in &modules {
            list.push(module.as_str());
        }
        config.set(&[LIGHTNIX, "inputs", name, "modules"], toml_edit::Value::Array(list))?;
    }
    let mut lock = system.read_lock()?.unwrap_or_else(Lock::empty);
    lock.inputs.insert(name.to_owned(), locked.pin);
    let (file, _) = manage::pin_versions(&system, &config, Some(lock), None, Refresh::Stale)?;
    // Packages of an input change nothing until they are installed; modules do.
    let rebuild = if modules.is_empty() { Rebuild::none() } else { rebuild };
    manage::apply_with_lock(&system, &config, file, &rebuild)?;
    if !modules.is_empty() {
        // The modules declare options of their own.
        manage::write_schema(&system);
    }
    Ok(())
}

/// `lnix input remove`
pub fn remove(target: Target, names: Vec<String>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, mut config) = system.read_config()?;
    manage::announce_project(&system);
    let inputs = config.inputs()?;
    let packages = config.packages()?;
    let mut problems = Vec::new();
    for name in &names {
        if !inputs.iter().any(|i| &i.name == name) {
            let diagnostic = Diagnostic::error(format!("there is no input `{name}` in lightnix.inputs"));
            problems.push(match suggest::closest(name, inputs.iter().map(|i| i.name.as_str()), 1).first() {
                Some(close) => diagnostic.with_help(format!("did you mean `{close}`?")),
                None => diagnostic,
            });
            continue;
        }
        let using: Vec<&str> = packages
            .iter()
            .map(|p| p.name.as_str())
            .filter(|p| version::base(p).split_once('#').is_some_and(|(input, _)| input == name))
            .collect();
        if !using.is_empty() {
            problems.push(
                Diagnostic::error(format!("packages of the input `{name}` are installed: {}", quoted(&using)))
                    .with_help(format!("remove them first: `lnix remove {}`", using.join(" "))),
            );
        }
    }
    if !problems.is_empty() {
        return Err(manage::refusal(problems, "nothing was removed"));
    }
    say!("Removing:");
    let mut modules = false;
    for input in inputs.iter().filter(|i| names.contains(&i.name)) {
        say!("  - {} ({})", input.name, input.url);
        modules |= !input.modules.is_empty();
        config.unset(&[LIGHTNIX, "inputs", input.name.as_str()]);
    }
    if !manage::confirm_change(yes)? {
        return Ok(());
    }
    if config.inputs()?.is_empty() {
        config.unset(&[LIGHTNIX, "inputs"]);
    }
    let rebuild = if modules { rebuild } else { Rebuild::none() };
    manage::apply(&system, &config, &rebuild)?;
    if modules {
        manage::write_schema(&system);
    }
    Ok(())
}

/// `lnix input list`
pub fn list(target: Target) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, config) = system.read_config()?;
    manage::announce_project(&system);
    let inputs = config.inputs()?;
    if inputs.is_empty() {
        say!("There are no inputs; `lnix input add <name> <url>` adds a flake to take packages from");
        return Ok(());
    }
    let lock = system.read_lock()?.unwrap_or_else(Lock::empty);
    for input in &inputs {
        say!("{} {}", input.name, input.url);
        match lock.inputs.get(&input.name).filter(|pin| pin.url == input.url) {
            Some(pin) => describe(pin, None),
            None => say!("  not locked yet (`lnix rebuild` locks it)"),
        }
        if !input.modules.is_empty() {
            say!("  imports the module(s) {}", input.modules.join(", "));
        }
    }
    Ok(())
}

/// `lnix input update`: the inputs (all of them by default) at their latest
/// revisions.
pub fn update(target: Target, names: Vec<String>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, config) = system.read_config()?;
    manage::announce_project(&system);
    let inputs = config.inputs()?;
    for name in &names {
        if !inputs.iter().any(|i| &i.name == name) {
            bail!("there is no input `{name}` in lightnix.inputs");
        }
    }
    let chosen: Vec<&InputEntry> = inputs.iter().filter(|i| names.is_empty() || names.contains(&i.name)).collect();
    if chosen.is_empty() {
        say!("There are no inputs to update");
        return Ok(());
    }
    let mut lock = system.read_lock()?.unwrap_or_else(Lock::empty);
    let mut changed = false;
    let mut modules = false;
    for input in chosen {
        say!("Fetching {}...", input.url);
        let locked = light_nix::inputs::lock(&input.url, true)
            .with_context(|| format!("fetching the flake {}", input.url))?;
        let before = lock.inputs.get(&input.name).filter(|p| p.url == input.url);
        if before.is_some_and(|b| b.locked == locked.pin.locked) {
            say!("{} is up to date ({})", input.name, short_rev(&locked.pin));
            continue;
        }
        let from = before.map_or_else(|| "unlocked".to_owned(), short_rev);
        say!("{}: {from} -> {}", input.name, short_rev(&locked.pin));
        changed = true;
        modules |= !input.modules.is_empty();
        lock.inputs.insert(input.name.clone(), locked.pin);
    }
    if !changed {
        return Ok(());
    }
    if !manage::confirm_change(yes)? {
        return Ok(());
    }
    // Installed packages of the inputs change too, so this rebuilds.
    let uses_packages = config
        .packages()?
        .iter()
        .any(|p| p.name.contains('#'));
    let rebuild = if modules || uses_packages { rebuild } else { Rebuild::none() };
    let (file, _) = manage::pin_versions(&system, &config, Some(lock), None, Refresh::Stale)?;
    manage::apply_with_lock(&system, &config, file, &rebuild)
}

fn describe(pin: &InputPin, description: Option<&str>) {
    let date = pin.last_modified.map(crate::history::format_date).unwrap_or_default();
    say!("  {} {date}{}", short_rev(pin), description.map(|d| format!(" - {d}")).unwrap_or_default());
}

fn short_rev(pin: &InputPin) -> String {
    pin.rev.as_deref().map_or_else(|| "(no revision)".to_owned(), |r| r[..r.len().min(12)].to_owned())
}

fn kind(system: &System) -> &'static str {
    match system.scope {
        Scope::Home => "home-manager",
        _ => "NixOS",
    }
}

fn quoted(names: &[impl AsRef<str>]) -> String {
    names.iter().map(|n| format!("`{}`", n.as_ref())).collect::<Vec<_>>().join(", ")
}
