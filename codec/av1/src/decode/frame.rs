//! Native-depth AV1 reference surfaces. Visible dimensions are independent
//! of the padding needed when reconstructing the last coding block.

use crate::seq::Av1ColorConfig;

use super::{MAX_LUMA_SAMPLES, tiles::TileError};

#[derive(Clone, Debug)]
pub struct Plane {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub(super) data: Vec<u16>,
}

impl Plane {
    fn new(width: usize, height: usize, sx: usize, sy: usize) -> Result<Self, TileError> {
        let stride = width.next_multiple_of(Frame::ALIGNMENT >> sx);
        let len = stride
            .checked_mul(height.next_multiple_of(Frame::ALIGNMENT >> sy))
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
    /// Native planes in coded order, Y alone for monochrome or all three
    /// components for color (G, B, R for an identity matrix).
    pub planes: Box<[Plane]>,
    pub(super) color: Av1ColorConfig,
}

impl Frame {
    const ALIGNMENT: usize = 128;

    /// Charge the same padded allocation as a reconstructed surface, with
    /// the requested width after super-resolution.
    pub(super) fn padded_samples(&self, width: usize) -> Option<usize> {
        let luma = width
            .checked_next_multiple_of(Self::ALIGNMENT)?
            .checked_mul(self.height.checked_next_multiple_of(Self::ALIGNMENT)?)?;
        (0..self.color.plane_count()).try_fold(0usize, |sum, p| {
            let (sx, sy) = self.color.subsampling(p);
            sum.checked_add(luma >> (sx + sy))
        })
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

    pub(super) fn new(
        width: usize,
        height: usize,
        color: Av1ColorConfig,
    ) -> Result<Self, TileError> {
        Self::check_dimensions(width, height)?;
        let mut planes = Vec::with_capacity(color.plane_count());
        for p in 0..color.plane_count() {
            let (sx, sy) = color.subsampling(p);
            planes.push(Plane::new(
                width.div_ceil(1 << sx),
                height.div_ceil(1 << sy),
                sx,
                sy,
            )?);
        }
        Ok(Self {
            width,
            height,
            bit_depth: color.bit_depth.as_u8(),
            planes: planes.into_boxed_slice(),
            color,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Area {
    pub plane: usize,
    pub sx: usize,
    pub sy: usize,
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Area {
    pub fn contains(self, plane: usize, x: usize, y: usize) -> bool {
        self.plane == plane
            && (self.x..self.x + self.w).contains(&x)
            && (self.y..self.y + self.h).contains(&y)
    }

    pub fn intersects(self, other: Self) -> bool {
        self.plane == other.plane
            && self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }

    pub fn block(b: &super::tiles::Leaf, plane: usize, color: Av1ColorConfig) -> Self {
        let (sx, sy) = color.subsampling(plane);
        Self {
            plane,
            sx,
            sy,
            x: (usize::from(b.x) >> (2 + sx)) * 4,
            y: (usize::from(b.y) >> (2 + sy)) * 4,
            w: (usize::from(b.width) >> sx).max(4),
            h: (usize::from(b.height) >> sy).max(4),
        }
    }

    pub fn transform(tx: &super::tiles::Transform, color: Av1ColorConfig) -> Self {
        let plane = usize::from(tx.plane);
        let (sx, sy) = color.subsampling(plane);
        Self {
            plane,
            sx,
            sy,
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
    fn padded_sample_budget_counts_only_native_planes() {
        for (mono_chrome, subsampling_x, subsampling_y, factor) in [
            (true, true, true, 2),
            (false, true, true, 3),
            (false, true, false, 4),
            (false, false, false, 6),
        ] {
            let color = Av1ColorConfig {
                mono_chrome,
                subsampling_x,
                subsampling_y,
                ..Default::default()
            };
            let frame = Frame::new(129, 65, color).unwrap();
            let count = frame
                .planes
                .iter()
                .map(|p| p.samples().len())
                .sum::<usize>();
            assert_eq!(frame.planes.len(), color.plane_count());
            assert_eq!(count, 256 * 128 * factor / 2);
            assert_eq!(frame.padded_samples(129), Some(count));
            assert_eq!(frame.padded_samples(257), Some(384 * 128 * factor / 2));
        }
    }

    #[test]
    fn visible_rows_do_not_include_coding_padding() {
        let mut frame = Frame::new(
            129,
            65,
            Av1ColorConfig {
                bit_depth: crate::seq::Av1BitDepth::Bit10,
                ..Default::default()
            },
        )
        .unwrap();
        let uv = &mut frame.planes[1];
        assert_eq!((uv.width, uv.height, uv.stride), (65, 33, 128));
        uv.set(64, 32, 811);
        uv.set(65, 32, 17);
        assert_eq!(uv.rows().last().unwrap().last(), Some(&811));
        assert_eq!(uv.clamped(65, 32), 811);
        assert_eq!(uv.at(65, 32), 17);
        assert!(matches!(
            Frame::new(usize::MAX, 1, Av1ColorConfig::default()),
            Err(TileError::Limit)
        ));
        assert!(matches!(
            Frame::new(16_384, 8_704, Av1ColorConfig::default()),
            Err(TileError::Limit)
        ));
    }
}
