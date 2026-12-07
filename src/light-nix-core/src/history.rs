//! What changed between two versions of lightnix.toml, for `lnix history`
//! and `lnix rollback`: packages installed and removed, and settings.

use toml_edit::{DocumentMut, Item, Value};

use crate::config::LIGHTNIX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Installed(String),
    Removed(String),
    /// A setting, by its dotted path, as it was and is now (`None`: not set).
    Set {
        path: String,
        old: Option<String>,
        new: Option<String>,
    },
}

impl std::fmt::Display for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Change::Installed(name) => write!(f, "+ {name}"),
            Change::Removed(name) => write!(f, "- {name}"),
            Change::Set { path, old: None, new: Some(new) } => write!(f, "{path} = {new}"),
            Change::Set { path, old: Some(old), new: None } => write!(f, "{path} (was {old}) unset"),
            Change::Set { path, old: Some(old), new: Some(new) } => write!(f, "{path} = {new} (was {old})"),
            Change::Set { path, .. } => write!(f, "{path}"),
        }
    }
}

/// The changes from `old` to `new`, both the text of a lightnix.toml. Text
/// that does not parse counts as an empty file.
pub fn changes(old: &str, new: &str) -> Vec<Change> {
    let old = settings(old);
    let new = settings(new);
    let mut changes = Vec::new();
    let packages = |s: &Settings| s.packages.clone();
    for name in packages(&new).iter().filter(|n| !old.packages.contains(n)) {
        changes.push(Change::Installed(name.clone()));
    }
    for name in packages(&old).iter().filter(|n| !new.packages.contains(n)) {
        changes.push(Change::Removed(name.clone()));
    }
    for (path, value) in &new.values {
        let before = old.values.iter().find(|(p, _)| p == path).map(|(_, v)| v);
        if before != Some(value) {
            changes.push(Change::Set {
                path: path.clone(),
                old: before.cloned(),
                new: Some(value.clone()),
            });
        }
    }
    for (path, value) in &old.values {
        if !new.values.iter().any(|(p, _)| p == path) {
            changes.push(Change::Set {
                path: path.clone(),
                old: Some(value.clone()),
                new: None,
            });
        }
    }
    changes
}

#[derive(Default)]
struct Settings {
    /// `lightnix.packages`, as names (with `{ name = ... }` tables shown inline).
    packages: Vec<String>,
    /// Every other value by its dotted path; arrays and inline tables are
    /// values of their own.
    values: Vec<(String, String)>,
}

fn settings(text: &str) -> Settings {
    let Ok(doc) = text.parse::<DocumentMut>() else {
        return Settings::default();
    };
    let mut settings = Settings::default();
    walk(doc.as_item(), &mut Vec::new(), &mut settings);
    settings
}

fn walk(item: &Item, path: &mut Vec<String>, out: &mut Settings) {
    if let Some(table) = item.as_table_like()
        && !item.is_inline_table()
    {
        for (key, item) in table.iter() {
            path.push(key.to_owned());
            walk(item, path, out);
            path.pop();
        }
        return;
    }
    if let Some(table) = item.as_inline_table() {
        for (key, value) in table.iter() {
            path.push(key.to_owned());
            walk(&Item::Value(value.clone()), path, out);
            path.pop();
        }
        return;
    }
    let Some(value) = item.as_value() else { return };
    if path.len() == 2
        && path[0] == LIGHTNIX
        && path[1] == "packages"
        && let Some(array) = value.as_array()
    {
        out.packages = array.iter().map(package_name).collect();
        return;
    }
    let shown: Vec<String> = path.iter().map(|k| key(k)).collect();
    out.values.push((shown.join("."), plain(value)));
}

fn package_name(value: &Value) -> String {
    match value {
        Value::String(s) => s.value().clone(),
        other => plain(other),
    }
}

/// A value as written, without comments and line breaks.
fn plain(value: &Value) -> String {
    let mut value = value.clone();
    value.decor_mut().clear();
    match &mut value {
        Value::Array(array) => {
            for v in array.iter_mut() {
                v.decor_mut().clear();
                v.decor_mut().set_prefix(" ");
            }
            array.set_trailing("");
            array.set_trailing_comma(false);
            if let Some(first) = array.get_mut(0) {
                first.decor_mut().set_prefix("");
            }
        }
        Value::InlineTable(table) => table.fmt(),
        _ => {}
    }
    let text = value.to_string();
    // Multi-line strings are shown on one line.
    if text.contains('\n') {
        let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        return shorten(&flat, 60);
    }
    shorten(&text, 60)
}

fn shorten(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn key(name: &str) -> String {
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        name.to_owned()
    } else {
        format!("\"{name}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_and_settings() {
        let old = r#"
[lightnix]
packages = ["vim", "git"]

[services.openssh]
enable = true

[users.users."a.b"]
extraGroups = ["wheel"]
"#;
        let new = r#"
[lightnix]
packages = [
  "vim",
  { name = "steam", recipe = "plain" },
]
primaryUser = "alice"

[users.users."a.b"]
extraGroups = [
  "wheel",
  "video", # comment
]
"#;
        let changes: Vec<String> = changes(old, new).iter().map(ToString::to_string).collect();
        assert_eq!(
            changes,
            [
                r#"+ { name = "steam", recipe = "plain" }"#,
                "- git",
                r#"lightnix.primaryUser = "alice""#,
                r#"users.users."a.b".extraGroups = ["wheel", "video"] (was ["wheel"])"#,
                "services.openssh.enable (was true) unset",
            ]
        );
    }

    #[test]
    fn same_settings_written_differently() {
        let old = "a.b = 1\n";
        let new = "# comment\n[a]\nb = 1\n";
        assert!(changes(old, new).is_empty());
    }
}
