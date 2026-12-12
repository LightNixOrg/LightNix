//! Commands that manage a NixOS configuration, a home-manager configuration
//! or the development shell of a project: init, install, remove, set, unset,
//! rebuild, update and develop.

use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, bail};
use clap::{Args, ValueEnum};
use light_nix::nix::Nix;
use light_nix::nixpkgs;
use light_nix::versions::{Pinned, Pinner, Refresh};
use light_nix::system::{
    self, Action, ApplyError, Evaluation, PackageInfo, PackageStatus, RecipeInfo, Scope, System, SystemError,
};
use light_nix_core::config::{self, Config, InputEntry, LIGHTNIX};
use light_nix_core::diagnostic::{Diagnostic, Report};
use light_nix_core::flake_lock::{self, Locked};
use light_nix_core::flakeref;
use light_nix_core::lock::{self, Lock, Pin};
use light_nix_core::nix_imports::{self, ImportPatch};
use light_nix_core::search::{self, Package};
use light_nix_core::suggest;
use light_nix_core::version::{self, Spec};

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
    /// Your home-manager configuration (~/.config/home-manager)
    #[arg(long, conflicts_with_all = ["dir", "system"])]
    user: bool,
    /// Evaluate with this nixpkgs instead of the one pinned in lnix.lock or
    /// flake.lock
    #[arg(long)]
    nixpkgs: Option<PathBuf>,
}

impl Target {
    pub(crate) fn system(&self) -> anyhow::Result<System> {
        let mut system = if self.user {
            System::with_scope(Scope::Home, home_dir()?)
        } else {
            System::new(self.dir())
        };
        system.nixpkgs_override = self.nixpkgs.clone();
        Ok(system)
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

/// The user's home-manager configuration directory. Activating it as root
/// would set up root's home instead, so sudo is refused.
fn home_dir() -> anyhow::Result<PathBuf> {
    if sudo_user().is_some() {
        bail!("`--user` is about your own home-manager configuration; run lnix without sudo");
    }
    system::home_manager_dir().context("neither $XDG_CONFIG_HOME nor $HOME is set")
}

/// The nearest directory with a lightnix.toml, from `dir` up.
fn nearest_config(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|d| d.join(system::CONFIG_FILE).is_file())
        .map(Path::to_owned)
}

/// Says which project a command works on, since it is found from the
/// working directory.
pub(crate) fn announce_project(system: &System) {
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

    /// Only writing the files, for changes that do not change the system.
    pub(crate) fn none() -> Self {
        Self {
            no_rebuild: true,
            action: ActionArg::Switch,
        }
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
    pub primary_user: Option<String>,
    /// The flake lnix installs itself from, unless `--no-lnix`.
    pub lnix: Option<String>,
    /// `--project`: write a flake.nix for `nix develop` unless the project
    /// has one.
    pub flake: bool,
    pub yes: bool,
    /// The settings of a new configuration (`crate::fresh`).
    pub fresh: FreshArgs,
}

/// `lnix init` options for a new configuration, as when installing NixOS.
#[derive(Args)]
pub struct FreshArgs {
    /// Where the new system is mounted, when installing NixOS: its
    /// configuration goes to <ROOT>/etc/nixos
    #[arg(long, default_value = "/")]
    pub root: PathBuf,
    /// For a new configuration: the host name (default: nixos)
    #[arg(long)]
    pub hostname: Option<String>,
    /// For a new configuration: the time zone, e.g. Asia/Tokyo (default:
    /// that of the running system)
    #[arg(long)]
    pub timezone: Option<String>,
    /// For a new configuration: the locale (default: en_US.UTF-8)
    #[arg(long)]
    pub locale: Option<String>,
    /// For a new configuration: the console keyboard layout (default: us)
    #[arg(long)]
    pub keymap: Option<String>,
}

impl FreshArgs {
    fn given(&self) -> bool {
        self.hostname.is_some() || self.timezone.is_some() || self.locale.is_some() || self.keymap.is_some()
    }
}

pub fn init(args: InitArgs) -> anyhow::Result<()> {
    if args.project {
        return init_project(args);
    }
    if args.target.user {
        return init_home(args);
    }
    let dir = match &args.target.dir {
        Some(dir) => dir.clone(),
        None if args.fresh.root != Path::new("/") => args.fresh.root.join("etc/nixos"),
        None => PathBuf::from(NIXOS_DIR),
    };
    let mut system = System::new(dir);
    system.nixpkgs_override = args.target.nixpkgs.clone();
    if system.scope == Scope::Project {
        bail!("{} is a project; `lnix init --project` sets it up again", system.dir.display());
    }
    let configuration = system.configuration_path();
    if !configuration.is_file() {
        if system.config_path().is_file() {
            bail!(
                "{} has a lightnix.toml but no configuration.nix; write one that imports ./lightnix",
                system.dir.display()
            );
        }
        let user = args.primary_user.or_else(sudo_user);
        return crate::fresh::init(
            &system,
            crate::fresh::Settings {
                root: args.fresh.root,
                hostname: args.fresh.hostname,
                timezone: args.fresh.timezone,
                locale: args.fresh.locale,
                keymap: args.fresh.keymap,
                primary_user: user,
                channel: args.channel,
                rev: args.rev,
                nixpkgs: args.target.nixpkgs,
                lnix: args.lnix,
                yes: args.yes,
            },
        );
    }
    if args.fresh.given() {
        bail!(
            "{} has a configuration already; change its settings with `lnix set`, \
             e.g. `lnix set networking.hostName <name>`",
            system.dir.display()
        );
    }
    let config_exists = system.config_path().is_file();
    let directive = if config_exists {
        config::add_schema_directive(&system::read(&system.config_path())?, &system.schema_reference())
    } else {
        None
    };
    let lock_exists = system.lock_path().is_file();
    let user = args.primary_user.or_else(sudo_user);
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
    if let Some(url) = &args.lnix {
        say!("  lnix                install itself into the system from {url}, so that");
        say!("                      `lnix update` updates it (`--no-lnix`: not)");
    }
    if !confirm(args.yes)? {
        return Ok(());
    }

    // Everything that can fail slowly happens before any file is written.
    let mut lock = if system.is_flake() || lock_exists {
        None
    } else {
        Some(Lock::new(pin_nixpkgs(args.target.nixpkgs.as_deref(), args.rev, args.channel)?))
    };
    let text = match (&directive, config_exists) {
        (Some(text), _) => text.clone(),
        (None, true) => system::read(&system.config_path())?,
        (None, false) => system::initial_config(user.as_deref()),
    };
    let mut config = Config::parse(&text)?;
    let lnix = match &args.lnix {
        Some(url) => lnix_itself(&config, url),
        None => None,
    };
    if let Some(lnix) = &lnix {
        let mut with_lnix = match lock.take() {
            Some(lock) => lock,
            None => system.read_lock()?.unwrap_or_else(Lock::empty),
        };
        crate::flakes::add_self(&mut config, &mut with_lnix, lnix)?;
        lock = Some(with_lnix);
    }

    if !config_exists || directive.is_some() || lnix.is_some() {
        system::write_atomic(&system.config_path(), &config.to_string())?;
    }
    report_entries(&system.write_bundle()?);
    if let Some(lock) = &lock {
        system::write_atomic(&system.lock_path(), &lock.to_toml())?;
    }
    if let ImportPatch::Patched(text) = &patch {
        system::write_atomic(&configuration, text)?;
    }
    write_schema(&system);
    // A flake sees only the files git knows.
    let mut new_files = vec![system.config_path(), system.bundle_dir()];
    if lock.is_some() {
        new_files.push(system.lock_path());
    }
    if system.track(&new_files) {
        say!("Added the new files to git (`git add --intent-to-add`): the flake only sees tracked files");
    }

    say!("\nDone.");
    if patch == ImportPatch::NoImports {
        say!("Next: add `imports = [ {import} ];` to {}, then build the system", configuration.display());
        return Ok(());
    }
    build_first(&system, args.lnix.as_deref(), lnix.is_some(), args.yes)
}

/// The end of `lnix init`: the system is to be built with LightNix. When
/// lnix is not a command of the system yet (it ran with `nix run`), the
/// running system is built now (asking first), which installs lnix; other
/// configurations get the command that builds them without it.
pub(crate) fn build_first(system: &System, lnix_from: Option<&str>, installs_lnix: bool, yes: bool) -> anyhow::Result<()> {
    let nix_run = format!(
        "sudo nix --extra-experimental-features 'nix-command flakes' run {} -- rebuild",
        lnix_from.unwrap_or(crate::flakes::LNIX_FLAKE)
    );
    if lnix_on_path() {
        let with = if installs_lnix { ", and lnix with it" } else { "" };
        say!("Next: `sudo lnix rebuild` to build the system with LightNix{with}");
        say!("      then `sudo lnix install <package>` to install packages");
        return Ok(());
    }
    let running = system.scope == Scope::Nixos
        && std::fs::canonicalize(&system.dir).ok() == std::fs::canonicalize(NIXOS_DIR).ok();
    if !(running && installs_lnix) {
        say!("Next: build the system with `{nix_run}` (lnix is not a command of this system)");
        return Ok(());
    }
    say!("lnix is not a command of this system yet: building the system with LightNix installs it");
    say!("(the first time, lnix is built from source too).");
    if asks(yes) && !ask("Build the system and switch to it now?")? {
        say!("Later: `{nix_run}`");
        return Ok(());
    }
    announce(system, Action::Switch);
    match system.rebuild(Action::Switch) {
        Ok(evaluation) => {
            finish(system, &evaluation, Action::Switch);
            say!("\nlnix is installed: `sudo lnix install <package>` installs packages, `lnix --help` shows the rest");
            Ok(())
        }
        Err(error) => Err(anyhow::Error::new(error).context(Afterword(format!(
            "the configuration is written; build it again with `{nix_run}`"
        )))),
    }
}

/// Whether `lnix` is a command of PATH.
fn lnix_on_path() -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("lnix").is_file()))
}

