//! AV2 v1.0.0 length-delimited elementary streams (Annex B).
//!
//! The framing layer exposes complete OBU headers, layer identifiers and the
//! signalled sequence configuration. [`assembly::Av2TemporalAssembler`] resolves
//! frame dependencies and output signalling across records. The optional
//! `decode` feature reconstructs pictures in coding order. Presentation
//! timestamps remain the responsibility of the enclosing format.

pub mod assembly;
pub mod atlas;
mod codes;
pub mod content;
pub mod decode;
pub mod errors;
pub mod film_grain;
pub mod frame;
mod header;
mod kind;
pub mod lcr;
pub mod metadata;
pub mod msdo;
pub mod obu;
pub mod ops;
pub mod quantizer;
pub mod seq;
