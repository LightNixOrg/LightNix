//! JSON Schema (draft-07) output, for completion and validation of
//! hand-written TOML in taplo / tombi.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

use super::model::{Module, OptionDecl, Schema, Ty};
use super::raw::Visibility;
use super::stats::Repr;

const DRAFT_07: &str = "http://json-schema.org/draft-07/schema#";

/// How null is written in TOML, where the option accepts it.
const NULL: &str = "null";

#[derive(Debug, Clone)]
pub struct JsonSchemaOptions {
    /// Reject keys that are not declared options (catches typos).
    pub strict: bool,
    pub include_internal: bool,
}

impl Default for JsonSchemaOptions {
    fn default() -> Self {
        Self {
            strict: true,
            include_internal: false,
        }
    }
}

pub fn generate(schema: &Schema, options: &JsonSchemaOptions) -> Value {
    let mut generator = Generator {
        options,
        definitions: Map::new(),
        by_content: HashMap::new(),
    };
    let root = generator.module_object(&schema.root, "");

    let mut out = Map::new();
    out.insert("$schema".into(), DRAFT_07.into());
    out.insert("title".into(), title(schema).into());
    if let Value::Object(root) = root {
        out.extend(root);
    }
    out.insert("definitions".into(), Value::Object(generator.definitions));
    Value::Object(out)
}

fn title(schema: &Schema) -> String {
    let get = |key: &str| schema.meta.get(key).and_then(Value::as_str);
    match (get("scope"), get("nixpkgsVersion")) {
        (Some(scope), Some(version)) => format!("LightNix {scope} options (nixpkgs {version})"),
        (Some(scope), None) => format!("LightNix {scope} options"),
        _ => "LightNix options".into(),
    }
}

struct Generator<'a> {
    options: &'a JsonSchemaOptions,
    definitions: Map<String, Value>,
    /// Serialized definition -> its name, so identical submodules (e.g. the
    /// systemd unit submodule used in many places) are emitted once.
    by_content: HashMap<String, String>,
}

/// Options of a module arranged by path segment.
enum Node<'a> {
    Group(BTreeMap<&'a str, Node<'a>>),
    Option(&'a OptionDecl),
}

impl<'a> Generator<'a> {
    fn wanted(&self, option: &OptionDecl) -> bool {
        !option.read_only && (self.options.include_internal || !option.internal)
    }

    fn module_object(&mut self, module: &Module, hint: &str) -> Value {
        let mut root = BTreeMap::new();
        for option in module.options.iter().filter(|o| self.wanted(o)) {
            insert(&mut root, &option.path, option);
        }
        let additional = match &module.freeform {
            Some(ty) => self.ty_schema(ty, &join(hint, "*")),
            None => Value::Bool(!self.options.strict),
        };
        self.group_object(&root, hint, additional)
    }

    fn group_object(&mut self, group: &BTreeMap<&str, Node>, hint: &str, additional: Value) -> Value {
        let mut properties = Map::new();
        for (key, node) in group {
            let hint = join(hint, key);
            let schema = match node {
                Node::Option(option) => self.option_schema(option, &hint),
                Node::Group(children) => {
                    let additional = Value::Bool(!self.options.strict);
                    self.group_object(children, &hint, additional)
                }
            };
            properties.insert((*key).to_owned(), schema);
        }
        json!({
            "type": "object",
            "properties": properties,
            "additionalProperties": additional,
        })
    }

    fn option_schema(&mut self, option: &OptionDecl, hint: &str) -> Value {
        let schema = self.ty_schema(&option.ty, hint);
        // In draft-07, keywords next to `$ref` are ignored.
        let mut schema = match schema {
            Value::Object(map) if !map.contains_key("$ref") => map,
            other => {
                let mut map = Map::new();
                map.insert("allOf".into(), json!([other]));
                map
            }
        };
        schema.insert("description".into(), documentation(option).into());
        if let Some(default) = option.default.as_ref().filter(|v| is_plain(v)) {
            schema.insert("default".into(), default.clone());
        }
        if let Some(example) = option.example.as_ref().filter(|v| is_plain(v)) {
            schema.insert("examples".into(), json!([example]));
        }
        Value::Object(schema)
    }

