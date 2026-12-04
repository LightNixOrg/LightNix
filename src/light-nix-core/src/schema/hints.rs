//! Per-option decoding hints, shared with the Nix decoder
//! (`nix/lib/hints.toml`), for options whose type does not say how they are
//! written in TOML.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::model::Ty;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HintKind {
    /// An attribute path into nixpkgs, e.g. `"linuxPackages_latest"`.
    Pkgs,
}

impl HintKind {
    pub fn ty(self) -> Ty {
        match self {
            // Written exactly like a package.
            HintKind::Pkgs => Ty::Package,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Hints(BTreeMap<String, HintKind>);

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    options: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
struct Entry {
    kind: HintKind,
}

impl Hints {
    pub fn builtin() -> Self {
        Self::parse(include_str!("../../../../nix/lib/hints.toml")).expect("nix/lib/hints.toml is valid")
    }

    pub fn parse(source: &str) -> Result<Self, toml::de::Error> {
        let file: File = toml::from_str(source)?;
        Ok(Self(file.options.into_iter().map(|(path, entry)| (path, entry.kind)).collect()))
    }

    /// The hint for a top-level option, by its dotted path.
    pub fn get(&self, path: &str) -> Option<HintKind> {
        self.0.get(path).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_hints_parse() {
        assert_eq!(Hints::builtin().get("boot.kernelPackages"), Some(HintKind::Pkgs));
    }
}
