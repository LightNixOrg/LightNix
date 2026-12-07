//! The raw IR interpreted into types that mean something for TOML.

use std::collections::BTreeMap;

use serde_json::Value;

use super::hints::Hints;
use super::raw::{RawDocument, RawOption, RawType, Visibility};

#[derive(Debug, Clone)]
pub struct Schema {
    pub meta: BTreeMap<String, Value>,
    pub root: Module,
}

/// A set of options: the top level, or the inside of a submodule.
#[derive(Debug, Clone, Default)]
pub struct Module {
    pub options: Vec<OptionDecl>,
    /// Type of each attribute not covered by `options`, if any are accepted.
    /// (The module system's `freeformType` types the whole attribute set;
    /// this is its element type.)
    pub freeform: Option<Ty>,
}

#[derive(Debug, Clone)]
pub struct OptionDecl {
    pub path: Vec<String>,
    pub description: Option<String>,
    pub ty: Ty,
    /// The module system's own description of the type, e.g. "list of string".
    pub type_description: Option<String>,
    pub default: Option<Value>,
    pub example: Option<Value>,
    pub read_only: bool,
    pub internal: bool,
    pub visible: Visibility,
    pub declarations: Vec<String>,
}

impl OptionDecl {
    /// Whether users are expected to set this option at all.
    pub fn is_user_facing(&self) -> bool {
        !self.internal && self.visible != Visibility::Hidden && !self.read_only
    }
}

