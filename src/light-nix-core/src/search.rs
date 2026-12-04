//! Searching the packages of a nixpkgs (`lnix search`): the index entries
//! `nix/cli/search.nix` produces, and how they are matched and ranked.

use serde::{Deserialize, Serialize};

/// A package in the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    /// Attribute path, e.g. `firefox` or `kdePackages.kate`.
    pub attr: String,
    pub pname: String,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// `meta.mainProgram`
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub program: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unfree: bool,
}

/// The package at attribute path `attr`; `packages` must be sorted by
/// attribute path, as indexes are.
pub fn find<'a>(packages: &'a [Package], attr: &str) -> Option<&'a Package> {
    let i = packages.binary_search_by(|p| p.attr.as_str().cmp(attr)).ok()?;
    Some(&packages[i])
}

/// Packages matching every term (case-insensitive, in the attribute path,
/// name, main program or description), best first: names before
/// descriptions, top-level attributes before those in package sets, shorter
/// names first.
pub fn search<'a>(packages: &'a [Package], terms: &[String]) -> Vec<&'a Package> {
    let terms: Vec<String> = terms
        .iter()
        .flat_map(|t| t.split_whitespace())
        .map(str::to_lowercase)
        .collect();
    if terms.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<(i32, &Package)> = packages
        .iter()
        .filter_map(|package| {
            let fields = Fields::of(package);
            let mut total = 0;
            for term in &terms {
                total += fields.score(term)?;
            }
            // The package without its wrapper, rarely the one to install.
            let unwrapped = if fields.name.ends_with("-unwrapped") { 20 } else { 0 };
            Some((total - nesting(&package.attr) - unwrapped, package))
        })
        .collect();
    hits.sort_by(|(a, p), (b, q)| b.cmp(a).then(p.attr.len().cmp(&q.attr.len())).then(p.attr.cmp(&q.attr)));
    hits.into_iter().map(|(_, package)| package).collect()
}

/// What to offer in place of a name that is not in nixpkgs.
#[derive(Debug, PartialEq, Eq)]
pub struct Alternatives {
    /// Attribute paths, best first.
    pub attrs: Vec<String>,
    /// The search that found them: the name, or its first words when the
    /// whole name finds nothing.
    pub query: String,
    /// Packages the search finds, of which `attrs` shows some.
    pub matches: usize,
}

/// Up to `limit` packages to offer in place of `name`: those whose names
/// match it (`ripgrep` for `rg`, `obs-studio` for `obs`), then `close`
/// spellings of it (`firefox` for `firefxo`), then packages whose
/// descriptions mention it. A name that finds nothing is searched for
/// without its last words (`vscode` for `vscode-insiders`).
pub fn alternatives(packages: &[Package], name: &str, close: &[&str], limit: usize) -> Alternatives {
    let words: Vec<String> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    let queries = std::iter::once(vec![name.to_lowercase()]).chain((1..words.len()).rev().map(|n| words[..n].to_vec()));
    let (terms, found) = queries
        .map(|terms| {
            let found = search(packages, &terms);
            (terms, found)
        })
        .find(|(_, found)| !found.is_empty())
        .unwrap_or_default();
    // Name matches score above description matches (see `Fields::score`).
    let (by_name, by_description): (Vec<&Package>, Vec<&Package>) = found.iter().partition(|p| {
        let fields = Fields::of(p);
        terms.iter().all(|t| fields.score(t).is_some_and(|score| score >= 40))
    });
    let mut attrs: Vec<String> = Vec::new();
    let candidates = by_name
        .iter()
        .map(|p| p.attr.as_str())
        .chain(close.iter().copied())
        .chain(by_description.iter().map(|p| p.attr.as_str()));
    for attr in candidates {
        if attrs.len() == limit {
            break;
        }
        if !attrs.iter().any(|a| a == attr) {
            attrs.push(attr.to_owned());
        }
    }
    Alternatives {
        attrs,
        query: terms.join(" "),
        matches: found.len(),
    }
}

