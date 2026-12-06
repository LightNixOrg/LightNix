//! The nixpkgs (and home-manager) a flake is locked to, read from its
//! `flake.lock`, so that lnix searches, checks and describes the
//! configuration with the sources it is built with.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value};

pub const FILE_NAME: &str = "flake.lock";

/// The input lnix takes for nixpkgs.
pub const NIXPKGS: &str = "nixpkgs";

/// The input lnix takes for home-manager.
pub const HOME_MANAGER: &str = "home-manager";

#[derive(Debug, thiserror::Error)]
pub enum FlakeLockError {
    #[error(transparent)]
    Parse(#[from] serde_json::Error),
    #[error("flake.lock version {0} is not supported by this lnix")]
    Version(u32),
    #[error("the flake has no `{0}` input")]
    NoInput(String),
    #[error("flake.lock is inconsistent: {0}")]
    Broken(String),
}

#[derive(Debug, Deserialize)]
struct FlakeLock {
    version: u32,
    root: String,
    nodes: HashMap<String, Node>,
}

#[derive(Debug, Deserialize)]
struct Node {
    #[serde(default)]
    inputs: HashMap<String, InputRef>,
    locked: Option<Map<String, Value>>,
    original: Option<Map<String, Value>>,
}

/// A node name, or a path of input names from the root (`follows`).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum InputRef {
    Node(String),
    Follows(Vec<String>),
}

/// A locked source, as `builtins.fetchTree` takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Locked {
    pub attrs: Map<String, Value>,
    /// The branch or tag the flake follows, e.g. `nixos-unstable`.
    pub reference: Option<String>,
}

/// How to get a locked source without the experimental fetchers where
/// possible: tarballs unpack to the same store path as flake inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetch {
    Tarball {
        url: String,
        nar_hash: String,
    },
    Path(String),
    /// Anything else, for `builtins.fetchTree` (a JSON attribute set).
    Tree(String),
}

impl Locked {
    fn get(&self, key: &str) -> Option<&str> {
        self.attrs.get(key).and_then(Value::as_str)
    }

    pub fn rev(&self) -> Option<&str> {
        self.get("rev")
    }

    /// A short name for messages: the revision, or what is locked.
    pub fn short(&self) -> String {
        match self.rev() {
            Some(rev) => rev[..rev.len().min(12)].to_owned(),
            None => self
                .get("narHash")
                .or_else(|| self.get("type"))
                .unwrap_or("unknown")
                .to_owned(),
        }
    }

    /// Whether `other` locks the same contents, whatever else changed (such
    /// as `lastModified`).
    pub fn same_contents(&self, other: &Locked) -> bool {
        match (self.get("narHash"), other.get("narHash")) {
            (Some(a), Some(b)) => a == b,
            _ => self.attrs == other.attrs,
        }
    }

    pub fn fetch(&self) -> Fetch {
        let tree = || Fetch::Tree(Value::Object(self.attrs.clone()).to_string());
        let Some(nar_hash) = self.get("narHash").map(str::to_owned) else {
            return tree();
        };
        match self.get("type") {
            Some("github") => match (self.get("owner"), self.get("repo"), self.rev()) {
                (Some(owner), Some(repo), Some(rev)) => Fetch::Tarball {
                    url: format!(
                        "https://{}/{owner}/{repo}/archive/{rev}.tar.gz",
                        self.get("host").unwrap_or("github.com")
                    ),
                    nar_hash,
                },
                _ => tree(),
            },
            Some("tarball") => match self.get("url") {
                Some(url) => Fetch::Tarball {
                    url: url.to_owned(),
                    nar_hash,
                },
                None => tree(),
            },
            Some("path") => match self.get("path") {
                Some(path) if path.starts_with('/') => Fetch::Path(path.to_owned()),
                _ => tree(),
            },
            _ => tree(),
        }
    }
}

/// The locked `nixpkgs` input of the flake whose `flake.lock` is `source`.
pub fn nixpkgs(source: &str) -> Result<Locked, FlakeLockError> {
    input(source, NIXPKGS)
}

