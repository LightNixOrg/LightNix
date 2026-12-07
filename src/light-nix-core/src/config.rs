//! Editing `lightnix.toml` while keeping the user's formatting and comments.
//!
//! New keys go where a person would put them: below an existing table header
//! or dotted key with the same prefix when there is one, and otherwise in the
//! style the file already uses at that level. Top-level dotted keys are only
//! added to files that have some (in a file starting with a comment and
//! `[lightnix]`, they would land above the comment); elsewhere, and below
//! tables that only exist as a header prefix (`users.users` of
//! `[users.users.alice]`), the option's parent gets a `[header]` of its own.

use std::fmt;

use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value};

pub const LIGHTNIX: &str = "lightnix";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(transparent)]
    Parse(#[from] toml_edit::TomlError),
    #[error("`{0}` is not a valid key path")]
    InvalidPath(String),
    #[error("`{0}` is already set to a value that is not a table")]
    NotATable(String),
    #[error("`{0}` is a table; set the options inside it instead")]
    IsATable(String),
    #[error("`{path}` must be {expected}")]
    Unexpected { path: String, expected: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEntry {
    pub name: String,
    /// Recipe chosen explicitly with `{ name = ..., recipe = ... }`.
    pub recipe: Option<String>,
    /// Arguments of `.override`, with `{ name = ..., override = { ... } }`:
    /// names and values as written.
    pub overrides: Vec<(String, String)>,
}

/// A flake of `lightnix.inputs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputEntry {
    pub name: String,
    pub url: String,
    /// Its modules to import.
    pub modules: Vec<String>,
    /// Whether the binary caches of its nixConfig are used.
    pub caches: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowUnfree {
    All,
    Only(Vec<String>),
}

impl AllowUnfree {
    pub fn allows(&self, name: &str) -> bool {
        match self {
            AllowUnfree::All => true,
            AllowUnfree::Only(names) => names.iter().any(|n| n == name),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    doc: DocumentMut,
}

impl Config {
    pub fn parse(source: &str) -> Result<Self, ConfigError> {
        Ok(Self { doc: source.parse()? })
    }

    pub fn get(&self, path: &[&str]) -> Option<&Item> {
        let mut item = self.doc.as_item();
        for key in path {
            item = item.as_table_like()?.get(key)?;
        }
        Some(item)
    }

    fn get_mut(&mut self, path: &[&str]) -> Option<&mut Item> {
        let mut item = self.doc.as_item_mut();
        for key in path {
            item = item.as_table_like_mut()?.get_mut(key)?;
        }
        Some(item)
    }

    /// Sets the option at `path`, keeping the decoration (e.g. a trailing
    /// comment) of a value it replaces.
    pub fn set(&mut self, path: &[&str], mut value: Value) -> Result<(), ConfigError> {
        if path.is_empty() {
            return Err(ConfigError::InvalidPath(String::new()));
        }
        value.decor_mut().clear();
        let walk = Walk { path, depth: 0 };
        set_in_table(self.doc.as_table_mut(), walk, value, true)
    }

    /// Removes the option at `path`, and the dotted tables that only existed
    /// to hold it. Returns whether it was set.
    pub fn unset(&mut self, path: &[&str]) -> bool {
        !path.is_empty() && unset_in_table(self.doc.as_table_mut(), path)
    }

    pub fn packages(&self) -> Result<Vec<PackageEntry>, ConfigError> {
        let Some(item) = self.get(&[LIGHTNIX, "packages"]) else {
            return Ok(Vec::new());
        };
        let unexpected = || ConfigError::Unexpected {
            path: "lightnix.packages".into(),
            expected: "a list of package names or `{ name = ..., recipe = ... }` tables",
        };
        item.as_array()
            .ok_or_else(unexpected)?
            .iter()
            .map(|value| package_entry(value).ok_or_else(unexpected))
            .collect()
    }

    /// Appends `name` to `lightnix.packages`; returns false if it is listed already.
    pub fn add_package(&mut self, name: &str) -> Result<bool, ConfigError> {
        if self.packages()?.iter().any(|p| p.name == name) {
            return Ok(false);
        }
        push(self.array_mut(&[LIGHTNIX, "packages"])?, name.into());
        Ok(true)
    }

    /// Lists `name` in `lightnix.packages` with a recipe chosen for it and
    /// arguments for its `.override`, as `{ name = ..., recipe = ...,
    /// override = { ... } }` (a plain name without them), in place of an
    /// entry of that name.
    pub fn put_package(
        &mut self,
        name: &str,
        recipe: Option<&str>,
        overrides: &[(String, Value)],
    ) -> Result<(), ConfigError> {
        let value: Value = if recipe.is_none() && overrides.is_empty() {
            name.into()
        } else {
            let mut table = InlineTable::new();
            table.insert("name", name.into());
            if let Some(recipe) = recipe {
                table.insert("recipe", recipe.into());
            }
            if !overrides.is_empty() {
                let mut args = InlineTable::new();
                for (key, value) in overrides {
                    let mut value = value.clone();
                    value.decor_mut().clear();
                    args.insert(key, value);
                }
                args.fmt();
                table.insert("override", Value::InlineTable(args));
            }
            table.fmt();
            Value::InlineTable(table)
        };
        let array = self.array_mut(&[LIGHTNIX, "packages"])?;
        let index = array.iter().position(|v| package_entry(v).is_some_and(|p| p.name == name));
        match index {
            Some(index) => {
                let decor = array.get(index).expect("found").decor().clone();
                let mut value = value;
                *value.decor_mut() = decor;
                array.replace_formatted(index, value);
            }
            None => push(array, value),
        }
        Ok(())
    }

    /// Removes `name` from `lightnix.packages`; returns false if it was not listed.
    pub fn remove_package(&mut self, name: &str) -> Result<bool, ConfigError> {
        if !self.packages()?.iter().any(|p| p.name == name) {
            return Ok(false);
        }
        let array = self.array_mut(&[LIGHTNIX, "packages"])?;
        remove_where(array, |v| package_entry(v).is_some_and(|p| p.name == name));
        Ok(true)
    }

    pub fn allow_unfree(&self) -> Result<AllowUnfree, ConfigError> {
        let unexpected = || ConfigError::Unexpected {
            path: "lightnix.allowUnfree".into(),
            expected: "a boolean or a list of package names",
        };
        match self.get(&[LIGHTNIX, "allowUnfree"]) {
            None => Ok(AllowUnfree::Only(Vec::new())),
            Some(item) => match item.as_value().ok_or_else(unexpected)? {
                Value::Boolean(b) if *b.value() => Ok(AllowUnfree::All),
                Value::Boolean(_) => Ok(AllowUnfree::Only(Vec::new())),
                Value::Array(array) => array
                    .iter()
                    .map(|v| v.as_str().map(str::to_owned).ok_or_else(unexpected))
                    .collect::<Result<_, _>>()
                    .map(AllowUnfree::Only),
                _ => Err(unexpected()),
            },
        }
    }

    /// Adds `name` to `lightnix.allowUnfree`; returns false if it is allowed already.
    pub fn add_unfree(&mut self, name: &str) -> Result<bool, ConfigError> {
        if self.allow_unfree()?.allows(name) {
            return Ok(false);
        }
        if self.get(&[LIGHTNIX, "allowUnfree"]).is_some_and(|i| i.is_bool()) {
            // `allowUnfree = false`
            self.unset(&[LIGHTNIX, "allowUnfree"]);
        }
        push(self.array_mut(&[LIGHTNIX, "allowUnfree"])?, name.into());
        Ok(true)
    }

    /// Removes `name` from a `lightnix.allowUnfree` list; returns false if it
    /// was not listed (including when all unfree packages are allowed).
    pub fn remove_unfree(&mut self, name: &str) -> Result<bool, ConfigError> {
        match self.allow_unfree()? {
            AllowUnfree::Only(names) if names.iter().any(|n| n == name) => {
                let array = self.array_mut(&[LIGHTNIX, "allowUnfree"])?;
                remove_where(array, |v| v.as_str() == Some(name));
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Appends `value` to the list at `path`, creating it; returns false if
    /// the list has it already.
    pub fn add_to_list(&mut self, path: &[&str], value: Value) -> Result<bool, ConfigError> {
        let array = self.array_mut(path)?;
        if array.iter().any(|v| same_value(v, &value)) {
            return Ok(false);
        }
        push(array, value);
        Ok(true)
    }

    /// Removes `value` from the list at `path`, and the list once it is
    /// empty; returns false if the list does not have it.
    pub fn remove_from_list(&mut self, path: &[&str], value: &Value) -> Result<bool, ConfigError> {
        let Some(item) = self.get(path) else {
            return Ok(false);
        };
        let has = item
            .as_array()
            .ok_or_else(|| ConfigError::Unexpected {
                path: path.join("."),
                expected: "a list",
            })?
            .iter()
            .any(|v| same_value(v, value));
        if !has {
            return Ok(false);
        }
        let array = self.array_mut(path)?;
        remove_where(array, |v| same_value(v, value));
        if array.is_empty() {
            self.unset(path);
        }
        Ok(true)
    }

    /// Writes `lines` as a comment above the option at `path`, where the
    /// option's key starts its line (not inside a dotted key). Returns
    /// whether it could.
    pub fn comment(&mut self, path: &[&str], lines: &[String]) -> bool {
        let Some((last, parents)) = path.split_last() else {
            return false;
        };
        let mut table = self.doc.as_table_mut() as &mut dyn toml_edit::TableLike;
        for key in parents {
            let Some(item) = table.get_mut(key) else { return false };
            let Some(inner) = item.as_table_like_mut() else { return false };
            table = inner;
        }
        if table.is_dotted() {
            return false;
        }
        let Some(mut key) = table.key_mut(last) else { return false };
        let text: String = lines.iter().map(|line| format!("# {line}\n").replace("# \n", "#\n")).collect();
        let prefix = key.leaf_decor().prefix().and_then(|p| p.as_str()).unwrap_or("").to_owned();
        key.leaf_decor_mut().set_prefix(format!("{prefix}{text}"));
        true
    }

    /// `lightnix.inputs`: flakes to take packages and modules from.
    pub fn inputs(&self) -> Result<Vec<InputEntry>, ConfigError> {
        let Some(item) = self.get(&[LIGHTNIX, "inputs"]) else {
            return Ok(Vec::new());
        };
        let unexpected = |path: String| ConfigError::Unexpected {
            path,
            expected: "a table of inputs, each with a `url`",
        };
        let table = item.as_table_like().ok_or_else(|| unexpected("lightnix.inputs".into()))?;
        table
            .iter()
            .map(|(name, input)| {
                let path = || format!("lightnix.inputs.{name}");
                let input = input.as_table_like().ok_or_else(|| unexpected(path()))?;
                let url = input.get("url").and_then(Item::as_str).ok_or_else(|| unexpected(path()))?;
                let modules = match input.get("modules") {
                    None => Vec::new(),
                    Some(item) => item
                        .as_array()
                        .and_then(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect())
                        .ok_or_else(|| ConfigError::Unexpected {
                            path: format!("{}.modules", path()),
                            expected: "a list of module names",
                        })?,
                };
                let caches = input.get("caches").and_then(Item::as_bool).unwrap_or(false);
                Ok(InputEntry {
                    name: name.to_owned(),
                    url: url.to_owned(),
                    modules,
                    caches,
                })
            })
            .collect()
    }

    pub fn primary_user(&self) -> Option<&str> {
        self.get(&[LIGHTNIX, "primaryUser"])?.as_str()
    }

    /// The array at `path`, created empty if it is not set.
    fn array_mut(&mut self, path: &[&str]) -> Result<&mut Array, ConfigError> {
        if self.get(path).is_none() {
            self.set(path, Value::Array(Array::new()))?;
        }
        self.get_mut(path)
            .and_then(Item::as_array_mut)
            .ok_or_else(|| ConfigError::Unexpected {
                path: path.join("."),
                expected: "a list",
            })
    }
}

impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.doc.fmt(f)
    }
}

/// Parses a dotted key path as written in TOML, e.g. `users.users."alice".shell`.
pub fn parse_path(path: &str) -> Result<Vec<String>, ConfigError> {
    let keys = toml_edit::Key::parse(path).map_err(|_| ConfigError::InvalidPath(path.into()))?;
    Ok(keys.iter().map(|k| k.get().to_owned()).collect())
}

/// `text` with a `#:schema` directive in its first line, which points
/// editors (taplo, tombi) to a JSON Schema; `None` when the comments that
/// start the file have one already.
pub fn add_schema_directive(text: &str, schema: &str) -> Option<String> {
    let has = text
        .lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with('#'))
        .any(|line| line.starts_with("#:schema"));
    (!has).then(|| format!("#:schema {schema}\n{text}"))
}

/// Parses a value given on the command line: TOML syntax when it is valid
/// TOML (`true`, `22`, `["a", "b"]`, `"quoted"`), a string otherwise.
pub fn parse_value(value: &str) -> Value {
    value.parse::<Value>().unwrap_or_else(|_| value.into())
}

/// Whether two values are the same, however they are formatted.
fn same_value(a: &Value, b: &Value) -> bool {
    let plain = |v: &Value| {
        let mut v = v.clone();
        v.decor_mut().clear();
        v.to_string()
    };
    match (a, b) {
        (Value::String(a), Value::String(b)) => a.value() == b.value(),
        _ => plain(a) == plain(b),
    }
}

fn package_entry(value: &Value) -> Option<PackageEntry> {
    match value {
        Value::String(name) => Some(PackageEntry {
            name: name.value().clone(),
            recipe: None,
            overrides: Vec::new(),
        }),
        Value::InlineTable(table) => Some(PackageEntry {
            name: table.get("name")?.as_str()?.to_owned(),
            recipe: table.get("recipe").and_then(Value::as_str).map(str::to_owned),
            overrides: table
                .get("override")
                .and_then(Value::as_inline_table)
                .map(|o| {
                    o.iter()
                        .map(|(k, v)| {
                            let mut v = v.clone();
                            v.decor_mut().clear();
                            (k.to_owned(), v.to_string())
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct Walk<'a> {
    path: &'a [&'a str],
    depth: usize,
}

impl Walk<'_> {
    fn key(&self) -> &str {
        self.path[self.depth]
    }

    fn is_leaf(&self) -> bool {
        self.depth + 1 == self.path.len()
    }

    fn next(self) -> Self {
        Self {
            depth: self.depth + 1,
            ..self
        }
    }

    fn shown(&self) -> String {
        self.path[..=self.depth].join(".")
    }
}

fn set_in_table(table: &mut Table, walk: Walk, value: Value, is_root: bool) -> Result<(), ConfigError> {
    let key = walk.key();
    if walk.is_leaf() {
        return match table.get_mut(key) {
            Some(Item::Value(old)) => {
                replace_value(old, value);
                Ok(())
            }
            Some(Item::None) | None => {
                // The header of a table that only existed as a prefix now has
                // to be written out.
                table.set_implicit(false);
                table.insert(key, Item::Value(value));
                Ok(())
            }
            Some(_) => Err(ConfigError::IsATable(walk.shown())),
        };
    }
    if !table.contains_key(key) {
        let headers = if is_root {
            key == LIGHTNIX || !has_values(table)
        } else {
            table.is_implicit() && !table.is_dotted()
        };
        let mut child = Table::new();
        if headers {
            // Only the table holding the option gets a header.
            child.set_implicit(walk.depth + 2 < walk.path.len());
        } else {
            child.set_dotted(true);
        }
        table.insert(key, Item::Table(child));
    }
    match table.get_mut(key) {
        Some(Item::Table(child)) => set_in_table(child, walk.next(), value, false),
        Some(Item::Value(Value::InlineTable(child))) => set_in_inline(child, walk.next(), value),
        _ => Err(ConfigError::NotATable(walk.shown())),
    }
}

/// Whether `table` has key-value pairs of its own (written before any header).
fn has_values(table: &Table) -> bool {
    table
        .iter()
        .any(|(_, item)| item.is_value() || item.as_table().is_some_and(Table::is_dotted))
}

fn set_in_inline(table: &mut InlineTable, walk: Walk, value: Value) -> Result<(), ConfigError> {
    let key = walk.key();
    if walk.is_leaf() {
        return match table.get_mut(key) {
            Some(Value::InlineTable(_)) => Err(ConfigError::IsATable(walk.shown())),
            Some(old) => {
                replace_value(old, value);
                Ok(())
            }
            None => {
                insert_inline(table, key, value);
                Ok(())
            }
        };
    }
    if !table.contains_key(key) {
        let mut child = InlineTable::new();
        child.set_dotted(true);
        insert_inline(table, key, Value::InlineTable(child));
    }
    match table.get_mut(key) {
        Some(Value::InlineTable(child)) => set_in_inline(child, walk.next(), value),
        _ => Err(ConfigError::NotATable(walk.shown())),
    }
}

/// Inserts at the end, moving the space before `}` behind the new value.
fn insert_inline(table: &mut InlineTable, key: &str, mut value: Value) {
    if let Some((_, last)) = table.iter_mut().last() {
        let suffix = last.decor().suffix().and_then(|s| s.as_str()).unwrap_or("").to_owned();
        if suffix.trim().is_empty() {
            last.decor_mut().set_suffix("");
            value.decor_mut().set_suffix(suffix);
        }
    }
    table.insert(key, value);
}

fn replace_value(old: &mut Value, mut value: Value) {
    *value.decor_mut() = old.decor().clone();
    *old = value;
}

fn unset_in_table(table: &mut Table, path: &[&str]) -> bool {
    let (key, rest) = path.split_first().expect("path is not empty");
    if rest.is_empty() {
        return table.remove(key).is_some();
    }
    let removed = match table.get_mut(key) {
        Some(Item::Table(child)) => unset_in_table(child, rest),
        Some(Item::Value(Value::InlineTable(child))) => unset_in_inline(child, rest),
        _ => false,
    };
    // Headers the user wrote stay, even when empty.
    let prune = match table.get(key) {
        Some(Item::Table(child)) => child.is_empty() && (child.is_dotted() || child.is_implicit()),
        Some(Item::Value(Value::InlineTable(child))) => child.is_empty() && child.is_dotted(),
        _ => false,
    };
    if removed && prune {
        table.remove(key);
    }
    removed
}

fn unset_in_inline(table: &mut InlineTable, path: &[&str]) -> bool {
    let (key, rest) = path.split_first().expect("path is not empty");
    if rest.is_empty() {
        return table.remove(key).is_some();
    }
    let removed = match table.get_mut(key) {
        Some(Value::InlineTable(child)) => unset_in_inline(child, rest),
        _ => false,
    };
    if removed && matches!(table.get(key), Some(Value::InlineTable(c)) if c.is_empty()) {
        table.remove(key);
    }
    removed
}

/// Arrays longer than this are written one element per line.
const MAX_INLINE_ARRAY: usize = 72;

/// Appends `value`, formatted like the elements before it.
fn push(array: &mut Array, mut value: Value) {
    let prefix = match array.iter().last() {
        // Keep only the indentation of the previous element, not its comments.
        Some(last) => match raw_prefix(last).rfind('\n') {
            Some(newline) => format!("\n{}", &raw_prefix(last)[newline + 1..]),
            None => " ".to_owned(),
        },
        None if array.trailing().as_str().is_some_and(|t| t.contains('\n')) => "\n  ".to_owned(),
        None => String::new(),
    };
    value.decor_mut().set_prefix(prefix);
    value.decor_mut().set_suffix("");
    array.push_formatted(value);
    if !is_multiline(array) && array.to_string().trim().len() > MAX_INLINE_ARRAY {
        for value in array.iter_mut() {
            value.decor_mut().set_prefix("\n  ");
            value.decor_mut().set_suffix("");
        }
        array.set_trailing_comma(true);
        array.set_trailing("\n");
    }
}

fn remove_where(array: &mut Array, remove: impl Fn(&Value) -> bool) {
    array.retain(|v| !remove(v));
    if array.is_empty() {
        array.set_trailing_comma(false);
        array.set_trailing("");
    } else if !is_multiline(array) {
        array.get_mut(0).expect("not empty").decor_mut().set_prefix("");
    }
}

fn is_multiline(array: &Array) -> bool {
    array.iter().any(|v| raw_prefix(v).contains('\n'))
}

fn raw_prefix(value: &Value) -> &str {
    value.decor().prefix().and_then(|p| p.as_str()).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(source: &str, f: impl FnOnce(&mut Config)) -> String {
        let mut config = Config::parse(source).unwrap();
        f(&mut config);
        let out = config.to_string();
        // Whatever we produce must stay valid TOML.
        Config::parse(&out).unwrap_or_else(|e| panic!("invalid output:\n{out}\n{e}"));
        out
    }

    fn set(config: &mut Config, path: &str, value: &str) {
        let path = parse_path(path).unwrap();
        let path: Vec<&str> = path.iter().map(String::as_str).collect();
        config.set(&path, parse_value(value)).unwrap();
    }

    #[test]
    fn adds_packages_to_an_existing_list() {
        let out = edit(
            "# my system\n[lightnix]\npackages = [\"firefox\"] # browsers\n",
            |c| assert!(c.add_package("git").unwrap()),
        );
        assert_eq!(out, "# my system\n[lightnix]\npackages = [\"firefox\", \"git\"] # browsers\n");
    }

    #[test]
    fn keeps_multiline_lists_multiline() {
        let source = "[lightnix]\npackages = [\n  # web\n  \"firefox\",\n  { name = \"zsh\", recipe = \"plain\" },\n]\n";
        let out = edit(source, |c| {
            assert!(c.add_package("git").unwrap());
            assert!(!c.add_package("zsh").unwrap());
        });
        assert_eq!(
            out,
            "[lightnix]\npackages = [\n  # web\n  \"firefox\",\n  { name = \"zsh\", recipe = \"plain\" },\n  \"git\",\n]\n"
        );
    }

    #[test]
    fn wraps_long_lists() {
        let out = edit("[lightnix]\npackages = []\n", |c| {
            for name in ["firefox", "thunderbird", "libreoffice", "gimp", "inkscape", "vlc", "git"] {
                c.add_package(name).unwrap();
            }
        });
        assert!(out.starts_with("[lightnix]\npackages = [\n  \"firefox\",\n  \"thunderbird\",\n"), "{out}");
        assert!(out.ends_with("  \"git\",\n]\n"), "{out}");
    }

    #[test]
    fn creates_the_lightnix_table() {
        let out = edit("system.stateVersion = \"26.05\"\n", |c| {
            c.add_package("firefox").unwrap();
        });
        assert_eq!(out, "system.stateVersion = \"26.05\"\n\n[lightnix]\npackages = [\"firefox\"]\n");
    }

    #[test]
    fn removes_packages() {
        let source = "[lightnix]\npackages = [\"firefox\", { name = \"zsh\", recipe = \"plain\" }, \"git\"]\n";
        let out = edit(source, |c| {
            assert!(c.remove_package("firefox").unwrap());
            assert!(c.remove_package("zsh").unwrap());
            assert!(!c.remove_package("steam").unwrap());
        });
        assert_eq!(out, "[lightnix]\npackages = [\"git\"]\n");
        let out = edit("[lightnix]\npackages = [\n  \"git\",\n]\n", |c| {
            c.remove_package("git").unwrap();
        });
        assert_eq!(out, "[lightnix]\npackages = []\n");
    }

    #[test]
    fn manages_unfree_allowances() {
        let out = edit("[lightnix]\npackages = []\n", |c| {
            assert!(c.add_unfree("steam").unwrap());
            assert!(!c.add_unfree("steam").unwrap());
            assert!(c.add_unfree("vscode").unwrap());
            assert!(c.remove_unfree("steam").unwrap());
        });
        assert_eq!(out, "[lightnix]\npackages = []\nallowUnfree = [\"vscode\"]\n");
        edit("[lightnix]\nallowUnfree = true\n", |c| {
            assert_eq!(c.allow_unfree().unwrap(), AllowUnfree::All);
            assert!(!c.add_unfree("steam").unwrap());
            assert!(!c.remove_unfree("steam").unwrap());
        });
        let out = edit("[lightnix]\nallowUnfree = false\n", |c| {
            assert!(c.add_unfree("steam").unwrap());
        });
        assert_eq!(out, "[lightnix]\nallowUnfree = [\"steam\"]\n");
    }

    #[test]
    fn replaces_values_in_place() {
        let source = "networking.hostName = \"old\" # keep me\n\n[services.openssh]\nenable = false\n";
        let out = edit(source, |c| {
            set(c, "networking.hostName", "new");
            set(c, "services.openssh.enable", "true");
        });
        assert_eq!(out, "networking.hostName = \"new\" # keep me\n\n[services.openssh]\nenable = true\n");
    }

    #[test]
    fn inserts_next_to_related_keys() {
        let source = "\
system.stateVersion = \"26.05\"
services.openssh.enable = true

[users.users.alice]
isNormalUser = true
";
        let out = edit(source, |c| {
            set(c, "services.openssh.ports", "[2222]");
            set(c, "time.timeZone", "Asia/Tokyo");
            set(c, "users.users.alice.extraGroups", r#"["wheel"]"#);
            set(c, "users.users.bob.isNormalUser", "true");
        });
        assert_eq!(
            out,
            "\
system.stateVersion = \"26.05\"
services.openssh.enable = true
services.openssh.ports = [2222]
time.timeZone = \"Asia/Tokyo\"

[users.users.alice]
isNormalUser = true
extraGroups = [\"wheel\"]

[users.users.bob]
isNormalUser = true
"
        );
    }

    #[test]
    fn adds_headers_below_a_leading_comment() {
        let source = "# My machine\n\n[lightnix]\npackages = []\n";
        let out = edit(source, |c| {
            set(c, "services.openssh.enable", "true");
            set(c, "services.openssh.settings.PermitRootLogin", "no");
            set(c, "time.timeZone", "Asia/Tokyo");
            set(c, "users.users.alice.isNormalUser", "true");
            set(c, "lightnix.primaryUser", "alice");
        });
        assert_eq!(
            out,
            "\
# My machine

[lightnix]
packages = []
primaryUser = \"alice\"

[services.openssh]
enable = true
settings.PermitRootLogin = \"no\"

[time]
timeZone = \"Asia/Tokyo\"

[users.users.alice]
isNormalUser = true
"
        );
    }

    #[test]
    fn writes_out_implicit_headers() {
        let out = edit("[services.openssh.settings]\nPermitRootLogin = \"no\"\n", |c| {
            set(c, "services.openssh.enable", "true");
        });
        assert!(out.contains("[services.openssh]\nenable = true\n"), "{out}");
        assert!(out.contains("[services.openssh.settings]\nPermitRootLogin = \"no\"\n"), "{out}");
    }

    #[test]
    fn sets_inside_inline_tables() {
        let out = edit("services.openssh = { enable = true }\n", |c| {
            set(c, "services.openssh.settings.PermitRootLogin", "no");
        });
        assert_eq!(
            out,
            "services.openssh = { enable = true, settings.PermitRootLogin = \"no\" }\n"
        );
    }

    #[test]
    fn rejects_conflicting_paths() {
        let mut config = Config::parse("services.openssh = true\n").unwrap();
        assert!(matches!(
            config.set(&["services", "openssh", "enable"], true.into()),
            Err(ConfigError::NotATable(p)) if p == "services.openssh"
        ));
        assert!(matches!(
            config.set(&["services"], true.into()),
            Err(ConfigError::IsATable(p)) if p == "services"
        ));
    }

    #[test]
    fn unsets_and_prunes_dotted_tables() {
        let source = "services.openssh.enable = true\ntime.timeZone = \"UTC\"\n\n[services.nginx]\nenable = true\n";
        let out = edit(source, |c| {
            assert!(c.unset(&["services", "openssh", "enable"]));
            assert!(c.unset(&["services", "nginx", "enable"]));
            assert!(!c.unset(&["services", "nginx", "enable"]));
        });
        assert_eq!(out, "time.timeZone = \"UTC\"\n\n[services.nginx]\n");
    }

    #[test]
    fn parses_cli_values() {
        assert_eq!(parse_value("true").as_bool(), Some(true));
        assert_eq!(parse_value("22").as_integer(), Some(22));
        assert_eq!(parse_value("nixos").as_str(), Some("nixos"));
        assert_eq!(parse_value("\"true\"").as_str(), Some("true"));
        assert_eq!(parse_value("null").as_str(), Some("null"));
        assert_eq!(parse_value("[\"a\", \"b\"]").as_array().map(Array::len), Some(2));
        assert_eq!(
            parse_path("users.users.\"a.b\".shell").unwrap(),
            ["users", "users", "a.b", "shell"]
        );
        assert!(parse_path("a..b").is_err());
    }

    #[test]
    fn adds_a_schema_directive_once() {
        let text = "# settings\n\n[lightnix]\npackages = []\n";
        let added = add_schema_directive(text, "./lightnix/schema.json").unwrap();
        assert_eq!(added, format!("#:schema ./lightnix/schema.json\n{text}"));
        assert_eq!(add_schema_directive(&added, "./lightnix/schema.json"), None);
        let later = "# settings\n#:schema ./other.json\nx = 1\n";
        assert_eq!(add_schema_directive(later, "./lightnix/schema.json"), None);
        // Only the comments that start the file count.
        let inside = "x = 1\n#:schema ./other.json\n";
        assert!(add_schema_directive(inside, "./lightnix/schema.json").is_some());
    }

    #[test]
    fn puts_packages_with_overrides() {
        let source = "[lightnix]\npackages = [\n  \"vim\", # editor\n  \"gtk-theme\",\n]\n";
        let mut config = Config::parse(source).unwrap();
        let overrides = [
            ("variant".to_owned(), Value::from("mocha")),
            ("accents".to_owned(), parse_value(r#"["blue"]"#)),
        ];
        config.put_package("vim", None, &overrides[..1]).unwrap();
        config.put_package("gtk-theme", Some("plain"), &overrides).unwrap();
        config.put_package("hello", None, &[]).unwrap();
        assert_eq!(
            config.to_string(),
            "[lightnix]\npackages = [\n  { name = \"vim\", override = { variant = \"mocha\" } }, # editor\n  \
             { name = \"gtk-theme\", recipe = \"plain\", override = { variant = \"mocha\", accents = [\"blue\"] } },\n  \
             \"hello\",\n]\n"
        );
        let packages = config.packages().unwrap();
        assert_eq!(packages[1].recipe.as_deref(), Some("plain"));
        assert_eq!(
            packages[1].overrides,
            [
                ("variant".to_owned(), "\"mocha\"".to_owned()),
                ("accents".to_owned(), "[\"blue\"]".to_owned())
            ]
        );
        // Back to a plain name.
        config.put_package("vim", None, &[]).unwrap();
        assert!(config.to_string().contains("  \"vim\", # editor\n"));
    }

    #[test]
    fn adds_to_and_removes_from_lists() {
        let groups = ["users", "users", "alice", "extraGroups"];
        let out = edit("[users.users.alice]\nextraGroups = [\"wheel\"] # admin\n", |c| {
            assert!(c.add_to_list(&groups, "video".into()).unwrap());
            assert!(!c.add_to_list(&groups, "wheel".into()).unwrap());
        });
        assert_eq!(out, "[users.users.alice]\nextraGroups = [\"wheel\", \"video\"] # admin\n");

        let out = edit(&out, |c| {
            assert!(c.remove_from_list(&groups, &"wheel".into()).unwrap());
            assert!(!c.remove_from_list(&groups, &"audio".into()).unwrap());
        });
        assert_eq!(out, "[users.users.alice]\nextraGroups = [\"video\"] # admin\n");

        // The list goes once it is empty, and lists are created.
        let out = edit(&out, |c| {
            assert!(c.remove_from_list(&groups, &"video".into()).unwrap());
            assert!(c.add_to_list(&["boot", "kernelParams"], "quiet".into()).unwrap());
        });
        assert_eq!(out, "[users.users.alice]\n\n[boot]\nkernelParams = [\"quiet\"]\n");
    }
}
