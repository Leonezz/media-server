//! ITU-T H.265 §7.3.2.1 `VPS` ([`HevcVps`]), §7.3.2.2 `SPS` ([`HevcSps`]), and §7.3.2.3 `PPS` ([`HevcPps`]).

use std::{borrow::Cow, num::NonZeroU32};

use wire_codec::{
    BitCursor, BitWrite, ByteCursor, InspectLabel, MsbBitWriter, RbspBitReader, StructSchema,
    SyntaxValue, WireInspect, WireSchema,
};

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
    ptl::{HevcProfileTierLevel, HevcRbspProfileTierLevel, HevcSubLayerCountMinus1},
    slice::{SlicePps, SliceSps},
};

/// Validated 4-bit ITU-T H.265 `vps_video_parameter_set_id` (`0..=15`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcVpsId(u8);

impl HevcVpsId {
    pub const ZERO: Self = Self(0);

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        if val > 15 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "vps_video_parameter_set_id",
                reason: format!("{val} > 15"),
            });
        }
        Ok(Self(val))
    }

    pub fn try_from_u64(val: u64) -> HevcCodecResult<Self> {
        if val > 15 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "vps_video_parameter_set_id",
                reason: format!("{val} > 15"),
            });
        }
        Ok(Self(val as u8))
    }

    #[inline]
    pub const fn from_4bits(val: u8) -> Self {
        Self(val & 0x0F)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for HevcVpsId {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl TryFrom<u64> for HevcVpsId {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::try_from_u64(value)
    }
}

impl From<HevcVpsId> for u8 {
    #[inline]
    fn from(id: HevcVpsId) -> Self {
        id.0
    }
}

impl InspectLabel for HevcVpsId {}

/// Validated 4-bit ITU-T H.265 `sps_seq_parameter_set_id` (`0..=15`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcSpsId(u8);

impl HevcSpsId {
    pub const ZERO: Self = Self(0);

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        Self::try_from_u64(u64::from(val))
    }

    pub fn try_from_u64(val: u64) -> HevcCodecResult<Self> {
        if val > 15 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "sps_seq_parameter_set_id",
                reason: format!("{val} > 15"),
            });
        }
        Ok(Self(val as u8))
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for HevcSpsId {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl TryFrom<u64> for HevcSpsId {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::try_from_u64(value)
    }
}

impl From<HevcSpsId> for u8 {
    #[inline]
    fn from(id: HevcSpsId) -> Self {
        id.0
    }
}

impl InspectLabel for HevcSpsId {}

/// Validated 6-bit ITU-T H.265 `pps_pic_parameter_set_id` (`0..=63`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcPpsId(u8);

impl HevcPpsId {
    pub const ZERO: Self = Self(0);

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        Self::try_from_u64(u64::from(val))
    }

    pub fn try_from_u64(val: u64) -> HevcCodecResult<Self> {
        if val > 63 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "pps_pic_parameter_set_id",
                reason: format!("{val} > 63"),
            });
        }
        Ok(Self(val as u8))
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for HevcPpsId {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl TryFrom<u64> for HevcPpsId {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::try_from_u64(value)
    }
}

impl From<HevcPpsId> for u8 {
    #[inline]
    fn from(id: HevcPpsId) -> Self {
        id.0
    }
}

impl InspectLabel for HevcPpsId {}

/// Validated 6-bit ITU-T H.265 `vps_max_layers_minus1` (`0..=63`, §7.4.3.1).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcMaxLayersMinus1(u8);

impl HevcMaxLayersMinus1 {
    pub const ZERO: Self = Self(0);

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        if val > 63 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "vps_max_layers_minus1",
                reason: format!("{val} > 63"),
            });
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn from_6bits(val: u8) -> Self {
        Self(val & 0x3F)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for HevcMaxLayersMinus1 {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<HevcMaxLayersMinus1> for u8 {
    #[inline]
    fn from(val: HevcMaxLayersMinus1) -> Self {
        val.0
    }
}

impl InspectLabel for HevcMaxLayersMinus1 {}

/// Validated ITU-T H.265 §7.4.3.2.1 sample bit depth (`8..=16`, `bit_depth_minus8` in `0..=8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcBitDepth(u8);

impl Default for HevcBitDepth {
    fn default() -> Self {
        Self::BIT8
    }
}

impl HevcBitDepth {
    pub const BIT8: Self = Self(8);
    pub const BIT10: Self = Self(10);
    pub const BIT12: Self = Self(12);

    pub fn try_new(bits: u8) -> HevcCodecResult<Self> {
        if !(8..=16).contains(&bits) {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "bit_depth",
                reason: format!("{bits} outside normative range 8..=16"),
            });
        }
        Ok(Self(bits))
    }

    pub fn try_from_minus8(m8: u64) -> HevcCodecResult<Self> {
        if m8 > 8 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "bit_depth_minus8",
                reason: format!("{m8} > 8"),
            });
        }
        Ok(Self((m8 as u8) + 8))
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }

    #[inline]
    pub const fn minus8(self) -> u8 {
        self.0 - 8
    }
}

