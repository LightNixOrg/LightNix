//! Packages asked for at a version: `nodejs@20.15.1`, `python3@3.14`.
//!
//! A version names a series: `20` is any `20.x`, `3.14` any `3.14.x`, and
//! `20.15.1` only itself (`nix/lib/versions.nix` matches them the same way).

/// `name@version` in lightnix.toml or on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spec<'a> {
    /// Attribute path in nixpkgs.
    pub name: &'a str,
    pub version: &'a str,
}

impl<'a> Spec<'a> {
    /// The spec of `text`, or `None` for a plain package name.
    pub fn parse(text: &'a str) -> Option<Self> {
        let (name, version) = text.split_once('@')?;
        Some(Self { name, version })
    }

    /// Why `text` (which has an `@`) is not a spec, if it is not.
    pub fn problem(text: &str) -> Option<&'static str> {
        let spec = Spec::parse(text)?;
        if spec.name.is_empty() {
            Some("the package name is missing before `@`")
        } else if spec.version.is_empty() {
            Some("the version is missing after `@`")
        } else if spec.version.contains('@') {
            Some("there is more than one `@`")
        } else if spec.version.chars().any(char::is_whitespace) {
            Some("the version has spaces in it")
        } else {
            None
        }
    }
}

/// The attribute path of a package entry, without the version.
pub fn base(name: &str) -> &str {
    name.split_once('@').map_or(name, |(name, _)| name)
}

/// Whether `version` is `want` or in its series: `20` matches `20.15.1`, not
/// `200.1`, and `1.27` matches neither `1.27rc2` nor `1.270`.
pub fn matches(want: &str, version: &str) -> bool {
    version
        .strip_prefix(want)
        .is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_ascii_alphanumeric()))
}

/// The name without the version after it: `python` for `python3`, `nodejs`
/// for `nodejs_22`. nixhub.io knows the versions of all of them by it.
pub fn stem(name: &str) -> &str {
    let stem = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '_' || c == '.');
    if stem.is_empty() { name } else { stem }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_specs() {
        assert_eq!(
            Spec::parse("nodejs@20.15.1"),
            Some(Spec { name: "nodejs", version: "20.15.1" })
        );
        assert_eq!(Spec::parse("nodejs"), None);
        assert_eq!(Spec::problem("nodejs@20"), None);
        assert_eq!(Spec::problem("nodejs"), None);
        assert!(Spec::problem("@20").is_some());
        assert!(Spec::problem("nodejs@").is_some());
        assert!(Spec::problem("a@1@2").is_some());
        assert_eq!(base("python3@3.14"), "python3");
        assert_eq!(base("python3"), "python3");
    }

    #[test]
    fn matches_series() {
        assert!(matches("20", "20"));
        assert!(matches("20", "20.15.1"));
        assert!(matches("20.15", "20.15.1"));
        assert!(matches("20.15.1", "20.15.1"));
        assert!(!matches("20", "200.1"));
        assert!(!matches("20.15.1", "20.15.10"));
        assert!(!matches("1.27", "1.27rc2"));
        assert!(matches("1.27rc2", "1.27rc2"));
        assert!(matches("21", "21.0.12+2"));
        assert!(!matches("3.14.6", "3.14"));
    }

    #[test]
    fn stems() {
        assert_eq!(stem("python3"), "python");
        assert_eq!(stem("python314"), "python");
        assert_eq!(stem("nodejs_22"), "nodejs");
        assert_eq!(stem("go_1_25"), "go");
        assert_eq!(stem("ripgrep"), "ripgrep");
        assert_eq!(stem("7zz"), "7zz");
    }
}
