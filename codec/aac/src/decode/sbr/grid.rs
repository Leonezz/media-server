//! SBR time grids (Table 4.69) expressed in analysis QMF time slots.

use crate::sbr::{EnvelopeGrid, GridFormat, MAX_AAC_FIXED, SbrInput, fixed_borders};
use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{DecodeError, Input, qmf::Bank};

/// The LD grid distinguishes fixed borders from an explicit transient
/// position. Each step is one analysis slot, including the last of the
/// 15 slots in a 480-sample frame.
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

// Bridge the local FIL limit and evidence position into the shared
// syntax. Reads still go through Input, including every resolution flag.
impl SbrInput for Input<'_> {
    type Error = DecodeError;

    fn number(
        &mut self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: u32,
    ) -> Result<u8, Self::Error> {
        self.read(b, field, width)
    }
    fn flag(&mut self, b: &mut impl BitCursor, field: FieldSpec) -> Result<bool, Self::Error> {
        Input::flag(self, b, field)
    }
    fn invalid(
        &self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: u32,
        value: u8,
        _reason: &'static str,
    ) -> Self::Error {
        Input::invalid(self, b, field, self.pos - width as usize, value)
    }
}

#[derive(Clone, Debug)]
pub(super) struct Grid {
    pub ld: Option<LowDelayGrid>,
    pub borders: Vec<usize>,
    pub high: Vec<bool>,
    pub coarse: bool,
    pub attack: Option<usize>,
    /// First envelope that uses the second noise floor.
    pub middle: usize,
}

impl Grid {
    fn low_delay_transient(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        slots: usize,
        coarse: bool,
    ) -> Result<Self, DecodeError> {
        let f = &EnvelopeGrid::F;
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
        let slots = r.config.samples_per_frame() / 32;
        if r.config.low_delay().is_some() {
            return Self::read_low_delay(b, r, slots, coarse);
        }
        let raw = EnvelopeGrid::read(
            b,
            r,
            GridFormat::Aac {
                slots: (slots / 2) as u8,
            },
        )?;
        Ok(Self::from_envelope(&raw, coarse, Bank::Standard))
    }

    /// Convert the transmitted envelope grid to analysis QMF rows once.
    pub(super) fn from_envelope(raw: &EnvelopeGrid, coarse: bool, bank: Bank) -> Self {
        let mut borders = raw.borders();
        for point in &mut borders {
            *point *= bank.envelope_rate();
        }
        Self {
            ld: None,
            borders,
            coarse: raw.coarse_amplitude(coarse),
            high: raw.high_resolution().to_vec(),
            attack: raw.attack(),
            middle: raw.middle(),
        }
    }

    fn read_low_delay(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        slots: usize,
        coarse: bool,
    ) -> Result<Self, DecodeError> {
        if r.flag(b, LowDelayGrid::F.bs_frame_class)? {
            return Self::low_delay_transient(b, r, slots, coarse);
        }
        let f = &EnvelopeGrid::F;
        let exponent = EnvelopeGrid::read_fixed_exponent(b, r, MAX_AAC_FIXED)?;
        let count = 1 << exponent;
        let bs_amp_res = (count == 1)
            .then(|| r.flag(b, LowDelayGrid::F.bs_amp_res))
            .transpose()?;
        Ok(Self {
            ld: Some(LowDelayGrid {
                bs_transient_position: None,
                bs_amp_res,
            }),
            borders: fixed_borders(slots, count),
            high: vec![r.flag(b, f.bs_freq_res)?; count],
            coarse: bs_amp_res.unwrap_or(coarse),
            attack: None,
            middle: count.div_ceil(2),
        })
    }
}
