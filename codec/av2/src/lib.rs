//! AV2 v1.0.0 length-delimited elementary streams (Annex B).
//!
//! The framing layer exposes complete OBU headers, layer identifiers and the
//! signalled sequence configuration. Tile groups need decoder state and may
//! be continuations. OBU boundaries alone do not imply random-access points.

mod codes;
pub mod errors;
pub mod frame;
mod header;
mod kind;
pub mod msdo;
pub mod obu;
pub mod seq;
