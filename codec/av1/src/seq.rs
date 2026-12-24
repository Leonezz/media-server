//! AV1 Bitstream Specification v1.0.0 §5.5.1 `sequence_header_obu()`, §5.5.2 `color_config()`,
//! and §5.9.2 Temporal Unit keyframe inspection.

mod context;
pub use context::*;

use std::{
    borrow::Cow,
    num::{NonZeroU8, NonZeroU32},
};

use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCursor, BitWrite, ByteCursor, InspectLabel, MsbBitReader, MsbBitWriter, StructSchema,
    SyntaxValue, WireDecode, WireInspect, WireSchema,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    obu::{Av1Obu, Av1ObuStream, Av1ObuType},
};

/// AV1 §6.4.1 `seq_profile` (`0..=2`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum Av1Profile {
    /// Profile `0` (`Main`: 8/10-bit 4:2:0 or Monochrome).
    #[default]
    Main = 0,
    /// Profile `1` (`High`: 8/10-bit 4:4:4).
    High = 1,
    /// Profile `2` (`Professional`: 8/10/12-bit 4:2:0, 4:2:2, 4:4:4, or Monochrome).
    Professional = 2,
}

impl Av1Profile {
    pub fn try_from_u8(val: u8) -> Av1CodecResult<Self> {
        match val {
            0 => Ok(Self::Main),
            1 => Ok(Self::High),
            2 => Ok(Self::Professional),
            other => Err(Av1CodecError::InvalidProfile(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    // §5.5.2 color_config() fixes the exponents when they are not signaled.
    // Monochrome still signals (1, 1) in av1C even though it has no UV planes.
    pub(crate) fn accepts_sampling(
        self,
        depth: Av1BitDepth,
        mono: bool,
        sx: bool,
        sy: bool,
    ) -> bool {
        if mono && (!sx || !sy) {
            return false;
        }
        let twelve = depth == Av1BitDepth::Bit12;
        match self {
            Self::Main => !twelve && sx && sy,
            Self::High => !twelve && !mono && !sx && !sy,
            Self::Professional if twelve => sx || !sy,
            Self::Professional => mono || (sx && !sy),
        }
    }
}

impl TryFrom<u8> for Av1Profile {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Av1Profile> for u8 {
    #[inline]
    fn from(profile: Av1Profile) -> Self {
        profile.as_u8()
    }
}

/// Validated 5-bit AV1 `seq_level_idx` (`0..=31`, Annex A.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Av1Level(u8);

impl Default for Av1Level {
    fn default() -> Self {
        Self::LEVEL_4_0
    }
}

impl Av1Level {
    /// Level 4.0 (`seq_level_idx == 8`).
    pub const LEVEL_4_0: Self = Self(8);
    /// Maximum parameters level (`seq_level_idx == 31`).
    pub const MAX_PARAMS: Self = Self(31);

    pub fn try_new(idx: u8) -> Av1CodecResult<Self> {
        if idx > 31 {
            return Err(Av1CodecError::InvalidLevel(idx));
        }
        Ok(Self(idx))
    }

    #[inline]
    pub const fn from_5bits(val: u8) -> Self {
        Self(val & 0x1F)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Per AV1 Annex A.3, `High` tier is only defined for `seq_level_idx >= 8` (Level 4.0+).
    #[inline]
    pub const fn allows_high_tier(self) -> bool {
        self.0 >= 8
    }

    pub fn validate_tier(self, tier: Av1Tier) -> Av1CodecResult<()> {
        if tier.is_high() && !self.allows_high_tier() {
            return Err(Av1CodecError::InvalidHighTierForLowLevel(self.0));
        }
        Ok(())
    }

    /// Human-readable level label (e.g. `"4.0"`, `"5.1"`, `"Max"`).
    pub fn label(self) -> Option<String> {
        match self.0 {
            0..=23 => Some(format!("{}.{}", 2 + (self.0 >> 2), self.0 & 3)),
            31 => Some("Max".to_owned()),
            _ => None,
        }
    }
}

impl InspectLabel for Av1Level {
    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        self.label().map(std::borrow::Cow::Owned)
    }
}

impl TryFrom<u8> for Av1Level {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Av1Level> for u8 {
    #[inline]
    fn from(level: Av1Level) -> Self {
        level.0
    }
}

/// Validated AV1 4-bit `initial_display_delay_minus_1` (`0..=15`, representing `1..=16` frames).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Av1InitialDisplayDelay(NonZeroU8);

impl Av1InitialDisplayDelay {
    pub fn try_from_minus_1(minus_1: u8) -> Av1CodecResult<Self> {
        if minus_1 > 15 {
            return Err(Av1CodecError::InvalidInitialDisplayDelay(minus_1));
        }
        Ok(Self(NonZeroU8::new(minus_1 + 1).unwrap()))
    }

    #[inline]
    pub const fn from_4bits_minus_1(minus_1: u8) -> Self {
        Self(NonZeroU8::new((minus_1 & 0x0F) + 1).unwrap())
    }

    #[inline]
    pub const fn minus_1(self) -> u8 {
        self.0.get() - 1
    }

    #[inline]
    pub const fn frames(self) -> NonZeroU8 {
        self.0
    }
}

impl InspectLabel for Av1InitialDisplayDelay {}

/// AV1 `seq_tier` (`0` = Main `'M'`, `1` = High `'H'`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum Av1Tier {
    #[default]
    Main = 0,
    High = 1,
}

impl Av1Tier {
    #[inline]
    pub const fn from_bool(high: bool) -> Self {
        if high { Self::High } else { Self::Main }
    }

    #[inline]
    pub const fn is_high(self) -> bool {
        matches!(self, Self::High)
    }

    #[inline]
    pub const fn as_char(self) -> char {
        match self {
            Self::Main => 'M',
            Self::High => 'H',
        }
    }
}

/// AV1 §5.5.2 `BitDepth` (`8`, `10`, or `12` bits).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum Av1BitDepth {
    #[default]
    #[inspect(label = "8-bit")]
    Bit8 = 8,
    #[inspect(label = "10-bit")]
    Bit10 = 10,
    #[inspect(label = "12-bit")]
    Bit12 = 12,
}

impl Av1BitDepth {
    pub fn try_from_u8(val: u8) -> Av1CodecResult<Self> {
        match val {
            8 => Ok(Self::Bit8),
            10 => Ok(Self::Bit10),
            12 => Ok(Self::Bit12),
            other => Err(Av1CodecError::InvalidSequenceHeader {
                context: "bit_depth",
                reason: format!("unsupported AV1 bit depth {other}"),
            }),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn high_bitdepth(self) -> bool {
        !matches!(self, Self::Bit8)
    }

    #[inline]
    pub const fn twelve_bit(self) -> bool {
        matches!(self, Self::Bit12)
    }
}

impl TryFrom<u8> for Av1BitDepth {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Av1BitDepth> for u8 {
    #[inline]
    fn from(bit_depth: Av1BitDepth) -> Self {
        bit_depth.as_u8()
    }
}

/// AV1 §6.4.2 2-bit `chroma_sample_position` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum Av1ChromaSamplePosition {
    #[default]
    Unknown = 0,
    Vertical = 1,
    Colocated = 2,
    Reserved = 3,
}

impl Av1ChromaSamplePosition {
    #[inline]
    pub const fn from_2bits(val: u8) -> Self {
        match val & 0x03 {
            0 => Self::Unknown,
            1 => Self::Vertical,
            2 => Self::Colocated,
            _ => Self::Reserved,
        }
    }

    pub fn try_from_u8(val: u8) -> Av1CodecResult<Self> {
        if val > 3 {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "chroma_sample_position",
                reason: format!("{val} out of 2-bit range 0..=3"),
            });
        }
        Ok(Self::from_2bits(val))
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for Av1ChromaSamplePosition {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Av1ChromaSamplePosition> for u8 {
    #[inline]
    fn from(pos: Av1ChromaSamplePosition) -> Self {
        pos.as_u8()
    }
}

/// AV1 `color_config()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "color_config", spec = media_standards::AV1, syntax = "5.5.2", semantics = "6.4.2")]
#[wire_transient(high_bitdepth)]
#[wire_transient(twelve_bit)]
pub struct Av1ColorConfig {
    pub bit_depth: Av1BitDepth,
    pub mono_chrome: bool,
    pub color_description_present: bool,
    pub color_primaries: CicpColorPrimaries,
    pub transfer_characteristics: CicpTransferCharacteristics,
    pub matrix_coefficients: CicpMatrixCoefficients,
    pub color_range: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: Av1ChromaSamplePosition,
    pub separate_uv_delta_q: bool,
}

impl Av1ColorConfig {
    /// §6.4.1 and §6.4.2. These constraints also apply to configurations
    /// constructed directly, where the syntax-implied values can disagree.
    pub(crate) fn valid_for_profile(self, profile: Av1Profile) -> bool {
        let (sx, sy) = (self.subsampling_x, self.subsampling_y);
        if self.matrix_coefficients == CicpMatrixCoefficients::Identity
            && (sx
                || sy
                || !self.color_description_present
                || (self.is_srgb_identity() && !self.color_range))
        {
            return false;
        }
        !(self.mono_chrome && self.separate_uv_delta_q)
            && profile.accepts_sampling(self.bit_depth, self.mono_chrome, sx, sy)
    }

    fn is_srgb_identity(self) -> bool {
        self.color_primaries == CicpColorPrimaries::Bt709
            && self.transfer_characteristics == CicpTransferCharacteristics::Srgb
            && self.matrix_coefficients == CicpMatrixCoefficients::Identity
    }

    /// Number of independently coded planes (§5.5.2).
    pub const fn plane_count(self) -> usize {
        if self.mono_chrome { 1 } else { 3 }
    }

    /// Subsampling exponents relative to the luma grid for a present plane.
    #[cfg(feature = "decode")]
    pub(crate) const fn subsampling(self, plane: usize) -> (usize, usize) {
        if plane == 0 {
            (0, 0)
        } else {
            (self.subsampling_x as usize, self.subsampling_y as usize)
        }
    }
}

impl Default for Av1ColorConfig {
    fn default() -> Self {
        Self {
            bit_depth: Av1BitDepth::Bit8,
            mono_chrome: false,
            color_description_present: false,
            color_primaries: CicpColorPrimaries::Unspecified,
            transfer_characteristics: CicpTransferCharacteristics::Unspecified,
            matrix_coefficients: CicpMatrixCoefficients::Unspecified,
            color_range: false,
            subsampling_x: true,
            subsampling_y: true,
            chroma_sample_position: Av1ChromaSamplePosition::Unknown,
            separate_uv_delta_q: false,
        }
    }
}

/// AV1 `sequence_header_obu()`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.5.1", semantics = "6.4.1")]
#[wire(name = "sequence_header_obu")]
#[wire_scope(seq_bits)]
#[wire_scope(operating_point)]
#[wire_transient(timing_info_present_flag)]
#[wire_transient(num_units_in_display_tick)]
#[wire_transient(time_scale)]
#[wire_transient(equal_picture_interval)]
#[wire_transient(num_ticks_per_picture_minus_1)]
#[wire_transient(decoder_model_info_present_flag)]
#[wire_transient(buffer_delay_length_minus_1)]
#[wire_transient(num_units_in_decoding_tick)]
#[wire_transient(buffer_removal_time_length_minus_1)]
#[wire_transient(frame_presentation_time_length_minus_1)]
#[wire_transient(initial_display_delay_present_flag)]
#[wire_transient(operating_points_cnt_minus_1)]
#[wire_transient(operating_point_idc)]
#[wire_transient(decoder_model_present_for_this_op)]
#[wire_transient(decoder_buffer_delay)]
#[wire_transient(encoder_buffer_delay)]
#[wire_transient(low_delay_mode_flag)]
#[wire_transient(initial_display_delay_present_for_this_op)]
#[wire_transient(frame_width_bits_minus_1)]
#[wire_transient(frame_height_bits_minus_1)]
#[wire_transient(frame_id_numbers_present_flag)]
#[wire_transient(delta_frame_id_length_minus_2)]
#[wire_transient(additional_frame_id_length_minus_1)]
#[wire_transient(use_128x128_superblock)]
#[wire_transient(enable_filter_intra)]
#[wire_transient(enable_intra_edge_filter)]
#[wire_transient(enable_interintra_compound)]
#[wire_transient(enable_masked_compound)]
#[wire_transient(enable_warped_motion)]
#[wire_transient(enable_dual_filter)]
#[wire_transient(enable_order_hint)]
#[wire_transient(enable_jnt_comp)]
#[wire_transient(enable_ref_frame_mvs)]
#[wire_transient(seq_choose_screen_content_tools)]
#[wire_transient(seq_force_screen_content_tools)]
#[wire_transient(seq_choose_integer_mv)]
#[wire_transient(seq_force_integer_mv)]
#[wire_transient(order_hint_bits_minus_1)]
#[wire_transient(enable_superres)]
#[wire_transient(enable_cdef)]
#[wire_transient(enable_restoration)]
#[wire_transient(trailing_one_bit)]
#[wire_transient(trailing_zero_bit)]
#[wire_computed(
    resolution,
    doc = "Maximum coded dimensions in pixels, adding one to each of the two signaled maxima."
)]
pub struct Av1SequenceHeader {
    pub seq_profile: Av1Profile,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
    pub seq_level_idx_0: Av1Level,
    pub seq_tier_0: Av1Tier,
    pub initial_display_delay_minus_1_0: Option<Av1InitialDisplayDelay>,
    #[wire(rename = "max_frame_width_minus_1", unit = "px")]
    pub max_frame_width: NonZeroU32,
    #[wire(rename = "max_frame_height_minus_1", unit = "px")]
    pub max_frame_height: NonZeroU32,
    pub color_config: Av1ColorConfig,
    pub film_grain_params_present: bool,
    #[wire(skip)]
    pub tools: Av1SequenceTools,
}

fn dimension_width(maximum: NonZeroU32) -> u8 {
    (u32::BITS - (maximum.get() - 1).leading_zeros()).max(1) as u8
}

impl Av1SequenceHeader {
    pub(crate) fn dimension_bits(&self) -> Av1CodecResult<[u8; 2]> {
        let min = [self.max_frame_width, self.max_frame_height].map(dimension_width);
        let widths = self.tools.dimension_bits.unwrap_or(min);
        if widths
            .iter()
            .zip(min)
            .any(|(width, min)| !(min..=16).contains(width))
        {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "frame_size_bits",
                reason: "widths must represent the declared maxima in 1..=16 bits".to_owned(),
            });
        }
        Ok(widths)
    }

    pub fn from_obu(obu: &Av1Obu) -> Av1CodecResult<Self> {
        if obu.header.obu_type != Av1ObuType::SequenceHeader {
            return Err(Av1CodecError::UnexpectedObuType {
                expected: Av1ObuType::SequenceHeader,
                actual: obu.header.obu_type,
            });
        }
        Self::parse_payload(&obu.payload)
    }

    pub fn parse_payload(payload: &[u8]) -> Av1CodecResult<Self> {
        let mut br = MsbBitReader::new(payload);
        Self::decode_bits(&mut br)
    }

    pub fn decode_bits<C: BitCursor>(b: &mut C) -> Av1CodecResult<Self> {
        let f = &Self::F;
        let seq_profile = b.try_map_bits(f.seq_profile, 3, |v| Av1Profile::try_from_u8(v as u8))?;
        let still_picture = b.bit(f.still_picture)?;
        let reduced_still_picture_header =
            b.try_map_bit(f.reduced_still_picture_header, |reduced| {
                if !still_picture && reduced {
                    return Err(Av1CodecError::InvalidSequenceHeader {
                        context: "reduced_still_picture_header",
                        reason: "reduced_still_picture_header=1 requires still_picture=1"
                            .to_owned(),
                    });
                }
                Ok(reduced)
            })?;

        let mut tools = Av1SequenceTools::default();
        let mut seq_level_idx_0 = Av1Level::LEVEL_4_0;
        let mut seq_tier_0 = Av1Tier::Main;
        let mut initial_display_delay_minus_1_0 = None;

        if reduced_still_picture_header {
            seq_level_idx_0 = b.try_map_bits(f.seq_level_idx_0, 5, |v| {
                Ok::<_, Av1CodecError>(Av1Level::from_5bits(v as u8))
            })?;
        } else {
            if b.bit(f.timing_info_present_flag)? {
                let num_units_in_display_tick = b.u32_bits(f.num_units_in_display_tick, 32)?;
                let time_scale = b.u32_bits(f.time_scale, 32)?;
                let num_ticks_per_picture_minus_1 = if b.bit(f.equal_picture_interval)? {
                    Some(b.uvlc(f.num_ticks_per_picture_minus_1)?)
                } else {
                    None
                };
                let decoder_model = if b.bit(f.decoder_model_info_present_flag)? {
                    Some(Av1DecoderModel {
                        buffer_delay_length: b.u8_bits(f.buffer_delay_length_minus_1, 5)? + 1,
                        num_units_in_decoding_tick: b.u32_bits(f.num_units_in_decoding_tick, 32)?,
                        buffer_removal_time_length: b
                            .u8_bits(f.buffer_removal_time_length_minus_1, 5)?
                            + 1,
                        frame_presentation_time_length: b
                            .u8_bits(f.frame_presentation_time_length_minus_1, 5)?
                            + 1,
                    })
                } else {
                    None
                };
                tools.timing = Some(Av1TimingInfo {
                    num_units_in_display_tick,
                    time_scale,
                    num_ticks_per_picture_minus_1,
                    decoder_model,
                });
            }
            let model = tools.timing.and_then(|t| t.decoder_model);
            let initial_display_delay_present_flag = b.bit(f.initial_display_delay_present_flag)?;
            let operating_points_cnt_minus_1 = b.u8_bits(f.operating_points_cnt_minus_1, 5)?;
            for i in 0..=operating_points_cnt_minus_1 {
                let op =
                    b.scope_indexed(f.operating_point, u32::from(i), |ob| -> Av1CodecResult<_> {
                        let idc = ob.u16_bits(f.operating_point_idc, 12)?;
                        let level_idx = ob.try_map_bits(f.seq_level_idx_0, 5, |v| {
                            Ok::<_, Av1CodecError>(Av1Level::from_5bits(v as u8))
                        })?;
                        let tier = if level_idx.get() > 7 {
                            ob.try_map_bit(f.seq_tier_0, |high| {
                                Ok::<_, Av1CodecError>(Av1Tier::from_bool(high))
                            })?
                        } else {
                            Av1Tier::Main
                        };
                        let buffer_delay = if let Some(m) = model
                            && ob.bit(f.decoder_model_present_for_this_op)?
                        {
                            let bits = u32::from(m.buffer_delay_length);
                            Some(Av1BufferDelay {
                                decoder: ob.u32_bits(f.decoder_buffer_delay, bits)?,
                                encoder: ob.u32_bits(f.encoder_buffer_delay, bits)?,
                                low_delay_mode: ob.bit(f.low_delay_mode_flag)?,
                            })
                        } else {
                            None
                        };
                        let mut op_delay = None;
                        if initial_display_delay_present_flag
                            && ob.bit(f.initial_display_delay_present_for_this_op)?
                        {
                            op_delay = Some(ob.try_map_bits(
                                f.initial_display_delay_minus_1_0,
                                4,
                                |v| {
                                    Ok::<_, Av1CodecError>(
                                        Av1InitialDisplayDelay::from_4bits_minus_1(v as u8),
                                    )
                                },
                            )?);
                        }
                        Ok(Av1OperatingPoint {
                            idc,
                            level: level_idx,
                            tier,
                            buffer_delay,
                            initial_display_delay: op_delay,
                        })
                    })?;
                if i == 0 {
                    tools.operating_point_idc_0 = op.idc;
                    tools.buffer_delay_0 = op.buffer_delay;
                    seq_level_idx_0 = op.level;
                    seq_tier_0 = op.tier;
                    initial_display_delay_minus_1_0 = op.initial_display_delay;
                } else {
                    tools.additional_operating_points.push(op);
                }
            }
        }

        let frame_width_bits = u32::from(b.u8_bits(f.frame_width_bits_minus_1, 4)?) + 1;
        let frame_height_bits = u32::from(b.u8_bits(f.frame_height_bits_minus_1, 4)?) + 1;
        let max_frame_width = b.try_map_bits(f.max_frame_width, frame_width_bits, |v| {
            Ok::<_, Av1CodecError>(NonZeroU32::new((v as u32).saturating_add(1)).unwrap())
        })?;
        let max_frame_height = b.try_map_bits(f.max_frame_height, frame_height_bits, |v| {
            Ok::<_, Av1CodecError>(NonZeroU32::new((v as u32).saturating_add(1)).unwrap())
        })?;
        let widths = [frame_width_bits as u8, frame_height_bits as u8];
        if widths != [max_frame_width, max_frame_height].map(dimension_width) {
            tools.dimension_bits = Some(widths);
        }

        tools.read_tools(b, reduced_still_picture_header)?;

        let color_config = b.scope(f.color_config, |cb| {
            Self::parse_color_config_cursor(cb, seq_profile)
        })?;
        let film_grain_params_present = b.bit(f.film_grain_params_present)?;
        crate::obu::trailing_bits(b, f.trailing_one_bit, f.trailing_zero_bit)?;

        b.computed(f.resolution, || {
            (
                SyntaxValue::Text(Cow::Owned(format!("{max_frame_width}x{max_frame_height}"))),
                None,
            )
        });

        Ok(Self {
            seq_profile,
            still_picture,
            reduced_still_picture_header,
            seq_level_idx_0,
            seq_tier_0,
            initial_display_delay_minus_1_0,
            max_frame_width,
            max_frame_height,
            color_config,
            film_grain_params_present,
            tools,
        })
    }

    fn parse_color_config_cursor<C: BitCursor>(
        b: &mut C,
        seq_profile: Av1Profile,
    ) -> Av1CodecResult<Av1ColorConfig> {
        let cf = &Av1ColorConfig::F;
        let high_bitdepth = b.bit(cf.high_bitdepth)?;
        let bit_depth = if seq_profile == Av1Profile::Professional && high_bitdepth {
            if b.bit(cf.twelve_bit)? {
                Av1BitDepth::Bit12
            } else {
                Av1BitDepth::Bit10
            }
        } else if high_bitdepth {
            Av1BitDepth::Bit10
        } else {
            Av1BitDepth::Bit8
        };

        let mono_chrome = if seq_profile == Av1Profile::High {
            false
        } else {
            b.bit(cf.mono_chrome)?
        };

        let color_description_present = b.bit(cf.color_description_present)?;
        let (color_primaries, transfer_characteristics, matrix_coefficients) =
            if color_description_present {
                (
                    b.try_map_bits(cf.color_primaries, 8, |v| {
                        Ok::<_, Av1CodecError>(CicpColorPrimaries::try_from_u8(v as u8)?)
                    })?,
                    b.try_map_bits(cf.transfer_characteristics, 8, |v| {
                        Ok::<_, Av1CodecError>(CicpTransferCharacteristics::try_from_u8(v as u8)?)
                    })?,
                    b.try_map_bits(cf.matrix_coefficients, 8, |v| {
                        Ok::<_, Av1CodecError>(CicpMatrixCoefficients::try_from_u8(v as u8)?)
                    })?,
                )
            } else {
                (
                    CicpColorPrimaries::Unspecified,
                    CicpTransferCharacteristics::Unspecified,
                    CicpMatrixCoefficients::Unspecified,
                )
            };

        if mono_chrome {
            let color_range = b.bit(cf.color_range)?;
            return Ok(Av1ColorConfig {
                bit_depth,
                mono_chrome: true,
                color_description_present,
                color_primaries,
                transfer_characteristics,
                matrix_coefficients,
                color_range,
                subsampling_x: true,
                subsampling_y: true,
                chroma_sample_position: Av1ChromaSamplePosition::Unknown,
                separate_uv_delta_q: false,
            });
        }

        let (color_range, subsampling_x, subsampling_y, chroma_sample_position) = if color_primaries
            == CicpColorPrimaries::Bt709
            && transfer_characteristics == CicpTransferCharacteristics::Srgb
            && matrix_coefficients == CicpMatrixCoefficients::Identity
        {
            (true, false, false, Av1ChromaSamplePosition::Unknown)
        } else {
            let cr = b.bit(cf.color_range)?;
            let (sx, sy) = match seq_profile {
                Av1Profile::Main => (true, true),
                Av1Profile::High => (false, false),
                Av1Profile::Professional => {
                    if bit_depth == Av1BitDepth::Bit12 {
                        let sx = b.bit(cf.subsampling_x)?;
                        let sy = if sx { b.bit(cf.subsampling_y)? } else { false };
                        (sx, sy)
                    } else {
                        (true, false)
                    }
                }
            };
            let csp = if sx && sy {
                b.try_map_bits(cf.chroma_sample_position, 2, |v| {
                    Ok::<_, Av1CodecError>(Av1ChromaSamplePosition::from_2bits(v as u8))
                })?
            } else {
                Av1ChromaSamplePosition::Unknown
            };
            (cr, sx, sy, csp)
        };

        let separate_uv_delta_q = b.bit(cf.separate_uv_delta_q)?;

        Ok(Av1ColorConfig {
            bit_depth,
            mono_chrome: false,
            color_description_present,
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            color_range,
            subsampling_x,
            subsampling_y,
            chroma_sample_position,
            separate_uv_delta_q,
        })
    }

    /// Inspect a raw `OBU_SEQUENCE_HEADER` payload (without `obu_header()`/`obu_size`).
    #[inline]
    pub fn inspect_payload(payload: &[u8]) -> wire_codec::InspectReport<Self, Av1CodecError> {
        Self::inspect_slice(payload)
    }
}

impl WireInspect for Av1SequenceHeader {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let rem = c.remaining();
        c.msb_bits(Self::F.seq_bits, rem, Self::decode_bits)
    }
}

impl Av1SequenceHeader {
    /// Encode a minimal conformant `OBU_SEQUENCE_HEADER` matching this configuration.
    pub fn to_obu(&self) -> Av1CodecResult<Av1Obu> {
        if !self.still_picture && self.reduced_still_picture_header {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "reduced_still_picture_header",
                reason: "reduced_still_picture_header=1 requires still_picture=1".to_owned(),
            });
        }
        self.seq_level_idx_0.validate_tier(self.seq_tier_0)?;
        if self.max_frame_width.get() > 65_536 || self.max_frame_height.get() > 65_536 {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "max_frame_dimensions",
                reason: format!(
                    "{}x{} exceeds AV1 16-bit max_frame_width/height_minus_1 limit (65536)",
                    self.max_frame_width, self.max_frame_height
                ),
            });
        }
        let cc = &self.color_config;
        if cc.bit_depth == Av1BitDepth::Bit12 && self.seq_profile != Av1Profile::Professional {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "bit_depth",
                reason: format!(
                    "12-bit requires Professional profile (2), got {:?}",
                    self.seq_profile
                ),
            });
        }
        if cc.mono_chrome && self.seq_profile == Av1Profile::High {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "mono_chrome",
                reason: "High profile (1) does not allow mono_chrome=1".to_owned(),
            });
        }
        if !cc.valid_for_profile(self.seq_profile) {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "color_config",
                reason: "inconsistent profile, bit depth, matrix or chroma subsampling".to_owned(),
            });
        }
        let mut bw = MsbBitWriter::with_capacity(16);
        bw.write_bits(3, u64::from(self.seq_profile.as_u8()))?;
        bw.write_bit(self.still_picture);
        bw.write_bit(self.reduced_still_picture_header);

        self.write_operating_points(&mut bw)?;

        let w_minus_1 = self.max_frame_width.get() - 1;
        let h_minus_1 = self.max_frame_height.get() - 1;
        let [w_bits, h_bits] = self.dimension_bits()?.map(u32::from);
        bw.write_bits(4, u64::from(w_bits - 1))?;
        bw.write_bits(4, u64::from(h_bits - 1))?;
        bw.write_bits(w_bits, u64::from(w_minus_1))?;
        bw.write_bits(h_bits, u64::from(h_minus_1))?;

        self.tools
            .write_tools(&mut bw, self.reduced_still_picture_header)?;

        let cc = &self.color_config;
        bw.write_bit(cc.bit_depth.high_bitdepth());
        if self.seq_profile == Av1Profile::Professional && cc.bit_depth.high_bitdepth() {
            bw.write_bit(cc.bit_depth.twelve_bit());
        }
        if self.seq_profile != Av1Profile::High {
            bw.write_bit(cc.mono_chrome);
        }
        bw.write_bit(cc.color_description_present);
        if cc.color_description_present {
            bw.write_bits(8, u64::from(cc.color_primaries.as_u8()))?;
            bw.write_bits(8, u64::from(cc.transfer_characteristics.as_u8()))?;
            bw.write_bits(8, u64::from(cc.matrix_coefficients.as_u8()))?;
        }
        if cc.mono_chrome {
            bw.write_bit(cc.color_range);
        } else {
            if !cc.is_srgb_identity() {
                bw.write_bit(cc.color_range);
                if self.seq_profile == Av1Profile::Professional
                    && cc.bit_depth == Av1BitDepth::Bit12
                {
                    bw.write_bit(cc.subsampling_x);
                    if cc.subsampling_x {
                        bw.write_bit(cc.subsampling_y);
                    }
                }
                if cc.subsampling_x && cc.subsampling_y {
                    bw.write_bits(2, u64::from(cc.chroma_sample_position.as_u8()))?;
                }
            }
            bw.write_bit(cc.separate_uv_delta_q);
        }
        bw.write_bit(self.film_grain_params_present);
        // AV1 §5.3.4 trailing_bits(): trailing_one_bit (1) + zero alignment bits
        bw.write_rbsp_trailing_bits();

        Ok(Av1Obu::new(Av1ObuType::SequenceHeader, bw.into_bytes()))
    }
}

