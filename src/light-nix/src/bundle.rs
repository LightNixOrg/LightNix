//! The Nix library that lnix copies next to configuration.nix
//! (`/etc/nixos/lightnix/`). The configuration then builds without lnix,
//! and always with the library of the lnix that last wrote it.

use std::io;
use std::path::Path;

pub const DIR_NAME: &str = "lightnix";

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

/// Writes the library into `dir`, returning the files that changed.
pub fn write(dir: &Path) -> io::Result<Vec<&'static str>> {
    let mut changed = Vec::new();
    for &(path, contents) in FILES {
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
