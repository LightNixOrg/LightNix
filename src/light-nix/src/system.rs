//! A directory managed by lnix: a NixOS configuration (`/etc/nixos`)
//!
//!   configuration.nix   hand-written; imports ./lightnix
//!   lightnix.toml       settings, edited by people and by lnix
//!   lnix.lock           pinned nixpkgs (not with flakes)
//!   lightnix/           the Nix library, rewritten by lnix
//!
//! or a project with a development shell
//!
//!   lightnix.toml       packages and environment of the shell
//!   lnix.lock           pinned nixpkgs (not with flakes)
//!   shell.nix           for nix-shell and direnv; calls ./.lightnix
//!   .lightnix/          the Nix library, rewritten by lnix
//!
//! With a flake.nix, nixpkgs is the `nixpkgs` input locked in flake.lock.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use light_nix_core::config::{Config, ConfigError};
use light_nix_core::diagnostic::{self, Diagnostic, Report};
use light_nix_core::explain::{self, Problem, explain};
use light_nix_core::flake_lock::{self, FlakeLockError, Locked};
use light_nix_core::lock::{self, Lock, LockError};
use light_nix_core::nix_imports::{self, ImportPatch};
use light_nix_core::nix_log::Log;
use light_nix_core::schema::json_schema::{self, JsonSchemaOptions};
use light_nix_core::schema::model::Schema;
use light_nix_core::suggest;
use serde::{Deserialize, Serialize};

use crate::bundle;
use crate::nix::{Arg, Nix, NixError, nix_path_expr, nix_string};
use crate::nixpkgs;
use crate::schema::{Extraction, Extractor};

pub const CONFIG_FILE: &str = "lightnix.toml";
pub const CONFIGURATION_NIX: &str = "configuration.nix";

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
        "{} is not set up for lnix; run `lnix init` first (`lnix init --project` for a development shell)",
        .0.display()
    )]
    NotInitialized(PathBuf),
    #[error("{} is a NixOS configuration, not a project; `lnix init --project` sets up a development shell", .0.display())]
    NotAProject(PathBuf),
    #[error(transparent)]
    Nix(#[from] NixError),
    #[error("`{command}` failed")]
    Rebuild { command: String },
}

impl SystemError {
    fn io(path: &Path, source: io::Error) -> Self {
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
    /// The development shell of a project.
    Project,
}

impl Scope {
    /// The scope of a directory: projects have their library in `.lightnix`.
    pub fn of(dir: &Path) -> Scope {
        if dir.join(bundle::PROJECT_DIR_NAME).is_dir() {
            Scope::Project
        } else {
            Scope::Nixos
        }
    }

    /// The scope argument of `nix/cli/*.nix`.
    fn name(self) -> &'static str {
        match self {
            Scope::Nixos => "nixos",
            Scope::Project => "project",
        }
    }

    pub fn bundle_dir_name(self) -> &'static str {
        match self {
            Scope::Nixos => bundle::DIR_NAME,
            Scope::Project => bundle::PROJECT_DIR_NAME,
        }
    }

    fn bundle_files(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Scope::Nixos => bundle::FILES,
            Scope::Project => bundle::PROJECT_FILES,
        }
    }
}

#[derive(Debug)]
pub struct System {
    pub dir: PathBuf,
    pub scope: Scope,
    /// nixpkgs to use instead of the pinned one.
    pub nixpkgs_override: Option<PathBuf>,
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
    pub recipe: Option<RecipeInfo>,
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
        Self {
            scope: Scope::of(&dir),
            dir,
            nixpkgs_override: None,
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join(CONFIG_FILE)
    }

    pub fn lock_path(&self) -> PathBuf {
        self.dir.join(lock::FILE_NAME)
    }

    pub fn configuration_path(&self) -> PathBuf {
        self.dir.join(CONFIGURATION_NIX)
    }

    pub fn bundle_dir(&self) -> PathBuf {
        self.dir.join(self.scope.bundle_dir_name())
    }

    /// The project's shell.nix.
    pub fn shell_nix_path(&self) -> PathBuf {
        self.dir.join("shell.nix")
    }