impl InspectLabel for HevcBitDepth {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!("{}-bit", self.0)))
    }
}

/// Validated 3-bit ITU-T H.265 PPS `num_extra_slice_header_bits` (`0..=7`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcExtraSliceHeaderBits(u8);

impl HevcExtraSliceHeaderBits {
    pub const ZERO: Self = Self(0);

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        if val > 7 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "num_extra_slice_header_bits",
                reason: format!("{val} > 7"),
            });
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn from_3bits(val: u8) -> Self {
        Self(val & 0x07)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for HevcExtraSliceHeaderBits {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<HevcExtraSliceHeaderBits> for u8 {
    #[inline]
    fn from(bits: HevcExtraSliceHeaderBits) -> Self {
        bits.0
    }
}

impl InspectLabel for HevcExtraSliceHeaderBits {}

/// ITU-T H.265 Table 6-1 `chroma_format_idc` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "hevc.chroma_format_idc", spec = media_standards::H265_V10, clause = "Table 6-1")]
pub enum HevcChromaFormatIdc {
    /// Monochrome sampling with only a luma array.
    #[inspect(label = "4:0:0 (Monochrome)")]
    Monochrome = 0,
    /// Chroma arrays have half the luma width and half the luma height.
    #[default]
    #[inspect(label = "4:2:0")]
    Chroma420 = 1,
    /// Chroma arrays have half the luma width and the full luma height.
    #[inspect(label = "4:2:2")]
    Chroma422 = 2,
    /// All three arrays have the same resolution and may be coded as separate planes.
    #[inspect(label = "4:4:4")]
    Chroma444 = 3,
}

impl HevcChromaFormatIdc {
    pub fn try_from_u8(val: u8) -> HevcCodecResult<Self> {
        Self::try_from_u64(u64::from(val))
    }

    pub fn try_from_u64(val: u64) -> HevcCodecResult<Self> {
        match val {
            v if v == Self::Monochrome as u64 => Ok(Self::Monochrome),
            v if v == Self::Chroma420 as u64 => Ok(Self::Chroma420),
            v if v == Self::Chroma422 as u64 => Ok(Self::Chroma422),
            v if v == Self::Chroma444 as u64 => Ok(Self::Chroma444),
            other => Err(HevcCodecError::InvalidParameterSet {
                context: "SPS chroma_format_idc",
                reason: format!("value {other} out of range 0..=3"),
            }),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// `(SubWidthC, SubHeightC)` per ITU-T H.265 Table 6-1.
    #[inline]
    pub const fn sub_width_height_c(self, separate_colour_plane_flag: bool) -> (u32, u32) {
        if separate_colour_plane_flag {
            return (1, 1);
        }
        match self {
            Self::Monochrome | Self::Chroma444 => (1, 1),
            Self::Chroma420 => (2, 2),
            Self::Chroma422 => (2, 1),
        }
    }
}

impl TryFrom<u8> for HevcChromaFormatIdc {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl TryFrom<u64> for HevcChromaFormatIdc {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::try_from_u64(value)
    }
}

impl From<HevcChromaFormatIdc> for u8 {
    #[inline]
    fn from(chroma: HevcChromaFormatIdc) -> Self {
        chroma.as_u8()
    }
}

/// HEVC `conformance_window` cropping offsets (in chroma-subsampled units).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "conformance_window", spec = media_standards::H265_V10, syntax = "7.3.2.2.1")]
pub struct HevcConformanceWindow {
    /// Left conformance cropping offset in SubWidthC luma-sample units (ue(v)).
    #[wire(domain = Numeric, rename = "conf_win_left_offset")]
    pub left_offset: u32,
    /// Right conformance cropping offset in SubWidthC luma-sample units (ue(v)).
    #[wire(domain = Numeric, rename = "conf_win_right_offset")]
    pub right_offset: u32,
    /// Top conformance cropping offset in SubHeightC luma-sample units (ue(v)).
    #[wire(domain = Numeric, rename = "conf_win_top_offset")]
    pub top_offset: u32,
    /// Bottom conformance cropping offset in SubHeightC luma-sample units (ue(v)).
    #[wire(domain = Numeric, rename = "conf_win_bottom_offset")]
    pub bottom_offset: u32,
}

/// HEVC Video Parameter Set (`VPS_NUT`, type `32`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "hevc_vps_nalu", spec = media_standards::H265_V10, syntax = "7.3.2.1")]
#[wire_scope(
    vps_rbsp,
    doc = "RBSP bit payload of the VPS NAL unit after the 2-byte NAL header."
)]
#[wire_transient(
    vps_reserved_0xffff_16bits,
    domain = Reserved,
    hex,
    doc = "Reserved 16-bit marker preceding profile_tier_level, written as 0xFFFF."
)]
#[wire_transient(
    vps_max_sub_layers_minus1,
    domain = Numeric,
    doc = "Number of temporal layer slots in profile_tier_level (0..=6)."
)]
pub struct HevcVps {
    /// 4-bit VPS identifier (0..=15) referenced by SPSs and SEI messages.
    #[wire(domain = Identifier, rename = "vps_video_parameter_set_id")]
    pub vps_id: HevcVpsId,
    /// Describes the base layer as internal (1) or external (0), even when vps_base_layer_available_flag is zero.
    #[wire(domain = Flag, rename = "vps_base_layer_internal_flag")]
    pub base_layer_internal_flag: bool,
    /// 1-bit flag indicating whether the base layer is available for decoding (1) or absent (0).
    #[wire(domain = Flag, rename = "vps_base_layer_available_flag")]
    pub base_layer_available_flag: bool,
    /// Maximum number of layers in a coded video sequence minus one. The six-bit value 63 is reserved.
    #[wire(domain = Numeric, rename = "vps_max_layers_minus1")]
    pub max_layers_minus1: HevcMaxLayersMinus1,
    /// 1-bit flag indicating whether temporal sub-layer inter prediction is strictly nested for unrestricted upswitching.
    #[wire(domain = Flag, rename = "vps_temporal_id_nesting_flag")]
    pub temporal_id_nesting_flag: bool,
    /// General and optional per-sub-layer profile, tier, and level syntax for the coded video sequence.
    #[wire(domain = Structure)]
    pub profile_tier_level: HevcRbspProfileTierLevel,
}

