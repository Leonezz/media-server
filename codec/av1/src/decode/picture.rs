//! Pictures as the decoder hands them out (cropped to the frame's size, 8-bit samples as bytes and higher bit
//! depths as 16-bit numbers), with a conversion to RGBA for drawing.

use crate::decode::frame::FrameBuf;

/// A plane's samples: bytes for 8-bit video, 16-bit numbers (holding 10-bit values) otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Samples {
    Eight(Vec<u8>),
    High(Vec<u16>),
}

impl Samples {
    /// The sample at an index, whatever its width.
    #[inline]
    pub fn get(&self, i: usize) -> u16 {
        match self {
            Samples::Eight(v) => u16::from(v[i]),
            Samples::High(v) => v[i],
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Samples::Eight(v) => v.len(),
            Samples::High(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A decoded picture: Y, U and V planes (U and V empty for monochrome video).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    /// The size in pixels.
    pub width: usize,
    pub height: usize,
    /// 8 or 10.
    pub bit_depth: u8,
    /// Whether chroma is half the width, and half the height (both for 4:2:0, neither for 4:4:4).
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub monochrome: bool,
    /// `y_stride` samples per row, `height` rows.
    pub y: Samples,
    /// `uv_stride` samples per row, `chroma_height()` rows each.
    pub u: Samples,
    pub v: Samples,
    pub y_stride: usize,
    pub uv_stride: usize,
    /// The colour matrix the stream names (1 for BT.709, 6 for BT.601, 2 for unspecified, ...), and whether its
    /// samples use the full range (0 to 255) rather than the limited one (16 to 235).
    pub matrix_coefficients: u8,
    pub full_range: bool,
}

impl Picture {
    pub fn chroma_width(&self) -> usize {
        if self.monochrome {
            0
        } else {
            (self.width + usize::from(self.subsampling_x)) >> usize::from(self.subsampling_x)
        }
    }

    pub fn chroma_height(&self) -> usize {
        if self.monochrome {
            0
        } else {
            (self.height + usize::from(self.subsampling_y)) >> usize::from(self.subsampling_y)
        }
    }

    /// Crops a decoded frame to `width` by `height`.
    pub(crate) fn from_planes(
        planes: [&[u16]; 3],
        strides: [usize; 3],
        f: &FrameBuf,
        width: usize,
        height: usize,
        matrix: u8,
        full_range: bool,
    ) -> Picture {
        let mono = f.planes.len() == 1;
        let cw = if mono {
            0
        } else {
            (width + f.sub_x) >> f.sub_x
        };
        let ch = if mono {
            0
        } else {
            (height + f.sub_y) >> f.sub_y
        };
        let crop = |p: usize, w: usize, h: usize| -> Samples {
            let mut out16 = Vec::with_capacity(w * h);
            for row in 0..h {
                out16.extend_from_slice(&planes[p][row * strides[p]..row * strides[p] + w]);
            }
            if f.bit_depth == 8 {
                Samples::Eight(out16.into_iter().map(|v| v as u8).collect())
            } else {
                Samples::High(out16)
            }
        };
        Picture {
            width,
            height,
            bit_depth: f.bit_depth,
            subsampling_x: f.sub_x == 1,
            subsampling_y: f.sub_y == 1,
            monochrome: mono,
            y: crop(0, width, height),
            u: if mono { crop(0, 0, 0) } else { crop(1, cw, ch) },
            v: if mono { crop(0, 0, 0) } else { crop(2, cw, ch) },
            y_stride: width,
            uv_stride: cw,
            matrix_coefficients: matrix,
            full_range,
        }
    }

    /// The picture as RGBA, 4 bytes a pixel, row after row. Converted as BT.601, or BT.709 when the stream says
    /// so, in limited range (Y from 16 to 235) unless the stream says full range; 10-bit samples are scaled to 8
    /// bits first. Monochrome pictures are grey.
    pub fn to_rgba(&self) -> Vec<u8> {
        let shift = u32::from(self.bit_depth.saturating_sub(8));
        let to8 = |v: u16| -> i32 {
            if shift == 0 {
                i32::from(v)
            } else {
                ((i32::from(v) + (1 << (shift - 1))) >> shift).min(255)
            }
        };
        // Coefficients in 1/256ths: (Y scale, V to R, U to G, V to G, U to B)
        let bt709 = self.matrix_coefficients == crate::decode::sequence::MC_BT_709;
        let (ys, rv, gu, gv, bu) = match (bt709, self.full_range) {
            (false, false) => (298, 409, 100, 208, 516),
            (true, false) => (298, 459, 55, 136, 541),
            (false, true) => (256, 359, 88, 183, 454),
            (true, true) => (256, 403, 48, 120, 475),
        };
        let y_off = if self.full_range { 0 } else { 16 };
        let mut out = Vec::with_capacity(self.width * self.height * 4);
        let (sx, sy) = (
            usize::from(self.subsampling_x),
            usize::from(self.subsampling_y),
        );
        for row in 0..self.height {
            let c_row = (row >> sy) * self.uv_stride;
            for x in 0..self.width {
                let y = to8(self.y.get(row * self.y_stride + x));
                let (d, e) = if self.monochrome {
                    (0, 0)
                } else {
                    (
                        to8(self.u.get(c_row + (x >> sx))) - 128,
                        to8(self.v.get(c_row + (x >> sx))) - 128,
                    )
                };
                let c = ys * (y - y_off);
                let r = (c + rv * e + 128) >> 8;
                let g = (c - gu * d - gv * e + 128) >> 8;
                let b = (c + bu * d + 128) >> 8;
                out.extend_from_slice(&[
                    r.clamp(0, 255) as u8,
                    g.clamp(0, 255) as u8,
                    b.clamp(0, 255) as u8,
                    255,
                ]);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pic(y: u16, u: u16, v: u16, bit_depth: u8, matrix: u8) -> Picture {
        let s = |x: u16| {
            if bit_depth == 8 {
                Samples::Eight(vec![x as u8])
            } else {
                Samples::High(vec![x])
            }
        };
        Picture {
            width: 1,
            height: 1,
            bit_depth,
            subsampling_x: true,
            subsampling_y: true,
            monochrome: false,
            y: s(y),
            u: s(u),
            v: s(v),
            y_stride: 1,
            uv_stride: 1,
            matrix_coefficients: matrix,
            full_range: false,
        }
    }

    #[test]
    fn rgba_follows_bt601_limited_range() {
        assert_eq!(pic(16, 128, 128, 8, 2).to_rgba(), vec![0, 0, 0, 255]);
        assert_eq!(pic(235, 128, 128, 8, 2).to_rgba(), vec![255, 255, 255, 255]);
        let red = pic(81, 90, 240, 8, 6).to_rgba();
        assert!(red[0] > 250 && red[1] < 5 && red[2] < 5, "{red:?}");
    }

    #[test]
    fn bt709_and_ten_bits() {
        // Pure red in BT.709 limited range is about Y 63, U 102, V 240
        let red = pic(63, 102, 240, 8, 1).to_rgba();
        assert!(red[0] > 250 && red[1] < 5 && red[2] < 5, "{red:?}");
        // Ten-bit white
        assert_eq!(
            pic(940, 512, 512, 10, 2).to_rgba(),
            vec![255, 255, 255, 255]
        );
        let mut mono = pic(126, 0, 0, 8, 2);
        mono.monochrome = true;
        assert_eq!(mono.to_rgba(), vec![128, 128, 128, 255]);
    }

    #[test]
    fn frames_are_cropped() {
        let mut f = FrameBuf::new(10, 6, 64, 3, 1, 1, 10);
        for (i, v) in f.planes[0].data.iter_mut().enumerate() {
            *v = i as u16;
        }
        let planes = [
            &f.planes[0].data[..],
            &f.planes[1].data[..],
            &f.planes[2].data[..],
        ];
        let strides = [f.planes[0].stride, f.planes[1].stride, f.planes[2].stride];
        let p = Picture::from_planes(planes, strides, &f, 5, 3, 1, false);
        assert_eq!((p.chroma_width(), p.chroma_height()), (3, 2));
        assert_eq!(
            p.y,
            Samples::High(vec![
                0, 1, 2, 3, 4, 64, 65, 66, 67, 68, 128, 129, 130, 131, 132
            ])
        );
        assert_eq!(p.u.len(), 6);
    }
}
