//! Running `nix-instantiate`, including batched evaluations that survive
//! uncatchable errors.
//!
//! Some evaluation errors (undefined variables, infinite recursion, type
//! errors) cannot be caught inside Nix and abort the whole evaluation. Batches
//! are therefore evaluated in separate processes, and a failing batch is
//! bisected until the culprit is isolated, so one broken item costs only its
//! own result.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(Debug, thiserror::Error)]
pub enum NixError {
    #[error("failed to run {program}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("nix evaluation failed: {0}")]
    Eval(String),
    #[error("unexpected evaluation result")]
    Decode(#[from] serde_json::Error),
    #[error("expected {expected} results from a batch, got {got}")]
    BatchSize { expected: usize, got: usize },
}

impl NixError {
    /// For `map_err` on running `command`.
    pub fn spawn(command: &Command) -> impl FnOnce(std::io::Error) -> NixError + use<> {
        let program = command.get_program().to_string_lossy().into_owned();
        move |source| {
            let source = if source.kind() == std::io::ErrorKind::NotFound {
                std::io::Error::new(source.kind(), format!("{program} is not installed; is this NixOS?"))
            } else {
                source
            };
            NixError::Spawn { program, source }
        }
    }
}

/// An argument of an evaluated function.
#[derive(Debug, Clone, Copy)]
pub enum Arg<'a> {
    Path(&'a Path),
    Str(&'a str),
}

#[derive(Debug)]
pub struct Nix {
    /// nixpkgs source tree; `<nixpkgs>` when `None`.
    pub nixpkgs: Option<PathBuf>,
    /// `builtins.currentSystem` when `None`.
    pub system: Option<String>,
    calls: AtomicUsize,
}

impl Nix {
    pub fn new(nixpkgs: Option<PathBuf>, system: Option<String>) -> Self {
        Self {
            nixpkgs,
            system,
            calls: AtomicUsize::new(0),
        }
    }

    /// Number of `nix-instantiate` processes run so far.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    /// Evaluates `entry` (a function taking `nixpkgs`, `system` and `args`)
    /// strictly to JSON.
    pub fn eval(&self, entry: &Path, args: &[(&str, &Path)]) -> Result<Vec<u8>, NixError> {
        let args: Vec<_> = args.iter().map(|&(name, path)| (name, Arg::Path(path))).collect();
        self.eval_with(entry, &args)
    }

    pub fn eval_with(&self, entry: &Path, args: &[(&str, Arg)]) -> Result<Vec<u8>, NixError> {
        self.eval_with_options(entry, args, &[])
    }

    /// [`Nix::eval_with`] with more options for nix-instantiate.
    pub fn eval_with_options(&self, entry: &Path, args: &[(&str, Arg)], options: &[&str]) -> Result<Vec<u8>, NixError> {
        let mut command = instantiate();
        command.args(options);
        command.args(["--eval", "--strict", "--json"]).arg(entry);
        if let Some(nixpkgs) = &self.nixpkgs {
            command.args(["--arg", "nixpkgs", &nix_path_expr(&std::path::absolute(nixpkgs)?)]);
        }
        if let Some(system) = &self.system {
            command.args(["--argstr", "system", system]);
        }
        for (name, arg) in args {
            match arg {
                Arg::Path(path) => command.args(["--arg", name, &nix_path_expr(&std::path::absolute(path)?)]),
                Arg::Str(value) => command.args(["--argstr", name, value]),
            };
        }
        self.run(command)
    }

    /// Evaluates a standalone expression strictly to JSON.
    pub fn eval_expr(&self, expr: &str) -> Result<Vec<u8>, NixError> {
        let mut command = instantiate();
        command.args(["--eval", "--strict", "--json", "--expr", expr]);
        self.run(command)
    }

    /// [`Nix::eval_expr`] for fetching sources: what it fetches is written to
    /// the store, where other processes find it (`--eval` alone only reads
    /// the store, so a fetched path may exist for that evaluation only), and
    /// the experimental features of flakes, such as `builtins.fetchTree`, are
    /// on.
    pub fn fetch_expr(&self, expr: &str) -> Result<Vec<u8>, NixError> {
        let mut command = Command::new("nix-instantiate");
        command.args(["--extra-experimental-features", "nix-command flakes", "--read-write-mode"]);
        command.args(["--eval", "--strict", "--json", "--expr", expr]);
        self.run(command)
    }

    fn run(&self, mut command: Command) -> Result<Vec<u8>, NixError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let output = command.output().map_err(NixError::spawn(&command))?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(NixError::Eval(last_error_line(&output.stderr)))
        }
    }

