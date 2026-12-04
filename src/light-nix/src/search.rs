//! The package index of `lnix search`, built from a nixpkgs with
//! `nix/cli/search.nix` and cached per nixpkgs store path, since evaluating
//! every package takes a while (~10 s with a few GB of memory).

use std::path::{Path, PathBuf};

use light_nix_core::search::Package;
use serde::{Deserialize, Serialize};

use crate::nix::{self, Nix, NixError};

const FILES: &[(&str, &str)] = &[("cli/search.nix", include_str!("../../../nix/cli/search.nix"))];

/// Batches the work is split into; each process then needs at most ~1.5 GB.
const BATCHES: usize = 16;
const MEMORY_PER_JOB: u64 = 1536 << 20;
/// Indexes of other nixpkgs revisions kept in the cache.
const KEEP: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    #[error(transparent)]
    Nix(#[from] NixError),
    #[error("cannot read nixpkgs at {}", path.display())]
    Nixpkgs { path: PathBuf, source: std::io::Error },
    #[error("cannot write the package index {}", path.display())]
    Cache { path: PathBuf, source: std::io::Error },
}

#[derive(Debug)]
pub struct Index {
    /// The nixpkgs the index was built from.
    pub nixpkgs: PathBuf,
    pub packages: Vec<Package>,
    pub built: Option<Built>,
}

/// An index built now rather than read from the cache.
#[derive(Debug)]
pub struct Built {
    /// Top-level attributes that could not be evaluated.
    pub failed: usize,
    /// Why the index could not be cached; it is then built again next time.
    pub uncached: Option<IndexError>,
}

#[derive(Serialize, Deserialize)]
struct Cached {
    version: u32,
    nixpkgs: PathBuf,
    packages: Vec<Package>,
}

impl Cached {
    /// Bumped when search.nix or [`Package`] change.
    const VERSION: u32 = 1;
}

/// The index of `nixpkgs` (`<nixpkgs>` when `None`), from the cache if it
/// was built before. `building` is called before a build starts.
pub fn index(nixpkgs: Option<&Path>, building: impl FnOnce(&Path)) -> Result<Index, IndexError> {
    let nixpkgs = resolve(nixpkgs)?;
    let cache = cache_file(&nixpkgs);
    if let Some(cached) = cache.as_deref().and_then(read_cache).filter(|c| c.nixpkgs == nixpkgs) {
        return Ok(Index {
            nixpkgs,
            packages: cached.packages,
            built: None,
        });
    }

    building(&nixpkgs);
    let (packages, failed) = build(&nixpkgs)?;
    let mut cached = Cached {
        version: Cached::VERSION,
        nixpkgs,
        packages,
    };
    let uncached = cache.and_then(|path| {
        let result = write_cache(&path, &cached);
        result.err().map(|source| IndexError::Cache { path, source })
    });
    Ok(Index {
        nixpkgs: std::mem::take(&mut cached.nixpkgs),
        packages: cached.packages,
        built: Some(Built { failed, uncached }),
    })
}

/// The real path of a nixpkgs, `<nixpkgs>` included, so that a channel
/// update means a different index.
fn resolve(nixpkgs: Option<&Path>) -> Result<PathBuf, IndexError> {
    let path = match nixpkgs {
        Some(path) => path.to_owned(),
        None => {
            let output = Nix::new(None, None).eval_expr("toString <nixpkgs>")?;
            PathBuf::from(serde_json::from_slice::<String>(&output).map_err(NixError::from)?)
        }
    };
    std::fs::canonicalize(&path).map_err(|source| IndexError::Nixpkgs { path, source })
}

fn build(nixpkgs: &Path) -> Result<(Vec<Package>, usize), NixError> {
    let dir = nix::materialize(FILES)?;
    let entry = dir.path().join("cli/search.nix");
    let nix = Nix::new(Some(nixpkgs.to_owned()), None);
    let names: Vec<String> = serde_json::from_slice(&nix.eval(&entry, &[])?)?;
    let results = nix.eval_pooled::<String, Vec<Package>>(&entry, "names", &names, BATCHES, jobs());
    let failed = results.iter().filter(|(_, r)| r.is_err()).count();
    let mut packages: Vec<Package> = results.into_iter().filter_map(|(_, r)| r.ok()).flatten().collect();
    packages.sort_by(|a, b| a.attr.cmp(&b.attr));
    Ok((packages, failed))
}

/// Parallel evaluations that fit in the available memory.
fn jobs() -> usize {
    let available = std::fs::read_to_string("/proc/meminfo").ok().and_then(|info| {
        let line = info.lines().find(|l| l.starts_with("MemAvailable:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kib << 10)
    });
    let by_memory = available.map_or(2, |bytes| usize::try_from(bytes / MEMORY_PER_JOB).unwrap_or(usize::MAX));
    by_memory.clamp(1, nix::default_jobs())
}

fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cache")))?;
    Some(base.join("lightnix/search"))
}

/// Store paths never change, so their index is cached; other trees (a git
/// checkout given with `--nixpkgs`) are indexed every time.
fn cache_file(nixpkgs: &Path) -> Option<PathBuf> {
    let key = nixpkgs.strip_prefix("/nix/store").ok()?.to_str()?.replace('/', "_");
    Some(cache_dir()?.join(format!("{key}.json")))
}

fn read_cache(path: &Path) -> Option<Cached> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<Cached>(&bytes)
        .ok()
        .filter(|c| c.version == Cached::VERSION)
}

fn write_cache(path: &Path, cached: &Cached) -> std::io::Result<()> {
    let dir = path.parent().expect("cache files are in a directory");
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(std::io::BufWriter::new(&mut file), cached)?;
    file.persist(path)?;
    prune(dir);
    Ok(())
}

/// Removes all but the newest [`KEEP`] indexes.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut indexes: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    indexes.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in indexes.into_iter().skip(KEEP) {
        let _ = std::fs::remove_file(path);
    }
}
