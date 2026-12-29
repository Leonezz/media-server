//! Padded 8-bit reference grids. The prediction code may read complete
//! coded grids, but only the display rectangle is exported by a decoder.
use super::{FrameLayout, Layout, MB, Plane, Scan};
use codec_dct::SIDE;

pub(crate) type Samples = [[u8; MB]; MB];

pub(crate) struct Grid {
    pub(crate) layout: Layout,
    data: Vec<u8>,
}

impl Grid {
    fn new(layout: Layout) -> Self {
        Self {
            layout,
            data: vec![0; layout.samples()],
        }
    }
    pub(crate) fn samples(&self) -> &[u8] {
        &self.data
    }

    fn add(&mut self, address: Address, field_dct: bool, index: u8, samples: [[i16; SIDE]; SIDE]) {
        let l = self.layout;
        let plane = Plane::for_block(index);
        let index = usize::from(index);
        // Y blocks are row-major. Cb/Cr alternate within each pair and
        // 4:4:4 transmits the two left blocks before the right ones.
        let (right, bottom) = if plane == Plane::Luma {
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
        for (i, row) in samples.into_iter().enumerate() {
            let offset = (y + i * step) * l.stride + x;
            for (to, sample) in self.data[offset..offset + SIDE].iter_mut().zip(row) {
                *to = (i32::from(*to) + i32::from(sample)).clamp(0, i32::from(u8::MAX)) as u8;
            }
        }
    }
}

impl Scan {
    pub(crate) fn position(self, row: usize, step: usize) -> (usize, usize) {
        match self {
            Self::Frame => (row, step),
            Self::Field(parity) => (2 * row + parity as usize, 2 * step),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Address {
    pub scan: Scan,
    pub row: usize,
    pub column: usize,
}

pub(crate) struct Image([Grid; 3]);

impl FrameLayout {
    pub(crate) fn allocate(&self) -> Image {
        Image(self.0.map(Grid::new))
    }
}

impl Image {
    pub(crate) fn grid(&self, plane: Plane) -> &Grid {
        &self.0[plane as usize]
    }

    pub(crate) fn predict_plane(&mut self, plane: Plane, address: Address, pixels: &Samples) {
        let grid = &mut self.0[plane as usize];
        let l = grid.layout;
        let x = address.column * l.mb_width;
        for (i, row) in pixels[..l.mb_height].iter().enumerate() {
            let (y, _) = address.scan.position(address.row * l.mb_height + i, 1);
            let offset = y * l.stride + x;
            grid.data[offset..offset + l.mb_width].copy_from_slice(&row[..l.mb_width]);
        }
    }
    /// Add one 8×8 spatial residual to a prediction or a zeroed intra block.
    pub(crate) fn add_block(
        &mut self,
        address: Address,
        field_dct: bool,
        index: u8,
        samples: [[i16; SIDE]; SIDE],
    ) {
        self.0[Plane::for_block(index) as usize].add(address, field_dct, index, samples);
    }

    pub fn visible_rows(&self, plane: Plane) -> impl ExactSizeIterator<Item = &[u8]> {
        let grid = self.grid(plane);
        let l = grid.layout;
        grid.data
            .chunks_exact(l.stride)
            .take(l.height)
            .map(move |row| &row[..l.width])
    }
}
