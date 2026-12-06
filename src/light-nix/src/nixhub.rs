//! nixhub.io's index of the versions nixpkgs has had, and the revisions that
//! have them. It is asked only when a version is pinned (`lnix install`,
//! `lnix update`); builds use what lnix.lock says.

use std::time::Duration;

use serde::Deserialize;

/// Set to use another server with nixhub.io's API.
pub const URL_VARIABLE: &str = "LNIX_NIXHUB_URL";
const DEFAULT_URL: &str = "https://search.devbox.sh";

#[derive(Debug, thiserror::Error)]
pub enum NixhubError {
    #[error("asking nixhub.io ({url}) for the versions of `{name}` failed: {message}")]
    Request { name: String, url: String, message: String },
}

/// The versions of a package, newest first.
#[derive(Debug, Clone, Deserialize)]
pub struct Package {
    /// nixhub.io's name for the package and the ones it groups with it:
    /// `python` for python3 and python314.
    pub name: String,
    #[serde(default)]
    pub releases: Vec<Release>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub version: String,
    #[serde(default)]
    pub platforms: Vec<Platform>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Platform {
    /// e.g. `x86_64-linux`
    pub system: String,
    pub attribute_path: String,
    /// The nixpkgs revision.
    pub commit_hash: String,
}

/// The versions nixhub.io knows of `name`, or `None` if it does not know the
/// package.
pub fn package(name: &str) -> Result<Option<Package>, NixhubError> {
    let base = std::env::var(URL_VARIABLE).unwrap_or_else(|_| DEFAULT_URL.to_owned());
    let url = format!("{}/v2/pkg", base.trim_end_matches('/'));
    let error = |message: String| NixhubError::Request {
        name: name.to_owned(),
        url: url.clone(),
        message,
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .user_agent(concat!("lnix/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    match agent.get(&url).query("name", name).call() {
        Ok(mut response) => response
            .body_mut()
            .read_json()
            .map(Some)
            .map_err(|e| error(e.to_string())),
        Err(ureq::Error::StatusCode(404)) => Ok(None),
        Err(e) => Err(error(e.to_string())),
    }
}
