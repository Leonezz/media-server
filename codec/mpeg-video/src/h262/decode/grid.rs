//! Padded reference surface and the block order in H.262 Figures
//! 6-10–6-12. A field selects alternate rows of the *same* frame.
mod prediction;
use codec_dct::SIDE;

use super::{Plane, Residual};
use crate::{
    VideoError, VideoResult,
    error::unsupported,
    h262::{
        Sequence,
        codes::{ChromaFormat, PictureStructure},
    },
};

const MB: usize = 2 * SIDE;
const MAX_PIXELS: usize = 8192 * 4320;
const MAX_PADDED_SAMPLES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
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

    // All sizes originate from 14-bit sequence dimensions, rounded
    // to complete macroblocks. Even three 16384² grids fit in u32.
    fn samples(self) -> usize {
        self.stride * self.lines
    }
}

struct Grid {
    layout: Layout,
    data: Vec<u8>,
}

impl Grid {
    fn new(layout: Layout) -> Self {
        Self {
            layout,
            data: vec![0; layout.samples()],
        }
    }

    fn write(&mut self, address: Address, field_dct: bool, block: &Residual<'_>) {
        let l = self.layout;
        let index = usize::from(block.index());
        // Y blocks are row-major. Cb/Cr alternate within each pair and
        // 4:4:4 transmits the two left blocks before the right ones.
        let (right, bottom) = if block.plane() == Plane::Luma {
            (index % 2, index / 2)
        } else {
            let pair = (index - 4) / 2;
            (pair / 2, pair % 2)
        };
        // 4:2:0 chroma always has a single block per component.
        let interleaved = matches!(address.scan, Scan::Frame) && field_dct && l.mb_height == MB;
        let x = address.column * l.mb_width + right * SIDE;
        let y = address.row * l.mb_height + bottom * if interleaved { 1 } else { SIDE };
        let step = if interleaved { 2 } else { 1 };
        let (y, step) = address.scan.position(y, step);
        for (i, row) in block.samples().into_iter().enumerate() {
            let offset = (y + i * step) * l.stride + x;
            for (to, sample) in self.data[offset..offset + SIDE].iter_mut().zip(row) {
                *to = (i32::from(*to) + i32::from(sample)).clamp(0, i32::from(u8::MAX)) as u8;
            }
        }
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

    fn position(self, row: usize, step: usize) -> (usize, usize) {
        match self {
            Self::Frame => (row, step),
            Self::Field(parity) => (2 * row + parity as usize, 2 * step),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Address {
    pub scan: Scan,
    pub row: usize,
    pub column: usize,
}

pub(super) struct Image([Grid; 3]);

pub(super) struct FrameLayout([Layout; 3]);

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

    pub fn allocate(&self) -> Image {
        Image(self.0.map(Grid::new))
    }
}

impl Image {
    pub fn write(&mut self, address: Address, field_dct: bool, blocks: &[Residual<'_>]) {
        for block in blocks {
            self.0[block.plane() as usize].write(address, field_dct, block);
        }
    }

    pub fn visible_rows(&self, plane: Plane) -> impl ExactSizeIterator<Item = &[u8]> {
        let grid = &self.0[plane as usize];
        let l = grid.layout;
        grid.data
            .chunks_exact(l.stride)
            .take(l.height)
            .map(move |row| &row[..l.width])
    }
}