/// Package sets of a programming language, whose packages are libraries.
const LIBRARY_SETS: &[&str] = &[
    "akku", "chicken", "coq", "elm", "emacs", "haskell", "idris", "julia", "lua", "luajit", "node", "ocaml", "octave",
    "perl", "php", "python", "r", "rocq", "ruby", "sbcl", "texlive", "typst",
];

/// How much less a package in a package set ranks than a top-level one:
/// `kdePackages.kate` a little, `python313Packages.docker` (a library rather
/// than the program) more.
fn nesting(attr: &str) -> i32 {
    let Some((set, _)) = attr.split_once('.') else {
        return 0;
    };
    let depth = i32::try_from(attr.matches('.').count()).unwrap_or(i32::MAX);
    let language = set
        .find("Packages")
        .map(|i| set[..i].trim_end_matches(|c: char| c.is_ascii_digit() || c == '_'))
        .is_some_and(|language| LIBRARY_SETS.contains(&language));
    depth.saturating_mul(if language { 40 } else { 15 })
}

struct Fields {
    attr: String,
    /// The last attribute name: `kate` of `kdePackages.kate`.
    name: String,
    pname: String,
    program: String,
    description: String,
}

impl Fields {
    fn of(package: &Package) -> Self {
        let attr = package.attr.to_lowercase();
        let name = attr.rsplit('.').next().unwrap_or(&attr).to_owned();
        Self {
            name,
            attr,
            pname: package.pname.to_lowercase(),
            program: package.program.to_lowercase(),
            description: package.description.to_lowercase(),
        }
    }

    fn score(&self, term: &str) -> Option<i32> {
        let names = [&self.name, &self.pname, &self.program];
        let score = if self.attr == term || self.name == term {
            100
        } else if self.pname == term {
            90
        } else if self.program == term {
            85
        } else if names.iter().any(|n| whole_word(n, term)) {
            // `google-chrome` for `chrome`
            70
        } else if self.name.starts_with(term) || self.pname.starts_with(term) {
            // `chromedriver`
            60
        } else if names.iter().any(|n| at_word(n, term)) {
            50
        } else if self.attr.contains(term) || names.iter().any(|n| n.contains(term)) {
            40
        } else if at_word(&self.description, term) {
            20
        } else if self.description.contains(term) {
            10
        } else {
            return None;
        };
        Some(score)
    }
}

/// Whether `term` starts a word of `text`.
fn at_word(text: &str, term: &str) -> bool {
    text.match_indices(term)
        .any(|(i, _)| text[..i].chars().next_back().is_none_or(|c| !c.is_alphanumeric()))
}

