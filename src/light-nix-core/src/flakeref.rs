//! Flakes as `lnix install` takes them, to install one as a whole:
//! `github:bea4dev/ShojiWM`, `https://github.com/bea4dev/ShojiWM`,
//! `bea4dev/ShojiWM` or a local directory; `...#name` installs one package
//! of it instead. Package attribute paths of nixpkgs never have `:` or `/`.

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlakeRef {
    /// The flake reference for lightnix.toml.
    pub url: String,
    /// The name of the input it becomes, after its repository.
    pub name: String,
    /// The package of `...#name`, if one is asked for.
    pub package: Option<String>,
}

/// Whether `arg` names a flake rather than a package.
pub fn is_flake(arg: &str) -> bool {
    let reference = arg.split_once('#').map_or(arg, |(r, _)| r);
    reference.contains(':') || reference.contains('/') || reference == "." || reference == ".."
}

/// The flake `arg` names; relative paths are taken from `cwd`. `None` when
/// it is not a flake (see [`is_flake`]).
pub fn parse(arg: &str, cwd: &Path) -> Option<FlakeRef> {
    if !is_flake(arg) {
        return None;
    }
    let (reference, package) = match arg.split_once('#') {
        Some((r, p)) => (r, (!p.is_empty()).then(|| p.to_owned())),
        None => (arg, None),
    };
    let reference = reference.trim_end_matches('/');
    let (url, segments) = normalize(reference, cwd);
    Some(FlakeRef {
        name: name(&segments),
        url,
        package,
    })
}

/// The flake reference to write, and the path segments that name it
/// (owner, repository).
fn normalize(reference: &str, cwd: &Path) -> (String, Vec<String>) {
    let segments = |path: &str| -> Vec<String> {
        path.split(['?', '#']).next().unwrap_or("").split('/').filter(|s| !s.is_empty()).map(str::to_owned).collect()
    };
    for (scheme, host) in [("github", "github.com"), ("gitlab", "gitlab.com")] {
        for prefix in [format!("https://{host}/"), format!("http://{host}/"), format!("https://www.{host}/")] {
            if let Some(rest) = reference.strip_prefix(&prefix) {
                let mut parts = segments(rest);
                if let Some(repo) = parts.get_mut(1) {
                    *repo = repo.trim_end_matches(".git").to_owned();
                }
                // `/tree/<branch>` of the web page is the branch.
                let url = match parts.as_slice() {
                    [owner, repo, tree, rest @ ..] if tree == "tree" && !rest.is_empty() => {
                        format!("{scheme}:{owner}/{repo}/{}", rest.join("/"))
                    }
                    [owner, repo, ..] => format!("{scheme}:{owner}/{repo}"),
                    _ => reference.to_owned(),
                };
                return (url, parts.into_iter().take(2).collect());
            }
        }
    }
    if let Some((scheme, rest)) = reference.split_once(':')
        && !scheme.contains('/')
    {
        let url = match scheme {
            "http" | "https" if !is_archive(rest) => format!("git+{reference}"),
            _ => reference.to_owned(),
        };
        let path = match scheme {
            "github" | "gitlab" | "sourcehut" => {
                let parts = segments(rest);
                parts.into_iter().take(2).collect()
            }
            _ => {
                let mut parts = segments(rest.trim_start_matches("//"));
                // An archive or repository by its file name; the host is not
                // an owner.
                if scheme.ends_with("http") || scheme.ends_with("https") || scheme.ends_with("ssh") {
                    parts.drain(..1.min(parts.len()));
                }
                let last = parts.pop().map(|s| strip_archive(s.trim_end_matches(".git")).to_owned());
                parts.into_iter().rev().take(1).chain(last).collect::<Vec<_>>()
            }
        };
        return (url, path);
    }
    // `owner/repo` is a GitHub repository, unless there is such a directory.
    let local = cwd.join(reference);
    let shorthand = reference.split('/').count() == 2
        && !reference.starts_with('.')
        && reference.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
    if shorthand && !local.join("flake.nix").exists() {
        return (format!("github:{reference}"), segments(reference));
    }
    let absolute = if Path::new(reference).is_absolute() {
        Path::new(reference).to_owned()
    } else {
        local
    };
    let absolute = absolute.canonicalize().unwrap_or(absolute);
    let text = absolute.to_string_lossy().into_owned();
    let mut parts = segments(&text);
    let last = parts.pop();
    (format!("path:{text}"), parts.pop().into_iter().chain(last).collect())
}

