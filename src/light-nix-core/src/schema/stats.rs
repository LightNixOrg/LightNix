//! Measures how much of a schema can be written in TOML.

use std::collections::BTreeMap;
use std::fmt;

use super::model::{Module, OptionDecl, Schema, Ty, UnknownReason};

/// How well values of a type can be written in TOML. Ordered best to worst.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Repr {
    /// Plain TOML values.
    Direct,
    /// Needs a LightNix convention (e.g. packages as attribute path strings).
    Convention,
    /// Some alternatives are expressible, others need Nix.
    Partial,
    Unknown,
    /// Only expressible in Nix.
    NixOnly,
}

impl fmt::Display for Repr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Repr::Direct => "direct",
            Repr::Convention => "convention",
            Repr::Partial => "partial",
            Repr::Unknown => "unknown",
            Repr::NixOnly => "nix-only",
        })
    }
}

impl Ty {
    /// The representability of the type, plus notes on what decided it.
    pub fn repr(&self) -> (Repr, Vec<String>) {
        let mut notes = Vec::new();
        let repr = self.repr_inner(&mut notes);
        notes.sort();
        notes.dedup();
        (repr, notes)
    }

    fn repr_inner(&self, notes: &mut Vec<String>) -> Repr {
        match self {
            Ty::Bool
            | Ty::Int { .. }
            | Ty::Float { .. }
            | Ty::Str { .. }
            | Ty::Path
            | Ty::Any(_)
            | Ty::Submodule(_)
            | Ty::AttrTag(_) => Repr::Direct,
            Ty::Package => {
                notes.push("package".into());
                Repr::Convention
            }
            Ty::Enum(values) => {
                if values.iter().any(|v| v.is_null()) {
                    notes.push("enum-with-null".into());
                    Repr::Convention
                } else if values.iter().any(|v| v.is_object() || v.is_array()) {
                    notes.push("enum-with-special-values".into());
                    Repr::Convention
                } else {
                    Repr::Direct
                }
            }
            Ty::List(elem) | Ty::Attrs { elem, .. } => elem.repr_inner(notes),
            // Leaving the key out keeps the default, so an explicit null is
            // only needed to override a non-null default.
            Ty::NullOr(elem) => {
                notes.push("nullOr".into());
                elem.repr_inner(notes)
            }
            Ty::Coerced { from, to } => from.repr_inner(&mut Vec::new()).min(to.repr_inner(notes)),
            Ty::OneOf(alternatives) => {
                let reprs: Vec<Repr> = alternatives.iter().map(|t| t.repr_inner(notes)).collect();
                let best = reprs.iter().copied().min().unwrap_or(Repr::Unknown);
                let worst = reprs.iter().copied().max().unwrap_or(Repr::Unknown);
                if best <= Repr::Convention && worst == Repr::NixOnly {
                    notes.push("either-with-nix-only".into());
                    Repr::Partial
                } else {
                    best
                }
            }
            Ty::NixOnly(name) => {
                notes.push(name.clone());
                Repr::NixOnly
            }
            Ty::Unknown { name, reason } => {
                notes.push(match reason {
                    UnknownReason::UnknownTypeName => format!("unknown-type:{name}"),
                    UnknownReason::Unresolved => "unresolved-submodule".into(),
                    UnknownReason::Deferred => "deferred-submodule".into(),
                    UnknownReason::Truncated => "truncated".into(),
                    UnknownReason::Error(_) => "error".into(),
                });
                Repr::Unknown
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct Stats {
    /// User-facing options, including those inside submodules.
    pub total: usize,
    /// Internal, invisible or read-only options.
    pub skipped: usize,
    pub by_repr: BTreeMap<Repr, usize>,
    pub notes: BTreeMap<(Repr, String), usize>,
    pub examples: BTreeMap<Repr, Vec<String>>,
}

impl Stats {
    pub fn of(schema: &Schema) -> Self {
        let mut stats = Stats::default();
        stats.visit_module(&schema.root, &[]);
        stats
    }

    fn visit_module(&mut self, module: &Module, prefix: &[String]) {
        for option in &module.options {
            self.visit_option(option, prefix);
        }
        if let Some(ty) = &module.freeform {
            self.visit_ty(ty, prefix);
        }
    }

    fn visit_option(&mut self, option: &OptionDecl, prefix: &[String]) {
        let path: Vec<String> = prefix.iter().chain(&option.path).cloned().collect();
        if option.is_user_facing() {
            let (repr, notes) = option.ty.repr();
            self.total += 1;
            *self.by_repr.entry(repr).or_default() += 1;
            for note in notes {
                *self.notes.entry((repr, note)).or_default() += 1;
            }
            let examples = self.examples.entry(repr).or_default();
            if examples.len() < 8 {
                examples.push(path.join("."));
            }
        } else {
            self.skipped += 1;
        }
        self.visit_ty(&option.ty, &path);
    }

    fn visit_ty(&mut self, ty: &Ty, path: &[String]) {
        match ty {
            Ty::Submodule(module) => self.visit_module(module, path),
            Ty::AttrTag(tags) => {
                for tag in tags {
                    self.visit_option(tag, path);
                }
            }
            Ty::List(elem) | Ty::NullOr(elem) => self.visit_ty(elem, path),
            Ty::Attrs { elem, placeholder } => {
                let mut path = path.to_vec();
                path.push(format!("<{placeholder}>"));
                self.visit_ty(elem, &path);
            }
            Ty::OneOf(alternatives) => {
                for ty in alternatives {
                    self.visit_ty(ty, path);
                }
            }
            Ty::Coerced { from, to } => {
                self.visit_ty(from, path);
                self.visit_ty(to, path);
            }
            _ => {}
        }
    }
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "user-facing options: {} (skipped {})", self.total, self.skipped)?;
        for (repr, count) in &self.by_repr {
            let percent = 100.0 * *count as f64 / self.total.max(1) as f64;
            writeln!(f, "  {:<11} {count:>6}  {percent:5.1}%", repr.to_string())?;
            for example in self.examples.get(repr).into_iter().flatten().take(4) {
                writeln!(f, "      e.g. {example}")?;
            }
        }
        writeln!(f, "notes:")?;
        let mut notes: Vec<_> = self.notes.iter().collect();
        notes.sort_by(|a, b| b.1.cmp(a.1));
        for ((repr, note), count) in notes.into_iter().take(30) {
            writeln!(f, "  {:<11} {note:<32} {count}", repr.to_string())?;
        }
        Ok(())
    }
}