impl TryFrom<&Av1Obu> for Av1SequenceHeader {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(obu: &Av1Obu) -> Result<Self, Self::Error> {
        Self::from_obu(obu)
    }
}

impl TryFrom<Av1Obu> for Av1SequenceHeader {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(obu: Av1Obu) -> Result<Self, Self::Error> {
        Self::from_obu(&obu)
    }
}

impl TryFrom<&Av1SequenceHeader> for Av1Obu {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(seq: &Av1SequenceHeader) -> Result<Self, Self::Error> {
        seq.to_obu()
    }
}

impl TryFrom<Av1SequenceHeader> for Av1Obu {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(seq: Av1SequenceHeader) -> Result<Self, Self::Error> {
        seq.to_obu()
    }
}

/// Summary extracted by scanning an AV1 Temporal Unit's OBUs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Av1TemporalUnitInfo {
    pub sequence_header: Option<Av1SequenceHeader>,
    pub sequence_header_obu: Option<Av1Obu>,
    pub is_keyframe: bool,
    pub frame_count: u32,
}

/// Check whether an `OBU_FRAME` or `OBU_FRAME_HEADER` payload starts with `KEY_FRAME`
/// and displays it. Only a shown KEY_FRAME resets all slots (AV1 §5.9.2).
pub fn is_av1_frame_obu_keyframe(payload: &[u8], reduced_still_picture_header: bool) -> bool {
    crate::frame::is_shown_key(payload, reduced_still_picture_header)
}

