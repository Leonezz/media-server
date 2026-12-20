//! Super-resolution (section 7.16): a frame coded narrower than it's shown is stretched across with an 8-tap
//! filter at 1/64th-sample phases.

use crate::decode::consts::*;
use crate::decode::frame::FrameBuf;
use crate::decode::frame_header::FrameHeader;
use crate::decode::tables::UPSCALE_FILTER;

/// Fixed-point phase and source support shared by the decoder and probes.
/// The nearest column anchors the block overlay, while all eight taps
/// determine the displayed sample.
#[derive(Clone, Copy, Debug)]
pub struct Upscale {
    pub input: u32,
    pub output: u32,
    pub last: i64,
    initial: i64,
    step: i64,
}

impl Upscale {
    pub fn new(h: &FrameHeader, sub_x: u32) -> Self {
        let down_w = i64::from(round2(h.frame_width as i32, sub_x));
        let up_w = i64::from(round2(h.upscaled_width as i32, sub_x));
        let step = ((down_w << 14) + up_w / 2) / up_w;
        let err = up_w * step - (down_w << 14);
        let initial =
            ((-((up_w - down_w) << 13) + up_w / 2) / up_w + (1 << 7) - err / 2) & ((1 << 14) - 1);
        Self {
            input: down_w as u32,
            output: up_w as u32,
            last: ((h.mi_cols >> sub_x) * 4) as i64 - 1,
            initial: initial - (1 << 14),
            step,
        }
    }

    pub fn kernel(self, x: u32) -> (i64, usize, &'static [i32; 8]) {
        let src_x = self.initial + i64::from(x) * self.step;
        let phase = ((src_x & ((1 << 14) - 1)) >> 8) as usize;
        (src_x >> 14, phase, &UPSCALE_FILTER[phase])
    }

    pub fn coded(self, x: u32) -> u32 {
        let (base, phase, _) = self.kernel(x);
        (base + i64::from(phase >= 32)).clamp(0, i64::from(self.input) - 1) as u32
    }

    /// First visible column whose anchor is at or beyond the coded edge.
    pub fn edge(self, column: u32) -> u32 {
        if column == 0 {
            return 0;
        }
        if column >= self.input {
            return self.output;
        }
        let threshold = (i64::from(column) << 14) - (1 << 13) - self.initial;
        ((threshold + self.step - 1) / self.step).clamp(0, i64::from(self.output)) as u32
    }
}

/// The upscaling process: `input` (FrameWidth across) stretched to UpscaledWidth.
pub fn upscale(
    input: &FrameBuf,
    h: &FrameHeader,
    sb: usize,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<FrameBuf, crate::decode::Av1Error> {
    let num_planes = input.planes.len();
    let mut out = FrameBuf::new(
        h.upscaled_width as usize,
        h.frame_height as usize,
        sb,
        num_planes,
        input.sub_x,
        input.sub_y,
        input.bit_depth,
    );
    let pmax = (1i32 << input.bit_depth) - 1;
    for plane in 0..num_planes {
        let (sx, sy) = if plane > 0 {
            (input.sub_x as u32, input.sub_y as u32)
        } else {
            (0, 0)
        };
        let scale = Upscale::new(h, sx);
        let max_x = scale.last;
        let up_w = scale.output;
        let plane_h = round2(h.frame_height as i32, sy) as usize;
        let src = &input.planes[plane];
        let dst = &mut out.planes[plane];
        for y in 0..plane_h.min(src.height).min(dst.height) {
            crate::decode::inspect::check(cancelled)?;
            let row = &src.data[y * src.stride..];
            for x in 0..(up_w as usize).min(dst.width) {
                let (px, _, filt) = scale.kernel(x as u32);
                let mut sum = 0i32;
                for (k, &tap) in filt.iter().enumerate() {
                    let sxp =
                        (px + k as i64 - 3).clamp(0, max_x.min(src.width as i64 - 1)) as usize;
                    sum += i32::from(row[sxp]) * tap;
                }
                dst.data[y * dst.stride + x] = round2(sum, 7).clamp(0, pmax) as u16;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flat_frame_stays_flat_and_widens() {
        let mut input = FrameBuf::new(64, 16, 64, 1, 1, 1, 8);
        input.planes[0].data.fill(77);
        let h = FrameHeader {
            frame_width: 64,
            upscaled_width: 128,
            frame_height: 16,
            mi_cols: 16,
            ..Default::default()
        };
        let out = upscale(&input, &h, 64, &mut || false).unwrap();
        assert_eq!(out.planes[0].width, 128);
        for y in 0..16 {
            for x in 0..128 {
                assert_eq!(out.planes[0].at(x, y), 77);
            }
        }
    }

    #[test]
    fn a_ramp_stays_a_ramp() {
        let mut input = FrameBuf::new(32, 4, 64, 1, 1, 1, 8);
        for y in 0..4 {
            for x in 0..32 {
                input.planes[0].set(x, y, (x * 4) as u16);
            }
        }
        let h = FrameHeader {
            frame_width: 32,
            upscaled_width: 64,
            frame_height: 4,
            mi_cols: 8,
            ..Default::default()
        };
        let out = upscale(&input, &h, 64, &mut || false).unwrap();
        // Away from the edges, each output sample sits between its neighbours
        for x in 8..56 {
            let (a, b) = (out.planes[0].at(x, 0), out.planes[0].at(x + 1, 0));
            assert!(a <= b && b - a <= 3, "{x}: {a} {b}");
        }
    }
}
