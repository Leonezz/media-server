//! SBR time grids (Table 4.69) expressed in analysis QMF time slots.

use wire_codec::{BitCursor, WireSchema};

use super::{DecodeError, Input};

/// ISO/IEC 14496-3 §4.6.19.3.2. The LD grid uses one bit to distinguish
/// fixed borders from a transmitted transient position. Each step is
/// exactly one analysis slot, including the 15th slot of a 480 sample frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.6.19.3.2", semantics = "4.6.19.3.2")]
#[wire_transient(bs_frame_class, doc = "Presence of a low-delay transient position.")]
pub struct LowDelayGrid {
    /// Index of the transient in the interval of this frame.
    #[wire(unit = "slots")]
    bs_transient_position: Option<u8>,
    /// Per-frame override in a single fixed envelope.
    bs_amp_res: Option<bool>,
}

impl LowDelayGrid {
    /// The attack slot, absent for a fixed grid.
    pub fn transient_position(self) -> Option<u8> {
        self.bs_transient_position
    }

    /// The 3 dB (true) or 1.5 dB (false) override for one fixed envelope.
    /// Multi-envelope grids use the header's resolution.
    pub fn amplitude_override(self) -> Option<bool> {
        self.bs_amp_res
    }
}

/// SBR time-frequency envelope grid (sbr_grid()) expressed in analysis QMF time slots.
#[derive(Clone, Debug, WireSchema)]
#[wire(
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2.8",
    semantics = "4.5.2.8"
)]
#[wire_transient(
    bs_frame_class,
    note = "0=FIXFIX, 1=FIXVAR, 2=VARFIX, 3=VARVAR.",
    doc = "2-bit SBR frame class selecting fixed or variable leading/trailing envelope borders."
)]
#[wire_transient(
    bs_num_env,
    constraint = "4.6.18.3",
    note = "In FIXFIX frames, envelope count is 2^bs_num_env; value 3 is invalid (max 4 envelopes).",
    doc = "2-bit log2 envelope count for FIXFIX frames."
)]
#[wire_transient(
    bs_var_bord_0,
    unit = "slots",
    doc = "2-bit leading variable border offset in 2-QMF-slot units (VARFIX and VARVAR frames)."
)]
#[wire_transient(
    bs_var_bord_1,
    unit = "slots",
    doc = "2-bit trailing variable border offset beyond the nominal frame length in 2-QMF-slot units (FIXVAR and VARVAR frames)."
)]
#[wire_transient(
    bs_num_rel_0,
    doc = "2-bit count of relative envelope borders anchored to the leading border (VARFIX and VARVAR frames)."
)]
#[wire_transient(
    bs_num_rel_1,
    constraint = "4.6.18.3",
    note = "Total envelopes (1 + bs_num_rel_0 + bs_num_rel_1) must not exceed 5.",
    doc = "2-bit count of relative envelope borders anchored to the trailing border (FIXVAR and VARVAR frames)."
)]
#[wire_scope(relative, doc = "One relative envelope border step.")]
#[wire_transient(
    bs_rel_bord_0,
    unit = "slots",
    doc = "2-bit forward step of 2 * (value + 1) QMF time slots (4 * (value + 1) half-slots) from the preceding leading border."
)]
#[wire_transient(
    bs_rel_bord_1,
    unit = "slots",
    doc = "2-bit backward step of 2 * (value + 1) QMF time slots (4 * (value + 1) half-slots) from the following trailing border."
)]
#[wire_transient(
    bs_pointer,
    clause = "4.6.18.3",
    doc = "ceil(log2(num_env + 1))-bit transient/attack envelope pointer determining the noise-floor split and interpolation border."
)]
#[wire_scope(
    resolution,
    doc = "One envelope's frequency resolution flag in non-FIXFIX frames."
)]
#[wire_transient(
    bs_freq_res,
    doc = "1-bit envelope frequency resolution: 0 for low-resolution table, 1 for high-resolution table."
)]
pub(super) struct Grid {
    #[wire(skip)]
    pub ld: Option<LowDelayGrid>,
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
    fn low_delay_transient(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        slots: usize,
        coarse: bool,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let field = LowDelayGrid::F.bs_transient_position;
        let index = r.read(b, field, 4)?;
        let position = usize::from(index);
        if position >= slots {
            return Err(r.invalid(b, field, r.pos - 4, index));
        }
        // Keep four slots from the attack. Merge a one-slot remainder
        // into the adjacent envelope at either edge of the frame.
        let mut borders = vec![0];
        if position >= 2 {
            borders.push(position);
        }
        let attack = borders.len() - 1;
        if position + 4 <= slots - 2 {
            borders.push(position + 4);
        }
        borders.push(slots);
        let mut high = Vec::with_capacity(borders.len() - 1);
        for i in 0..borders.len() - 1 {
            high.push(b.scope_indexed(f.resolution, i as u32, |b| r.flag(b, f.bs_freq_res))?);
        }
        Ok(Self {
            ld: Some(LowDelayGrid {
                bs_transient_position: Some(index),
                bs_amp_res: None,
            }),
            borders,
            high,
            coarse,
            attack: Some(attack),
            middle: 1,
        })
    }

    pub fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        coarse: bool,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let ld = r.config.low_delay().is_some();
        let step = if ld { 1 } else { 2 };
        let slots = r.config.samples_per_frame() / (32 * step);
        let class = if ld {
            if r.flag(b, LowDelayGrid::F.bs_frame_class)? {
                return Self::low_delay_transient(b, r, slots, coarse);
            }
            0
        } else {
            r.read(b, f.bs_frame_class, 2)?
        };
        if class == 0 {
            let exponent = r.read(b, f.bs_num_env, 2)?;
            if exponent == 3 {
                return Err(r.invalid(b, f.bs_num_env, r.pos - 2, exponent));
            }
            let count = 1 << exponent;
            let bs_amp_res = (ld && count == 1)
                .then(|| r.flag(b, LowDelayGrid::F.bs_amp_res))
                .transpose()?;
            let width = (slots + count / 2) / count;
            let mut borders: Vec<_> = (0..count).map(|i| step * i * width).collect();
            borders.push(step * slots);
            return Ok(Self {
                ld: ld.then_some(LowDelayGrid {
                    bs_transient_position: None,
                    bs_amp_res,
                }),
                borders,
                high: vec![r.flag(b, f.bs_freq_res)?; count],
                coarse: bs_amp_res.unwrap_or(coarse && count != 1),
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
            ld: None,
            borders,
            high,
            coarse,
            attack,
            middle,
        })
    }
}