impl Default for HevcVps {
    fn default() -> Self {
        Self {
            vps_id: HevcVpsId::ZERO,
            base_layer_internal_flag: true,
            base_layer_available_flag: true,
            max_layers_minus1: HevcMaxLayersMinus1::ZERO,
            temporal_id_nesting_flag: true,
            profile_tier_level: HevcRbspProfileTierLevel::default(),
        }
    }
}

impl HevcVps {
    pub fn max_sub_layers_minus1(&self) -> HevcSubLayerCountMinus1 {
        self.profile_tier_level.max_sub_layers_minus1()
    }

    pub fn from_nalu(nalu: &HevcNalUnit) -> HevcCodecResult<Self> {
        if nalu.header.nal_unit_type != HevcNaluType::VpsNut {
            return Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::VpsNut,
                actual: nalu.header.nal_unit_type,
            });
        }
        let mut br = RbspBitReader::new(&nalu.payload);
        Self::decode_rbsp(&mut br)
    }

    pub fn decode_rbsp<C: BitCursor>(b: &mut C) -> HevcCodecResult<Self> {
        let f = &Self::F;
        let vps_id = b.try_map_bits(f.vps_id, 4, |v| {
            Ok::<_, HevcCodecError>(HevcVpsId::from_4bits(v as u8))
        })?;
        let base_layer_internal_flag = b.bit(f.base_layer_internal_flag)?;
        let base_layer_available_flag = b.bit(f.base_layer_available_flag)?;
        let max_layers_minus1 = b.try_map_bits(f.max_layers_minus1, 6, |v| {
            Ok::<_, HevcCodecError>(HevcMaxLayersMinus1::from_6bits(v as u8))
        })?;
        let max_sub_layers_minus1 = b.try_map_bits(f.vps_max_sub_layers_minus1, 3, |v| {
            HevcSubLayerCountMinus1::try_new(v as u8)
        })?;
        let temporal_id_nesting_flag = b.bit(f.temporal_id_nesting_flag)?;
        b.try_map_bits(f.vps_reserved_0xffff_16bits, 16, |value| {
            if value == u64::from(u16::MAX) {
                Ok(())
            } else {
                Err(HevcCodecError::InvalidParameterSet {
                    context: "vps_reserved_0xffff_16bits",
                    reason: "expected all one bits".into(),
                })
            }
        })?;
        let profile_tier_level = b.scope(f.profile_tier_level, |pb| {
            HevcRbspProfileTierLevel::decode_rbsp(pb, max_sub_layers_minus1)
        })?;
        Ok(Self {
            vps_id,
            base_layer_internal_flag,
            base_layer_available_flag,
            max_layers_minus1,
            temporal_id_nesting_flag,
            profile_tier_level,
        })
    }

    /// Encode a minimal valid ITU-T H.265 `VPS` NAL unit (EBSP-escaped, infallible).
    pub fn to_nalu(&self) -> HevcNalUnit {
        let mut bw = MsbBitWriter::with_capacity(24);
        bw.write_bits(4, u64::from(self.vps_id.get()))
            .expect("4-bit vps_id");
        bw.write_bit(self.base_layer_internal_flag);
        bw.write_bit(self.base_layer_available_flag);
        bw.write_bits(6, u64::from(self.max_layers_minus1.get()))
            .expect("6-bit max_layers_minus1");
        bw.write_bits(3, u64::from(self.max_sub_layers_minus1().get()))
            .expect("3-bit max_sub_layers_minus1");
        bw.write_bit(self.temporal_id_nesting_flag);
        bw.write_bits(16, 0xFFFF).expect("16-bit reserved_ffff");
        self.profile_tier_level.write_rbsp(&mut bw);
        bw.write_bit(false);
        bw.write_ue(1).expect("ue(1)");
        bw.write_ue(0).expect("ue(0)");
        bw.write_ue(0).expect("ue(0)");
        bw.write_bits(6, 0).expect("6-bit max_layer_id");
        bw.write_ue(0).expect("ue(0)");
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_rbsp_trailing_bits();
        HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::VpsNut),
            bw.into_ebsp_bytes(),
        )
    }
}

