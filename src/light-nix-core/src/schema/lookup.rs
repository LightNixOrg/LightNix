//! Reading the JSON Schema lnix writes for editors (`lightnix/schema.json`,
//! see [`super::json_schema`]) back: whether an option exists, what values
//! it takes, and its documentation. `lnix set` checks values against it;
//! `lnix get`, `lnix option search` and `lnix enable` find options in it.
//!
//! Only the forms [`super::json_schema::generate`] writes are understood:
//! options are the nodes with a `description`, groups of options are objects
//! without one, and submodules are `$ref`s into `definitions`.

use std::collections::HashSet;

use serde_json::Value;

/// The JSON Schema of a lightnix.toml.
pub struct OptionSchema {
    doc: Value,
}

/// What a path names in the schema.
#[derive(Debug)]
pub enum Lookup<'a> {
    /// An option, or a value inside one (an attribute of `users.users`).
    Option(Found<'a>),
    /// A group of options, such as `services.openssh`.
    Group { children: Vec<&'a str> },
    /// No such option: the first `at` names exist, the next one does not.
    Unknown { at: usize, siblings: Vec<&'a str> },
    /// The first `at` names lead to a value that has no attributes, such as
    /// `programs.zsh.enable` of `programs.zsh.enable.x`.
    NotATable { at: usize },
    /// Anything may be written here: free-form settings, untyped options,
    /// or a schema that allows undeclared keys.
    Free,
}

#[derive(Debug)]
pub struct Found<'a> {
    /// What the value at the path must satisfy.
    pub schema: &'a Value,
    /// The innermost option the path is in, for its documentation.
    pub option: Option<OptionDoc<'a>>,
    /// Whether the path names the option itself rather than a value in it.
    pub is_option: bool,
}

/// The documentation of an option, as [`super::json_schema`] writes it into
/// `description`: the text, then facts such as `*Type:* ...`.
#[derive(Debug, Clone, Copy)]
pub struct OptionDoc<'a> {
    node: &'a Value,
}

/// An option of the schema, for searching; submodule options have
/// `<name>` (attribute sets) or `*` (lists) in their path.
#[derive(Debug, Clone)]
pub struct OptionEntry<'a> {
    pub path: String,
    pub doc: OptionDoc<'a>,
}

enum Step<'a> {
    Child(&'a Value),
    Unknown(Vec<&'a str>),
    NotATable,
    Free,
}

/// Facts appended to the description, in the order they are written.
const FACTS: &[&str] = &[
    "\n\n*Type:* ",
    "\n\n*Default:* ",
    "\n\n⚠️ ",
    "\n\nSome forms of this option",
    "\n\nPackages are written as attribute paths",
    "\n\nWrite `\"null\"`",
    "\n\n*Hidden option.*",
    "\n\n*Declared in:* ",
];

impl<'a> OptionDoc<'a> {
    fn description(&self) -> &'a str {
        self.node.get("description").and_then(Value::as_str).unwrap_or("")
    }

    /// The text of the description, without the facts.
    pub fn text(&self) -> &'a str {
        let description = self.description();
        let end = FACTS
            .iter()
            .filter_map(|fact| description.find(fact))
            .min()
            .unwrap_or(description.len());
        description[..end].trim()
    }

    /// The fact starting with `prefix` (one of [`FACTS`]), up to the next one.
    fn fact(&self, prefix: &str) -> Option<&'a str> {
        let description = self.description();
        let start = description.find(prefix)? + prefix.len();
        let rest = &description[start..];
        let end = FACTS
            .iter()
            .filter_map(|fact| rest.find(fact))
            .min()
            .unwrap_or(rest.len());
        Some(rest[..end].trim())
    }

    /// The module system's description of the type, e.g. "list of string".
    pub fn type_description(&self) -> Option<&'a str> {
        self.fact(FACTS[0])
    }

    /// The default, as written in the documentation (Nix syntax, possibly
    /// in a code block).
    pub fn default_text(&self) -> Option<String> {
        let text = self.fact(FACTS[1])?;
        let text = text.trim_start_matches("```nix").trim_end_matches("```").trim();
        Some(text.trim_matches('`').to_owned())
    }

    /// The default, when it is a plain value.
    pub fn default(&self) -> Option<&'a Value> {
        self.node.get("default")
    }

    /// Whether the option is hidden from documentation.
    pub fn hidden(&self) -> bool {
        self.description().contains(FACTS[6])
    }

    /// Whether the option cannot be set from TOML.
    pub fn nix_only(&self) -> bool {
        self.description().contains(FACTS[2].trim_start())
    }

    /// The file that declares the option.
    pub fn declared_in(&self) -> Option<&'a str> {
        self.fact(FACTS[7]).map(|f| f.trim_matches('`'))
    }
}

