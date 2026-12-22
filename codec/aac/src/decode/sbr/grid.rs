//! SBR time grids (Table 4.69) expressed in analysis QMF time slots.

use wire_codec::{BitCursor, WireSchema};

use super::{DecodeError, Input};

#[derive(Clone, Debug, WireSchema)]
#[wire_transient(bs_frame_class)]
#[wire_transient(bs_num_env)]
#[wire_transient(bs_var_bord_0)]
#[wire_transient(bs_var_bord_1)]
#[wire_transient(bs_num_rel_0)]
#[wire_transient(bs_num_rel_1)]
#[wire_scope(relative)]
#[wire_transient(bs_rel_bord_0)]
#[wire_transient(bs_rel_bord_1)]
#[wire_transient(bs_pointer)]
#[wire_scope(resolution)]
#[wire_transient(bs_freq_res)]
pub(super) struct Grid {
    #[wire(skip)]
    pub borders: Vec<usize>,
    #[wire(skip)]
    pub high: Vec<bool>,
    #[wire(skip)]
    pub coarse: bool,
    #[wire(skip)]
    pub attack: Option<usize>,
    /// First envelope that uses the second noise floor.
    #[wire(skip)]
    pub middle: usize,
}

impl Grid {
    pub fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        coarse: bool,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let slots = r.config.samples_per_frame() / 64;
        let class = r.read(b, f.bs_frame_class, 2)?;
        if class == 0 {
            let exponent = r.read(b, f.bs_num_env, 2)?;
            if exponent == 3 {
                return Err(r.invalid(b, f.bs_num_env, r.pos - 2, exponent));
            }
            let count = 1 << exponent;
            let step = (slots + count / 2) / count;
            let mut borders: Vec<_> = (0..count).map(|i| 2 * i * step).collect();
            borders.push(2 * slots);
            return Ok(Self {
                borders,
                high: vec![r.flag(b, f.bs_freq_res)?; count],
                coarse: coarse && count != 1,
                attack: None,
                middle: count.div_ceil(2),
            });
        }
        let variable = |b: &mut _, r: &mut Input<'_>, flag, field| -> Result<usize, DecodeError> {
            if class & flag == 0 {
                Ok(0)
            } else {
                Ok(r.read(b, field, 2)? as usize)
            }
        };
        let lead = variable(b, r, 2, f.bs_var_bord_0)?;
        let trail = slots + variable(b, r, 1, f.bs_var_bord_1)?;
        let left = variable(b, r, 2, f.bs_num_rel_0)?;
        let right = variable(b, r, 1, f.bs_num_rel_1)?;
        let count = 1 + left + right;
        if count > 5 {
            return Err(r.invalid(b, f.bs_num_rel_1, r.pos - 2, right as i64));
        }
        let mut borders = vec![0; count + 1];
        borders[0] = 2 * lead;
        borders[count] = 2 * trail;
        for i in 0..left + right {
            b.scope_indexed(f.relative, i as u32, |b| {
                if i < left {
                    let step = 4 * (1 + r.read(b, f.bs_rel_bord_0, 2)? as usize);
                    borders[i + 1] = borders[i] + step;
                    if borders[i + 1] >= 2 * trail {
                        return Err(r.invalid(b, f.bs_rel_bord_0, r.pos - 2, step as i64));
                    }
                } else {
                    let step = 4 * (1 + r.read(b, f.bs_rel_bord_1, 2)? as usize);
                    let j = count - (i - left);
                    if borders[j] <= borders[left] + step {
                        return Err(r.invalid(b, f.bs_rel_bord_1, r.pos - 2, step as i64));
                    }
                    borders[j - 1] = borders[j] - step;
                }
                Ok(())
            })?;
        }
        let width = count.ilog2() + 1;
        let ptr = r.read(b, f.bs_pointer, width)? as usize;
        if ptr > count + 1 {
            return Err(r.invalid(b, f.bs_pointer, r.pos - width as usize, ptr as i64));
        }
        // Tables 4.174 and 4.176. The attack can lie just after this frame.
        let attack = match (class, ptr) {
            (_, 0) | (2, 1) => None,
            (2, _) => Some(ptr - 1),
            _ => Some(count + 1 - ptr),
        };
        let middle = match (class, ptr) {
            (_, _) if count == 1 => 1,
            (2, 0) => 1,
            (_, 0..=1) => count - 1,
            _ => attack.expect("nonzero pointer"),
        };
        if middle == 0 || (count > 1 && middle >= count) {
            return Err(r.invalid(b, f.bs_pointer, r.pos - width as usize, ptr as i64));
        }
        let mut high = vec![false; count];
        for i in 0..count {
            let j = if class == 1 { count - 1 - i } else { i };
            high[j] = b.scope_indexed(f.resolution, j as u32, |b| r.flag(b, f.bs_freq_res))?;
        }
        Ok(Self {
            borders,
            high,
            coarse,
            attack,
            middle,
        })
    }
}
