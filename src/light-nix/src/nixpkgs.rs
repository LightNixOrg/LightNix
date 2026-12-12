//! Resolving and fetching the nixpkgs (and home-manager) revisions pinned in
//! `lnix.lock` or flake.lock.

use std::path::{Path, PathBuf};
use std::process::Command;

use light_nix_core::flake_lock::{Fetch, Locked};
use light_nix_core::lock::{HOME_MANAGER_REPO, Pin, github_tarball};
use serde::Deserialize;

use crate::nix::{Nix, NixError, last_error_line, nix_path_expr, nix_string};

/// The nixpkgs a machine currently evaluates `<nixpkgs>` (or a given tree) to.
#[derive(Debug, Clone, Deserialize)]
pub struct Installed {
    /// `None` for trees without `.git-revision`, e.g. a git checkout.
    pub rev: Option<String>,
    /// e.g. `26.11`
    pub release: String,
    #[serde(rename = "versionSuffix")]
    pub version_suffix: String,
}

impl Installed {
    /// The NixOS channel this nixpkgs most likely comes from.
    pub fn channel(&self) -> String {
        if self.version_suffix.starts_with("pre") {
            "nixos-unstable".to_owned()
        } else {
            format!("nixos-{}", self.release)
        }
    }
}

pub fn installed(nix: &Nix, nixpkgs: Option<&Path>) -> Result<Installed, NixError> {
    let lib = match nixpkgs {
        Some(path) => format!("({} + \"/lib\")", nix_path_expr(&std::path::absolute(path)?)),
        None => "<nixpkgs/lib>".to_owned(),
    };
    let expr = format!(
        "let lib = import {lib}; in {{ \
           rev = lib.trivial.revisionWithDefault null; \
           release = lib.trivial.release; \
           versionSuffix = lib.trivial.versionSuffix; \
         }}"
    );
    Ok(serde_json::from_slice(&nix.eval_expr(&expr)?)?)
}

/// The latest revision of a channel, e.g. `nixos-unstable`.
pub fn channel_rev(nix: &Nix, channel: &str) -> Result<String, NixError> {
    // Nix caches the download for `tarball-ttl` (an hour by default).
    let url = format!("https://channels.nixos.org/{channel}/git-revision");
    let expr = format!("builtins.readFile (builtins.fetchurl {})", nix_string(&url));
    let rev: String = serde_json::from_slice(&nix.eval_expr(&expr)?)?;
    let rev = rev.trim();
    if rev.len() != 40 || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(NixError::Eval(format!("`{url}` did not return a git revision")));
    }
    Ok(rev.to_owned())
}

/// Downloads a nixpkgs revision into the store and pins it. The store path
/// is the one `builtins.fetchTarball` will look for, so it is not fetched again.
pub fn pin(rev: &str, channel: Option<String>) -> Result<Pin, NixError> {
    let url = github_tarball(rev);
    let mut command = Command::new("nix-prefetch-url");
    command.args(["--unpack", "--name", "source", &url]);
    let output = command.output().map_err(NixError::spawn(&command))?;
    if !output.status.success() {
        return Err(NixError::Eval(last_error_line(&output.stderr)));
    }
    let sha256 = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(Pin::github(rev, &sha256, channel))
}

/// Locks the `nixpkgs` input of the flake in `dir` at the revision `rev`
/// (downloading it), writing flake.lock: its url names the branch to follow
/// later, and this the revision to start from.
pub fn lock_flake(dir: &Path, rev: &str) -> Result<(), NixError> {
    let mut command = Command::new("nix");
    command
        .args(["--extra-experimental-features", "nix-command flakes", "flake", "lock"])
        .arg("--override-input")
        .arg("nixpkgs")
        .arg(format!("github:NixOS/nixpkgs/{rev}"))
        .arg(std::path::absolute(dir)?);
    let output = command.output().map_err(NixError::spawn(&command))?;
    if !output.status.success() {
        return Err(NixError::Eval(last_error_line(&output.stderr)));
    }
    Ok(())
}

/// The latest revision of home-manager's `branch`, pinned. Fetching it
/// leaves it in the store.
pub fn pin_home_manager(nix: &Nix, branch: &str) -> Result<Pin, NixError> {
    let (owner, repo) = HOME_MANAGER_REPO.split_once('/').expect("owner/repo");
    let expr = format!(
        "let tree = builtins.fetchTree {{ type = \"github\"; owner = {}; repo = {}; ref = {}; }}; \
         in {{ inherit (tree) rev narHash; path = tree.outPath; }}",
        nix_string(owner),
        nix_string(repo),
        nix_string(branch)
    );
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Tree {
        rev: String,
        nar_hash: String,
    }
    let tree: Tree = serde_json::from_slice(&nix.fetch_expr(&expr)?)?;
    Ok(Pin::home_manager(&tree.rev, &tree.nar_hash))
}

/// The release of a home-manager tree, e.g. `25.05`.
pub fn home_manager_release(nix: &Nix, home_manager: &Path) -> Result<String, NixError> {
    let expr = format!(
        "(builtins.fromJSON (builtins.readFile ({} + \"/release.json\"))).release",
        nix_path_expr(home_manager)
    );
    Ok(serde_json::from_slice(&nix.eval_expr(&expr)?)?)
}

/// The store path of a pinned source, fetching it if necessary.
pub fn realise(nix: &Nix, pin: &Pin) -> Result<PathBuf, NixError> {
    let expr = format!(
        "builtins.fetchTarball {{ url = {}; sha256 = {}; }}",
        nix_string(&pin.url),
        nix_string(&pin.sha256)
    );
    let path: String = serde_json::from_slice(&nix.fetch_expr(&expr)?)?;
    Ok(PathBuf::from(path))
}

/// The store path of a source a flake is locked to, fetching it if
/// necessary. Tarballs are fetched with `builtins.fetchTarball`, which unpacks
/// them to the store path the flake uses.
pub fn realise_locked(nix: &Nix, locked: &Locked) -> Result<PathBuf, NixError> {
    let path: String = match locked.fetch() {
        Fetch::Path(path) => return Ok(PathBuf::from(path)),
        Fetch::Tarball { url, nar_hash } => {
            let expr = format!(
                "builtins.fetchTarball {{ url = {}; sha256 = {}; }}",
                nix_string(&url),
                nix_string(&nar_hash)
            );
            serde_json::from_slice(&nix.fetch_expr(&expr)?)?
        }
        Fetch::Tree(json) => {
            let expr = format!("(builtins.fetchTree (builtins.fromJSON {})).outPath", nix_string(&json));
            serde_json::from_slice(&nix.fetch_expr(&expr)?)?
        }
    };
    Ok(PathBuf::from(path))
}
