//! Intra prediction modes, reference substitution and filtering (§8.4).

use super::{
    Cabac, Frame, Mode, Rect, Result, Syntax,
    trace::{Decision, Inputs, Prediction},
};
use crate::params::HevcChromaFormatIdc::{Chroma422, Chroma444};

#[derive(Clone, Copy)]
pub(super) struct ChromaModes {
    // Nonzero only for four independent 4:4:4 prediction units in a CU.
    partition: usize,
    modes: [u8; 4],
    pub all_derived: bool,
}

impl ChromaModes {
    pub fn at(self, rect: Rect) -> u8 {
        let col = usize::from(rect.x & self.partition != 0);
        let row = usize::from(rect.y & self.partition != 0);
        self.modes[row * 2 + col]
    }
}

fn chroma_mode(c: &mut Cabac<'_>, luma: u8, is_422: bool) -> Result<u8> {
    // Table 8-2 substitutes mode 34 for a duplicate explicit mode.
    let mode = if c.intra_chroma_pred_mode(0)? {
        let index = c.bins(Syntax::F.intra_chroma_pred_mode_suffix, 2)? as usize;
        let direction = [0, 26, 10, 1][index];
        if direction == luma { 34 } else { direction }
    } else {
        luma
    };
    // Table 8-3 adjusts the direction on a non-square sample grid.
    const DIRECTIONS_422: [u8; 35] = [
        0, 1, 2, 2, 2, 2, 3, 5, 7, 8, 10, 12, 13, 15, 17, 18, 19, 20, 21, 22, 23, 23, 24, 24, 25,
        25, 26, 27, 27, 28, 28, 29, 29, 30, 31,
    ];
    Ok(if is_422 {
        DIRECTIONS_422[usize::from(mode)]
    } else {
        mode
    })
}

fn most_probable(a: u8, b: u8) -> [u8; 3] {
    if a == b {
        if a < 2 {
            [0, 1, 26]
        } else {
            [a, 2 + (a + 29) % 32, 2 + (a - 1) % 32]
        }
    } else {
        [
            a,
            b,
            if a != 0 && b != 0 {
                0
            } else if a != 1 && b != 1 {
                1
            } else {
                26
            },
        ]
    }
}

impl Frame<'_, '_> {
    pub(super) fn intra_modes(
        &mut self,
        c: &mut Cabac<'_>,
        cu: Rect,
        split: bool,
    ) -> Result<Option<ChromaModes>> {
        let n = if split { cu.width / 2 } else { cu.width };
        let mut flags = [false; 4];
        let flags = &mut flags[..if split { 4 } else { 1 }];
        for flag in flags.iter_mut() {
            *flag = c.prev_intra_luma_pred_flag(0)?;
        }
        let f = Syntax::F;
        let mut modes = [0; 4];
        for (index, &flag) in flags.iter().enumerate() {
            let x = cu.x + (index & 1) * n;
            let y = cu.y + (index >> 1) * n;
            let area = Rect::square(x, y, n);
            let mode_at = |x: isize, y: isize| match self.available(x, y).map(|cell| cell.mode) {
                Some(Mode::Intra(m)) => m,
                _ => 1,
            };
            let left = mode_at(x as isize - 1, y as isize);
            let top = if y.is_multiple_of(1 << self.sps.ctb_log2) {
                1
            } else {
                mode_at(x as isize, y as isize - 1)
            };
            let mpm = most_probable(left, top);
            let (mode, selected) = c.group(f.prediction_unit, index, |c| {
                if flag {
                    let m = c.unary(f.mpm_idx, 2)?;
                    Ok((mpm[m], Some(m)))
                } else {
                    let mut mode = c.bins(f.rem_intra_luma_pred_mode, 5)? as u8;
                    let mut sorted = mpm;
                    sorted.sort_unstable();
                    for candidate in sorted {
                        if mode >= candidate {
                            mode += 1;
                        }
                    }
                    Ok((mode, None))
                }
            })?;
            modes[index] = mode;
            self.map.prediction(area, Mode::Intra(mode), [None; 2]);
            if let Some(w) = &mut self.watch
                && area.contains(w.point)
            {
                w.observer.prediction(Prediction {
                    rect: area,
                    partition: if split { "N×N" } else { "2N×2N" },
                    index,
                    decision: Decision::Intra {
                        mode,
                        most_probable: mpm,
                        selected,
                    },
                    motion: [None; 2],
                    weights: None,
                    temporal: Vec::new(),
                });
            }
        }
        if !self.image.has_chroma() {
            return Ok(None);
        }
        let format = self.image.chroma_format;
        let luma = modes;
        let partition = if split && format == Chroma444 {
            for (index, mode) in modes.iter_mut().enumerate() {
                *mode = c.group(f.intra_chroma, index, |c| chroma_mode(c, *mode, false))?;
            }
            n
        } else {
            modes[0] = chroma_mode(c, modes[0], format == Chroma422)?;
            0
        };
        // In 4:4:4 an explicit mode cannot match the luma mode (Table
        // 8-2). ACT eligibility depends on all the PUs of the CU.
        Ok(Some(ChromaModes {
            partition,
            modes,
            all_derived: modes == luma,
        }))
    }

