//! Envelope grids. The syntax is common to MPEG-4 SBR and USAC eSBR,
//! with different FIXFIX limits. Low-delay transients remain ELD-specific.
use super::SbrInput;
use crate::errors::AACCodecError;
use wire_codec::{BitCursor, InspectLabel, WireSchema};

const MAX_RELATIVE: usize = 3;
const MAX_VARIABLE: usize = 5;
#[cfg(feature = "decode")]
pub(crate) const MAX_AAC_FIXED: usize = 4;
pub(super) const MAX_FIXED: usize = 8;
pub(crate) const USAC_SLOTS: u8 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.sbr.bs_frame_class", spec = media_standards::ISO_14496_3_2019, clause = "4.5.2.8")]
#[repr(u8)]
pub enum FrameClass {
    #[inspect(label = "FIXFIX")]
    FixFix = 0,
    #[inspect(label = "FIXVAR")]
    FixVar = 1,
    #[inspect(label = "VARFIX")]
    VarFix = 2,
    #[inspect(label = "VARVAR")]
    VarVar = 3,
}

impl TryFrom<u8> for FrameClass {
    type Error = AACCodecError;
    fn try_from(raw: u8) -> Result<Self, Self::Error> {
        match raw {
            0 => Ok(Self::FixFix),
            1 => Ok(Self::FixVar),
            2 => Ok(Self::VarFix),
            3 => Ok(Self::VarVar),
            _ => Err(AACCodecError::InvalidSyntax("invalid SBR frame class")),
        }
    }
}
impl From<FrameClass> for u8 {
    fn from(value: FrameClass) -> Self {
        value as u8
    }
}

#[derive(Clone, Copy)]
pub(crate) enum GridFormat {
    #[cfg(feature = "decode")]
    Aac { slots: u8 },
    Usac {
        /// Trailing offset of a preceding grid when continuity is known.
        previous_end: Option<u8>,
    },
}

impl EnvelopeGrid {
    pub(crate) fn read_fixed_exponent<R: SbrInput>(
        b: &mut impl BitCursor,
        r: &mut R,
        max_envelopes: usize,
    ) -> Result<u8, R::Error> {
        let f = &EnvelopeGrid::F;
        let exponent = r.number(b, f.bs_num_env, 2)?;
        if 1_usize << exponent > max_envelopes {
            return Err(r.invalid(
                b,
                f.bs_num_env,
                2,
                exponent,
                "eight fixed envelopes require USAC",
            ));
        }
        Ok(exponent)
    }
}

/// All offsets use envelope time slots. The QMF analysis step depends on
/// the profile and only the synthesis path converts to QMF coordinates.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(id = "grid", name = "sbr_grid", spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2.8", semantics = "4.5.2.8",
reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 50", role = syntax))]
#[wire_scope(relative, doc = "One relative border in transmission order.")]
#[wire_scope(
    resolution,
    doc = "Frequency resolution indexed by chronological envelope."
)]
pub struct EnvelopeGrid {
    #[wire(skip)]
    slots: u8,
    /// Selection of leading and trailing border syntax.
    #[wire(values = FrameClass)]
    bs_frame_class: FrameClass,
    /// FIXFIX envelope count exponent. USAC allows eight envelopes.
    #[wire(constraint = "4.6.18.3", reference(spec = media_standards::ISO_23003_3_2020, clause = "7.5.1.3", role = constraint))]
    bs_num_env: Option<u8>,
    /// Leading offset from time slot zero.
    #[wire(unit = "slots")]
    bs_var_bord_0: Option<u8>,
    /// Trailing offset from the nominal frame end.
    #[wire(unit = "slots")]
    bs_var_bord_1: Option<u8>,
    /// Number of forward steps from the leading border.
    bs_num_rel_0: Option<u8>,
    /// Number of backward steps from the trailing border.
    bs_num_rel_1: Option<u8>,
    /// Forward codes. Each step is two times (one plus the code).
    bs_rel_bord_0: [u8; MAX_RELATIVE],
    /// Backward codes in transmission order.
    bs_rel_bord_1: [u8; MAX_RELATIVE],
    /// Variable-grid attack pointer.
    bs_pointer: Option<u8>,
    /// High (true) or low (false) resolution in time order.
    bs_freq_res: [bool; MAX_FIXED],
}

