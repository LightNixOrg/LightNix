//! A NixOS configuration directory managed by lnix (`/etc/nixos`):
//!
//!   configuration.nix   hand-written; imports ./lightnix
//!   lightnix.toml       settings, edited by people and by lnix
//!   lnix.lock           pinned nixpkgs (not with flakes)
//!   lightnix/           the Nix library, rewritten by lnix

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use light_nix_core::config::{Config, ConfigError};
use light_nix_core::lock::{self, Lock, LockError};
use serde::Deserialize;

use crate::bundle;
use crate::nix::{Arg, Nix, NixError, nix_path_expr};
use crate::nixpkgs;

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
    #[error("{}: {source}", path.display())]
    Lock { path: PathBuf, source: LockError },
    #[error("{} is not set up for lnix; run `lnix init` first", .0.display())]
    NotInitialized(PathBuf),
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

#[derive(Debug)]
pub struct System {
    pub dir: PathBuf,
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

#[derive(Debug, Clone, Deserialize)]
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
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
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
        self.dir.join(bundle::DIR_NAME)
    }

    pub fn is_flake(&self) -> bool {
        self.dir.join("flake.nix").is_file()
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
        let config = Config::parse(&text).map_err(|source| SystemError::Config { path, source })?;
        Ok((text, config))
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

    /// The nixpkgs to evaluate with: the override, the pinned revision
    /// (fetched if needed), or `None` for `<nixpkgs>`.
    pub fn nixpkgs(&self) -> Result<Option<PathBuf>, SystemError> {
        if let Some(path) = &self.nixpkgs_override {
            return Ok(Some(path.clone()));
        }
        match self.read_lock()? {
            Some(lock) => Ok(Some(nixpkgs::realise(&Nix::new(None, None), &lock.nixpkgs)?)),
            None => Ok(None),
        }
    }

    /// Writes the Nix library, returning the files that changed.
    pub fn write_bundle(&self) -> Result<Vec<&'static str>, SystemError> {
        let dir = self.bundle_dir();
        bundle::write(&dir).map_err(|e| SystemError::io(&dir, e))
    }

    pub fn query(&self, names: &[String]) -> Result<Vec<PackageInfo>, SystemError> {
        self.ensure_initialized()?;
        let nix = Nix::new(self.nixpkgs()?, None);
        let entry = self.bundle_dir().join("cli/packages.nix");
        let names = serde_json::to_string(names).expect("strings serialize");
        let config = self.config_path();
        let output = nix.eval_with(
            &entry,
            &[("toml", Arg::Path(&config)), ("names", Arg::Str(&names))],
        )?;
        Ok(serde_json::from_slice(&output).map_err(NixError::from)?)
    }

    /// Builds the configuration. Output goes straight to the terminal.
    pub fn rebuild(&self, action: Action) -> Result<(), SystemError> {
        let mut command = if self.is_flake() {
            let mut command = Command::new("nixos-rebuild");
            command.arg(action.nixos_rebuild_arg()).arg("--flake").arg(&self.dir);
            command
        } else {
            let nixpkgs = self.nixpkgs()?;
            let mut command = if action == Action::Check {
                let mut command = Command::new("nix-instantiate");
                let nixos = match &nixpkgs {
                    Some(path) => nix_path_expr(&path.join("nixos")),
                    None => "<nixpkgs/nixos>".to_owned(),
                };
                command.args(["--eval", "--expr", &format!("(import ({nixos}) {{ }}).system.drvPath")]);
                command
            } else {
                let mut command = Command::new("nixos-rebuild");
                command.arg(action.nixos_rebuild_arg());
                command
            };
            if let Some(nixpkgs) = nixpkgs {
                command.arg("-I").arg(format!("nixpkgs={}", nixpkgs.display()));
            }
            command
                .arg("-I")
                .arg(format!("nixos-config={}", self.configuration_path().display()));
            command
        };
        let shown = shell_words(&command);
        let status = command.status().map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                NixError::Spawn(io::Error::new(
                    e.kind(),
                    format!("{} not found; is this NixOS?", command.get_program().display()),
                ))
            } else {
                NixError::Spawn(e)
            }
        })?;
        if status.success() {
            Ok(())
        } else {
            Err(SystemError::Rebuild { command: shown })
        }
    }

    /// Writes `files`, then rebuilds with `action`; if the rebuild fails, the
    /// files are restored to what they were.
    pub fn apply(&self, files: &[(PathBuf, String)], action: Option<Action>) -> Result<(), ApplyError> {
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
            return Ok(());
        };
        match self.rebuild(action) {
            Ok(()) => Ok(()),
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

/// The initial `lightnix.toml`.
pub fn initial_config(primary_user: Option<&str>) -> String {
    let user = match primary_user {
        Some(user) => format!("primaryUser = {}\n", toml_edit::Value::from(user)),
        None => "# primaryUser = \"alice\"\n".to_owned(),
    };
    format!(
        "\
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
{user}"
    )
}
