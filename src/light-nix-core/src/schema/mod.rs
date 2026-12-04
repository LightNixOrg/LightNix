//! Option schemas extracted from Nix module systems.
//!
//! - [`raw`]: the IR emitted by `nix/schema/extract.nix`, as-is
//! - [`model`]: the IR interpreted into TOML-oriented types
//! - [`json_schema`]: JSON Schema output for taplo / tombi
//! - [`stats`]: how much of a schema is representable in TOML

pub mod json_schema;
pub mod model;
pub mod raw;
pub mod stats;
