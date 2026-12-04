//! Serde mirror of the IR produced by `nix/schema/extract.nix`.
//!
//! Type names are kept as plain strings here; their meaning is assigned in
//! [`super::model`], so that nixpkgs revision differences are handled there.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

pub const IR_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawDocument {
    pub ir_version: u32,
    #[serde(default)]
    pub meta: BTreeMap<String, Value>,
    pub options: Vec<RawOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawOption {
    /// Relative to the enclosing options set (top level or submodule).
    pub path: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Absent when the option itself failed to evaluate.
    #[serde(rename = "type", default)]
    pub ty: Option<RawType>,
    /// `Some(Value::Null)` is a real `null` default; `None` means no default.
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub example: Option<Value>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub internal: bool,
    #[serde(default)]
    pub visible: Visibility,
    #[serde(default)]
    pub declarations: Vec<Option<String>>,
    /// Default and example were not evaluated because the option is undocumented.
    #[serde(default)]
    pub unverified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawType {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub nested: BTreeMap<String, RawType>,
    /// Sub-options of a `submodule`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<RawOption>>,
    /// Choices of an `attrTag`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<RawOption>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeform: Option<Box<RawType>>,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub truncated: bool,
    /// A submodule that must be extracted in a separate, isolated evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<Origin>,
    /// Why a submodule was intentionally not extracted (e.g. `"hidden"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Visibility {
    #[default]
    Visible,
    Hidden,
    /// Visible, but sub-options are hidden.
    Shallow,
    /// Hidden, but sub-options are visible.
    Transparent,
}

impl<'de> Deserialize<'de> for Visibility {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Bool(bool),
            Mode(String),
        }
        Ok(match Repr::deserialize(deserializer)? {
            Repr::Bool(true) => Self::Visible,
            Repr::Bool(false) => Self::Hidden,
            Repr::Mode(mode) => match mode.as_str() {
                "shallow" => Self::Shallow,
                "transparent" => Self::Transparent,
                other => {
                    return Err(serde::de::Error::custom(format!("unknown visibility `{other}`")));
                }
            },
        })
    }
}

impl Serialize for Visibility {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Visible => serializer.serialize_bool(true),
            Self::Hidden => serializer.serialize_bool(false),
            Self::Shallow => serializer.serialize_str("shallow"),
            Self::Transparent => serializer.serialize_str("transparent"),
        }
    }
}

/// Locates a type from a top-level option: `path` selects the option and
/// `route` walks through nested types and submodule options from there.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Origin {
    pub path: Vec<String>,
    pub route: Vec<RouteStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RouteStep {
    Nested { nested: String },
    Option { option: Vec<String> },
}

/// One result of `extractDeferred`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawDeferred {
    pub ir_version: u32,
    pub origin: Origin,
    #[serde(rename = "type")]
    pub ty: RawType,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

impl RawDocument {
    /// All distinct deferred origins still left in the document.
    pub fn deferred_origins(&self) -> Vec<Origin> {
        let mut found = Vec::new();
        for option in &self.options {
            option.visit_types(&mut |ty| {
                if let Some(origin) = &ty.deferred
                    && !found.contains(origin)
                {
                    found.push(origin.clone());
                }
            });
        }
        found
    }

    /// Replaces deferred types with their extraction results. Resolved types
    /// may contain further deferred types, to be handled in the next round.
    pub fn apply_deferred(&mut self, results: &HashMap<Origin, Result<RawType, String>>) {
        for option in &mut self.options {
            option.visit_types_mut(&mut |ty| {
                let Some(origin) = &ty.deferred else { return };
                match results.get(origin) {
                    Some(Ok(resolved)) => *ty = resolved.clone(),
                    Some(Err(message)) => {
                        ty.deferred = None;
                        ty.error = Some(message.clone());
                    }
                    None => {}
                }
            });
        }
    }
}

impl RawOption {
    fn visit_types(&self, f: &mut impl FnMut(&RawType)) {
        if let Some(ty) = &self.ty {
            ty.visit(f);
        }
    }

    fn visit_types_mut(&mut self, f: &mut impl FnMut(&mut RawType)) {
        if let Some(ty) = &mut self.ty {
            ty.visit_mut(f);
        }
    }
}

impl RawType {
    fn visit(&self, f: &mut impl FnMut(&RawType)) {
        f(self);
        for ty in self.nested.values() {
            ty.visit(f);
        }
        if let Some(ty) = &self.freeform {
            ty.visit(f);
        }
        for option in self.options.iter().chain(&self.tags).flatten() {
            option.visit_types(f);
        }
    }

    fn visit_mut(&mut self, f: &mut impl FnMut(&mut RawType)) {
        f(self);
        // `f` may have replaced `self` with a resolved type whose children
        // still need visiting, so recurse into whatever is there now.
        for ty in self.nested.values_mut() {
            ty.visit_mut(f);
        }
        if let Some(ty) = &mut self.freeform {
            ty.visit_mut(f);
        }
        for option in self.options.iter_mut().chain(&mut self.tags).flatten() {
            option.visit_types_mut(f);
        }
    }
}
