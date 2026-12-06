//! Pinning packages at versions (`nodejs@20.15.1`, `python3@3.14`) in
//! lnix.lock, for `nix/lib/versions.nix`.
//!
//! A version is looked for in the nixpkgs the configuration is built with
//! first, among the package and its siblings (`python314` for `python3`),
//! so that it costs nothing to fetch; then in the revisions nixpkgs had,
//! which nixhub.io knows.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use light_nix_core::lock::{Lock, Pin, SystemPin, Versioned};
use light_nix_core::version::{self, Spec};
use serde::Deserialize;

use crate::nix::{Arg, Nix, NixError};
use crate::nixhub::{self, NixhubError};
use crate::nixpkgs;

#[derive(Debug, thiserror::Error)]
pub enum VersionError {
    #[error(transparent)]
    Nix(#[from] NixError),
    #[error(transparent)]
    Nixhub(#[from] NixhubError),
    #[error("`{spec}`: {problem}")]
    Invalid { spec: String, problem: &'static str },
    #[error("{}", not_found(spec, known))]
    NotFound {
        spec: String,
        /// Versions there are, newest first.
        known: Vec<String>,
    },
    #[error("`{spec}` ({version}) is not built for {system}")]
    NotForSystem { spec: String, version: String, system: String },
    #[error("nixhub.io says nixpkgs {rev} has `{attr}` {expected}, but it has {found}")]
    Mismatch {
        attr: String,
        rev: String,
        expected: String,
        found: String,
    },
}

fn not_found(spec: &str, known: &[String]) -> String {
    let name = version::base(spec);
    if known.is_empty() {
        return format!("`{spec}`: no version of `{name}` is known, neither in this nixpkgs nor to nixhub.io");
    }
    let shown: Vec<&str> = known.iter().take(8).map(String::as_str).collect();
    let more = if known.len() > shown.len() { ", ..." } else { "" };
    format!("`{spec}`: there is no such version of `{name}`; there are {}{more}", shown.join(", "))
}

/// What [`pin`] did to a package.
#[derive(Debug, Clone)]
pub struct Pinned {
    pub spec: String,
    /// The version pinned before, if it changed.
    pub before: Option<String>,
    pub version: String,
    /// Where it comes from: `python314`, or `nodejs_20 of nixpkgs 0cb2fd7c59fe`.
    pub from: String,
}

/// How [`pin`] treats packages lnix.lock has already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    /// Keep them unless the nixpkgs has moved past their version or they
    /// lack this system (`lnix install`, `lnix rebuild`).
    Stale,
    /// Look for the newest version of each again (`lnix update`).
    All,
}

/// The packages of nixpkgs at `nix/cli/versions.nix`.
#[derive(Debug, Deserialize)]
struct Candidates {
    system: String,
    packages: Vec<Named>,
}

#[derive(Debug, Deserialize)]
struct Named {
    name: String,
    candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, Deserialize)]
struct Candidate {
    attr: String,
    version: String,
}

pub struct Pinner<'a> {
    /// `nix/cli/versions.nix`
    entry: &'a Path,
    /// The configuration's nixpkgs (`<nixpkgs>` when `None`).
    nixpkgs: Option<PathBuf>,
    /// Told what is being fetched, which can take a while.
    progress: &'a dyn Fn(&str),
}

impl<'a> Pinner<'a> {
    pub fn new(entry: &'a Path, nixpkgs: Option<PathBuf>, progress: &'a dyn Fn(&str)) -> Self {
        Self {
            entry,
            nixpkgs,
            progress,
        }
    }

