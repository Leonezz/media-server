//! Common coordinates and prediction data for AVC and HEVC picture inspection.

/// Half-open rectangle in visible luma samples, clipped to the conformance window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prediction {
    Intra,
    Inter,
    Skip,
    Direct,
    Pcm,
}

/// Final predicted displacement in quarter-luma samples and its active list index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionVector {
    pub dx: i16,
    pub dy: i16,
    pub ref_idx: u8,
}
