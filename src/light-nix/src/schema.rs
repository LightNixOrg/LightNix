//! Runs the Nix-side extractor (`nix/schema/*.nix`) and resolves deferred
//! submodules.
//!
//! Some evaluation errors (undefined variables, infinite recursion) cannot be
//! caught inside Nix and abort the whole evaluation. The extractor therefore
//! only forces what the nixpkgs manual build forces, and defers everything
//! else. Deferred submodules are evaluated here in batches, in separate
//! processes; a failing batch is bisected until the culprit is isolated, so
//! one broken module costs only its own submodule.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use light_nix_core::schema::raw::{Origin, RawDeferred, RawDocument, RawType};

const EXTRACT_NIX: &str = include_str!("../../../nix/schema/extract.nix");
const NIXOS_NIX: &str = include_str!("../../../nix/schema/nixos.nix");

#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    #[error("failed to run nix-instantiate")]
    Spawn(#[source] std::io::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("nix evaluation failed: {0}")]
    Eval(String),
    #[error("unexpected extractor output")]
    Decode(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct Extractor {
    /// nixpkgs source tree; `<nixpkgs>` when `None`.
    pub nixpkgs: Option<PathBuf>,
    /// `builtins.currentSystem` when `None`.
    pub system: Option<String>,
    /// Parallel evaluations. Each one holds a full NixOS evaluation in memory
    /// (~0.7 GB), so this is also a memory bound.
    pub jobs: usize,
    /// Deferred submodules can contain deferred submodules; this bounds the
    /// number of resolution rounds.
    pub max_rounds: usize,
}

impl Default for Extractor {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            nixpkgs: None,
            system: None,
            jobs: cores.min(8),
            max_rounds: 10,
        }
    }
}

#[derive(Debug)]
pub struct Extraction {
    pub document: RawDocument,
    pub report: ExtractReport,
}

#[derive(Debug, Default)]
pub struct ExtractReport {
    pub rounds: usize,
    pub resolved: usize,
    pub failed: Vec<(Origin, String)>,
    /// Deferred origins still left after `max_rounds`.
    pub unresolved: usize,
    pub nix_calls: usize,
}

impl Extractor {
    pub fn extract_nixos(&self) -> Result<Extraction, ExtractError> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("extract.nix"), EXTRACT_NIX)?;
        let entry = dir.path().join("nixos.nix");
        std::fs::write(&entry, NIXOS_NIX)?;

        let calls = AtomicUsize::new(0);
        let mut document: RawDocument = serde_json::from_slice(&self.eval(&entry, None, &calls)?)?;
        let mut report = ExtractReport::default();

        while report.rounds < self.max_rounds {
            let origins = document.deferred_origins();
            if origins.is_empty() {
                break;
            }
            report.rounds += 1;
            let results = self.resolve_all(&entry, dir.path(), &origins, &calls);
            for (origin, result) in &results {
                match result {
                    Ok(_) => report.resolved += 1,
                    Err(message) => report.failed.push((origin.clone(), message.clone())),
                }
            }
            document.apply_deferred(&results);
        }
        report.unresolved = document.deferred_origins().len();
        report.nix_calls = calls.into_inner();
        Ok(Extraction { document, report })
    }

    fn resolve_all(
        &self,
        entry: &Path,
        dir: &Path,
        origins: &[Origin],
        calls: &AtomicUsize,
    ) -> HashMap<Origin, Result<RawType, String>> {
        let jobs = self.jobs.clamp(1, origins.len());
        let chunks: Vec<Vec<Origin>> = (0..jobs)
            .map(|i| origins.iter().skip(i).step_by(jobs).cloned().collect())
            .collect();
        std::thread::scope(|scope| {
            let handles: Vec<_> = chunks
                .iter()
                .map(|chunk| scope.spawn(|| self.resolve(entry, dir, chunk, calls)))
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().expect("resolver thread panicked"))
                .collect()
        })
    }

    /// Evaluates `origins` in one process, bisecting on failure.
    fn resolve(
        &self,
        entry: &Path,
        dir: &Path,
        origins: &[Origin],
        calls: &AtomicUsize,
    ) -> HashMap<Origin, Result<RawType, String>> {
        let attempt = || -> Result<Vec<RawDeferred>, ExtractError> {
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(&mut file, origins)?;
            file.flush()?;
            let output = self.eval(entry, Some(file.path()), calls)?;
            Ok(serde_json::from_slice(&output)?)
        };
        match attempt() {
            Ok(results) => results
                .into_iter()
                .map(|result| (result.origin, Ok(result.ty)))
                .collect(),
            Err(error) if origins.len() == 1 => {
                HashMap::from([(origins[0].clone(), Err(error.to_string()))])
            }
            Err(_) => {
                let (left, right) = origins.split_at(origins.len() / 2);
                let mut results = self.resolve(entry, dir, left, calls);
                results.extend(self.resolve(entry, dir, right, calls));
                results
            }
        }
    }

    fn eval(
        &self,
        entry: &Path,
        deferred_file: Option<&Path>,
        calls: &AtomicUsize,
    ) -> Result<Vec<u8>, ExtractError> {
        calls.fetch_add(1, Ordering::Relaxed);
        let mut command = Command::new("nix-instantiate");
        command.args(["--eval", "--strict", "--json"]).arg(entry);
        if let Some(nixpkgs) = &self.nixpkgs {
            command.args(["--arg", "nixpkgs", &nix_path_expr(&std::path::absolute(nixpkgs)?)]);
        }
        if let Some(system) = &self.system {
            command.args(["--argstr", "system", system]);
        }
        if let Some(file) = deferred_file {
            command.args(["--arg", "deferredFile", &nix_path_expr(file)]);
        }
        let output = command.output().map_err(ExtractError::Spawn)?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(ExtractError::Eval(last_error_line(&output.stderr)))
        }
    }
}

/// A Nix expression for an absolute path that survives spaces and quotes.
fn nix_path_expr(path: &Path) -> String {
    let escaped = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    format!("/. + \"{escaped}\"")
}

fn last_error_line(stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    stderr
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("error: "))
        .map(str::to_owned)
        .unwrap_or_else(|| stderr.trim().lines().last().unwrap_or("unknown error").to_owned())
}