    pub fn is_flake(&self) -> bool {
        self.dir.join("flake.nix").is_file()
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
        match self.read_lock()? {
            Some(lock) => Ok(Some(nixpkgs::realise(&Nix::new(None, None), &lock.nixpkgs)?)),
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
            Scope::Nixos => self.extract_nixos()?,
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

    /// The NixOS options of the pinned nixpkgs and, if it can be had, of
    /// configuration.nix's imports, with the reason when they are missing.
    fn extract_nixos(&self) -> Result<(Extraction, Option<String>), SystemError> {
        let configuration = self.configuration_path();
        let import = format!("./{}", bundle::DIR_NAME);
        let imports_library = nix_imports::add_import(&read(&configuration)?, &import) == ImportPatch::Present;
        let mut extractor = Extractor {
            nixpkgs: self.nixpkgs()?,
            configuration: imports_library.then_some(configuration),
            ..Extractor::default()
        };
        let mut without_configuration =
            (!imports_library).then(|| format!("configuration.nix does not import {import}"));
        let extraction = match extractor.extract_nixos() {
            Ok(extraction) => extraction,
            Err(error) if extractor.configuration.is_some() => {
                without_configuration = Some(format!("evaluating configuration.nix failed: {error}"));
                extractor.configuration = None;
                extractor.extract_nixos()?
            }
            Err(error) => return Err(error.into()),
        };
        Ok((extraction, without_configuration))
    }

    /// Writes the Nix library, returning the files that changed.
    pub fn write_bundle(&self) -> Result<Vec<&'static str>, SystemError> {
        let dir = self.bundle_dir();
        bundle::write(&dir, self.scope.bundle_files()).map_err(|e| SystemError::io(&dir, e))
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
        let output = nix.eval_with(
            &entry,
            &[
                ("scope", Arg::Str(self.scope.name())),
                ("toml", Arg::Path(&config)),
                ("names", Arg::Str(&names)),
            ],
        )?;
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
            command.args(["--eval", "--expr", &format!("({shell}).drvPath")]);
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

    /// Every problem in lightnix.toml that `nix/cli/check.nix` finds. With
    /// flakes, configuration.nix is evaluated without the flake's arguments
    /// (such as `inputs`), which may keep this from finding anything.
    pub fn check(&self, nixpkgs: Option<&Path>) -> Result<Vec<Problem>, SystemError> {
        let nix = Nix::new(nixpkgs.map(Path::to_owned), None);
        let (configuration, toml) = (self.configuration_path(), self.config_path());
        let mut args = vec![("scope", Arg::Str(self.scope.name())), ("toml", Arg::Path(&toml))];
        if self.scope == Scope::Nixos {
            args.push(("configuration", Arg::Path(&configuration)));
        }
        let output = nix.eval_with(&self.bundle_dir().join("cli/check.nix"), &args)?;
        Ok(serde_json::from_slice(&output).map_err(NixError::from)?)
    }

    /// A Nix expression for the project's development shell.
    fn shell_expr(&self, nixpkgs: Option<&Path>) -> String {
        let path = |path: &Path| format!("({})", nix_path_expr(&absolute(path)));
        let nixpkgs = nixpkgs.map_or_else(|| "null".to_owned(), path);
        format!(
            "import {} {{ toml = {}; nixpkgs = {nixpkgs}; }}",
            path(&self.bundle_dir()),
            path(&self.config_path()),
        )
    }

    /// The command that enters the project's development shell, running
    /// `command` (a shell command line) in it if given.
    pub fn shell(&self, pure: bool, command: Option<&str>) -> Result<Command, SystemError> {
        if self.scope != Scope::Project {
            return Err(SystemError::NotAProject(self.dir.clone()));
        }
        self.ensure_initialized()?;
        let nixpkgs = self.nixpkgs()?;
        let mut shell = Command::new("nix-shell");
        shell.arg("--expr").arg(self.shell_expr(nixpkgs.as_deref()));
        if pure {
            shell.arg("--pure");
        }
        if let Some(command) = command {
            shell.args(["--run", command]);
        }
        Ok(shell)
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
                nixos: self.scope == Scope::Nixos,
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
    /// are there when the shell is entered.
    pub fn rebuild(&self, action: Action) -> Result<Evaluation, SystemError> {
        let nixpkgs = self.nixpkgs()?;
        let evaluation = self.evaluate_with(nixpkgs.as_deref())?;
        if action == Action::Check {
            return Ok(evaluation);
        }
        let mut command = match self.scope {
            Scope::Project => {
                let mut command = Command::new("nix-build");
                let shell = self.shell_expr(nixpkgs.as_deref());
                command.args(["--no-out-link", "--expr", &format!("({shell}).inputDerivation")]);
                if action == Action::DryBuild {
                    command.arg("--dry-run");
                }
                command
            }
            Scope::Nixos => {
                let mut command = Command::new("nixos-rebuild");
                command.arg(action.nixos_rebuild_arg());
                if self.is_flake() {
                    command.arg("--flake").arg(absolute(&self.dir));
                } else {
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
        let Some(action) = action else {
            return Ok(None);
        };
        match self.rebuild(action) {
            Ok(evaluation) => Ok(Some(evaluation)),
            Err(error) => {
                let restored = restore(&originals);
                Err(ApplyError::Rebuild { error, restored })
            }
        }
    }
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

/// The initial `lightnix.toml` of a project.
pub fn initial_project_config() -> String {
    format!(
        "\
#:schema {schema}
# The development shell of this project, entered with `lnix shell`,
# `nix-shell` or direnv (`use nix` in .envrc). `lnix install`, `lnix remove`
# and `lnix set` edit this file and keep your comments.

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