const ARCHIVES: [&str; 5] = [".tar.gz", ".tgz", ".tar.xz", ".tar.zst", ".zip"];

fn is_archive(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    ARCHIVES.iter().any(|ext| path.ends_with(ext))
}

fn strip_archive(name: &str) -> &str {
    ARCHIVES.iter().find_map(|ext| name.strip_suffix(ext)).unwrap_or(name)
}

/// The input name for a flake from `[owner, repository]`: the repository,
/// lowercase and without a `-nix` or `-flake` suffix, or the owner where
/// that leaves only "nix" (catppuccin/nix).
fn name(segments: &[String]) -> String {
    let clean = |s: &str| -> String {
        let lower = s.to_lowercase();
        let mut name = lower.as_str();
        for suffix in [".nix", "-nix", "_nix", ".flake", "-flake", "_flake"] {
            name = name.strip_suffix(suffix).unwrap_or(name);
        }
        let name: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect();
        name.trim_matches('-').to_owned()
    };
    let generic = |name: &str| name.is_empty() || ["nix", "flake", "nixos", "default"].contains(&name);
    let repo = segments.last().map(|s| clean(s)).unwrap_or_default();
    if !generic(&repo) {
        return repo;
    }
    let owner = segments.iter().rev().nth(1).map(|s| clean(s)).unwrap_or_default();
    if !generic(&owner) { owner } else { "flake".to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arg: &str) -> (String, String, Option<String>) {
        let r = parse(arg, Path::new("/nonexistent")).expect(arg);
        (r.url, r.name, r.package)
    }

    #[test]
    fn packages_are_not_flakes() {
        for arg in ["firefox", "kdePackages.dolphin", "nodejs@22", "ags#agsFull", "shojiwm#"] {
            assert!(!is_flake(arg), "{arg}");
        }
    }

    #[test]
    fn github() {
        let shoji = ("github:bea4dev/ShojiWM".to_owned(), "shojiwm".to_owned(), None);
        assert_eq!(parsed("github:bea4dev/ShojiWM"), shoji);
        assert_eq!(parsed("bea4dev/ShojiWM"), shoji);
        assert_eq!(parsed("https://github.com/bea4dev/ShojiWM"), shoji);
        assert_eq!(parsed("https://github.com/bea4dev/ShojiWM.git/"), shoji);
        assert_eq!(
            parsed("https://github.com/hyprwm/Hyprland/tree/v0.50.0"),
            ("github:hyprwm/Hyprland/v0.50.0".into(), "hyprland".into(), None)
        );
        assert_eq!(
            parsed("github:aylur/ags#agsFull"),
            ("github:aylur/ags".into(), "ags".into(), Some("agsFull".into()))
        );
    }

    #[test]
    fn names() {
        assert_eq!(parsed("github:catppuccin/nix").1, "catppuccin");
        assert_eq!(parsed("github:Gerg-L/spicetify-nix").1, "spicetify");
        assert_eq!(parsed("github:nix-community/nix-index-database").1, "nix-index-database");
        assert_eq!(parsed("github:0xc000022070/zen-browser-flake").1, "zen-browser");
        assert_eq!(parsed("gitlab:foo/bar.nix?ref=main").1, "bar");
    }

    #[test]
    fn other_urls() {
        assert_eq!(
            parsed("https://codeberg.org/someone/tool.git"),
            ("git+https://codeberg.org/someone/tool.git".into(), "tool".into(), None)
        );
        assert_eq!(
            parsed("https://example.org/releases/thing-1.0.tar.gz"),
            ("https://example.org/releases/thing-1.0.tar.gz".into(), "thing-1-0".into(), None)
        );
        assert_eq!(
            parsed("git+https://git.sr.ht/~user/project?ref=dev"),
            ("git+https://git.sr.ht/~user/project?ref=dev".into(), "project".into(), None)
        );
    }

    #[test]
    fn paths() {
        assert_eq!(
            parsed("/home/me/src/ShojiWM"),
            ("path:/home/me/src/ShojiWM".into(), "shojiwm".into(), None)
        );
        assert_eq!(parsed("path:/home/me/src/my-flake").1, "my");
    }
}
