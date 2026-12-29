//! Long-window prediction controls in ics_info() (Tables 4.6 and 4.55).

use std::num::NonZeroU8;

use wire_codec::{BitCursor, WireSchema};

use super::{DecodeError, Input};
use crate::decode::bands::Bands;

/// Prediction signalling for one channel. With a common window, Main
/// shares the mask but LTP signals separate control sets for each channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prediction {
    /// No predictor_data_present bit, or the bit was clear.
    Absent,
    Main(MainPrediction),
    /// The window signals prediction. A clear ltp_data_present bit
    /// explicitly disables long-term prediction for this channel.
    LongTerm(Option<LongTermPrediction>),
}

impl Prediction {
    pub fn main(&self) -> Option<&MainPrediction> {
        match self {
            Self::Main(p) => Some(p),
            _ => None,
        }
    }

    pub fn long_term(&self) -> Option<&LongTermPrediction> {
        match self {
            Self::LongTerm(p) => p.as_ref(),
            _ => None,
        }
    }
}

/// One-based selector. Group g resets lines g-1, g-1+30, ... after prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredictorResetGroup(NonZeroU8);

impl PredictorResetGroup {
    pub const COUNT: u8 = 30;
    const BITS: u32 = 5;

    pub fn new(value: u8) -> Option<Self> {
        NonZeroU8::new(value)
            .filter(|v| v.get() <= Self::COUNT)
            .map(Self)
    }

    pub const fn number(self) -> u8 {
        self.0.get()
    }
}

/// Transmitted controls. A common window shares one mask across the pair.
/// An absent mask disables prediction output, but long windows still adapt.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.6.6")]
#[wire_transient(predictor_reset, doc = "A reset group number follows.")]
#[wire_scope(band, doc = "Prediction control for one long-window scalefactor band.")]
pub struct MainPrediction {
    /// Optional group selected for reset after this block.
    #[wire(constraint = "4.6.6", note = "Group numbers range from 1 through 30.")]
    pub predictor_reset_group_number: Option<PredictorResetGroup>,
    /// Raw mask in ascending band order, capped by the sampling frequency.
    pub prediction_used: Vec<bool>,
}

impl MainPrediction {
    pub(super) fn read(
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        max_sfb: usize,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let predictor_reset_group_number = if input.flag(b, f.predictor_reset)? {
            let start = input.pos;
            let field = f.predictor_reset_group_number;
            let value = input.read(b, field, PredictorResetGroup::BITS)?;
            Some(
                PredictorResetGroup::new(value)
                    .ok_or_else(|| input.invalid(b, field, start, value))?,
            )
        } else {
            None
        };
        let count = max_sfb.min(Bands::prediction_limit(input.config));
        let mut prediction_used = Vec::with_capacity(count);
        for index in 0..count {
            prediction_used
                .push(b.scope_indexed(f.band, index as u32, |b| input.flag(b, f.prediction_used))?);
        }
        Ok(Self {
            predictor_reset_group_number,
            prediction_used,
        })
    }
}

/// Unsigned delay for MPEG-4 AAC LTP. The ER LD syntax uses a different
/// width and an update flag and must not use this reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LtpLag(u16);

impl LtpLag {
    const BITS: u32 = 11;
    pub const MAX: u16 = (1 << Self::BITS) - 1;

    pub const fn samples(self) -> u16 {
        self.0
    }
}

/// Three-bit index into the LTP gain table (§4.6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LtpCoefficient(u8);

impl LtpCoefficient {
    const BITS: u32 = 3;

    pub const fn index(self) -> u8 {
        self.0
    }

    /// Time-domain prediction multiplier (ISO/IEC 14496-3 §4.6.7).
    pub const fn gain(self) -> f32 {
        const GAINS: [f32; 1 << LtpCoefficient::BITS] = [
            0.570829, 0.696616, 0.813004, 0.911304, 0.984900, 1.067894, 1.194601, 1.369533,
        ];
        GAINS[self.0 as usize]
    }
}

/// Transmitted ltp_data(). Noise substitution can override a set band flag.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.6.7")]
#[wire_transient(
    ltp_data_present,
    doc = "Long-term prediction data follows for this channel."
)]
#[wire_scope(
    ltp_data,
    doc = "Long-term prediction delay, gain selector and band mask."
)]
#[wire_scope(band, doc = "Use of the estimated spectrum in one long-window band.")]
pub struct LongTermPrediction {
    /// Delay in samples from the current block.
    #[wire(unit = "samples")]
    pub ltp_lag: LtpLag,
    /// Index of the multiplier applied to the time-domain prediction.
    pub ltp_coef: LtpCoefficient,
    /// One flag per transmitted prediction band, in ascending order.
    pub ltp_long_used: Vec<bool>,
}

impl LongTermPrediction {
    const MAX_LONG_SFB: usize = 40;

    pub(super) fn read(
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        max_sfb: usize,
    ) -> Result<Option<Self>, DecodeError> {
        let f = &Self::F;
        if !input.flag(b, f.ltp_data_present)? {
            return Ok(None);
        }
        b.scope(f.ltp_data, |b| {
            let ltp_lag = LtpLag(input.bits(b, f.ltp_lag, LtpLag::BITS)? as u16);
            let ltp_coef = LtpCoefficient(input.read(b, f.ltp_coef, LtpCoefficient::BITS)?);
            let count = max_sfb.min(Self::MAX_LONG_SFB);
            let mut ltp_long_used = Vec::with_capacity(count);
            for index in 0..count {
                ltp_long_used.push(
                    b.scope_indexed(f.band, index as u32, |b| input.flag(b, f.ltp_long_used))?,
                );
            }
            Ok(Some(Self {
                ltp_lag,
                ltp_coef,
                ltp_long_used,
            }))
        })
    }
}
