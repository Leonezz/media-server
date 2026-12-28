//! FLAC subframe headers, coded samples and prediction parameters (RFC 9639 §9.2).
use std::{borrow::Cow, ops::Range};

use crate::{
    ChannelAssignment, FlacError, Residual, SampleField,
    samples::{SampleSink, capture},
};
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireSchema};

const CONSTANT: u8 = 0;
const VERBATIM: u8 = 1;
const FIXED_FIRST: u8 = 8;
const FIXED_LAST: u8 = 12;
const LPC_FIRST: u8 = 32;
const LPC_LAST: u8 = 63;
const FORBIDDEN_PRECISION: u64 = 0xf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Constant,
    Verbatim,
    Fixed(u8),
    Lpc(u8),
}

impl TryFrom<u8> for Kind {
    type Error = FlacError;
    fn try_from(code: u8) -> Result<Self, Self::Error> {
        match code {
            CONSTANT => Ok(Self::Constant),
            VERBATIM => Ok(Self::Verbatim),
            FIXED_FIRST..=FIXED_LAST => Ok(Self::Fixed(code - FIXED_FIRST)),
            LPC_FIRST..=LPC_LAST => Ok(Self::Lpc(code - LPC_FIRST + 1)),
            _ => Err(FlacError::SubframeType(code)),
        }
    }
}
impl InspectLabel for Kind {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(match self {
            Self::Constant => "Constant".into(),
            Self::Verbatim => "Verbatim".into(),
            Self::Fixed(order) => format!("Fixed predictor of order {order}").into(),
            Self::Lpc(order) => format!("Linear predictor of order {order}").into(),
        })
    }
}

impl ChannelAssignment {
    /// Side samples may require a signed 33-bit word before decorrelation.
    pub(crate) const fn channel_bits(self, channel: u8, bits: u8) -> u8 {
        let side = matches!(
            (self, channel),
            (Self::LeftSide | Self::MidSide, 1) | (Self::SideRight, 0)
        );
        bits + side as u8
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9639, syntax = "9.2.6")]
#[wire_scope(
    coefficient,
    local,
    doc = "Coefficient in prediction order, newest sample first."
)]
pub struct LinearPrediction {
    /// Coefficient width minus one. The all-ones selector is forbidden.
    precision_minus_one: u8,
    /// Signed five-bit shift. Negative shifts are forbidden.
    right_shift: u8,
    /// Signed coefficients in wire order.
    coefficients: Vec<i16>,
}

impl LinearPrediction {
    pub const fn precision(&self) -> u8 {
        self.precision_minus_one + 1
    }
    pub const fn right_shift(&self) -> u8 {
        self.right_shift
    }
    pub fn coefficients(&self) -> &[i16] {
        &self.coefficients
    }
    fn read(b: &mut impl BitCursor, order: u8) -> Result<Self, FlacError> {
        let f = Self::F;
        let precision_minus_one = b.try_map_bits(f.precision_minus_one, 4, |raw| {
            if raw == FORBIDDEN_PRECISION {
                Err(FlacError::PredictorPrecision)
            } else {
                Ok(raw as u8)
            }
        })?;
        let shift = b.signed_bits(f.right_shift, 5)?;
        let right_shift = u8::try_from(shift)
            .map_err(|_| b.field_error(f.right_shift, FlacError::NegativeShift(shift as i8)))?;
        let mut coefficients = Vec::with_capacity(order.into());
        for i in 0..order {
            let value = b.scope_indexed(f.coefficient, i.into(), |b| {
                b.signed_bits(f.coefficients, u32::from(precision_minus_one) + 1)
            })?;
            coefficients.push(value as i16);
        }
        Ok(Self {
            precision_minus_one,
            right_shift,
            coefficients,
        })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9639, syntax = "9.2")]
#[wire_scope(sample, local, doc = "Warm-up sample in block order.")]
pub struct Prediction {
    /// One unencoded sample for each degree of the predictor.
    warm_up: Vec<i64>,
    /// Present for LPC only. Fixed predictor coefficients are implicit.
    #[wire(syntax = "9.2.6")]
    linear: Option<LinearPrediction>,
    /// Prediction errors after the warm-up samples.
    #[wire(syntax = "9.2.7")]
    residual: Residual,
}

