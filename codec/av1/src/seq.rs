//! AV1 Bitstream Specification v1.0.0 §5.5.1 `sequence_header_obu()`, §5.5.2 `color_config()`,
//! and §5.9.2 Temporal Unit keyframe inspection.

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

/// Parsed AV1 §5.5.2 `color_config()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "color_config")]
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

/// Parsed AV1 §5.5.1 `sequence_header_obu()`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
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
#[wire_computed(resolution, doc = "Maximum coded frame resolution")]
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
}

impl Av1SequenceHeader {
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

        let mut seq_level_idx_0 = Av1Level::LEVEL_4_0;
        let mut seq_tier_0 = Av1Tier::Main;
        let mut initial_display_delay_minus_1_0 = None;

        if reduced_still_picture_header {
            seq_level_idx_0 = b.try_map_bits(f.seq_level_idx_0, 5, |v| {
                Ok::<_, Av1CodecError>(Av1Level::from_5bits(v as u8))
            })?;
        } else {
            let timing_info_present_flag = b.bit(f.timing_info_present_flag)?;
            let mut decoder_model_info_present_flag = false;
            let mut buffer_delay_length = 0u32;
            if timing_info_present_flag {
                let _num_units_in_display_tick = b.u32_bits(f.num_units_in_display_tick, 32)?;
                let _time_scale = b.u32_bits(f.time_scale, 32)?;
                if b.bit(f.equal_picture_interval)? {
                    let _num_ticks_per_picture_minus_1 = b.uvlc(f.num_ticks_per_picture_minus_1)?;
                }
                decoder_model_info_present_flag = b.bit(f.decoder_model_info_present_flag)?;
                if decoder_model_info_present_flag {
                    buffer_delay_length =
                        u32::from(b.u8_bits(f.buffer_delay_length_minus_1, 5)?) + 1;
                    let _num_units_in_decoding_tick =
                        b.u32_bits(f.num_units_in_decoding_tick, 32)?;
                    let _buffer_removal_time_length_minus_1 =
                        b.u8_bits(f.buffer_removal_time_length_minus_1, 5)?;
                    let _frame_presentation_time_length_minus_1 =
                        b.u8_bits(f.frame_presentation_time_length_minus_1, 5)?;
                }
            }

            let initial_display_delay_present_flag = b.bit(f.initial_display_delay_present_flag)?;
            let operating_points_cnt_minus_1 = b.u8_bits(f.operating_points_cnt_minus_1, 5)?;
            for i in 0..=operating_points_cnt_minus_1 {
                let (level_idx, tier, op_delay) =
                    b.scope_indexed(f.operating_point, u32::from(i), |ob| -> Av1CodecResult<_> {
                        let _operating_point_idc = ob.u16_bits(f.operating_point_idc, 12)?;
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
                        if decoder_model_info_present_flag
                            && ob.bit(f.decoder_model_present_for_this_op)?
                        {
                            let _decoder_buffer_delay =
                                ob.bits(f.decoder_buffer_delay, buffer_delay_length)?;
                            let _encoder_buffer_delay =
                                ob.bits(f.encoder_buffer_delay, buffer_delay_length)?;
                            let _low_delay_mode_flag = ob.bit(f.low_delay_mode_flag)?;
                        }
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
                        Ok((level_idx, tier, op_delay))
                    })?;
                if i == 0 {
                    seq_level_idx_0 = level_idx;
                    seq_tier_0 = tier;
                    initial_display_delay_minus_1_0 = op_delay;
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

        if !reduced_still_picture_header && b.bit(f.frame_id_numbers_present_flag)? {
            let _delta_frame_id_length_minus_2 = b.u8_bits(f.delta_frame_id_length_minus_2, 4)?;
            let _additional_frame_id_length_minus_1 =
                b.u8_bits(f.additional_frame_id_length_minus_1, 3)?;
        }

        let _use_128x128_superblock = b.bit(f.use_128x128_superblock)?;
        let _enable_filter_intra = b.bit(f.enable_filter_intra)?;
        let _enable_intra_edge_filter = b.bit(f.enable_intra_edge_filter)?;

        if !reduced_still_picture_header {
            let _enable_interintra_compound = b.bit(f.enable_interintra_compound)?;
            let _enable_masked_compound = b.bit(f.enable_masked_compound)?;
            let _enable_warped_motion = b.bit(f.enable_warped_motion)?;
            let _enable_dual_filter = b.bit(f.enable_dual_filter)?;
            let enable_order_hint = b.bit(f.enable_order_hint)?;
            if enable_order_hint {
                let _enable_jnt_comp = b.bit(f.enable_jnt_comp)?;
                let _enable_ref_frame_mvs = b.bit(f.enable_ref_frame_mvs)?;
            }
            let seq_choose_screen_content_tools = b.bit(f.seq_choose_screen_content_tools)?;
            let seq_force_screen_content_tools = if seq_choose_screen_content_tools {
                2u8
            } else {
                u8::from(b.bit(f.seq_force_screen_content_tools)?)
            };
            if seq_force_screen_content_tools > 0 {
                let seq_choose_integer_mv = b.bit(f.seq_choose_integer_mv)?;
                if !seq_choose_integer_mv {
                    let _seq_force_integer_mv = b.bit(f.seq_force_integer_mv)?;
                }
            }
            if enable_order_hint {
                let _order_hint_bits_minus_1 = b.u8_bits(f.order_hint_bits_minus_1, 3)?;
            }
        }

        let _enable_superres = b.bit(f.enable_superres)?;
        let _enable_cdef = b.bit(f.enable_cdef)?;
        let _enable_restoration = b.bit(f.enable_restoration)?;

        let color_config = b.scope(f.color_config, |cb| {
            Self::parse_color_config_cursor(cb, seq_profile)
        })?;
        let film_grain_params_present = b.bit(f.film_grain_params_present)?;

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
        let mut bw = MsbBitWriter::with_capacity(16);
        bw.write_bits(3, u64::from(self.seq_profile.as_u8()))?;
        bw.write_bit(self.still_picture);
        bw.write_bit(self.reduced_still_picture_header);

        if self.reduced_still_picture_header {
            bw.write_bits(5, u64::from(self.seq_level_idx_0.get()))?;
        } else {
            bw.write_bit(false); // timing_info_present_flag = 0
            if let Some(delay) = self.initial_display_delay_minus_1_0 {
                bw.write_bit(true); // initial_display_delay_present_flag = 1
                bw.write_bits(5, 0)?; // operating_points_cnt_minus_1 = 0
                bw.write_bits(12, 0)?; // operating_point_idc[0] = 0
                bw.write_bits(5, u64::from(self.seq_level_idx_0.get()))?;
                if self.seq_level_idx_0.allows_high_tier() {
                    bw.write_bit(self.seq_tier_0.is_high());
                }
                bw.write_bit(true); // initial_display_delay_present_for_this_op[0] = 1
                bw.write_bits(4, u64::from(delay.minus_1()))?;
            } else {
                bw.write_bit(false); // initial_display_delay_present_flag = 0
                bw.write_bits(5, 0)?; // operating_points_cnt_minus_1 = 0
                bw.write_bits(12, 0)?; // operating_point_idc[0] = 0
                bw.write_bits(5, u64::from(self.seq_level_idx_0.get()))?;
                if self.seq_level_idx_0.allows_high_tier() {
                    bw.write_bit(self.seq_tier_0.is_high());
                }
            }
        }

        let w_minus_1 = self.max_frame_width.get() - 1;
        let h_minus_1 = self.max_frame_height.get() - 1;
        let w_bits = (32 - w_minus_1.leading_zeros()).clamp(1, 16);
        let h_bits = (32 - h_minus_1.leading_zeros()).clamp(1, 16);
        bw.write_bits(4, u64::from(w_bits - 1))?;
        bw.write_bits(4, u64::from(h_bits - 1))?;
        bw.write_bits(w_bits, u64::from(w_minus_1))?;
        bw.write_bits(h_bits, u64::from(h_minus_1))?;

        if !self.reduced_still_picture_header {
            bw.write_bit(false); // frame_id_numbers_present_flag = 0
        }
        bw.write_bit(false); // use_128x128_superblock = 0
        bw.write_bit(false); // enable_filter_intra = 0
        bw.write_bit(false); // enable_intra_edge_filter = 0

        if !self.reduced_still_picture_header {
            bw.write_bit(false); // enable_interintra_compound = 0
            bw.write_bit(false); // enable_masked_compound = 0
            bw.write_bit(false); // enable_warped_motion = 0
            bw.write_bit(false); // enable_dual_filter = 0
            bw.write_bit(false); // enable_order_hint = 0
            bw.write_bit(false); // seq_choose_screen_content_tools = 0
            bw.write_bit(false); // seq_force_screen_content_tools = 0
        }

        bw.write_bit(false); // enable_superres = 0
        bw.write_bit(false); // enable_cdef = 0
        bw.write_bit(false); // enable_restoration = 0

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
            let is_srgb_identity = cc.color_primaries == CicpColorPrimaries::Bt709
                && cc.transfer_characteristics == CicpTransferCharacteristics::Srgb
                && cc.matrix_coefficients == CicpMatrixCoefficients::Identity;
            if !is_srgb_identity {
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
}

/// Check whether an `OBU_FRAME` or `OBU_FRAME_HEADER` payload starts with `KEY_FRAME`
/// per AV1 §5.9.2 (`reduced_still_picture_header || (show_existing_frame == 0 && frame_type == 0)`).
pub fn is_av1_frame_obu_keyframe(payload: &[u8], reduced_still_picture_header: bool) -> bool {
    if reduced_still_picture_header {
        return !payload.is_empty();
    }
    let Some(&first_byte) = payload.first() else {
        return false;
    };
    // MSB bit 7 = show_existing_frame (must be 0); bits 6..5 = frame_type (must be 00 = KEY_FRAME)
    (first_byte & 0xE0) == 0
}

/// Sequence state for incremental keyframe detection across packet boundaries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Av1SequenceState {
    reduced_still_picture_header: bool,
}

impl Av1SequenceState {
    /// Consume one OBU in bitstream order. A malformed sequence header clears
    /// the previous still-picture mode so it cannot mark later frames as key.
    pub fn is_keyframe(&mut self, obu: &Av1Obu) -> bool {
        match obu.header.obu_type {
            Av1ObuType::SequenceHeader => {
                self.reduced_still_picture_header =
                    Av1SequenceHeader::from_obu(obu).is_ok_and(|s| s.reduced_still_picture_header);
                false
            }
            Av1ObuType::Frame | Av1ObuType::FrameHeader => {
                is_av1_frame_obu_keyframe(&obu.payload, self.reduced_still_picture_header)
            }
            _ => false,
        }
    }
}

impl Av1TemporalUnitInfo {
    pub(crate) fn observe(
        &mut self,
        obu: &Av1Obu,
        sequence: impl FnOnce() -> Av1CodecResult<Av1SequenceHeader>,
    ) -> Av1CodecResult<()> {
        match obu.header.obu_type {
            Av1ObuType::SequenceHeader => {
                self.sequence_header = Some(sequence()?);
                self.sequence_header_obu = Some(obu.clone());
            }
            Av1ObuType::Frame | Av1ObuType::FrameHeader => {
                let reduced = self
                    .sequence_header
                    .as_ref()
                    .is_some_and(|s| s.reduced_still_picture_header);
                self.is_keyframe |= is_av1_frame_obu_keyframe(&obu.payload, reduced);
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
    for (index, obu) in obus.iter().enumerate() {
        info.observe(obu, || Av1SequenceHeader::from_obu(obu))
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