    fn ty_schema(&mut self, ty: &Ty, hint: &str) -> Value {
        match ty {
            Ty::Bool => json!({ "type": "boolean" }),
            Ty::Int { min, max } => {
                let mut schema = json!({ "type": "integer" });
                if let Some(min) = min {
                    schema["minimum"] = json!(min);
                }
                if let Some(max) = max {
                    schema["maximum"] = json!(max);
                }
                schema
            }
            Ty::Float { min, max } => {
                let mut schema = json!({ "type": "number" });
                if let Some(min) = min {
                    schema["minimum"] = json!(min);
                }
                if let Some(max) = max {
                    schema["maximum"] = json!(max);
                }
                schema
            }
            Ty::Str { pattern } => {
                let mut schema = json!({ "type": "string" });
                if let Some(pattern) = pattern.as_deref().and_then(posix_ere_to_ecma) {
                    schema["pattern"] = pattern.into();
                }
                schema
            }
            Ty::Path | Ty::Package => json!({ "type": "string" }),
            Ty::Enum(values) => {
                let mut plain: Vec<Value> =
                    values.iter().filter(|v| !v.is_null() && is_plain(v)).cloned().collect();
                if values.iter().any(Value::is_null) {
                    plain.push(NULL.into());
                }
                if plain.is_empty() {
                    json!({})
                } else {
                    json!({ "enum": plain })
                }
            }
            Ty::List(elem) => {
                json!({ "type": "array", "items": self.ty_schema(elem, &join(hint, "*")) })
            }
            Ty::Attrs { elem, placeholder } => {
                let items = self.ty_schema(elem, &join(hint, &format!("<{placeholder}>")));
                json!({ "type": "object", "additionalProperties": items })
            }
            Ty::NullOr(elem) => {
                let schema = self.ty_schema(elem, hint);
                any_of(vec![schema, json!({ "const": NULL })])
            }
            Ty::OneOf(alternatives) => {
                let schemas = alternatives
                    .iter()
                    .filter(|t| !matches!(t, Ty::NixOnly(_)))
                    .map(|t| self.ty_schema(t, hint))
                    .collect();
                any_of(schemas)
            }
            Ty::Coerced { from, to } => {
                let schemas = vec![self.ty_schema(from, hint), self.ty_schema(to, hint)];
                any_of(schemas)
            }
            Ty::Submodule(module) => {
                let schema = self.module_object(module, hint);
                self.define(hint, schema)
            }
            Ty::AttrTag(tags) => {
                let mut properties = Map::new();
                for tag in tags {
                    let key = tag.path.join(".");
                    let schema = self.option_schema(tag, &join(hint, &key));
                    properties.insert(key, schema);
                }
                json!({
                    "type": "object",
                    "properties": properties,
                    "minProperties": 1,
                    "maxProperties": 1,
                    "additionalProperties": false,
                })
            }
            Ty::Any(_) | Ty::Unknown { .. } => json!({}),
            Ty::NixOnly(_) => json!({ "not": {} }),
        }
    }

    /// Moves a schema into `definitions` (deduplicated) and returns a `$ref`.
    fn define(&mut self, hint: &str, schema: Value) -> Value {
        let content = schema.to_string();
        let name = match self.by_content.get(&content) {
            Some(name) => name.clone(),
            None => {
                let base = definition_name(hint);
                let mut name = base.clone();
                let mut n = 1;
                while self.definitions.contains_key(&name) {
                    n += 1;
                    name = format!("{base}_{n}");
                }
                self.definitions.insert(name.clone(), schema);
                self.by_content.insert(content, name.clone());
                name
            }
        };
        json!({ "$ref": format!("#/definitions/{name}") })
    }
}

fn insert<'a>(group: &mut BTreeMap<&'a str, Node<'a>>, path: &'a [String], option: &'a OptionDecl) {
    let Some((first, rest)) = path.split_first() else { return };
    if rest.is_empty() {
        // An option wins over a group at the same path (should not happen in
        // a valid module system).
        group.insert(first, Node::Option(option));
        return;
    }
    let node = group
        .entry(first)
        .or_insert_with(|| Node::Group(BTreeMap::new()));
    if let Node::Group(children) = node {
        insert(children, rest, option);
    }
}

fn join(hint: &str, segment: &str) -> String {
    if hint.is_empty() {
        segment.to_owned()
    } else {
        format!("{hint}.{segment}")
    }
}