    /// Pins the packages of `specs` in `lock` and forgets the others,
    /// returning those whose pins changed.
    pub fn pin(&self, lock: &mut Lock, specs: &[&str], refresh: Refresh) -> Result<Vec<Pinned>, VersionError> {
        let mut changed = Vec::new();
        lock.retain_packages(specs);
        if specs.is_empty() {
            return Ok(changed);
        }
        let parsed: Vec<Spec> = specs
            .iter()
            .map(|&spec| match Spec::problem(spec) {
                Some(problem) => Err(VersionError::Invalid {
                    spec: spec.to_owned(),
                    problem,
                }),
                None => Ok(Spec::parse(spec).expect("specs have an @")),
            })
            .collect::<Result<_, _>>()?;
        let names: Vec<&str> = parsed.iter().map(|s| s.name).collect();
        let here = self.candidates(self.nixpkgs.clone(), &names)?;
        let system = here.system.clone();
        let mut by_name: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
        for named in here.packages {
            by_name.insert(named.name, named.candidates);
        }

        for (spec, text) in parsed.iter().zip(specs) {
            let candidates = by_name.get(spec.name).map(Vec::as_slice).unwrap_or_default();
            let local = candidates.iter().find(|c| version::matches(spec.version, &c.version));
            let current = lock.packages.get(*text).cloned();
            let current = current.as_ref();
            let keep = refresh == Refresh::Stale
                && current.is_some_and(|current| match &current.attr {
                    // Still the version asked for in this nixpkgs.
                    Some(attr) => candidates
                        .iter()
                        .any(|c| &c.attr == attr && version::matches(spec.version, &c.version)),
                    None => current.systems.contains_key(&system),
                });
            let versioned = if keep {
                let mut kept = current.expect("kept").clone();
                // A package of this nixpkgs that moved within the series.
                if let Some(attr) = &kept.attr
                    && let Some(c) = candidates.iter().find(|c| &c.attr == attr)
                {
                    kept.version = c.version.clone();
                }
                kept
            } else if let Some(local) = local {
                Versioned {
                    version: local.version.clone(),
                    attr: Some(local.attr.clone()),
                    systems: BTreeMap::new(),
                }
            } else {
                self.elsewhere(text, spec, candidates, &system, lock)?
            };
            // The revision this system builds with must be fetched and hashed.
            if let Some(pin) = versioned.systems.get(&system)
                && lock.source(&pin.rev).is_none()
            {
                lock.sources.push(self.fetch(&pin.rev)?);
            }
            if current != Some(&versioned) {
                changed.push(Pinned {
                    spec: (*text).to_owned(),
                    before: current.map(|c| c.version.clone()).filter(|v| *v != versioned.version),
                    version: versioned.version.clone(),
                    from: describe(&versioned, &system),
                });
            }
            lock.packages.insert((*text).to_owned(), versioned);
        }
        lock.retain_packages(specs);
        Ok(changed)
    }

    /// The package of `spec` in another revision of nixpkgs, from nixhub.io.
    fn elsewhere(
        &self,
        text: &str,
        spec: &Spec,
        here: &[Candidate],
        system: &str,
        lock: &mut Lock,
    ) -> Result<Versioned, VersionError> {
        (self.progress)(&format!("Looking for {text} in the history of nixpkgs (nixhub.io)..."));
        // nixhub.io knows a package by its attribute (python3) and by the
        // name it groups the package's siblings under (python), which has
        // the versions of python312 and the like.
        let mut known: Vec<String> = here.iter().map(|c| c.version.clone()).collect();
        let mut asked = Vec::new();
        let mut next = Some(spec.name.to_owned());
        while let Some(name) = next.take() {
            asked.push(name.clone());
            let package = nixhub::package(&name)?;
            let group = match &package {
                Some(package) => package.name.clone(),
                None => version::stem(spec.name).to_owned(),
            };
            if !asked.contains(&group) {
                next = Some(group);
            }
            let Some(package) = package else { continue };
            for release in &package.releases {
                if !known.contains(&release.version) {
                    known.push(release.version.clone());
                }
            }
            let Some(release) = package
                .releases
                .iter()
                .find(|r| version::matches(spec.version, &r.version))
            else {
                continue;
            };
            let systems: BTreeMap<String, SystemPin> = release
                .platforms
                .iter()
                .map(|p| {
                    let pin = SystemPin {
                        attr: p.attribute_path.clone(),
                        rev: p.commit_hash.clone(),
                    };
                    (p.system.clone(), pin)
                })
                .collect();
            let Some(pin) = systems.get(system) else {
                return Err(VersionError::NotForSystem {
                    spec: text.to_owned(),
                    version: release.version.clone(),
                    system: system.to_owned(),
                });
            };
            let version = self.check(pin, &release.version, lock)?;
            return Ok(Versioned {
                version,
                attr: None,
                systems,
            });
        }
        known.sort_by(|a, b| compare(b, a));
        // The series asked for first: `3.12.x` for `3.12.1`.
        let series = spec.version.rsplit_once('.').map_or(spec.version, |(series, _)| series);
        known.sort_by_key(|v| !version::matches(series, v));
        Err(VersionError::NotFound {
            spec: text.to_owned(),
            known,
        })
    }

