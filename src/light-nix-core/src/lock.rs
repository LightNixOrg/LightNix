//! `lnix.lock`: the nixpkgs revision a non-flake configuration is built with,
//! the home-manager revision of a home-manager configuration, and the
//! packages pinned at a version (`nodejs@20.15.1`, see `nix/lib/versions.nix`).
//! It also pins the flakes of `lightnix.inputs` (`lnix input add`), in a
//! flake too. A flake's lock has no nixpkgs: flake.lock pins it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "lnix.lock";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    pub version: u32,
    /// `None` in a flake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nixpkgs: Option<Pin>,
    /// Follows the release branch of nixpkgs' channel ([`home_manager_branch`]).
    #[serde(rename = "home-manager", default, skip_serializing_if = "Option::is_none")]
    pub home_manager: Option<Pin>,
    /// By `name@version` as lightnix.toml has it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub packages: BTreeMap<String, Versioned>,
    /// The nixpkgs revisions packages come from, as far as they are fetched:
    /// those of other systems are not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<Pin>,
    /// The flakes of `lightnix.inputs`, by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, InputPin>,
}

/// A flake of `lightnix.inputs` at the revision lnix locked it at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputPin {
    /// The flake reference of lightnix.toml, e.g. `github:aylur/ags`.
    pub url: String,
    /// The locked reference `builtins.getFlake` is given, with its revision
    /// and `narHash`.
    pub locked: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// Unix time of the revision.
    #[serde(rename = "lastModified", default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<u64>,
    /// The binary caches the nixConfig of its flake.nix names, used when
    /// lightnix.toml says `caches = true`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub substituters: Vec<String>,
    #[serde(rename = "trustedPublicKeys", default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_public_keys: Vec<String>,
}

/// Where a package pinned at a version comes from: an attribute of the
/// nixpkgs the configuration is built with, or of other revisions of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Versioned {
    /// The version found.
    pub version: String,
    /// Attribute path in the configuration's nixpkgs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attr: Option<String>,
    /// By system (`x86_64-linux`), unless `attr` is set.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub systems: BTreeMap<String, SystemPin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPin {
    /// Attribute path in nixpkgs at `rev`.
    pub attr: String,
    pub rev: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    /// Channel that `lnix update` follows, e.g. `nixos-unstable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub rev: String,
    /// A tarball, as accepted by `builtins.fetchTarball`.
    pub url: String,
    /// `builtins.fetchTarball`'s hash of the unpacked tarball.
    pub sha256: String,
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error(transparent)]
    Parse(#[from] toml::de::Error),
    #[error("lock file version {0} is not supported by this lnix; update lnix")]
    Version(u32),
}

impl Lock {
    pub const VERSION: u32 = 1;

    pub fn new(nixpkgs: Pin) -> Self {
        Self {
            nixpkgs: Some(nixpkgs),
            ..Self::empty()
        }
    }

    /// A lock that pins nothing yet, e.g. a flake's.
    pub fn empty() -> Self {
        Self {
            version: Self::VERSION,
            nixpkgs: None,
            home_manager: None,
            packages: BTreeMap::new(),
            sources: Vec::new(),
            inputs: BTreeMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.nixpkgs.is_none() && self.home_manager.is_none() && self.packages.is_empty() && self.inputs.is_empty()
    }

    pub fn source(&self, rev: &str) -> Option<&Pin> {
        self.sources.iter().find(|source| source.rev == rev)
    }

    /// Keeps only the packages of `specs`, and the sources they use.
    pub fn retain_packages(&mut self, specs: &[&str]) {
        self.packages.retain(|spec, _| specs.contains(&spec.as_str()));
        let packages = &self.packages;
        self.sources.retain(|source| {
            packages
                .values()
                .any(|p| p.systems.values().any(|pin| pin.rev == source.rev))
        });
    }

    pub fn parse(source: &str) -> Result<Self, LockError> {
        let lock: Lock = toml::from_str(source)?;
        if lock.version > Self::VERSION {
            return Err(LockError::Version(lock.version));
        }
        Ok(lock)
    }

    pub fn to_toml(&self) -> String {
        let body = compact_systems(&toml::to_string(self).expect("a lock always serializes"));
        let update = match (&self.nixpkgs, &self.home_manager) {
            (Some(_), Some(_)) => {
                "# `lnix update` moves nixpkgs to the latest revision of `channel`,\n\
                 # and home-manager to that of the matching release branch"
            }
            (Some(_), None) => "# `lnix update` moves nixpkgs to the latest revision of `channel`",
            _ if !self.inputs.is_empty() => "# flake.lock pins nixpkgs; this file pins packages at versions and inputs",
            _ => "# flake.lock pins nixpkgs; this file pins packages at versions",
        };
        format!("# Managed by lnix; commit it with your configuration.\n{update}.\n\n{body}")
    }
}

/// `systems.x86_64-linux = { attr = ..., rev = ... }`, a line per system,
/// rather than a table of its own.
fn compact_systems(text: &str) -> String {
    let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else {
        return text.to_owned();
    };
    let packages = doc.get_mut("packages").and_then(toml_edit::Item::as_table_mut);
    for (_, package) in packages.into_iter().flat_map(|t| t.iter_mut()) {
        let Some(systems) = package.get_mut("systems") else {
            continue;
        };
        let Some(tables) = systems.as_table() else {
            continue;
        };
        let mut compact = toml_edit::Table::new();
        compact.set_dotted(true);
        for (system, pin) in tables {
            if let Some(table) = pin.as_table() {
                compact.insert(system, toml_edit::value(table.clone().into_inline_table()));
            }
        }
        *systems = toml_edit::Item::Table(compact);
    }
    doc.to_string()
}

impl Pin {
    pub fn github(rev: &str, sha256: &str, channel: Option<String>) -> Self {
        Self {
            channel,
            rev: rev.to_owned(),
            url: github_tarball(rev),
            sha256: sha256.to_owned(),
        }
    }