    /// Evaluates `entry` once per batch of `items`, passing the batch as a
    /// JSON file in the argument `arg`; `entry` must return one result per
    /// item, in order. Batches run in up to `jobs` parallel processes.
    pub fn eval_batched<I, O>(
        &self,
        entry: &Path,
        arg: &str,
        items: &[I],
        jobs: usize,
    ) -> Vec<(I, Result<O, String>)>
    where
        I: Serialize + Clone + Send + Sync,
        O: DeserializeOwned + Send,
    {
        self.eval_pooled(entry, arg, items, jobs, jobs)
    }

    /// [`Nix::eval_batched`] with `batches` batches, more than `jobs` when
    /// each process should hold less in memory. Items are dealt out in
    /// turn, so neighbouring items land in different batches.
    pub fn eval_pooled<I, O>(
        &self,
        entry: &Path,
        arg: &str,
        items: &[I],
        batches: usize,
        jobs: usize,
    ) -> Vec<(I, Result<O, String>)>
    where
        I: Serialize + Clone + Send + Sync,
        O: DeserializeOwned + Send,
    {
        if items.is_empty() {
            return Vec::new();
        }
        let batches = batches.clamp(1, items.len());
        let chunks: Vec<Vec<I>> = (0..batches)
            .map(|i| items.iter().skip(i).step_by(batches).cloned().collect())
            .collect();
        let next = AtomicUsize::new(0);
        let mut results: Vec<_> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..jobs.clamp(1, batches))
                .map(|_| {
                    scope.spawn(|| {
                        let mut done = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let Some(chunk) = chunks.get(i) else { break done };
                            done.push((i, self.eval_bisecting(entry, arg, chunk)));
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().expect("evaluation thread panicked"))
                .collect()
        });
        results.sort_by_key(|(i, _)| *i);
        results.into_iter().flat_map(|(_, r)| r).collect()
    }

    fn eval_bisecting<I, O>(&self, entry: &Path, arg: &str, items: &[I]) -> Vec<(I, Result<O, String>)>
    where
        I: Serialize + Clone,
        O: DeserializeOwned,
    {
        let attempt = || -> Result<Vec<O>, NixError> {
            let dir = entry.parent().unwrap_or(Path::new("."));
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(&mut file, items)?;
            file.flush()?;
            let results: Vec<O> = serde_json::from_slice(&self.eval(entry, &[(arg, file.path())])?)?;
            if results.len() != items.len() {
                return Err(NixError::BatchSize {
                    expected: items.len(),
                    got: results.len(),
                });
            }
            Ok(results)
        };
        match attempt() {
            Ok(results) => items.iter().cloned().zip(results.into_iter().map(Ok)).collect(),
            Err(error) if items.len() == 1 => vec![(items[0].clone(), Err(error.to_string()))],
            Err(_) => {
                let (left, right) = items.split_at(items.len() / 2);
                let mut results = self.eval_bisecting(entry, arg, left);
                results.extend(self.eval_bisecting(entry, arg, right));
                results
            }
        }
    }
}

/// `nix-instantiate`, able to read flakes (`builtins.getFlake`) for the
/// configurations that are flakes.
pub fn instantiate() -> Command {
    let mut command = Command::new("nix-instantiate");
    command.args(["--extra-experimental-features", "nix-command flakes"]);
    command
}

/// Default parallelism: each evaluation holds a full NixOS evaluation in
/// memory (~0.7 GB), so this is also a memory bound.
pub fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get()).min(8)
}

/// Writes embedded Nix files into a temporary directory, keeping their
/// relative layout so that relative imports between them keep working.
pub fn materialize(files: &[(&str, &str)]) -> std::io::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    for (path, contents) in files {
        let target = dir.path().join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, contents)?;
    }
    Ok(dir)
}

/// A Nix expression for an absolute path that survives spaces and quotes.
pub fn nix_path_expr(path: &Path) -> String {
    format!("/. + {}", nix_string(&path.to_string_lossy()))
}

/// A Nix string literal.
pub fn nix_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"").replace("${", "\\${");
    format!("\"{escaped}\"")
}

pub fn last_error_line(stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    stderr
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("error: "))
        .map(str::to_owned)
        .unwrap_or_else(|| stderr.trim().lines().last().unwrap_or("unknown error").to_owned())
}
