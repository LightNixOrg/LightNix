//! `lnix list` and `lnix info`: the packages lightnix.toml installs, and
//! what lnix knows about a package.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;

use light_nix::system::{PackageInfo, PackageStatus};
use light_nix_core::diagnostic::Report;
use light_nix_core::version;
use serde::Serialize;
use yansi::{Color, Paint as _, Style};

use crate::manage::{self, Target, applies, flatten, is_default_install};
use crate::render;

#[derive(Serialize)]
struct Listed<'a> {
    name: &'a str,
    version: Option<&'a str>,
    description: Option<&'a str>,
    unfree: bool,
    /// The recipe it is installed with, if it does more than install it.
    recipe: Option<&'a str>,
    /// Arguments of its `.override`, as `name = value`.
    overrides: Vec<String>,
}

/// `lnix list`
pub fn list(target: Target, json: bool) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, config) = system.read_config()?;
    manage::announce_project(&system);
    let packages = config.packages()?;
    if packages.is_empty() {
        if json {
            let _ = writeln!(std::io::stdout().lock(), "[]");
        } else {
            say!("No packages are installed with lnix; `lnix install <name>` installs some");
        }
        return Ok(());
    }
    let bases: Vec<String> = packages.iter().map(|p| version::base(&p.name).to_owned()).collect();
    // The list stands without what nixpkgs says of the packages.
    let infos: HashMap<String, PackageInfo> = system
        .query(&bases)
        .map(|infos| infos.into_iter().map(|i| (i.name.clone(), i)).collect())
        .unwrap_or_default();
    let lock = system.read_lock().ok().flatten();

    let listed: Vec<Listed> = packages
        .iter()
        .map(|package| {
            let info = infos.get(version::base(&package.name));
            let version = if package.name.contains('@') {
                lock.as_ref()
                    .and_then(|lock| lock.packages.get(&package.name))
                    .map(|v| v.version.as_str())
            } else {
                info.and_then(|i| i.version.as_deref())
            };
            let recipe = match package.recipe.as_deref() {
                Some(recipe) => Some(recipe),
                None => info
                    .and_then(|i| i.recipe.as_ref())
                    .filter(|r| applies(r))
                    .map(|r| r.name.as_str()),
            };
            Listed {
                name: &package.name,
                version,
                description: info.and_then(|i| i.description.as_deref()),
                unfree: info.is_some_and(|i| i.unfree),
                recipe,
                overrides: package.overrides.iter().map(|(k, v)| format!("{k} = {v}")).collect(),
            }
        })
        .collect();

    if json {
        let json = serde_json::to_string(&listed).expect("packages serialize");
        let _ = writeln!(std::io::stdout().lock(), "{json}");
        return Ok(());
    }
    let color = render::stdout_color();
    let paint = |text: &str, style: Style| if color { text.paint(style).to_string() } else { text.to_owned() };
    for package in &listed {
        let mut line = paint(package.name, Color::Green.bold());
        if let Some(version) = package.version {
            line += &format!(" {}", paint(version, Color::BrightBlack.foreground()));
        }
        if package.unfree {
            line += &format!(" {}", paint("[unfree]", Color::Yellow.foreground()));
        }
        if let Some(recipe) = package.recipe {
            line += &format!(" {}", paint(&format!("(recipe: {recipe})"), Color::Cyan.foreground()));
        }
        if !package.overrides.is_empty() {
            let with = format!("(with {})", package.overrides.join(", "));
            line += &format!(" {}", paint(&with, Color::Cyan.foreground()));
        }
        say!("{line}");
        if let Some(description) = package.description {
            say!("    {}", description.trim());
        }
    }
    eprintln!("{} package(s)", listed.len());
    Ok(())
}

/// `lnix info`
pub fn info(target: Target, names: Vec<String>) -> anyhow::Result<()> {
    let system = target.system()?;
    let config = system.read_config().ok().map(|(_, config)| config);
    let installed: HashSet<String> = config
        .as_ref()
        .and_then(|c| c.packages().ok())
        .unwrap_or_default()
        .into_iter()
        .map(|p| version::base(&p.name).to_owned())
        .collect();
    let user = config.as_ref().and_then(|c| c.primary_user().map(str::to_owned));
    let names: Vec<String> = names
        .iter()
        .map(|n| version::base(n.strip_prefix("pkgs.").unwrap_or(n)).to_owned())
        .collect();
    if system.is_initialized() {
        crate::manage::refresh_bundle(&system)?;
    }
    let infos = system.query(&names)?;

    let color = render::stdout_color();
    let mut report = Report::new();
    let mut first = true;
    for info in &infos {
        if info.status != PackageStatus::Package {
            if let Some(problem) = manage::problem(info, None) {
                report.push(problem);
            }
            continue;
        }
        if !first {
            say!("");
        }
        first = false;
        print_info(info, installed.contains(&info.name), user.as_deref(), color);
    }
    if report.has_errors() {
        return Err(report.into());
    }
    Ok(())
}

fn print_info(info: &PackageInfo, installed: bool, user: Option<&str>, color: bool) {
    let paint = |text: &str, style: Style| if color { text.paint(style).to_string() } else { text.to_owned() };
    let label = |name: &str| paint(&format!("{name:<11}"), Color::BrightBlack.foreground());

    let mut line = paint(&info.name, Color::Green.bold());
    if let Some(version) = &info.version {
        line += &format!(" {}", paint(version, Color::BrightBlack.foreground()));
    }
    for (on, tag, color) in [
        (installed, "installed", Color::Green),
        (info.unfree, "unfree", Color::Yellow),
        (info.broken, "broken", Color::Red),
        (info.insecure, "insecure", Color::Red),
        (!info.available, "unavailable", Color::Red),
    ] {
        if on {
            line += &format!(" {}", paint(&format!("[{tag}]"), color.foreground()));
        }
    }
    say!("{line}");
    if let Some(description) = &info.description {
        say!("  {}", description.trim());
    }
    if let Some(homepage) = &info.homepage {
        say!("  {}{homepage}", label("Homepage"));
    }
    if let Some(license) = info.license.as_deref().filter(|l| !l.is_empty()) {
        say!("  {}{license}", label("License"));
    }
    if let Some(program) = &info.main_program {
        say!("  {}{program}", label("Program"));
    }
    if let Some(recipe) = info.recipe.as_ref().filter(|r| applies(r)) {
        match &recipe.description {
            Some(description) => say!("  {}`{}`: {description}", label("Recipe"), recipe.name),
            None => say!("  {}`{}`", label("Recipe"), recipe.name),
        }
        let mut settings = Vec::new();
        flatten(&recipe.set, String::new(), &mut settings);
        for (path, value) in settings {
            let path = path.replace("${user}", user.unwrap_or("<user>"));
            let value = value.replace("${package}", &info.name);
            say!("  {}{path} = {value}", label(""));
        }
        if let Some(target) = recipe.install.as_str().filter(|_| !is_default_install(&recipe.install)) {
            say!("  {}installed into {target}", label(""));
        }
    }
    let related: Vec<&String> = info.recipe.iter().flat_map(|r| &r.suggest).collect();
    for (i, option) in related.iter().enumerate() {
        let name = if i == 0 { "Related" } else { "" };
        match option.strip_suffix(".enable") {
            Some(module) => say!("  {}{option} (`lnix enable {module}`)", label(name)),
            None => say!("  {}{option}", label(name)),
        }
    }
}
