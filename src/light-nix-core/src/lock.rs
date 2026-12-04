//! `lnix.lock`: the nixpkgs revision a non-flake configuration is built with.

use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "lnix.lock";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    pub version: u32,
    pub nixpkgs: Pin,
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
            version: Self::VERSION,
            nixpkgs,
        }
    }

    pub fn parse(source: &str) -> Result<Self, LockError> {
        let lock: Lock = toml::from_str(source)?;
        if lock.version > Self::VERSION {
            return Err(LockError::Version(lock.version));
        }
        Ok(lock)
    }

    pub fn to_toml(&self) -> String {
        let body = toml::to_string(self).expect("a lock always serializes");
        format!(
            "# Managed by lnix; commit it with your configuration.\n\
             # `lnix update` moves nixpkgs to the latest revision of `channel`.\n\n{body}"
        )
    }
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

    pub fn short_rev(&self) -> &str {
        &self.rev[..self.rev.len().min(12)]
    }
}

pub fn github_tarball(rev: &str) -> String {
    format!("https://github.com/NixOS/nixpkgs/archive/{rev}.tar.gz")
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
}
