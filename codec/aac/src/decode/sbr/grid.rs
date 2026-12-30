//! SBR time grids (Table 4.69) expressed in analysis QMF time slots.

use crate::sbr::{EnvelopeGrid, GridFormat, MAX_AAC_FIXED, SbrInput, fixed_borders};
use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{DecodeError, EnvelopeSource, Input, InterTesMode, pvc, qmf::Bank};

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

#[derive(Clone, Copy, Debug)]
pub(super) struct BandEnvelope {
    high: bool,
    inter_tes: Option<InterTesMode>,
}

#[derive(Clone, Debug)]
pub(super) enum EnvelopeCoding {
    Bands(Vec<BandEnvelope>),
    Pvc(pvc::Plan),
}

#[derive(Clone, Debug)]
pub(super) struct Grid {
    pub ld: Option<LowDelayGrid>,
    pub borders: Vec<usize>,
    pub coding: EnvelopeCoding,
    pub coarse: bool,
    pub attack: Option<usize>,
    /// First envelope that uses the second noise floor.
    pub middle: usize,
}

impl Grid {
    pub(super) fn count(&self) -> usize {
        self.borders.len() - 1
    }

    /// Transposition follows t_E. The envelope borders are t_EPVC in
    /// predictive mode, where adjustment stops at the nominal frame end.
    pub(super) fn generation(&self) -> std::ops::Range<usize> {
        match &self.coding {
            EnvelopeCoding::Bands(_) => self.borders[0]..self.borders[self.count()],
            EnvelopeCoding::Pvc(plan) => plan.generation.clone(),
        }
    }

    pub(super) fn pvc(&self) -> Option<&pvc::Plan> {
        match &self.coding {
            EnvelopeCoding::Pvc(plan) => Some(plan),
            EnvelopeCoding::Bands(_) => None,
        }
    }

    pub(super) fn source(&self, i: usize) -> EnvelopeSource {
        match &self.coding {
            EnvelopeCoding::Bands(bands) => EnvelopeSource::Bands {
                high_resolution: bands[i].high,
                inter_tes: bands[i].inter_tes,
            },
            EnvelopeCoding::Pvc(plan) => plan.source(i),
        }
    }

    /// PVC uses the low scale-factor grid for frequency averaging and
    /// tone mapping even though its target energies are per QMF bin.
    pub(super) fn high(&self, i: usize) -> bool {
        matches!(&self.coding, EnvelopeCoding::Bands(bands) if bands[i].high)
    }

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
        let mut bands = Vec::with_capacity(borders.len() - 1);
        for i in 0..borders.len() - 1 {
            bands.push(BandEnvelope {
                high: b.scope_indexed(f.resolution, i as u32, |b| r.flag(b, f.bs_freq_res))?,
                inter_tes: None,
            });
        }
        Ok(Self {
            ld: Some(LowDelayGrid {
                bs_transient_position: Some(index),
                bs_amp_res: None,
            }),
            borders,
            coding: EnvelopeCoding::Bands(bands),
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
        Ok(Self::from_envelope(&raw, coarse, Bank::Standard, |_| None))
    }

    /// Convert the transmitted envelope grid to analysis QMF rows once.
    pub(super) fn from_envelope(
        raw: &EnvelopeGrid,
        coarse: bool,
        bank: Bank,
        shaping: impl Fn(usize) -> Option<InterTesMode>,
    ) -> Self {
        let mut borders = raw.borders();
        for point in &mut borders {
            *point *= bank.envelope_rate();
        }
        Self {
            ld: None,
            borders,
            coarse: raw.coarse_amplitude(coarse),
            coding: EnvelopeCoding::Bands(
                raw.high_resolution()
                    .iter()
                    .enumerate()
                    .map(|(i, &high)| BandEnvelope {
                        high,
                        inter_tes: shaping(i),
                    })
                    .collect(),
            ),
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
            coding: EnvelopeCoding::Bands(vec![
                BandEnvelope {
                    high: r.flag(b, f.bs_freq_res)?,
                    inter_tes: None
                };
                count
            ]),
            coarse: bs_amp_res.unwrap_or(coarse),
            attack: None,
            middle: count.div_ceil(2),
        })
    }
}