/// lnix itself to install into a configuration from the flake `url`
/// (`lnix init`), locked; `None`, and why, when it cannot be: then `lnix init`
/// goes on without it.
pub(crate) fn lnix_itself(config: &Config, url: &str) -> Option<crate::flakes::SelfInstall> {
    match crate::flakes::self_install(config, url) {
        Ok(lnix) => lnix,
        Err(error) => {
            say!("lnix is not installed into the system: {error:#}");
            say!("(`sudo lnix install {url}` installs it later)");
            None
        }
    }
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
    let mut system = System::with_scope(Scope::Project, dir);
    system.nixpkgs_override = args.target.nixpkgs.clone();
    let config_exists = system.config_path().is_file();
    let directive = if config_exists {
        config::add_schema_directive(&system::read(&system.config_path())?, &system.schema_reference())
    } else {
        None
    };
    let lock_exists = system.lock_path().is_file();
    let shell_nix_exists = system.shell_nix_path().exists();
    // A flake.nix of lnix's, for `nix develop`, starting from the nixpkgs
    // lnix.lock pins if it does.
    let write_flake = args.flake && !system.is_flake();
    let old_lock = if write_flake { system.read_lock()? } else { None };
    let old_pin = old_lock.as_ref().and_then(|lock| lock.nixpkgs.clone());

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
    if write_flake {
        say!("  flake.nix       create it for `nix develop`");
        say!("  flake.lock      lock nixpkgs (downloads it once)");
        if old_pin.is_some() {
            say!("  lnix.lock       its nixpkgs moves to flake.lock, at the same revision");
        }
    } else if system.is_flake() {
        say!("  lnix.lock       not used: {}", flake_nixpkgs(&system)?);
    } else if lock_exists {
        say!("  lnix.lock       keep the pinned nixpkgs");
    } else {
        say!("  lnix.lock       pin nixpkgs (downloads it once)");
    }
    if shell_nix_exists {
        say!("  shell.nix       keep yours; `lnix develop` does not need it");
    } else {
        say!("  shell.nix       create it for nix-shell and direnv");
    }
    if !confirm(args.yes)? {
        return Ok(());
    }

    // The nixpkgs to start from: lnix.lock's when it moves to flake.lock.
    let flake_nixpkgs = match (&old_pin, &args.rev, &args.channel) {
        _ if !write_flake => None,
        (Some(pin), None, None) => Some((pin.rev.clone(), pin.channel.clone())),
        _ => Some(nixpkgs_revision(args.target.nixpkgs.as_deref(), args.rev.clone(), args.channel.clone())?),
    };
    let lock = if system.is_flake() || write_flake || lock_exists {
        None
    } else {
        Some(Lock::new(pin_nixpkgs(args.target.nixpkgs.as_deref(), args.rev, args.channel)?))
    };
    let mut new = Vec::new();
    if !config_exists {
        system::write_atomic(&system.config_path(), &system::initial_project_config())?;
        new.push(system.config_path());
    } else if let Some(text) = &directive {
        system::write_atomic(&system.config_path(), text)?;
    }
    if let Some((_, channel)) = &flake_nixpkgs {
        let channel = channel.as_deref().unwrap_or("nixos-unstable");
        system::write_atomic(&system.flake_path(), &light_nix::bundle::project_flake(channel))?;
        new.push(system.flake_path());
        // The flake sees only what git does, in a git repository.
        new.push(system.config_path());
        if lock_exists {
            new.push(system.lock_path());
        }
    }
    if !shell_nix_exists {
        system::write_atomic(&system.shell_nix_path(), light_nix::bundle::SHELL_NIX)?;
        new.push(system.shell_nix_path());
    }
    system.track(&new);
    report_entries(&system.write_bundle()?);
    if let Some(lock) = &lock {
        system::write_atomic(&system.lock_path(), &lock.to_toml())?;
    }
    if let Some((rev, channel)) = &flake_nixpkgs {
        say!(
            "Locking nixpkgs {} ({}) in flake.lock; this can take a while...",
            &rev[..rev.len().min(12)],
            channel.as_deref().unwrap_or("nixos-unstable")
        );
        nixpkgs::lock_flake(&system.dir, rev)
            .with_context(|| "locking nixpkgs in flake.lock (`nix flake lock` locks it later)")?;
        system.track(&[system.flake_lock_path()]);
        // flake.lock pins nixpkgs now; lnix.lock keeps the packages.
        if let Some(mut old) = old_lock.filter(|lock| lock.nixpkgs.is_some()) {
            old.nixpkgs = None;
            if old.is_empty() {
                std::fs::remove_file(system.lock_path())?;
            } else {
                system::write_atomic(&system.lock_path(), &old.to_toml())?;
            }
        }
    }
    write_schema(&system);

    say!("\nDone. Next:");
    say!("  - `lnix install <package>` to add packages (`lnix search <words>` finds them)");
    if write_flake {
        say!("  - `nix develop` or `lnix develop` to enter the shell, with `-c <command>` to run a command in it");
        say!("  - with direnv, an .envrc of `use flake` and `watch_file lightnix.toml`");
    } else {
        say!("  - `lnix develop` to enter the shell, `lnix develop -c <command>` to run a command in it");
        say!("  - with direnv, an .envrc of `use nix` and `watch_file lightnix.toml`");
    }
    if system.is_flake() && !write_flake {
        if shell_nix_exists {
            say!(
                "  - for `nix develop`, `devShells.<system>.default = import ./.lightnix {{ toml = ./lightnix.toml; lock = if builtins.pathExists ./lnix.lock then ./lnix.lock else null; inherit pkgs; }};` in flake.nix"
            );
        } else {
            say!("  - for `nix develop`, `devShells.<system>.default = import ./shell.nix {{ inherit pkgs; }};` in flake.nix");
        }
        say!("  - `git add lightnix.toml shell.nix .lightnix` (flakes only see tracked files)");
    } else if system.is_flake() {
        say!("  - commit flake.nix, flake.lock, lightnix.toml, shell.nix and .lightnix/ with the project");
    } else {
        say!("  - commit lightnix.toml, shell.nix, .lightnix/ and lnix.lock with the project");
    }
    Ok(())
}

