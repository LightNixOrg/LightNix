//! Options from the command line: `lnix get`, `lnix option search`,
//! `lnix enable` / `lnix disable`, and the checks `lnix set` makes, all from
//! the option schema lnix writes for editors (`lightnix/schema.json`).

use std::io::Write as _;

use anyhow::bail;
use light_nix::system::{PackageStatus, System};
use light_nix_core::config::{self, Config};
use light_nix_core::diagnostic::{Diagnostic, Report};
use light_nix_core::schema::lookup::{self, Lookup, OptionEntry, OptionSchema};
use light_nix_core::suggest;
use light_nix_core::version;
use serde::Serialize;
use serde_json::Value as Json;
use toml_edit::Value;
use yansi::{Color, Paint as _, Style};

use crate::manage::{self, Rebuild, Target};
use crate::render;

/// The option schema of the configuration, written first if it is missing;
/// `None` if it cannot be had (lnix then checks nothing itself).
pub(crate) fn load_schema(system: &System) -> Option<OptionSchema> {
    if !system.schema_path().is_file() && system.is_initialized() {
        manage::write_schema(system);
    }
    match system.read_schema() {
        Ok(schema) => schema,
        Err(error) => {
            let mut report = Report::new();
            report.push(
                Diagnostic::warning(format!("the option schema could not be read: {error}"))
                    .with_help("`lnix schema write` writes it again"),
            );
            render::report(&report);
            None
        }
    }
}

