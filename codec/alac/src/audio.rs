//! Shared SCE, LFE and CPE syntax. Parameters precede all low bits,
//! which precede the per-channel adaptive residual streams.
use std::{num::NonZeroU32, ops::Range};

use wire_codec::{BitCursor, InspectLabel, WireSchema};

use crate::{
    AlacError, ResidualStream, SpecificConfig,
    packet::{Boundary, MAX_SAMPLES, TAG_BITS},
};

const RESERVED_BITS: u32 = 12;
const SHIFT_BITS: u32 = 2;
const MODE_BITS: u32 = 4;
const QUANTIZATION_BITS: u32 = 4;
const FACTOR_BITS: u32 = 3;
const ORDER_BITS: u32 = 5;
pub(crate) const DIFFERENCE_ORDER: usize = (1 << ORDER_BITS) - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="alac.shifted_bytes", spec=media_standards::ALAC_REFERENCE)]
#[repr(u8)]
pub enum ShiftedBytes {
    #[inspect(label = "Full precision")]
    None = 0,
    #[inspect(label = "8 separate low bits")]
    One = 1,
    #[inspect(label = "16 separate low bits")]
    Two = 2,
}
impl ShiftedBytes {
    pub const fn bits(self) -> u8 {
        self as u8 * 8
    }
}
impl TryFrom<u8> for ShiftedBytes {
    type Error = AlacError;
    fn try_from(raw: u8) -> Result<Self, AlacError> {
        match raw {
            0 => Ok(Self::None),
            1 => Ok(Self::One),
            2 => Ok(Self::Two),
            _ => Err(AlacError::ShiftedBytes(raw)),
        }
    }
}
impl From<ShiftedBytes> for u8 {
    fn from(value: ShiftedBytes) -> Self {
        value as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="alac.prediction_mode", spec=media_standards::ALAC_REFERENCE)]
