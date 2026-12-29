//! AAC Main frequency-domain prediction control in a long ics_info().

use std::num::NonZeroU8;

use wire_codec::{BitCursor, WireSchema};

use super::{DecodeError, Input};
use crate::decode::bands::Bands;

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