/// A dotted path as lightnix.toml would have it, quoting names that need it.
pub(crate) fn show_path(path: &[&str]) -> String {
    path.iter()
        .map(|key| {
            if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                (*key).to_owned()
            } else {
                toml_edit::Value::from(*key).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// `a`, `b` or `c`
fn or_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

fn not_an_option(path: &[&str], at: usize, siblings: &[&str]) -> Diagnostic {
    let shown = show_path(&path[..=at]);
    let diagnostic = Diagnostic::error(format!("`{shown}` is not an option"));
    let close = suggest::closest(path[at], siblings.iter().copied(), 3);
    let diagnostic = if close.is_empty() {
        diagnostic.with_help(format!("`lnix option search {}` finds options", path[at]))
    } else {
        let names: Vec<String> = close
            .iter()
            .map(|name| {
                let mut path = path[..at].to_vec();
                path.push(name);
                format!("`{}`", show_path(&path))
            })
            .collect();
        diagnostic.with_help(format!("did you mean {}?", or_list(&names)))
    };
    diagnostic.with_note(
        "the option schema has the options of nixpkgs and of the modules the configuration imports; \
         after adding modules, `lnix schema write` updates it (`--force` sets the option anyway)",
    )
}

fn group_error(shown: &str, children: &[&str]) -> Diagnostic {
    let mut examples: Vec<&str> = children.iter().copied().filter(|c| *c == "enable").collect();
    examples.extend(children.iter().copied().filter(|c| *c != "enable").take(3 - examples.len()));
    let examples: Vec<String> = examples.iter().map(|c| format!("`{shown}.{c}`")).collect();
    Diagnostic::error(format!("`{shown}` is a group of options, not an option")).with_help(format!(
        "set the options in it, e.g. {}; `lnix get {shown}` lists them",
        examples.join(", ")
    ))
}

/// What `path` names, as a diagnostic unless it is an option (or a value
/// that the schema lets through).
fn lookup<'s>(schema: &'s OptionSchema, path: &[&str]) -> Result<Lookup<'s>, Diagnostic> {
    match schema.lookup(path) {
        Lookup::Unknown { at, siblings } => Err(not_an_option(path, at, &siblings)),
        Lookup::NotATable { at } => Err(Diagnostic::error(format!(
            "`{}` is an option of its own, without `{}`",
            show_path(&path[..at]),
            path[at]
        ))),
        found => Ok(found),
    }
}

/// The value `text` gives the option at `path` (or, with `element`, an
/// element of that list option), written as the schema says it is: `26.05`
/// stays text for a string option. Without a schema, `text` is TOML when it
/// parses as TOML and a string otherwise.
pub(crate) fn checked_value(
    schema: Option<&OptionSchema>,
    path: &[&str],
    text: &str,
    element: bool,
) -> Result<Value, Diagnostic> {
    let Some(schema) = schema else {
        return Ok(config::parse_value(text));
    };
    let shown = show_path(path);
    let found = match lookup(schema, path)? {
        Lookup::Option(found) => found,
        Lookup::Group { children } => return Err(group_error(&shown, &children)),
        _ => return Ok(config::parse_value(text)),
    };
    if found.is_option && found.option.is_some_and(|doc| doc.nix_only()) {
        return Err(Diagnostic::error(format!("`{shown}` cannot be set from lightnix.toml"))
            .with_help("set it in configuration.nix (or home.nix)"));
    }
    let target = if element {
        match schema.items(found.schema) {
            Some(items) => items,
            None => {
                return Err(Diagnostic::error(format!("`{shown}` is not a list"))
                    .with_help(format!("`lnix set {shown} <value>` sets it")));
            }
        }
    } else {
        found.schema
    };
    lookup::parse_value_for(text, schema, target).ok_or_else(|| {
        let expected = match found.option {
            Some(doc) if found.is_option && !element => doc
                .type_description()
                .map_or_else(|| schema.describe(target), str::to_owned),
            _ => schema.describe(target),
        };
        Diagnostic::error(format!("`{text}` is not a valid value for `{shown}`")).with_note(format!("expected: {expected}"))
    })
}

/// `lnix get`: an option's documentation, its setting in lightnix.toml and
/// its value in the evaluated configuration.
pub fn get(target: Target, option: &str) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, config) = system.read_config()?;
    let path = config::parse_path(option)?;
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    let shown = show_path(&path);
    let schema = load_schema(&system);
    let color = render::stdout_color();
    let paint = |text: &str, style: Style| if color { text.paint(style).to_string() } else { text.to_owned() };

    let mut doc = None;
    let mut known = schema.is_none();
    if let Some(schema) = &schema {
        match lookup(schema, &path) {
            Err(problem) => {
                let mut report = Report::new();
                report.push(problem);
                return Err(report.into());
            }
            Ok(Lookup::Group { children }) => {
                say!("{} is a group of options:", paint(&shown, Color::Green.bold()));
                for child in children {
                    say!("  {shown}.{child}");
                }
                return Ok(());
            }
            Ok(Lookup::Option(found)) => {
                known = true;
                doc = found.option.filter(|_| found.is_option);
            }
            Ok(_) => {}
        }
    }

    say!("{}", paint(&shown, Color::Green.bold()));
    let label = |name: &str| paint(&format!("{name:<18}"), Color::BrightBlack.foreground());
    if let Some(doc) = doc {
        let text = doc.text();
        if !text.is_empty() {
            for line in text.lines() {
                say!("  {line}");
            }
            say!("");
        }
        if let Some(ty) = doc.type_description() {
            say!("  {}{ty}", label("Type"));
        }
        if let Some(default) = doc.default_text() {
            say!("  {}{}", label("Default"), indent_rest(&default, 20));
        }
        if let Some(file) = doc.declared_in().filter(|f| !f.starts_with('<')) {
            say!("  {}{file}", label("Declared in"));
        }
    } else if !known {
        say!("  (not in the option schema)");
    }
    let set = config.get(&path).map(|item| item.to_string().trim().to_owned());
    say!(
        "  {}{}",
        label("In lightnix.toml"),
        set.as_deref().map_or_else(|| "not set".to_owned(), |text| indent_rest(text, 20))
    );
    let _ = std::io::stdout().flush();
    eprintln!("Evaluating the configuration...");
    match system.option_value(&path) {
        Ok(Some(value)) => say!("  {}{}", label("Value"), pretty(&value, 20)),
        Ok(None) => say!("  {}nothing at this path", label("Value")),
        Err(error) => say!("  {}could not be evaluated: {error}", label("Value")),
    }
    Ok(())
}