#[repr(u8)]
pub enum PredictionMode {
    #[inspect(label = "Adaptive FIR")]
    Adaptive = 0,
    #[inspect(label = "First differences followed by adaptive FIR")]
    Differences = 15,
}
impl TryFrom<u8> for PredictionMode {
    type Error = AlacError;
    fn try_from(raw: u8) -> Result<Self, AlacError> {
        match raw {
            0 => Ok(Self::Adaptive),
            15 => Ok(Self::Differences),
            _ => Err(AlacError::UnsupportedPrediction(raw)),
        }
    }
}
impl From<PredictionMode> for u8 {
    fn from(value: PredictionMode) -> Self {
        value as u8
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ALACDecoder.cpp Decode, dp_dec.c unpc_block", doc="Initial parameters of one adaptive predictor.")]
#[wire_transient(order, doc = "Number of signed predictor coefficients.")]
#[wire_scope(coefficient, local, doc = "Initial coefficient, newest sample first.")]
pub struct Predictor {
    #[wire(values=PredictionMode, doc="Prediction passes for this channel.")]
    mode: PredictionMode,
    /// Denominator shift applied after rounding the weighted sum.
    quantization: u8,
    /// Per-channel factor applied to the cookie's history multiplier.
    factor: u8,
    /// Coefficients in transmission order.
    coefficients: Vec<i16>,
    #[wire(skip)]
    bits: Range<u32>,
}

impl Predictor {
    pub const fn mode(&self) -> PredictionMode {
        self.mode
    }
    pub const fn quantization(&self) -> u8 {
        self.quantization
    }
    pub const fn factor(&self) -> u8 {
        self.factor
    }
    pub fn coefficients(&self) -> &[i16] {
        &self.coefficients
    }
    /// Original predictor header and coefficient bits in the complete packet.
    pub fn bit_range(&self) -> Range<u32> {
        self.bits.clone()
    }
    fn read(b: &mut impl BitCursor, packet: Boundary) -> Result<Self, AlacError> {
        let start = packet.position(b);
        let f = Self::F;
        let mode = b.try_map_bits(f.mode, MODE_BITS, |v| PredictionMode::try_from(v as u8))?;
        let quantization = b.u8_bits(f.quantization, QUANTIZATION_BITS)?;
        let factor = b.u8_bits(f.factor, FACTOR_BITS)?;
        let order = b.u32_bits(f.order, ORDER_BITS)?;
        // Neither a literal error stream nor the first-difference special
        // case evaluates a rounded FIR sum.
        if quantization == 0 && !matches!(order as usize, 0 | DIFFERENCE_ORDER) {
            return Err(b.field_error(f.quantization, AlacError::Quantization));
        }
        let mut coefficients = Vec::with_capacity(order as usize);
        b.extend_table(f.coefficient, 0..order, &mut coefficients, |b, _| {
            b.signed_bits(f.coefficients, i16::BITS).map(|v| v as i16)
        })?;
        Ok(Self {
            mode,
            quantization,
            factor,
            coefficients,
            bits: start..packet.position(b),
        })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ALACDecoder.cpp Decode escapeFlag", doc="Interleaved, signed samples at the full precision of the cookie.")]
#[wire_scope(sample, local, doc = "One sample in interleaved element order.")]
pub struct Verbatim {
    /// Direct PCM in element order, one or two channels.
    values: Vec<i32>,
    #[wire(skip)]
    start: u32,
}
impl Verbatim {
    pub fn values(&self) -> &[i32] {
        &self.values
    }
    pub const fn start_bit(&self) -> u32 {
        self.start
    }
    fn read(
        b: &mut impl BitCursor,
        packet: Boundary,
        count: u32,
        depth: u8,
    ) -> Result<Self, AlacError> {
        let f = Self::F;
        let start = packet.position(b);
        let width = usize::from(depth);
        let available = b.available_bits_up_to(count as usize * width);
        let mut values = Vec::with_capacity(available / width);
        b.extend_table(f.sample, 0..count, &mut values, |b, _| {
            b.signed_bits(f.values, u32::from(depth)).map(|v| v as i32)
        })?;
        Ok(Self { values, start })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ALACDecoder.cpp Decode, matrix_dec.c", doc="Prediction parameters, interleaved low bits and coded channels.")]
#[wire_scope(low, local, doc = "One low-bit field in interleaved element order.")]
pub struct Compressed {
    /// Right shift of the weighted difference for a mixed pair.
    mix_shift: u8,
    /// Signed weight. Zero denotes independent channels.
    mix_weight: i8,
    /// Initial predictor parameters in coded channel order.
    predictors: Vec<Predictor>,
    /// Interleaved low bits in original channel order.
    low_bits: Vec<u16>,
    /// One contiguous adaptive Golomb stream per coded channel.
    residuals: Vec<ResidualStream>,
    #[wire(skip)]
    low_start: u32,
    #[wire(skip)]
    precision: u8,
}

/// Structural dependencies of the high-bit matrix before the original
/// channels recover their individual shifted bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelMix {
    Independent,
    /// L = U, R = U - V. Only the right output needs the difference V.
    LeftDifference,
    /// Both outputs need both U and V.
    WeightedDifference,
}

impl Compressed {
    pub fn channel_mix(&self) -> ChannelMix {
        if self.predictors.len() == 1 || self.mix_weight == 0 {
            ChannelMix::Independent
        } else if i64::from(self.mix_weight) == 1i64 << self.mix_shift {
            ChannelMix::LeftDifference
        } else {
            ChannelMix::WeightedDifference
        }
    }

    pub const fn mix_shift(&self) -> u8 {
        self.mix_shift
    }
    pub const fn mix_weight(&self) -> i8 {
        self.mix_weight
    }
    pub fn predictors(&self) -> &[Predictor] {
        &self.predictors
    }
    pub fn low_bits(&self) -> &[u16] {
        &self.low_bits
    }
    pub const fn low_start_bit(&self) -> u32 {
        self.low_start
    }
    pub fn residuals(&self) -> &[ResidualStream] {
        &self.residuals
    }
    /// Width of an escape value after low-bit removal and pair decorrelation.
    pub const fn precision(&self) -> u8 {
        self.precision
    }

    fn read(
        b: &mut impl BitCursor,
        packet: Boundary,
        config: &SpecificConfig,
        channels: u8,
        samples: u32,
        shift: u8,
        precision: u8,
    ) -> Result<Self, AlacError> {
        let f = Self::F;
        let mix_shift = b.u8_bits(f.mix_shift, u8::BITS)?;
        let mix_weight = b.signed_bits(f.mix_weight, i8::BITS)? as i8;
        if channels == 2 && mix_weight != 0 && u32::from(mix_shift) >= i32::BITS {
            return Err(b.field_error(f.mix_shift, AlacError::MixShift(mix_shift)));
        }
        let mut predictors = Vec::with_capacity(usize::from(channels));
        for i in 0..u32::from(channels) {
            predictors.push(b.scope_indexed(f.predictors, i, |b| Predictor::read(b, packet))?);
        }
        let low_start = packet.position(b);
        let mut low_bits = Vec::new();
        if shift != 0 {
            let count = u32::from(channels) * samples;
            let width = usize::from(shift);
            let available = b.available_bits_up_to(count as usize * width);
            low_bits.reserve_exact(available / width);
            b.extend_table(f.low, 0..count, &mut low_bits, |b, _| {
                b.u16_bits(f.low_bits, u32::from(shift))
            })?;
        }
        let mut residuals = Vec::with_capacity(usize::from(channels));
        for (i, predictor) in predictors.iter().enumerate() {
            residuals.push(b.scope_indexed(f.residuals, i as u32, |b| {
                ResidualStream::read(b, packet, config, predictor.factor, samples, precision)
            })?);
        }
        Ok(Self {
            mix_shift,
            mix_weight,
            predictors,
            low_bits,
            residuals,
            low_start,
            precision,
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum AudioData {
    Verbatim(Verbatim),
    Compressed(Compressed),
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_REFERENCE, role=syntax), note="ALACDecoder.cpp Decode SCE, CPE and LFE", doc="One channel or a channel pair.")]
#[wire_transient(reserved, doc = "Twelve fixed zero bits.")]
#[wire_transient(partial, doc = "Whether an explicit sample count follows.")]
#[wire_transient(escape, doc = "Selects full-precision verbatim samples.")]
pub struct AudioElement {
    /// Four-bit instance tag.
    tag: u8,
    #[wire(values=ShiftedBytes, doc="Separate low bytes per sample.")]
    shifted_bytes: ShiftedBytes,
    #[wire(
        unit = "samples",
        doc = "Explicit samples per channel for this element."
    )]
    explicit_count: Option<NonZeroU32>,
    /// Payload selected by the escape flag.
    data: AudioData,
}
impl AudioElement {
    pub const fn tag(&self) -> u8 {
        self.tag
    }
    pub const fn shifted_bytes(&self) -> ShiftedBytes {
        self.shifted_bytes
    }
    pub const fn explicit_count(&self) -> Option<NonZeroU32> {
        self.explicit_count
    }
    pub const fn data(&self) -> &AudioData {
        &self.data
    }
    pub(crate) fn samples(&self, config: &SpecificConfig) -> NonZeroU32 {
        self.explicit_count.unwrap_or(config.frame_length)
    }
    pub(crate) fn read(
        b: &mut impl BitCursor,
        packet: Boundary,
        config: &SpecificConfig,
        channels: u8,
        expected: Option<NonZeroU32>,
    ) -> Result<Self, AlacError> {
        let f = Self::F;
        let tag = b.u8_bits(f.tag, TAG_BITS)?;
        b.try_map_bits(f.reserved, RESERVED_BITS, |v| {
            if v == 0 {
                Ok(())
            } else {
                Err(AlacError::ReservedHeader)
            }
        })?;
        let partial = b.bit(f.partial)?;
        let shifted_bytes = b.try_map_bits(f.shifted_bytes, SHIFT_BITS, |v| {
            ShiftedBytes::try_from(v as u8)
        })?;
        let escape = b.bit(f.escape)?;
        let max = config.frame_length.get();
        let explicit_count = if partial {
            let samples = b.u32_bits(f.explicit_count, u32::BITS)?;
            Some(
                NonZeroU32::new(samples)
                    .filter(|n| n.get() <= max)
                    .ok_or_else(|| {
                        b.field_error(f.explicit_count, AlacError::PacketLength { samples, max })
                    })?,
            )
        } else {
            None
        };
        let samples = explicit_count.unwrap_or(config.frame_length).get();
        let count_field = if partial { f.explicit_count } else { f.partial };
        if samples > MAX_SAMPLES {
            return Err(b.field_error(count_field, AlacError::PacketSampleLimit(samples)));
        }
        if let Some(expected) = expected
            && expected.get() != samples
        {
            return Err(b.field_error(
                count_field,
                AlacError::SampleMismatch {
                    expected: expected.get(),
                    actual: samples,
                },
            ));
        }
        let depth = config.bit_depth.get();
        let shift = shifted_bytes.bits();
        let data = if escape {
            if shift != 0 {
                return Err(b.field_error(f.shifted_bytes, AlacError::EscapeShift));
            }
            AudioData::Verbatim(b.scope(f.data, |b| {
                Verbatim::read(b, packet, samples * u32::from(channels), depth)
            })?)
        } else {
            if config.kb == 0 {
                return Err(b.field_error(f.escape, AlacError::RiceLimit));
            }
            // Only coded pairs have a sign guard bit. A 32-bit verbatim
            // pair remains two ordinary signed 32-bit values.
            if shift >= depth {
                return Err(
                    b.field_error(f.shifted_bytes, AlacError::InvalidLowPlane { depth, shift })
                );
            }
            let precision = depth - shift + channels - 1;
            if u32::from(precision) > i32::BITS {
                return Err(b.field_error(
                    f.shifted_bytes,
                    AlacError::ResidualWidth {
                        depth,
                        shift,
                        channels,
                    },
                ));
            }
            AudioData::Compressed(b.scope(f.data, |b| {
                Compressed::read(b, packet, config, channels, samples, shift, precision)
            })?)
        };
        Ok(Self {
            tag,
            shifted_bytes,
            explicit_count,
            data,
        })
    }
}