impl WireInspect for HevcVps {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let header = HevcNaluHeader::decode_wire(c)?;
        if header.nal_unit_type != HevcNaluType::VpsNut {
            return Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::VpsNut,
                actual: header.nal_unit_type,
            });
        }
        let rem = c.remaining();
        c.rbsp_bits(Self::F.vps_rbsp, rem, Self::decode_rbsp)
    }
}

impl TryFrom<&HevcNalUnit> for HevcVps {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(nalu: &HevcNalUnit) -> Result<Self, Self::Error> {
        Self::from_nalu(nalu)
    }
}

impl TryFrom<HevcNalUnit> for HevcVps {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(nalu: HevcNalUnit) -> Result<Self, Self::Error> {
        Self::from_nalu(&nalu)
    }
}

impl From<&HevcVps> for HevcNalUnit {
    #[inline]
    fn from(vps: &HevcVps) -> Self {
        vps.to_nalu()
    }
}

impl From<HevcVps> for HevcNalUnit {
    #[inline]
    fn from(vps: HevcVps) -> Self {
        vps.to_nalu()
    }
}

/// HEVC Sequence Parameter Set (`SPS_NUT`, type `33`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "hevc_sps_nalu", spec = media_standards::H265_V10, syntax = "7.3.2.2.1")]
#[wire_scope(
    sps_rbsp,
    doc = "RBSP bit payload of the SPS NAL unit after the 2-byte NAL header."
)]
#[wire_transient(
    log2_max_pic_order_cnt_lsb_minus4,
    domain = Numeric,
    doc = "Unsigned Exp-Golomb code (0..=12) giving the bit width of slice_pic_order_cnt_lsb minus 4 (4..=16 bits, MaxPicOrderCntLsb = 1 << (value + 4))."
)]
#[wire_transient(
    sps_sub_layer_ordering_info_present_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether DPB ordering info is present for every temporal sub-layer (1) or only for the highest sub-layer (0)."
)]
#[wire_scope(
    sub_layer_ordering,
    doc = "Per-sub-layer DPB ordering parameters indexed by temporal sub-layer ID (0..=max when all sub-layers are signaled, or only max otherwise)."
)]
#[wire_transient(
    sps_max_dec_pic_buffering_minus1,
    domain = Numeric,
    doc = "Maximum required decoded picture buffer size minus 1 (ue(v), 0..=15, DPB capacity = value + 1 pictures) for this sub-layer."
)]
#[wire_transient(
    sps_max_num_reorder_pics,
    domain = Numeric,
    doc = "Maximum number of pictures reordered between decoding and output order (ue(v), 0..=sps_max_dec_pic_buffering_minus1) for this sub-layer."
)]
#[wire_transient(
    sps_max_latency_increase_plus1,
    domain = Numeric,
    doc = "Maximum output latency increase above sps_max_num_reorder_pics plus 1 (ue(v)). 0 means no explicit latency limit."
)]
#[wire_transient(
    log2_min_luma_coding_block_size_minus3,
    domain = Numeric,
    doc = "Log2 of the minimum luma coding block size minus 3 (ue(v), 0..=3, MinCbSizeY = 1 << (value + 3), 8..=64 samples)."
)]
#[wire_transient(
    log2_diff_max_min_luma_coding_block_size,
    domain = Numeric,
    doc = "Difference between log2 CTB size and log2 minimum luma coding block size (ue(v)), bounding CTB size up to 64 samples."
)]
#[wire_transient(
    conformance_window_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether conformance_window cropping offsets follow (1) or the full coded picture is displayed (0)."
)]
#[wire_computed(
    cropped_resolution,
    domain = Text,
    doc = "Display width and height as a width x height string after conformance cropping."
)]
#[wire_computed(rfc6381_codec, domain = Text, doc = "HEVC codec string derived from profile, tier, level and compatibility flags.", spec = media_standards::ISO_14496_15_2022, semantics = "Annex E.3")]
#[wire_transient(
    sps_max_sub_layers_minus1,
    domain = Numeric,
    doc = "Number of temporal layer slots in profile_tier_level (0..=6)."
)]
pub struct HevcSps {
    /// 4-bit identifier (0..=15) of the VPS referenced by this SPS.
    #[wire(domain = Identifier, rename = "sps_video_parameter_set_id")]
    pub vps_id: HevcVpsId,
    /// 1-bit flag indicating whether temporal sub-layer inter prediction is strictly nested for unrestricted upswitching.
    #[wire(domain = Flag, rename = "sps_temporal_id_nesting_flag")]
    pub temporal_id_nesting_flag: bool,
    /// General and optional per-sub-layer profile, tier, and level syntax for this sequence.
    #[wire(domain = Structure)]
    pub profile_tier_level: HevcRbspProfileTierLevel,
    /// Sequence parameter set identifier (ue(v), 0..=15) referenced by PPSs and SEI messages.
    #[wire(domain = Identifier, rename = "sps_seq_parameter_set_id")]
    pub sps_id: HevcSpsId,
    /// Chroma sampling format. Only 4:4:4 signals separate_colour_plane_flag.
    #[wire(values = HevcChromaFormatIdc)]
    pub chroma_format_idc: HevcChromaFormatIdc,
    /// Conditional 1-bit flag (present only when chroma_format_idc is 3) indicating independent coding of the three 4:4:4 colour planes.
    #[wire(domain = Flag)]
    pub separate_colour_plane_flag: bool,
    /// Coded picture width in luma samples before conformance cropping (non-zero ue(v)).
    #[wire(domain = Numeric, unit = "px")]
    pub pic_width_in_luma_samples: NonZeroU32,
    /// Coded picture height in luma samples before conformance cropping (non-zero ue(v)).
    #[wire(domain = Numeric, unit = "px")]
    pub pic_height_in_luma_samples: NonZeroU32,
    /// Conditional conformance cropping offsets present when conformance_window_flag is 1.
    #[wire(domain = Structure)]
    pub conformance_window: Option<HevcConformanceWindow>,
    /// Luma sample bit depth minus 8 on the wire (ue(v), 0..=8), decoded as 8..=16 bits per luma sample.
    #[wire(domain = Numeric, rename = "bit_depth_luma_minus8")]
    pub bit_depth_luma: HevcBitDepth,
    /// Chroma sample bit depth minus 8 on the wire (ue(v), 0..=8), decoded as 8..=16 bits per chroma sample.
    #[wire(domain = Numeric, rename = "bit_depth_chroma_minus8")]
    pub bit_depth_chroma: HevcBitDepth,
}