/// `text` with every line but the first indented by `by` spaces.
fn indent_rest(text: &str, by: usize) -> String {
    text.lines()
        .enumerate()
        .map(|(i, line)| if i == 0 || line.is_empty() { line.to_owned() } else { format!("{}{line}", " ".repeat(by)) })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A key as TOML writes it.
fn key(name: &str) -> String {
    show_path(&[name])
}

/// A value of the evaluated configuration on one line, in TOML syntax, with
/// what TOML cannot hold in angle brackets.
fn inline(value: &Json) -> String {
    match value {
        Json::Object(map) => match map.get("_lnix").and_then(Json::as_str) {
            Some("package") => format!("<package {}>", map.get("name").and_then(Json::as_str).unwrap_or("?")),
            Some("more") => "…".to_owned(),
            Some(tag) => format!("<{tag}>"),
            None if map.is_empty() => "{}".to_owned(),
            None => {
                let entries: Vec<String> = map.iter().map(|(k, v)| format!("{} = {}", key(k), inline(v))).collect();
                format!("{{ {} }}", entries.join(", "))
            }
        },
        Json::Array(items) => {
            let items: Vec<String> = items.iter().map(inline).collect();
            format!("[{}]", items.join(", "))
        }
        Json::String(text) => toml_edit::Value::from(text.as_str()).to_string(),
        Json::Null => "null".to_owned(),
        other => other.to_string(),
    }
}

/// [`inline`], over several lines (indented by `indent`) when it is long.
fn pretty(value: &Json, indent: usize) -> String {
    let flat = inline(value);
    let pad = " ".repeat(indent + 2);
    let end = " ".repeat(indent);
    match value {
        Json::String(text) if text.contains('\n') => {
            let lines: Vec<String> = text
                .trim_end()
                .lines()
                .map(|l| if l.is_empty() { String::new() } else { format!("{pad}{l}") })
                .collect();
            format!("'''\n{}\n{end}'''", lines.join("\n"))
        }
        _ if flat.chars().count() <= 70 => flat,
        Json::Array(items) => {
            let items: Vec<String> = items.iter().map(|v| format!("{pad}{},", pretty(v, indent + 2))).collect();
            format!("[\n{}\n{end}]", items.join("\n"))
        }
        Json::Object(map) if !map.contains_key("_lnix") => {
            let entries: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{pad}{} = {}", key(k), pretty(v, indent + 2)))
                .collect();
            format!("{{\n{}\n{end}}}", entries.join("\n"))
        }
        _ => flat,
    }
}

#[derive(Serialize)]
struct OptionResult<'a> {
    path: &'a str,
    #[serde(rename = "type")]
    ty: Option<&'a str>,
    description: &'a str,
    default: Option<&'a Json>,
}

/// How well an option matches a search, best first: not an exact match,
/// terms outside its path, a template (`<name>`), not a module to enable
/// named by a term, depth, how well a term names a part of the path.
type Rank = (bool, usize, bool, bool, usize, usize);

/// How well `term` names a part of `path`: 0 a whole part (`ssh` of
/// `programs.ssh`), 1 the start or end of one (`services.openssh`), 2 only
/// inside one.
fn part_match(path: &str, term: &str) -> usize {
    path.split('.')
        .map(|part| {
            if part == term {
                0
            } else if part.starts_with(term) || part.ends_with(term) {
                1
            } else {
                2
            }
        })
        .min()
        .unwrap_or(2)
}

