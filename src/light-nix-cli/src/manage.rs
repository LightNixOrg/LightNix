//! Commands that manage a NixOS configuration: init, install, remove, set,
//! unset, rebuild and update.

use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::PathBuf;

use anyhow::{Context as _, bail};
use clap::{Args, ValueEnum};
use light_nix::nix::Nix;
use light_nix::nixpkgs;
use light_nix::system::{
    self, Action, ApplyError, PackageInfo, PackageStatus, RecipeInfo, System, SystemError,
};
use light_nix_core::config::{self, Config, LIGHTNIX};
use light_nix_core::lock::Lock;
use light_nix_core::nix_imports::{self, ImportPatch};
use light_nix_core::suggest;

#[derive(Args)]
pub struct Target {
    /// NixOS configuration directory
    #[arg(long, env = "LNIX_DIR", default_value = "/etc/nixos")]
    dir: PathBuf,
    /// Evaluate with this nixpkgs instead of the one pinned in lnix.lock
    #[arg(long)]
    nixpkgs: Option<PathBuf>,
}

impl Target {
    fn system(&self) -> System {
        System {
            dir: self.dir.clone(),
            nixpkgs_override: self.nixpkgs.clone(),
        }
    }
}

#[derive(Args)]
pub struct Rebuild {
    /// Only edit lightnix.toml
    #[arg(long)]
    no_rebuild: bool,
    /// What to do with the new configuration
    #[arg(long, value_enum, default_value_t = ActionArg::Switch)]
    action: ActionArg,
}

