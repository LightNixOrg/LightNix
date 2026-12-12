//! A directory managed by lnix: a NixOS configuration (`/etc/nixos`)
//!
//!   configuration.nix   hand-written; imports ./lightnix
//!   lightnix.toml       settings, edited by people and by lnix
//!   lnix.lock           pinned nixpkgs (not with flakes)
//!   lightnix/           the Nix library, rewritten by lnix
//!
//! or a home-manager configuration (`~/.config/home-manager`)
//!
//!   home.nix            hand-written; imports ./lightnix
//!   lightnix.toml       settings
//!   lnix.lock           pinned nixpkgs and home-manager (not with flakes)
//!   lightnix/           the Nix library, rewritten by lnix
//!
//! or a project with a development shell
//!
//!   lightnix.toml       packages and environment of the shell
//!   flake.nix           devShells for `nix develop`; calls ./.lightnix
//!   flake.lock          pinned nixpkgs
//!   shell.nix           for nix-shell and direnv; calls ./.lightnix
//!   lnix.lock           packages at versions (and nixpkgs without a flake)
//!   .lightnix/          the Nix library, rewritten by lnix
//!
//! With a flake.nix, nixpkgs is the `nixpkgs` input locked in flake.lock,
//! and home-manager its `home-manager` input.

use std::cell::OnceCell;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use light_nix_core::config::{Config, ConfigError};
use light_nix_core::diagnostic::{self, Diagnostic, Report};
use light_nix_core::explain::{self, Problem, explain};
use light_nix_core::flake_lock::{self, FlakeLockError, Locked};
use light_nix_core::lock::{self, Lock, LockError};
use light_nix_core::nix_imports::{self, ImportPatch};
use light_nix_core::nix_log::Log;
use light_nix_core::schema::json_schema::{self, JsonSchemaOptions};
use light_nix_core::schema::lookup::OptionSchema;
use light_nix_core::schema::model::Schema;
use light_nix_core::suggest;
use serde::{Deserialize, Serialize};

use crate::bundle;
use crate::nix::{Arg, Nix, NixError, nix_path_expr, nix_string};
use crate::nixpkgs;
use crate::schema::{Extraction, Extractor};

pub const CONFIG_FILE: &str = "lightnix.toml";
pub const CONFIGURATION_NIX: &str = "configuration.nix";
pub const HOME_NIX: &str = "home.nix";

/// Where home-manager keeps a user's configuration: `~/.config/home-manager`.
pub fn home_manager_dir() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("home-manager"))
}

#[derive(Debug, thiserror::Error)]
pub enum SystemError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: permission denied (run lnix with sudo)", .0.display())]
    PermissionDenied(PathBuf),
    #[error("{}: {source}", path.display())]
    Config { path: PathBuf, source: ConfigError },
    /// Problems in the configuration, located in its files.
    #[error("{0}")]
    Diagnosed(Report),
    #[error("{}: {source}", path.display())]
    Lock { path: PathBuf, source: LockError },
    #[error("{}: {source}", path.display())]
    FlakeLock { path: PathBuf, source: FlakeLockError },
    #[error(
        "{} is not set up for lnix; run `lnix init` first (`lnix init --project` for a development shell, \
         `lnix init --user` for your home-manager configuration)",
        .0.display()
    )]
    NotInitialized(PathBuf),
    #[error("{} is not a project; `lnix init --project` sets up a development shell", .0.display())]
    NotAProject(PathBuf),
    #[error(transparent)]
    Nix(#[from] NixError),
    #[error("`{command}` failed")]
    Rebuild { command: String },
    #[error("{0}")]
    Unsupported(String),
    #[error("{} has no homeConfigurations.{names}", .flake.display())]
    NoHomeConfiguration { flake: PathBuf, names: String },
}

impl SystemError {
    pub(crate) fn io(path: &Path, source: io::Error) -> Self {
        if source.kind() == io::ErrorKind::PermissionDenied {
            SystemError::PermissionDenied(path.to_owned())
        } else {
            SystemError::Io {
                path: path.to_owned(),
                source,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Switch,
    Boot,
    Test,
    Build,
    DryBuild,
    /// Only evaluate the configuration; needs neither root nor nixos-rebuild.
    Check,
}

impl Action {
    fn nixos_rebuild_arg(self) -> &'static str {
        match self {
            Action::Switch => "switch",
            Action::Boot => "boot",
            Action::Test => "test",
            Action::Build => "build",
            Action::DryBuild | Action::Check => "dry-build",
        }
    }
}

/// A configuration that evaluated.
#[derive(Debug)]
pub struct Evaluation {
    /// The system derivation.
    pub drv_path: String,
    /// Warnings of the evaluation (`warnings` of NixOS and the like).
    pub warnings: Report,
}

/// The outcome of [`System::write_schema`].
#[derive(Debug)]
pub struct SchemaWritten {
    pub path: PathBuf,
    pub options: usize,
    /// Why the options of configuration.nix's imports are missing; the
    /// schema then allows undeclared keys.
    pub without_configuration: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// A NixOS configuration.
    Nixos,
    /// A user's home-manager configuration.
    Home,
    /// The development shell of a project.
    Project,
}

impl Scope {
    /// The scope of a directory: projects have their library in `.lightnix`,
    /// home-manager configurations a home.nix (or the library for it).
    pub fn of(dir: &Path) -> Scope {
        if dir.join(bundle::PROJECT_DIR_NAME).is_dir() {
            Scope::Project
        } else if dir.join(bundle::DIR_NAME).join("home").is_dir()
            || (dir.join(HOME_NIX).is_file() && !dir.join(CONFIGURATION_NIX).is_file())
        {
            Scope::Home
        } else {
            Scope::Nixos
        }
    }

    /// The scope argument of `nix/cli/*.nix`.
    fn name(self) -> &'static str {
        match self {
            Scope::Nixos => "nixos",
            Scope::Home => "home",
            Scope::Project => "project",
        }
    }

    pub fn bundle_dir_name(self) -> &'static str {
        match self {
            Scope::Nixos | Scope::Home => bundle::DIR_NAME,
            Scope::Project => bundle::PROJECT_DIR_NAME,
        }
    }

    fn bundle_files(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Scope::Nixos => bundle::FILES,
            Scope::Home => bundle::HOME_FILES,
            Scope::Project => bundle::PROJECT_FILES,
        }
    }

    /// The files of the library with what agents read in it.
    fn bundle_contents(self) -> Vec<(String, std::borrow::Cow<'static, str>)> {
        use std::borrow::Cow;
        let mut files: Vec<(String, Cow<'static, str>)> = self
            .bundle_files()
            .iter()
            .map(|(path, text)| ((*path).to_owned(), Cow::Borrowed(*text)))
            .collect();
        files.push((bundle::AGENTS_FILE.to_owned(), Cow::Borrowed(bundle::AGENTS)));
        if let Some(commands) = bundle::commands() {
            files.push((bundle::COMMANDS_FILE.to_owned(), Cow::Owned(commands)));
        }
        // A project's own repository is not burdened with the source.
        if self != Scope::Project {
            files.extend(
                bundle::SOURCE
                    .iter()
                    .map(|(path, text)| (format!("{}/{path}", bundle::SOURCE_DIR), Cow::Borrowed(*text))),
            );
        }
        files
    }

    /// The block of AGENTS.md next to lightnix.toml. A project's AGENTS.md
    /// is about the project, not about how its shell is made.
    fn agents_entry(self) -> Option<&'static str> {
        match self {
            Scope::Nixos => Some(bundle::ENTRY_NIXOS),
            Scope::Home => Some(bundle::ENTRY_HOME),
            Scope::Project => None,
        }
    }

    /// The hand-written Nix file that imports the library.
    pub fn configuration_file(self) -> Option<&'static str> {
        match self {
            Scope::Nixos => Some(CONFIGURATION_NIX),
            Scope::Home => Some(HOME_NIX),
            Scope::Project => None,
        }
    }
}

