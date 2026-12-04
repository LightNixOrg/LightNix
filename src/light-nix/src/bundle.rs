//! The Nix library that lnix copies next to lightnix.toml: `lightnix/` of
//! a NixOS configuration (`/etc/nixos/lightnix/`) and `.lightnix/` of a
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
    "cli/packages.nix" => "cli/packages.nix",
    "lib/decode.nix" => "lib/decode.nix",
    "lib/hints.toml" => "lib/hints.toml",
    "lib/recipes.nix" => "lib/recipes.nix",
    "nixos/default.nix" => "nixos/default.nix",
    "nixos/module.nix" => "nixos/module.nix",
    "nixos/options.nix" => "nixos/options.nix",
    "recipes/nixos/curated.toml" => "recipes/nixos/curated.toml",
    "recipes/nixos/generated.toml" => "recipes/nixos/generated.toml",
};

/// The library of a project: its development shell, without NixOS.
pub const PROJECT_FILES: &[(&str, &str)] = files! {
    "default.nix" => "project.nix",
    "cli/check.nix" => "cli/check.nix",
    "cli/packages.nix" => "cli/packages.nix",
    "lib/decode.nix" => "lib/decode.nix",
    "lib/hints.toml" => "lib/hints.toml",
    "lib/recipes.nix" => "lib/recipes.nix",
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