/// `lnix init --user`: the user's home-manager configuration.
fn init_home(args: InitArgs) -> anyhow::Result<()> {
    let mut system = System::with_scope(Scope::Home, home_dir()?);
    system.nixpkgs_override = args.target.nixpkgs.clone();
    let dir = system.dir.clone();
    if dir.join(system::CONFIGURATION_NIX).is_file() || dir.join(light_nix::bundle::PROJECT_DIR_NAME).is_dir() {
        bail!("{} is not a home-manager configuration", dir.display());
    }
    let configuration = system.configuration_path();
    let home_nix = configuration.is_file().then(|| system::read(&configuration)).transpose()?;
    let import = format!("./{}", light_nix::bundle::DIR_NAME);
    let patch = home_nix.as_deref().map(|text| nix_imports::add_import(text, &import));
    // An existing home.nix says who it is for already.
    let names_user = home_nix.as_deref().is_some_and(|text| text.contains("stateVersion"));
    let config_exists = system.config_path().is_file();
    let directive = if config_exists {
        config::add_schema_directive(&system::read(&system.config_path())?, &system.schema_reference())
    } else {
        None
    };
    let lock = if system.is_flake() { None } else { system.read_lock()? };

    say!("lnix will set up your home-manager configuration in {}:", dir.display());
    if directive.is_some() {
        say!("  lightnix.toml   keep the existing file; add a #:schema line for editors");
    } else if config_exists {
        say!("  lightnix.toml   keep the existing file");
    } else {
        say!("  lightnix.toml   create it for your settings");
    }
    say!("  lightnix/       write the LightNix Nix library, and the option schema");
    say!("                  editors (taplo, tombi) use to check lightnix.toml");
    match &patch {
        None => say!("  home.nix        create it; it imports {import}"),
        Some(ImportPatch::Present) => say!("  home.nix        imports {import} already"),
        Some(ImportPatch::Patched(_)) => say!("  home.nix        add {import} to imports"),
        Some(ImportPatch::NoImports) => say!("  home.nix        no imports list found; you add {import} yourself"),
    }
    if system.is_flake() {
        say!("  lnix.lock       not used: {}", flake_nixpkgs(&system)?);
        say!("                  {}", flake_home_manager(&system)?);
    } else {
        match &lock {
            Some(lock) if lock.home_manager.is_some() => say!("  lnix.lock       keep the pinned nixpkgs and home-manager"),
            Some(_) => say!("  lnix.lock       keep the pinned nixpkgs; pin home-manager"),
            None => say!("  lnix.lock       pin nixpkgs and home-manager (downloads them once)"),
        }
    }
    if !confirm(args.yes)? {
        return Ok(());
    }

    // Everything that can fail slowly happens before any file is written.
    let nix = Nix::new(None, None);
    let lock = match lock {
        _ if system.is_flake() => None,
        Some(lock) if lock.home_manager.is_some() => Some(lock),
        lock => {
            let mut lock = match lock {
                Some(lock) => lock,
                None => Lock::new(pin_nixpkgs(args.target.nixpkgs.as_deref(), args.rev, args.channel)?),
            };
            let Some(pinned) = &lock.nixpkgs else {
                bail!("{} pins no nixpkgs", system.lock_path().display());
            };
            lock.home_manager = Some(pin_home_manager(&nix, pinned)?);
            Some(lock)
        }
    };
    let new_config = if config_exists {
        None
    } else {
        let user = if names_user {
            None
        } else {
            let username = std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).ok();
            let home = std::env::var("HOME").ok();
            let release = match &lock {
                Some(lock) => {
                    let pin = lock.home_manager.as_ref().expect("pinned above");
                    nixpkgs::home_manager_release(&nix, &nixpkgs::realise(&nix, pin)?)?
                }
                None => match system.home_manager()? {
                    Some(path) => nixpkgs::home_manager_release(&nix, &path)?,
                    None => nixpkgs::installed(&nix, system.nixpkgs()?.as_deref())?.release,
                },
            };
            username.zip(home).map(|(username, home)| (username, home, release))
        };
        let user = user.as_ref().map(|(username, home_directory, state_version)| system::HomeUser {
            username,
            home_directory,
            state_version,
        });
        Some(system::initial_home_config(user.as_ref()))
    };

    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    if let Some(text) = &new_config {
        system::write_atomic(&system.config_path(), text)?;
    } else if let Some(text) = &directive {
        system::write_atomic(&system.config_path(), text)?;
    }
    report_entries(&system.write_bundle()?);
    if let Some(lock) = &lock {
        system::write_atomic(&system.lock_path(), &lock.to_toml())?;
    }
    match &patch {
        None => system::write_atomic(&configuration, light_nix::bundle::HOME_NIX)?,
        Some(ImportPatch::Patched(text)) => system::write_atomic(&configuration, text)?,
        Some(_) => {}
    }
    write_schema(&system);

    say!("\nDone. Next:");
    if patch == Some(ImportPatch::NoImports) {
        say!("  - add `imports = [ {import} ];` to {}", configuration.display());
    }
    if system.is_flake() {
        say!("  - `homeConfigurations.\"<you>\"` in flake.nix needs `modules = [ ./home.nix ];`");
        say!("  - `git add lightnix.toml lightnix home.nix` (flakes only see tracked files)");
    } else if home_nix.is_some() {
        say!("  - `home-manager switch` would build it with the nixpkgs of NIX_PATH; use lnix instead");
    }
    say!("  - `lnix rebuild --user` to build and activate it");
    say!("  - `lnix install --user <package>` to install packages");
    Ok(())
}

/// The latest home-manager of the release branch of `nixpkgs`'s channel.
fn pin_home_manager(nix: &Nix, nixpkgs: &Pin) -> anyhow::Result<Pin> {
    let channel = match &nixpkgs.channel {
        Some(channel) => channel.clone(),
        // A revision without a channel: the channel of its release.
        None => nixpkgs::installed(nix, Some(&nixpkgs::realise(nix, nixpkgs)?))?.channel(),
    };
    let Some(branch) = lock::home_manager_branch(&channel) else {
        bail!("there is no home-manager branch for the nixpkgs channel `{channel}`");
    };
    say!("Downloading home-manager ({branch})...");
    Ok(nixpkgs::pin_home_manager(nix, &branch)?)
}

