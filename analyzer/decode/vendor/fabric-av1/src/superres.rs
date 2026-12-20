//! Super-resolution (section 7.16): a frame coded narrower than it's shown is stretched across with an 8-tap
//! filter at 1/64th-sample phases.

use crate::consts::*;
use crate::frame::FrameBuf;
use crate::frame_header::FrameHeader;
use crate::tables::UPSCALE_FILTER;

/// The upscaling process: `input` (FrameWidth across) stretched to UpscaledWidth.
pub fn upscale(input: &FrameBuf, h: &FrameHeader, sb: usize) -> FrameBuf {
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
        let down_w = round2(h.frame_width as i32, sx) as i64;
        let up_w = round2(h.upscaled_width as i32, sx) as i64;
        let plane_h = round2(h.frame_height as i32, sy) as usize;
        let step = ((down_w << 14) + up_w / 2) / up_w;
        let err = up_w * step - (down_w << 14);
        let initial =
            ((-((up_w - down_w) << 13) + up_w / 2) / up_w + (1 << 7) - err / 2) & ((1 << 14) - 1);
        let mi_w = (h.mi_cols >> sx) as i64;
        let max_x = mi_w * 4 - 1;
        let src = &input.planes[plane];
        let dst = &mut out.planes[plane];
        for y in 0..plane_h.min(src.height).min(dst.height) {
            let row = &src.data[y * src.stride..];
            for x in 0..(up_w as usize).min(dst.width) {
                let src_x = -(1i64 << 14) + initial + x as i64 * step;
                let px = src_x >> 14;
                let phase = ((src_x & ((1 << 14) - 1)) >> 8) as usize;
                let filt = &UPSCALE_FILTER[phase];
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
    out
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
        let out = upscale(&input, &h, 64);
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
        let out = upscale(&input, &h, 64);
        // Away from the edges, each output sample sits between its neighbours
        for x in 8..56 {
            let (a, b) = (out.planes[0].at(x, 0), out.planes[0].at(x + 1, 0));
            assert!(a <= b && b - a <= 3, "{x}: {a} {b}");
        }
    }
}