impl Rebuild {
    fn action(&self) -> Option<Action> {
        (!self.no_rebuild).then(|| self.action.into())
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ActionArg {
    /// Build, activate and make it the boot default (nixos-rebuild switch)
    Switch,
    /// Build and make it the boot default
    Boot,
    /// Build and activate, but do not make it the boot default
    Test,
    /// Only build
    Build,
    /// Show what would be built
    DryBuild,
    /// Only evaluate; needs neither root nor NixOS
    Check,
}

impl From<ActionArg> for Action {
    fn from(action: ActionArg) -> Self {
        match action {
            ActionArg::Switch => Action::Switch,
            ActionArg::Boot => Action::Boot,
            ActionArg::Test => Action::Test,
            ActionArg::Build => Action::Build,
            ActionArg::DryBuild => Action::DryBuild,
            ActionArg::Check => Action::Check,
        }
    }
}

pub struct InitArgs {
    pub target: Target,
    pub channel: Option<String>,
    pub rev: Option<String>,
    pub user: Option<String>,
    pub yes: bool,
}

pub fn init(args: InitArgs) -> anyhow::Result<()> {
    let system = args.target.system();
    let configuration = system.configuration_path();
    if !configuration.is_file() {
        bail!(
            "{} does not exist; generate one first (nixos-generate-config)",
            configuration.display()
        );
    }
    let config_exists = system.config_path().is_file();
    let lock_exists = system.lock_path().is_file();
    let user = args.user.or_else(sudo_user);
    let import = format!("./{}", light_nix::bundle::DIR_NAME);
    let patch = nix_imports::add_import(&system::read(&configuration)?, &import);

    println!("lnix will set up {}:", system.dir.display());
    if config_exists {
        println!("  lightnix.toml       keep the existing file");
    } else {
        println!("  lightnix.toml       create it for your settings");
    }
    println!("  lightnix/           write the LightNix Nix library");
    if system.is_flake() {
        println!("  lnix.lock           not used: nixpkgs is pinned by flake.lock");
    } else if lock_exists {
        println!("  lnix.lock           keep the pinned nixpkgs");
    } else {
        println!("  lnix.lock           pin nixpkgs (downloads it once)");
    }
    match &patch {
        ImportPatch::Present => println!("  configuration.nix   imports {import} already"),
        ImportPatch::Patched(_) => println!("  configuration.nix   add {import} to imports"),
        ImportPatch::NoImports => println!("  configuration.nix   no imports list found; you add {import} yourself"),
    }
    if !confirm(args.yes)? {
        return Ok(());
    }

    // Everything that can fail slowly happens before any file is written.
    let lock = if system.is_flake() || lock_exists {
        None
    } else {
        Some(Lock::new(pin_nixpkgs(&args.target, args.rev, args.channel)?))
    };

    if !config_exists {
        system::write_atomic(&system.config_path(), &system::initial_config(user.as_deref()))?;
    }
    system.write_bundle()?;
    if let Some(lock) = &lock {
        system::write_atomic(&system.lock_path(), &lock.to_toml())?;
    }
    if let ImportPatch::Patched(text) = &patch {
        system::write_atomic(&configuration, text)?;
    }

    println!("\nDone. Next:");
    if patch == ImportPatch::NoImports {
        println!("  - add `imports = [ {import} ];` to {}", configuration.display());
    }
    if system.is_flake() {
        println!("  - `git add lightnix.toml lightnix` (flakes only see tracked files)");
    }
    println!("  - `sudo lnix rebuild` to build the system with LightNix");
    println!("  - `sudo lnix install <package>` to install packages");
    Ok(())
}

fn pin_nixpkgs(
    target: &Target,
    rev: Option<String>,
    channel: Option<String>,
) -> anyhow::Result<light_nix_core::lock::Pin> {
    let nix = Nix::new(None, None);
    let (rev, channel) = match (rev, channel) {
        (Some(rev), channel) => (rev, channel),
        (None, Some(channel)) => (nixpkgs::channel_rev(&nix, &channel)?, Some(channel)),
        (None, None) => {
            // The nixpkgs the system is built with today, so that switching
            // to LightNix changes nothing else.
            let installed = nixpkgs::installed(&nix, target.nixpkgs.as_deref())
                .context("finding the installed nixpkgs (is <nixpkgs> set? pass --channel)")?;
            let channel = installed.channel();
            match installed.rev {
                Some(rev) => (rev, Some(channel)),
                None => (nixpkgs::channel_rev(&nix, &channel)?, Some(channel)),
            }
        }
    };
    println!(
        "Downloading nixpkgs {} ({}); this can take a while...",
        &rev[..rev.len().min(12)],
        channel.as_deref().unwrap_or("no channel")
    );
    Ok(nixpkgs::pin(&rev, channel)?)
}

pub fn install(target: Target, packages: Vec<String>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system();
    let (_, mut config) = system.read_config()?;
    let listed = config.packages()?;
    let mut names = Vec::new();
    for name in packages.iter().map(|p| p.strip_prefix("pkgs.").unwrap_or(p)) {
        if listed.iter().any(|p| p.name == name) {
            println!("{name} is installed already");
        } else if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    if names.is_empty() {
        return Ok(());
    }

    let infos = system.query(&names)?;
    let problems: Vec<String> = infos.iter().filter_map(problem).collect();
    if !problems.is_empty() {
        bail!("cannot install:\n  {}", problems.join("\n  "));
    }

    let unfree = config.allow_unfree()?;
    let needs_user = infos.iter().any(|i| i.recipe.as_ref().is_some_and(|r| r.needs_user));
    let new_user = if needs_user && config.primary_user().is_none() {
        let Some(user) = sudo_user() else {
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

    println!("Installing:");
    for info in &infos {
        print_package(info, user.as_deref(), !unfree.allows(&info.name));
    }
    if let Some(user) = &new_user {
        println!("Setting lightnix.primaryUser = \"{user}\" (used by the recipes above)");
    }
    if !confirm(yes)? {
        return Ok(());
    }

    for info in &infos {
        config.add_package(&info.name)?;
        if info.unfree {
            config.add_unfree(&info.name)?;
        }
    }
    if let Some(user) = &new_user {
        config.set(&[LIGHTNIX, "primaryUser"], user.as_str().into())?;
    }
    apply(&system, &config, &rebuild)?;

    let suggestions: Vec<&String> = infos
        .iter()
        .filter_map(|i| i.recipe.as_ref())
        .flat_map(|r| &r.suggest)
        .collect();
    if !suggestions.is_empty() {
        println!("\nRelated settings you may want (`lnix set <option> true`):");
        for option in suggestions {
            println!("  {option}");
        }
    }
    Ok(())
}

pub fn remove(target: Target, packages: Vec<String>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system();
    let (_, mut config) = system.read_config()?;
    let listed = config.packages()?;
    let names: Vec<&str> = packages.iter().map(|p| p.strip_prefix("pkgs.").unwrap_or(p)).collect();
    let missing: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| !listed.iter().any(|p| p.name == *n))
        .collect();
    if !missing.is_empty() {
        let listed: Vec<&str> = listed.iter().map(|p| p.name.as_str()).collect();
        let hints: Vec<String> = missing
            .iter()
            .map(|n| match suggest::closest(n, listed.iter().copied(), 1).first() {
                Some(close) => format!("`{n}` is not in lightnix.packages (did you mean `{close}`?)"),
                None => format!("`{n}` is not in lightnix.packages"),
            })
            .collect();
        bail!("cannot remove:\n  {}", hints.join("\n  "));
    }

    println!("Removing:");
    for name in &names {
        println!("  - {name}");
    }
    if !confirm(yes)? {
        return Ok(());
    }
    for name in &names {
        config.remove_package(name)?;
        config.remove_unfree(name)?;
    }
    apply(&system, &config, &rebuild)
}

pub fn set(target: Target, option: &str, value: &str, rebuild: Rebuild) -> anyhow::Result<()> {
    let system = target.system();
    let (_, mut config) = system.read_config()?;
    let path = config::parse_path(option)?;
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    let value = config::parse_value(value);
    println!("{option} = {}", value.to_string().trim());
    config.set(&path, value)?;
    apply(&system, &config, &rebuild)
}

pub fn unset(target: Target, option: &str, rebuild: Rebuild) -> anyhow::Result<()> {
    let system = target.system();
    let (_, mut config) = system.read_config()?;
    let path = config::parse_path(option)?;
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    if !config.unset(&path) {
        bail!("`{option}` is not set in lightnix.toml");
    }
    apply(&system, &config, &rebuild)
}

pub fn rebuild(target: Target, action: ActionArg) -> anyhow::Result<()> {
    let system = target.system();
    if !system.is_initialized() {
        return Err(SystemError::NotInitialized(system.dir).into());
    }
    refresh_bundle(&system)?;
    Ok(system.rebuild(action.into())?)
}

pub fn update(target: Target, channel: Option<String>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system();
    let Some(lock) = system.read_lock()? else {
        if system.is_flake() {
            bail!("this configuration is a flake; update it with `nix flake update`");
        }
        return Err(SystemError::NotInitialized(system.dir).into());
    };
    let Some(channel) = channel.or_else(|| lock.nixpkgs.channel.clone()) else {
        bail!("lnix.lock does not name a channel to follow; pass --channel");
    };
    let rev = nixpkgs::channel_rev(&Nix::new(None, None), &channel)?;
    if rev == lock.nixpkgs.rev && Some(&channel) == lock.nixpkgs.channel.as_ref() {
        println!("nixpkgs is up to date ({channel} {})", lock.nixpkgs.short_rev());
        return Ok(());
    }
    println!("nixpkgs: {} -> {} ({channel})", lock.nixpkgs.short_rev(), &rev[..12]);
    if !confirm(yes)? {
        return Ok(());
    }
    println!("Downloading nixpkgs; this can take a while...");
    let updated = Lock::new(nixpkgs::pin(&rev, Some(channel))?);
    refresh_bundle(&system)?;
    let result = system.apply(&[(system.lock_path(), updated.to_toml())], rebuild.action());
    report(result, "lnix.lock")
}

/// Writes lightnix.toml and rebuilds, restoring the file if the build fails.
fn apply(system: &System, config: &Config, rebuild: &Rebuild) -> anyhow::Result<()> {
    refresh_bundle(system)?;
    let result = system.apply(&[(system.config_path(), config.to_string())], rebuild.action());
    report(result, "lightnix.toml")
}

fn report(result: Result<(), ApplyError>, file: &str) -> anyhow::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(ApplyError::Rebuild { error, restored: true }) => {
            Err(anyhow::Error::new(error).context(format!("the build failed; {file} was restored")))
        }
        Err(ApplyError::Rebuild { error, restored: false }) => Err(anyhow::Error::new(error)
            .context(format!("the build failed, and {file} could not be restored"))),
        Err(ApplyError::Write(error)) => Err(error.into()),
    }
}

/// Keeps lightnix/ in step with this lnix.
fn refresh_bundle(system: &System) -> anyhow::Result<()> {
    let changed = system.write_bundle()?;
    if !changed.is_empty() {
        println!("Updated the LightNix library in lightnix/ ({} file(s))", changed.len());
    }
    Ok(())
}

fn problem(info: &PackageInfo) -> Option<String> {
    let name = &info.name;
    match info.status {
        PackageStatus::Missing => {
            let close = suggest::closest(name, info.siblings.iter().map(String::as_str), 3);
            Some(if close.is_empty() {
                format!("`{name}` is not in nixpkgs")
            } else {
                format!("`{name}` is not in nixpkgs; did you mean {}?", quoted(&close))
            })
        }
        PackageStatus::Set => {
            let examples: Vec<String> = info.children.iter().take(3).map(|c| format!("{name}.{c}")).collect();
            Some(format!(
                "`{name}` is a set of packages, e.g. {}",
                quoted(&examples.iter().map(String::as_str).collect::<Vec<_>>())
            ))
        }
        PackageStatus::Error => Some(format!(
            "`{name}` cannot be evaluated; it may have been removed or renamed"
        )),
        PackageStatus::Package if !info.available => {
            Some(format!("`{name}` is not available on this platform"))
        }
        PackageStatus::Package if info.broken => Some(format!("`{name}` is marked as broken in nixpkgs")),
        PackageStatus::Package if info.insecure => {
            Some(format!("`{name}` has known vulnerabilities and is refused by nixpkgs"))
        }
        PackageStatus::Package => None,
    }
}

fn print_package(info: &PackageInfo, user: Option<&str>, newly_unfree: bool) {
    let version = info.version.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
    let description = info.description.as_deref().map(|d| format!(" - {d}")).unwrap_or_default();
    println!("  + {}{version}{description}", info.name);
    if let Some(recipe) = &info.recipe {
        print_recipe(recipe, user);
    }
    if info.unfree && newly_unfree {
        println!("      unfree license: it will be allowed in lightnix.allowUnfree");
    }
}

fn print_recipe(recipe: &RecipeInfo, user: Option<&str>) {
    match &recipe.description {
        Some(description) => println!("      recipe `{}`: {description}", recipe.name),
        None => println!("      recipe `{}`", recipe.name),
    }
    let mut settings = Vec::new();
    flatten(&recipe.set, String::new(), &mut settings);
    for (path, value) in settings {
        let path = path.replace("${user}", user.unwrap_or("<user>"));
        println!("        {path} = {value}");
    }
    match &recipe.install {
        serde_json::Value::String(target) if target != "environment.systemPackages" => {
            println!("        installed into {target}");
        }
        _ => {}
    }
}

fn flatten(value: &serde_json::Value, prefix: String, out: &mut Vec<(String, String)>) {
    match value {
        serde_json::Value::Object(map) if !map.is_empty() => {
            for (key, value) in map {
                let key = if key.contains('.') { format!("\"{key}\"") } else { key.clone() };
                let path = if prefix.is_empty() { key } else { format!("{prefix}.{key}") };
                flatten(value, path, out);
            }
        }
        serde_json::Value::Object(_) if prefix.is_empty() => {}
        _ => out.push((prefix, value.to_string())),
    }
}

fn quoted(names: &[&str]) -> String {
    names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")
}

/// The user who ran `sudo lnix ...`.
fn sudo_user() -> Option<String> {
    std::env::var("SUDO_USER").ok().filter(|u| !u.is_empty() && u != "root")
}

fn confirm(yes: bool) -> anyhow::Result<bool> {
    if yes || !std::io::stdin().is_terminal() {
        return Ok(true);
    }
    print!("Proceed? [Y/n] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    let proceed = matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes");
    if !proceed {
        println!("Nothing was changed.");
    }
    Ok(proceed)
}