impl HevcSps {
    pub fn max_sub_layers_minus1(&self) -> HevcSubLayerCountMinus1 {
        self.profile_tier_level.max_sub_layers_minus1()
    }

    /// Parse the complete base-layer SPS body, excluding the NAL header.
    /// A prefix sufficient for hvcC is insufficient to identify a raw stream.
    pub fn from_complete_ebsp(body: &[u8]) -> HevcCodecResult<Self> {
        if let Some(offset) = wire_codec::ebsp::invalid_escape(body) {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "sps_rbsp",
                reason: format!("invalid EBSP escape at byte {offset}"),
            });
        }
        SliceSps::decode_rbsp(&mut RbspBitReader::new(body)).map(|set| set.sps)
    }

    /// Sample formats accepted by native reconstruction. This checks only
    /// the grid and precision, not coding tools or reference availability.
    pub fn supports_reconstruction_format(&self) -> bool {
        !self.separate_colour_plane_flag
            && (self.chroma_format_idc == HevcChromaFormatIdc::Monochrome
                || self.bit_depth_chroma == self.bit_depth_luma)
    }

    pub fn minimal_main(
        pic_width_in_luma_samples: NonZeroU32,
        pic_height_in_luma_samples: NonZeroU32,
        profile_tier_level: HevcProfileTierLevel,
    ) -> Self {
        Self {
            vps_id: HevcVpsId::ZERO,
            temporal_id_nesting_flag: true,
            profile_tier_level: profile_tier_level.into(),
            sps_id: HevcSpsId::ZERO,
            chroma_format_idc: HevcChromaFormatIdc::Chroma420,
            separate_colour_plane_flag: false,
            pic_width_in_luma_samples,
            pic_height_in_luma_samples,
            conformance_window: None,
            bit_depth_luma: HevcBitDepth::BIT8,
            bit_depth_chroma: HevcBitDepth::BIT8,
        }
    }

    /// Read the configuration prefix through bit_depth_chroma_minus8.
    /// The slice parameter reader continues on this same cursor.
    pub fn decode_rbsp<C: BitCursor>(br: &mut C) -> HevcCodecResult<Self> {
        let f = &Self::F;
        let cwf = &HevcConformanceWindow::F;

        let vps_id = br.try_map_bits(f.vps_id, 4, HevcVpsId::try_from_u64)?;
        let max_sub_layers_minus1 = br.try_map_bits(f.sps_max_sub_layers_minus1, 3, |v| {
            HevcSubLayerCountMinus1::try_new(v as u8)
        })?;
        let temporal_id_nesting_flag = br.bit(f.temporal_id_nesting_flag)?;
        let profile_tier_level = br.scope(f.profile_tier_level, |r| {
            HevcRbspProfileTierLevel::decode_rbsp(r, max_sub_layers_minus1)
        })?;
        let sps_id = br.try_map_ue(f.sps_id, HevcSpsId::try_from_u64)?;
        let chroma_format_idc =
            br.try_map_ue(f.chroma_format_idc, HevcChromaFormatIdc::try_from_u64)?;
        let separate_colour_plane_flag = if chroma_format_idc == HevcChromaFormatIdc::Chroma444 {
            br.bit(f.separate_colour_plane_flag)?
        } else {
            false
        };

        let raw_w = br.try_map_ue(f.pic_width_in_luma_samples, |v| {
            u32::try_from(v)
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or_else(|| HevcCodecError::InvalidParameterSet {
                    context: "SPS pic_width_in_luma_samples",
                    reason: "must be > 0 and fit in u32".to_owned(),
                })
        })?;
        let raw_h = br.try_map_ue(f.pic_height_in_luma_samples, |v| {
            u32::try_from(v)
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or_else(|| HevcCodecError::InvalidParameterSet {
                    context: "SPS pic_height_in_luma_samples",
                    reason: "must be > 0 and fit in u32".to_owned(),
                })
        })?;

        let conformance_window_flag = br.bit(f.conformance_window_flag)?;
        let conformance_window = if conformance_window_flag {
            Some(br.scope(f.conformance_window, |r| {
                Ok::<_, HevcCodecError>(HevcConformanceWindow {
                    left_offset: r.ue(cwf.left_offset)? as u32,
                    right_offset: r.ue(cwf.right_offset)? as u32,
                    top_offset: r.ue(cwf.top_offset)? as u32,
                    bottom_offset: r.ue(cwf.bottom_offset)? as u32,
                })
            })?)
        } else {
            None
        };

        let bit_depth_luma = br.try_map_ue(f.bit_depth_luma, HevcBitDepth::try_from_minus8)?;
        let bit_depth_chroma = br.try_map_ue(f.bit_depth_chroma, HevcBitDepth::try_from_minus8)?;

        let sps = Self {
            vps_id,
            temporal_id_nesting_flag,
            profile_tier_level,
            sps_id,
            chroma_format_idc,
            separate_colour_plane_flag,
            pic_width_in_luma_samples: raw_w,
            pic_height_in_luma_samples: raw_h,
            conformance_window,
            bit_depth_luma,
            bit_depth_chroma,
        };

        br.computed(f.cropped_resolution, || {
            let text = format!("{}x{}", sps.cropped_width(), sps.cropped_height());
            (SyntaxValue::Text(Cow::Owned(text)), None)
        });
        br.computed(f.rfc6381_codec, || {
            let codec = format!("hvc1.{}", sps.profile_tier_level.general.rfc6381_suffix());
            (SyntaxValue::Text(Cow::Owned(codec)), None)
        });

        Ok(sps)
    }

    /// Extract hvcC metadata without requiring a supported SPS tail.
    /// Use [`WireInspect::decode_wire`] to validate the full parameter-set syntax.
    pub fn from_nalu(nalu: &HevcNalUnit) -> HevcCodecResult<Self> {
        if nalu.header.nal_unit_type != HevcNaluType::SpsNut {
            return Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::SpsNut,
                actual: nalu.header.nal_unit_type,
            });
        }
        let mut br = RbspBitReader::new(&nalu.payload);
        Self::decode_rbsp(&mut br)
    }

    /// Display luma width after applying conformance window cropping (ITU-T H.265 §7.4.3.2.1 Eq. 7-8).
    pub fn cropped_width(&self) -> u32 {
        let w = self.pic_width_in_luma_samples.get();
        let Some(cw) = self.conformance_window else {
            return w;
        };
        let (sub_w, _) = self
            .chroma_format_idc
            .sub_width_height_c(self.separate_colour_plane_flag);
        w.saturating_sub(sub_w.saturating_mul(cw.left_offset.saturating_add(cw.right_offset)))
    }

    /// Display luma height after applying conformance window cropping (ITU-T H.265 §7.4.3.2.1 Eq. 7-8).
    pub fn cropped_height(&self) -> u32 {
        let h = self.pic_height_in_luma_samples.get();
        let Some(cw) = self.conformance_window else {
            return h;
        };
        let (_, sub_h) = self
            .chroma_format_idc
            .sub_width_height_c(self.separate_colour_plane_flag);
        h.saturating_sub(sub_h.saturating_mul(cw.top_offset.saturating_add(cw.bottom_offset)))
    }

    /// Encode a minimal valid ITU-T H.265 `SPS` NAL unit (EBSP-escaped, infallible).
    pub fn to_nalu(&self) -> HevcNalUnit {
        let mut bw = MsbBitWriter::with_capacity(32);
        bw.write_bits(4, u64::from(self.vps_id.get()))
            .expect("4-bit vps_id");
        bw.write_bits(3, u64::from(self.max_sub_layers_minus1().get()))
            .expect("3-bit max_sub_layers_minus1");
        bw.write_bit(self.temporal_id_nesting_flag);
        self.profile_tier_level.write_rbsp(&mut bw);
        bw.write_ue(u64::from(self.sps_id.get())).expect("sps_id");
        bw.write_ue(u64::from(self.chroma_format_idc.as_u8()))
            .expect("chroma_format_idc");
        if self.chroma_format_idc == HevcChromaFormatIdc::Chroma444 {
            bw.write_bit(self.separate_colour_plane_flag);
        }
        bw.write_ue(u64::from(self.pic_width_in_luma_samples.get()))
            .expect("pic_width_in_luma_samples");
        bw.write_ue(u64::from(self.pic_height_in_luma_samples.get()))
            .expect("pic_height_in_luma_samples");
        if let Some(cw) = self.conformance_window {
            bw.write_bit(true);
            bw.write_ue(u64::from(cw.left_offset)).expect("left_offset");
            bw.write_ue(u64::from(cw.right_offset))
                .expect("right_offset");
            bw.write_ue(u64::from(cw.top_offset)).expect("top_offset");
            bw.write_ue(u64::from(cw.bottom_offset))
                .expect("bottom_offset");
        } else {
            bw.write_bit(false);
        }
        bw.write_ue(u64::from(self.bit_depth_luma.minus8()))
            .expect("bit_depth_luma");
        bw.write_ue(u64::from(self.bit_depth_chroma.minus8()))
            .expect("bit_depth_chroma");
        bw.write_ue(4).expect("log2_max_pic_order_cnt_lsb_minus4");
        bw.write_bit(false);
        bw.write_ue(1).expect("ue(1)");
        bw.write_ue(0).expect("ue(0)");
        bw.write_ue(0).expect("ue(0)");
        for _ in 0..6 {
            bw.write_ue(0).expect("ue(0)");
        }
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_ue(0).expect("ue(0)");
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_rbsp_trailing_bits();
        HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::SpsNut),
            bw.into_ebsp_bytes(),
        )
    }
}