fn is_option(node: &Value) -> bool {
    node.get("description").is_some()
}

impl OptionSchema {
    pub fn new(doc: Value) -> Self {
        Self { doc }
    }

    pub fn parse(text: &str) -> Result<Self, serde_json::Error> {
        Ok(Self::new(serde_json::from_str(text)?))
    }

    /// Follows `$ref`s and the `allOf: [$ref]` wrapper of documented
    /// submodule options.
    fn resolve<'s>(&'s self, mut node: &'s Value) -> &'s Value {
        for _ in 0..16 {
            if let Some(reference) = node.get("$ref").and_then(Value::as_str) {
                let name = reference.trim_start_matches("#/definitions/");
                match self.doc.get("definitions").and_then(|d| d.get(name)) {
                    Some(target) => node = target,
                    None => return node,
                }
            } else if let Some([only]) = node.get("allOf").and_then(Value::as_array).map(Vec::as_slice) {
                node = only;
            } else {
                break;
            }
        }
        node
    }

    fn step<'s>(&'s self, node: &'s Value, key: &str) -> Step<'s> {
        let node = self.resolve(node);
        if let Some(branches) = node.get("anyOf").and_then(Value::as_array) {
            let mut siblings = Vec::new();
            let mut tables = false;
            for branch in branches {
                match self.step(branch, key) {
                    Step::Child(child) => return Step::Child(child),
                    Step::Free => return Step::Free,
                    Step::Unknown(names) => {
                        tables = true;
                        siblings.extend(names);
                    }
                    Step::NotATable => {}
                }
            }
            return if tables { Step::Unknown(siblings) } else { Step::NotATable };
        }
        let Some(map) = node.as_object() else {
            return Step::Free;
        };
        if map.is_empty() {
            return Step::Free;
        }
        let table = map.get("type").and_then(Value::as_str) == Some("object")
            || map.contains_key("properties")
            || map.contains_key("additionalProperties");
        if !table {
            return if ["type", "enum", "const", "not"].iter().any(|k| map.contains_key(*k)) {
                Step::NotATable
            } else {
                Step::Free
            };
        }
        if let Some(child) = map.get("properties").and_then(|p| p.get(key)) {
            return Step::Child(child);
        }
        match map.get("additionalProperties") {
            Some(Value::Bool(false)) => Step::Unknown(
                map.get("properties")
                    .and_then(Value::as_object)
                    .map(|p| p.keys().map(String::as_str).collect())
                    .unwrap_or_default(),
            ),
            Some(additional @ Value::Object(_)) => Step::Child(additional),
            _ => Step::Free,
        }
    }

