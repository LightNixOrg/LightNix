//! Verifies recipe candidates by evaluating NixOS with each one enabled
//! (`nix/recipes/verify.nix`).

use std::collections::HashMap;
use std::path::PathBuf;

use light_nix_core::recipe::{Candidate, Verification};

use crate::nix::{self, Nix, NixError};

const FILES: &[(&str, &str)] = &[("recipes/verify.nix", include_str!("../../../nix/recipes/verify.nix"))];

#[derive(Debug, Clone)]
pub struct Verifier {
    /// nixpkgs source tree; `<nixpkgs>` when `None`. Must be the one the
    /// schema IR was extracted from.
    pub nixpkgs: Option<PathBuf>,
    pub system: Option<String>,
    pub jobs: usize,
}

impl Default for Verifier {
    fn default() -> Self {
        Self {
            nixpkgs: None,
            system: None,
            jobs: nix::default_jobs(),
        }
    }
}

pub struct Verified {
    pub results: HashMap<Candidate, Result<Verification, String>>,
    pub nix_calls: usize,
}

impl Verifier {
    pub fn verify(&self, candidates: &[Candidate]) -> Result<Verified, NixError> {
        let dir = nix::materialize(FILES)?;
        let entry = dir.path().join("recipes/verify.nix");
        let nix = Nix::new(self.nixpkgs.clone(), self.system.clone());
        let results = nix
            .eval_batched(&entry, "candidatesFile", candidates, self.jobs)
            .into_iter()
            .collect();
        Ok(Verified {
            results,
            nix_calls: nix.calls(),
        })
    }
}