    /// home-manager at `rev`; `sha256` may be an SRI hash (a `narHash`).
    pub fn home_manager(rev: &str, sha256: &str) -> Self {
        Self {
            channel: None,
            rev: rev.to_owned(),
            url: format!("https://github.com/{HOME_MANAGER_REPO}/archive/{rev}.tar.gz"),
            sha256: sha256.to_owned(),
        }
    }

    pub fn short_rev(&self) -> &str {
        &self.rev[..self.rev.len().min(12)]
    }
}

pub fn github_tarball(rev: &str) -> String {
    format!("https://github.com/NixOS/nixpkgs/archive/{rev}.tar.gz")
}

/// `owner/repo` of home-manager on GitHub.
pub const HOME_MANAGER_REPO: &str = "nix-community/home-manager";

/// The home-manager branch made for a nixpkgs channel: `master` for the
/// unstable channels, `release-25.05` for `nixos-25.05` and the like.
pub fn home_manager_branch(channel: &str) -> Option<String> {
    let version = channel
        .strip_prefix("nixos-")
        .or_else(|| channel.strip_prefix("nixpkgs-"))?;
    if version == "unstable" || version.starts_with("unstable-") {
        return Some("master".to_owned());
    }
    // `nixos-25.05-small`, `nixpkgs-25.05-darwin`
    let release = version.split('-').next()?;
    let (year, month) = release.split_once('.')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(year) && digits(month)).then(|| format!("release-{release}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let lock = Lock::new(Pin::github("abc", "0sha", Some("nixos-unstable".into())));
        let text = lock.to_toml();
        assert!(text.contains("[nixpkgs]\nchannel = \"nixos-unstable\"\nrev = \"abc\"\n"), "{text}");
        assert_eq!(Lock::parse(&text).unwrap(), lock);
        assert!(matches!(
            Lock::parse("version = 2\n[nixpkgs]\nrev = \"a\"\nurl = \"u\"\nsha256 = \"s\"\n"),
            Err(LockError::Version(2))
        ));
    }

    #[test]
    fn locks_home_manager_too() {
        let mut lock = Lock::new(Pin::github("abc", "0sha", Some("nixos-unstable".into())));
        lock.home_manager = Some(Pin::home_manager("def", "sha256-x"));
        let text = lock.to_toml();
        assert!(
            text.contains("[home-manager]\nrev = \"def\"\nurl = \"https://github.com/nix-community/home-manager/archive/def.tar.gz\"\n"),
            "{text}"
        );
        assert_eq!(Lock::parse(&text).unwrap(), lock);
    }

    #[test]
    fn locks_packages_at_versions() {
        let mut lock = Lock::empty();
        lock.packages.insert(
            "python3@3.14".into(),
            Versioned {
                version: "3.14.6".into(),
                attr: Some("python314".into()),
                systems: BTreeMap::new(),
            },
        );
        let pin = SystemPin {
            attr: "nodejs_20".into(),
            rev: "abc".into(),
        };
        lock.packages.insert(
            "nodejs@20.15.1".into(),
            Versioned {
                version: "20.15.1".into(),
                attr: None,
                systems: BTreeMap::from([("x86_64-linux".into(), pin)]),
            },
        );
        lock.sources.push(Pin::github("abc", "0sha", None));
        lock.sources.push(Pin::github("unused", "0sha", None));
        let text = lock.to_toml();
        assert!(text.contains("flake.lock pins nixpkgs"), "{text}");
        assert!(
            text.contains("systems.x86_64-linux = { attr = \"nodejs_20\", rev = \"abc\" }\n"),
            "{text}"
        );
        assert!(!text.contains("[nixpkgs]"), "{text}");
        assert_eq!(Lock::parse(&text).unwrap(), lock);

        lock.retain_packages(&["nodejs@20.15.1"]);
        assert_eq!(lock.packages.keys().collect::<Vec<_>>(), ["nodejs@20.15.1"]);
        assert_eq!(lock.sources.len(), 1);
        assert!(lock.source("abc").is_some());
        lock.retain_packages(&[]);
        assert!(lock.is_empty() && lock.sources.is_empty());
    }

    #[test]
    fn home_manager_follows_the_channel() {
        let branch = |channel: &str| home_manager_branch(channel);
        assert_eq!(branch("nixos-unstable").as_deref(), Some("master"));
        assert_eq!(branch("nixpkgs-unstable").as_deref(), Some("master"));
        assert_eq!(branch("nixos-unstable-small").as_deref(), Some("master"));
        assert_eq!(branch("nixos-25.05").as_deref(), Some("release-25.05"));
        assert_eq!(branch("nixos-25.05-small").as_deref(), Some("release-25.05"));
        assert_eq!(branch("nixpkgs-25.05-darwin").as_deref(), Some("release-25.05"));
        assert_eq!(branch("nixos-weird"), None);
        assert_eq!(branch("main"), None);
    }
}