    /// What `path` (dotted names, as in lightnix.toml) names.
    pub fn lookup(&self, path: &[&str]) -> Lookup<'_> {
        let mut node = &self.doc;
        let mut option = None;
        for (i, key) in path.iter().enumerate() {
            match self.step(node, key) {
                Step::Child(child) => {
                    node = child;
                    if is_option(child) {
                        option = Some(OptionDoc { node: child });
                    }
                }
                Step::Unknown(siblings) => return Lookup::Unknown { at: i, siblings },
                Step::NotATable => return Lookup::NotATable { at: i },
                Step::Free => return Lookup::Free,
            }
        }
        if option.is_none() && !path.is_empty() {
            let resolved = self.resolve(node);
            if let Some(properties) = resolved.get("properties").and_then(Value::as_object) {
                return Lookup::Group {
                    children: properties.keys().map(String::as_str).collect(),
                };
            }
        }
        Lookup::Option(Found {
            schema: node,
            option,
            is_option: is_option(node),
        })
    }

    /// Whether `value` (TOML as JSON) is valid for `schema`, as far as types,
    /// enums, ranges and declared keys go (patterns are not checked).
    pub fn accepts(&self, schema: &Value, value: &Value) -> bool {
        let schema = self.resolve(schema);
        let Some(map) = schema.as_object() else {
            return true;
        };
        if map.contains_key("not") {
            return false;
        }
        if let Some(all) = map.get("allOf").and_then(Value::as_array)
            && !all.iter().all(|s| self.accepts(s, value))
        {
            return false;
        }
        if let Some(any) = map.get("anyOf").and_then(Value::as_array)
            && !any.iter().any(|s| self.accepts(s, value))
        {
            return false;
        }
        if let Some(constant) = map.get("const")
            && constant != value
        {
            return false;
        }
        if let Some(values) = map.get("enum").and_then(Value::as_array)
            && !values.iter().any(|v| v == value || numbers_equal(v, value))
        {
            return false;
        }
        let in_range = |n: f64| {
            map.get("minimum").and_then(Value::as_f64).is_none_or(|min| n >= min)
                && map.get("maximum").and_then(Value::as_f64).is_none_or(|max| n <= max)
        };
        match map.get("type").and_then(Value::as_str) {
            None => true,
            Some("boolean") => value.is_boolean(),
            Some("integer") => value.as_i64().is_some_and(|n| in_range(n as f64)),
            Some("number") => value.as_f64().is_some_and(in_range),
            Some("string") => value.is_string(),
            Some("array") => value.as_array().is_some_and(|items| match map.get("items") {
                Some(schema) => items.iter().all(|item| self.accepts(schema, item)),
                None => true,
            }),
            Some("object") => value.as_object().is_some_and(|attrs| {
                attrs.iter().all(|(key, value)| {
                    match map.get("properties").and_then(|p| p.get(key)) {
                        Some(schema) => self.accepts(schema, value),
                        None => match map.get("additionalProperties") {
                            Some(Value::Bool(false)) => false,
                            Some(schema @ Value::Object(_)) => self.accepts(schema, value),
                            _ => true,
                        },
                    }
                })
            }),
            Some(_) => true,
        }
    }

    /// The schema of the elements of a list option, if `schema` is one.
    pub fn items<'s>(&'s self, schema: &'s Value) -> Option<&'s Value> {
        let schema = self.resolve(schema);
        if let Some(items) = schema.get("items") {
            return Some(items);
        }
        schema
            .get("anyOf")
            .and_then(Value::as_array)?
            .iter()
            .find_map(|branch| self.items(branch))
    }

    /// A short description of what `schema` takes, for errors about values
    /// inside an option, where the option's own type description does not
    /// apply.
    pub fn describe(&self, schema: &Value) -> String {
        let schema = self.resolve(schema);
        if let Some(any) = schema.get("anyOf").and_then(Value::as_array) {
            let parts: Vec<String> = any.iter().map(|s| self.describe(s)).collect();
            return parts.join(" or ");
        }
        if let Some(constant) = schema.get("const") {
            return constant.to_string();
        }
        if let Some(values) = schema.get("enum").and_then(Value::as_array) {
            let values: Vec<String> = values.iter().map(Value::to_string).collect();
            return format!("one of {}", values.join(", "));
        }
        match schema.get("type").and_then(Value::as_str) {
            Some("boolean") => "a boolean".into(),
            Some("integer") => "an integer".into(),
            Some("number") => "a number".into(),
            Some("string") => "a string".into(),
            Some("array") => match self.items(schema) {
                Some(items) => format!("a list of {}", self.describe(items).trim_start_matches("a ")),
                None => "a list".into(),
            },
            Some("object") => "a table".into(),
            _ => "anything".into(),
        }
    }

    /// Every option, including those of submodules.
    pub fn options(&self) -> Vec<OptionEntry<'_>> {
        let mut out = Vec::new();
        let mut stack = HashSet::new();
        self.walk(&self.doc, "", 0, &mut stack, &mut out);
        out
    }

    fn walk<'s>(
        &'s self,
        node: &'s Value,
        prefix: &str,
        depth: usize,
        stack: &mut HashSet<&'s str>,
        out: &mut Vec<OptionEntry<'s>>,
    ) {
        if depth > 12 {
            return;
        }
        let Some(properties) = self.resolve(node).get("properties").and_then(Value::as_object) else {
            return;
        };
        for (key, child) in properties {
            let path = join(prefix, key);
            if is_option(child) {
                out.push(OptionEntry {
                    path: path.clone(),
                    doc: OptionDoc { node: child },
                });
                self.walk_type(child, &path, depth + 1, stack, out);
            } else {
                self.walk(child, &path, depth + 1, stack, out);
            }
        }
    }

    /// The options of the submodules in an option's type.
    fn walk_type<'s>(
        &'s self,
        node: &'s Value,
        prefix: &str,
        depth: usize,
        stack: &mut HashSet<&'s str>,
        out: &mut Vec<OptionEntry<'s>>,
    ) {
        // Submodules can contain themselves (directly or not).
        let reference = definition_of(node);
        if let Some(name) = reference
            && !stack.insert(name)
        {
            return;
        }
        let resolved = self.resolve(node);
        if resolved.get("properties").is_some() {
            self.walk(resolved, prefix, depth, stack, out);
        }
        if let Some(element @ Value::Object(_)) = resolved.get("additionalProperties") {
            self.walk_type(element, &join(prefix, "<name>"), depth + 1, stack, out);
        }
        if let Some(items) = resolved.get("items") {
            self.walk_type(items, &join(prefix, "*"), depth + 1, stack, out);
        }
        if let Some(branches) = resolved.get("anyOf").and_then(Value::as_array) {
            for branch in branches {
                self.walk_type(branch, prefix, depth, stack, out);
            }
        }
        if let Some(name) = reference {
            stack.remove(name);
        }
    }
}

