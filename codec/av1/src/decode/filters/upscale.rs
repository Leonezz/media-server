//! Q14 horizontal sampling and phases from AV1 §7.16. Inspection uses
//! the same kernel as reconstruction, including the last padded column.

use super::{Frame, FrameHeader, TileError, check_cancelled, clip, tables::UPSCALE_FILTER};

const SCALE: i64 = 1 << 14;

#[derive(Debug, Clone, Copy)]
pub struct Upscale {
    /// Last reconstructed sample in the plane's padded mi grid.
    pub last: i64,
    width: i64,
    output: i64,
    step: i64,
    origin: i64,
}

impl Upscale {
    /// `sub_x` is the horizontal subsampling exponent for this plane.
    pub fn new(header: &FrameHeader, sub_x: u32) -> Self {
        let sub = sub_x.min(1);
        let width = header.width.div_ceil(1 << sub) as i64;
        let output = header.upscaled_width.div_ceil(1 << sub) as i64;
        let step = (width * SCALE + output / 2) / output;
        let rounding_error = step * output - width * SCALE;
        let first =
            ((width - output) * (SCALE / 2) + output / 2) / output + 128 - rounding_error / 2;
        let origin = if width == output {
            0
        } else {
            (first & (SCALE - 1)) - SCALE
        };
        Self {
            last: ((header.mi_cols >> sub) * 4) as i64 - 1,
            width,
            output,
            step,
            origin,
        }
    }

    /// Nearest visible coded column for a displayed sample.
    pub fn coded(self, x: u32) -> u32 {
        ((self.origin + i64::from(x) * self.step + SCALE / 2) >> 14).clamp(0, self.width - 1) as u32
    }

    /// First displayed column owned by coded column `x`. This is the
    /// inverse of `coded` at block boundaries, including partial edge blocks.
    pub fn edge(self, x: u32) -> u32 {
        if i64::from(x) >= self.width {
            return self.output as u32;
        }
        let left = i64::from(x) * SCALE - SCALE / 2 - self.origin;
        ((left + self.step - 1) / self.step).clamp(0, self.output) as u32
    }

    /// Integer source position, 1/64 phase and taps at offsets -3..=4.
    pub fn kernel(self, x: u32) -> (i64, usize, [i32; 8]) {
        let pos = self.origin + i64::from(x) * self.step;
        let phase = ((pos >> 8) & 63) as usize;
        (pos >> 14, phase, UPSCALE_FILTER[phase])
    }
}

pub(super) fn run(
    src: &Frame,
    header: &FrameHeader,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Frame, TileError> {
    let mut output = Frame::new(header.upscaled_width, src.height, src.bit_depth)?;
    for (i, (input, out)) in src.planes.iter().zip(&mut output.planes).enumerate() {
        let scale = Upscale::new(header, u32::from(i != 0));
        for y in 0..out.height {
            check_cancelled(cancelled)?;
            for x in 0..out.width {
                let (base, _, taps) = scale.kernel(x as u32);
                let sum: i32 = taps
                    .iter()
                    .enumerate()
                    .map(|(k, &weight)| {
                        let col = (base + k as i64 - 3).clamp(0, scale.last) as usize;
                        i32::from(input.at(col, y)) * weight
                    })
                    .sum();
                out.set(x, y, clip((sum + 64) >> 7, src.bit_depth));
            }
        }
    }
    Ok(output)
}