    pub(super) fn intra_predict(&mut self, rect: Rect, plane: usize, mode: u8, bypass: bool) {
        let n = rect.width;
        let luma = plane == 0;
        let grid = self.image.grid(plane);
        let stride = self.image.stride(plane);
        let x = rect.x as isize;
        let y = rect.y as isize;
        let sample = |sx: isize, sy: isize| {
            let cell = self.available(sx << grid.x, sy << grid.y)?;
            (cell.ready & (1 << plane) != 0
                && (!self.pps.constrained_intra_pred_flag || cell.mode.intra()))
            .then(|| self.image.planes[plane][sy as usize * stride + sx as usize])
        };
        let mut top = [None; 64];
        let mut left = [None; 64];
        let corner = sample(x - 1, y - 1);
        for i in 0..2 * n {
            top[i] = sample(x + i as isize, y - 1);
            left[i] = sample(x - 1, y + i as isize);
        }
        if let Some(w) = &mut self.watch
            && rect.contains(grid.point(w.point))
        {
            w.observer.inputs(
                plane,
                Inputs::Intra {
                    rect,
                    mode,
                    top: &top[..2 * n],
                    left: &left[..2 * n],
                    corner,
                },
            );
        }
        let mut refs = References::substitute(n, &top, &left, corner, self.image.bit_depth);
        if (luma || self.image.chroma_format == Chroma444)
            && !self.sps.range.intra_smoothing_disabled
            && n > 4
            && mode != 1
        {
            let threshold = match n {
                8 => 7,
                16 => 1,
                _ => 0,
            };
            if mode.abs_diff(10).min(mode.abs_diff(26)) > threshold {
                refs.filter(
                    n,
                    self.image.bit_depth,
                    luma && self.sps.strong_intra_smoothing_enabled_flag,
                );
            }
        }
        let max = self.image.max();
        let pixels = &mut self.image.planes[plane][rect.y * stride + rect.x..];
        let boundary = luma && n < 32 && !self.sps.screen.disable_boundary_filter;
        match mode {
            0 => refs.planar(pixels, stride, n),
            1 => refs.dc(pixels, stride, n, boundary),
            _ => refs.angular(
                pixels,
                stride,
                n,
                mode,
                boundary && !(self.sps.range.implicit_rdpcm && bypass),
                max,
            ),
        }
    }
}

// Reference index zero is the corner. Positive indices start at the first
// sample above or to the left of the transform block.
struct References {
    top: [i32; 65],
    left: [i32; 65],
}

impl References {
    fn substitute(
        n: usize,
        top: &[Option<u16>],
        left: &[Option<u16>],
        corner: Option<u16>,
        depth: u8,
    ) -> Self {
        let order = left[..2 * n]
            .iter()
            .rev()
            .copied()
            .chain([corner])
            .chain(top[..2 * n].iter().copied());
        let mut prev = order.clone().flatten().next().unwrap_or(1 << (depth - 1));
        let mut refs = Self {
            top: [0; 65],
            left: [0; 65],
        };
        for (i, v) in order.enumerate() {
            if let Some(next) = v {
                prev = next;
            }
            if i <= 2 * n {
                refs.left[2 * n - i] = i32::from(prev);
            }
            if i >= 2 * n {
                refs.top[i - 2 * n] = i32::from(prev);
            }
        }
        refs
    }