/// The definition a node refers to, directly or through `allOf`.
fn definition_of(node: &Value) -> Option<&str> {
    let reference = node.get("$ref").or_else(|| {
        node.get("allOf")
            .and_then(Value::as_array)
            .and_then(|all| all.first())
            .and_then(|first| first.get("$ref"))
    })?;
    reference.as_str()
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    }
}

/// `1` and `1.0` are the same number for Nix enums of numbers.
fn numbers_equal(a: &Value, b: &Value) -> bool {
    matches!((a.as_f64(), b.as_f64()), (Some(x), Some(y)) if x == y)
}

/// A TOML value as the JSON value the schema describes; dates become
/// strings.
pub fn toml_to_json(value: &toml_edit::Value) -> Value {
    use toml_edit::Value as T;
    match value {
        T::String(s) => Value::String(s.value().clone()),
        T::Integer(i) => Value::from(*i.value()),
        T::Float(f) => serde_json::Number::from_f64(*f.value()).map_or(Value::Null, Value::Number),
        T::Boolean(b) => Value::Bool(*b.value()),
        T::Datetime(d) => Value::String(d.value().to_string()),
        T::Array(array) => Value::Array(array.iter().map(toml_to_json).collect()),
        T::InlineTable(table) => Value::Object(
            table
                .iter()
                .map(|(key, value)| (key.to_owned(), toml_to_json(value)))
                .collect(),
        ),
    }
}

