//! Padded 8-bit reference grids. The prediction code may read complete
//! coded grids, but only the display rectangle is exported by a decoder.
use super::{FrameLayout, Layout, MB, Plane, Scan};
use crate::{VideoResult, error::invalid};
use codec_dct::SIDE;

pub(crate) type Samples = [[u8; MB]; MB];

/// Rounding for a half-sample displacement. H.262 always rounds ties
/// up. Visual can instead round ties down, as signalled by the VOP.
#[derive(Clone, Copy)]
pub(crate) enum Rounding {
    Up,
    Down,
}

impl Rounding {
    pub(crate) fn mean(self, a: u8, b: u8) -> u8 {
        ((u16::from(a) + u16::from(b) + self.bias()) / 2) as u8
    }

    pub(crate) fn diagonal(self, a: u8, b: u8, c: u8, d: u8) -> u8 {
        ((u16::from(a) + u16::from(b) + u16::from(c) + u16::from(d) + 1 + self.bias()) / 4) as u8
    }

    fn bias(self) -> u16 {
        match self {
            Self::Up => 1,
            Self::Down => 0,
        }
    }
}

pub(crate) struct Grid {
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
    pub(crate) fn samples(&self) -> &[u8] {
        &self.data
    }

    pub(crate) fn macroblock_size(&self) -> (usize, usize) {
        (self.layout.mb_width, self.layout.mb_height)
    }
    pub(crate) fn coded_size(&self) -> (usize, usize) {
        (self.layout.stride, self.layout.lines)
    }

    fn add(
        &mut self,
        address: Address,
        field_dct: bool,
        index: u8,
        samples: [[i16; SIDE]; SIDE],
    ) -> VideoResult<()> {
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
        // A block outside the requested macroblock could still be inside
        // the allocated plane. Reject it before touching an adjacent tile.
        if (right + 1) * SIDE > l.mb_width || (bottom + 1) * SIDE > l.mb_height {
            return Err(invalid("block index", index as u64));
        }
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
        Ok(())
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

    /// Bind the write position to the image whose geometry validated it.
    /// The same check covers all three planes, including subsampled chroma.
    pub(crate) fn macroblock(&mut self, address: Address) -> VideoResult<MacroblockMut<'_>> {
        let l = self.grid(Plane::Luma).layout;
        let rows = l.lines / MB;
        let rows = match address.scan {
            Scan::Frame => rows,
            Scan::Field(_) if rows.is_multiple_of(2) => rows / 2,
            Scan::Field(_) => return Err(invalid("field grid rows", rows as u64)),
        };
        if address.row >= rows {
            return Err(invalid("macroblock row", address.row as u64));
        }
        if address.column >= l.stride / MB {
            return Err(invalid("macroblock column", address.column as u64));
        }
        Ok(MacroblockMut {
            image: self,
            address,
        })
    }

    pub(crate) fn visible_rows(&self, plane: Plane) -> impl ExactSizeIterator<Item = &[u8]> {
        let grid = self.grid(plane);
        let l = grid.layout;
        grid.data
            .chunks_exact(l.stride)
            .take(l.height)
            .map(move |row| &row[..l.width])
    }
}

pub(crate) struct MacroblockMut<'a> {
    image: &'a mut Image,
    address: Address,
}

impl MacroblockMut<'_> {
    pub(crate) fn image(&self) -> &Image {
        self.image
    }
    pub(crate) fn address(&self) -> Address {
        self.address
    }

    pub(crate) fn predict_plane(&mut self, plane: Plane, pixels: &Samples) {
        let grid = &mut self.image.0[plane as usize];
        let l = grid.layout;
        let address = self.address;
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
        field_dct: bool,
        index: u8,
        samples: [[i16; SIDE]; SIDE],
    ) -> VideoResult<()> {
        self.image.0[Plane::for_block(index) as usize].add(self.address, field_dct, index, samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::{Parity, RowAlignment, Sampling};

    #[test]
    fn an_excess_chroma_block_cannot_reach_a_neighbour() {
        for (sampling, end) in [
            (Sampling::Yuv420, 6),
            (Sampling::Yuv422, 8),
            (Sampling::Yuv444, 12),
        ] {
            let mut image = FrameLayout::try_new((32, 32), RowAlignment::Macroblock, sampling)
                .unwrap()
                .allocate();
            let mut target = image
                .macroblock(Address {
                    scan: Scan::Frame,
                    row: 0,
                    column: 0,
                })
                .unwrap();
            for index in [end, end + 1, u8::MAX] {
                assert!(target.add_block(false, index, [[9; SIDE]; SIDE]).is_err());
            }
            assert!(
                image
                    .0
                    .iter()
                    .flat_map(Grid::samples)
                    .all(|&value| value == 0)
            );
        }
    }

    #[test]
    fn frame_and_field_addresses_are_checked_before_multiplication() {
        let mut image = FrameLayout::try_new((16, 16), RowAlignment::Macroblock, Sampling::Yuv420)
            .unwrap()
            .allocate();
        let address = Address {
            scan: Scan::Frame,
            row: 0,
            column: 0,
        };
        assert!(
            image
                .macroblock(Address {
                    column: usize::MAX,
                    ..address
                })
                .is_err()
        );
        assert!(image.macroblock(Address { row: 1, ..address }).is_err());
        assert!(image.macroblock(address).is_ok());
        let mut pair = FrameLayout::try_new((16, 16), RowAlignment::FieldPair, Sampling::Yuv420)
            .unwrap()
            .allocate();
        for parity in [Parity::Top, Parity::Bottom] {
            let field = Address {
                scan: Scan::Field(parity),
                ..address
            };
            assert!(image.macroblock(field).is_err());
            assert!(pair.macroblock(Address { row: 1, ..field }).is_err());
            let mut target = pair.macroblock(field).unwrap();
            target.predict_plane(Plane::Luma, &[[1; MB]; MB]);
            target.add_block(false, 5, [[2; SIDE]; SIDE]).unwrap();
        }
        assert!(pair.grid(Plane::Luma).samples().iter().all(|&v| v == 1));
        assert!(pair.grid(Plane::Cr).samples().iter().all(|&v| v == 2));
    }
}