/// The locked input `name` of the flake whose `flake.lock` is `source`.
pub fn input(source: &str, name: &str) -> Result<Locked, FlakeLockError> {
    let lock: FlakeLock = serde_json::from_str(source)?;
    if !(5..=7).contains(&lock.version) {
        return Err(FlakeLockError::Version(lock.version));
    }
    let node = lock
        .input(&lock.root, name, 0)?
        .ok_or_else(|| FlakeLockError::NoInput(name.to_owned()))?;
    let node = &lock.nodes[&node];
    let attrs = node
        .locked
        .clone()
        .ok_or_else(|| FlakeLockError::Broken(format!("`{name}` is not locked")))?;
    let reference = node
        .original
        .as_ref()
        .and_then(|o| o.get("ref"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(Locked { attrs, reference })
}

impl FlakeLock {
    /// The node an input of `node` resolves to.
    fn input(&self, node: &str, input: &str, depth: usize) -> Result<Option<String>, FlakeLockError> {
        if depth > 32 {
            return Err(FlakeLockError::Broken("cyclic `follows`".into()));
        }
        let missing = |name: &str| FlakeLockError::Broken(format!("no node `{name}`"));
        let node = self.nodes.get(node).ok_or_else(|| missing(node))?;
        match node.inputs.get(input) {
            None => Ok(None),
            Some(InputRef::Node(name)) if self.nodes.contains_key(name) => Ok(Some(name.clone())),
            Some(InputRef::Node(name)) => Err(missing(name)),
            Some(InputRef::Follows(path)) => {
                let mut current = self.root.clone();
                for name in path {
                    current = self
                        .input(&current, name, depth + 1)?
                        .ok_or_else(|| FlakeLockError::Broken(format!("`follows` to a missing input `{name}`")))?;
                }
                Ok(Some(current))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"{
      "nodes": {
        "home-manager": {
          "inputs": { "nixpkgs": ["nixpkgs"] },
          "locked": { "type": "github", "owner": "nix-community", "repo": "home-manager", "rev": "1111", "narHash": "sha256-h" }
        },
        "nixpkgs": {
          "locked": {
            "lastModified": 1,
            "narHash": "sha256-n",
            "owner": "NixOS",
            "repo": "nixpkgs",
            "rev": "0123456789abcdef",
            "type": "github"
          },
          "original": { "owner": "NixOS", "ref": "nixos-unstable", "repo": "nixpkgs", "type": "github" }
        },
        "root": { "inputs": { "home-manager": "home-manager", "nixpkgs": "nixpkgs" } }
      },
      "root": "root",
      "version": 7
    }"#;

    #[test]
    fn finds_the_nixpkgs_input() {
        let locked = nixpkgs(LOCK).unwrap();
        assert_eq!(locked.rev(), Some("0123456789abcdef"));
        assert_eq!(locked.short(), "0123456789ab");
        assert_eq!(locked.reference.as_deref(), Some("nixos-unstable"));
        let mut touched = locked.clone();
        touched.attrs.insert("lastModified".into(), 2.into());
        assert!(locked.same_contents(&touched));
        assert_eq!(
            locked.fetch(),
            Fetch::Tarball {
                url: "https://github.com/NixOS/nixpkgs/archive/0123456789abcdef.tar.gz".into(),
                nar_hash: "sha256-n".into()
            }
        );
    }

    #[test]
    fn finds_other_inputs() {
        let locked = input(LOCK, HOME_MANAGER).unwrap();
        assert_eq!(locked.rev(), Some("1111"));
        assert!(matches!(input(LOCK, "nix-darwin"), Err(FlakeLockError::NoInput(name)) if name == "nix-darwin"));
    }

    #[test]
    fn follows_inputs() {
        // nixpkgs follows home-manager's nixpkgs, which follows... the root's
        // home-manager node here, to keep the test small.
        let lock = r#"{
          "nodes": {
            "hm": { "locked": { "type": "path", "path": "/nix/store/x-source", "narHash": "sha256-p" } },
            "root": { "inputs": { "hm": "hm", "nixpkgs": ["hm"] } }
          },
          "root": "root",
          "version": 7
        }"#;
        assert_eq!(
            nixpkgs(lock).unwrap().fetch(),
            Fetch::Path("/nix/store/x-source".into())
        );
    }

    #[test]
    fn other_sources_go_to_fetch_tree() {
        let lock = r#"{
          "nodes": {
            "nixpkgs": { "locked": { "type": "git", "url": "https://example.org/nixpkgs", "rev": "abc", "narHash": "sha256-g" } },
            "root": { "inputs": { "nixpkgs": "nixpkgs" } }
          },
          "root": "root",
          "version": 7
        }"#;
        let Fetch::Tree(json) = nixpkgs(lock).unwrap().fetch() else {
            panic!("expected fetchTree");
        };
        assert!(json.contains(r#""type":"git""#), "{json}");
    }

    #[test]
    fn reports_missing_and_cyclic_inputs() {
        let no_nixpkgs = r#"{ "nodes": { "root": {} }, "root": "root", "version": 7 }"#;
        assert!(matches!(nixpkgs(no_nixpkgs), Err(FlakeLockError::NoInput(_))));
        let cyclic =
            r#"{ "nodes": { "root": { "inputs": { "nixpkgs": ["nixpkgs"] } } }, "root": "root", "version": 7 }"#;
        assert!(matches!(nixpkgs(cyclic), Err(FlakeLockError::Broken(_))));
    }
}
