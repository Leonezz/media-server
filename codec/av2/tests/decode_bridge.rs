//! Run the same bridge admission and wire checks without a pixel decoder.
#![cfg(not(feature = "decode"))]

#[path = "decode/bridge.rs"]
mod bridge;
