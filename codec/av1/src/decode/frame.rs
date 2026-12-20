//! Native-depth AV1 reference surfaces. Visible dimensions are independent
//! of the padding needed when reconstructing the last coding block.

use super::{MAX_LUMA_SAMPLES, tiles::TileError};

#[derive(Clone, Debug)]
pub struct Plane {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub(super) data: Vec<u16>,
}

impl Plane {
    fn new(width: usize, height: usize, alignment: usize) -> Result<Self, TileError> {
        let stride = width.next_multiple_of(alignment);
        let len = stride
            .checked_mul(height.next_multiple_of(alignment))
            .ok_or(TileError::Limit)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| TileError::Limit)?;
        data.resize(len, 0);
        Ok(Self {
            width,
            height,
            stride,
            data,
        })
    }

    /// The padded sample surface, with row spacing given by stride.
    pub fn samples(&self) -> &[u16] {
        &self.data
    }

    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[u16]> {
        self.data
            .chunks_exact(self.stride)
            .take(self.height)
            .map(|row| &row[..self.width])
    }

    #[inline]
    pub fn at(&self, x: usize, y: usize) -> u16 {
        self.data[y * self.stride + x]
    }

    #[inline]
    pub(super) fn set(&mut self, x: usize, y: usize, value: u16) {
        self.data[y * self.stride + x] = value;
    }

    #[inline]
    pub(super) fn clamped(&self, x: i32, y: i32) -> u16 {
        self.at(
            x.clamp(0, self.width as i32 - 1) as usize,
            y.clamp(0, self.height as i32 - 1) as usize,
        )
    }
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub bit_depth: u8,
    pub planes: [Plane; 3],
}

impl Frame {
    const ALIGNMENT: usize = 128;

    /// The two chroma surfaces each occupy a quarter of the padded luma grid.
    pub(super) fn padded_samples(width: usize, height: usize) -> Option<usize> {
        let luma = width
            .checked_next_multiple_of(Self::ALIGNMENT)?
            .checked_mul(height.checked_next_multiple_of(Self::ALIGNMENT)?)?;
        luma.checked_add(luma / 2)
    }

    pub(super) fn check_dimensions(width: usize, height: usize) -> Result<(), TileError> {
        if !(1..=16_384).contains(&width)
            || !(1..=8_704).contains(&height)
            || width * height > MAX_LUMA_SAMPLES
        {
            return Err(TileError::Limit);
        }
        Ok(())
    }

    pub(super) fn new(width: usize, height: usize, bit_depth: u8) -> Result<Self, TileError> {
        Self::check_dimensions(width, height)?;
        let chroma = || Plane::new(width.div_ceil(2), height.div_ceil(2), Self::ALIGNMENT / 2);
        Ok(Self {
            width,
            height,
            bit_depth,
            planes: [
                Plane::new(width, height, Self::ALIGNMENT)?,
                chroma()?,
                chroma()?,
            ],
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Area {
    pub plane: usize,
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Area {
    pub fn block(b: &super::tiles::Leaf, plane: usize) -> Self {
        let sub = usize::from(plane > 0);
        Self {
            plane,
            x: (usize::from(b.x) >> (2 + sub)) * 4,
            y: (usize::from(b.y) >> (2 + sub)) * 4,
            w: (usize::from(b.width) >> sub).max(4),
            h: (usize::from(b.height) >> sub).max(4),
        }
    }

    pub fn transform(tx: &super::tiles::Transform) -> Self {
        Self {
            plane: tx.plane.into(),
            x: tx.x.into(),
            y: tx.y.into(),
            w: tx.width.into(),
            h: tx.height.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_rows_do_not_include_coding_padding() {
        let mut frame = Frame::new(129, 65, 10).unwrap();
        let uv = &mut frame.planes[1];
        assert_eq!((uv.width, uv.height, uv.stride), (65, 33, 128));
        uv.set(64, 32, 811);
        uv.set(65, 32, 17);
        assert_eq!(uv.rows().last().unwrap().last(), Some(&811));
        assert_eq!(uv.clamped(65, 32), 811);
        assert_eq!(uv.at(65, 32), 17);
        assert!(matches!(
            Frame::new(usize::MAX, 1, 8),
            Err(TileError::Limit)
        ));
        assert!(matches!(
            Frame::new(16_384, 8_704, 8),
            Err(TileError::Limit)
        ));
    }
}
