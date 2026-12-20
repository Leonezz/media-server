// Adapted from vp8-decoder 0.1.3. See LICENSE-MIT and NOTICE.
// Analyzer changes: detect partition exhaustion, allow row-level cancellation,
// and observe decisions before transform, filtering and reference replacement.
//! Frame buffers and the public picture types.

/// One plane of a frame buffer. Its stride is its width.
#[derive(Clone, Default)]
pub(crate) struct Plane {
    pub(crate) data: Vec<u8>,
    pub(crate) w: usize,
    pub(crate) h: usize,
}

impl Plane {
    fn new(w: usize, h: usize) -> Self {
        Plane {
            data: vec![0; w * h],
            w,
            h,
        }
    }
}

/// A decoded frame at the macroblock-aligned coded size.
#[derive(Clone, Default)]
pub(crate) struct FrameBuf {
    pub(crate) y: Plane,
    pub(crate) u: Plane,
    pub(crate) v: Plane,
}

impl FrameBuf {
    pub(crate) fn new(mb_cols: usize, mb_rows: usize) -> Self {
        FrameBuf {
            y: Plane::new(mb_cols * 16, mb_rows * 16),
            u: Plane::new(mb_cols * 8, mb_rows * 8),
            v: Plane::new(mb_cols * 8, mb_rows * 8),
        }
    }
}
