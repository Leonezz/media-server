//! Frames as the decoder keeps them (whole superblocks, every sample 16 bits whatever the bit depth), and pictures
//! as it hands them out (cropped to the frame's size, 8-bit samples as bytes), with a conversion to RGBA for
//! drawing.

use crate::decode::header::{CS_RGB, ColorConfig};

/// One plane of a frame, a whole number of superblocks wide and high.
#[derive(Clone, Debug, Default)]
pub struct FramePlane {
    pub data: Vec<u16>,
    /// The samples a row holds: a whole number of superblocks (and as many rows).
    pub stride: usize,
    /// The samples that are part of the picture, across and down.
    pub width: usize,
    pub height: usize,
}

/// A decoded frame.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub color: ColorConfig,
    /// The size the stream asks for the frame to be shown at.
    pub render: (usize, usize),
    pub planes: [FramePlane; 3],
}

impl Frame {
    /// A frame of `width` x `height` pixels, room for whole superblocks.
    pub fn new(width: usize, height: usize, color: ColorConfig) -> Frame {
        let (aw, ah) = (width.div_ceil(64) * 64, height.div_ceil(64) * 64);
        let (sx, sy) = (usize::from(color.ss_x), usize::from(color.ss_y));
        let plane = |sx: usize, sy: usize| FramePlane {
            data: vec![0; (aw >> sx) * (ah >> sy)],
            stride: aw >> sx,
            width: (width + sx) >> sx,
            height: (height + sy) >> sy,
        };
        Frame {
            width,
            height,
            color,
            render: (width, height),
            planes: [plane(0, 0), plane(sx, sy), plane(sx, sy)],
        }
    }
}

/// One plane's samples: bytes at 8 bits, otherwise 16 bits each (the low 10 or 12 bits used).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Samples {
    Eight(Vec<u8>),
    High(Vec<u16>),
}

/// One plane of a picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plane {
    /// The samples across and down.
    pub width: usize,
    pub height: usize,
    /// Samples (not bytes) from one row to the next.
    pub stride: usize,
    pub samples: Samples,
}

impl Plane {
    /// The sample at (`x`, `y`), as a number.
    pub fn sample(&self, x: usize, y: usize) -> u16 {
        let i = y * self.stride + x;
        match &self.samples {
            Samples::Eight(s) => s.get(i).copied().map(u16::from).unwrap_or(0),
            Samples::High(s) => s.get(i).copied().unwrap_or(0),
        }
    }
}

/// A decoded picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    /// The size in pixels.
    pub width: usize,
    pub height: usize,
    /// The size the stream asks for it to be shown at (only a hint: the picture is never scaled here).
    pub render_width: usize,
    pub render_height: usize,
    /// 8, 10 or 12.
    pub bit_depth: u8,
    /// 1 when chroma has half as many samples across (or down) as luma, 0 when as many: 4:2:0 is 1 and 1, 4:2:2 is
    /// 1 and 0, 4:4:0 is 0 and 1, 4:4:4 is 0 and 0.
    pub subsampling_x: u8,
    pub subsampling_y: u8,
    /// The colour space as the stream names it: 0 unknown, 1 BT.601, 2 BT.709, 3 SMPTE-170, 4 SMPTE-240,
    /// 5 BT.2020, 7 RGB (whose planes are G, B and R).
    pub color_space: u8,
    /// Full range samples, rather than studio swing (16 to 235 at 8 bits).
    pub full_range: bool,
    /// Y, U and V (or G, B and R).
    pub planes: [Plane; 3],
}

fn crop(p: &FramePlane, bit_depth: u8) -> Plane {
    let rows = p.data.chunks_exact(p.stride.max(1)).take(p.height);
    let samples = if bit_depth == 8 {
        let mut out = Vec::with_capacity(p.width * p.height);
        for row in rows {
            out.extend(row[..p.width.min(row.len())].iter().map(|&s| s as u8));
        }
        Samples::Eight(out)
    } else {
        let mut out = Vec::with_capacity(p.width * p.height);
        for row in rows {
            out.extend_from_slice(&row[..p.width.min(row.len())]);
        }
        Samples::High(out)
    };
    Plane {
        width: p.width,
        height: p.height,
        stride: p.width,
        samples,
    }
}

impl Picture {
    pub(crate) fn from_frame(f: &Frame) -> Picture {
        let bd = f.color.bit_depth;
        Picture {
            width: f.width,
            height: f.height,
            render_width: f.render.0,
            render_height: f.render.1,
            bit_depth: bd,
            subsampling_x: f.color.ss_x,
            subsampling_y: f.color.ss_y,
            color_space: f.color.color_space,
            full_range: f.color.full_range,
            planes: [
                crop(&f.planes[0], bd),
                crop(&f.planes[1], bd),
                crop(&f.planes[2], bd),
            ],
        }
    }

