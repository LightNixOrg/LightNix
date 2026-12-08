//! The flakes of `lightnix.inputs` (`lnix input add`): locking them for
//! lnix.lock, and what they provide (`nix/lib/inputs.nix` uses them).

use std::process::Command;

use light_nix_core::lock::InputPin;
use serde::Deserialize;

use crate::nix::{Nix, NixError, last_error_line, nix_string};

/// A flake as `nix flake metadata` locked it.
#[derive(Debug, Clone)]
pub struct Locked {
    pub pin: InputPin,
    pub description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    url: String,
    revision: Option<String>,
    last_modified: Option<u64>,
    description: Option<String>,
}

/// Locks the flake `url` at its latest revision; `refresh` looks past what
/// Nix has cached of it.
pub fn lock(url: &str, refresh: bool) -> Result<Locked, NixError> {
    let mut command = Command::new("nix");
    command.args(["--extra-experimental-features", "nix-command flakes", "flake", "metadata", "--json"]);
    if refresh {
        command.arg("--refresh");
    }
    command.arg(url);
    let output = command.output().map_err(NixError::spawn(&command))?;
    if !output.status.success() {
        return Err(NixError::Eval(last_error_line(&output.stderr)));
    }
    let metadata: Metadata = serde_json::from_slice(&output.stdout)?;
    let caches = caches(&metadata.url);
    Ok(Locked {
        pin: InputPin {
            url: url.to_owned(),
            locked: metadata.url,
            rev: metadata.revision,
            last_modified: metadata.last_modified,
            substituters: caches.substituters,
            trusted_public_keys: caches.trusted_public_keys,
        },
        description: metadata.description,
    })
}

/// Pins the flake `url` at the source flake.lock has for it (`locked`, the
/// attributes of its node): an input that moves from flake.nix to
/// `lightnix.inputs` (`lnix migrate`) stays where it was.
pub fn lock_at(url: &str, locked: &serde_json::Map<String, serde_json::Value>) -> Result<Locked, NixError> {
    let attrs = serde_json::Value::Object(locked.clone()).to_string();
    let expr = format!("builtins.flakeRefToString (builtins.fromJSON {})", nix_string(&attrs));
    let mut command = crate::nix::instantiate();
    command.args(["--eval", "--json", "--expr", &expr]);
    let output = command.output().map_err(NixError::spawn(&command))?;
    if !output.status.success() {
        return Err(NixError::Eval(last_error_line(&output.stderr)));
    }
    let reference: String = serde_json::from_slice(&output.stdout)?;
    let mut locked = lock(&reference, false)?;
    locked.pin.url = url.to_owned();
    Ok(locked)
}

/// What a flake provides to a configuration.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Outputs {
    /// Packages for this system (`packages`, else `legacyPackages`).
    pub packages: Vec<String>,
    pub nixos_modules: Vec<String>,
    /// `homeManagerModules`, else `homeModules`.
    pub home_modules: Vec<String>,
}

/// The outputs of the flake at the locked reference `locked`.
pub fn outputs(nix: &Nix, locked: &str) -> Result<Outputs, NixError> {
    let expr = format!(
        r#"let
  flake = builtins.getFlake {locked};
  system = builtins.currentSystem;
  names = set: if builtins.isAttrs set then builtins.attrNames set else [ ];
  packages = flake.packages.${{system}} or flake.legacyPackages.${{system}} or {{ }};
in {{
  packages = if builtins.length (names packages) > 200 then [ ] else names packages;
  nixosModules = names (flake.nixosModules or {{ }});
  homeModules = names (flake.homeManagerModules or flake.homeModules or {{ }});
}}"#,
        locked = nix_string(locked),
    );
    Ok(serde_json::from_slice(&nix.fetch_expr(&expr)?)?)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Caches {
    substituters: Vec<String>,
    trusted_public_keys: Vec<String>,
}

/// The binary caches the `nixConfig` of the flake at the locked reference
/// `locked` names, besides cache.nixos.org. A flake.nix that cannot be read
/// names none.
fn caches(locked: &str) -> Caches {
    let expr = format!(
        r#"let
  file = (builtins.getFlake {locked}).outPath + "/flake.nix";
  config = if builtins.pathExists file then (import file).nixConfig or {{ }} else {{ }};
  list = v: if builtins.isList v then v else builtins.filter builtins.isString (builtins.split "[ \t\n]+" v);
  values = names: builtins.concatMap (n: list (config.${{n}} or [ ])) names;
in {{
  substituters = builtins.filter (s: builtins.match "https?://cache\\.nixos\\.org/?" s == null)
    (values [ "extra-substituters" "substituters" ]);
  trustedPublicKeys = builtins.filter (k: builtins.match "cache\\.nixos\\.org-1:.*" k == null)
    (values [ "extra-trusted-public-keys" "trusted-public-keys" ]);
}}"#,
        locked = nix_string(locked),
    );
    let mut command = crate::nix::instantiate();
    command.args(["--read-write-mode", "--eval", "--strict", "--json", "--expr", &expr]);
    command
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice(&output.stdout).ok())
        .unwrap_or_default()
}