    /// The version `pin` really has; nixhub.io's index can be wrong. Its
    /// revision is added to the sources of `lock`.
    fn check(&self, pin: &SystemPin, expected: &str, lock: &mut Lock) -> Result<String, VersionError> {
        let source = match lock.source(&pin.rev) {
            Some(source) => source.clone(),
            None => {
                let source = self.fetch(&pin.rev)?;
                lock.sources.push(source.clone());
                source
            }
        };
        let tree = nixpkgs::realise(&Nix::new(None, None), &source)?;
        let found = self
            .candidates(Some(tree), &[&pin.attr])?
            .packages
            .into_iter()
            .flat_map(|named| named.candidates)
            .find(|c| c.attr == pin.attr)
            .map(|c| c.version);
        match found {
            Some(found) if found == expected => Ok(found),
            found => Err(VersionError::Mismatch {
                attr: pin.attr.clone(),
                rev: short(&pin.rev).to_owned(),
                expected: expected.to_owned(),
                found: found.unwrap_or_else(|| "no such package".to_owned()),
            }),
        }
    }

    /// Downloads the nixpkgs revision `rev` and hashes it for lnix.lock.
    fn fetch(&self, rev: &str) -> Result<Pin, VersionError> {
        (self.progress)(&format!("Downloading nixpkgs {}; this can take a while...", short(rev)));
        Ok(nixpkgs::pin(rev, None)?)
    }

    fn candidates(&self, nixpkgs: Option<PathBuf>, names: &[&str]) -> Result<Candidates, VersionError> {
        let names = serde_json::to_string(names).expect("strings serialize");
        let output = Nix::new(nixpkgs, None).eval_with(self.entry, &[("names", Arg::Str(&names))])?;
        Ok(serde_json::from_slice(&output).map_err(NixError::from)?)
    }
}

/// `python314`, or `nodejs_20 of nixpkgs 0cb2fd7c59fe`.
fn describe(versioned: &Versioned, system: &str) -> String {
    match (&versioned.attr, versioned.systems.get(system)) {
        (Some(attr), _) => attr.clone(),
        (None, Some(pin)) => format!("{} of nixpkgs {}", pin.attr, short(&pin.rev)),
        (None, None) => "another system's nixpkgs".to_owned(),
    }
}

fn short(rev: &str) -> &str {
    &rev[..rev.len().min(12)]
}

/// Orders versions as `builtins.compareVersions` does, near enough to sort
/// a list for people: numbers by value, `pre` releases before the rest.
fn compare(a: &str, b: &str) -> std::cmp::Ordering {
    fn parts(v: &str) -> Vec<&str> {
        let mut parts = Vec::new();
        let mut start = None;
        let mut digits = false;
        for (i, c) in v.char_indices() {
            if !c.is_ascii_alphanumeric() {
                if let Some(s) = start.take() {
                    parts.push(&v[s..i]);
                }
                continue;
            }
            match start {
                Some(s) if c.is_ascii_digit() != digits => {
                    parts.push(&v[s..i]);
                    start = Some(i);
                }
                None => start = Some(i),
                _ => {}
            }
            digits = c.is_ascii_digit();
        }
        if let Some(s) = start {
            parts.push(&v[s..]);
        }
        parts
    }
    use std::cmp::Ordering;
    let part = |a: Option<&&str>, b: Option<&&str>| -> Ordering {
        let numeric = |s: &str| s.parse::<u64>().ok();
        match (a, b) {
            (Some(a), Some(b)) => match (numeric(a), numeric(b)) {
                (Some(x), Some(y)) => x.cmp(&y),
                // Letters (`rc`, `b`) mark versions before the release.
                (Some(_), None) => Ordering::Greater,
                (None, Some(_)) => Ordering::Less,
                (None, None) => a.cmp(b),
            },
            (Some(a), None) => {
                if numeric(a).is_some() {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (None, Some(b)) => {
                if numeric(b).is_some() {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (None, None) => Ordering::Equal,
        }
    };
    let (a, b) = (parts(a), parts(b));
    (0..a.len().max(b.len()))
        .map(|i| part(a.get(i), b.get(i)))
        .find(|o| o.is_ne())
        .unwrap_or(Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_versions() {
        let mut versions = vec!["3.12.0rc3", "3.12.10", "3.12.2", "3.12.0", "3.13.1", "3.12"];
        versions.sort_by(|a, b| compare(b, a));
        assert_eq!(versions, ["3.13.1", "3.12.10", "3.12.2", "3.12.0", "3.12.0rc3", "3.12"]);
    }

    #[test]
    fn says_what_versions_there_are() {
        let known: Vec<String> = (0..10).map(|i| format!("20.{i}.0")).collect();
        let message = not_found("nodejs@20.99", &known);
        assert!(message.starts_with("`nodejs@20.99`: there is no such version of `nodejs`; there are 20.0.0, "));
        assert!(message.ends_with(", ..."), "{message}");
        assert!(not_found("nope@1", &[]).contains("neither in this nixpkgs nor to nixhub.io"));
    }
}
