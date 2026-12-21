//! AV1 §7.15. Search for the strongest direction using centered luma,
//! then constrain signed differences in that direction and its neighbors.

use super::{Frame, FrameHeader, Plane, Tile, TileError, check_cancelled};

const DIRECTIONS: [[(i32, i32); 2]; 8] = [
    [(1, -1), (2, -2)],
    [(1, 0), (2, -1)],
    [(1, 0), (2, 0)],
    [(1, 0), (2, 1)],
    [(1, 1), (2, 2)],
    [(0, 1), (1, 2)],
    [(0, 1), (0, 2)],
    [(0, 1), (-1, 2)],
];

/// For each direction, sum the energy of the line means, weighted by
/// their actual lengths. 840 is divisible by every possible length.
fn direction(luma: &Plane, x: usize, y: usize, shift: u8) -> (usize, i32) {
    let mut lines = [[0i32; 15]; 8];
    for row in 0..8 {
        for col in 0..8 {
            let sample = i32::from(luma.at(x + col, y + row) >> shift) - 128;
            let ids = [
                row + col,
                row + col / 2,
                row,
                3 + row - col / 2,
                7 + row - col,
                3 + col - row / 2,
                col,
                col + row / 2,
            ];
            for (axis, index) in lines.iter_mut().zip(ids) {
                axis[index] += sample;
            }
        }
    }
    let mut scores = [0; 8];
    let mut best = 0;
    for (dir, sums) in lines.iter().enumerate() {
        for (index, &sum) in sums.iter().enumerate() {
            if sum == 0 {
                continue;
            }
            let length = match dir {
                0 | 4 => 8 - index.abs_diff(7),
                2 | 6 => 8,
                _ => (12 - 2 * index.abs_diff(5)).min(8),
            };
            scores[dir] += sum * sum * (840 / length as i32);
        }
        if scores[dir] > scores[best] {
            best = dir;
        }
    }
    (best, (scores[best] - scores[(best + 4) & 7]) >> 10)
}

#[derive(Clone, Copy)]
struct Strength {
    value: i32,
    shift: u32,
}

impl Strength {
    fn new(value: i32, damping: u8) -> Self {
        let shift = u32::from(damping).saturating_sub(value.max(1).ilog2());
        Self { value, shift }
    }

    fn constrain(self, difference: i32) -> i32 {
        let mag = difference.abs();
        difference.signum() * (self.value - (mag >> self.shift)).clamp(0, mag)
    }
}

struct Block {
    origin: [usize; 2],
    bounds: [i32; 2],
    extent: [usize; 2],
    dir: usize,
    primary: Strength,
    secondary: Strength,
    parity: usize,
}

impl Block {
    fn filter(&self, src: &Plane, out: &mut Plane) {
        if self.primary.value == 0 && self.secondary.value == 0 {
            return;
        }
        let axes = [
            (self.dir, self.primary, [[4, 2], [3, 3]][self.parity]),
            ((self.dir + 2) & 7, self.secondary, [2, 1]),
            ((self.dir + 6) & 7, self.secondary, [2, 1]),
        ];
        let [x0, y0] = self.origin;
        for y in y0..y0 + self.extent[1] {
            for x in x0..x0 + self.extent[0] {
                let center = i32::from(src.at(x, y));
                let mut low = center;
                let mut high = center;
                let mut sum = 0;
                for (axis, strength, taps) in axes {
                    for ((dx, dy), tap) in DIRECTIONS[axis].into_iter().zip(taps) {
                        for sign in [-1, 1] {
                            let xi = x as i32 + sign * dx;
                            let yi = y as i32 + sign * dy;
                            if !(0..self.bounds[0]).contains(&xi)
                                || !(0..self.bounds[1]).contains(&yi)
                            {
                                continue;
                            }
                            let sample = i32::from(src.at(xi as usize, yi as usize));
                            low = low.min(sample);
                            high = high.max(sample);
                            sum += tap * strength.constrain(sample - center);
                        }
                    }
                }
                let correction = (sum + 8 - i32::from(sum < 0)) >> 4;
                out.set(x, y, (center + correction).clamp(low, high) as u16);
            }
        }
    }
}

pub(super) fn run(
    header: &FrameHeader,
    tiles: &[Tile],
    src: &Frame,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<Frame>, TileError> {
    let cdef = &header.cdef;
    let shift = src.bit_depth - 8;
    let cols = header.mi_cols / 2;
    let rows = header.mi_rows / 2;
    let mut active = vec![false; cols * rows];
    for tile in tiles {
        check_cancelled(cancelled)?;
        for (i, leaf) in tile.blocks.iter().enumerate() {
            if i % 256 == 0 {
                check_cancelled(cancelled)?;
            }
            if leaf.skip {
                continue;
            }
            let x = usize::from(leaf.x);
            let y = usize::from(leaf.y);
            let end = (x + usize::from(leaf.width)).div_ceil(8).min(cols);
            for row in y / 8..(y + usize::from(leaf.height)).div_ceil(8).min(rows) {
                if x / 8 < end {
                    active[row * cols + x / 8..row * cols + end].fill(true);
                }
            }
        }
    }
    let mut output = None;
    for filter in tiles.iter().flat_map(|t| &t.cdef) {
        check_cancelled(cancelled)?;
        let index = usize::from(filter.index);
        if index >= 1 << cdef.bits {
            return Err(TileError::Invalid("CDEF strength index"));
        }
        let yp = i32::from(cdef.y_pri_strength[index]) << shift;
        let ys = i32::from(cdef.y_sec_strength[index]) << shift;
        let uvp = i32::from(cdef.uv_pri_strength[index]) << shift;
        let uvs = i32::from(cdef.uv_sec_strength[index]) << shift;
        if yp | ys | uvp | uvs == 0 {
            continue;
        }
        let col0 = usize::from(filter.x) / 8;
        let row0 = usize::from(filter.y) / 8;
        for row in row0..(row0 + 8).min(rows) {
            for col in col0..(col0 + 8).min(cols) {
                if !active[row * cols + col] {
                    continue;
                }
                let out = output.get_or_insert_with(|| src.clone());
                let (dir, variance) = direction(&src.planes[0], col * 8, row * 8, shift);
                let factor = (variance >> 6).max(1).ilog2().min(12) as i32;
                let adjusted = if variance > 0 {
                    (yp * (4 + factor) + 8) >> 4
                } else {
                    0
                };
                for plane in 0..src.planes.len() {
                    let (sx, sy) = src.color.subsampling(plane);
                    let (width, height) = (8 >> sx, 8 >> sy);
                    let (initial, primary, secondary) = if plane == 0 {
                        (yp, adjusted, ys)
                    } else {
                        (uvp, uvp, uvs)
                    };
                    let damping = cdef.damping + shift - u8::from(plane != 0);
                    // §7.15.1: 4:2:2 halves horizontal distances only,
                    // changing the nearest directional stencil for chroma.
                    let dir = if initial == 0 {
                        0
                    } else if sx != sy {
                        [7, 0, 2, 4, 5, 6, 6, 6][dir]
                    } else {
                        dir
                    };
                    let block = Block {
                        origin: [col * width, row * height],
                        bounds: [(cols * width) as i32, (rows * height) as i32],
                        extent: [width, height],
                        dir,
                        primary: Strength::new(primary, damping),
                        secondary: Strength::new(secondary, damping),
                        parity: ((primary >> shift) & 1) as usize,
                    };
                    block.filter(&src.planes[plane], &mut out.planes[plane]);
                }
            }
        }
    }
    Ok(output)
}
