//! Commands that manage a NixOS configuration or the development shell of a
//! project: init, install, remove, set, unset, rebuild, update and shell.

use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, bail};
use clap::{Args, ValueEnum};
use light_nix::nix::Nix;
use light_nix::nixpkgs;
use light_nix::system::{
    self, Action, ApplyError, Evaluation, PackageInfo, PackageStatus, RecipeInfo, Scope, System, SystemError,
};
use light_nix_core::config::{self, Config, LIGHTNIX};
use light_nix_core::diagnostic::{Diagnostic, Report};
use light_nix_core::flake_lock::{self, Locked};
use light_nix_core::lock::Lock;
use light_nix_core::nix_imports::{self, ImportPatch};
use light_nix_core::search::{self, Package};
use light_nix_core::suggest;

use crate::render::{self, Afterword};

const NIXOS_DIR: &str = "/etc/nixos";

#[derive(Args)]
pub struct Target {
    /// The directory of lightnix.toml: a NixOS configuration or a project.
    /// Default: the nearest one above the working directory (unless run
    /// with sudo), else /etc/nixos
    #[arg(long, env = "LNIX_DIR")]
    dir: Option<PathBuf>,
    /// The NixOS configuration in /etc/nixos, even inside a project
    #[arg(long)]
    system: bool,
    /// Evaluate with this nixpkgs instead of the one pinned in lnix.lock or
    /// flake.lock
    #[arg(long)]
    nixpkgs: Option<PathBuf>,
}

impl Target {
    pub(crate) fn system(&self) -> System {
        let mut system = System::new(self.dir());
        system.nixpkgs_override = self.nixpkgs.clone();
        system
    }

    /// Projects are worked on as their owner; with sudo, lnix is about the
    /// system.
    fn dir(&self) -> PathBuf {
        if let Some(dir) = &self.dir {
            return dir.clone();
        }
        if !self.system
            && sudo_user().is_none()
            && let Some(dir) = std::env::current_dir().ok().as_deref().and_then(nearest_config)
        {
            return dir;
        }
        PathBuf::from(NIXOS_DIR)
    }
}

/// The nearest directory with a lightnix.toml, from `dir` up.
fn nearest_config(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|d| d.join(system::CONFIG_FILE).is_file())
        .map(Path::to_owned)
}