#[derive(Debug)]
pub struct System {
    pub dir: PathBuf,
    pub scope: Scope,
    /// nixpkgs to use instead of the pinned one.
    pub nixpkgs_override: Option<PathBuf>,
    /// The name of the flake's home configuration, once found.
    home_configuration: OnceCell<String>,
}

/// What `lnix install` needs to know about a package (`nix/cli/packages.nix`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageInfo {
    pub name: String,
    pub status: PackageStatus,
    #[serde(default)]
    pub siblings: Vec<String>,
    #[serde(default)]
    pub children: Vec<String>,
    pub pname: Option<String>,
    pub version: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub unfree: bool,
    #[serde(default)]
    pub broken: bool,
    #[serde(default)]
    pub insecure: bool,
    #[serde(default = "yes")]
    pub available: bool,
    pub homepage: Option<String>,
    pub license: Option<String>,
    pub main_program: Option<String>,
    /// The arguments `.override` takes (`lnix install --with`).
    #[serde(default)]
    pub overrides: Vec<String>,
    pub recipe: Option<RecipeInfo>,
}

/// What `lnix install <url>` needs to know about a flake
/// (`nix/cli/flake.nix`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlakeInfo {
    /// Its packages for this system (none when there are very many).
    pub packages: Vec<String>,
    /// Whether it has the package asked for (`default` for the flake).
    pub has_package: bool,
    pub version: Option<String>,
    /// The description of that package.
    pub description: Option<String>,
    /// Where the options of the modules to import are, at most 3 deep.
    #[serde(default)]
    pub declared: Vec<String>,
    /// Its modules for the scope.
    pub modules: Vec<String>,
    /// The modules to import.
    pub imports: Vec<String>,
    /// Its own recipe (lightnix.recipes.toml), or the one worked out.
    pub recipe: Option<RecipeInfo>,
    #[serde(default)]
    pub overlays: Vec<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageStatus {
    Package,
    /// A package set such as `python3Packages`.
    Set,
    Missing,
    /// Evaluating it throws, e.g. a removed package.
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecipeInfo {
    pub name: String,
    /// For a flake: "flake" (its lightnix.recipes.toml) or "auto" (worked
    /// out by lnix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub description: Option<String>,
    /// Option the package goes to, or `false`.
    pub install: serde_json::Value,
    pub set: serde_json::Value,
    pub suggest: Vec<String>,
    pub unfree: Vec<String>,
    pub needs_user: bool,
}

impl System {
    /// The directory `dir`, of the scope its files say.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Self::with_scope(Scope::of(&dir), dir)
    }

    /// The directory `dir`, to be set up for `scope`.
    pub fn with_scope(scope: Scope, dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            scope,
            nixpkgs_override: None,
            home_configuration: OnceCell::new(),
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join(CONFIG_FILE)
    }

    pub fn lock_path(&self) -> PathBuf {
        self.dir.join(lock::FILE_NAME)
    }

    /// configuration.nix, or home.nix of a home-manager configuration.
    pub fn configuration_path(&self) -> PathBuf {
        self.dir.join(self.scope.configuration_file().unwrap_or(CONFIGURATION_NIX))
    }

    pub fn bundle_dir(&self) -> PathBuf {
        self.dir.join(self.scope.bundle_dir_name())
    }

    /// The project's shell.nix.
    pub fn shell_nix_path(&self) -> PathBuf {
        self.dir.join("shell.nix")
    }

    pub fn flake_path(&self) -> PathBuf {
        self.dir.join("flake.nix")
    }

    pub fn is_flake(&self) -> bool {
        self.flake_path().is_file()
    }

    pub fn flake_lock_path(&self) -> PathBuf {
        self.dir.join(flake_lock::FILE_NAME)
    }

    /// The `#:schema` directive's path of the schema.
    pub fn schema_reference(&self) -> String {
        bundle::schema_reference(self.scope.bundle_dir_name())
    }

    pub fn is_initialized(&self) -> bool {
        self.config_path().is_file() && bundle::is_written(&self.bundle_dir())
    }

    fn ensure_initialized(&self) -> Result<(), SystemError> {
        if self.is_initialized() {
            Ok(())
        } else {
            Err(SystemError::NotInitialized(self.dir.clone()))
        }
    }

    /// The text of `lightnix.toml` and the parsed document.
    pub fn read_config(&self) -> Result<(String, Config), SystemError> {
        self.ensure_initialized()?;
        let path = self.config_path();
        let text = read(&path)?;
        match Config::parse(&text) {
            Ok(config) => Ok((text, config)),
            Err(ConfigError::Parse(error)) => {
                Err(SystemError::Diagnosed(diagnostic::toml_syntax(&path, &text, &error)))
            }
            Err(source) => Err(SystemError::Config { path, source }),
        }
    }

    pub fn read_lock(&self) -> Result<Option<Lock>, SystemError> {
        let path = self.lock_path();
        if !path.exists() {
            return Ok(None);
        }
        Lock::parse(&read(&path)?)
            .map(Some)
            .map_err(|source| SystemError::Lock { path, source })
    }

    /// The `nixpkgs` input of the flake, or `None` when it is not locked yet.
    pub fn read_flake_lock(&self) -> Result<Option<Locked>, SystemError> {
        let path = self.flake_lock_path();
        if !path.exists() {
            return Ok(None);
        }
        flake_lock::nixpkgs(&read(&path)?)
            .map(Some)
            .map_err(|source| SystemError::FlakeLock { path, source })
    }

    /// The input `name` of the flake, or `None` when it is not locked yet.
    pub fn read_flake_input(&self, name: &str) -> Result<Option<Locked>, SystemError> {
        let path = self.flake_lock_path();
        if !path.exists() {
            return Ok(None);
        }
        flake_lock::input(&read(&path)?, name)
            .map(Some)
            .map_err(|source| SystemError::FlakeLock { path, source })
    }

    /// The nixpkgs to evaluate with: the override, the revision pinned in
    /// flake.lock or lnix.lock (fetched if needed), or `None` for
    /// `<nixpkgs>`.
    pub fn nixpkgs(&self) -> Result<Option<PathBuf>, SystemError> {
        if let Some(path) = &self.nixpkgs_override {
            return Ok(Some(path.clone()));
        }
        if self.is_flake() {
            return match self.read_flake_lock()? {
                Some(locked) => Ok(Some(nixpkgs::realise_locked(&Nix::new(None, None), &locked)?)),
                None => Ok(None),
            };
        }
        match self.read_lock()?.and_then(|lock| lock.nixpkgs) {
            Some(pin) => Ok(Some(nixpkgs::realise(&Nix::new(None, None), &pin)?)),
            None => Ok(None),
        }
    }

    /// The home-manager to evaluate with: the revision pinned in flake.lock
    /// or lnix.lock (fetched if needed), or `None` for `<home-manager>`.
    pub fn home_manager(&self) -> Result<Option<PathBuf>, SystemError> {
        let nix = Nix::new(None, None);
        if self.is_flake() {
            return match self.read_flake_input(flake_lock::HOME_MANAGER)? {
                Some(locked) => Ok(Some(nixpkgs::realise_locked(&nix, &locked)?)),
                None => Ok(None),
            };
        }
        match self.read_lock()?.and_then(|lock| lock.home_manager) {
            Some(pin) => Ok(Some(nixpkgs::realise(&nix, &pin)?)),
            None => Ok(None),
        }
    }

    pub fn schema_path(&self) -> PathBuf {
        self.bundle_dir().join(bundle::SCHEMA_FILE)
    }

    /// Writes the JSON Schema of lightnix.toml for editors: the options of
    /// the pinned nixpkgs and of configuration.nix's imports. Options
    /// declared elsewhere are unknown to it, so when configuration.nix
    /// cannot be included the schema allows undeclared keys.
    pub fn write_schema(&self) -> Result<SchemaWritten, SystemError> {
        self.ensure_initialized()?;
        let (extraction, without_configuration) = match self.scope {
            Scope::Nixos | Scope::Home => self.extract_configured()?,
            Scope::Project => {
                let extractor = Extractor {
                    nixpkgs: self.nixpkgs()?,
                    ..Extractor::default()
                };
                (extractor.extract_project()?, None)
            }
        };

        let options = JsonSchemaOptions {
            strict: without_configuration.is_none(),
            ..JsonSchemaOptions::default()
        };
        let mut json = json_schema::generate(&Schema::from_raw(&extraction.document), &options);
        if let serde_json::Value::Object(map) = &mut json {
            let after = match self.scope {
                Scope::Nixos => ", e.g. after adding modules to configuration.nix",
                Scope::Home => ", e.g. after adding modules to home.nix",
                Scope::Project => "",
            };
            map.insert(
                "$comment".into(),
                format!(
                    "Written by lnix {}; `lnix schema write` writes it again{after}.",
                    env!("CARGO_PKG_VERSION")
                )
                .into(),
            );
        }
        let path = self.schema_path();
        write_atomic(&path, &serde_json::to_string(&json).map_err(NixError::from)?)?;
        // Large and generated: no need to commit it with the configuration.
        let ignore = self.bundle_dir().join(".gitignore");
        if !ignore.exists() {
            write_atomic(&ignore, &format!("{}\n", bundle::SCHEMA_FILE))?;
        }
        Ok(SchemaWritten {
            path,
            options: extraction.document.options.len(),
            without_configuration,
        })
    }

    /// The NixOS (or home-manager) options of the pinned sources and, if it
    /// can be had, of the imports of configuration.nix (or home.nix), with
    /// the reason when they are missing.
    fn extract_configured(&self) -> Result<(Extraction, Option<String>), SystemError> {
        let configuration = self.configuration_path();
        let file = configuration.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let import = format!("./{}", bundle::DIR_NAME);
        let imports_library = nix_imports::add_import(&read(&configuration)?, &import) == ImportPatch::Present;
        // A flake's configuration has the modules flake.nix adds too.
        let (flake, evaluated) = match self.flake_configuration() {
            Ok(Some((dir, name))) if imports_library => {
                let what = match self.scope {
                    Scope::Home => format!("homeConfigurations.{}", nix_string(&name)),
                    _ => format!("nixosConfigurations.{}", nix_string(&name)),
                };
                (Some((dir, name)), format!("{what} of flake.nix"))
            }
            _ => (None, file.clone()),
        };
        let mut extractor = Extractor {
            nixpkgs: self.nixpkgs()?,
            configuration: (imports_library && flake.is_none()).then_some(configuration),
            flake,
            home_manager: match self.scope {
                Scope::Home => self.home_manager()?,
                _ => None,
            },
            ..Extractor::default()
        };
        let extract = |extractor: &Extractor| match self.scope {
            Scope::Home => extractor.extract_home(),
            _ => extractor.extract_nixos(),
        };
        let mut without_configuration = (!imports_library).then(|| format!("{file} does not import {import}"));
        let extraction = match extract(&extractor) {
            Ok(extraction) => extraction,
            Err(error) if extractor.configuration.is_some() || extractor.flake.is_some() => {
                without_configuration = Some(format!("evaluating {evaluated} failed: {error}"));
                extractor.configuration = None;
                extractor.flake = None;
                extract(&extractor)?
            }
            Err(error) => return Err(error.into()),
        };
        Ok((extraction, without_configuration))
    }

    /// Writes the Nix library, returning the files that changed. A flake
    /// sees only the files git knows, so new files of a flake in a git
    /// repository are added to its index as intended (`git add -N`), as Nix
    /// would ask for.
    ///
    /// The library comes with what AI agents read: its AGENTS.md and
    /// COMMANDS.md, the source of lnix (NixOS and home-manager), and a block
    /// in AGENTS.md and CLAUDE.md next to lightnix.toml, where agents look.
    /// Those two are made (or get the block) only along with the library's
    /// AGENTS.md, so that once removed they stay removed; a block there is
    /// kept up to date.
    pub fn write_bundle(&self) -> Result<BundleWritten, SystemError> {
        let dir = self.bundle_dir();
        let files = self.scope.bundle_contents();
        let docs_are_new = !dir.join(bundle::AGENTS_FILE).exists();
        let mut new: Vec<PathBuf> = files
            .iter()
            .map(|(path, _)| dir.join(path))
            .filter(|path| !path.exists())
            .collect();
        let changed = bundle::write(&dir, &files).map_err(|e| SystemError::io(&dir, e))?;
        if self.scope != Scope::Project {
            let source = dir.join(bundle::SOURCE_DIR);
            let keep: std::collections::HashSet<&str> = bundle::SOURCE.iter().map(|(path, _)| *path).collect();
            bundle::prune(&source, &keep).map_err(|e| SystemError::io(&source, e))?;
        }

        let mut entries = Vec::new();
        if let Some(block) = self.scope.agents_entry() {
            for (name, block) in [(bundle::ENTRY_FILE, block), (bundle::CLAUDE_FILE, bundle::CLAUDE_ENTRY)] {
                let path = self.dir.join(name);
                let old = std::fs::read_to_string(&path).ok();
                if let Some(text) = bundle::entry_text(old.as_deref(), block, docs_are_new) {
                    write_atomic(&path, &text)?;
                    if old.is_none() {
                        new.push(path.clone());
                    }
                    entries.push(path);
                }
            }
        }
        let tracked = self.track(&new);
        Ok(BundleWritten { changed, entries, tracked })
    }

    /// Adds new files of a flake in a git repository to the git index as
    /// intended (`git add -N`), so that the flake sees them; returns whether
    /// it did.
    pub fn track(&self, new: &[PathBuf]) -> bool {
        self.is_flake()
            && !new.is_empty()
            && Command::new("git")
                .arg("-C")
                .arg(&self.dir)
                .args(["add", "--intent-to-add", "--"])
                .args(new)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
    }

    /// `nix/cli/versions.nix` of the library, for pinning packages at
    /// versions ([`crate::versions`]).
    pub fn versions_entry(&self) -> PathBuf {
        self.bundle_dir().join("cli/versions.nix")
    }

    /// What lnix knows about packages. Without `lnix init`, with the
    /// library of this lnix and without the recipes of lightnix.toml.
    pub fn query(&self, names: &[String]) -> Result<Vec<PackageInfo>, SystemError> {
        let nix = Nix::new(self.nixpkgs()?, None);
        let scratch;
        let (bundle, config) = if self.is_initialized() {
            (self.bundle_dir(), self.config_path())
        } else {
            scratch = crate::nix::materialize(self.scope.bundle_files()).map_err(NixError::from)?;
            let config = scratch.path().join(CONFIG_FILE);
            std::fs::write(&config, "").map_err(NixError::from)?;
            (scratch.path().to_owned(), config)
        };
        let entry = bundle.join("cli/packages.nix");
        let names = serde_json::to_string(names).expect("strings serialize");
        let lock = self.lock_path();
        let mut args = vec![
            ("scope", Arg::Str(self.scope.name())),
            ("toml", Arg::Path(&config)),
            ("names", Arg::Str(&names)),
        ];
        if lock.is_file() {
            args.push(("lock", Arg::Path(&lock)));
        }
        let output = nix.eval_with_options(&entry, &args, &self.input_args(true))?;
        Ok(serde_json::from_slice(&output).map_err(NixError::from)?)
    }

    /// What `lnix install <url>` needs to know about the flake at the locked
    /// reference `locked`, to install it as the input `name`: the flake
    /// itself, or its `package` (`nix/cli/flake.nix`).
    pub fn inspect_flake(&self, locked: &str, name: &str, package: Option<&str>) -> Result<FlakeInfo, SystemError> {
        let nix = Nix::new(self.nixpkgs()?, None);
        let home_manager = match self.scope {
            Scope::Home => self.home_manager()?,
            _ => None,
        };
        let entry = self.bundle_dir().join("cli/flake.nix");
        let config = self.config_path();
        let mut args = vec![
            ("scope", Arg::Str(self.scope.name())),
            ("toml", Arg::Path(&config)),
            ("locked", Arg::Str(locked)),
            ("name", Arg::Str(name)),
            ("package", Arg::Str(package.unwrap_or(""))),
        ];
        if let Some(path) = &home_manager {
            args.push(("homeManager", Arg::Path(path)));
        }
        let options = ["--option", "extra-experimental-features", "nix-command flakes", "--read-write-mode"];
        let output = nix.eval_with_options(&entry, &args, &options)?;
        Ok(serde_json::from_slice(&output).map_err(NixError::from)?)
    }

    /// Evaluates the configuration without building it; errors come back
    /// as diagnostics.
    pub fn evaluate(&self) -> Result<Evaluation, SystemError> {
        let nixpkgs = self.nixpkgs()?;
        self.evaluate_with(nixpkgs.as_deref())
    }

    fn evaluate_with(&self, nixpkgs: Option<&Path>) -> Result<Evaluation, SystemError> {
        // Syntax errors are found here, with their position, rather than by
        // `builtins.fromTOML`.
        let (text, _) = self.read_config()?;
        let mut command = if self.scope == Scope::Project {
            let mut command = Command::new("nix-instantiate");
            let shell = self.shell_expr(nixpkgs);
            command.args(self.input_args(true));
            command.args(["--eval", "--expr", &format!("({shell}).drvPath")]);
            command
        } else if self.scope == Scope::Home && self.is_flake() {
            let mut command = Command::new("nix");
            command
                .args(["--extra-experimental-features", "nix-command flakes", "eval", "--raw"])
                .arg(format!("{}.activationPackage.drvPath", self.home_flake_attr()?));
            command
        } else if self.scope == Scope::Home {
            let mut command = Command::new("nix-instantiate");
            let home = self.home_expr(nixpkgs)?;
            command.args(self.input_args(true));
            command.args(["--eval", "--expr", &format!("({home}).activationPackage.drvPath")]);
            command
        } else if self.is_flake() {
            let mut command = Command::new("nix");
            command
                .args(["--extra-experimental-features", "nix-command flakes", "eval", "--raw"])
                .arg(format!(
                    "{}#nixosConfigurations.{}.config.system.build.toplevel.drvPath",
                    absolute(&self.dir).display(),
                    nix_string(&hostname()),
                ));
            command
        } else {
            let mut command = Command::new("nix-instantiate");
            let nixos = match nixpkgs {
                Some(path) => nix_path_expr(&path.join("nixos")),
                None => "<nixpkgs/nixos>".to_owned(),
            };
            command.args(self.input_args(true));
            command.args(["--eval", "--expr", &format!("(import ({nixos}) {{ }}).system.drvPath")]);
            command.args(self.nix_path_args(nixpkgs));
            command
        };
        command.args(["--log-format", "internal-json"]);
        let output = command.output().map_err(NixError::spawn(&command))?;
        let log = Log::parse(&String::from_utf8_lossy(&output.stderr));
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Ok(Evaluation {
                drv_path: stdout.trim().trim_matches('"').to_owned(),
                warnings: self.explain(&log, &[], &text),
            });
        }
        // Nix stops at the first error; look for the others too.
        let problems = self.check(nixpkgs).unwrap_or_default();
        let mut report = self.explain(&log, &problems, &text);
        if !report.has_errors() {
            let mut diagnostic = Diagnostic::error(format!("`{}` failed", shell_words(&command)));
            if !log.other.is_empty() {
                diagnostic = diagnostic.with_note(log.other.join("\n"));
            }
            report.push(diagnostic);
        }
        Err(SystemError::Diagnosed(report))
    }

    /// Every problem in lightnix.toml that `nix/cli/check.nix` finds. A
    /// flake's configuration is taken from flake.nix, with the modules and
    /// arguments it adds.
    pub fn check(&self, nixpkgs: Option<&Path>) -> Result<Vec<Problem>, SystemError> {
        let nix = Nix::new(nixpkgs.map(Path::to_owned), None);
        let (configuration, toml) = (self.configuration_path(), self.config_path());
        let home_manager = match self.scope {
            Scope::Home => self.home_manager()?,
            _ => None,
        };
        let flake = self.flake_configuration()?;
        let mut args = vec![("scope", Arg::Str(self.scope.name())), ("toml", Arg::Path(&toml))];
        if let Some((dir, name)) = &flake {
            args.push(("flake", Arg::Path(dir)));
            args.push(("attr", Arg::Str(name)));
        } else if self.scope != Scope::Project {
            args.push(("configuration", Arg::Path(&configuration)));
        }
        if let Some(path) = &home_manager {
            args.push(("homeManager", Arg::Path(path)));
        }
        let output = nix.eval_with(&self.bundle_dir().join("cli/check.nix"), &args)?;
        Ok(serde_json::from_slice(&output).map_err(NixError::from)?)
    }

    /// The option schema written by [`Self::write_schema`], if there is one.
    pub fn read_schema(&self) -> Result<Option<OptionSchema>, SystemError> {
        let path = self.schema_path();
        if !path.is_file() {
            return Ok(None);
        }
        Ok(Some(OptionSchema::parse(&read(&path)?).map_err(NixError::from)?))
    }

    /// The value of the option at `path` in the evaluated configuration, or
    /// `None` if there is nothing at that path. Packages, functions and
    /// values that fail to evaluate are tagged objects (`{"_lnix":
    /// "package", "name": ...}`), as in the schema; deep values are cut off
    /// (`{"_lnix": "more"}`).
    pub fn option_value(&self, path: &[&str]) -> Result<Option<serde_json::Value>, SystemError> {
        let config = self.config_expr()?;
        let path = serde_json::to_string(path).expect("strings serialize");
        let expr = format!(
            r#"
let
  config = {config};
  get = builtins.foldl' (
    found: key:
    if found ? value && builtins.isAttrs found.value && found.value ? ${{key}} then
      {{ value = found.value.${{key}}; }}
    else
      {{ }}
  ) {{ value = config; }};
  show =
    depth: v:
    let
      r = builtins.tryEval v;
      x = r.value;
      isPackage = (builtins.tryEval (x.type or null == "derivation")).value;
      name = builtins.tryEval (x.name or "?");
    in
    if !r.success then
      {{ _lnix = "error"; }}
    else if builtins.isFunction x then
      {{ _lnix = "function"; }}
    else if builtins.isPath x then
      toString x
    else if builtins.isAttrs x && isPackage then
      {{ _lnix = "package"; name = if name.success then name.value else "?"; }}
    else if (builtins.isAttrs x || builtins.isList x) && depth >= 4 then
      {{ _lnix = "more"; }}
    else if builtins.isAttrs x then
      builtins.mapAttrs (_: show (depth + 1)) x
    else if builtins.isList x then
      map (show (depth + 1)) x
    else
      x;
  found = get (builtins.fromJSON {path});
in
if found ? value then {{ value = show 0 found.value; }} else {{ }}
"#,
            path = nix_string(&path),
        );
        let mut result = self.eval_config(&expr)?;
        Ok(result.get_mut("value").map(serde_json::Value::take))
    }

    /// The values of the options at `paths`, to compare configurations
    /// (`lnix migrate`): packages are `{ "_drv": <out path> }`, values that
    /// fail to evaluate `{ "_lnix": "error" }`, options without a value
    /// `{ "_lnix": "unset" }`.
    pub fn fingerprint(&self, paths: &[Vec<String>]) -> Result<Vec<serde_json::Value>, SystemError> {
        let config = self.config_expr()?;
        let paths = serde_json::to_string(paths).expect("strings serialize");
        let expr = format!(
            "let\n  config = {config};\n{FINGERPRINT}\nin\nmap fingerprint (builtins.fromJSON {paths})",
            paths = nix_string(&paths),
        );
        let result = self.eval_config(&expr)?;
        Ok(serde_json::from_value(result).map_err(NixError::from)?)
    }

    /// The options that the NixOS modules `modules` (the locked reference
    /// of a flake, and the name of its module) define, read from the
    /// definitions they make (through `mkIf`, `mkMerge` and `imports`, down
    /// to the options), then `extra`, with their [`Self::fingerprint`]s.
    pub fn defined_fingerprint(
        &self,
        modules: &[(String, String)],
        extra: &[Vec<String>],
    ) -> Result<(Vec<Vec<String>>, Vec<serde_json::Value>), SystemError> {
        let evaluated = self.evaluated_expr()?;
        let modules: Vec<serde_json::Value> = modules
            .iter()
            .map(|(locked, module)| serde_json::json!({ "locked": locked, "module": module }))
            .collect();
        let modules = serde_json::to_string(&modules).expect("strings serialize");
        let extra = serde_json::to_string(extra).expect("strings serialize");
        let expr = format!(
            r#"let
  evaluated = {evaluated};
  inherit (evaluated) config options;
{FINGERPRINT}
  lib = evaluated._module.args.pkgs.lib;
  modules = map (m: (builtins.getFlake m.locked).nixosModules.${{m.module}}) (builtins.fromJSON {modules});
  args = evaluated._module.args // (evaluated._module.specialArgs or {{ }}) // {{ inherit config options lib; }};
  isOption = x: builtins.isAttrs x && (x._type or null) == "option";
  structure = [ "imports" "options" "config" "_file" "key" "disabledModules" "meta" "freeformType" "_class" ];
  call =
    f:
    f (
      builtins.mapAttrs (n: _: args.${{n}}) (
        lib.filterAttrs (n: hasDefault: args ? ${{n}} || !hasDefault) (builtins.functionArgs f)
      )
    );
  load =
    m:
    if builtins.isPath m || builtins.isString m then
      load (import m)
    else if builtins.isFunction m then
      call m
    else
      m;
  definedBy =
    m:
    let
      r = load m;
    in
    builtins.concatMap definedBy (r.imports or [ ])
    ++ walk [ ] options (
      if r ? config then
        r.config
      else if r ? options then
        {{ }}
      else
        removeAttrs r structure
    );
  # A definition without mkIf, mkMerge, ...: the sets it is made of.
  unwrap =
    v:
    let
      t = if builtins.isAttrs v then v._type or null else null;
    in
    if t == "if" || t == "override" || t == "order" then
      unwrap v.content
    else if t == "merge" then
      builtins.concatMap unwrap v.contents
    else if builtins.isAttrs v && t == null then
      [ v ]
    else
      [ ];
  # Of an attribute set of submodules (systemd.services), only the entries
  # the module defines: the others can differ by the order of definitions.
  entries =
    prefix: opts: v:
    let
      sets = unwrap v;
    in
    if builtins.elem (opts.type.name or "") [ "attrsOf" "lazyAttrsOf" ] && sets != [ ] then
      builtins.concatMap (s: map (n: prefix ++ [ n ]) (builtins.attrNames s)) sets
    else
      [ prefix ];
  walk =
    prefix: opts: v:
    let
      t = if builtins.isAttrs v then v._type or null else null;
    in
    if isOption opts then
      entries prefix opts v
    else if t == "if" || t == "override" || t == "order" then
      walk prefix opts v.content
    else if t == "merge" then
      builtins.concatMap (walk prefix opts) v.contents
    else if builtins.isAttrs v && builtins.isAttrs opts then
      builtins.concatMap (
        n: if opts ? ${{n}} then walk (prefix ++ [ n ]) opts.${{n}} v.${{n}} else [ (prefix ++ [ n ]) ]
      ) (builtins.attrNames v)
    else
      [ prefix ];
  # Assertions hold when the system evaluates; their messages and warnings
  # need not evaluate at all.
  checks = [ [ "assertions" ] [ "warnings" ] ];
  paths = lib.subtractLists checks (
    lib.unique (builtins.concatMap definedBy modules ++ builtins.fromJSON {extra})
  );
in
{{
  inherit paths;
  values = map fingerprint paths;
}}"#,
            modules = nix_string(&modules),
            extra = nix_string(&extra),
        );
        #[derive(Deserialize)]
        struct Defined {
            paths: Vec<Vec<String>>,
            values: Vec<serde_json::Value>,
        }
        let result: Defined = serde_json::from_value(self.eval_config(&expr)?).map_err(NixError::from)?;
        Ok((result.paths, result.values))
    }

    /// Evaluates `expr`, which uses [`System::config_expr`], to JSON.
    fn eval_config(&self, expr: &str) -> Result<serde_json::Value, SystemError> {
        let nixpkgs = self.nixpkgs()?;
        let mut command = crate::nix::instantiate();
        command.args(self.input_args(true));
        command.args(["--eval", "--strict", "--json", "--expr", expr]);
        if self.scope == Scope::Nixos && !self.is_flake() {
            command.args(self.nix_path_args(nixpkgs.as_deref()));
        }
        let output = command.output().map_err(NixError::spawn(&command))?;
        if !output.status.success() {
            return Err(NixError::Eval(crate::nix::last_error_line(&output.stderr)).into());
        }
        Ok(serde_json::from_slice(&output.stdout).map_err(NixError::from)?)
    }

    /// A Nix expression for the `config` of the configuration.
    fn config_expr(&self) -> Result<String, SystemError> {
        Ok(format!("{}.config", self.evaluated_expr()?))
    }

    /// A Nix expression for the evaluated configuration, with `config` and
    /// `options`.
    fn evaluated_expr(&self) -> Result<String, SystemError> {
        self.ensure_initialized()?;
        let nixpkgs = self.nixpkgs()?;
        let flake = |dir: &Path| format!("(builtins.getFlake {})", nix_string(&absolute(dir).to_string_lossy()));
        let config = match (self.scope, self.flake_configuration()?) {
            (Scope::Nixos, Some((dir, host))) => {
                format!("{}.nixosConfigurations.{}", flake(&dir), nix_string(&host))
            }
            (Scope::Home, Some((dir, name))) => {
                format!("{}.homeConfigurations.{}", flake(&dir), nix_string(&name))
            }
            (Scope::Home, None) => format!("({})", self.home_expr(nixpkgs.as_deref())?),
            (Scope::Project, _) => {
                let path = |path: &Path| format!("({})", nix_path_expr(&absolute(path)));
                let lock = self.lock_path();
                format!(
                    "(import {} {{ files = [ {} ]; nixpkgs = {}; lock = {}; }})",
                    path(&self.bundle_dir().join("project/eval.nix")),
                    path(&self.config_path()),
                    nixpkgs.as_deref().map_or_else(|| "null".to_owned(), path),
                    if lock.is_file() { path(&lock) } else { "null".to_owned() },
                )
            }
            (Scope::Nixos, None) => "(import <nixpkgs/nixos> { })".to_owned(),
        };
        Ok(config)
    }

    /// A Nix expression for the project's development shell.
    fn shell_expr(&self, nixpkgs: Option<&Path>) -> String {
        let path = |path: &Path| format!("({})", nix_path_expr(&absolute(path)));
        let nixpkgs = nixpkgs.map_or_else(|| "null".to_owned(), path);
        let lock = self.lock_path();
        let lock = if lock.is_file() { path(&lock) } else { "null".to_owned() };
        format!(
            "import {} {{ toml = {}; nixpkgs = {nixpkgs}; lock = {lock}; }}",
            path(&self.bundle_dir()),
            path(&self.config_path()),
        )
    }

    /// A Nix expression for the home-manager configuration (home-manager's
    /// evaluation of it, with `activationPackage`).
    fn home_expr(&self, nixpkgs: Option<&Path>) -> Result<String, SystemError> {
        let path = |path: &Path| format!("({})", nix_path_expr(&absolute(path)));
        let nixpkgs = nixpkgs.map_or_else(|| "null".to_owned(), path);
        let home_manager = self.home_manager()?.map_or_else(|| "null".to_owned(), |p| path(&p));
        Ok(format!(
            "import {} {{ configuration = {}; nixpkgs = {nixpkgs}; homeManager = {home_manager}; }}",
            path(&self.bundle_dir().join("home/eval.nix")),
            path(&self.configuration_path()),
        ))
    }

    /// The flake's home configuration: `homeConfigurations."<user>@<host>"`
    /// or `homeConfigurations."<user>"`, the ones home-manager looks for.
    fn home_flake_attr(&self) -> Result<String, SystemError> {
        let name = self.home_configuration_name()?;
        Ok(format!(
            "{}#homeConfigurations.{}",
            absolute(&self.dir).display(),
            nix_string(&name)
        ))
    }

    /// The flake and the name of its configuration this directory is about:
    /// `nixosConfigurations.<host>` or `homeConfigurations.<name>`; `None`
    /// unless it is a flake of NixOS or home-manager.
    pub fn flake_configuration(&self) -> Result<Option<(PathBuf, String)>, SystemError> {
        if !self.is_flake() {
            return Ok(None);
        }
        let name = match self.scope {
            Scope::Nixos => hostname(),
            Scope::Home => self.home_configuration_name()?,
            Scope::Project => return Ok(None),
        };
        Ok(Some((absolute(&self.dir), name)))
    }

    /// The name of the flake's home configuration (see [`Self::home_flake_attr`]).
    fn home_configuration_name(&self) -> Result<String, SystemError> {
        let flake = absolute(&self.dir);
        if let Some(name) = self.home_configuration.get() {
            return Ok(name.clone());
        }
        let user = std::env::var("USER").unwrap_or_default();
        let candidates = [format!("{user}@{}", hostname()), user];
        let candidates_json = serde_json::to_string(&candidates).expect("strings serialize");
        let mut command = Command::new("nix");
        command
            .args(["--extra-experimental-features", "nix-command flakes", "eval", "--json"])
            .arg(format!("{}#homeConfigurations", flake.display()))
            .arg("--apply")
            .arg(format!(
                "configurations: builtins.filter (name: configurations ? ${{name}}) (builtins.fromJSON {})",
                nix_string(&candidates_json)
            ));
        let output = command.output().map_err(NixError::spawn(&command))?;
        if !output.status.success() {
            return Err(NixError::Eval(crate::nix::last_error_line(&output.stderr)).into());
        }
        let found: Vec<String> = serde_json::from_slice(&output.stdout).map_err(NixError::from)?;
        let Some(name) = found.into_iter().next() else {
            let names: Vec<String> = candidates.iter().map(|c| nix_string(c)).collect();
            return Err(SystemError::NoHomeConfiguration {
                flake: self.dir.join("flake.nix"),
                names: names.join(" or homeConfigurations."),
            });
        };
        let _ = self.home_configuration.set(name.clone());
        Ok(name)
    }

    /// The command that enters the project's development shell, running
    /// `command` (a program and its arguments) in it if given: `nix develop`
    /// when the project's flake has a default devShell, so that it is the
    /// shell `nix develop` gives, otherwise nix-shell with lightnix.toml's.
    pub fn develop(&self, ignore_environment: bool, command: &[String]) -> Result<Command, SystemError> {
        if self.scope != Scope::Project {
            return Err(SystemError::NotAProject(self.dir.clone()));
        }
        self.ensure_initialized()?;
        if self.is_flake() && self.has_dev_shell() {
            let mut develop = Command::new("nix");
            develop
                .args(["--extra-experimental-features", "nix-command flakes", "develop"])
                .arg(absolute(&self.dir));
            if let Some(nixpkgs) = &self.nixpkgs_override {
                develop.arg("--override-input").arg("nixpkgs").arg(absolute(nixpkgs));
            }
            if ignore_environment {
                develop.arg("--ignore-environment");
            }
            if !command.is_empty() {
                develop.arg("--command").args(command);
            }
            return Ok(develop);
        }
        let nixpkgs = self.nixpkgs()?;
        let mut shell = Command::new("nix-shell");
        shell.args(self.input_args(false));
        shell.arg("--expr").arg(self.shell_expr(nixpkgs.as_deref()));
        if ignore_environment {
            shell.arg("--pure");
        }
        if !command.is_empty() {
            shell.args(["--run", &shell_line(command)]);
        }
        Ok(shell)
    }

    /// Whether the project's flake has `devShells.<this system>.default`.
    fn has_dev_shell(&self) -> bool {
        Command::new("nix")
            .args(["--extra-experimental-features", "nix-command flakes", "eval", "--json"])
            .arg(format!("{}#devShells", absolute(&self.dir).display()))
            .arg("--apply")
            .arg(format!("shells: (shells.{} or {{ }}) ? default", nix_string(&nix_system())))
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == b"true")
    }

    fn explain(&self, log: &Log, problems: &[Problem], text: &str) -> Report {
        let toml_path = absolute(&self.config_path());
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        let similar_packages = |name: &str| -> Vec<String> {
            let Ok(infos) = self.query(&[name.to_owned()]) else {
                return Vec::new();
            };
            let siblings = infos.first().map(|info| info.siblings.as_slice()).unwrap_or_default();
            suggest::closest(name, siblings.iter().map(String::as_str), 3)
                .into_iter()
                .map(str::to_owned)
                .collect()
        };
        explain(
            log,
            problems,
            &explain::Context {
                toml_path: &toml_path,
                toml_text: text,
                read: &read,
                similar_packages: &similar_packages,
                options: match self.scope {
                    Scope::Nixos => explain::Options::Nixos,
                    Scope::Home => explain::Options::HomeManager,
                    Scope::Project => explain::Options::Shell,
                },
            },
        )
    }

    /// `-I` options that make NixOS evaluate this configuration with
    /// `nixpkgs`.
    fn nix_path_args(&self, nixpkgs: Option<&Path>) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(nixpkgs) = nixpkgs {
            args.push("-I".to_owned());
            args.push(format!("nixpkgs={}", absolute(nixpkgs).display()));
        }
        args.push("-I".to_owned());
        args.push(format!("nixos-config={}", absolute(&self.configuration_path()).display()));
        args
    }

    /// Evaluates the configuration, then builds it with nixos-rebuild unless
    /// `action` is [`Action::Check`]. nixos-rebuild's output goes straight to
    /// the terminal.
    ///
    /// A project's shell is not activated: every action but
    /// [`Action::Check`] builds (or downloads) its packages, so that they
    /// are there when the shell is entered. A home configuration is built,
    /// and activated by [`Action::Switch`].
    pub fn rebuild(&self, action: Action) -> Result<Evaluation, SystemError> {
        self.supports(action)?;
        let nixpkgs = self.nixpkgs()?;
        let evaluation = self.evaluate_with(nixpkgs.as_deref())?;
        if action == Action::Check {
            return Ok(evaluation);
        }
        if self.scope == Scope::Home && action != Action::DryBuild {
            self.build_home(nixpkgs.as_deref(), action == Action::Switch)?;
            return Ok(evaluation);
        }
        let mut command = match self.scope {
            Scope::Project => {
                let mut command = Command::new("nix-build");
                command.args(self.input_args(false));
                let shell = self.shell_expr(nixpkgs.as_deref());
                command.args(["--no-out-link", "--expr", &format!("({shell}).inputDerivation")]);
                if action == Action::DryBuild {
                    command.arg("--dry-run");
                }
                command
            }
            Scope::Home => {
                let mut command = self.home_build_command(nixpkgs.as_deref())?;
                command.arg("--dry-run");
                command
            }
            Scope::Nixos => {
                let mut command = Command::new("nixos-rebuild");
                command.arg(action.nixos_rebuild_arg());
                command.args(self.cache_args());
                if self.is_flake() {
                    command.arg("--flake").arg(absolute(&self.dir));
                } else {
                    command.args(self.input_args(false));
                    command.args(self.nix_path_args(nixpkgs.as_deref()));
                }
                command
            }
        };
        // stdout stays free for machine-readable output of the caller.
        command.stdout(std::process::Stdio::from(io::stderr()));
        let shown = shell_words(&command);
        let status = command.status().map_err(NixError::spawn(&command))?;
        if status.success() {
            Ok(evaluation)
        } else {
            Err(SystemError::Rebuild { command: shown })
        }
    }

    /// Whether `action` applies to this configuration.
    pub fn supports(&self, action: Action) -> Result<(), SystemError> {
        if self.scope == Scope::Home && matches!(action, Action::Boot | Action::Test) {
            return Err(SystemError::Unsupported(
                "a home configuration has no boot entry; `switch` activates it, `build` only builds it".to_owned(),
            ));
        }
        Ok(())
    }

    /// The command that builds the activation package of the home
    /// configuration, printing its store path.
    /// Arguments for Nix commands outside of a flake when lightnix.toml has
    /// inputs (`nix/lib/inputs.nix`): `builtins.getFlake` needs the flakes
    /// feature, and evaluating with `eval` (`--eval`) the store to be written,
    /// as the flakes' sources are copied into it.
    fn input_args(&self, eval: bool) -> Vec<&'static str> {
        if !self.has_inputs() {
            return Vec::new();
        }
        let mut args = vec!["--option", "extra-experimental-features", "nix-command flakes"];
        if eval {
            args.push("--read-write-mode");
        }
        args
    }

    /// `--option`s that let a build use the binary caches of the inputs with
    /// `caches = true` (`nix/lib/inputs.nix`) before the configuration that
    /// adds them to nix.conf is active.
    fn cache_args(&self) -> Vec<String> {
        let Ok((_, config)) = self.read_config() else {
            return Vec::new();
        };
        let Some(lock) = self.read_lock().ok().flatten() else {
            return Vec::new();
        };
        let mut substituters: Vec<String> = Vec::new();
        let mut keys: Vec<String> = Vec::new();
        for input in config.inputs().unwrap_or_default().iter().filter(|i| i.caches) {
            if let Some(pin) = lock.inputs.get(&input.name).filter(|pin| pin.url == input.url) {
                substituters.extend(pin.substituters.iter().cloned());
                keys.extend(pin.trusted_public_keys.iter().cloned());
            }
        }
        if substituters.is_empty() {
            return Vec::new();
        }
        vec![
            "--option".into(),
            "extra-substituters".into(),
            substituters.join(" "),
            "--option".into(),
            "extra-trusted-public-keys".into(),
            keys.join(" "),
        ]
    }

    fn has_inputs(&self) -> bool {
        std::fs::read_to_string(self.config_path())
            .ok()
            .and_then(|text| Config::parse(&text).ok())
            .and_then(|config| config.inputs().ok())
            .is_some_and(|inputs| !inputs.is_empty())
    }

    fn home_build_command(&self, nixpkgs: Option<&Path>) -> Result<Command, SystemError> {
        if self.is_flake() {
            let mut command = Command::new("nix");
            command
                .args(["--extra-experimental-features", "nix-command flakes", "build"])
                .args(["--no-link", "--print-out-paths"])
                .arg(format!("{}.activationPackage", self.home_flake_attr()?));
            Ok(command)
        } else {
            let mut command = Command::new("nix-build");
            command.args(self.input_args(false));
            let home = self.home_expr(nixpkgs)?;
            command.args(["--no-out-link", "--expr", &format!("({home}).activationPackage")]);
            Ok(command)
        }
    }

    /// Builds the home configuration and, if `activate`, activates it as
    /// `home-manager switch` does: its `activate` script links the files
    /// into the home directory and makes it the current generation.
    fn build_home(&self, nixpkgs: Option<&Path>, activate: bool) -> Result<(), SystemError> {
        let mut command = self.home_build_command(nixpkgs)?;
        command.stderr(Stdio::inherit());
        let shown = shell_words(&command);
        let output = command.output().map_err(NixError::spawn(&command))?;
        if !output.status.success() {
            return Err(SystemError::Rebuild { command: shown });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let Some(package) = stdout.lines().map(str::trim).rfind(|line| !line.is_empty()) else {
            return Err(SystemError::Rebuild { command: shown });
        };
        if !activate {
            eprintln!("{package}");
            return Ok(());
        }
        let mut activate = Command::new(Path::new(package).join("activate"));
        activate.stdout(Stdio::from(io::stderr()));
        let shown = shell_words(&activate);
        let status = activate.status().map_err(NixError::spawn(&activate))?;
        if status.success() {
            Ok(())
        } else {
            Err(SystemError::Rebuild { command: shown })
        }
    }

    /// Writes `files`, then rebuilds with `action`; if the rebuild fails, the
    /// files are restored to what they were.
    pub fn apply(
        &self,
        files: &[(PathBuf, String)],
        action: Option<Action>,
    ) -> Result<Option<Evaluation>, ApplyError> {
        let mut originals = Vec::new();
        for (path, contents) in files {
            let original = match std::fs::read_to_string(path) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(ApplyError::Write(SystemError::io(path, e))),
            };
            if let Err(error) = write_atomic(path, contents) {
                restore(&originals);
                return Err(ApplyError::Write(error));
            }
            originals.push((path.clone(), original));
        }
        let new: Vec<PathBuf> = originals
            .iter()
            .filter(|(_, original)| original.is_none())
            .map(|(path, _)| path.clone())
            .collect();
        let tracked = self.track(&new);
        let Some(action) = action else {
            return Ok(None);
        };
        match self.rebuild(action) {
            Ok(evaluation) => Ok(Some(evaluation)),
            Err(error) => {
                let restored = restore(&originals);
                if tracked {
                    // The files are gone again, and so is their place in git.
                    let _ = Command::new("git")
                        .arg("-C")
                        .arg(&self.dir)
                        .args(["reset", "-q", "--"])
                        .args(&new)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                Err(ApplyError::Rebuild { error, restored })
            }
        }
    }
}