/// Read one bounded SPS NAL through its RBSP trailing bits and return the
/// configuration summary. Syntax acceptance alone does not establish decodability.
impl WireInspect for HevcSps {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let header = HevcNaluHeader::decode_wire(c)?;
        if header.nal_unit_type != HevcNaluType::SpsNut {
            return Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::SpsNut,
                actual: header.nal_unit_type,
            });
        }
        c.rbsp_bits(Self::F.sps_rbsp, c.remaining(), |b| {
            SliceSps::decode_rbsp(b).map(|record| record.sps)
        })
    }
}

impl TryFrom<&HevcNalUnit> for HevcSps {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(nalu: &HevcNalUnit) -> Result<Self, Self::Error> {
        Self::from_nalu(nalu)
    }
}

impl TryFrom<HevcNalUnit> for HevcSps {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(nalu: HevcNalUnit) -> Result<Self, Self::Error> {
        Self::from_nalu(&nalu)
    }
}

impl From<&HevcSps> for HevcNalUnit {
    #[inline]
    fn from(sps: &HevcSps) -> Self {
        sps.to_nalu()
    }
}

impl From<HevcSps> for HevcNalUnit {
    #[inline]
    fn from(sps: HevcSps) -> Self {
        sps.to_nalu()
    }
}

/// HEVC Picture Parameter Set (`PPS_NUT`, type `34`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "hevc_pps_nalu", spec = media_standards::H265_V10, syntax = "7.3.2.3.1")]
#[wire_scope(
    pps_rbsp,
    doc = "RBSP bit payload of the PPS NAL unit after the 2-byte NAL header."
)]
pub struct HevcPps {
    /// Picture parameter set identifier (ue(v), 0..=63) referenced by slice segment headers.
    #[wire(domain = Identifier, rename = "pps_pic_parameter_set_id")]
    pub pps_id: HevcPpsId,
    /// Identifier of the active SPS referenced by this PPS (ue(v), 0..=15).
    #[wire(domain = Identifier, rename = "pps_seq_parameter_set_id")]
    pub sps_id: HevcSpsId,
    /// 1-bit flag controlling whether dependent_slice_segment_flag appears in non-first slice segment headers.
    #[wire(domain = Flag)]
    pub dependent_slice_segments_enabled_flag: bool,
    /// 1-bit flag indicating whether pic_output_flag is present in slice segment headers referencing this PPS.
    #[wire(domain = Flag)]
    pub output_flag_present_flag: bool,
    /// Count of extra slice header bits (0 to 7). Annex F assigns meanings to the first two when applicable.
    #[wire(domain = Numeric)]
    pub num_extra_slice_header_bits: HevcExtraSliceHeaderBits,
}