/// `lnix option search`: options whose path or description has every term.
pub fn search(target: Target, terms: Vec<String>, limit: usize, json: bool) -> anyhow::Result<()> {
    let system = target.system()?;
    system.read_config()?;
    let Some(schema) = load_schema(&system) else {
        bail!("there is no option schema to search; `lnix schema write` writes it");
    };
    let query = terms.join(" ").to_lowercase();
    let terms: Vec<String> = terms.iter().map(|t| t.to_lowercase()).collect();
    let entries = schema.options();
    let mut found: Vec<(&OptionEntry, Rank)> = entries
        .iter()
        .filter(|entry| !entry.doc.hidden())
        .filter_map(|entry| {
            let path = entry.path.to_lowercase();
            let text = entry.doc.text().to_lowercase();
            if !terms.iter().all(|t| path.contains(t) || text.contains(t)) {
                return None;
            }
            let exact = path == query || path == format!("{query}.enable");
            let outside_path = terms.iter().filter(|t| !path.contains(t.as_str())).count();
            let templated = entry.path.contains('<') || entry.path.contains('*');
            let part = terms.iter().map(|t| part_match(&path, t)).min().unwrap_or(2);
            // Modules named by a term (`services.openssh.enable` for `ssh`)
            // before the options of modules.
            let module = path.strip_suffix(".enable").is_some_and(|module| {
                let name = module.rsplit('.').next().unwrap_or(module);
                terms.iter().any(|t| part_match(name, t) <= 1)
            });
            let depth = entry.path.matches('.').count();
            Some((entry, (!exact, outside_path, templated, !module, depth, part)))
        })
        .collect();
    found.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.path.cmp(&b.0.path)));
    if found.is_empty() {
        let mut report = Report::new();
        report.push(
            Diagnostic::error(format!("no option matches `{}`", terms.join(" ")))
                .with_help(format!("`lnix search {}` searches packages", terms.join(" "))),
        );
        return Err(report.into());
    }
    let shown = if limit == 0 { &found[..] } else { &found[..limit.min(found.len())] };
    if json {
        let results: Vec<OptionResult> = shown
            .iter()
            .map(|(entry, _)| OptionResult {
                path: &entry.path,
                ty: entry.doc.type_description(),
                description: entry.doc.text(),
                default: entry.doc.default(),
            })
            .collect();
        let json = serde_json::to_string(&results).expect("results serialize");
        let _ = writeln!(std::io::stdout().lock(), "{json}");
    } else {
        let color = render::stdout_color();
        let paint = |text: &str, style: Style| if color { text.paint(style).to_string() } else { text.to_owned() };
        for (entry, _) in shown {
            let mut line = paint(&entry.path, Color::Green.bold());
            if let Some(ty) = entry.doc.type_description() {
                line += &format!(" {}", paint(ty, Color::BrightBlack.foreground()));
            }
            say!("{line}");
            let summary = summary(entry.doc.text());
            if !summary.is_empty() {
                say!("    {summary}");
            }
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

/// The first sentence of a description, on one line.
fn summary(text: &str) -> String {
    let line = text.split("\n\n").next().unwrap_or("").replace('\n', " ");
    let sentence = match line.find(". ") {
        Some(end) => &line[..=end],
        None => line.as_str(),
    };
    match sentence.char_indices().nth(100) {
        Some((end, _)) => format!("{}…", sentence[..end].trim_end()),
        None => sentence.trim().to_owned(),
    }
}

/// `lnix enable` / `lnix disable`: turn modules (services, programs) on or
/// off by name, as systemctl does units.
pub fn switch(target: Target, names: Vec<String>, on: bool, rebuild: Rebuild) -> anyhow::Result<()> {
    let system = target.system()?;
    let (_, mut config) = system.read_config()?;
    manage::announce_project(&system);
    manage::refresh_bundle(&system)?;
    let Some(schema) = load_schema(&system) else {
        bail!("lnix finds modules in the option schema, which there is none of; `lnix schema write` writes it");
    };
    let entries = schema.options();
    let modules: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry.path.strip_suffix(".enable"))
        .filter(|module| !module.contains('<') && !module.contains('*'))
        .collect();

    let mut found: Vec<String> = Vec::new();
    let mut problems = Vec::new();
    for name in &names {
        match resolve(&system, &schema, &modules, name) {
            Ok(module) if !found.contains(&module) => found.push(module),
            Ok(_) => {}
            Err(problem) => problems.push(problem),
        }
    }
    if !problems.is_empty() {
        return Err(manage::refusal(problems, "nothing was changed"));
    }

    // Settings the recipes of the installed packages make, which an option
    // left out of lightnix.toml would still get.
    let mut recipes: Option<Vec<(String, String)>> = None;
    let mut changed = false;
    for module in &found {
        let option = format!("{module}.enable");
        let path: Vec<&str> = option.split('.').collect();
        let current = config.get(&path).and_then(|item| item.as_bool());
        let default = match schema.lookup(&path) {
            Lookup::Option(found) => found.option.and_then(|doc| doc.default()).and_then(Json::as_bool),
            _ => None,
        };
        if on {
            if current == Some(true) {
                say!("{option} is enabled already");
                continue;
            }
            if current == Some(false) && default == Some(true) {
                config.unset(&path);
            } else {
                config.set(&path, true.into())?;
            }
            say!("{option} = true");
        } else {
            if current == Some(false) {
                say!("{option} is disabled already");
                continue;
            }
            let removed = current == Some(true) && config.unset(&path);
            let recipes = recipes.get_or_insert_with(|| recipe_settings(&system, &config));
            let by_recipe = recipes.iter().any(|(p, v)| *p == option && v == "true");
            if default != Some(false) || by_recipe {
                config.set(&path, false.into())?;
                say!("{option} = false");
            } else if removed {
                say!("{option}: removed `= true` from lightnix.toml");
            } else {
                say!("{option} is not enabled by lightnix.toml; if configuration.nix enables it, change it there");
                continue;
            }
        }
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    manage::apply(&system, &config, &rebuild)
}

/// The module `name` stands for: a module path (`services.openssh`), the
/// last name of one (`openssh`, `ly` for `services.displayManager.ly`), or
/// a package whose recipe names its service (`udisks`).
fn resolve(system: &System, schema: &OptionSchema, modules: &[&str], name: &str) -> Result<String, Diagnostic> {
    let name = name.strip_suffix(".enable").unwrap_or(name);
    // A full module path; otherwise the end of one (`pipewire.alsa`).
    let mut unknown = None;
    if name.contains('.') {
        let option = format!("{name}.enable");
        let path: Vec<&str> = option.split('.').collect();
        match schema.lookup(&path) {
            Lookup::Option(found) if found.is_option && schema.accepts(found.schema, &Json::Bool(true)) => {
                return Ok(name.to_owned());
            }
            // `services.opensh`: a mistyped module path.
            Lookup::Unknown { at, siblings } if at > 0 => unknown = Some(not_an_option(&path, at, &siblings)),
            Lookup::Unknown { .. } => {
                unknown = Some(
                    Diagnostic::error(format!("there is no service or module `{name}` to enable")).with_help(
                        format!(
                            "`lnix option search {}` finds options; `lnix set <option> true` sets one that is not a module",
                            name.rsplit('.').next().unwrap_or(name)
                        ),
                    ),
                )
            }
            _ => return Err(Diagnostic::error(format!("`{name}` has no `enable` option"))),
        }
    }
    let suffix = format!(".{name}");
    let mut matching: Vec<&str> = modules
        .iter()
        .copied()
        .filter(|m| *m == name || m.ends_with(&suffix))
        .collect();
    if !matching.is_empty() {
        // `services.nginx` rather than `services.prometheus.exporters.nginx`.
        let depth = |m: &str| m.matches('.').count();
        let shallowest = matching.iter().map(|m| depth(m)).min().unwrap_or(0);
        matching.retain(|m| depth(m) == shallowest);
        return match matching[..] {
            [only] => Ok(only.to_owned()),
            _ => Err(ambiguous(name, &matching)),
        };
    }
    if let Some(unknown) = unknown {
        return Err(unknown);
    }
    // A package whose recipe suggests its service.
    let infos = system.query(&[version::base(name).to_owned()]).unwrap_or_default();
    let info = infos.first();
    let suggested: Vec<&str> = info
        .and_then(|i| i.recipe.as_ref())
        .map(|r| r.suggest.iter().filter_map(|s| s.strip_suffix(".enable")).collect())
        .unwrap_or_default();
    match suggested[..] {
        [only] => Ok(only.to_owned()),
        [] if info.is_some_and(|i| i.status == PackageStatus::Package) => Err(Diagnostic::error(format!(
            "there is no service or module `{name}` to enable"
        ))
        .with_help(format!("`{name}` is a package; `lnix install {name}` installs it"))),
        [] => {
            let diagnostic = Diagnostic::error(format!("there is no service or module `{name}` to enable"));
            let last: Vec<&str> = modules.iter().map(|m| m.rsplit('.').next().unwrap_or(m)).collect();
            let close: Vec<String> = suggest::closest(name, last.iter().copied(), 3)
                .into_iter()
                .filter_map(|c| modules.iter().find(|m| m.rsplit('.').next() == Some(c)))
                .map(|m| format!("`{m}`"))
                .collect();
            Err(if close.is_empty() {
                diagnostic.with_help(format!("`lnix option search {name}` finds options"))
            } else {
                diagnostic.with_help(format!("did you mean {}?", or_list(&close)))
            })
        }
        _ => Err(ambiguous(name, &suggested)),
    }
}

fn ambiguous(name: &str, modules: &[&str]) -> Diagnostic {
    let names: Vec<String> = modules.iter().map(|m| format!("`{m}`")).collect();
    Diagnostic::error(format!("`{name}` could be any of several modules"))
        .with_help(format!("name the one you mean: {}", or_list(&names)))
}

/// The settings (`path`, value) the recipes of the packages in `config` make.
fn recipe_settings(system: &System, config: &Config) -> Vec<(String, String)> {
    let names: Vec<String> = config
        .packages()
        .unwrap_or_default()
        .iter()
        .map(|p| version::base(&p.name).to_owned())
        .collect();
    if names.is_empty() {
        return Vec::new();
    }
    let mut settings = Vec::new();
    for info in system.query(&names).unwrap_or_default() {
        if let Some(recipe) = &info.recipe {
            manage::flatten(&recipe.set, String::new(), &mut settings);
        }
    }
    settings
}