/// The TOML value of a value given on the command line, for `schema`: TOML
/// syntax when that is valid for it (`true`, `22`, `["a", "b"]`), the text
/// as a string when that is (`26.05` for a string option). `None` when
/// neither is.
pub fn parse_value_for(text: &str, schemas: &OptionSchema, schema: &Value) -> Option<toml_edit::Value> {
    let parsed = text.parse::<toml_edit::Value>().ok();
    let candidates = parsed.into_iter().chain(std::iter::once(toml_edit::Value::from(text)));
    candidates
        .into_iter()
        .find(|candidate| schemas.accepts(schema, &toml_to_json(candidate)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> OptionSchema {
        OptionSchema::new(json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "system": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "stateVersion": {
                            "type": "string",
                            "description": "The release.\n\n*Type:* string\n\n*Default:* `\"26.05\"`\n\n*Declared in:* `nixos/x.nix`",
                            "default": "26.05"
                        }
                    }
                },
                "programs": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "zsh": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "enable": { "type": "boolean", "description": "Whether to enable zsh.\n\n*Type:* boolean" },
                                "histSize": { "type": "integer", "description": "History size.\n\n*Type:* signed integer" }
                            }
                        }
                    }
                },
                "users": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "users": {
                            "type": "object",
                            "additionalProperties": { "$ref": "#/definitions/user" },
                            "description": "Users.\n\n*Type:* attribute set of (submodule)"
                        }
                    }
                },
                "boot": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "loader": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "timeout": {
                                    "anyOf": [{ "type": "integer" }, { "const": "null" }],
                                    "description": "Timeout.\n\n*Type:* null or signed integer"
                                }
                            }
                        }
                    }
                },
                "services": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "openssh": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "enable": { "type": "boolean", "description": "Whether to enable sshd." },
                                "settings": {
                                    "allOf": [{ "$ref": "#/definitions/settings" }],
                                    "description": "Settings."
                                }
                            }
                        }
                    }
                }
            },
            "definitions": {
                "user": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "extraGroups": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Groups.\n\n*Type:* list of string"
                        },
                        "shell": { "type": "string", "description": "Shell." }
                    }
                },
                "settings": {
                    "type": "object",
                    "additionalProperties": {},
                    "properties": {
                        "PermitRootLogin": { "enum": ["yes", "no"], "description": "Root login." }
                    }
                }
            }
        }))
    }

    fn found<'a>(lookup: Lookup<'a>) -> Found<'a> {
        match lookup {
            Lookup::Option(found) => found,
            other => panic!("expected an option, got {other:?}"),
        }
    }

    #[test]
    fn finds_options_and_their_documentation() {
        let schema = schema();
        let found = found(schema.lookup(&["system", "stateVersion"]));
        assert!(found.is_option);
        let doc = found.option.unwrap();
        assert_eq!(doc.text(), "The release.");
        assert_eq!(doc.type_description(), Some("string"));
        assert_eq!(doc.default_text().as_deref(), Some("\"26.05\""));
        assert_eq!(doc.declared_in(), Some("nixos/x.nix"));
    }

    #[test]
    fn unknown_options_have_siblings() {
        let schema = schema();
        match schema.lookup(&["programs", "zsh", "histsize"]) {
            Lookup::Unknown { at, siblings } => {
                assert_eq!(at, 2);
                assert!(siblings.contains(&"histSize"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            schema.lookup(&["programs", "zsh", "enable", "x"]),
            Lookup::NotATable { at: 3 }
        ));
        assert!(matches!(schema.lookup(&["programs", "zsh"]), Lookup::Group { .. }));
    }

    #[test]
    fn walks_into_attribute_sets_of_submodules() {
        let schema = schema();
        let found = found(schema.lookup(&["users", "users", "alice", "extraGroups"]));
        assert!(found.is_option);
        assert_eq!(found.option.unwrap().text(), "Groups.");
        let items = schema.items(found.schema).unwrap();
        assert!(schema.accepts(items, &json!("wheel")));
    }

    #[test]
    fn free_form_settings_take_anything() {
        let schema = schema();
        let free = found(schema.lookup(&["services", "openssh", "settings", "Anything"]));
        assert!(schema.accepts(free.schema, &json!(42)));
        assert_eq!(free.option.unwrap().text(), "Settings.");
        let found = found(schema.lookup(&["services", "openssh", "settings", "PermitRootLogin"]));
        assert!(schema.accepts(found.schema, &json!("no")));
        assert!(!schema.accepts(found.schema, &json!("maybe")));
    }

    #[test]
    fn values_follow_the_option_type() {
        let schema = schema();
        let parse = |path: &[&str], text: &str| {
            let found = found(schema.lookup(path));
            parse_value_for(text, &schema, found.schema).map(|v| v.to_string().trim().to_owned())
        };
        // A string option keeps what looks like a number as text.
        assert_eq!(parse(&["system", "stateVersion"], "26.05").as_deref(), Some("\"26.05\""));
        assert_eq!(parse(&["system", "stateVersion"], "\"26.05\"").as_deref(), Some("\"26.05\""));
        assert_eq!(parse(&["programs", "zsh", "histSize"], "10000").as_deref(), Some("10000"));
        assert_eq!(parse(&["programs", "zsh", "histSize"], "many"), None);
        assert_eq!(parse(&["programs", "zsh", "enable"], "true").as_deref(), Some("true"));
        assert_eq!(parse(&["programs", "zsh", "enable"], "yes"), None);
        assert_eq!(parse(&["boot", "loader", "timeout"], "null").as_deref(), Some("\"null\""));
        assert_eq!(parse(&["boot", "loader", "timeout"], "5").as_deref(), Some("5"));
        assert_eq!(
            parse(&["users", "users", "alice", "extraGroups"], "[\"wheel\"]").as_deref(),
            Some("[\"wheel\"]")
        );
    }

    #[test]
    fn lists_options_of_submodules() {
        let schema = schema();
        let paths: Vec<String> = schema.options().into_iter().map(|o| o.path).collect();
        assert!(paths.contains(&"programs.zsh.enable".to_owned()));
        assert!(paths.contains(&"users.users".to_owned()));
        assert!(paths.contains(&"users.users.<name>.shell".to_owned()));
        assert!(paths.contains(&"services.openssh.settings.PermitRootLogin".to_owned()));
    }

    #[test]
    fn describes_types() {
        let schema = schema();
        let found = found(schema.lookup(&["boot", "loader", "timeout"]));
        assert_eq!(schema.describe(found.schema), "an integer or \"null\"");
    }
}
