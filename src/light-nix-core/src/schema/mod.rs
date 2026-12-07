//! Option schemas extracted from Nix module systems.
//!
//! - [`raw`]: the IR emitted by `nix/schema/extract.nix`, as-is
//! - [`model`]: the IR interpreted into TOML-oriented types
//! - [`hints`]: per-option overrides shared with the Nix decoder
//! - [`json_schema`]: JSON Schema output for taplo / tombi
//! - [`lookup`]: that JSON Schema read back, for the CLI
//! - [`stats`]: how much of a schema is representable in TOML

pub mod hints;
pub mod json_schema;
pub mod lookup;
pub mod model;
pub mod raw;
pub mod stats;
