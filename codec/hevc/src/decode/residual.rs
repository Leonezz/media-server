//! Residual syntax (§§7.3.8.11, 7.4.9.11 and 9.3.4.2.3–7).
//! Scanning is hierarchical: both the group grid and its 4×4 contents
//! follow the selected direction. CABAC visits the result in reverse.

use super::{Cabac, DecodeError, Result, Syntax, trace::Scan};

pub(super) const fn coordinate(side: usize, mut index: usize, scan: Scan) -> (usize, usize) {
    match scan {
        Scan::Horizontal => (index % side, index / side),
        Scan::Vertical => (index / side, index % side),
        Scan::Diagonal => {
            let mut sum = 0;
            loop {
                let first = (sum + 1usize).saturating_sub(side);
                let width = 1 + sum - 2 * first;
                if index < width {
                    let x = first + index;
                    return (x, sum - x);
                }
                index -= width;
                sum += 1;
            }
        }
    }
}

const fn order<const SIZE: usize>(n: usize, scan: Scan) -> [u16; SIZE] {
    let mut output = [0; SIZE];
    let mut i = 0;
    while i < SIZE {
        let (gx, gy) = coordinate(n / 4, i / 16, scan);
        let (x, y) = coordinate(4, i % 16, scan);
        output[i] = ((4 * gy + y) * n + 4 * gx + x) as u16;
        i += 1;
    }
    output
}

impl Scan {
    pub(super) fn for_block(n: usize, full_resolution: bool, mode: Option<u8>) -> Self {
        if n == 4 || (n == 8 && full_resolution) {
            match mode {
                Some(6..=14) => Self::Vertical,
                Some(22..=30) => Self::Horizontal,
                _ => Self::Diagonal,
            }
        } else {
            Self::Diagonal
        }
    }

    pub(super) fn to_raster(self, n: usize) -> &'static [u16] {
        use Scan::*;
        match (self, n) {
            (Horizontal, 4) => &const { order::<16>(4, Horizontal) },
            (Vertical, 4) => &const { order::<16>(4, Vertical) },
            (Diagonal, 4) => &const { order::<16>(4, Diagonal) },
            (Horizontal, 8) => &const { order::<64>(8, Horizontal) },
            (Vertical, 8) => &const { order::<64>(8, Vertical) },
            (Diagonal, 8) => &const { order::<64>(8, Diagonal) },
            (Diagonal, 16) => &const { order::<256>(16, Diagonal) },
            (Diagonal, 32) => &const { order::<1024>(32, Diagonal) },
            _ => unreachable!("validated transform size and direction"),
        }
    }
}

pub(super) struct Coding {
    pub scan: Scan,
    pub n: usize,
    pub chroma: bool,
    pub hide_sign: bool,
    pub skip_context: bool,
    pub rice_state: Option<usize>,
    pub align_bypass: bool,
    pub extended_range: Option<u32>,
}

impl Coding {
    fn last(&self, c: &mut Cabac<'_>) -> Result<usize> {
        let log = self.n.ilog2() as usize;
        let (base, shift) = if self.chroma {
            (15, log - 2)
        } else {
            (3 * (log - 2) + ((log - 1) >> 2), (log + 1) >> 2)
        };
        let mut xy = [0usize; 2];
        for (axis, p) in xy.iter_mut().enumerate() {
            while *p < 2 * log - 1 {
                let ctx = base + (*p >> shift);
                let bit = if axis == 0 {
                    c.last_sig_coeff_x_prefix(ctx)?
                } else {
                    c.last_sig_coeff_y_prefix(ctx)?
                };
                if !bit {
                    break;
                }
                *p += 1;
            }
        }
        let f = Syntax::F;
        for (v, field) in xy
            .iter_mut()
            .zip([f.last_sig_coeff_x_suffix, f.last_sig_coeff_y_suffix])
        {
            if *v > 3 {
                let n = (*v >> 1) - 1;
                *v = ((2 + (*v & 1)) << n) + c.bins(field, n as u32)? as usize;
            }
        }
        if self.scan == Scan::Vertical {
            xy.swap(0, 1);
        }
        Ok(xy[1] * self.n + xy[0])
    }

    fn significance_context(&self, raster: usize, neighbors: usize) -> usize {
        if self.skip_context {
            return 42 + usize::from(self.chroma);
        }
        let offset = if self.chroma { 27 } else { 0 };
        if self.n == 4 {
            // Table 9-50. Position 15 is always inferred when significant.
            return offset + [0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8][raster];
        }
        if raster == 0 {
            return offset;
        }
        let (x, y) = (raster % self.n, raster / self.n);
        let (i, j) = (x & 3, y & 3);
        let local = match neighbors {
            0 => usize::from(i + j == 0) + usize::from(i + j < 3),
            1 => 2usize.saturating_sub(j),
            2 => 2usize.saturating_sub(i),
            _ => 2,
        };
        let group = if self.chroma {
            if self.n == 8 { 9 } else { 12 }
        } else {
            let size = if self.n != 8 {
                21
            } else if self.scan == Scan::Diagonal {
                9
            } else {
                15
            };
            size + 3 * usize::from(x >= 4 || y >= 4)
        };
        offset + group + local
    }

