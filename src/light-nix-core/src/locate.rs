//! Finding an option in `lightnix.toml` from its path as Nix shows it, so that
//! evaluation errors can point at the line that caused them.

use std::ops::Range;

use toml_edit::{Document, Item, Key, Table, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Key(String),
    /// An element of a list.
    Index(usize),
    /// Some element of a list (`*` in LightNix messages); which one is told
    /// by the element hint of [`Locator::locate`].
    Any,
}

/// Parses an option path as the module system shows it (`showOption`):
/// dot-separated, with names that are not identifiers in double quotes, e.g.
/// `users.users.alice.shell` or `fileSystems."/".device`.
///
/// A list element shows as `"[definition 1-entry 2]"`; the entry number is
/// kept, the definition number is not, as it counts definitions of every
/// file.
pub fn parse_option_path(path: &str) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut chars = path.chars().peekable();
    while chars.peek().is_some() {
        let mut name = String::new();
        let quoted = chars.peek() == Some(&'"');
        if quoted {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => name.extend(chars.next()),
                    '"' => break,
                    c => name.push(c),
                }
            }
            // Anything up to the next dot belongs to a malformed name.
            while chars.peek().is_some_and(|&c| c != '.') {
                name.extend(chars.next());
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == '.' {
                    break;
                }
                name.push(c);
                chars.next();
            }
        }
        chars.next(); // the dot
        segments.push(segment(name, quoted));
    }
    segments
}

fn segment(name: String, quoted: bool) -> Segment {
    if !quoted && (name == "*" || name == "<name>") {
        return Segment::Any;
    }
    if let Some(entry) = name
        .strip_prefix("[definition ")
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|rest| rest.split_once("-entry "))
        .and_then(|(_, entry)| entry.parse::<usize>().ok())
    {
        return Segment::Index(entry.saturating_sub(1));
    }
    Segment::Key(name)
}

/// Where a path was found: the key it is set with (absent for list
/// elements) and the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub key: Option<Range<usize>>,
    pub value: Option<Range<usize>>,
    /// How many segments of the path were found. Less than the whole path
    /// when the rest is not written in the file (it may be the part that is
    /// wrong, or come from a default).
    pub matched: usize,
}

impl Location {
    /// The key, or the value where there is no key.
    pub fn key_or_value(&self) -> Option<Range<usize>> {
        self.key.clone().or_else(|| self.value.clone())
    }

    /// The value, or the key where the value has no span of its own
    /// (tables written as a header or dotted keys).
    pub fn value_or_key(&self) -> Option<Range<usize>> {
        self.value.clone().or_else(|| self.key.clone())
    }
}

#[derive(Debug)]
pub struct Locator {
    doc: Document<String>,
}

#[derive(Clone, Copy)]
enum Node<'a> {
    Item(&'a Item),
    /// An element of an array of tables.
    Table(&'a Table),
    Value(&'a Value),
}

impl Locator {
    pub fn new(text: &str) -> Result<Self, toml_edit::TomlError> {
        Ok(Self {
            doc: Document::parse(text.to_owned())?,
        })
    }

    /// Finds `path`, following it as far as the file goes. `element` picks
    /// the list element for [`Segment::Any`], and narrows a path that ends at
    /// a list down to that element: a string equal to it, or a table whose
    /// `name` is (as in `lightnix.packages`).
    ///
    /// Returns `None` when not even the first segment is in the file.
    pub fn locate(&self, path: &[Segment], element: Option<&str>) -> Option<Location> {
        let mut node = Node::Item(self.doc.as_item());
        let mut location = Location {
            key: None,
            value: None,
            matched: 0,
        };
        for segment in path {
            let Some((key, next)) = step(node, segment, element) else {
                break;
            };
            location = Location {
                key: key.and_then(Key::span),
                value: span(&next),
                matched: location.matched + 1,
            };
            node = next;
        }
        if location.matched == path.len()
            && path.last() != Some(&Segment::Any)
            && let Some(element) = element
            && let Some((_, next)) = step(node, &Segment::Any, Some(element))
        {
            location = Location {
                key: None,
                value: span(&next),
                matched: location.matched,
            };
        }
        (location.matched > 0).then_some(location)
    }
}

fn step<'a>(node: Node<'a>, segment: &Segment, element: Option<&str>) -> Option<(Option<&'a Key>, Node<'a>)> {
    match (node, segment) {
        (Node::Item(Item::Table(table)) | Node::Table(table), Segment::Key(name)) => {
            let (key, item) = table.get_key_value(name)?;
            Some((Some(key), Node::Item(item)))
        }
        (Node::Item(Item::Value(value)) | Node::Value(value), _) => step_value(value, segment, element),
        (Node::Item(Item::ArrayOfTables(tables)), Segment::Index(index)) => {
            Some((None, Node::Table(tables.get(*index)?)))
        }
        (Node::Item(Item::ArrayOfTables(tables)), Segment::Any) => {
            let element = element?;
            let table = tables.iter().find(|t| t.get("name").and_then(Item::as_str) == Some(element))?;
            Some((None, Node::Table(table)))
        }
        _ => None,
    }
}

fn step_value<'a>(value: &'a Value, segment: &Segment, element: Option<&str>) -> Option<(Option<&'a Key>, Node<'a>)> {
    match (value, segment) {
        (Value::InlineTable(table), Segment::Key(name)) => {
            let (key, item) = table.get_key_value(name)?;
            Some((Some(key), Node::Item(item)))
        }
        (Value::Array(array), Segment::Index(index)) => Some((None, Node::Value(array.get(*index)?))),
        (Value::Array(array), Segment::Any) => {
            let element = element?;
            let found = array.iter().find(|v| match v {
                Value::String(s) => s.value() == element,
                Value::InlineTable(t) => t.get("name").and_then(Value::as_str) == Some(element),
                _ => false,
            })?;
            Some((None, Node::Value(found)))
        }
        _ => None,
    }
}

