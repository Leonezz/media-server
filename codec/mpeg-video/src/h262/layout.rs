//! Shared frame/field geometry. Check the complete reference footprint
//! before accepting a sequence, including in inspection-only builds.
use super::sequence::MB_SIDE;
use crate::{
    VideoError, VideoResult,
    error::unsupported,
    h262::{
        Sequence,
        codes::{ChromaFormat, PictureStructure},
    },
};

pub(super) const MB: usize = MB_SIDE as usize;
const MAX_PIXELS: usize = 8192 * 4320;
const MAX_PADDED_SAMPLES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub lines: usize,
    pub mb_width: usize,
    pub mb_height: usize,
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

    // All sizes originate from 14-bit sequence dimensions, rounded
    // to complete macroblocks. Even three 16384² grids fit in u32.
    pub fn samples(self) -> usize {
        self.stride * self.lines
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Parity {
    Top,
    Bottom,
}

#[derive(Clone, Copy)]
pub(super) enum Scan {
    Frame,
    Field(Parity),
}

impl Scan {
    pub fn new(structure: PictureStructure) -> VideoResult<Self> {
        match structure {
            PictureStructure::Frame => Ok(Self::Frame),
            PictureStructure::TopField => Ok(Self::Field(Parity::Top)),
            PictureStructure::BottomField => Ok(Self::Field(Parity::Bottom)),
            PictureStructure::Reserved(v) => Err(unsupported("picture_structure", v)),
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct FrameLayout(pub [Layout; 3]);

impl FrameLayout {
    pub fn try_new(sequence: Sequence<'_>) -> VideoResult<Self> {
        let (columns, rows) = sequence.macroblock_dimensions();
        let (w, h) = sequence.dimensions();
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
        let chroma = match sequence.extension().chroma_format {
            ChromaFormat::Yuv420 => luma.subsampled(2, 2),
            ChromaFormat::Yuv422 => luma.subsampled(2, 1),
            ChromaFormat::Yuv444 => luma,
            ChromaFormat::Reserved(v) => return Err(unsupported("chroma_format", v)),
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