/// Says which project a command works on, since it is found from the
/// working directory.
fn announce_project(system: &System) {
    if system.scope == Scope::Project {
        say!("Project {}", system.dir.display());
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
    pub project: bool,
    pub channel: Option<String>,
    pub rev: Option<String>,
    pub user: Option<String>,
    pub yes: bool,
}

pub fn init(args: InitArgs) -> anyhow::Result<()> {
    if args.project {
        return init_project(args);
    }
    let mut system = System::new(args.target.dir.clone().unwrap_or_else(|| PathBuf::from(NIXOS_DIR)));
    system.nixpkgs_override = args.target.nixpkgs.clone();
    if system.scope == Scope::Project {
        bail!("{} is a project; `lnix init --project` sets it up again", system.dir.display());
    }
    let configuration = system.configuration_path();
    if !configuration.is_file() {
        bail!(
            "{} does not exist; generate one first (nixos-generate-config)",
            configuration.display()
        );
    }
    let config_exists = system.config_path().is_file();
    let directive = if config_exists {
        config::add_schema_directive(&system::read(&system.config_path())?, &system.schema_reference())
    } else {
        None
    };
    let lock_exists = system.lock_path().is_file();
    let user = args.user.or_else(sudo_user);
    let import = format!("./{}", light_nix::bundle::DIR_NAME);
    let patch = nix_imports::add_import(&system::read(&configuration)?, &import);

    say!("lnix will set up {}:", system.dir.display());
    if directive.is_some() {
        say!("  lightnix.toml       keep the existing file; add a #:schema line for editors");
    } else if config_exists {
        say!("  lightnix.toml       keep the existing file");
    } else {
        say!("  lightnix.toml       create it for your settings");
    }
    say!("  lightnix/           write the LightNix Nix library, and the option schema");
    say!("                      editors (taplo, tombi) use to check lightnix.toml");
    if system.is_flake() {
        say!("  lnix.lock           not used: {}", flake_nixpkgs(&system)?);
    } else if lock_exists {
        say!("  lnix.lock           keep the pinned nixpkgs");
    } else {
        say!("  lnix.lock           pin nixpkgs (downloads it once)");
    }
    match &patch {
        ImportPatch::Present => say!("  configuration.nix   imports {import} already"),
        ImportPatch::Patched(_) => say!("  configuration.nix   add {import} to imports"),
        ImportPatch::NoImports => say!("  configuration.nix   no imports list found; you add {import} yourself"),
    }
    if !confirm(args.yes)? {
        return Ok(());
    }

    // Everything that can fail slowly happens before any file is written.
    let lock = if system.is_flake() || lock_exists {
        None
    } else {
        Some(Lock::new(pin_nixpkgs(args.target.nixpkgs.as_deref(), args.rev, args.channel)?))
    };

    if !config_exists {
        system::write_atomic(&system.config_path(), &system::initial_config(user.as_deref()))?;
    } else if let Some(text) = &directive {
        system::write_atomic(&system.config_path(), text)?;
    }
    system.write_bundle()?;
    if let Some(lock) = &lock {
        system::write_atomic(&system.lock_path(), &lock.to_toml())?;
    }
    if let ImportPatch::Patched(text) = &patch {
        system::write_atomic(&configuration, text)?;
    }
    write_schema(&system);

    say!("\nDone. Next:");
    if patch == ImportPatch::NoImports {
        say!("  - add `imports = [ {import} ];` to {}", configuration.display());
    }
    if system.is_flake() {
        say!("  - `git add lightnix.toml lightnix` (flakes only see tracked files)");
    }
    say!("  - `sudo lnix rebuild` to build the system with LightNix");
    say!("  - `sudo lnix install <package>` to install packages");
    Ok(())
}

/// `lnix init --project`: a development shell in the working directory.
fn init_project(args: InitArgs) -> anyhow::Result<()> {
    let dir = match args.target.dir.clone() {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    if System::new(&dir).configuration_path().is_file() {
        bail!("{} is a NixOS configuration; `lnix init` sets it up", dir.display());
    }
    let system = System {
        dir,
        scope: Scope::Project,
        nixpkgs_override: args.target.nixpkgs.clone(),
    };
    let config_exists = system.config_path().is_file();
    let directive = if config_exists {
        config::add_schema_directive(&system::read(&system.config_path())?, &system.schema_reference())
    } else {
        None
    };
    let lock_exists = system.lock_path().is_file();
    let shell_nix_exists = system.shell_nix_path().exists();

    say!("lnix will set up a development shell in {}:", system.dir.display());
    if directive.is_some() {
        say!("  lightnix.toml   keep the existing file; add a #:schema line for editors");
    } else if config_exists {
        say!("  lightnix.toml   keep the existing file");
    } else {
        say!("  lightnix.toml   create it for the packages and variables of the shell");
    }
    say!("  .lightnix/      write the LightNix Nix library, and the option schema");
    say!("                  editors (taplo, tombi) use to check lightnix.toml");
    if system.is_flake() {
        say!("  lnix.lock       not used: {}", flake_nixpkgs(&system)?);
    } else if lock_exists {
        say!("  lnix.lock       keep the pinned nixpkgs");
    } else {
        say!("  lnix.lock       pin nixpkgs (downloads it once)");
    }
    if shell_nix_exists {
        say!("  shell.nix       keep yours; `lnix shell` does not need it");
    } else {
        say!("  shell.nix       create it for nix-shell and direnv");
    }
    if !confirm(args.yes)? {
        return Ok(());
    }

    let lock = if system.is_flake() || lock_exists {
        None
    } else {
        Some(Lock::new(pin_nixpkgs(args.target.nixpkgs.as_deref(), args.rev, args.channel)?))
    };
    if !config_exists {
        system::write_atomic(&system.config_path(), &system::initial_project_config())?;
    } else if let Some(text) = &directive {
        system::write_atomic(&system.config_path(), text)?;
    }
    system.write_bundle()?;
    if let Some(lock) = &lock {
        system::write_atomic(&system.lock_path(), &lock.to_toml())?;
    }
    if !shell_nix_exists {
        system::write_atomic(&system.shell_nix_path(), light_nix::bundle::SHELL_NIX)?;
    }
    write_schema(&system);

    say!("\nDone. Next:");
    say!("  - `lnix install <package>` to add packages (`lnix search <words>` finds them)");
    say!("  - `lnix shell` to enter the shell, `lnix shell -- <command>` to run a command in it");
    say!("  - with direnv, an .envrc of `use nix` and `watch_file lightnix.toml`");
    if system.is_flake() {
        say!("  - `devShells.<system>.default = import ./shell.nix {{ inherit pkgs; }};` in flake.nix");
        say!("  - `git add lightnix.toml shell.nix .lightnix` (flakes only see tracked files)");
    } else {
        say!("  - commit lightnix.toml, shell.nix, .lightnix/ and lnix.lock with the project");
    }
    Ok(())
}

/// What a flake's nixpkgs is locked to, for `init`.
fn flake_nixpkgs(system: &System) -> anyhow::Result<String> {
    Ok(match system.read_flake_lock()? {
        Some(locked) => format!("nixpkgs is the flake's input, locked in flake.lock ({})", describe(&locked)),
        None => "nixpkgs is the flake's input (flake.lock does not exist yet)".to_owned(),
    })
}

/// `nixos-unstable 0123456789ab`
fn describe(locked: &Locked) -> String {
    match &locked.reference {
        Some(reference) => format!("{reference} {}", locked.short()),
        None => locked.short(),
    }
}

fn pin_nixpkgs(
    nixpkgs: Option<&Path>,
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
            let installed = nixpkgs::installed(&nix, nixpkgs)
                .context("finding the installed nixpkgs (is <nixpkgs> set? pass --channel)")?;
            let channel = installed.channel();
            match installed.rev {
                Some(rev) => (rev, Some(channel)),
                None => (nixpkgs::channel_rev(&nix, &channel)?, Some(channel)),
            }
        }
    };
    say!(
        "Downloading nixpkgs {} ({}); this can take a while...",
        &rev[..rev.len().min(12)],
        channel.as_deref().unwrap_or("no channel")
    );
    Ok(nixpkgs::pin(&rev, channel)?)
}