    fn filter(&mut self, n: usize, depth: u8, strong: bool) {
        let smooth = |v: &[i32; 65]| (v[0] + v[2 * n] - 2 * v[n]).abs() < 1 << (depth - 5);
        let linear = strong && n == 32 && smooth(&self.top) && smooth(&self.left);
        let corner = (self.top[1] + self.left[1] + 2 * self.top[0] + 2) >> 2;
        for side in [&mut self.top, &mut self.left] {
            let input = *side;
            if !linear {
                side[0] = corner;
            }
            for i in 1..2 * n {
                side[i] = if linear {
                    ((64 - i as i32) * input[0] + i as i32 * input[64] + 32) >> 6
                } else {
                    (input[i - 1] + 2 * input[i] + input[i + 1] + 2) >> 2
                };
            }
        }
    }

    fn planar(&self, out: &mut [u16], stride: usize, n: usize) {
        for y in 0..n {
            for x in 0..n {
                let horizontal =
                    (n - 1 - x) as i32 * self.left[y + 1] + (x + 1) as i32 * self.top[n + 1];
                let vertical =
                    (n - 1 - y) as i32 * self.top[x + 1] + (y + 1) as i32 * self.left[n + 1];
                out[y * stride + x] =
                    ((horizontal + vertical + n as i32) >> (n.ilog2() + 1)) as u16;
            }
        }
    }

    fn dc(&self, out: &mut [u16], stride: usize, n: usize, boundary: bool) {
        let sum: i32 = self.top[1..=n].iter().chain(&self.left[1..=n]).sum();
        let dc = (sum + n as i32) >> (n.ilog2() + 1);
        for y in 0..n {
            out[y * stride..y * stride + n].fill(dc as u16);
        }
        if boundary {
            out[0] = ((self.top[1] + self.left[1] + 2 * dc + 2) >> 2) as u16;
            for i in 1..n {
                out[i] = ((self.top[i + 1] + 3 * dc + 2) >> 2) as u16;
                out[i * stride] = ((self.left[i + 1] + 3 * dc + 2) >> 2) as u16;
            }
        }
    }

    fn angular(
        &self,
        out: &mut [u16],
        stride: usize,
        n: usize,
        mode: u8,
        boundary: bool,
        max: i32,
    ) {
        let vertical = mode >= 18;
        let (main, side, direction) = if vertical {
            (&self.top, &self.left, i32::from(mode) - 26)
        } else {
            (&self.left, &self.top, 10 - i32::from(mode))
        };
        let d = direction.unsigned_abs() as usize;
        let slope = direction.signum() * [0, 2, 5, 9, 13, 17, 21, 26, 32][d];
        let inverse = [0, 4096, 1638, 910, 630, 482, 390, 315, 256][d];
        let reference = |i: i32| {
            if i >= 0 {
                main[i as usize]
            } else {
                side[((-i * inverse + 128) >> 8) as usize]
            }
        };
        for v in 0..n {
            let projected = (v as i32 + 1) * slope;
            let frac = projected & 31;
            for u in 0..n {
                let i = u as i32 + 1 + (projected >> 5);
                let a = reference(i);
                let pred = if frac != 0 {
                    ((32 - frac) * a + frac * reference(i + 1) + 16) >> 5
                } else if boundary && slope == 0 && u == 0 {
                    (a + ((side[v + 1] - side[0]) >> 1)).clamp(0, max)
                } else {
                    a
                };
                let pos = if vertical {
                    v * stride + u
                } else {
                    u * stride + v
                };
                out[pos] = pred as u16;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn candidates_wrap_and_fill_without_duplicates() {
        assert_eq!(most_probable(0, 0), [0, 1, 26]);
        assert_eq!(most_probable(2, 2), [2, 33, 3]);
        assert_eq!(most_probable(34, 34), [34, 33, 3]);
        assert_eq!(most_probable(10, 26), [10, 26, 0]);
    }

    #[test]
    fn missing_references_follow_bottom_left_to_top_right_order() {
        let mut top = [None; 8];
        top[2] = Some(51);
        let mut left = [None; 8];
        left[4] = Some(5);
        let refs = References::substitute(4, &top, &left, Some(77), 10);
        assert_eq!(refs.left[..9], [77, 5, 5, 5, 5, 5, 5, 5, 5]);
        assert_eq!(refs.top[..9], [77, 77, 77, 51, 51, 51, 51, 51, 51]);
    }
}