    pub fn decode(&self, c: &mut Cabac<'_>, levels: &mut [i32]) -> Result<()> {
        let last = self.last(c)?;
        let order = self.scan.to_raster(self.n);
        let last_pos = order
            .iter()
            .position(|&v| usize::from(v) == last)
            .ok_or(DecodeError::Invalid("last significant coefficient"))?;
        let last_group = last_pos / 16;
        let groups = self.n / 4;
        let mut present = [false; 64];
        let mut previous_greater = false;
        for g in (0..=last_group).rev() {
            let (x, y) = coordinate(groups, g, self.scan);
            let pos = x + y * groups;
            let right = x + 1 < groups && present[pos + 1];
            let below = y + 1 < groups && present[pos + groups];
            let signaled = g != 0 && g != last_group;
            let ctx = 2 * usize::from(self.chroma) + usize::from(right || below);
            if signaled && !c.coded_sub_block_flag(ctx)? {
                continue;
            }
            present[pos] = true;
            let neighbors = usize::from(right) + 2 * usize::from(below);
            let mut positions = [0usize; 16];
            let mut count = 0;
            let end = last_pos.min(g * 16 + 15);
            for index in (g * 16..=end).rev() {
                let infer = index == last_pos || (signaled && index == g * 16 && count == 0);
                if infer
                    || c.sig_coeff_flag(
                        self.significance_context(usize::from(order[index]), neighbors),
                    )?
                {
                    positions[count] = index;
                    count += 1;
                }
            }
            if count > 0 {
                let set = if self.chroma {
                    4
                } else if g == 0 {
                    0
                } else {
                    2
                };
                previous_greater = self.levels(
                    c,
                    &positions[..count],
                    set + usize::from(previous_greater),
                    order,
                    levels,
                )?;
            }
        }
        Ok(())
    }

    fn levels(
        &self,
        c: &mut Cabac<'_>,
        positions: &[usize],
        set: usize,
        order: &[u16],
        levels: &mut [i32],
    ) -> Result<bool> {
        let f = Syntax::F;
        let mut base = [1u32; 16];
        let mut first = None;
        let mut greater_ctx = 1;
        let mut escape = positions.len() > 8;
        for (i, v) in base.iter_mut().take(positions.len().min(8)).enumerate() {
            if c.coeff_abs_level_greater1_flag(set * 4 + greater_ctx)? {
                *v = 2;
                if first.is_none() {
                    first = Some(i);
                } else {
                    escape = true;
                }
                greater_ctx = 0;
            } else if greater_ctx > 0 {
                greater_ctx = (greater_ctx + 1).min(3);
            }
        }
        if let Some(i) = first
            && c.coeff_abs_level_greater2_flag(set)?
        {
            base[i] = 3;
            escape = true;
        }
        if escape && self.align_bypass {
            c.align_bypass()?;
        }
        let count = positions.len();
        let hidden = self.hide_sign && positions[0] - positions[count - 1] > 3;
        let signs = count - usize::from(hidden);
        let sign_bits = c.bins(f.coeff_sign_flag, signs as u32)?;
        let mut odd = false;
        let mut rice = self
            .rice_state
            .map_or(0, |s| u32::from(c.models.rice[s]) / 4);
        let mut first_escape = true;
        for (i, &position) in positions.iter().enumerate() {
            let mut magnitude = base[i];
            let threshold = if i >= 8 {
                1
            } else if Some(i) == first {
                3
            } else {
                2
            };
            if magnitude == threshold {
                let extra = self.remainder(c, rice)?;
                magnitude += extra;
                if first_escape && let Some(s) = self.rice_state {
                    let state = &mut c.models.rice[s];
                    if extra >= 3 << rice {
                        *state += 1;
                    } else if 2 * extra < 1 << rice {
                        *state = state.saturating_sub(1);
                    }
                }
                first_escape = false;
                if magnitude > 3 << rice {
                    rice += 1;
                    if self.rice_state.is_none() {
                        rice = rice.min(4);
                    }
                }
            }
            odd ^= magnitude & 1 != 0;
            let negative = if i == signs {
                odd
            } else {
                sign_bits & (1 << (signs - 1 - i)) != 0
            };
            let value = magnitude as i32;
            levels[usize::from(order[position])] = if negative { -value } else { value };
        }
        Ok(first.is_some())
    }

    fn remainder(&self, c: &mut Cabac<'_>, rice: u32) -> Result<u32> {
        // A 16-bit extended-precision coefficient can have magnitude
        // 2^22 and thus exceed 3 << 20 in (9-25), but never 3 << 21.
        if rice > 21 {
            return Err(DecodeError::Invalid("coefficient Rice parameter"));
        }
        let field = Syntax::F.coeff_abs_level_remaining;
        let prefix = c.unary(field, 4)? as u32;
        if prefix < 4 {
            return Ok((prefix << rice) + c.bins(field, rice)?);
        }
        let suffix = if let Some(range) = self.extended_range {
            let limit = 28 - range;
            let extension = c.unary(field, limit as usize)? as u32;
            let bits = if extension == limit {
                range
            } else {
                extension + rice + 1
            };
            if extension + rice + 1 > 29 {
                return Err(DecodeError::Invalid("extended coefficient prefix"));
            }
            (((1 << extension) - 1) << (rice + 1)) + c.bins(field, bits)?
        } else {
            c.exp_golomb(field, rice + 1)?
        };
        Ok((4 << rice) + suffix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scan_order_visits_every_coefficient_once_in_groups_of_sixteen() {
        for size in [4, 8, 16, 32] {
            for mode in [0, 10, 26] {
                let scan = Scan::for_block(size, true, Some(mode));
                let mut order = scan.to_raster(size).to_vec();
                for g in order.as_chunks::<16>().0 {
                    let local = |v: u16| (usize::from(v) / size / 4, usize::from(v) % size / 4);
                    assert!(g.iter().all(|&v| local(v) == local(g[0])));
                }
                order.sort_unstable();
                assert!(order.into_iter().eq(0..(size * size) as u16));
            }
        }
        assert_eq!(&Scan::Diagonal.to_raster(4)[..6], &[0, 4, 1, 8, 5, 2]);
    }
}
