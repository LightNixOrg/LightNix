//! Embeds the source of lnix (the Rust workspace) so that lnix can write it
//! next to a configuration (`lightnix/source/`), where AI agents and people
//! read how lnix works without looking it up.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let root = manifest.join("../..").canonicalize().expect("the workspace root");

    let mut files = vec![root.join("Cargo.toml")];
    println!("cargo:rerun-if-changed={}", root.join("Cargo.toml").display());
    let crates = root.join("src");
    println!("cargo:rerun-if-changed={}", crates.display());
    collect(&crates, &mut files);
    files.sort();

    let mut out = String::from("/// The source of lnix: paths relative to the repository, and contents.\n");
    out.push_str("pub const SOURCE: &[(&str, &str)] = &[\n");
    for file in &files {
        let relative = file.strip_prefix(&root).expect("inside the workspace");
        writeln!(out, "    ({:?}, include_str!({:?})),", relative.to_string_lossy(), file.to_string_lossy()).unwrap();
    }
    out.push_str("];\n");
    let target = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("source.rs");
    std::fs::write(target, out).expect("writing source.rs");
}

/// The Rust sources and manifests of the crates below `dir`.
fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') || name == "target" {
            continue;
        }
        if path.is_dir() {
            collect(&path, files);
        } else if path.extension().is_some_and(|e| e == "rs") || name == "Cargo.toml" {
            files.push(path);
        }
    }
}
