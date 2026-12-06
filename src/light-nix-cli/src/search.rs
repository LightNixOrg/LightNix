//! `lnix search`: packages of the nixpkgs a configuration is built with.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;

use light_nix::search::Index;
use light_nix::system::{PackageInfo, RecipeInfo, System};
use light_nix_core::diagnostic::{Diagnostic, Report};
use light_nix_core::search::{self, Package};
use light_nix_core::suggest;
use serde::Serialize;
use yansi::{Color, Paint as _, Style};

use crate::manage::{Target, flatten, is_default_install};
use crate::render;

pub struct SearchArgs {
    pub target: Target,
    pub terms: Vec<String>,
    /// 0 for all
    pub limit: usize,
    pub json: bool,
}

pub fn search(args: SearchArgs) -> anyhow::Result<()> {
    let system = args.target.system()?;
    let index = load_index(&system)?;

    let found = search::search(&index.packages, &args.terms);
    if found.is_empty() {
        return Err(nothing_found(&index.packages, &args.terms).into());
    }
    let shown = if args.limit == 0 {
        &found[..]
    } else {
        &found[..args.limit.min(found.len())]
    };

    let installed = installed(&system);
    // Recipes and problems come from the configuration's view of the
    // packages; the results stand without them.
    let names: Vec<String> = shown.iter().map(|p| p.attr.clone()).collect();
    let infos: HashMap<String, PackageInfo> = system
        .query(&names)
        .map(|infos| infos.into_iter().map(|i| (i.name.clone(), i)).collect())
        .unwrap_or_default();

    let results: Vec<SearchResult> = shown
        .iter()
        .map(|&package| SearchResult::new(package, infos.get(&package.attr), &installed))
        .collect();
    if args.json {
        let json = serde_json::to_string(&results).expect("results serialize");
        let _ = writeln!(std::io::stdout().lock(), "{json}");
    } else {
        let color = render::stdout_color();
        for result in &results {
            print(result, color);
        }
    }
    if shown.len() < found.len() {
        eprintln!(
            "{} of {} matches; `--limit 0` shows all, more words narrow them down",
            shown.len(),
            found.len()
        );
    }
    Ok(())
}

/// The package index of the configuration's nixpkgs, built if this is its
/// first use.
pub fn load_index(system: &System) -> anyhow::Result<Index> {
    let nixpkgs = system.nixpkgs()?;
    let index = light_nix::search::index(nixpkgs.as_deref(), |path| {
        eprintln!(
            "Indexing the packages of {} (once for this nixpkgs; this takes a while)...",
            path.display()
        );
    })?;
    if let Some(built) = &index.built {
        if built.failed > 0 {
            eprintln!("{} attribute(s) could not be evaluated and are left out", built.failed);
        }
        if let Some(error) = &built.uncached {
            let mut warning = Diagnostic::warning(error.to_string());
            if let Some(cause) = std::error::Error::source(error) {
                warning = warning.with_note(cause.to_string());
            }
            let mut report = Report::new();
            report.push(warning.with_help("it is built again next time"));
            render::report(&report);
        }
    }
    Ok(index)
}

fn nothing_found(packages: &[Package], terms: &[String]) -> Report {
    let query = terms.join(" ");
    let mut diagnostic = Diagnostic::error(format!("no package matches `{query}`"));
    if let [term] = terms {
        let top_level = packages
            .iter()
            .filter(|p| !p.attr.contains('.'))
            .map(|p| p.attr.as_str());
        let close = suggest::closest(term, top_level, 3);
        if !close.is_empty() {
            let close: Vec<String> = close.iter().map(|c| format!("`{c}`")).collect();
            diagnostic = diagnostic.with_help(format!("similar names: {}", close.join(", ")));
        }
    }
    let mut report = Report::new();
    report.push(diagnostic);
    report
}

/// Packages listed in lightnix.toml, if there is one.
fn installed(system: &System) -> HashSet<String> {
    let Ok((_, config)) = system.read_config() else {
        return HashSet::new();
    };
    config
        .packages()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.name)
        .collect()
}

#[derive(Serialize)]
struct SearchResult<'a> {
    #[serde(flatten)]
    package: &'a Package,
    installed: bool,
    broken: bool,
    insecure: bool,
    recipe: Option<&'a RecipeInfo>,
}

impl<'a> SearchResult<'a> {
    fn new(package: &'a Package, info: Option<&'a PackageInfo>, installed: &HashSet<String>) -> Self {
        Self {
            package,
            installed: installed.contains(&package.attr),
            broken: info.is_some_and(|i| i.broken),
            insecure: info.is_some_and(|i| i.insecure),
            recipe: info.and_then(|i| i.recipe.as_ref()),
        }
    }
}

fn print(result: &SearchResult, color: bool) {
    let paint = |text: &str, style: Style| {
        if color {
            text.paint(style).to_string()
        } else {
            text.to_owned()
        }
    };
    let package = result.package;
    let tags: Vec<String> = [
        (result.installed, "installed", Color::Green),
        (package.unfree, "unfree", Color::Yellow),
        (result.broken, "broken", Color::Red),
        (result.insecure, "insecure", Color::Red),
    ]
    .into_iter()
    .filter(|(on, _, _)| *on)
    .map(|(_, tag, color)| paint(&format!("[{tag}]"), color.foreground()))
    .collect();

    let mut line = paint(&package.attr, Color::Green.bold());
    if !package.version.is_empty() {
        line += &format!(" {}", paint(&package.version, Color::BrightBlack.foreground()));
    }
    for tag in tags {
        line += &format!(" {tag}");
    }
    say!("{line}");
    if !package.description.is_empty() {
        say!("    {}", package.description.trim());
    }
    if let Some(recipe) = result.recipe {
        say!("    {}", paint(&recipe_line(recipe), Color::Cyan.foreground()));
    }
}

/// What installing the package with its recipe does, in a line.
fn recipe_line(recipe: &RecipeInfo) -> String {
    let mut settings = Vec::new();
    flatten(&recipe.set, String::new(), &mut settings);
    let settings: Vec<String> = settings
        .into_iter()
        .map(|(path, value)| format!("{path} = {value}"))
        .collect();
    if let Some(description) = &recipe.description {
        format!("recipe: {description}")
    } else if !settings.is_empty() {
        format!("recipe: {}", settings.join(", "))
    } else if let Some(target) = recipe.install.as_str().filter(|_| !is_default_install(&recipe.install)) {
        format!("recipe: installed into {target}")
    } else if !recipe.suggest.is_empty() {
        format!("related settings: {}", recipe.suggest.join(", "))
    } else {
        format!("recipe: {}", recipe.name)
    }
}