impl EnvelopeGrid {
    // A single FIXFIX envelope always uses 1.5 dB resolution in normal SBR.
    pub(crate) fn coarse_amplitude(&self, signalled: bool) -> bool {
        signalled
            && !(self.frame_class() == FrameClass::FixFix && self.high_resolution().len() == 1)
    }

    pub fn frame_class(&self) -> FrameClass {
        self.bs_frame_class
    }
    pub fn fixed_exponent(&self) -> Option<u8> {
        self.bs_num_env
    }
    pub fn pointer(&self) -> Option<u8> {
        self.bs_pointer
    }

    pub fn leading(&self) -> Option<(u8, &[u8])> {
        Some((
            self.bs_var_bord_0?,
            &self.bs_rel_bord_0[..usize::from(self.bs_num_rel_0?)],
        ))
    }

    pub fn trailing(&self) -> Option<(u8, &[u8])> {
        Some((
            self.bs_var_bord_1?,
            &self.bs_rel_bord_1[..usize::from(self.bs_num_rel_1?)],
        ))
    }

    fn count(&self) -> usize {
        match self.bs_num_env {
            Some(power) => 1 << power,
            None => {
                usize::from(self.bs_num_rel_0.unwrap_or(0) + self.bs_num_rel_1.unwrap_or(0)) + 1
            }
        }
    }

    pub fn high_resolution(&self) -> &[bool] {
        &self.bs_freq_res[..self.count()]
    }

    pub fn borders(&self) -> Vec<usize> {
        let count = self.count();
        let slots = usize::from(self.slots);
        if self.bs_frame_class == FrameClass::FixFix {
            return fixed_borders(slots, count);
        }
        let mut borders = vec![0; count + 1];
        borders[count] = slots;
        if let Some((start, steps)) = self.leading() {
            borders[0] = usize::from(start);
            for (i, &code) in steps.iter().enumerate() {
                borders[i + 1] = borders[i] + usize::from(step(code));
            }
        }
        if let Some((end, steps)) = self.trailing() {
            borders[count] += usize::from(end);
            for (i, &code) in steps.iter().enumerate() {
                let j = count - i;
                borders[j - 1] = borders[j] - usize::from(step(code));
            }
        }
        borders
    }

    /// ISO/IEC 14496-3, Tables 4.174 and 4.176. The attack can
    /// lie just beyond the last envelope of a FIXVAR or VARVAR frame.
    pub fn attack(&self) -> Option<usize> {
        match (self.bs_frame_class, usize::from(self.bs_pointer?)) {
            (_, 0) | (FrameClass::VarFix, 1) => None,
            (FrameClass::VarFix, ptr) => Some(ptr - 1),
            (_, ptr) => Some(self.count() + 1 - ptr),
        }
    }

    /// First envelope that uses the second noise floor (Table 4.193), if present.
    pub fn middle(&self) -> usize {
        let count = self.count();
        match (self.bs_frame_class, self.bs_pointer) {
            (_, _) if count == 1 => 1,
            (_, None) => count.div_ceil(2),
            (FrameClass::VarFix, Some(0)) => 1,
            (_, Some(0..=1)) => count - 1,
            (FrameClass::VarFix, Some(ptr)) => usize::from(ptr) - 1,
            (_, Some(ptr)) => count + 1 - usize::from(ptr),
        }
    }
}

pub(crate) fn fixed_borders(slots: usize, count: usize) -> Vec<usize> {
    let width = (slots + count / 2) / count;
    let mut borders: Vec<_> = (0..count).map(|i| i * width).collect();
    borders.push(slots);
    borders
}

fn step(code: u8) -> u8 {
    2 * (code + 1)
}