pub fn install(target: Target, packages: Vec<String>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system();
    let (_, mut config) = system.read_config()?;
    announce_project(&system);
    let listed = config.packages()?;
    let mut names = Vec::new();
    for name in packages.iter().map(|p| p.strip_prefix("pkgs.").unwrap_or(p)) {
        if listed.iter().any(|p| p.name == name) {
            say!("{name} is installed already");
        } else if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    if names.is_empty() {
        return Ok(());
    }

    let infos = system.query(&names)?;
    // Missing names get offers from the package index, if it can be had.
    let index = infos
        .iter()
        .any(|i| i.status == PackageStatus::Missing)
        .then(|| crate::search::load_index(&system).ok())
        .flatten();
    let packages = index.as_ref().map(|i| i.packages.as_slice());
    let problems: Vec<Diagnostic> = infos.iter().filter_map(|i| problem(i, packages)).collect();
    if !problems.is_empty() {
        return Err(refusal(problems, "nothing was installed"));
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

    say!("Installing:");
    for info in &infos {
        print_package(info, user.as_deref(), !unfree.allows(&info.name));
    }
    if let Some(user) = &new_user {
        say!("Setting lightnix.primaryUser = \"{user}\" (used by the recipes above)");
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
        say!("\nRelated settings you may want (`lnix set <option> true`):");
        for option in suggestions {
            say!("  {option}");
        }
    }
    if system.scope == Scope::Project {
        say!("Shells entered from now on have them (`lnix shell`)");
    }
    Ok(())
}

pub fn remove(target: Target, packages: Vec<String>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system();
    let (_, mut config) = system.read_config()?;
    announce_project(&system);
    let listed = config.packages()?;
    let names: Vec<&str> = packages.iter().map(|p| p.strip_prefix("pkgs.").unwrap_or(p)).collect();
    let missing: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| !listed.iter().any(|p| p.name == *n))
        .collect();
    if !missing.is_empty() {
        let listed: Vec<&str> = listed.iter().map(|p| p.name.as_str()).collect();
        let problems = missing
            .iter()
            .map(|n| {
                let diagnostic = Diagnostic::error(format!("`{n}` is not in lightnix.packages"));
                match suggest::closest(n, listed.iter().copied(), 1).first() {
                    Some(close) => diagnostic.with_help(format!("did you mean `{close}`?")),
                    None => diagnostic,
                }
            })
            .collect();
        return Err(refusal(problems, "nothing was removed"));
    }

    say!("Removing:");
    for name in &names {
        say!("  - {name}");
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
    announce_project(&system);
    let path = config::parse_path(option)?;
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    let value = config::parse_value(value);
    say!("{option} = {}", value.to_string().trim());
    config.set(&path, value)?;
    apply(&system, &config, &rebuild)
}

pub fn unset(target: Target, option: &str, rebuild: Rebuild) -> anyhow::Result<()> {
    let system = target.system();
    let (_, mut config) = system.read_config()?;
    announce_project(&system);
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
    announce_project(&system);
    refresh_bundle(&system)?;
    let action = action.into();
    announce(&system, action);
    let evaluation = system.rebuild(action)?;
    finish(&system, &evaluation, action);
    Ok(())
}

fn announce(system: &System, action: Action) {
    say!("Evaluating the configuration...");
    match (action, system.scope) {
        (Action::Check, _) => {}
        (_, Scope::Nixos) => say!("Building it with nixos-rebuild:"),
        (_, Scope::Project) => say!("Building the packages of the shell:"),
    }
}

/// nixos-rebuild shows the warnings itself; `check` only evaluates.
fn finish(system: &System, evaluation: &Evaluation, action: Action) {
    if action == Action::Check || system.scope == Scope::Project {
        render::report(&evaluation.warnings);
    }
    if action == Action::Check {
        say!("The configuration is valid: {}", evaluation.drv_path);
    }
}

pub fn update(target: Target, channel: Option<String>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system();
    announce_project(&system);
    if system.is_flake() {
        if channel.is_some() {
            bail!("a flake follows the branch its `nixpkgs` input names; change the input's URL in flake.nix");
        }
        return update_flake(&system, &rebuild, yes);
    }
    let Some(lock) = system.read_lock()? else {
        return Err(SystemError::NotInitialized(system.dir).into());
    };
    let Some(channel) = channel.or_else(|| lock.nixpkgs.channel.clone()) else {
        bail!("lnix.lock does not name a channel to follow; pass --channel");
    };
    let rev = nixpkgs::channel_rev(&Nix::new(None, None), &channel)?;
    if rev == lock.nixpkgs.rev && Some(&channel) == lock.nixpkgs.channel.as_ref() {
        say!("nixpkgs is up to date ({channel} {})", lock.nixpkgs.short_rev());
        return Ok(());
    }
    say!("nixpkgs: {} -> {} ({channel})", lock.nixpkgs.short_rev(), &rev[..12]);
    if !confirm(yes)? {
        return Ok(());
    }
    say!("Downloading nixpkgs; this can take a while...");
    let updated = Lock::new(nixpkgs::pin(&rev, Some(channel))?);
    refresh_bundle(&system)?;
    apply_files(&system, &[(system.lock_path(), updated.to_toml())], &rebuild, "lnix.lock")?;
    write_schema(&system);
    Ok(())
}

/// `lnix update` of a flake: its `nixpkgs` input, with `nix flake update`.
/// flake.lock is put back until the update is confirmed and built, so that a
/// failed build leaves it as it was.
fn update_flake(system: &System, rebuild: &Rebuild, yes: bool) -> anyhow::Result<()> {
    let path = system.flake_lock_path();
    let original = std::fs::read_to_string(&path).ok();
    let before = system.read_flake_lock()?;

    say!("Updating the `{}` input of the flake...", flake_lock::NIXPKGS);
    let mut command = Command::new("nix");
    command
        .args(["--extra-experimental-features", "nix-command flakes", "flake", "update"])
        .arg(flake_lock::NIXPKGS)
        .arg("--flake")
        .arg(std::path::absolute(&system.dir)?);
    command.stdout(std::process::Stdio::from(std::io::stderr()));
    let status = command.status().with_context(|| "failed to run nix")?;
    let updated = std::fs::read_to_string(&path).ok();
    let restored = match &original {
        Some(text) => system::write_atomic(&path, text).is_ok(),
        None => std::fs::remove_file(&path).is_ok(),
    };
    if !restored {
        bail!("{} could not be put back as it was; it holds the update now", path.display());
    }
    if !status.success() {
        bail!("`nix flake update {}` failed", flake_lock::NIXPKGS);
    }
    let Some(updated) = updated else {
        bail!("`nix flake update` did not write {}", path.display());
    };
    let after = flake_lock::nixpkgs(&updated).with_context(|| format!("reading the updated {}", path.display()))?;
    if before.as_ref().is_some_and(|b| b.same_contents(&after)) {
        say!("nixpkgs is up to date ({})", describe(&after));
        return Ok(());
    }
    let from = before.as_ref().map_or_else(|| "unlocked".to_owned(), describe);
    say!("nixpkgs: {from} -> {}", describe(&after));
    if !confirm(yes)? {
        return Ok(());
    }
    refresh_bundle(system)?;
    apply_files(system, &[(path, updated)], rebuild, "flake.lock")?;
    write_schema(system);
    Ok(())
}

/// `lnix shell`: the project's development shell, or `command` run in it.
pub fn shell(target: Target, pure: bool, command: Vec<String>) -> anyhow::Result<()> {
    let system = target.system();
    if system.scope != Scope::Project && target.dir.is_none() && !target.system {
        let cwd = std::env::current_dir()?;
        bail!(
            "no project in {} or above it; `lnix init --project` sets one up",
            cwd.display()
        );
    }
    if system.scope == Scope::Project && system.is_initialized() {
        refresh_bundle(&system)?;
        // Problems in lightnix.toml come as diagnostics rather than as
        // nix-shell's trace.
        let evaluation = system.evaluate()?;
        render::report(&evaluation.warnings);
    }
    let line = (!command.is_empty()).then(|| shell_line(&command));
    let mut shell = system.shell(pure, line.as_deref())?;
    let status = shell.status().with_context(|| "failed to run nix-shell")?;
    if !status.success() {
        // The shell's own exit status, as if it had been run directly.
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// A command line for `sh` that runs `words` as they are.
fn shell_line(words: &[String]) -> String {
    let quote = |word: &String| {
        if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:+@,%".contains(c)) {
            word.clone()
        } else {
            format!("'{}'", word.replace('\'', "'\\''"))
        }
    };
    words.iter().map(quote).collect::<Vec<_>>().join(" ")
}

/// `lnix schema write`
pub fn schema(target: Target) -> anyhow::Result<()> {
    let system = target.system();
    let config = system.config_path();
    if let Some(text) = config::add_schema_directive(&system::read(&config)?, &system.schema_reference()) {
        system::write_atomic(&config, &text)?;
        say!("Added a #:schema line to lightnix.toml");
    }
    say!("Writing the option schema for editors...");
    report_schema(&system.write_schema()?);
    Ok(())
}

/// Writes the schema after a change that makes it stale; it is only for
/// editors, so failing to is a warning.
fn write_schema(system: &System) {
    say!("Writing the option schema for editors...");
    match system.write_schema() {
        Ok(written) => report_schema(&written),
        Err(error) => {
            let mut report = Report::new();
            report.push(
                Diagnostic::warning(format!("the option schema for editors was not written: {error}"))
                    .with_help("`lnix schema write` tries again"),
            );
            render::report(&report);
        }
    }
}

fn report_schema(written: &system::SchemaWritten) {
    say!("  {} ({} options)", written.path.display(), written.options);
    if let Some(reason) = &written.without_configuration {
        let mut report = Report::new();
        report.push(
            Diagnostic::warning("the schema has no options of configuration.nix's imports")
                .with_note(reason.clone())
                .with_help("it allows unknown keys instead, so editors do not flag typos in option names"),
        );
        render::report(&report);
    }
}

/// Writes lightnix.toml and rebuilds, restoring the file if the build fails.
fn apply(system: &System, config: &Config, rebuild: &Rebuild) -> anyhow::Result<()> {
    refresh_bundle(system)?;
    apply_files(system, &[(system.config_path(), config.to_string())], rebuild, "lightnix.toml")
}

/// Writes `files` and rebuilds, restoring them if that fails.
fn apply_files(system: &System, files: &[(PathBuf, String)], rebuild: &Rebuild, file: &str) -> anyhow::Result<()> {
    let action = rebuild.action();
    if let Some(action) = action {
        announce(system, action);
    }
    match system.apply(files, action) {
        Ok(evaluation) => {
            if let (Some(evaluation), Some(action)) = (evaluation, action) {
                finish(system, &evaluation, action);
            }
            Ok(())
        }
        Err(ApplyError::Rebuild { error, restored: true }) => Err(anyhow::Error::new(error)
            .context(Afterword(format!("{file} was restored; nothing was changed")))),
        Err(ApplyError::Rebuild { error, restored: false }) => Err(anyhow::Error::new(error).context(
            Afterword(format!("{file} could not be restored; it keeps the change that failed")),
        )),
        Err(ApplyError::Write(error)) => Err(error.into()),
    }
}

/// Keeps lightnix/ in step with this lnix.
fn refresh_bundle(system: &System) -> anyhow::Result<()> {
    let changed = system.write_bundle()?;
    if !changed.is_empty() {
        say!("Updated the LightNix library in lightnix/ ({} file(s))", changed.len());
    }
    Ok(())
}

fn refusal(problems: Vec<Diagnostic>, afterword: &str) -> anyhow::Error {
    let mut report = Report::new();
    for problem in problems {
        report.push(problem);
    }
    anyhow::Error::new(report).context(Afterword(afterword.to_owned()))
}

/// What keeps a package from being installed; `index` is the package index,
/// for offers in place of names that are not in nixpkgs.
fn problem(info: &PackageInfo, index: Option<&[Package]>) -> Option<Diagnostic> {
    let name = &info.name;
    match info.status {
        PackageStatus::Missing => {
            let diagnostic = Diagnostic::error(format!("`{name}` is not in nixpkgs"));
            let close = suggest::closest(name, info.siblings.iter().map(String::as_str), 3);
            Some(match index {
                Some(index) => match offers(name, &close, index) {
                    Some(help) => diagnostic.with_help(help),
                    None => diagnostic.with_help("`lnix search <words>` finds packages by name and description"),
                },
                None if close.is_empty() => {
                    diagnostic.with_help(format!("search for it at https://search.nixos.org/packages?query={name}"))
                }
                None => diagnostic.with_help(format!("did you mean {}?", alternatives(&close))),
            })
        }
        PackageStatus::Set => {
            let examples: Vec<String> = info.children.iter().take(3).map(|c| format!("{name}.{c}")).collect();
            Some(
                Diagnostic::error(format!("`{name}` is a set of packages, not a package")).with_help(format!(
                    "install packages from it, e.g. {}",
                    quoted(&examples.iter().map(String::as_str).collect::<Vec<_>>())
                )),
            )
        }
        PackageStatus::Error => Some(
            Diagnostic::error(format!("`{name}` cannot be evaluated"))
                .with_note("it may have been removed or renamed in this nixpkgs"),
        ),
        PackageStatus::Package if !info.available => {
            Some(Diagnostic::error(format!("`{name}` is not available on this platform")))
        }
        PackageStatus::Package if info.broken => {
            Some(Diagnostic::error(format!("`{name}` is marked as broken in nixpkgs")))
        }
        PackageStatus::Package if info.insecure => Some(Diagnostic::error(format!(
            "`{name}` has known vulnerabilities and is refused by nixpkgs"
        ))),
        PackageStatus::Package => None,
    }
}

/// Packages to install instead of `name`, with their descriptions.
fn offers(name: &str, close: &[&str], index: &[Package]) -> Option<String> {
    let offered = search::alternatives(index, name, close, 5);
    if offered.attrs.is_empty() {
        return None;
    }
    let width = offered.attrs.iter().map(|attr| attr.chars().count()).max().unwrap_or(0);
    let mut help = String::from("did you mean one of these?");
    for attr in &offered.attrs {
        let description = search::find(index, attr).map_or("", |p| p.description.trim());
        let line = format!("  {attr:width$}  {}", shorten(description, 60));
        help += &format!("\n{}", line.trim_end());
    }
    if offered.matches > offered.attrs.len() {
        help += &format!("\n`lnix search {}` shows all {} matches", offered.query, offered.matches);
    }
    Some(help)
}

fn shorten(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text.to_owned(),
    }
}

fn print_package(info: &PackageInfo, user: Option<&str>, newly_unfree: bool) {
    let version = info.version.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
    let description = info.description.as_deref().map(|d| format!(" - {d}")).unwrap_or_default();
    say!("  + {}{version}{description}", info.name);
    if let Some(recipe) = &info.recipe {
        print_recipe(recipe, user);
    }
    if info.unfree && newly_unfree {
        say!("      unfree license: it will be allowed in lightnix.allowUnfree");
    }
}

fn print_recipe(recipe: &RecipeInfo, user: Option<&str>) {
    match &recipe.description {
        Some(description) => say!("      recipe `{}`: {description}", recipe.name),
        None => say!("      recipe `{}`", recipe.name),
    }
    let mut settings = Vec::new();
    flatten(&recipe.set, String::new(), &mut settings);
    for (path, value) in settings {
        let path = path.replace("${user}", user.unwrap_or("<user>"));
        say!("        {path} = {value}");
    }
    match &recipe.install {
        serde_json::Value::String(target) if target != "environment.systemPackages" => {
            say!("        installed into {target}");
        }
        _ => {}
    }
}

pub(crate) fn flatten(value: &serde_json::Value, prefix: String, out: &mut Vec<(String, String)>) {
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

/// `a`, `b` or `c`
fn alternatives(names: &[&str]) -> String {
    match names {
        [init @ .., last] if !init.is_empty() => format!("{} or `{last}`", quoted(init)),
        _ => quoted(names),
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
    eprint!("Proceed? [Y/n] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    let proceed = matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes");
    if !proceed {
        say!("Nothing was changed.");
    }
    Ok(proceed)
}