impl Prediction {
    pub fn warm_up(&self) -> &[i64] {
        &self.warm_up
    }
    pub fn linear(&self) -> Option<&LinearPrediction> {
        self.linear.as_ref()
    }
    pub const fn residual(&self) -> &Residual {
        &self.residual
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Samples {
    Constant(i64),
    Verbatim(Vec<i64>),
    Predicted(Prediction),
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC9639, syntax = "9.2")]
#[wire_transient(zero_padding, doc = "Must be zero at the start of every subframe.")]
#[wire_transient(subframe_type, doc = "Samples variant and predictor order (Table 19).")]
#[wire_transient(has_wasted_bits, doc = "Whether the unary wasted-bit count follows.")]
#[wire_scope(sample, local, doc = "Unencoded sample in block order.")]
pub struct Subframe {
    #[wire(syntax = "9.2.2", doc = "Unary count of omitted low bits minus one.")]
    wasted_bits_minus_one: Option<u8>,
    /// The constant literal, verbatim samples or prediction data.
    samples: Samples,
    #[wire(skip)]
    bits: Range<usize>,
}

fn literals<S: SampleSink>(
    b: &mut impl BitCursor,
    group: wire_codec::ScopeSpec,
    field: FieldSpec,
    count: u16,
    width: u8,
    kind: SampleField,
    recorder: S,
) -> Result<(Vec<i64>, S), FlacError> {
    // A truncated frame can declare a maximum block with no literals.
    // The checked wasted-bit count leaves at least one coded bit.
    let bits = usize::from(width);
    let available = b.available_bits_up_to(usize::from(count) * bits);
    let mut out = (Vec::with_capacity(available / bits), recorder);
    b.table_rows(
        group,
        0..u32::from(count),
        &mut out,
        |b, _, (values, recorder)| {
            let value = capture(
                b,
                recorder,
                1,
                |b| b.signed_bits(field, width.into()),
                |_| Some(kind),
            )?;
            values.push(value);
            Ok::<_, FlacError>(())
        },
    )?;
    Ok(out)
}

impl Subframe {
    /// Physical bit positions relative to the frame sync, excluding footer padding.
    pub fn bit_range(&self) -> Range<usize> {
        self.bits.clone()
    }
    pub fn wasted_bits(&self) -> u8 {
        self.wasted_bits_minus_one.map_or(0, |n| n + 1)
    }
    pub const fn samples(&self) -> &Samples {
        &self.samples
    }
    pub(crate) fn read(
        b: &mut impl BitCursor,
        block: u16,
        precision: u8,
        frame_bits: usize,
        mut recorder: impl SampleSink,
    ) -> Result<Self, FlacError> {
        let f = Self::F;
        let start = frame_bits - b.available_bits_up_to(frame_bits);
        b.try_map_bit(f.zero_padding, |bit| {
            if bit {
                Err(FlacError::SubframePadding)
            } else {
                Ok(())
            }
        })?;
        let kind = b.try_map_bits(f.subframe_type, 6, |code| {
            let kind = Kind::try_from(code as u8)?;
            if let Kind::Fixed(order) | Kind::Lpc(order) = kind
                && u16::from(order) >= block
            {
                return Err(FlacError::PredictorOrder { block, order });
            }
            Ok(kind)
        })?;
        let wasted_bits_minus_one = if b.bit(f.has_wasted_bits)? {
            // Audio precision is at least four. At least one coded bit must remain.
            Some(b.unary(f.wasted_bits_minus_one, u32::from(precision - 2))? as u8)
        } else {
            None
        };
        let width = precision - wasted_bits_minus_one.map_or(0, |n| n + 1);
        let samples = match kind {
            Kind::Constant => Samples::Constant(capture(
                b,
                &mut recorder,
                block,
                |b| b.signed_bits(f.samples, width.into()),
                |_| Some(SampleField::Constant),
            )?),
            Kind::Verbatim => Samples::Verbatim(
                literals(
                    b,
                    f.sample,
                    f.samples,
                    block,
                    width,
                    SampleField::Verbatim,
                    recorder,
                )?
                .0,
            ),
            Kind::Fixed(order) | Kind::Lpc(order) => {
                let data = b.scope(f.samples, |b| {
                    let p = Prediction::F;
                    let (warm_up, recorder) = literals(
                        b,
                        p.sample,
                        p.warm_up,
                        order.into(),
                        width,
                        SampleField::WarmUp,
                        recorder,
                    )?;
                    let linear = matches!(kind, Kind::Lpc(_))
                        .then(|| b.scope(p.linear, |b| LinearPrediction::read(b, order)))
                        .transpose()?;
                    let residual =
                        b.scope(p.residual, |b| Residual::read(b, block, order, recorder))?;
                    Ok::<_, FlacError>(Prediction {
                        warm_up,
                        linear,
                        residual,
                    })
                })?;
                Samples::Predicted(data)
            }
        };
        let end = frame_bits - b.available_bits_up_to(frame_bits);
        Ok(Self {
            wasted_bits_minus_one,
            samples,
            bits: start..end,
        })
    }
}