/// What a flake's nixpkgs is locked to, for `init`.
fn flake_nixpkgs(system: &System) -> anyhow::Result<String> {
    Ok(match system.read_flake_lock()? {
        Some(locked) => format!("nixpkgs is the flake's input, locked in flake.lock ({})", describe(&locked)),
        None => "nixpkgs is the flake's input (flake.lock does not exist yet)".to_owned(),
    })
}

/// What a flake's home-manager is locked to, for `init`.
fn flake_home_manager(system: &System) -> anyhow::Result<String> {
    let input = flake_lock::HOME_MANAGER;
    Ok(match system.read_flake_input(input) {
        Ok(Some(locked)) => format!("home-manager is the flake's `{input}` input ({})", describe(&locked)),
        Ok(None) => format!("home-manager is the flake's `{input}` input"),
        Err(error) => format!("home-manager is the flake's `{input}` input, but: {error}"),
    })
}

/// `nixos-unstable 0123456789ab`
fn describe(locked: &Locked) -> String {
    match &locked.reference {
        Some(reference) => format!("{reference} {}", locked.short()),
        None => locked.short(),
    }
}

pub(crate) fn pin_nixpkgs(
    nixpkgs: Option<&Path>,
    rev: Option<String>,
    channel: Option<String>,
) -> anyhow::Result<light_nix_core::lock::Pin> {
    let (rev, channel) = nixpkgs_revision(nixpkgs, rev, channel)?;
    say!(
        "Downloading nixpkgs {} ({}); this can take a while...",
        &rev[..rev.len().min(12)],
        channel.as_deref().unwrap_or("no channel")
    );
    Ok(nixpkgs::pin(&rev, channel)?)
}

/// The nixpkgs revision to pin, and its channel: `rev`, the latest of
/// `channel`, or the nixpkgs the system is built with today.
fn nixpkgs_revision(
    nixpkgs: Option<&Path>,
    rev: Option<String>,
    channel: Option<String>,
) -> anyhow::Result<(String, Option<String>)> {
    let nix = Nix::new(None, None);
    Ok(match (rev, channel) {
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
    })
}

/// How `lnix install` installs the packages, beyond their names.
#[derive(Args)]
pub struct InstallHow {
    /// An argument of the package's `.override`, e.g.
    /// `--with variant=mocha --with accents='["blue"]'` (one package only)
    #[arg(long = "with", value_name = "NAME=VALUE")]
    pub with: Vec<String>,
    /// Install the packages as they are, without the recipe that would set
    /// them up
    #[arg(long)]
    pub no_recipe: bool,
}

pub fn install(
    target: Target,
    packages: Vec<String>,
    how: InstallHow,
    rebuild: Rebuild,
    yes: bool,
) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, mut config) = system.read_config()?;
    announce_project(&system);
    // Packages are looked up with the Nix files of this lnix.
    refresh_bundle(&system)?;
    if packages.iter().any(|p| flakeref::is_flake(p)) {
        let (flakes, others): (Vec<&String>, Vec<&String>) = packages.iter().partition(|p| flakeref::is_flake(p));
        if !others.is_empty() {
            bail!(
                "install the flakes ({}) on their own, apart from packages of nixpkgs",
                flakes.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")
            );
        }
        return crate::flakes::install(&system, config, &packages, &how, rebuild, yes);
    }
    if !how.with.is_empty() && packages.len() != 1 {
        bail!("`--with` sets arguments of one package; install the others on their own");
    }
    let overrides: Vec<(String, toml_edit::Value)> = how
        .with
        .iter()
        .map(|arg| match arg.split_once('=') {
            Some((name, value)) if !name.trim().is_empty() => {
                Ok((name.trim().to_owned(), config::parse_value(value)))
            }
            _ => Err(anyhow::anyhow!("`--with {arg}`: write it as NAME=VALUE, e.g. `--with variant=mocha`")),
        })
        .collect::<anyhow::Result<_>>()?;
    // Packages installed already are changed in place.
    let custom = !overrides.is_empty() || how.no_recipe;
    let listed = config.packages()?;
    let mut names: Vec<String> = Vec::new();
    // Entries the new ones take the place of: `nodejs` for `nodejs@22`.
    let mut replaced: Vec<String> = Vec::new();
    for name in packages.iter().map(|p| p.strip_prefix("pkgs.").unwrap_or(p)) {
        if let Some(problem) = Spec::problem(name) {
            bail!("`{name}`: {problem}; write a package with a version as `nodejs@22` or `nodejs@20.15.1`");
        }
        if listed.iter().any(|p| p.name == name) {
            if custom {
                names.push(name.to_owned());
            } else {
                say!("{name} is installed already");
            }
            continue;
        }
        if let Some(other) = names.iter().find(|n| version::base(n) == version::base(name)) {
            bail!("`{other}` and `{name}` are the same package; install one of them");
        }
        for entry in listed.iter().filter(|p| version::base(&p.name) == version::base(name)) {
            replaced.push(entry.name.clone());
        }
        names.push(name.to_owned());
    }
    if names.is_empty() {
        return Ok(());
    }

    // A package at a version may be one this nixpkgs no longer has; what it
    // has of the name gives the description and the recipe.
    let bases: Vec<String> = names.iter().map(|n| version::base(n).to_owned()).collect();
    let mut infos = system.query(&bases)?;
    // As nix/lib/install.nix chooses: a recipe that enables a module which
    // installs a package of its own would drop the version.
    for (name, info) in names.iter().zip(infos.iter_mut()) {
        if how.no_recipe || name.contains('@') && info.recipe.as_ref().is_some_and(|r| !keeps_version(r)) {
            info.recipe = None;
        }
    }
    let plain = |info: &&PackageInfo| names.contains(&info.name);
    // Missing names get offers from the package index, if it can be had.
    let index = infos
        .iter()
        .filter(plain)
        .any(|i| i.status == PackageStatus::Missing && !i.name.contains('#'))
        .then(|| crate::search::load_index(&system).ok())
        .flatten();
    let packages = index.as_ref().map(|i| i.packages.as_slice());
    let problems: Vec<Diagnostic> = infos.iter().filter(plain).filter_map(|i| problem(i, packages)).collect();
    if !problems.is_empty() {
        return Err(refusal(problems, "nothing was installed"));
    }
    if let Some(info) = infos.first().filter(|_| !overrides.is_empty()) {
        let problems = override_problems(info, &overrides);
        if !problems.is_empty() {
            return Err(refusal(problems, "nothing was installed"));
        }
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

    for name in &replaced {
        config.remove_package(name)?;
    }
    for (name, info) in names.iter().zip(&infos) {
        if custom {
            config.put_package(name, how.no_recipe.then_some("plain"), &overrides)?;
        } else {
            config.add_package(name)?;
        }
        if info.unfree {
            config.add_unfree(&info.name)?;
        }
    }
    if let Some(user) = &new_user {
        config.set(&[LIGHTNIX, "primaryUser"], user.as_str().into())?;
    }
    // Versions are found (and their nixpkgs downloaded) before asking.
    let (lock, pinned) = pin_versions(&system, &config, None, None, Refresh::Stale)
        .map_err(|e| e.context(Afterword("nothing was installed".to_owned())))?;

    say!("Installing:");
    for (name, info) in names.iter().zip(&infos) {
        match pinned.iter().find(|p| &p.spec == name) {
            Some(pinned) => {
                let mut info = info.clone();
                info.name = name.clone();
                info.version = Some(format!("{} ({})", pinned.version, pinned.from));
                print_package(&info, user.as_deref(), !unfree.allows(version::base(name)));
            }
            None => print_package(info, user.as_deref(), !unfree.allows(name)),
        }
    }
    for (name, value) in &overrides {
        say!("      with {name} = {}", value.to_string().trim());
    }
    if how.no_recipe {
        say!("      without a recipe");
    }
    for name in &replaced {
        say!("  - {name} (replaced)");
    }
    if let Some(user) = &new_user {
        say!("Setting lightnix.primaryUser = \"{user}\" (used by the recipes above)");
    }

    // Services of the packages are offered, and enabled when asked for, in
    // the same rebuild. Without asking (`--yes`, no terminal) they are only
    // mentioned afterwards: a service may want settings first, or open ports.
    let mut suggestions: Vec<&String> = Vec::new();
    for option in infos.iter().filter_map(|i| i.recipe.as_ref()).flat_map(|r| &r.suggest) {
        if !suggestions.contains(&option) {
            suggestions.push(option);
        }
    }
    if system.scope == Scope::Nixos && asks(yes) {
        let mut enabled = Vec::new();
        for option in suggestions.iter().copied() {
            let Some(module) = option.strip_suffix(".enable") else { continue };
            let path: Vec<&str> = option.split('.').collect();
            // An explicit `false` is left alone.
            if config.get(&path).is_some_and(|item| item.as_bool().is_some()) {
                continue;
            }
            if ask(&format!("Also enable {module}?"))? {
                config.set(&path, true.into())?;
                enabled.push(option);
            }
        }
        suggestions.retain(|option| !enabled.contains(option));
        for option in &enabled {
            say!("  {option} = true");
        }
    }
    if !confirm(yes)? {
        return Ok(());
    }
    apply_with_lock(&system, &config, lock, &rebuild)?;

    if !suggestions.is_empty() {
        if system.scope == Scope::Home {
            say!("\nhome-manager modules for them, which also manage their configuration files:");
        } else {
            say!("\nRelated services and modules you may want:");
        }
        let user = if system.scope == Scope::Home { " --user" } else { "" };
        for option in suggestions {
            match option.strip_suffix(".enable") {
                Some(module) => say!("  {option}  (`lnix enable{user} {module}`)"),
                None => say!("  {option}  (`lnix set{user} {option} <value>`)"),
            }
        }
    }
    if system.scope == Scope::Project {
        say!("Shells entered from now on have them (`lnix develop`, `nix develop`)");
    }
    Ok(())
}