/// The outcome of [`System::write_bundle`].
#[derive(Debug)]
pub struct BundleWritten {
    pub changed: Vec<String>,
    /// AGENTS.md and CLAUDE.md next to lightnix.toml, when written.
    pub entries: Vec<PathBuf>,
    /// Whether new files were added to git for the flake.
    pub tracked: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error(transparent)]
    Write(SystemError),
    #[error("{error}")]
    Rebuild {
        error: SystemError,
        /// Whether the files were put back as they were.
        restored: bool,
    },
}

/// The command line as one would type it in a shell.
fn shell_words(command: &Command) -> String {
    std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| {
            let arg = arg.to_string_lossy();
            if arg.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:+@".contains(c)) {
                arg.into_owned()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}

/// The host name, which picks the configuration of a flake like
/// nixos-rebuild does.
fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_default()
}

fn restore(originals: &[(PathBuf, Option<String>)]) -> bool {
    originals.iter().all(|(path, original)| match original {
        Some(text) => write_atomic(path, text).is_ok(),
        None => std::fs::remove_file(path).is_ok(),
    })
}

pub fn read(path: &Path) -> Result<String, SystemError> {
    std::fs::read_to_string(path).map_err(|e| SystemError::io(path, e))
}

/// Replaces `path` without leaving a half-written file behind, keeping its
/// permissions.
pub fn write_atomic(path: &Path, contents: &str) -> Result<(), SystemError> {
    let file_name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let temp = path.with_file_name(format!(".{file_name}.lnix-tmp"));
    let result = (|| {
        std::fs::write(&temp, contents)?;
        if let Ok(metadata) = std::fs::metadata(path) {
            std::fs::set_permissions(&temp, metadata.permissions())?;
        }
        std::fs::rename(&temp, path)
    })();
    result.map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        SystemError::io(path, e)
    })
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