fn span(node: &Node) -> Option<Range<usize>> {
    match node {
        Node::Item(item) => item.span(),
        Node::Table(table) => table.span(),
        Node::Value(value) => value.span(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = r#"# My machine
[lightnix]
packages = [
  "firefox",
  { name = "steam", recipe = "nope" },
]

[services.openssh]
enable = true
settings.PermitRootLogin = "no"

[networking.firewall]
allowedTCPPorts = [22, "a"]

[[fileSystems."/".options]]
name = "x"
"#;

    fn show(path: &str, element: Option<&str>) -> (Option<&'static str>, Option<&'static str>, usize) {
        let location = Locator::new(TEXT).unwrap().locate(&parse_option_path(path), element).unwrap();
        (
            location.key.map(|s| &TEXT[s]),
            location.value.map(|s| &TEXT[s]),
            location.matched,
        )
    }

    #[test]
    fn parses_option_paths() {
        assert_eq!(
            parse_option_path(r#"fileSystems."/".options"#),
            vec![
                Segment::Key("fileSystems".into()),
                Segment::Key("/".into()),
                Segment::Key("options".into())
            ]
        );
        assert_eq!(
            parse_option_path(r#"a."b.c\"d".*.<name>"#),
            vec![
                Segment::Key("a".into()),
                Segment::Key("b.c\"d".into()),
                Segment::Any,
                Segment::Any
            ]
        );
        assert_eq!(
            parse_option_path(r#"networking.firewall.allowedTCPPorts."[definition 2-entry 3]""#)[2..],
            [Segment::Key("allowedTCPPorts".into()), Segment::Index(2)]
        );
    }

    #[test]
    fn finds_keys_and_values() {
        assert_eq!(show("services.openssh.enable", None), (Some("enable"), Some("true"), 3));
        assert_eq!(
            show("services.openssh.settings.PermitRootLogin", None),
            (Some("PermitRootLogin"), Some("\"no\""), 4)
        );
        // A table written as a header spans the header.
        assert_eq!(show("services.openssh", None), (Some("openssh"), Some("[services.openssh]"), 2));
    }

    #[test]
    fn follows_the_path_as_far_as_the_file_goes() {
        assert_eq!(show("services.openssh.enabel", None), (Some("openssh"), Some("[services.openssh]"), 2));
        assert!(Locator::new(TEXT).unwrap().locate(&parse_option_path("boot.loader"), None).is_none());
    }

    #[test]
    fn finds_list_elements() {
        assert_eq!(
            show(r#"networking.firewall.allowedTCPPorts."[definition 1-entry 2]""#, None),
            (None, Some("\"a\""), 4)
        );
        assert_eq!(show("lightnix.packages", Some("firefox")), (None, Some("\"firefox\""), 2));
        assert_eq!(
            show("lightnix.packages.*.recipe", Some("steam")),
            (Some("recipe"), Some("\"nope\""), 4)
        );
        assert_eq!(show(r#"fileSystems."/".options.*.name"#, Some("x")).1, Some("\"x\""));
    }
}
