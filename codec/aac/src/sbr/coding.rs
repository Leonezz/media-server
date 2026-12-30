//! MPEG-4 SBR spectral symbols. The layout, codebooks and transmitted
//! bits are shared. Predictor reconstruction belongs to synthesis.

use super::{SbrInput, books::DELTAS};
use crate::codebook::Book;
use wire_codec::{BitCursor, FieldSpec, SyntaxValue, WireSchema};

/// Scale domain of a reconstructed SBR value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScaleKind {
    Envelope,
    Noise,
}

/// A coupled pair completes the level channel before the balance channel.
/// Otherwise both envelopes precede the noise floors.
pub(crate) fn scale_order(count: usize, coupled: bool) -> impl Iterator<Item = (usize, ScaleKind)> {
    (0..2 * count).map(move |step| {
        let (index, noise) = if coupled {
            (step / 2, step % 2 == 1)
        } else {
            (step % count, step >= count)
        };
        (
            index,
            if noise {
                ScaleKind::Noise
            } else {
                ScaleKind::Envelope
            },
        )
    })
}

/// The absolute scalefactor is present only for frequency differences.
/// The first band of a time-differential row is itself a Huffman delta.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="sbr_scalefactors",spec=media_standards::ISO_14496_3_2019, syntax="4.4.2.8", semantics="4.6.18",
    reference(spec=media_standards::ISO_23003_3_2020,clause="Table 51",role=syntax),
    reference(spec=media_standards::ISO_23003_3_2020,clause="Table 55",role=syntax))]
#[wire_scope(band, doc = "One envelope or noise band.")]
#[wire_computed(delta, doc = "Signed differential before balance scaling.")]
pub struct ScaleFactors {
    /// First unscaled index, with the kind fixed by the channel and row.
    #[wire(skip)]
    pub start: Option<Start>,
    /// Signed Huffman differences, before prediction and balance scaling.
    #[wire(binary)]
    pub bs_codeword: Vec<i16>,
}

/// Absolute starting indices use distinct syntax fields in the four
/// branches of sbr_envelope() and sbr_noise().
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    EnvelopeLevel(EnvelopeLevel),
    EnvelopeBalance(EnvelopeBalance),
    NoiseLevel(NoiseLevel),
    NoiseBalance(NoiseBalance),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_3_2019,syntax="4.4.2.8",semantics="4.6.18",
    reference(spec=media_standards::ISO_23003_3_2020,clause="Table 51",role=syntax))]
pub struct EnvelopeLevel {
    /// Initial envelope level, 6 or 7 bits.
    pub bs_env_start_value_level: u8,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_3_2019,syntax="4.4.2.8",semantics="4.6.18",
    reference(spec=media_standards::ISO_23003_3_2020,clause="Table 51",role=syntax))]
pub struct EnvelopeBalance {
    /// Initial coupled envelope balance, 5 or 6 bits.
    pub bs_env_start_value_balance: u8,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_3_2019,syntax="Table 4.78",semantics="4.6.18",
    reference(spec=media_standards::ISO_23003_3_2020,clause="Table 55",role=syntax))]
pub struct NoiseLevel {
    /// Initial 5-bit noise floor level.
    pub bs_noise_start_value_level: u8,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_3_2019,syntax="Table 4.78",semantics="4.6.18",
    reference(spec=media_standards::ISO_23003_3_2020,clause="Table 55",role=syntax))]
pub struct NoiseBalance {
    /// Initial 5-bit coupled noise floor balance.
    pub bs_noise_start_value_balance: u8,
}