/// The Nix system lnix runs on, e.g. `x86_64-linux`.
pub fn nix_system() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    format!("{}-{os}", std::env::consts::ARCH)
}

/// The initial `lightnix.toml` of a project.
pub fn initial_project_config() -> String {
    format!(
        "\
#:schema {schema}
# The development shell of this project, entered with `nix develop` or
# `lnix develop` (`nix-shell`, and direnv: `use flake` or `use nix` in
# .envrc). `lnix install`, `lnix remove` and `lnix set` edit this file and
# keep your comments.

# Bash commands run when entering the shell.
# shellHook = \"echo Welcome\"

[lightnix]
# Installed with `lnix install <name>`; `lnix search <words>` finds them.
packages = []

# Environment variables of the shell.
[env]
# RUST_LOG = \"debug\"
",
        schema = bundle::schema_reference(bundle::PROJECT_DIR_NAME),
    )
}

/// Who the home configuration is for, written to lightnix.toml by
/// `lnix init --user` unless home.nix says it.
pub struct HomeUser<'a> {
    pub username: &'a str,
    pub home_directory: &'a str,
    /// The home-manager release.
    pub state_version: &'a str,
}

/// The initial `lightnix.toml` of a home-manager configuration.
pub fn initial_home_config(user: Option<&HomeUser>) -> String {
    let home = match user {
        Some(user) => format!(
            "\
[home]
username = {}
homeDirectory = {}
# The home-manager release this configuration was first written for. Keep it
# when updating: it is not the version in use, but the defaults it expects.
stateVersion = {}

",
            toml_edit::Value::from(user.username),
            toml_edit::Value::from(user.home_directory),
            toml_edit::Value::from(user.state_version),
        ),
        None => String::new(),
    };
    format!(
        "\
#:schema {schema}
# LightNix settings of your home-manager configuration, written in TOML.
# Option names are those of https://home-manager-options.extranix.com, e.g.
#   programs.git.enable = true
# They merge with home.nix, which remains for anything TOML cannot express.
# `lnix install --user`, `lnix remove --user` and `lnix set --user` edit this
# file and keep your comments.

{home}[lightnix]
# Installed with `lnix install --user <name>`; `lnix search <words>` finds them.
packages = []
",
        schema = bundle::schema_reference(bundle::DIR_NAME),
    )
}

