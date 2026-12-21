//! RFC 6386 §14. The decoder and a later sample probe use exactly these
//! same fixed point operations, including the two rounds of the DC path.
use super::parameters::FACTORS;

pub const SCAN: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quantizer {
    pub index: u8,
    pub luma: [i16; 2],
    pub second_order: [i16; 2],
    pub chroma: [i16; 2],
}

impl Quantizer {
    pub(super) fn new(index: u8, [y_dc, y2_dc, y2_ac, uv_dc, uv_ac]: [i8; 5]) -> Self {
        let at =
            |offset: i8| FACTORS[(i16::from(index) + i16::from(offset)).clamp(0, 127) as usize];
        let ac = i32::from(at(y2_ac)[1]) * 155 / 100;
        Self {
            index,
            luma: [at(y_dc)[0], at(0)[1]],
            second_order: [2 * at(y2_dc)[0], ac.max(8) as i16],
            chroma: [at(uv_dc)[0].min(132), at(uv_ac)[1]],
        }
    }

    pub(super) fn scale(self, levels: &[i16; 16], block: usize) -> [i16; 16] {
        let pair = match block {
            0..16 => self.luma,
            16..24 => self.chroma,
            _ => self.second_order,
        };
        std::array::from_fn(|i| levels[i].wrapping_mul(pair[usize::from(i > 0)]))
    }
}

// The first pass is vertical. Transpose each result so a second column
// pass returns the samples in raster order.
fn inverse(input: [i16; 16], kernel: impl Fn([i32; 4]) -> [i32; 4], bias: i32) -> [i16; 16] {
    let mut data = input;
    for pass in 0..2 {
        let mut out = [0; 16];
        for x in 0..4 {
            let column = std::array::from_fn(|y| i32::from(data[y * 4 + x]));
            for (y, value) in kernel(column).into_iter().enumerate() {
                out[x * 4 + y] = if pass == 0 {
                    value
                } else {
                    (value + bias) >> 3
                } as i16;
            }
        }
        data = out;
    }
    data
}

pub(super) fn walsh(dc: [i16; 16]) -> [i16; 16] {
    inverse(
        dc,
        |[a, b, c, d]| [a + b + c + d, a + b - c - d, a - b - c + d, a - b + c - d],
        3,
    )
}

pub(super) fn cosine(input: [i16; 16]) -> [i16; 16] {
    if input[1..].iter().all(|&v| v == 0) {
        return [((i32::from(input[0]) + 4) >> 3) as i16; 16];
    }
    inverse(
        input,
        |[a, b, c, d]| {
            // Keep the two products separate so negative terms round down
            // before subtraction. The cosine factor is 1 + 20091/65536.
            let cos = |x: i32| x + ((x * 20_091) >> 16);
            let sin = |x: i32| (x * 35_468) >> 16;
            let u = cos(b) + sin(d);
            let v = sin(b) - cos(d);
            [a + c + u, a - c + v, a - c - v, a + c - u]
        },
        4,
    )
}
