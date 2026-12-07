//! The Nix library that lnix copies next to lightnix.toml: `lightnix/` of
//! a NixOS configuration (`/etc/nixos/lightnix/`) or a home-manager
//! configuration (`~/.config/home-manager/lightnix/`), and `.lightnix/` of a
//! project. The configuration then builds without lnix, and always with the
//! library of the lnix that last wrote it.

use std::io;
use std::path::Path;

pub const DIR_NAME: &str = "lightnix";

/// The library of a project, hidden among the project's own files.
pub const PROJECT_DIR_NAME: &str = ".lightnix";

/// The JSON Schema of lightnix.toml for editors, in the library directory
/// but not part of it: `lnix schema write` writes it from the configuration.
pub const SCHEMA_FILE: &str = "schema.json";

/// The path of [`SCHEMA_FILE`] in the library directory `dir_name`, relative
/// to lightnix.toml, as its `#:schema` directive gives it.
pub fn schema_reference(dir_name: &str) -> String {
    format!("./{dir_name}/{SCHEMA_FILE}")
}

macro_rules! files {
    ($($path:literal => $source:literal),* $(,)?) => {
        &[$(($path, include_str!(concat!("../../../nix/", $source)))),*]
    };
}

pub const FILES: &[(&str, &str)] = files! {
    "default.nix" => "entry.nix",
    "cli/check.nix" => "cli/check.nix",
    "cli/flake.nix" => "cli/flake.nix",
    "cli/packages.nix" => "cli/packages.nix",
    "cli/versions.nix" => "cli/versions.nix",
    "lib/decode.nix" => "lib/decode.nix",
    "lib/hints.toml" => "lib/hints.toml",
    "lib/inputs.nix" => "lib/inputs.nix",
    "lib/install.nix" => "lib/install.nix",
    "lib/options.nix" => "lib/options.nix",
    "lib/recipes.nix" => "lib/recipes.nix",
    "lib/scopes.nix" => "lib/scopes.nix",
    "lib/toml.nix" => "lib/toml.nix",
    "lib/versions.nix" => "lib/versions.nix",
    "nixos/default.nix" => "nixos/default.nix",
    "nixos/options.nix" => "nixos/options.nix",
    "recipes/nixos/curated.toml" => "recipes/nixos/curated.toml",
    "recipes/nixos/generated.toml" => "recipes/nixos/generated.toml",
};

/// The library of a home-manager configuration.
pub const HOME_FILES: &[(&str, &str)] = files! {
    "default.nix" => "home.nix",
    "cli/check.nix" => "cli/check.nix",
    "cli/flake.nix" => "cli/flake.nix",
    "cli/packages.nix" => "cli/packages.nix",
    "cli/versions.nix" => "cli/versions.nix",
    "home/default.nix" => "home/default.nix",
    "home/eval.nix" => "home/eval.nix",
    "home/modules.nix" => "home/modules.nix",
    "home/options.nix" => "home/options.nix",
    "lib/decode.nix" => "lib/decode.nix",
    "lib/hints.toml" => "lib/hints.toml",
    "lib/inputs.nix" => "lib/inputs.nix",
    "lib/install.nix" => "lib/install.nix",
    "lib/options.nix" => "lib/options.nix",
    "lib/recipes.nix" => "lib/recipes.nix",
    "lib/scopes.nix" => "lib/scopes.nix",
    "lib/toml.nix" => "lib/toml.nix",
    "lib/versions.nix" => "lib/versions.nix",
    "recipes/home/curated.toml" => "recipes/home/curated.toml",
    "recipes/home/generated.toml" => "recipes/home/generated.toml",
};

/// The library of a project: its development shell, without NixOS.
pub const PROJECT_FILES: &[(&str, &str)] = files! {
    "default.nix" => "project.nix",
    "cli/check.nix" => "cli/check.nix",
    "cli/flake.nix" => "cli/flake.nix",
    "cli/packages.nix" => "cli/packages.nix",
    "cli/versions.nix" => "cli/versions.nix",
    "lib/decode.nix" => "lib/decode.nix",
    "lib/hints.toml" => "lib/hints.toml",
    "lib/inputs.nix" => "lib/inputs.nix",
    "lib/recipes.nix" => "lib/recipes.nix",
    "lib/scopes.nix" => "lib/scopes.nix",
    "lib/versions.nix" => "lib/versions.nix",
    "project/eval.nix" => "project/eval.nix",
    "project/module.nix" => "project/module.nix",
    "project/options.nix" => "project/options.nix",
};

/// Written by `lnix init --project` unless the project has a shell.nix.
pub const SHELL_NIX: &str = "\
# Written by `lnix init --project`: the development shell of lightnix.toml,
# for nix-shell and direnv (`use nix`). `lnix shell` enters it too.
{
  nixpkgs ? null,
  # An imported nixpkgs, e.g. `devShells.<system>.default = import ./shell.nix { inherit pkgs; };`
  pkgs ? null,
}:
import ./.lightnix {
  toml = ./lightnix.toml;
  lock = if builtins.pathExists ./lnix.lock then ./lnix.lock else null;
  inherit nixpkgs pkgs;
}
";

/// Written by `lnix init --user` unless there is a home.nix, which then gets
/// `./lightnix` added to its imports.
pub const HOME_NIX: &str = "\
# Your home-manager configuration. LightNix settings are in lightnix.toml;
# write here what TOML cannot express. `lnix rebuild --user` builds it with
# the nixpkgs and home-manager pinned in lnix.lock (or flake.lock).
{ config, pkgs, ... }:
{
  imports = [ ./lightnix ];
}
";

/// Writes the library `files` into `dir`, returning the files that changed.
pub fn write(dir: &Path, files: &[(&'static str, &str)]) -> io::Result<Vec<&'static str>> {
    let mut changed = Vec::new();
    for &(path, contents) in files {
        let target = dir.join(path);
        if std::fs::read(&target).is_ok_and(|old| old == contents.as_bytes()) {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, contents)?;
        changed.push(path);
    }
    Ok(changed)
}

pub fn is_written(dir: &Path) -> bool {
    dir.join("default.nix").is_file()
}