    /// The picture as RGBA, 4 bytes a pixel, row after row: converted as BT.601 with limited range (Y from 16 to
    /// 235 at 8 bits), as VP9 video is normally shown, high bit depths scaled to 8 bits; RGB video is copied as it
    /// is, scaled to 8 bits.
    pub fn to_rgba(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.width * self.height * 4);
        let shift = i64::from(self.bit_depth.saturating_sub(8));
        let [yp, up, vp] = &self.planes;
        let (sx, sy) = (
            usize::from(self.subsampling_x),
            usize::from(self.subsampling_y),
        );
        for row in 0..self.height {
            for x in 0..self.width {
                let y = i64::from(yp.sample(x, row));
                let u = i64::from(up.sample(x >> sx, row >> sy));
                let v = i64::from(vp.sample(x >> sx, row >> sy));
                let (r, g, b) = if self.color_space == CS_RGB {
                    (v >> shift, y >> shift, u >> shift)
                } else {
                    let c = 298 * (y - (16 << shift));
                    let d = u - (128 << shift);
                    let e = v - (128 << shift);
                    let round = 128 << shift;
                    let s = 8 + shift;
                    (
                        (c + 409 * e + round) >> s,
                        (c - 100 * d - 208 * e + round) >> s,
                        (c + 516 * d + round) >> s,
                    )
                };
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

    #[test]
    fn a_frame_is_cropped_to_the_picture() {
        let color = ColorConfig {
            bit_depth: 8,
            color_space: 1,
            full_range: false,
            ss_x: 1,
            ss_y: 1,
        };
        let mut f = Frame::new(5, 3, color);
        assert_eq!(
            (
                f.planes[0].stride,
                f.planes[0].data.len(),
                f.planes[1].stride
            ),
            (64, 64 * 64, 32)
        );
        assert_eq!((f.planes[1].width, f.planes[1].height), (3, 2));
        for (i, p) in f.planes[0].data.iter_mut().enumerate() {
            *p = (i % 64 + i / 64 * 10) as u16;
        }
        f.planes[1].data.fill(7);
        let pic = Picture::from_frame(&f);
        assert_eq!(
            pic.planes[0].samples,
            Samples::Eight(vec![0, 1, 2, 3, 4, 10, 11, 12, 13, 14, 20, 21, 22, 23, 24])
        );
        assert_eq!(pic.planes[1].samples, Samples::Eight(vec![7; 6]));
        assert_eq!(pic.planes[2].stride, 3);
    }

    fn one_pixel(bit_depth: u8, color_space: u8, y: u16, u: u16, v: u16) -> Picture {
        let plane = |s: u16| Plane {
            width: 1,
            height: 1,
            stride: 1,
            samples: if bit_depth == 8 {
                Samples::Eight(vec![s as u8])
            } else {
                Samples::High(vec![s])
            },
        };
        Picture {
            width: 1,
            height: 1,
            render_width: 1,
            render_height: 1,
            bit_depth,
            subsampling_x: 1,
            subsampling_y: 1,
            color_space,
            full_range: false,
            planes: [plane(y), plane(u), plane(v)],
        }
    }

    #[test]
    fn rgba_follows_bt601_limited_range_at_every_bit_depth() {
        assert_eq!(one_pixel(8, 1, 16, 128, 128).to_rgba(), vec![0, 0, 0, 255]);
        assert_eq!(
            one_pixel(8, 1, 235, 128, 128).to_rgba(),
            vec![255, 255, 255, 255]
        );
        assert_eq!(
            one_pixel(8, 1, 126, 128, 128).to_rgba(),
            vec![128, 128, 128, 255]
        );
        // Pure red in BT.601 limited range is about Y 81, U 90, V 240
        let red = one_pixel(8, 1, 81, 90, 240).to_rgba();
        assert!(red[0] > 250 && red[1] < 5 && red[2] < 5, "{red:?}");
        // The same at 10 and 12 bits
        assert_eq!(
            one_pixel(10, 1, 126 << 2, 128 << 2, 128 << 2).to_rgba(),
            vec![128, 128, 128, 255]
        );
        assert_eq!(
            one_pixel(12, 1, 235 << 4, 128 << 4, 128 << 4).to_rgba(),
            vec![255, 255, 255, 255]
        );
        // RGB is G, B, R
        assert_eq!(
            one_pixel(10, CS_RGB, 400, 800, 40).to_rgba(),
            vec![10, 100, 200, 255]
        );
    }
}