/// The initial `lightnix.toml` of a NixOS configuration.
pub fn initial_config(primary_user: Option<&str>) -> String {
    let user = match primary_user {
        Some(user) => format!("primaryUser = {}\n", toml_edit::Value::from(user)),
        None => "# primaryUser = \"alice\"\n".to_owned(),
    };
    format!(
        "\
#:schema {schema}
# LightNix settings: NixOS options, written in TOML.
# Option names are those of https://search.nixos.org/options, e.g.
#   services.openssh.enable = true
# They merge with configuration.nix, which remains for anything TOML cannot
# express. `lnix install`, `lnix remove` and `lnix set` edit this file and
# keep your comments.

[lightnix]
# Installed with `lnix install <name>`. Packages with a recipe are set up the
# way they need, e.g. steam enables programs.steam.
packages = []
# The main user; recipes add them to groups such as `docker`.
{user}",
        schema = bundle::schema_reference(bundle::DIR_NAME),
    )
}

/// Nix bindings: `fingerprint path`, the value of the option at `path` of
/// `config` as [`System::fingerprint`] describes it.
const FINGERPRINT: &str = r#"  get = builtins.foldl' (
    found: key:
    if found ? value && builtins.isAttrs found.value && found.value ? ${key} then
      { value = found.value.${key}; }
    else
      { }
  ) { value = config; };
  show =
    depth: v:
    let
      r = builtins.tryEval v;
      x = r.value;
      isPackage = (builtins.tryEval (builtins.isAttrs x && x.type or null == "derivation")).value;
      out = builtins.tryEval (toString x.outPath);
    in
    if !r.success then
      { _lnix = "error"; }
    else if builtins.isFunction x then
      { _lnix = "function"; }
    else if builtins.isPath x then
      toString x
    else if isPackage then
      { _drv = if out.success then out.value else "?"; }
    else if (builtins.isAttrs x || builtins.isList x) && depth >= 8 then
      { _lnix = "deep"; }
    else if builtins.isAttrs x then
      builtins.mapAttrs (_: show (depth + 1)) x
    else if builtins.isList x then
      map (show (depth + 1)) x
    else
      x;
  fingerprint = path: let found = get path; in if found ? value then show 0 found.value else { _lnix = "unset"; };"#;