#[derive(Debug, Clone)]
pub enum Ty {
    Bool,
    Int { min: Option<i64>, max: Option<i64> },
    /// Nix floats; TOML integers must be coerced when decoding.
    Float { min: Option<f64>, max: Option<f64> },
    /// `pattern` is a POSIX ERE matched against the whole string.
    Str { pattern: Option<String> },
    Path,
    /// Written in TOML as an attribute path into nixpkgs.
    Package,
    Enum(Vec<Value>),
    List(Box<Ty>),
    Attrs { elem: Box<Ty>, placeholder: String },
    NullOr(Box<Ty>),
    /// Flattened `either` / `oneOf`.
    OneOf(Vec<Ty>),
    /// Accepts `from` and converts it to `to`; both are valid to write.
    Coerced { from: Box<Ty>, to: Box<Ty> },
    Submodule(Box<Module>),
    /// Exactly one of the tags must be set.
    AttrTag(Vec<OptionDecl>),
    Any(AnyKind),
    /// Cannot be written in TOML at all (functions, modules, ...).
    NixOnly(String),
    /// Something we could not (or chose not to) interpret.
    Unknown { name: String, reason: UnknownReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnyKind {
    /// `anything`, `unspecified`, untyped custom types.
    Anything,
    /// `attrs`: any attribute set.
    Attrs,
    /// A self-referential data type that was cut off (JSON-like values).
    Recursive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnknownReason {
    UnknownTypeName,
    /// Hidden submodule, intentionally not extracted.
    Unresolved,
    /// Deferred submodule that was never resolved.
    Deferred,
    Truncated,
    Error(String),
}

/// Types defined outside `lib.types` that are common enough to know about.
fn known_custom(name: &str) -> Option<Ty> {
    Some(match name {
        // nixos/lib/systemd-unit-options.nix: no check, scalars or lists.
        "systemd option" => Ty::Any(AnyKind::Anything),
        "kernelParam" | "ipAddress" => Ty::Str { pattern: None },
        "nonnegativeFloat" => Ty::Float { min: Some(0.0), max: None },
        "nonzeroInt" => Ty::Int { min: None, max: None },
        _ => return None,
    })
}

impl Schema {
    /// Interprets the IR, applying the built-in [`Hints`].
    pub fn from_raw(raw: &RawDocument) -> Self {
        Self::from_raw_with(raw, &Hints::builtin())
    }

    pub fn from_raw_with(raw: &RawDocument, hints: &Hints) -> Self {
        let options = raw
            .options
            .iter()
            .filter_map(OptionDecl::from_raw)
            .map(|mut option| {
                if let Some(hint) = hints.get(&option.path.join(".")) {
                    // A hint on a list option is about its elements.
                    option.ty = match option.ty {
                        Ty::List(_) => Ty::List(Box::new(hint.ty())),
                        _ => hint.ty(),
                    };
                }
                option
            })
            .collect();
        Self {
            meta: raw.meta.clone(),
            root: Module {
                options,
                freeform: None,
            },
        }
    }
}

impl OptionDecl {
    /// Returns `None` for options that failed to evaluate entirely.
    fn from_raw(raw: &RawOption) -> Option<Self> {
        let raw_ty = raw.ty.as_ref()?;
        Some(Self {
            path: raw.path.clone(),
            description: raw.description.clone(),
            ty: Ty::from_raw(raw_ty),
            type_description: raw_ty.description.clone(),
            default: raw.default.clone(),
            example: raw.example.clone(),
            read_only: raw.read_only,
            internal: raw.internal,
            visible: raw.visible,
            declarations: raw.declarations.iter().flatten().cloned().collect(),
        })
    }
}

impl Ty {
    pub fn from_raw(raw: &RawType) -> Self {
        let unknown = |reason| Ty::Unknown {
            name: raw.name.clone(),
            reason,
        };
        if let Some(error) = &raw.error {
            return unknown(UnknownReason::Error(error.clone()));
        }
        if raw.recursive {
            return Ty::Any(AnyKind::Recursive);
        }
        if raw.truncated {
            return unknown(UnknownReason::Truncated);
        }
        if raw.deferred.is_some() {
            return unknown(UnknownReason::Deferred);
        }
        if raw.unresolved.is_some() {
            return unknown(UnknownReason::Unresolved);
        }

        let nested = |key: &str| raw.nested.get(key).map(Ty::from_raw);
        let elem = || Box::new(nested("elemType").unwrap_or(Ty::Any(AnyKind::Anything)));
        let bounds = || raw.description.as_deref().and_then(parse_between);
        let name = raw.name.as_str();

        match name {
            "bool" | "boolByOr" => Ty::Bool,
            "int" | "signedInt" => Ty::Int { min: None, max: None },
            "unsignedInt" => Ty::Int { min: Some(0), max: None },
            "positiveInt" => Ty::Int { min: Some(1), max: None },
            "intBetween" | "unsignedInt8" | "unsignedInt16" | "unsignedInt32" | "signedInt8"
            | "signedInt16" | "signedInt32" => match bounds() {
                Some((min, max)) => Ty::Int {
                    min: Some(min as i64),
                    max: Some(max as i64),
                },
                None => Ty::Int { min: None, max: None },
            },
            "float" | "number" => Ty::Float { min: None, max: None },
            "numberNonnegative" => Ty::Float { min: Some(0.0), max: None },
            "numberPositive" => Ty::Float { min: Some(f64::MIN_POSITIVE), max: None },
            "numberBetween" => {
                let (min, max) = bounds().unzip();
                Ty::Float { min, max }
            }
            "str" | "nonEmptyStr" | "singleLineStr" | "separatedString" => Ty::Str { pattern: None },
            _ if name.starts_with("strMatching") => Ty::Str {
                pattern: raw
                    .payload
                    .as_ref()
                    .and_then(|p| p.get("pattern"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
            _ if name.starts_with("passwdEntry") => *elem(),
            "path" | "absolutePath" => Ty::Path,
            "package" => Ty::Package,
            "enum" => Ty::Enum(
                raw.payload
                    .as_ref()
                    .and_then(|p| p.get("values"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
            "listOf" | "attrListOf" | "loaOf" => Ty::List(elem()),
            "attrsOf" | "lazyAttrsOf" => Ty::Attrs {
                elem: elem(),
                placeholder: raw
                    .payload
                    .as_ref()
                    .and_then(|p| p.get("placeholder"))
                    .and_then(Value::as_str)
                    .unwrap_or("name")
                    .to_owned(),
            },
            "unique" | "uniq" => *elem(),
            "nullOr" => Ty::NullOr(elem()),
            "either" => {
                let mut alternatives = Vec::new();
                for side in ["left", "right"] {
                    match nested(side) {
                        Some(Ty::OneOf(more)) => alternatives.extend(more),
                        Some(ty) => alternatives.push(ty),
                        None => {}
                    }
                }
                Ty::OneOf(alternatives)
            }
            "coercedTo" => match (nested("coercedType"), nested("finalType")) {
                (Some(from), Some(to)) => Ty::Coerced {
                    from: Box::new(from),
                    to: Box::new(to),
                },
                _ => unknown(UnknownReason::UnknownTypeName),
            },
            "submodule" => Ty::Submodule(Box::new(Module {
                options: raw
                    .options
                    .iter()
                    .flatten()
                    .filter_map(OptionDecl::from_raw)
                    .collect(),
                freeform: raw
                    .freeform
                    .as_deref()
                    .map(|t| Ty::from_raw(t).freeform_element()),
            })),
            "attrTag" => Ty::AttrTag(
                raw.tags
                    .iter()
                    .flatten()
                    .filter_map(OptionDecl::from_raw)
                    .collect(),
            ),
            "anything" | "unspecified" => Ty::Any(AnyKind::Anything),
            "attrs" => Ty::Any(AnyKind::Attrs),
            "functionTo" | "raw" | "pkgs" | "deferredModule" | "optionType" | "fileset"
            | "luaInline" | "optionDeclaration" => Ty::NixOnly(raw.name.clone()),
            _ => known_custom(name).unwrap_or_else(|| unknown(UnknownReason::UnknownTypeName)),
        }
    }
}

impl Ty {
    /// The type of each attribute of a `freeformType`, which itself must
    /// accept attribute sets (usually `attrsOf t`, or a JSON-like value type).
    fn freeform_element(self) -> Ty {
        match self {
            Ty::Attrs { elem, .. } => *elem,
            Ty::NullOr(elem) => elem.freeform_element(),
            Ty::OneOf(alternatives) => alternatives
                .into_iter()
                .find(|t| matches!(t, Ty::Attrs { .. }))
                .map_or(Ty::Any(AnyKind::Anything), Ty::freeform_element),
            Ty::Unknown { .. } => self,
            _ => Ty::Any(AnyKind::Anything),
        }
    }
}

/// Parses "... between <lo> and <hi> ..." as produced by `ints.between` and
/// `numbers.between`; the bounds are not exposed anywhere else.
fn parse_between(description: &str) -> Option<(f64, f64)> {
    let rest = &description[description.find("between ")? + "between ".len()..];
    let (lo, rest) = rest.split_once(" and ")?;
    let hi = rest.split_whitespace().next()?;
    Some((lo.trim().parse().ok()?, hi.trim().parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_between_descriptions() {
        assert_eq!(
            parse_between("integer between 1 and 5 (both inclusive)"),
            Some((1.0, 5.0))
        );
        assert_eq!(
            parse_between("16 bit unsigned integer; between 0 and 65535 (both inclusive)"),
            Some((0.0, 65535.0))
        );
        assert_eq!(parse_between("signed integer"), None);
    }
}
