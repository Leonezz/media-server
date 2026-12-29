//! Geometry shared by 8-bit MPEG video pictures. A codec selects the
//! chroma sampling and row alignment before requesting any pixel storage.
#[cfg(feature = "decode")]
mod image;
#[cfg(feature = "decode")]
pub(crate) use image::{Address, Grid, Image, MacroblockMut, Rounding, Samples};

use crate::{VideoError, VideoResult, dc::Component, error::invalid};

const MB_SIDE: u16 = 16;
pub(crate) const MB: usize = MB_SIDE as usize;
const MAX_PIXELS: usize = 8192 * 4320;
const MAX_PADDED_SAMPLES: usize = 64 * 1024 * 1024;

/// Colour component in MPEG block order. The first four blocks are
/// luma, followed by alternating pairs of chroma blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plane {
    Luma,
    Cb,
    Cr,
}

impl Plane {
    pub(crate) fn for_block(index: u8) -> Self {
        const LUMA_BLOCKS: u8 = 4;
        if index < LUMA_BLOCKS {
            Self::Luma
        } else if index.is_multiple_of(2) {
            Self::Cb
        } else {
            Self::Cr
        }
    }
}

impl From<Plane> for Component {
    fn from(plane: Plane) -> Self {
        match plane {
            Plane::Luma => Self::Luma,
            Plane::Cb | Plane::Cr => Self::Chroma,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowAlignment {
    Macroblock,
    FieldPair,
}

impl RowAlignment {
    pub(crate) fn macroblocks(self, (width, height): (u16, u16)) -> (u16, u16) {
        let rows = match self {
            Self::Macroblock => height.div_ceil(MB_SIDE),
            Self::FieldPair => height.div_ceil(2 * MB_SIDE) * 2,
        };
        (width.div_ceil(MB_SIDE), rows)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Sampling {
    Yuv420,
    Yuv422,
    Yuv444,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    width: usize,
    height: usize,
    stride: usize,
    lines: usize,
    mb_width: usize,
    mb_height: usize,
}

impl Layout {
    fn subsampled(self, horizontal: usize, vertical: usize) -> Self {
        Self {
            width: self.width.div_ceil(horizontal),
            height: self.height.div_ceil(vertical),
            stride: self.stride / horizontal,
            lines: self.lines / vertical,
            mb_width: self.mb_width / horizontal,
            mb_height: self.mb_height / vertical,
        }
    }

    // u16 dimensions first satisfy the visible pixel budget. Rounding
    // up adds at most 15 columns and 31 lines, so even the sum of three
    // full-size planes fits in u32.
    fn samples(self) -> usize {
        self.stride * self.lines
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Parity {
    Top,
    Bottom,
}

#[derive(Clone, Copy)]
pub(crate) enum Scan {
    Frame,
    Field(Parity),
}

#[derive(PartialEq, Eq)]
pub(crate) struct FrameLayout([Layout; 3]);

impl FrameLayout {
    pub(crate) fn try_new(
        size: (u16, u16),
        align: RowAlignment,
        sampling: Sampling,
    ) -> VideoResult<Self> {
        let (w, h) = size;
        if w == 0 {
            return Err(invalid("image width", w));
        }
        if h == 0 {
            return Err(invalid("image height", h));
        }
        let (columns, rows) = align.macroblocks(size);
        let (width, height) = (usize::from(w), usize::from(h));
        if width * height > MAX_PIXELS {
            return Err(VideoError::Limit {
                resource: "image pixels",
                limit: MAX_PIXELS,
            });
        }
        let luma = Layout {
            width,
            height,
            stride: usize::from(columns) * MB,
            lines: usize::from(rows) * MB,
            mb_width: MB,
            mb_height: MB,
        };
        let chroma = match sampling {
            Sampling::Yuv420 => luma.subsampled(2, 2),
            Sampling::Yuv422 => luma.subsampled(2, 1),
            Sampling::Yuv444 => luma,
        };
        if luma.samples() + 2 * chroma.samples() > MAX_PADDED_SAMPLES {
            return Err(VideoError::Limit {
                resource: "padded component samples",
                limit: MAX_PADDED_SAMPLES,
            });
        }
        Ok(Self([luma, chroma, chroma]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_pair_alignment_and_chroma_rounding_have_different_boundaries() {
        let (width, height) = (35, 33);
        for (align, lines) in [
            (RowAlignment::Macroblock, 48),
            (RowAlignment::FieldPair, 64),
        ] {
            for (sampling, w, h, step) in [
                (Sampling::Yuv420, 18, 17, 2),
                (Sampling::Yuv422, 18, 33, 1),
                (Sampling::Yuv444, 35, 33, 1),
            ] {
                let [y, cb, cr] = FrameLayout::try_new((width, height), align, sampling)
                    .unwrap()
                    .0;
                assert_eq!((y.width, y.height, y.stride, y.lines), (35, 33, 48, lines));
                assert_eq!((cb.width, cb.height, cb.lines), (w, h, lines / step));
                assert!(cb == cr);
            }
        }
    }

    #[test]
    fn the_last_field_pair_counts_towards_the_padded_sample_limit() {
        let plan = |align| FrameLayout::try_new((8240, 2704), align, Sampling::Yuv444);
        assert!(plan(RowAlignment::Macroblock).is_ok());
        assert!(matches!(
            plan(RowAlignment::FieldPair),
            Err(VideoError::Limit {
                resource: "padded component samples",
                ..
            })
        ));
    }

    #[test]
    fn reject_empty_surfaces_and_check_the_whole_padded_grid_before_allocation() {
        let plan = |w, h, s| FrameLayout::try_new((w, h), RowAlignment::Macroblock, s);
        assert!(plan(0, 1, Sampling::Yuv420).is_err());
        assert!(plan(1, 0, Sampling::Yuv420).is_err());
        assert!(plan(8192, 4320, Sampling::Yuv420).is_ok());
        assert!(matches!(
            plan(8192, 4321, Sampling::Yuv420),
            Err(VideoError::Limit {
                resource: "image pixels",
                ..
            })
        ));
        assert!(matches!(
            plan(8192, 4320, Sampling::Yuv422),
            Err(VideoError::Limit {
                resource: "padded component samples",
                ..
            })
        ));
        assert!(matches!(
            plan(8191, 2730, Sampling::Yuv444),
            Err(VideoError::Limit {
                resource: "padded component samples",
                ..
            })
        ));
    }
}