pub fn remove(target: Target, packages: Vec<String>, rebuild: Rebuild, yes: bool) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, mut config) = system.read_config()?;
    announce_project(&system);
    let listed = config.packages()?;
    let requested: Vec<&str> = packages.iter().map(|p| p.strip_prefix("pkgs.").unwrap_or(p)).collect();
    // `nodejs` removes `nodejs@22` too.
    let matching = |n: &str| -> Vec<String> {
        let exact: Vec<String> = listed.iter().filter(|p| p.name == n).map(|p| p.name.clone()).collect();
        if !exact.is_empty() || n.contains('@') {
            return exact;
        }
        listed
            .iter()
            .filter(|p| version::base(&p.name) == n)
            .map(|p| p.name.clone())
            .collect()
    };
    // A flake installed as a whole goes by its name or URL (`lnix remove
    // shojiwm`), and its input with it.
    let mut flakes: Vec<(Vec<String>, String)> = Vec::new();
    let mut missing: Vec<&str> = Vec::new();
    for name in requested.iter().copied().filter(|n| matching(n).is_empty()) {
        match crate::flakes::removal(&config, name)? {
            Some(removal) => flakes.push(removal),
            None => missing.push(name),
        }
    }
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
    let mut names: Vec<String> = Vec::new();
    let of_flakes = flakes.iter().flat_map(|(entries, _)| entries.iter().cloned());
    for name in requested.iter().flat_map(|n| matching(n)).chain(of_flakes) {
        if !names.contains(&name) {
            names.push(name);
        }
    }

    say!("Removing:");
    for name in &names {
        say!("  - {name}");
    }
    let inputs = config.inputs()?;
    for (_, input) in &flakes {
        if let Some(input) = inputs.iter().find(|i| &i.name == input) {
            say!("  - the input {} ({})", input.name, input.url);
        }
    }
    if !confirm(yes)? {
        return Ok(());
    }
    for name in &names {
        config.remove_package(name)?;
        if !config.packages()?.iter().any(|p| version::base(&p.name) == version::base(name)) {
            config.remove_unfree(version::base(name))?;
        }
    }
    let mut modules = false;
    for (_, name) in &flakes {
        modules |= inputs.iter().any(|i| &i.name == name && !i.modules.is_empty());
        config.unset(&[LIGHTNIX, "inputs", name.as_str()]);
    }
    if !flakes.is_empty() && config.inputs()?.is_empty() {
        config.unset(&[LIGHTNIX, "inputs"]);
    }
    apply(&system, &config, &rebuild)?;
    if modules {
        write_schema(&system);
    }
    Ok(())
}

/// What `lnix set` does with the value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SetMode {
    /// Set the option to it.
    Replace,
    /// Add it to the list option.
    Add,
    /// Remove it from the list option.
    Remove,
}

/// `lnix set`. Unless `force`, the option must be in the option schema and
/// the value valid for it, written as its type says: `26.05` is a string
/// for a string option.
pub fn set(
    target: Target,
    option: &str,
    text: &str,
    mode: SetMode,
    force: bool,
    rebuild: Rebuild,
) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, mut config) = system.read_config()?;
    announce_project(&system);
    let path = config::parse_path(option)?;
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    let schema = if force { None } else { crate::options::load_schema(&system) };
    let checked =
        |element: bool| crate::options::checked_value(schema.as_ref(), &path, text, element);
    let shown = crate::options::show_path(&path);
    match mode {
        SetMode::Replace => {
            let value = checked(false).map_err(|p| refusal(vec![p], "nothing was changed"))?;
            say!("{shown} = {}", value.to_string().trim());
            config.set(&path, value)?;
        }
        SetMode::Add => {
            let value = checked(true).map_err(|p| refusal(vec![p], "nothing was changed"))?;
            let shown_value = value.to_string().trim().to_owned();
            if !config.add_to_list(&path, value)? {
                say!("{shown} has {shown_value} already");
                return Ok(());
            }
            say!("{shown} += {shown_value}");
        }
        SetMode::Remove => {
            // A value that is not valid for the option may still be in the
            // list, to be removed.
            let value = checked(true).unwrap_or_else(|_| config::parse_value(text));
            let shown_value = value.to_string().trim().to_owned();
            if !config.remove_from_list(&path, &value)? {
                bail!(
                    "`{shown}` of lightnix.toml does not have {shown_value} (values set elsewhere, \
                     such as in configuration.nix, are changed there)"
                );
            }
            say!("{shown} -= {shown_value}");
        }
    }
    apply(&system, &config, &rebuild)
}

