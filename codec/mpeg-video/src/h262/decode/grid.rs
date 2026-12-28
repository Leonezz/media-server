//! Padded reference surface and the block order in H.262 Figures
//! 6-10–6-12. A field selects alternate rows of the *same* frame.
mod prediction;
use codec_dct::SIDE;

use super::{Plane, Residual};
use crate::h262::layout::{FrameLayout, Layout, MB};
pub(super) use crate::h262::layout::{Parity, Scan};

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

impl Scan {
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

impl FrameLayout {
    pub(super) fn allocate(&self) -> Image {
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