impl Start {
    pub fn value(self) -> u8 {
        match self {
            Self::EnvelopeLevel(x) => x.bs_env_start_value_level,
            Self::EnvelopeBalance(x) => x.bs_env_start_value_balance,
            Self::NoiseLevel(x) => x.bs_noise_start_value_level,
            Self::NoiseBalance(x) => x.bs_noise_start_value_balance,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum BandCoding {
    EnvelopeLevel { coarse: bool },
    EnvelopeBalance { coarse: bool },
    NoiseLevel,
    NoiseBalance,
}

impl BandCoding {
    pub(crate) fn new(kind: ScaleKind, balance: bool, coarse: bool) -> Self {
        match (kind, balance) {
            (ScaleKind::Envelope, false) => Self::EnvelopeLevel { coarse },
            (ScaleKind::Envelope, true) => Self::EnvelopeBalance { coarse },
            (ScaleKind::Noise, false) => Self::NoiseLevel,
            (ScaleKind::Noise, true) => Self::NoiseBalance,
        }
    }

    pub(crate) fn start_field(self) -> FieldSpec {
        match self {
            Self::EnvelopeLevel { .. } => EnvelopeLevel::F.bs_env_start_value_level,
            Self::EnvelopeBalance { .. } => EnvelopeBalance::F.bs_env_start_value_balance,
            Self::NoiseLevel => NoiseLevel::F.bs_noise_start_value_level,
            Self::NoiseBalance => NoiseBalance::F.bs_noise_start_value_balance,
        }
    }

    pub(crate) fn read_start<R: SbrInput>(
        self,
        b: &mut impl BitCursor,
        r: &mut R,
    ) -> Result<Start, R::Error> {
        let field = self.start_field();
        Ok(match self {
            Self::EnvelopeLevel { coarse } => Start::EnvelopeLevel(EnvelopeLevel {
                bs_env_start_value_level: r.number(b, field, 7 - u32::from(coarse))?,
            }),
            Self::EnvelopeBalance { coarse } => Start::EnvelopeBalance(EnvelopeBalance {
                bs_env_start_value_balance: r.number(b, field, 6 - u32::from(coarse))?,
            }),
            Self::NoiseLevel => Start::NoiseLevel(NoiseLevel {
                bs_noise_start_value_level: r.number(b, field, 5)?,
            }),
            Self::NoiseBalance => Start::NoiseBalance(NoiseBalance {
                bs_noise_start_value_balance: r.number(b, field, 5)?,
            }),
        })
    }

    // ISO/IEC 14496-3 Annex 4.A.6, in table order. Noise uses the
    // corresponding 3 dB envelope code in the frequency direction.
    pub(crate) fn book(self, time: bool) -> &'static Book {
        let index = match self {
            Self::EnvelopeLevel { coarse } => 4 * usize::from(coarse) + usize::from(!time),
            Self::EnvelopeBalance { coarse } => 4 * usize::from(coarse) + 2 + usize::from(!time),
            Self::NoiseLevel => {
                if time {
                    8
                } else {
                    5
                }
            }
            Self::NoiseBalance => {
                if time {
                    9
                } else {
                    7
                }
            }
        };
        &DELTAS[index]
    }
}

impl ScaleFactors {
    pub(crate) fn record_delta(b: &mut impl BitCursor, delta: i16) {
        b.computed(Self::F.delta, || (SyntaxValue::Int(delta.into()), None));
    }
}

/// Absence of the outer flag differs from all high-band flags being zero.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="sbr_harmonics",spec=media_standards::ISO_14496_3_2019,syntax="4.4.2.8",semantics="4.6.18",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 53",role=syntax))]
#[wire_transient(bs_add_harmonic_flag, doc = "Per-band harmonic flags follow.")]
#[wire_scope(band, doc = "One high-resolution band.")]
pub struct Harmonics {
    /// One flag per high-resolution frequency band.
    pub bs_add_harmonic: Vec<bool>,
}

impl Harmonics {
    pub(crate) fn read<R: SbrInput>(
        b: &mut impl BitCursor,
        r: &mut R,
        count: usize,
    ) -> Result<Option<Self>, R::Error> {
        let f = &Self::F;
        if !r.flag(b, f.bs_add_harmonic_flag)? {
            return Ok(None);
        }
        let mut bs_add_harmonic = Vec::with_capacity(count);
        for i in 0..count {
            bs_add_harmonic
                .push(b.scope_indexed(f.band, i as u32, |b| r.flag(b, f.bs_add_harmonic))?);
        }
        Ok(Some(Self { bs_add_harmonic }))
    }
}