impl HevcPps {
    /// Extract hvcC metadata without requiring a supported PPS tail.
    /// Use [`WireInspect::decode_wire`] to validate the full parameter-set syntax.
    pub fn from_nalu(nalu: &HevcNalUnit) -> HevcCodecResult<Self> {
        if nalu.header.nal_unit_type != HevcNaluType::PpsNut {
            return Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::PpsNut,
                actual: nalu.header.nal_unit_type,
            });
        }
        let mut br = RbspBitReader::new(&nalu.payload);
        Self::decode_rbsp(&mut br)
    }

    /// Read the configuration prefix through num_extra_slice_header_bits.
    /// The slice parameter reader continues on this same cursor.
    pub fn decode_rbsp<C: BitCursor>(b: &mut C) -> HevcCodecResult<Self> {
        let f = &Self::F;
        let pps_id = b.try_map_ue(f.pps_id, HevcPpsId::try_from_u64)?;
        let sps_id = b.try_map_ue(f.sps_id, HevcSpsId::try_from_u64)?;
        let dependent_slice_segments_enabled_flag =
            b.bit(f.dependent_slice_segments_enabled_flag)?;
        let output_flag_present_flag = b.bit(f.output_flag_present_flag)?;
        let num_extra_slice_header_bits =
            b.try_map_bits(f.num_extra_slice_header_bits, 3, |v| {
                Ok::<_, HevcCodecError>(HevcExtraSliceHeaderBits::from_3bits(v as u8))
            })?;
        Ok(Self {
            pps_id,
            sps_id,
            dependent_slice_segments_enabled_flag,
            output_flag_present_flag,
            num_extra_slice_header_bits,
        })
    }

    /// Encode a minimal valid ITU-T H.265 `PPS` NAL unit (EBSP-escaped, infallible).
    pub fn to_nalu(&self) -> HevcNalUnit {
        let mut bw = MsbBitWriter::with_capacity(12);
        bw.write_ue(u64::from(self.pps_id.get())).expect("pps_id");
        bw.write_ue(u64::from(self.sps_id.get())).expect("sps_id");
        bw.write_bit(self.dependent_slice_segments_enabled_flag);
        bw.write_bit(self.output_flag_present_flag);
        bw.write_bits(3, u64::from(self.num_extra_slice_header_bits.get()))
            .expect("3-bit num_extra_slice_header_bits");
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_ue(0).expect("ue(0)");
        bw.write_ue(0).expect("ue(0)");
        bw.write_se(0).expect("se(0)");
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_se(0).expect("se(0)");
        bw.write_se(0).expect("se(0)");
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_ue(0).expect("ue(0)");
        bw.write_bit(false);
        bw.write_bit(false);
        bw.write_rbsp_trailing_bits();
        HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::PpsNut),
            bw.into_ebsp_bytes(),
        )
    }
}

/// Read one bounded PPS NAL through its RBSP trailing bits and return the
/// configuration summary. Resolution against an SPS is a separate operation.
impl WireInspect for HevcPps {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let header = HevcNaluHeader::decode_wire(c)?;
        if header.nal_unit_type != HevcNaluType::PpsNut {
            return Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::PpsNut,
                actual: header.nal_unit_type,
            });
        }
        c.rbsp_bits(Self::F.pps_rbsp, c.remaining(), |b| {
            SlicePps::decode_rbsp(b).map(|record| record.pps)
        })
    }
}

impl TryFrom<&HevcNalUnit> for HevcPps {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(nalu: &HevcNalUnit) -> Result<Self, Self::Error> {
        Self::from_nalu(nalu)
    }
}

impl TryFrom<HevcNalUnit> for HevcPps {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(nalu: HevcNalUnit) -> Result<Self, Self::Error> {
        Self::from_nalu(&nalu)
    }
}

impl From<&HevcPps> for HevcNalUnit {
    #[inline]
    fn from(pps: &HevcPps) -> Self {
        pps.to_nalu()
    }
}

impl From<HevcPps> for HevcNalUnit {
    #[inline]
    fn from(pps: HevcPps) -> Self {
        pps.to_nalu()
    }
}
