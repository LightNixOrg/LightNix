//! Runs the Nix-side extractor (`nix/schema/*.nix`) and resolves deferred
//! submodules.
//!
//! The extractor only forces what the nixpkgs manual build forces, since
//! other parts of the option tree may fail in ways Nix cannot catch, and
//! defers everything else. Deferred submodules are evaluated here with
//! [`Nix::eval_batched`], so one broken module costs only its own submodule.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use light_nix_core::schema::raw::{Origin, RawDeferred, RawDocument, RawType};

use crate::nix::{self, Nix, NixError};

const FILES: &[(&str, &str)] = &[
    ("schema/extract.nix", include_str!("../../../nix/schema/extract.nix")),
    ("schema/nixos.nix", include_str!("../../../nix/schema/nixos.nix")),
    ("nixos/options.nix", include_str!("../../../nix/nixos/options.nix")),
    ("schema/home.nix", include_str!("../../../nix/schema/home.nix")),
    ("home/modules.nix", include_str!("../../../nix/home/modules.nix")),
    ("home/options.nix", include_str!("../../../nix/home/options.nix")),
    ("lib/options.nix", include_str!("../../../nix/lib/options.nix")),
    ("lib/scopes.nix", include_str!("../../../nix/lib/scopes.nix")),
    ("schema/project.nix", include_str!("../../../nix/schema/project.nix")),
    ("project/eval.nix", include_str!("../../../nix/project/eval.nix")),
    ("project/module.nix", include_str!("../../../nix/project/module.nix")),
    ("project/options.nix", include_str!("../../../nix/project/options.nix")),
    ("lib/decode.nix", include_str!("../../../nix/lib/decode.nix")),
    ("lib/hints.toml", include_str!("../../../nix/lib/hints.toml")),
];

#[derive(Debug, Clone)]
pub struct Extractor {
    /// nixpkgs source tree; `<nixpkgs>` when `None`.
    pub nixpkgs: Option<PathBuf>,
    /// `builtins.currentSystem` when `None`.
    pub system: Option<String>,
    /// A configuration.nix (or home.nix) whose imports declare options too;
    /// it must import the LightNix library. Without it, the schema has NixOS
    /// (or home-manager) and LightNix options only.
    pub configuration: Option<PathBuf>,
    /// home-manager source tree, for [`Extractor::extract_home`];
    /// `<home-manager>` when `None`.
    pub home_manager: Option<PathBuf>,
    /// Parallel evaluations; see [`nix::default_jobs`].
    pub jobs: usize,
    /// Deferred submodules can contain deferred submodules; this bounds the
    /// number of resolution rounds.
    pub max_rounds: usize,
}

impl Default for Extractor {
    fn default() -> Self {
        Self {
            nixpkgs: None,
            system: None,
            configuration: None,
            home_manager: None,
            jobs: nix::default_jobs(),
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
    pub fn extract_nixos(&self) -> Result<Extraction, NixError> {
        let configuration = self.configuration.as_deref().map(|path| ("configuration", path));
        self.extract("nixos.nix", configuration.as_slice())
    }

    /// The options of home-manager.
    pub fn extract_home(&self) -> Result<Extraction, NixError> {
        let mut args = Vec::new();
        if let Some(path) = &self.configuration {
            args.push(("configuration", path.as_path()));
        }
        if let Some(path) = &self.home_manager {
            args.push(("homeManager", path.as_path()));
        }
        self.extract("home.nix", &args)
    }

    /// The options of a project's development shell; `configuration` does
    /// not apply.
    pub fn extract_project(&self) -> Result<Extraction, NixError> {
        self.extract("project.nix", &[])
    }

    /// Extracts with `schema/<entry>`, passing it `args` besides nixpkgs and
    /// system.
    fn extract(&self, entry: &str, args: &[(&str, &Path)]) -> Result<Extraction, NixError> {
        let dir = nix::materialize(FILES)?;
        let mut entry = dir.path().join("schema").join(entry);
        if !args.is_empty() {
            // An entry with the arguments built in, since batched evaluations
            // pass only the batch.
            let mut given = String::new();
            for (name, path) in args {
                given += &format!("{name} = {}; ", nix::nix_path_expr(&std::path::absolute(path)?));
            }
            let wrapper = format!(
                "{{ ... }}@args: import ./{} (args // {{ {given}}})\n",
                entry.file_name().expect("a file").to_string_lossy()
            );
            entry = dir.path().join("schema/with-args.nix");
            std::fs::write(&entry, wrapper)?;
        }
        let nix = Nix::new(self.nixpkgs.clone(), self.system.clone());

        let mut document: RawDocument = serde_json::from_slice(&nix.eval(&entry, &[])?)?;
        let mut report = ExtractReport::default();

        while report.rounds < self.max_rounds {
            let origins = document.deferred_origins();
            if origins.is_empty() {
                break;
            }
            report.rounds += 1;
            let results: HashMap<Origin, Result<RawType, String>> = nix
                .eval_batched::<Origin, RawDeferred>(&entry, "deferredFile", &origins, self.jobs)
                .into_iter()
                .map(|(origin, result)| (origin, result.map(|deferred| deferred.ty)))
                .collect();
            for (origin, result) in &results {
                match result {
                    Ok(_) => report.resolved += 1,
                    Err(message) => report.failed.push((origin.clone(), message.clone())),
                }
            }
            document.apply_deferred(&results);
        }
        report.unresolved = document.deferred_origins().len();
        report.nix_calls = nix.calls();
        Ok(Extraction { document, report })
    }
}