fn definition_name(hint: &str) -> String {
    let name: String = hint
        .chars()
        .map(|c| {
            // Kept to characters that need no escaping in a JSON Pointer
            // inside a URI fragment.
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() { "root".into() } else { name }
}

fn any_of(schemas: Vec<Value>) -> Value {
    let mut unique: Vec<Value> = Vec::new();
    for schema in schemas {
        if schema == json!({}) {
            return schema;
        }
        if !unique.contains(&schema) {
            unique.push(schema);
        }
    }
    match unique.len() {
        0 => json!({ "not": {} }),
        1 => unique.pop().unwrap(),
        _ => json!({ "anyOf": unique }),
    }
}

/// Values tagged with `_lnix` (expressions, packages, functions, ...) only
/// make sense as text, not as JSON Schema `default` / `examples`.
fn is_plain(value: &Value) -> bool {
    match value {
        Value::Object(map) => !map.contains_key("_lnix") && map.values().all(is_plain),
        Value::Array(items) => items.iter().all(is_plain),
        _ => true,
    }
}

/// Renders a (possibly tagged) value for documentation.
fn render_value(value: &Value) -> String {
    fn untag(value: &Value) -> Value {
        match value {
            Value::Object(map) => match map.get("_lnix").and_then(Value::as_str) {
                Some(tag) => {
                    let field = |key: &str| map.get(key).and_then(Value::as_str);
                    Value::String(match tag {
                        "expr" | "md" => field("text").unwrap_or_default().trim().to_owned(),
                        "package" => format!("<package {}>", field("name").unwrap_or("?")),
                        "path" => field("value").unwrap_or_default().to_owned(),
                        other => format!("<{other}>"),
                    })
                }
                None => Value::Object(map.iter().map(|(k, v)| (k.clone(), untag(v))).collect()),
            },
            Value::Array(items) => Value::Array(items.iter().map(untag).collect()),
            other => other.clone(),
        }
    }
    match value {
        // A Nix expression or Markdown is already text; don't quote it.
        Value::Object(map) if map.get("_lnix").is_some() => match untag(value) {
            Value::String(text) => text,
            other => other.to_string(),
        },
        _ => untag(value).to_string(),
    }
}

fn code(text: &str) -> String {
    if text.contains('\n') {
        format!("\n```nix\n{text}\n```")
    } else {
        format!("`{text}`")
    }
}

fn documentation(option: &OptionDecl) -> String {
    let mut out = option.description.as_deref().unwrap_or("").trim().to_owned();
    let mut facts = Vec::new();
    if let Some(ty) = &option.type_description {
        facts.push(format!("*Type:* {ty}"));
    }
    if let Some(default) = &option.default {
        facts.push(format!("*Default:* {}", code(&render_value(default))));
    }
    match option.ty.repr().0 {
        Repr::NixOnly => facts.push(
            "⚠️ This option cannot be set from TOML; set it in a hand-written `.nix` file.".into(),
        ),
        Repr::Partial => {
            facts.push("Some forms of this option can only be set from a `.nix` file.".into())
        }
        _ => {}
    }
    if contains_package(&option.ty) {
        facts.push("Packages are written as attribute paths, e.g. `\"firefox\"`.".into());
    }
    // Leaving a null-by-default option out is enough; only overriding a
    // non-null default needs the convention.
    if matches!(option.ty, Ty::NullOr(_)) && option.default.as_ref().is_some_and(|d| !d.is_null()) {
        facts.push(format!("Write `\"{NULL}\"` to set it to null."));
    }
    if option.visible == Visibility::Hidden {
        facts.push("*Hidden option.*".into());
    }
    if let Some(file) = option.declarations.first() {
        facts.push(format!("*Declared in:* `{file}`"));
    }
    for fact in facts {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&fact);
    }
    out
}

fn contains_package(ty: &Ty) -> bool {
    match ty {
        Ty::Package => true,
        Ty::List(elem) | Ty::NullOr(elem) | Ty::Attrs { elem, .. } => contains_package(elem),
        Ty::OneOf(alternatives) => alternatives.iter().any(contains_package),
        Ty::Coerced { from, to } => contains_package(from) || contains_package(to),
        _ => false,
    }
}

/// Translates a POSIX ERE (as used by `builtins.match`, which matches the
/// whole string) into an anchored ECMA-262 pattern. Returns `None` when the
/// pattern uses constructs we can't translate faithfully.
pub fn posix_ere_to_ecma(pattern: &str) -> Option<String> {
    const CLASSES: &[(&str, &str)] = &[
        ("[:digit:]", "0-9"),
        ("[:alpha:]", "A-Za-z"),
        ("[:alnum:]", "A-Za-z0-9"),
        ("[:upper:]", "A-Z"),
        ("[:lower:]", "a-z"),
        ("[:xdigit:]", "0-9A-Fa-f"),
        ("[:space:]", "\\s"),
        ("[:blank:]", " \\t"),
        ("[:print:]", "\\x20-\\x7E"),
        ("[:graph:]", "\\x21-\\x7E"),
        ("[:punct:]", "!-/:-@\\[-`{-~"),
        ("[:cntrl:]", "\\x00-\\x1F\\x7F"),
    ];
    let mut out = pattern.to_owned();
    for (posix, ecma) in CLASSES {
        out = out.replace(posix, ecma);
    }
    if out.contains("[:") || out.contains("[=") || out.contains("[.") {
        return None;
    }
    Some(format!("^(?:{out})$"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_posix_classes() {
        assert_eq!(
            posix_ere_to_ecma("[[:digit:]]+(-[[:digit:]]+)?").as_deref(),
            Some("^(?:[0-9]+(-[0-9]+)?)$")
        );
        assert_eq!(posix_ere_to_ecma("[[=a=]]"), None);
    }

    #[test]
    fn tagged_values_are_not_plain() {
        assert!(is_plain(&json!({ "a": [1, "x"] })));
        assert!(!is_plain(&json!({ "a": { "_lnix": "package", "name": "hello" } })));
    }

    #[test]
    fn renders_expressions_unquoted() {
        let value = json!({ "_lnix": "expr", "text": "pkgs.hello" });
        assert_eq!(render_value(&value), "pkgs.hello");
        assert_eq!(render_value(&json!(["a"])), "[\"a\"]");
    }
}