pub fn unset(target: Target, option: &str, rebuild: Rebuild) -> anyhow::Result<()> {
    let system = target.system()?;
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
    let system = target.system()?;
    if !system.is_initialized() {
        return Err(SystemError::NotInitialized(system.dir).into());
    }
    announce_project(&system);
    refresh_bundle(&system)?;
    let action = action.into();
    system.supports(action)?;
    sync_versions(&system)?;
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
        (Action::Switch, Scope::Home) => say!("Building and activating it with home-manager:"),
        (_, Scope::Home) => say!("Building it:"),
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
    let system = target.system()?;
    announce_project(&system);
    if system.is_flake() {
        if channel.is_some() {
            bail!("a flake follows the branch its `nixpkgs` input names; change the input's URL in flake.nix");
        }
        return update_flake(&system, &rebuild, yes);
    }
    let (_, config) = system.read_config()?;
    let Some(lock) = system.read_lock()? else {
        return Err(SystemError::NotInitialized(system.dir).into());
    };
    let Some(pinned) = &lock.nixpkgs else {
        bail!("{} pins no nixpkgs", system.lock_path().display());
    };
    let Some(channel) = channel.or_else(|| pinned.channel.clone()) else {
        bail!("lnix.lock does not name a channel to follow; pass --channel");
    };
    let nix = Nix::new(None, None);
    let rev = nixpkgs::channel_rev(&nix, &channel)?;
    let nixpkgs_current = rev == pinned.rev && Some(&channel) == pinned.channel.as_ref();
    // home-manager follows the release branch of the channel.
    let home_manager = match &lock.home_manager {
        Some(current) if system.scope == Scope::Home => {
            let Some(branch) = lock::home_manager_branch(&channel) else {
                bail!("there is no home-manager branch for the nixpkgs channel `{channel}`");
            };
            say!("Checking home-manager ({branch})...");
            let latest = nixpkgs::pin_home_manager(&nix, &branch)?;
            Some((current, latest, branch))
        }
        _ => None,
    };
    let home_manager_current = home_manager.as_ref().is_none_or(|(current, latest, _)| current.rev == latest.rev);
    if nixpkgs_current && home_manager_current {
        say!("nixpkgs is up to date ({channel} {})", pinned.short_rev());
        if let Some((current, _, branch)) = &home_manager {
            say!("home-manager is up to date ({branch} {})", current.short_rev());
        }
        // Packages at versions may have newer ones within their series.
        let (file, changed) = pin_versions(&system, &config, None, None, Refresh::All)?;
        // (or inputs of lightnix.inputs, which pin_versions locks again)
        let Some(file) = file else {
            if !version_specs(&config)?.is_empty() {
                say!("The packages pinned at versions are up to date");
            }
            return Ok(());
        };
        report_pinned(&changed);
        if !confirm(yes)? {
            return Ok(());
        }
        refresh_bundle(&system)?;
        return apply_files(&system, &[file], &rebuild, "lnix.lock");
    }
    if !nixpkgs_current {
        say!("nixpkgs: {} -> {} ({channel})", pinned.short_rev(), &rev[..12]);
    }
    if let Some((current, latest, branch)) = &home_manager
        && !home_manager_current
    {
        say!("home-manager: {} -> {} ({branch})", current.short_rev(), latest.short_rev());
    }
    if !confirm(yes)? {
        return Ok(());
    }
    let mut updated = lock.clone();
    if !nixpkgs_current {
        say!("Downloading nixpkgs; this can take a while...");
        updated.nixpkgs = Some(nixpkgs::pin(&rev, Some(channel))?);
    }
    if let Some((_, latest, _)) = home_manager {
        updated.home_manager = Some(latest);
    }
    let tree = match &updated.nixpkgs {
        Some(pin) => Some(nixpkgs::realise(&nix, pin)?),
        None => None,
    };
    let (file, changed) = pin_versions(&system, &config, Some(updated.clone()), tree, Refresh::All)?;
    report_pinned(&changed);
    let file = file.unwrap_or_else(|| (system.lock_path(), updated.to_toml()));
    refresh_bundle(&system)?;
    apply_files(&system, &[file], &rebuild, "lnix.lock")?;
    write_schema(&system);
    Ok(())
}

/// `lnix update` of a flake: its `nixpkgs` input (and `home-manager`), with
/// `nix flake update`, and the packages pinned at versions in lnix.lock.
/// flake.lock is put back until the update is confirmed and built, so that
/// a failed build leaves it as it was.
fn update_flake(system: &System, rebuild: &Rebuild, yes: bool) -> anyhow::Result<()> {
    let (_, config) = system.read_config()?;
    let path = system.flake_lock_path();
    let original = std::fs::read_to_string(&path).ok();
    let mut inputs = vec![flake_lock::NIXPKGS];
    if system.scope == Scope::Home && system.read_flake_input(flake_lock::HOME_MANAGER).is_ok_and(|i| i.is_some()) {
        inputs.push(flake_lock::HOME_MANAGER);
    }
    let before: Vec<Option<Locked>> = inputs
        .iter()
        .map(|input| system.read_flake_input(input))
        .collect::<Result<_, _>>()?;

    let shown: Vec<String> = inputs.iter().map(|input| format!("`{input}`")).collect();
    say!("Updating the {} input(s) of the flake...", shown.join(" and "));
    let mut command = Command::new("nix");
    command
        .args(["--extra-experimental-features", "nix-command flakes", "flake", "update"])
        .args(&inputs)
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
        bail!("`nix flake update {}` failed", inputs.join(" "));
    }
    let Some(updated) = updated else {
        bail!("`nix flake update` did not write {}", path.display());
    };
    let mut changed = false;
    let mut lines = Vec::new();
    for (input, before) in inputs.iter().zip(&before) {
        let after =
            flake_lock::input(&updated, input).with_context(|| format!("reading the updated {}", path.display()))?;
        if before.as_ref().is_some_and(|b| b.same_contents(&after)) {
            lines.push(format!("{input} is up to date ({})", describe(&after)));
        } else {
            changed = true;
            let from = before.as_ref().map_or_else(|| "unlocked".to_owned(), describe);
            lines.push(format!("{input}: {from} -> {}", describe(&after)));
        }
    }
    for line in &lines {
        say!("{line}");
    }
    // Packages at versions, looked for again in the updated nixpkgs, and the
    // flakes of `lnix input`, locked again.
    let mut files = Vec::new();
    let versioned = !version_specs(&config)?.is_empty();
    if versioned || !config.inputs()?.is_empty() {
        let tree = if versioned {
            let locked =
                flake_lock::nixpkgs(&updated).with_context(|| format!("reading the updated {}", path.display()))?;
            Some(nixpkgs::realise_locked(&Nix::new(None, None), &locked)?)
        } else {
            None
        };
        let (file, pinned) = pin_versions(system, &config, None, tree, Refresh::All)?;
        if versioned && pinned.is_empty() {
            say!("The packages pinned at versions are up to date");
        }
        report_pinned(&pinned);
        files.extend(file);
    }
    if changed {
        files.insert(0, (path, updated));
    }
    if files.is_empty() {
        return Ok(());
    }
    if !confirm(yes)? {
        return Ok(());
    }
    let label = match files.len() {
        2 => "flake.lock and lnix.lock",
        _ if changed => "flake.lock",
        _ => "lnix.lock",
    };
    refresh_bundle(system)?;
    apply_files(system, &files, rebuild, label)?;
    if changed {
        write_schema(system);
    }
    Ok(())
}

