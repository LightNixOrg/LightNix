//! Adding an entry to the `imports` list of a hand-written NixOS module
//! (configuration.nix) without a Nix parser: comments and strings are masked
//! out, and only an `imports = [ ... ]` directly in the module's attribute
//! set is touched.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportPatch {
    /// The import is listed already.
    Present,
    Patched(String),
    /// No `imports = [ ... ]` list was found.
    NoImports,
}

pub fn add_import(source: &str, import: &str) -> ImportPatch {
    let masked = mask(source);
    let Some((open, close)) = find_imports(&masked) else {
        return ImportPatch::NoImports;
    };
    let inside = &masked[open + 1..close];
    if inside.split(|c: char| c.is_whitespace()).any(|t| t == import) {
        return ImportPatch::Present;
    }

    let line_start = masked[..close].rfind('\n').map_or(0, |i| i + 1);
    let mut out = source.to_owned();
    if inside.contains('\n') && masked[line_start..close].trim().is_empty() {
        // `]` on a line of its own: add a line, indented like the elements.
        let indent = inside
            .lines()
            .skip(1) // the line of `[`
            .filter(|l| !l.trim().is_empty())
            .last()
            .map(|l| l[..l.len() - l.trim_start().len()].to_owned())
            .unwrap_or_else(|| format!("{}  ", &masked[line_start..close]));
        out.insert_str(line_start, &format!("{indent}{import}\n"));
    } else if inside.trim().is_empty() {
        out.replace_range(open + 1..close, &format!(" {import} "));
    } else {
        let end = open + 1 + inside.trim_end().len();
        out.insert_str(end, &format!(" {import}"));
    }
    ImportPatch::Patched(out)
}

/// The byte offsets of `[` and `]` of the module's `imports` list.
fn find_imports(masked: &str) -> Option<(usize, usize)> {
    let bytes = masked.as_bytes();
    let mut braces = 0usize;
    let mut others = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => braces += 1,
            b'}' => braces = braces.saturating_sub(1),
            b'[' | b'(' => others += 1,
            b']' | b')' => others = others.saturating_sub(1),
            _ if braces == 1 && others == 0 && masked[i..].starts_with("imports") => {
                let before = i.checked_sub(1).map(|j| bytes[j]);
                let after = &masked[i + "imports".len()..];
                let rest = after.trim_start();
                if !before.is_some_and(is_ident) && rest.starts_with('=') && !rest.starts_with("==") {
                    let list = rest[1..].trim_start();
                    if list.starts_with('[') {
                        let open = masked.len() - list.len();
                        return matching(bytes, open).map(|close| (open, close));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn matching(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'\'')
}

/// Replaces comments and string literals with spaces, keeping byte offsets
/// and newlines.
fn mask(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = bytes.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for b in &mut out[from..to] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    };
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        match bytes[i] {
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(bytes.len());
            }
            b'\'' if bytes.get(i + 1) == Some(&b'\'') => {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                        match bytes.get(i + 2) {
                            Some(b'\'' | b'$') => i += 3,
                            Some(b'\\') => i += 4,
                            _ => {
                                i += 2;
                                break;
                            }
                        }
                    } else {
                        i += 1;
                    }
                }
                i = i.min(bytes.len());
            }
            _ => {
                i += 1;
                continue;
            }
        }
        blank(&mut out, start, i);
    }
    // Only ASCII bytes were replaced, and only with ASCII, so this is UTF-8.
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENERATED: &str = r#"# Edit this configuration file to define what should be installed on
# your system. imports = [ ./not-this.nix ];
{ config, lib, pkgs, ... }:

{
  imports =
    [ # Include the results of the hardware scan.
      ./hardware-configuration.nix
    ];

  environment.etc."motd".text = ''
    imports = [ ];
  '';
}
"#;

    #[test]
    fn adds_to_the_generated_configuration() {
        let ImportPatch::Patched(out) = add_import(GENERATED, "./lightnix") else {
            panic!()
        };
        assert!(out.contains(
            "      ./hardware-configuration.nix\n      ./lightnix\n    ];\n"
        ));
        assert_eq!(add_import(&out, "./lightnix"), ImportPatch::Present);
    }

    #[test]
    fn handles_single_line_lists() {
        let patch = |s: &str| match add_import(s, "./lightnix") {
            ImportPatch::Patched(out) => out,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            patch("{ ... }: { imports = [ ./hw.nix ]; }"),
            "{ ... }: { imports = [ ./hw.nix ./lightnix ]; }"
        );
        assert_eq!(patch("{ imports = []; }"), "{ imports = [ ./lightnix ]; }");
        assert_eq!(
            patch("{\n  imports = [\n    ./a.nix ];\n}"),
            "{\n  imports = [\n    ./a.nix ./lightnix ];\n}"
        );
        assert_eq!(
            patch("{\n  imports = [\n  ];\n}"),
            "{\n  imports = [\n    ./lightnix\n  ];\n}"
        );
    }

    #[test]
    fn ignores_nested_and_missing_imports() {
        assert_eq!(
            add_import("{ ... }: { foo = { imports = [ ]; }; }", "./lightnix"),
            ImportPatch::NoImports
        );
        assert_eq!(add_import("{ ... }: { }", "./lightnix"), ImportPatch::NoImports);
    }
}