/// Whether `term` is a word of `text`.
fn whole_word(text: &str, term: &str) -> bool {
    let boundary = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
    text.match_indices(term).any(|(i, _)| {
        boundary(text[..i].chars().next_back()) && boundary(text[i + term.len()..].chars().next())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(attr: &str, pname: &str, description: &str) -> Package {
        Package {
            attr: attr.to_owned(),
            pname: pname.to_owned(),
            version: "1.0".to_owned(),
            description: description.to_owned(),
            program: String::new(),
            unfree: false,
        }
    }

    fn attrs(found: Vec<&Package>) -> Vec<&str> {
        found.iter().map(|p| p.attr.as_str()).collect()
    }

    fn terms(terms: &[&str]) -> Vec<String> {
        terms.iter().map(|&t| t.to_owned()).collect()
    }

    #[test]
    fn ranks_names_before_descriptions() {
        let packages = [
            package("librewolf", "librewolf", "Fork of Firefox, focused on privacy"),
            package("firefox-esr", "firefox", "Web browser, extended support release"),
            package("firefox", "firefox", "Web browser built from Firefox source tree"),
            package(
                "passff-host",
                "passff-host",
                "Host app for the Firefox extension PassFF",
            ),
            package(
                "firefox-unwrapped",
                "firefox",
                "Web browser built from Firefox source tree",
            ),
        ];
        assert_eq!(
            attrs(search(&packages, &terms(&["firefox"]))),
            [
                "firefox",
                "firefox-esr",
                "firefox-unwrapped",
                "librewolf",
                "passff-host"
            ]
        );
    }

    #[test]
    fn prefers_top_level_attributes() {
        let packages = [
            package("python313Packages.requests", "requests", "HTTP library for Python"),
            package("kdePackages.kate", "kate", "Advanced text editor"),
            package("requests-cli", "requests-cli", "Command line tool"),
        ];
        assert_eq!(
            attrs(search(&packages, &terms(&["requests"]))),
            ["requests-cli", "python313Packages.requests"]
        );
        assert_eq!(attrs(search(&packages, &terms(&["kate"]))), ["kdePackages.kate"]);
    }

    #[test]
    fn ranks_libraries_below_programs() {
        assert_eq!(nesting("firefox"), 0);
        assert_eq!(nesting("kdePackages.kate"), 15);
        assert_eq!(nesting("python313Packages.docker"), 40);
        assert_eq!(nesting("rubyPackages_3_4.rails"), 40);
        assert_eq!(nesting("perl5Packages.JSON"), 40);
        assert_eq!(nesting("linuxPackages.nvidiaPackages.stable"), 30);
        let packages = [
            package("katex", "katex", "Render TeX to HTML"),
            package("kdePackages.kate", "kate", "Advanced text editor"),
        ];
        assert_eq!(
            attrs(search(&packages, &terms(&["kate"]))),
            ["kdePackages.kate", "katex"]
        );
    }

    #[test]
    fn offers_name_matches_then_spellings_then_descriptions() {
        let mut rg = package("ripgrep", "ripgrep", "Searches directories for a regex");
        rg.program = "rg".to_owned();
        let packages = [
            package("R", "R", "Statistical computing"),
            package("firefox", "firefox", "Web browser"),
            package("mg", "mg", "Micro GNU/emacs"),
            package("pandoc", "pandoc", "Converts org files to markdown"),
            rg,
        ];
        let offer = |name, close: &[&str]| alternatives(&packages, name, close, 3);
        assert_eq!(
            offer("rg", &["R", "mg"]),
            Alternatives {
                attrs: vec!["ripgrep".into(), "R".into(), "mg".into()],
                query: "rg".into(),
                matches: 2,
            }
        );
        assert_eq!(offer("firefxo", &["firefox"]).attrs, ["firefox"]);
        assert_eq!(offer("org", &[]).attrs, ["pandoc"]);
        let shorter = offer("firefox-nightly-bin", &[]);
        assert_eq!((shorter.attrs, shorter.query.as_str()), (vec!["firefox".to_owned()], "firefox"));
        assert!(offer("zzz", &[]).attrs.is_empty());
    }

    #[test]
    fn finds_by_attribute_path() {
        let packages = [package("a", "a", ""), package("b.c", "c", ""), package("d", "d", "")];
        assert_eq!(find(&packages, "b.c").map(|p| p.pname.as_str()), Some("c"));
        assert_eq!(find(&packages, "c"), None);
    }

    #[test]
    fn needs_every_term() {
        let packages = [
            package("gimp", "gimp", "GNU Image Manipulation Program"),
            package("krita", "krita", "Free and open source painting application"),
            package("pinta", "pinta", "Drawing and image editing program"),
        ];
        assert_eq!(
            attrs(search(&packages, &terms(&["image", "program"]))),
            ["gimp", "pinta"]
        );
        assert_eq!(attrs(search(&packages, &terms(&["IMAGE editing"]))), ["pinta"]);
        assert!(search(&packages, &terms(&[" "])).is_empty());
    }

    #[test]
    fn matches_words_and_main_programs() {
        let mut rg = package("ripgrep", "ripgrep", "Utility that searches directories for a regex");
        rg.program = "rg".to_owned();
        let packages = [rg, package("sorg", "sorg", "Not this one")];
        assert_eq!(attrs(search(&packages, &terms(&["rg"]))), ["ripgrep", "sorg"]);
        assert!(at_word("gnu image manipulation", "image"));
        assert!(whole_word("google-chrome", "chrome"));
        assert!(!whole_word("chromedriver", "chrome"));
        assert!(!at_word("imagemagick-like", "magick"));
    }
}