impl EnvelopeGrid {
    pub(crate) fn read<R: SbrInput>(
        b: &mut impl BitCursor,
        r: &mut R,
        format: GridFormat,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let (slots, max_fixed, previous_end) = match format {
            #[cfg(feature = "decode")]
            GridFormat::Aac { slots } => (slots, MAX_AAC_FIXED, None),
            GridFormat::Usac { previous_end } => (USAC_SLOTS, MAX_FIXED, previous_end),
        };
        let raw = r.number(b, f.bs_frame_class, 2)?;
        let class = FrameClass::try_from(raw)
            .map_err(|_| r.invalid(b, f.bs_frame_class, 2, raw, "invalid SBR frame class"))?;
        // ISO/IEC 14496-26:2010 §7.17.1.2.1.3. A fixed leading
        // border already commits to offset zero at the class field.
        if matches!(class, FrameClass::FixFix | FrameClass::FixVar)
            && previous_end.is_some_and(|end| end != 0)
        {
            return Err(r.invalid(
                b,
                f.bs_frame_class,
                2,
                raw,
                "fixed SBR start overlaps the preceding frame",
            ));
        }
        let mut grid = Self {
            slots,
            bs_frame_class: class,
            bs_num_env: None,
            bs_var_bord_0: None,
            bs_var_bord_1: None,
            bs_num_rel_0: None,
            bs_num_rel_1: None,
            bs_rel_bord_0: [0; MAX_RELATIVE],
            bs_rel_bord_1: [0; MAX_RELATIVE],
            bs_pointer: None,
            bs_freq_res: [false; MAX_FIXED],
        };
        if class == FrameClass::FixFix {
            let exponent = Self::read_fixed_exponent(b, r, max_fixed)?;
            grid.bs_num_env = Some(exponent);
            grid.bs_freq_res[..1 << exponent].fill(r.flag(b, f.bs_freq_res)?);
        } else {
            grid.read_variable(b, r, previous_end)?;
        }
        Ok(grid)
    }

    fn read_variable<R: SbrInput>(
        &mut self,
        b: &mut impl BitCursor,
        r: &mut R,
        previous_end: Option<u8>,
    ) -> Result<(), R::Error> {
        let f = &Self::F;
        let lead = matches!(self.bs_frame_class, FrameClass::VarFix | FrameClass::VarVar);
        let trail = matches!(self.bs_frame_class, FrameClass::FixVar | FrameClass::VarVar);
        if lead {
            let offset = r.number(b, f.bs_var_bord_0, 2)?;
            if previous_end.is_some_and(|end| offset != end) {
                return Err(r.invalid(
                    b,
                    f.bs_var_bord_0,
                    2,
                    offset,
                    "SBR start does not match the preceding frame",
                ));
            }
            self.bs_var_bord_0 = Some(offset);
        }
        self.bs_var_bord_1 = trail.then(|| r.number(b, f.bs_var_bord_1, 2)).transpose()?;
        self.bs_num_rel_0 = lead.then(|| r.number(b, f.bs_num_rel_0, 2)).transpose()?;
        self.bs_num_rel_1 = trail.then(|| r.number(b, f.bs_num_rel_1, 2)).transpose()?;
        let count = self.count();
        if count > MAX_VARIABLE {
            return Err(r.invalid(
                b,
                f.bs_num_rel_1,
                2,
                self.bs_num_rel_1.unwrap_or(0),
                "too many SBR variable envelopes",
            ));
        }
        // Validate each step before advancing. A crossing is attributed
        // to the first contradictory step, not a later resolution bit.
        let mut left = self.bs_var_bord_0.unwrap_or(0);
        let mut right = self.slots + self.bs_var_bord_1.unwrap_or(0);
        let before = usize::from(self.bs_num_rel_0.unwrap_or(0));
        for i in 0..count - 1 {
            b.scope_indexed(f.relative, i as u32, |b| {
                let field = if i < before {
                    f.bs_rel_bord_0
                } else {
                    f.bs_rel_bord_1
                };
                let code = r.number(b, field, 2)?;
                let distance = step(code);
                if distance >= right - left {
                    return Err(r.invalid(
                        b,
                        field,
                        2,
                        // AAC diagnostics report analysis QMF slots. USAC uses the field span.
                        2 * distance,
                        "overlapping SBR envelope borders",
                    ));
                }
                if i < before {
                    self.bs_rel_bord_0[i] = code;
                    left += distance;
                } else {
                    self.bs_rel_bord_1[i - before] = code;
                    right -= distance;
                }
                Ok(())
            })?;
        }
        let width = count.ilog2() + 1;
        let pointer = r.number(b, f.bs_pointer, width)?;
        if usize::from(pointer) > count {
            return Err(r.invalid(
                b,
                f.bs_pointer,
                width,
                pointer,
                "invalid SBR attack pointer",
            ));
        }
        self.bs_pointer = Some(pointer);
        for i in 0..count {
            let j = if self.bs_frame_class == FrameClass::FixVar {
                count - 1 - i
            } else {
                i
            };
            self.bs_freq_res[j] =
                b.scope_indexed(f.resolution, j as u32, |b| r.flag(b, f.bs_freq_res))?;
        }
        Ok(())
    }
}