/// `lnix develop`: the project's development shell, or `command` run in it.
pub fn develop(target: Target, ignore_environment: bool, command: Vec<String>) -> anyhow::Result<()> {
    let system = target.system()?;
    if system.scope != Scope::Project && target.dir.is_none() && !target.system {
        let cwd = std::env::current_dir()?;
        bail!(
            "no project in {} or above it; `lnix init --project` sets one up",
            cwd.display()
        );
    }
    if system.scope == Scope::Project && system.is_initialized() {
        refresh_bundle(&system)?;
        sync_versions(&system)?;
        // Problems in lightnix.toml come as diagnostics rather than as
        // nix-shell's trace.
        let evaluation = system.evaluate()?;
        render::report(&evaluation.warnings);
    }
    let mut shell = system.develop(ignore_environment, &command)?;
    let program = shell.get_program().to_string_lossy().into_owned();
    let status = shell.status().with_context(|| format!("failed to run {program}"))?;
    if !status.success() {
        // The shell's own exit status, as if it had been run directly.
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// `lnix schema write`
pub fn schema(target: Target) -> anyhow::Result<()> {
    let system = target.system()?;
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
pub(crate) fn write_schema(system: &System) {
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

/// Writes lightnix.toml (and lnix.lock, for the packages of it pinned at a
/// version) and rebuilds, restoring the files if the build fails.
pub(crate) fn apply(system: &System, config: &Config, rebuild: &Rebuild) -> anyhow::Result<()> {
    let (lock, _) = pin_versions(system, config, None, None, Refresh::Stale)?;
    apply_with_lock(system, config, lock, rebuild)
}

/// [`apply`] with lnix.lock as [`pin_versions`] gave it.
pub(crate) fn apply_with_lock(
    system: &System,
    config: &Config,
    lock: Option<NewFile>,
    rebuild: &Rebuild,
) -> anyhow::Result<()> {
    refresh_bundle(system)?;
    let mut files = vec![(system.config_path(), config.to_string())];
    let label = if lock.is_some() { "lightnix.toml and lnix.lock" } else { "lightnix.toml" };
    files.extend(lock);
    apply_files(system, &files, rebuild, label)
}

/// A file to write, and what to write to it.
pub(crate) type NewFile = (PathBuf, String);

/// The packages of lightnix.toml pinned at a version (`nodejs@22`).
fn version_specs(config: &Config) -> anyhow::Result<Vec<String>> {
    Ok(config
        .packages()?
        .into_iter()
        .map(|p| p.name)
        .filter(|name| name.contains('@'))
        .collect())
}

/// Pins the packages of `config` at their versions in `lock` (lnix.lock as
/// it is when `None`), looking them up in `nixpkgs` (the configuration's when
/// `None`). Returns lnix.lock to write, unless it stays as it is, and the
/// packages whose pins changed.
pub(crate) fn pin_versions(
    system: &System,
    config: &Config,
    lock: Option<Lock>,
    nixpkgs: Option<PathBuf>,
    refresh: Refresh,
) -> anyhow::Result<(Option<NewFile>, Vec<Pinned>)> {
    let specs = version_specs(config)?;
    let inputs = config.inputs()?;
    let path = system.lock_path();
    let written = std::fs::read_to_string(&path).ok();
    let mut lock = match lock.map_or_else(|| system.read_lock(), |lock| Ok(Some(lock)))? {
        Some(lock) => lock,
        None if specs.is_empty() && inputs.is_empty() => return Ok((None, Vec::new())),
        None => Lock::empty(),
    };
    if !specs.is_empty() {
        // The library has the Nix file that finds versions.
        refresh_bundle(system)?;
    }
    let nixpkgs = match nixpkgs {
        Some(path) => Some(path),
        None if specs.is_empty() => None,
        None => system.nixpkgs()?,
    };
    let entry = system.versions_entry();
    let progress = |message: &str| say!("{message}");
    let specs: Vec<&str> = specs.iter().map(String::as_str).collect();
    let pinned = Pinner::new(&entry, nixpkgs, &progress).pin(&mut lock, &specs, refresh)?;
    lock_inputs(&mut lock, &inputs, matches!(refresh, Refresh::All))?;
    let text = lock.to_toml();
    if written.as_deref() == Some(text.as_str()) || (written.is_none() && lock.is_empty()) {
        return Ok((None, pinned));
    }
    Ok((Some((path, text)), pinned))
}

/// Locks the flakes of `lightnix.inputs` that lnix.lock does not have at
/// their URL, all of them again with `update`, and forgets those that are
/// gone.
fn lock_inputs(lock: &mut Lock, inputs: &[InputEntry], update: bool) -> anyhow::Result<()> {
    lock.inputs.retain(|name, _| inputs.iter().any(|i| &i.name == name));
    for input in inputs {
        let before = lock.inputs.get(&input.name).filter(|pin| pin.url == input.url);
        if before.is_some() && !update {
            continue;
        }
        say!("Locking the input {} ({})...", input.name, input.url);
        let locked = light_nix::inputs::lock(&input.url, update)
            .with_context(|| format!("locking the input `{}` ({})", input.name, input.url))?;
        let short = |pin: &lock::InputPin| pin.rev.as_deref().map_or("?", |r| &r[..r.len().min(12)]).to_owned();
        match before {
            Some(before) if before.locked == locked.pin.locked => say!("{} is up to date ({})", input.name, short(before)),
            Some(before) => say!("{}: {} -> {}", input.name, short(before), short(&locked.pin)),
            None => say!("Locked {} at {}", input.name, short(&locked.pin)),
        }
        lock.inputs.insert(input.name.clone(), locked.pin);
    }
    Ok(())
}

/// Pins the packages of lightnix.toml at their versions where lnix.lock
/// lacks them, writing it (`lnix rebuild`, `lnix develop`).
fn sync_versions(system: &System) -> anyhow::Result<()> {
    let (_, config) = system.read_config()?;
    let (lock, pinned) = pin_versions(system, &config, None, None, Refresh::Stale)?;
    report_pinned(&pinned);
    if let Some((path, text)) = lock {
        let new = !path.exists();
        system::write_atomic(&path, &text)?;
        if new {
            system.track(&[path]);
        }
    }
    Ok(())
}

fn report_pinned(pinned: &[Pinned]) {
    for p in pinned {
        match &p.before {
            Some(before) => say!("{}: {before} -> {} ({})", p.spec, p.version, p.from),
            None => say!("Pinned {} at {} ({})", p.spec, p.version, p.from),
        }
    }
}

/// Writes `files` and rebuilds, restoring them if that fails.
fn apply_files(system: &System, files: &[(PathBuf, String)], rebuild: &Rebuild, file: &str) -> anyhow::Result<()> {
    apply_files_with(system, files, rebuild, file, None)
}

/// Writes `files` (and records them in the history), rebuilding as `rebuild`
/// says; for commands that write other files than lightnix.toml.
pub(crate) fn write_files(system: &System, files: &[(PathBuf, String)], rebuild: &Rebuild, label: &str) -> anyhow::Result<()> {
    refresh_bundle(system)?;
    apply_files(system, files, rebuild, label)
}

/// `lnix rollback`: writes the files of history entry `id` and rebuilds.
pub(crate) fn apply_restored(system: &System, files: &[(PathBuf, String)], rebuild: &Rebuild, id: u32) -> anyhow::Result<()> {
    refresh_bundle(system)?;
    apply_files_with(system, files, rebuild, "the configuration", Some(id))
}

/// [`apply_files`], recording the change in the history of the configuration
/// once it is built (`rollback_to`: the entry a rollback goes back to).
fn apply_files_with(
    system: &System,
    files: &[(PathBuf, String)],
    rebuild: &Rebuild,
    file: &str,
    rollback_to: Option<u32>,
) -> anyhow::Result<()> {
    let action = rebuild.action();
    if let Some(action) = action {
        system.supports(action)?;
        announce(system, action);
    }
    crate::history::before_change(system);
    match system.apply(files, action) {
        Ok(evaluation) => {
            crate::history::after_change(system, rollback_to);
            if let (Some(evaluation), Some(action)) = (evaluation, action) {
                finish(system, &evaluation, action);
            }
            Ok(())
        }
        Err(ApplyError::Rebuild { error, restored: true }) => {
            let were = if files.len() > 1 { "were" } else { "was" };
            Err(anyhow::Error::new(error).context(Afterword(format!("{file} {were} restored; nothing was changed"))))
        }
        Err(ApplyError::Rebuild { error, restored: false }) => {
            let it = if files.len() > 1 { "they keep" } else { "it keeps" };
            Err(anyhow::Error::new(error).context(Afterword(format!(
                "{file} could not be restored; {it} the change that failed"
            ))))
        }
        Err(ApplyError::Write(error)) => Err(error.into()),
    }
}

/// Keeps lightnix/ in step with this lnix.
pub(crate) fn refresh_bundle(system: &System) -> anyhow::Result<()> {
    let written = system.write_bundle()?;
    if !written.changed.is_empty() {
        say!(
            "Updated the LightNix library in {}/ ({} file(s))",
            system.scope.bundle_dir_name(),
            written.changed.len()
        );
    }
    report_entries(&written);
    if written.tracked {
        say!("Added its new files to git (`git add -N`): the flake only sees tracked files");
    }
    Ok(())
}

/// Says that AGENTS.md / CLAUDE.md next to lightnix.toml were written.
pub(crate) fn report_entries(written: &light_nix::system::BundleWritten) {
    if written.entries.is_empty() {
        return;
    }
    let names: Vec<String> = written
        .entries
        .iter()
        .filter_map(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    say!(
        "Wrote the guide for AI agents in {} (lnix keeps its block up to date; the rest is yours)",
        names.join(" and ")
    );
}

pub(crate) fn refusal(problems: Vec<Diagnostic>, afterword: &str) -> anyhow::Error {
    let mut report = Report::new();
    for problem in problems {
        report.push(problem);
    }
    anyhow::Error::new(report).context(Afterword(afterword.to_owned()))
}

/// What keeps a package from being installed; `index` is the package index,
/// for offers in place of names that are not in nixpkgs.
pub(crate) fn problem(info: &PackageInfo, index: Option<&[Package]>) -> Option<Diagnostic> {
    let name = &info.name;
    match info.status {
        PackageStatus::Missing if name.contains('#') => {
            let input = name.split('#').next().unwrap_or_default();
            let diagnostic = Diagnostic::error(format!("`{name}` is not a package of the input `{input}`"));
            let close = suggest::closest(name, info.siblings.iter().map(String::as_str), 3);
            Some(if close.is_empty() {
                diagnostic.with_help(format!("`lnix input list` shows the inputs; `lnix input add {input} <url>` adds one"))
            } else {
                diagnostic.with_help(format!("did you mean {}?", alternatives(&close)))
            })
        }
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

/// What is wrong with the `.override` arguments of `lnix install --with`.
fn override_problems(info: &PackageInfo, overrides: &[(String, toml_edit::Value)]) -> Vec<Diagnostic> {
    let name = &info.name;
    if info.overrides.is_empty() {
        return vec![Diagnostic::error(format!("`{name}` takes no arguments to override"))];
    }
    let mut problems = Vec::new();
    if let Some(recipe) = info.recipe.as_ref().filter(|r| !keeps_version(r)) {
        problems.push(
            Diagnostic::error(format!(
                "the recipe `{}` installs `{name}` through a module, with a package of its own",
                recipe.name
            ))
            .with_help("add `--no-recipe` to install the package with these arguments yourself"),
        );
    }
    for (arg, _) in overrides {
        if info.overrides.contains(arg) {
            continue;
        }
        let diagnostic = Diagnostic::error(format!("`{name}` has no argument `{arg}` to override"));
        let close = suggest::closest(arg, info.overrides.iter().map(String::as_str), 3);
        problems.push(if close.is_empty() {
            diagnostic.with_note(format!("it takes {}", quoted(&info.overrides.iter().map(String::as_str).collect::<Vec<_>>())))
        } else {
            diagnostic.with_help(format!("did you mean {}?", alternatives(&close)))
        });
    }
    problems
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
    if let Some(recipe) = info.recipe.as_ref().filter(|r| applies(r)) {
        print_recipe(recipe, version::base(&info.name), user);
    }
    if info.unfree && newly_unfree {
        say!("      unfree license: it will be allowed in lightnix.allowUnfree");
    }
}

fn print_recipe(recipe: &RecipeInfo, package: &str, user: Option<&str>) {
    match &recipe.description {
        Some(description) => say!("      recipe `{}`: {description}", recipe.name),
        None => say!("      recipe `{}`", recipe.name),
    }
    let mut settings = Vec::new();
    flatten(&recipe.set, String::new(), &mut settings);
    for (path, value) in settings {
        let path = path.replace("${user}", user.unwrap_or("<user>"));
        let value = value.replace("${package}", package).replace("${user}", user.unwrap_or("<user>"));
        say!("        {path} = {value}");
    }
    match &recipe.install {
        serde_json::Value::String(target) if !is_default_install(&recipe.install) => {
            say!("        installed into {target}");
        }
        _ => {}
    }
}

/// Whether installing with `recipe` does more than install the package where
/// packages go anyway (recipes that only suggest settings).
pub(crate) fn applies(recipe: &RecipeInfo) -> bool {
    recipe.description.is_some()
        || recipe.set.as_object().is_some_and(|set| !set.is_empty())
        || !is_default_install(&recipe.install)
}

/// Whether `recipe` installs the very package it is given (`nix/lib/recipes.nix`).
fn keeps_version(recipe: &RecipeInfo) -> bool {
    recipe.install != serde_json::Value::Bool(false) || recipe.set.to_string().contains("${package}")
}

/// Whether `install` of a recipe is where packages without one go.
pub(crate) fn is_default_install(install: &serde_json::Value) -> bool {
    matches!(install.as_str(), Some("environment.systemPackages" | "home.packages"))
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
pub(crate) fn sudo_user() -> Option<String> {
    std::env::var("SUDO_USER").ok().filter(|u| !u.is_empty() && u != "root")
}

/// [`confirm`], for other modules.
pub(crate) fn confirm_change(yes: bool) -> anyhow::Result<bool> {
    confirm(yes)
}

fn confirm(yes: bool) -> anyhow::Result<bool> {
    if !asks(yes) {
        return Ok(true);
    }
    let proceed = ask("Proceed?")?;
    if !proceed {
        say!("Nothing was changed.");
    }
    Ok(proceed)
}

/// Whether lnix asks questions: not with `--yes`, nor without a terminal.
pub(crate) fn asks(yes: bool) -> bool {
    !yes && std::io::stdin().is_terminal()
}

/// A yes/no question, yes by default.
pub(crate) fn ask(question: &str) -> anyhow::Result<bool> {
    eprint!("{question} [Y/n] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "" | "y" | "yes"))
}
