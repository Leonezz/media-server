//! Exercise the 4:2:2 and 4:4:4 admission rules without a pixel backend.
#![cfg(not(feature = "decode"))]

#[path = "decode/chroma.rs"]
mod chroma;