/// Sequence state for incremental keyframe detection across packet boundaries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Av1SequenceState {
    reduced_still_picture_header: bool,
    needs_sequence: bool,
}

impl Av1SequenceState {
    /// An ambiguous replacement never changes the last committed mode. It
    /// suspends use of that mode until a new, valid sequence is observed.
    pub fn invalidate(&mut self) {
        self.needs_sequence = true;
    }

    pub fn install(&mut self, header: &Av1SequenceHeader) {
        self.reduced_still_picture_header = header.reduced_still_picture_header;
        self.needs_sequence = false;
    }

    pub fn needs_sequence(&self) -> bool {
        self.needs_sequence
    }

    pub fn observe(&mut self, obu: &Av1Obu) -> Av1CodecResult<bool> {
        let mut info = Av1TemporalUnitInfo::default();
        if let Err(err) = info.observe(self, obu, || Av1SequenceHeader::from_obu(obu)) {
            self.invalidate();
            return Err(err);
        }
        Ok(info.is_keyframe)
    }
}

impl Av1TemporalUnitInfo {
    pub(crate) fn observe(
        &mut self,
        state: &mut Av1SequenceState,
        obu: &Av1Obu,
        sequence: impl FnOnce() -> Av1CodecResult<Av1SequenceHeader>,
    ) -> Av1CodecResult<()> {
        match obu.header.obu_type {
            Av1ObuType::SequenceHeader => {
                let parsed = sequence()?;
                state.install(&parsed);
                self.sequence_header = Some(parsed);
                self.sequence_header_obu = Some(obu.clone());
            }
            Av1ObuType::Frame | Av1ObuType::FrameHeader => {
                if self.frame_count == 0 {
                    self.is_keyframe = !state.needs_sequence
                        && is_av1_frame_obu_keyframe(
                            &obu.payload,
                            state.reduced_still_picture_header,
                        );
                }
                self.frame_count += 1;
            }
            _ => {}
        }
        Ok(())
    }
}

/// Inspect a complete temporal unit. A malformed in-band header invalidates
/// the unit even when an earlier header was valid.
pub fn inspect_av1_obus(obus: &[Av1Obu]) -> Av1CodecResult<Av1TemporalUnitInfo> {
    Av1ObuStream::check_count(obus.len())?;
    let mut info = Av1TemporalUnitInfo::default();
    let mut state = Av1SequenceState::default();
    for (index, obu) in obus.iter().enumerate() {
        info.observe(&mut state, obu, || Av1SequenceHeader::from_obu(obu))
            .ctx(Av1CodecError::StreamObu, |error| {
                frame!("av1.inspect_obu", index).with_reason(error.diagnostic())
            })?;
    }
    Ok(info)
}

/// Inspect a raw low-overhead AV1 OBU sample (`Bytes`) for `SequenceHeader` and `KEY_FRAME`.
pub fn inspect_av1_sample(sample: Bytes) -> Av1CodecResult<Av1TemporalUnitInfo> {
    Ok(Av1ObuStream::decode_exact(sample)?.info)
}
