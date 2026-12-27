//! AV2 v1.0.0 length-delimited elementary streams (Annex B).
//!
//! The framing layer exposes complete OBU headers, layer identifiers and the
//! signalled sequence configuration. [`assembly::Av2TemporalAssembler`] resolves
//! frame dependencies and output signalling across records. It does not decode
//! tile data or derive presentation timestamps from the order hints.

pub mod assembly;
mod codes;
pub mod errors;
pub mod frame;
mod header;
mod kind;
pub mod metadata;
pub mod msdo;
pub mod obu;
pub mod seq;
