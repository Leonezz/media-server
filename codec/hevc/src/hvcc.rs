//! ISO/IEC 14496-15:2024 §8.3.2.1.2 `HEVCDecoderConfigurationRecord` (`hvcC`).

use std::borrow::Cow;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, InspectValues, LengthPrefix,
    StructSchema, SyntaxValue, ValueInfo, ValueTable, WireCodecError, WireDecode, WireEncode,
    WireInspect, WireInspectWith, WireSchema,
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    nalu::{HevcLayerId, HevcNalUnit, HevcNaluType},
    params::{HevcBitDepth, HevcChromaFormatIdc, HevcSps},
    ptl::{HevcConstraintFlags, HevcLevel, HevcProfileTierLevel, decode_profile_header},
    slice::HevcParameterSets,
};

pub const HVCC_CONFIGURATION_VERSION: u8 = 1;

/// Validated length-prefixed NALU size byte width (`1`, `2`, or `4` bytes; `lengthSizeMinusOne == 2` is invalid in `hvcC`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HevcNaluLengthSize {
    /// Each sample NAL unit has a one-byte length prefix.
    OneByte = 1,
    /// Each sample NAL unit has a two-byte length prefix.
    TwoBytes = 2,
    /// Each sample NAL unit has a four-byte length prefix.
    #[default]
    FourBytes = 4,
}

// The two-bit field has one forbidden code with no constructible width.
// Keep the permitted keys tied to the encoding used by the writer.
wire_codec::value_table! {
    LengthSizeMinusOne, "hevc.length_size_minus_one", media_standards::ISO_14496_15_2024, "8.3.2.1.3",
    [
        (Exact(HevcNaluLengthSize::OneByte.minus_one() as u64), Assigned, "1 byte", "Each sample NAL unit has a one-byte length prefix."),
        (Exact(HevcNaluLengthSize::TwoBytes.minus_one() as u64), Assigned, "2 bytes", "Each sample NAL unit has a two-byte length prefix."),
        (Exact(2), Forbidden, "Forbidden", "A three-byte sample NAL unit length prefix is prohibited."),
        (Exact(HevcNaluLengthSize::FourBytes.minus_one() as u64), Assigned, "4 bytes", "Each sample NAL unit has a four-byte length prefix."),
    ]
}

impl InspectValues for HevcNaluLengthSize {
    const TABLE: &'static ValueTable = LengthSizeMinusOne::TABLE;
}

impl InspectLabel for HevcNaluLengthSize {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(u64::from(self.minus_one()))
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info().map(|entry| Cow::Borrowed(entry.label))
    }
}

impl HevcNaluLengthSize {
    pub fn try_from_minus_one(val: u8) -> HevcCodecResult<Self> {
        match val {
            v if v == Self::OneByte.minus_one() => Ok(Self::OneByte),
            v if v == Self::TwoBytes.minus_one() => Ok(Self::TwoBytes),
            v if v == Self::FourBytes.minus_one() => Ok(Self::FourBytes),
            other => Err(HevcCodecError::InvalidNaluLengthSizeMinusOne(other)),
        }
    }

    #[inline]
    pub const fn byte_len(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn minus_one(self) -> u8 {
        (self as u8) - 1
    }
}

/// A length-prefixed HEVC sample using the length width advertised in hvcC.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hvcc_nalu_stream", spec = media_standards::ISO_14496_15_2022, syntax = "8.3")]
#[wire_scope(
    entry,
    doc = "Length-prefixed NAL unit entry indexed in sample order, containing its length prefix and bounded NAL unit."
)]
#[wire_transient(
    nalu_length,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Sample NAL unit length. The HEVC configuration selects the prefix width."
)]
#[wire_scope(
    nalu,
    doc = "Bounded NAL unit payload of nalu_length bytes decoded as an HEVC NAL unit."
)]
pub struct HvccNaluStream {
    /// Ordered list of length-prefixed HEVC NAL units decoded from the sample.
    #[wire(domain = Structure)]
    pub nalus: Vec<HevcNalUnit>,
}

impl WireInspectWith<u8> for HvccNaluStream {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, length_size: u8) -> HevcCodecResult<Self> {
        Self::decode_wire_with(c, (length_size, &HevcParameterSets::default()))
    }
}

impl WireInspectWith<(u8, &HevcParameterSets)> for HvccNaluStream {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (length_size, sets): (u8, &HevcParameterSets),
    ) -> HevcCodecResult<Self> {
        let mut active = Cow::Borrowed(sets);
        if !(1..=4).contains(&length_size) {
            return Err(WireCodecError::InvalidData("invalid HEVC NAL length field width").into());
        }
        let prefix = match HevcNaluLengthSize::try_from_minus_one(length_size - 1)? {
            HevcNaluLengthSize::OneByte => LengthPrefix::U8,
            HevcNaluLengthSize::TwoBytes => LengthPrefix::U16Be,
            HevcNaluLengthSize::FourBytes => LengthPrefix::U32Be,
        };
        let f = &Self::F;
        let mut nalus = Vec::new();
        // Attempt even a partial prefix so the cursor records its exact failing span.
        while c.has_remaining() {
            let nalu = c.scope_indexed(f.entry, nalus.len() as u32, |entry| {
                entry.length_prefixed(f.nalu_length, prefix, f.nalu, |nc| {
                    HevcNalUnit::decode_wire_with(nc, active.as_ref())
                })
            })?;
            if C::TRACING && nalu.header.nal_unit_type.is_parameter_set() {
                // Only following NALs see an in-band update. Keep the caller's snapshot immutable.
                active.to_mut().observe(&nalu);
            }
            nalus.push(nalu);
        }
        Ok(Self { nalus })
    }
}

/// Closed 2-bit ISO/IEC 14496-15:2024 §8.3.2.1.2 `parallelismType` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "hevc.parallelism_type", spec = media_standards::ISO_14496_15_2024, clause = "8.3.2.1.3")]
pub enum HevcParallelismType {
    /// The stream supports mixed parallel decoding modes or the mode is unknown.
    #[default]
    MixedOrUnknown = 0,
    /// Slices enable parallel decoding.
    SliceBased = 1,
    /// Tiles enable parallel decoding.
    TileBased = 2,
    /// Entropy coding synchronization enables wavefront parallel processing (WPP).
    WavefrontBased = 3,
}

impl HevcParallelismType {
    #[inline]
    pub const fn from_2bits(val: u8) -> Self {
        match val & 0x03 {
            v if v == Self::MixedOrUnknown.as_u8() => Self::MixedOrUnknown,
            v if v == Self::SliceBased.as_u8() => Self::SliceBased,
            v if v == Self::TileBased.as_u8() => Self::TileBased,
            _ => Self::WavefrontBased,
        }
    }

    pub fn try_from_u8(val: u8) -> HevcCodecResult<Self> {
        if val > 3 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "parallelismType",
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

impl TryFrom<u8> for HevcParallelismType {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<HevcParallelismType> for u8 {
    #[inline]
    fn from(pt: HevcParallelismType) -> Self {
        pt.as_u8()
    }
}

/// Closed 2-bit ISO/IEC 14496-15:2024 §8.3.2.1.2 `constantFrameRate` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "hevc.constant_frame_rate", spec = media_standards::ISO_14496_15_2024, clause = "8.3.2.1.3")]
pub enum HevcConstantFrameRate {
    /// The stream may have a constant or variable frame rate.
    #[default]
    #[inspect(status = unspecified)]
    Unknown = 0,
    /// The entire stream has a constant frame rate.
    Constant = 1,
    /// The representation of each temporal layer has a constant frame rate.
    PerTemporalLayer = 2,
    /// No frame rate meaning is assigned to this code.
    #[inspect(status = unassigned)]
    Unassigned3 = 3,
}

impl HevcConstantFrameRate {
    #[inline]
    pub const fn from_2bits(val: u8) -> Self {
        match val & 0x03 {
            v if v == Self::Unknown.as_u8() => Self::Unknown,
            v if v == Self::Constant.as_u8() => Self::Constant,
            v if v == Self::PerTemporalLayer.as_u8() => Self::PerTemporalLayer,
            _ => Self::Unassigned3,
        }
    }

    pub fn try_from_u8(val: u8) -> HevcCodecResult<Self> {
        if val > 3 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "constantFrameRate",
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

impl TryFrom<u8> for HevcConstantFrameRate {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<HevcConstantFrameRate> for u8 {
    #[inline]
    fn from(cfr: HevcConstantFrameRate) -> Self {
        cfr.as_u8()
    }
}

/// Validated 12-bit ISO/IEC 14496-15 `min_spatial_segmentation_idc` (`0..=4095`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcSpatialSegmentationIdc(u16);

impl HevcSpatialSegmentationIdc {
    pub const ZERO: Self = Self(0);

    pub fn try_new(val: u16) -> HevcCodecResult<Self> {
        if val > 0x0FFF {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "min_spatial_segmentation_idc",
                reason: format!("{val} exceeds 12-bit limit 4095"),
            });
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn from_12bits(val: u16) -> Self {
        Self(val & 0x0FFF)
    }

    #[inline]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for HevcSpatialSegmentationIdc {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<HevcSpatialSegmentationIdc> for u16 {
    #[inline]
    fn from(idc: HevcSpatialSegmentationIdc) -> Self {
        idc.0
    }
}

impl InspectLabel for HevcSpatialSegmentationIdc {}

/// Validated 3-bit ISO/IEC 14496-15 `numTemporalLayers` (`0..=7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcTemporalLayerCount(u8);

impl Default for HevcTemporalLayerCount {
    fn default() -> Self {
        Self::ONE
    }
}

impl HevcTemporalLayerCount {
    pub const UNKNOWN: Self = Self(0);
    pub const ONE: Self = Self(1);

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        if val > 7 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "numTemporalLayers",
                reason: format!("{val} exceeds 3-bit limit 7"),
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

impl TryFrom<u8> for HevcTemporalLayerCount {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<HevcTemporalLayerCount> for u8 {
    #[inline]
    fn from(count: HevcTemporalLayerCount) -> Self {
        count.0
    }
}

impl InspectLabel for HevcTemporalLayerCount {}

/// NALU array inside `HEVCDecoderConfigurationRecord` (e.g. `VPS`, `SPS`, `PPS`, or `SEI`).
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hevc_parameter_set_array", spec = media_standards::ISO_14496_15_2024, syntax = "8.3.2.1.2", semantics = "8.3.2.1.3")]
#[wire_scope(
    array_header,
    doc = "Packed 1-byte array header containing array_completeness, 1 reserved bit, and 6-bit NAL_unit_type."
)]
#[wire_transient(
    reserved_1bit,
    domain = Reserved,
    doc = "Reserved 1-bit filler between array_completeness and NAL_unit_type, written as 0."
)]
#[wire_transient(
    num_nalus,
    domain = Numeric,
    doc = "16-bit big-endian count of NAL units carried in this array."
)]
#[wire_transient(
    nal_unit_length,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Fixed 16-bit length of an array element."
)]
#[wire_transient(
    nal_unit,
    domain = Structure,
    doc = "HEVC NAL unit of nal_unit_length bytes, including the two-byte header that selects the payload syntax."
)]
pub struct HevcParameterSetArray {
    /// 1-bit flag indicating whether all NAL units of this type are in the array (1) or additional ones may appear in-band (0).
    #[wire(domain = Flag)]
    pub array_completeness: bool,
    /// HEVC NAL unit type shared by all NAL units in this array.
    #[wire(
        rename = "NAL_unit_type",
        values = HevcNaluType,
        constraint = "8.3.2.1.1",
        note = "Arrays are limited to VPS, SPS, PPS, prefix SEI and suffix SEI. Readers should ignore arrays of other types."
    )]
    pub nal_unit_type: HevcNaluType,
    /// Indexed NAL unit entries in this array (0..num_nalus), each carrying a 16-bit length prefix and raw NAL unit bytes.
    #[wire(domain = Structure)]
    pub nalus: Vec<Bytes>,
}

impl std::fmt::Debug for HevcParameterSetArray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HevcParameterSetArray")
            .field("array_completeness", &self.array_completeness)
            .field("nal_unit_type", &self.nal_unit_type)
            .field("count", &self.nalus.len())
            .finish()
    }
}

/// `HEVCDecoderConfigurationRecord` (`hvcC`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_15_2024, syntax = "8.3.2.1.2", semantics = "8.3.2.1.3")]
#[wire(name = "hevc_decoder_configuration_record")]
#[wire_scope(
    general_profile_flags,
    doc = "Packed 1-byte profile header containing 2-bit general_profile_space, 1-bit general_tier_flag, and 5-bit general_profile_idc."
)]
#[wire_scope(
    min_spatial_segmentation_bytes,
    doc = "Packed 2-byte field containing 4 reserved bits and 12-bit min_spatial_segmentation_idc."
)]
#[wire_scope(
    parallelism_byte,
    doc = "Packed 1-byte field containing 6 reserved bits and 2-bit parallelism_type."
)]
#[wire_scope(
    chroma_format_byte,
    doc = "Packed 1-byte field containing 6 reserved bits and 2-bit chroma_format."
)]
#[wire_scope(
    bit_depth_luma_byte,
    doc = "Packed 1-byte field containing 5 reserved bits and 3-bit luma bit depth minus 8."
)]
#[wire_scope(
    bit_depth_chroma_byte,
    doc = "Packed 1-byte field containing 5 reserved bits and 3-bit chroma bit depth minus 8."
)]
#[wire_scope(
    frame_rate_and_length_byte,
    doc = "Packed 1-byte field containing 2-bit constant_frame_rate, 3-bit num_temporal_layers, 1-bit temporal_id_nested, and 2-bit lengthSizeMinusOne."
)]
#[wire_transient(
    configuration_version,
    domain = Fixed,
    doc = "HEVC configuration record version.",
    constraint = "8.3.2.1.2",
    note = "Must be one."
)]
#[wire_transient(
    reserved_4bits,
    domain = Reserved,
    doc = "Reserved 4-bit padding preceding min_spatial_segmentation_idc, written as all 1s (0b1111)."
)]
#[wire_transient(
    reserved_6bits,
    domain = Reserved,
    doc = "Reserved 6-bit padding preceding parallelism_type and chroma_format, written as all 1s (0b111111)."
)]
#[wire_transient(
    reserved_5bits,
    domain = Reserved,
    doc = "Reserved 5-bit padding preceding luma and chroma bit depth minus 8, written as all 1s (0b11111)."
)]
#[wire_transient(
    num_of_arrays,
    domain = Numeric,
    doc = "8-bit count of NAL unit arrays following the fixed 23-byte configuration header."
)]
#[wire_computed(rfc6381_codec, domain = Text, doc = "HEVC codec string derived from profile, tier, level and compatibility flags.", spec = media_standards::ISO_14496_15_2022, semantics = "Annex E.3")]
pub struct HevcDecoderConfigurationRecord {
    /// General 12-byte profile, tier, compatibility flags, constraint flags, and level for the configured stream.
    #[wire(domain = Structure)]
    pub profile_tier_level: HevcProfileTierLevel,
    /// 12-bit minimum spatial segmentation indicator (0..=4095). 0 means unspecified, higher values bound picture segmentation.
    #[wire(domain = Numeric)]
    pub min_spatial_segmentation_idc: HevcSpatialSegmentationIdc,
    /// Parallel decoding mode used to meet the segmentation restrictions when min_spatial_segmentation_idc is nonzero.
    #[wire(values = HevcParallelismType)]
    pub parallelism_type: HevcParallelismType,
    /// Two-bit chroma format code using the SPS chroma_format_idc values.
    #[wire(values = HevcChromaFormatIdc)]
    pub chroma_format: HevcChromaFormatIdc,
    /// 3-bit luma sample bit depth minus 8 on the wire (0..=7), decoded as 8..=15 bits per luma sample.
    #[wire(domain = Numeric)]
    pub bit_depth_luma: HevcBitDepth,
    /// 3-bit chroma sample bit depth minus 8 on the wire (0..=7), decoded as 8..=15 bits per chroma sample.
    #[wire(domain = Numeric)]
    pub bit_depth_chroma: HevcBitDepth,
    /// 16-bit average frame rate in units of frames per 256 seconds. 0 indicates an unspecified frame rate.
    #[wire(domain = Numeric)]
    pub avg_frame_rate: u16,
    /// Indicates whether frame rate is constant across the stream or within each temporal layer.
    #[wire(values = HevcConstantFrameRate)]
    pub constant_frame_rate: HevcConstantFrameRate,
    /// 3-bit temporal layer count (0 = unknown, 1 = single non-scalable layer, 2..=7 = number of temporal sub-layers).
    #[wire(domain = Numeric)]
    pub num_temporal_layers: HevcTemporalLayerCount,
    /// 1-bit flag indicating whether all active SPSs guarantee temporal sub-layer upswitching nesting (1) or not (0).
    #[wire(domain = Flag)]
    pub temporal_id_nested: bool,
    /// Sample NAL unit length prefix width in bytes minus one.
    #[wire(
        rename = "lengthSizeMinusOne",
        values = HevcNaluLengthSize,
        constraint = "8.3.2.1.3",
        note = "Code 2 is forbidden. Only one-, two- and four-byte prefixes are permitted."
    )]
    pub length_size: HevcNaluLengthSize,
    /// Indexed NAL unit arrays (0..num_of_arrays) carrying configuration parameter sets and optional SEI units.
    #[wire(domain = Structure)]
    pub arrays: Vec<HevcParameterSetArray>,
}

impl HevcDecoderConfigurationRecord {
    pub const FIXED_HEADER_LEN: usize = 23;

    /// Build an `hvcC` record from raw `VPS`, `SPS`, and `PPS` NAL units and a parsed [`HevcSps`].
    pub fn try_from_parameter_sets(
        vps_nalus: Vec<Bytes>,
        sps_nalus: Vec<Bytes>,
        pps_nalus: Vec<Bytes>,
        parsed_sps: &HevcSps,
    ) -> HevcCodecResult<Self> {
        let mut arrays = Vec::with_capacity(3);
        if !vps_nalus.is_empty() {
            arrays.push(HevcParameterSetArray {
                array_completeness: true,
                nal_unit_type: HevcNaluType::VpsNut,
                nalus: vps_nalus,
            });
        }
        if !sps_nalus.is_empty() {
            arrays.push(HevcParameterSetArray {
                array_completeness: true,
                nal_unit_type: HevcNaluType::SpsNut,
                nalus: sps_nalus,
            });
        }
        if !pps_nalus.is_empty() {
            arrays.push(HevcParameterSetArray {
                array_completeness: true,
                nal_unit_type: HevcNaluType::PpsNut,
                nalus: pps_nalus,
            });
        }
        let record = Self {
            profile_tier_level: parsed_sps.profile_tier_level.general,
            min_spatial_segmentation_idc: HevcSpatialSegmentationIdc::ZERO,
            parallelism_type: HevcParallelismType::MixedOrUnknown,
            chroma_format: parsed_sps.chroma_format_idc,
            bit_depth_luma: parsed_sps.bit_depth_luma,
            bit_depth_chroma: parsed_sps.bit_depth_chroma,
            avg_frame_rate: 0,
            constant_frame_rate: HevcConstantFrameRate::Unknown,
            num_temporal_layers: HevcTemporalLayerCount::from_3bits(
                parsed_sps.max_sub_layers_minus1().get() + 1,
            ),
            temporal_id_nested: parsed_sps.temporal_id_nesting_flag,
            length_size: HevcNaluLengthSize::FourBytes,
            arrays,
        };
        record.validate_layout()?;
        Ok(record)
    }

    /// Check the bounds of the hvcC layout without interpreting the inner
    /// NAL payloads. Raw records stay available for inspection and repair.
    pub fn validate_layout(&self) -> HevcCodecResult<()> {
        fn length(value: usize, max: usize) -> Result<(), WireCodecError> {
            if value > max {
                return Err(WireCodecError::LengthOverflow { value, max });
            }
            Ok(())
        }
        for (field, depth) in [
            ("bit_depth_luma", self.bit_depth_luma),
            ("bit_depth_chroma", self.bit_depth_chroma),
        ] {
            if depth.minus8() > 7 {
                return Err(HevcCodecError::HvccBitDepth {
                    field,
                    bits: depth.get(),
                    origin: yams_diagnostics::SourceLocation::caller(),
                });
            }
        }
        length(self.arrays.len(), u8::MAX as usize).ctx(HevcCodecError::HvccLength, |e| {
            frame!("hevc.hvcc_length", field = "num_arrays").with_reason(e.diagnostic())
        })?;
        for (array, entry) in self.arrays.iter().enumerate() {
            length(entry.nalus.len(), u16::MAX as usize).ctx(HevcCodecError::HvccLength, |e| {
                frame!("hevc.hvcc_length", field = "num_nalus", array).with_reason(e.diagnostic())
            })?;
            for (index, nalu) in entry.nalus.iter().enumerate() {
                length(nalu.len(), u16::MAX as usize).ctx(HevcCodecError::HvccLength, |e| {
                    frame!(
                        "hevc.hvcc_length",
                        field = "nal_unit_length",
                        array,
                        index,
                        kind = entry.nal_unit_type.as_u8()
                    )
                    .with_reason(e.diagnostic())
                })?;
            }
        }
        Ok(())
    }

    /// Read the first advertised entry. A damaged first entry cannot be
    /// substituted by a later one because that would change selection.
    pub fn first_nalu_of_type(&self, target: HevcNaluType) -> HevcCodecResult<Option<HevcNalUnit>> {
        self.first_matching_nalu(target, None)
    }

    /// Preserve wire order within a layer. A malformed header is never
    /// silently discarded in favour of a later parameter set.
    pub fn first_base_nalu_of_type(
        &self,
        target: HevcNaluType,
    ) -> HevcCodecResult<Option<HevcNalUnit>> {
        self.first_matching_nalu(target, Some(HevcLayerId::BASE))
    }

    fn first_matching_nalu(
        &self,
        target: HevcNaluType,
        layer: Option<HevcLayerId>,
    ) -> HevcCodecResult<Option<HevcNalUnit>> {
        for raw in self.entries(target) {
            let nalu = HevcNalUnit::decode_exact(raw.clone())?;
            if nalu.header.nal_unit_type != target {
                return Err(HevcCodecError::UnexpectedNaluType {
                    expected: target,
                    actual: nalu.header.nal_unit_type,
                });
            }
            if layer.is_none_or(|id| id == nalu.header.layer_id) {
                return Ok(Some(nalu));
            }
        }
        Ok(None)
    }

    fn entries(&self, target: HevcNaluType) -> impl Iterator<Item = &Bytes> {
        self.arrays
            .iter()
            .filter(move |a| a.nal_unit_type == target)
            .flat_map(|a| a.nalus.iter())
    }

    pub fn first_raw_of_type(&self, target: HevcNaluType) -> Option<&Bytes> {
        self.entries(target).next()
    }

    #[inline]
    pub fn rfc6381_codec_suffix(&self) -> String {
        self.profile_tier_level.rfc6381_suffix()
    }

    pub fn encoded_len(&self) -> usize {
        Self::FIXED_HEADER_LEN
            + self
                .arrays
                .iter()
                .map(|arr| 3 + arr.nalus.iter().map(|n| 2 + n.len()).sum::<usize>())
                .sum::<usize>()
    }
}

impl WireInspect for HevcParameterSetArray {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (array_completeness, nal_unit_type) =
            c.msb_fields::<1, _, _, HevcCodecError, _>(f.array_header, |b| {
                let array_completeness = b.bit(f.array_completeness)?;
                let _reserved = b.bit(f.reserved_1bit)?;
                let nal_unit_type = b.try_map_bits(f.nal_unit_type, 6, |v| {
                    Ok::<_, HevcCodecError>(HevcNaluType::from_6bits(v as u8))
                })?;
                Ok((array_completeness, nal_unit_type))
            })?;
        let num_nalus = c.u16_be(f.num_nalus)? as usize;
        let mut nalus = Vec::with_capacity(num_nalus);
        for idx in 0..num_nalus {
            nalus.push(c.scope_indexed(f.nalus, idx as u32, |nc| {
                let bytes =
                    nc.length_prefixed_bytes(f.nal_unit_length, LengthPrefix::U16Be, f.nal_unit)?;
                if C::TRACING {
                    // An invalid inner NAL must not hide the following array entries.
                    let start = nc.current_byte_offset() - bytes.len();
                    nc.mount_subtree_with(start as u32, || {
                        HevcNalUnit::inspect_bytes(bytes.clone()).tree
                    });
                }
                Ok::<_, WireCodecError>(bytes)
            })?);
        }
        Ok(Self {
            array_completeness,
            nal_unit_type,
            nalus,
        })
    }
}

impl WireInspect for HevcDecoderConfigurationRecord {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let ptl_f = &HevcProfileTierLevel::F;

        let _version = c.try_map_u8(f.configuration_version, |version| {
            if version != HVCC_CONFIGURATION_VERSION {
                return Err(HevcCodecError::UnsupportedHvccVersion(version));
            }
            Ok(version)
        })?;

        let profile_tier_level = c.scope(f.profile_tier_level, |pc| {
            let (general_profile_space, general_tier_flag, general_profile_idc) =
                pc.msb_fields::<1, _, _, HevcCodecError, _>(f.general_profile_flags, |b| {
                    decode_profile_header(
                        b,
                        ptl_f.general_profile_space,
                        ptl_f.general_tier_flag,
                        ptl_f.general_profile_idc,
                    )
                })?;
            let general_profile_compatibility_flags =
                pc.u32_be(ptl_f.general_profile_compatibility_flags)?;
            let general_constraint_indicator_flags = pc
                .try_map_array::<6, _, _, _>(ptl_f.general_constraint_indicator_flags, |arr| {
                    Ok::<_, HevcCodecError>(HevcConstraintFlags::from_bytes(arr))
                })?;
            let general_level_idc = pc.try_map_u8(ptl_f.general_level_idc, |v| {
                Ok::<_, HevcCodecError>(HevcLevel::new(v))
            })?;
            Ok::<_, HevcCodecError>(HevcProfileTierLevel {
                general_profile_space,
                general_tier_flag,
                general_profile_idc,
                general_profile_compatibility_flags,
                general_constraint_indicator_flags,
                general_level_idc,
            })
        })?;

        let min_spatial_segmentation_idc =
            c.msb_fields::<2, _, _, HevcCodecError, _>(f.min_spatial_segmentation_bytes, |b| {
                let _reserved = b.u8_bits(f.reserved_4bits, 4)?;
                b.try_map_bits(f.min_spatial_segmentation_idc, 12, |v| {
                    Ok::<_, HevcCodecError>(HevcSpatialSegmentationIdc::from_12bits(v as u16))
                })
            })?;

        let parallelism_type =
            c.msb_fields::<1, _, _, HevcCodecError, _>(f.parallelism_byte, |b| {
                let _reserved = b.u8_bits(f.reserved_6bits, 6)?;
                b.try_map_bits(f.parallelism_type, 2, |v| {
                    Ok::<_, HevcCodecError>(HevcParallelismType::from_2bits(v as u8))
                })
            })?;

        let chroma_format =
            c.msb_fields::<1, _, _, HevcCodecError, _>(f.chroma_format_byte, |b| {
                let _reserved = b.u8_bits(f.reserved_6bits, 6)?;
                b.try_map_bits(f.chroma_format, 2, HevcChromaFormatIdc::try_from_u64)
            })?;

        let bit_depth_luma =
            c.msb_fields::<1, _, _, HevcCodecError, _>(f.bit_depth_luma_byte, |b| {
                let _reserved = b.u8_bits(f.reserved_5bits, 5)?;
                b.try_map_bits(f.bit_depth_luma, 3, HevcBitDepth::try_from_minus8)
            })?;

        let bit_depth_chroma =
            c.msb_fields::<1, _, _, HevcCodecError, _>(f.bit_depth_chroma_byte, |b| {
                let _reserved = b.u8_bits(f.reserved_5bits, 5)?;
                b.try_map_bits(f.bit_depth_chroma, 3, HevcBitDepth::try_from_minus8)
            })?;

        let avg_frame_rate = c.u16_be(f.avg_frame_rate)?;

        let (constant_frame_rate, num_temporal_layers, temporal_id_nested, length_size) =
            c.msb_fields::<1, _, _, HevcCodecError, _>(f.frame_rate_and_length_byte, |b| {
                let cfr = b.try_map_bits(f.constant_frame_rate, 2, |v| {
                    Ok::<_, HevcCodecError>(HevcConstantFrameRate::from_2bits(v as u8))
                })?;
                let layers = b.try_map_bits(f.num_temporal_layers, 3, |v| {
                    Ok::<_, HevcCodecError>(HevcTemporalLayerCount::from_3bits(v as u8))
                })?;
                let nested = b.bit(f.temporal_id_nested)?;
                let len_size = b.try_map_bits(f.length_size, 2, |v| {
                    HevcNaluLengthSize::try_from_minus_one(v as u8)
                })?;
                Ok((cfr, layers, nested, len_size))
            })?;

        let num_arrays = c.u8(f.num_of_arrays)? as usize;
        let mut arrays = Vec::with_capacity(num_arrays);
        for idx in 0..num_arrays {
            arrays.push(c.scope_indexed(
                f.arrays,
                idx as u32,
                HevcParameterSetArray::decode_wire,
            )?);
        }

        let rec = Self {
            profile_tier_level,
            min_spatial_segmentation_idc,
            parallelism_type,
            chroma_format,
            bit_depth_luma,
            bit_depth_chroma,
            avg_frame_rate,
            constant_frame_rate,
            num_temporal_layers,
            temporal_id_nested,
            length_size,
            arrays,
        };
        c.computed(f.rfc6381_codec, || {
            (
                SyntaxValue::Text(Cow::Owned(rec.rfc6381_codec_suffix())),
                None,
            )
        });
        Ok(rec)
    }
}

impl WireDecode for HevcDecoderConfigurationRecord {
    type Error = HevcCodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for HevcDecoderConfigurationRecord {
    type Error = HevcCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        // Check all widths before appending any part of this record.
        self.validate_layout()?;
        writer.write_u8(HVCC_CONFIGURATION_VERSION);
        let ptl = &self.profile_tier_level;
        let b1 = (ptl.general_profile_space.as_u8() << 6)
            | ((ptl.general_tier_flag.is_high() as u8) << 5)
            | ptl.general_profile_idc.as_u8();
        writer.write_u8(b1);
        writer.write_u32_be(ptl.general_profile_compatibility_flags);
        writer.write_slice(ptl.general_constraint_indicator_flags.as_bytes());
        writer.write_u8(ptl.general_level_idc.get());

        writer.write_u16_be(0xF000 | self.min_spatial_segmentation_idc.get());
        writer.write_u8(0xFC | self.parallelism_type.as_u8());
        writer.write_u8(0xFC | self.chroma_format.as_u8());
        writer.write_u8(0xF8 | self.bit_depth_luma.minus8());
        writer.write_u8(0xF8 | self.bit_depth_chroma.minus8());
        writer.write_u16_be(self.avg_frame_rate);

        let b21 = (self.constant_frame_rate.as_u8() << 6)
            | (self.num_temporal_layers.get() << 3)
            | ((self.temporal_id_nested as u8) << 2)
            | (self.length_size.minus_one() & 0x03);
        writer.write_u8(b21);

        writer.write_u8(self.arrays.len() as u8);
        for arr in &self.arrays {
            let hdr = ((arr.array_completeness as u8) << 7) | (arr.nal_unit_type.as_u8() & 0x3F);
            writer.write_u8(hdr);
            writer.write_u16_be(arr.nalus.len() as u16);
            for nalu in &arr.nalus {
                writer.write_u16_be(nalu.len() as u16);
                writer.write_slice(nalu);
            }
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use wire_codec::{
        BitHit, BitPos, NodeStatus, RefOrigin, RefRole, SyntaxTree, ValueKey, ValueStatus,
    };

    use super::*;
    use crate::ptl::{HevcProfileIdc, HevcProfileSpace, HevcTier};

    // Main, level 4, one nested layer and no arrays. The sample prefix width is four bytes.
    const HEADER: [u8; 23] = [
        1, 1, 0x60, 0, 0, 0, 0xb0, 0, 0, 0, 0, 0, 120, 0xf0, 1, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0, 0x0f,
        0,
    ];
    const LENGTH: &str = "frame_rate_and_length_byte.lengthSizeMinusOne";

    fn check_code<T: InspectLabel + InspectValues>(
        tree: &SyntaxTree,
        path: &str,
        start: BitPos,
        code: u8,
        value: T,
    ) {
        let node = tree.find_by_path(path).unwrap();
        let code = u64::from(code);
        let entry = T::TABLE.lookup(code).unwrap();
        assert_eq!(entry.key, ValueKey::Exact(code));
        assert!(entry.summary.is_some());
        assert_eq!(node.value, SyntaxValue::UInt(code));
        assert_eq!(node.meaning.as_deref(), Some(entry.label));
        assert!(std::ptr::eq(node.value_info().unwrap(), entry));
        assert!(std::ptr::eq(value.value_info().unwrap(), entry));
        assert_eq!(node.span.start, start);
        assert_eq!(node.span.effective_bits, 2);
        assert_eq!(node.span.end.to_wire_bits(), start.to_wire_bits() + 2);
        for bit in start.bit..start.bit + 2 {
            assert_eq!(
                tree.node_at_bit(BitPos::new(start.byte, bit)),
                BitHit::Node(node.id)
            );
        }
        assert!(node.semantics().sources().any(|(origin, source)| {
            origin == RefOrigin::Schema
                && *source
                    == media_standards::ISO_14496_15_2024
                        .reference(RefRole::Syntax, Some("8.3.2.1.2"))
        }));
    }

    #[test]
    fn configuration_uses_the_rbsp_profile_tier_and_level_code_spaces() {
        let mut data = HEADER;
        data[1] = 0x2d; // General space, High tier, Multiview Extended 10.
        data[12] = 216;
        let report = HevcDecoderConfigurationRecord::inspect_slice(&data);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), &data);
        for (path, entry) in [
            ("general_profile_space", HevcProfileSpace::TABLE.lookup(0)),
            ("general_tier_flag", HevcTier::TABLE.lookup(1)),
            ("general_profile_idc", HevcProfileIdc::TABLE.lookup(13)),
            ("general_level_idc", HevcLevel::TABLE.lookup(216)),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert!(std::ptr::eq(node.value_info().unwrap(), entry.unwrap()));
        }
    }

    #[test]
    fn configuration_keeps_nonzero_profile_spaces_unresolved() {
        for header in [0x4e, 0x8e, 0xce] {
            let mut data = HEADER;
            data[1] = header;
            let report = HevcDecoderConfigurationRecord::inspect_slice(&data);
            let parsed = report.parsed.unwrap();
            assert_eq!(
                parsed,
                HevcDecoderConfigurationRecord::decode_exact(&data[..]).unwrap()
            );
            assert_eq!(
                parsed.profile_tier_level.profile_name(),
                "Reserved profile space"
            );
            assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), &data);
            let node = report.tree.find_by_path("general_profile_idc").unwrap();
            assert_eq!(node.value, wire_codec::SyntaxValue::UInt(14));
            assert_eq!(node.span.start, BitPos::new(1, 3));
            assert_eq!(node.span.effective_bits, 5);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert!(node.value_info().is_none());
            assert!(node.meaning.is_none());
        }
    }

    #[test]
    fn packed_configuration_codes_keep_their_wire_values_and_sources() {
        use HevcChromaFormatIdc::*;
        use HevcConstantFrameRate::*;
        use HevcNaluLengthSize::*;
        use HevcParallelismType::*;

        for (modes, parallelism, chroma, rate, width) in [
            (
                [0xfc, 0xff, 0x4c],
                MixedOrUnknown,
                Chroma444,
                Constant,
                OneByte,
            ),
            (
                [0xfd, 0xfe, 0x8d],
                SliceBased,
                Chroma422,
                PerTemporalLayer,
                TwoBytes,
            ),
            (
                [0xfe, 0xfd, 0xcf],
                TileBased,
                Chroma420,
                Unassigned3,
                FourBytes,
            ),
            (
                [0xff, 0xfc, 0x0c],
                WavefrontBased,
                Monochrome,
                Unknown,
                OneByte,
            ),
        ] {
            let mut data = HEADER;
            [data[15], data[16], data[21]] = modes;
            let plain = HevcDecoderConfigurationRecord::decode_exact(&data[..]).unwrap();
            let report = HevcDecoderConfigurationRecord::inspect_slice(&data);
            assert_eq!(report.parsed.unwrap(), plain);
            assert_eq!(plain.parallelism_type, parallelism);
            assert_eq!(plain.chroma_format, chroma);
            assert_eq!(plain.constant_frame_rate, rate);
            assert_eq!(plain.length_size, width);
            assert_eq!(width.byte_len(), (data[21] & 3) + 1);
            assert_eq!(plain.encode_to_bytes().unwrap().as_ref(), &data);

            let tree = &report.tree;
            check_code(
                tree,
                "parallelism_byte.parallelism_type",
                BitPos::new(15, 6),
                data[15] & 3,
                parallelism,
            );
            check_code(
                tree,
                "chroma_format_byte.chroma_format",
                BitPos::new(16, 6),
                data[16] & 3,
                chroma,
            );
            check_code(
                tree,
                "frame_rate_and_length_byte.constant_frame_rate",
                BitPos::new(21, 0),
                data[21] >> 6,
                rate,
            );
            check_code(tree, LENGTH, BitPos::new(21, 6), data[21] & 3, width);
        }
        assert_eq!(
            Unknown.value_info().unwrap().status,
            ValueStatus::Unspecified
        );
        assert_eq!(
            Unassigned3.value_info().unwrap().status,
            ValueStatus::Unassigned
        );
        for (table, name) in [
            (HevcParallelismType::TABLE, "hevc.parallelism_type"),
            (HevcConstantFrameRate::TABLE, "hevc.constant_frame_rate"),
            (HevcNaluLengthSize::TABLE, "hevc.length_size_minus_one"),
        ] {
            assert_eq!(table.name, name);
            assert_eq!(
                table.refs,
                &[media_standards::ISO_14496_15_2024
                    .reference(RefRole::ValueTable, Some("8.3.2.1.3"))]
            );
            assert!(table.lookup(4).is_none());
        }
    }

    #[test]
    fn unknown_or_forbidden_codes_do_not_alias_valid_values() {
        for code in 0..=u8::MAX {
            assert_eq!(HevcParallelismType::try_from(code).is_ok(), code <= 3);
            assert_eq!(HevcConstantFrameRate::try_from(code).is_ok(), code <= 3);
            assert_eq!(HevcChromaFormatIdc::try_from(code).is_ok(), code <= 3);
            if !matches!(code, 0 | 1 | 3) {
                assert!(matches!(
                    HevcNaluLengthSize::try_from_minus_one(code),
                    Err(HevcCodecError::InvalidNaluLengthSizeMinusOne(raw)) if raw == code
                ));
                let info = HevcNaluLengthSize::TABLE.lookup(u64::from(code));
                if code == 2 {
                    assert_eq!(info.unwrap().status, ValueStatus::Forbidden);
                } else {
                    assert!(info.is_none());
                }
            }
        }
        assert!(HevcChromaFormatIdc::try_from(u64::MAX).is_err());

        let mut data = HEADER;
        data[21] = 0x0e;
        let mut reader = ByteReader::from_slice(&data);
        let plain = HevcDecoderConfigurationRecord::decode(&mut reader);
        let (report, rest) =
            HevcDecoderConfigurationRecord::inspect_prefix(Bytes::copy_from_slice(&data));
        for result in [plain, report.parsed] {
            assert!(matches!(
                result,
                Err(HevcCodecError::InvalidNaluLengthSizeMinusOne(2))
            ));
        }
        assert_eq!(reader.into_inner(), &data[22..]);
        assert_eq!(rest.as_ref(), &data[22..]);
        let node = report.tree.find_by_path(LENGTH).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.value, SyntaxValue::UInt(2));
        assert_eq!(node.span.start, BitPos::new(21, 6));
        assert_eq!(node.span.end, BitPos::new(22, 0));
        assert_eq!(node.value_info().unwrap().status, ValueStatus::Forbidden);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        assert!(node.semantics().refs().any(|source| {
            *source
                == media_standards::ISO_14496_15_2024
                    .reference(RefRole::Constraint, Some("8.3.2.1.3"))
        }));
    }

    #[test]
    fn truncated_configuration_never_looks_up_a_partial_code() {
        for end in 0..HEADER.len() {
            let mut reader = ByteReader::from_slice(&HEADER[..end]);
            let plain = HevcDecoderConfigurationRecord::decode(&mut reader);
            let (report, rest) = HevcDecoderConfigurationRecord::inspect_prefix(
                Bytes::copy_from_slice(&HEADER[..end]),
            );
            for result in [plain, report.parsed] {
                assert!(matches!(
                    result,
                    Err(HevcCodecError::Wire(WireCodecError::UnexpectedEof { .. }))
                ));
            }
            assert_eq!(reader.into_inner(), rest.as_ref());
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .filter(|n| n.status == NodeStatus::Truncated)
                    .all(|n| n.value_info().is_none())
            );
            assert_eq!(report.tree.find_by_path(LENGTH).is_some(), end == 22);
        }
    }

    #[test]
    fn sps_and_configuration_share_chroma_codes_across_bit_encodings() {
        let table = HevcChromaFormatIdc::TABLE;
        assert_eq!(table.name, "hevc.chroma_format_idc");
        assert_eq!(
            table.refs,
            &[media_standards::H265_V10.reference(RefRole::ValueTable, Some("Table 6-1"))]
        );
        let mut sps = HevcSps::minimal_main(
            NonZeroU32::new(640).unwrap(),
            NonZeroU32::new(360).unwrap(),
            HevcProfileTierLevel::default(),
        );
        for (code, bits) in [(0u8, 1), (1, 3), (2, 3), (3, 5)] {
            sps.chroma_format_idc = HevcChromaFormatIdc::try_from(code).unwrap();
            let raw = sps.to_nalu().encode_to_bytes().unwrap();
            let plain = HevcSps::decode_wire(&mut ByteReader::new(raw.clone())).unwrap();
            let report = HevcSps::inspect_bytes(raw);
            assert_eq!(plain, sps);
            assert_eq!(report.parsed.unwrap(), plain);
            let node = report
                .tree
                .find_by_path("sps_rbsp.chroma_format_idc")
                .unwrap();
            assert_eq!(node.span.effective_bits, bits);
            assert_eq!(node.value, SyntaxValue::UInt(u64::from(code)));
            assert!(std::ptr::eq(
                node.value_info().unwrap(),
                table.lookup(u64::from(code)).unwrap()
            ));
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
    }

    #[test]
    fn configuration_bounds_preserve_raw_nals_across_optional_inner_failures() {
        use wire_codec::PayloadProgress;

        let mut data = HEADER.to_vec();
        data[22] = 1;
        // Three NALs, with an invalid temporal_id_plus1 in the first and an
        // empty final NAL. Their framing remains readable independently.
        data.extend_from_slice(&[0xa1, 0, 3, 0, 2, 0x42, 0, 0, 2, 0x42, 1, 0, 0]);
        let data = Bytes::from(data);
        for end in 26..=data.len() {
            let input = data.slice(..end);
            let mut plain = ByteReader::new(input.clone());
            let decoded = HevcDecoderConfigurationRecord::decode(&mut plain);
            let (report, tail) = HevcDecoderConfigurationRecord::inspect_prefix(input.clone());
            assert_eq!(tail, plain.into_inner());
            let tree = report.tree;
            let ranges = [28..30, 32..34, 36..36];
            assert_eq!(
                tree.length_bounds.len(),
                ranges.iter().filter(|r| r.start <= end).count()
            );
            for (bound, range) in tree.length_bounds.iter().zip(ranges) {
                let prefix = tree.get(bound.prefix).unwrap();
                let payload = tree.get(bound.payload).unwrap();
                assert_eq!(prefix.span.byte_range(), range.start - 2..range.start);
                assert_eq!(prefix.value, SyntaxValue::UInt(range.len() as u64));
                assert_eq!(payload.span.byte_range(), range.start..range.end.min(end));
                assert_eq!(tree.length_bound(payload.id), Some(bound));
                if end < range.end {
                    assert_eq!(
                        bound.progress,
                        PayloadProgress::ShortBy((range.end - end) as u32)
                    );
                    assert_eq!(payload.status, NodeStatus::Truncated);
                    assert_eq!(tail, input.slice(range.start..));
                } else {
                    assert_eq!(
                        bound.progress,
                        PayloadProgress::Consumed(range.len() as u32)
                    );
                    assert_eq!(
                        payload.value,
                        SyntaxValue::BytesRange {
                            start: range.start as u32,
                            len: range.len() as u32
                        }
                    );
                    assert_eq!(payload.status, NodeStatus::Ok);
                }
            }
            if end == data.len() {
                let record = decoded.unwrap();
                assert_eq!(report.parsed.unwrap(), record);
                assert_eq!(record.arrays[0].nalus[1], data.slice(32..34));
                assert!(record.arrays[0].nalus[2].is_empty());
                assert!(
                    tree.diagnostics
                        .iter()
                        .any(|d| d.span.byte_range() == (29..30))
                );
                assert!(tail.is_empty());
            } else {
                let error = decoded.unwrap_err();
                assert!(matches!(
                    error,
                    HevcCodecError::Wire(WireCodecError::UnexpectedEof { .. })
                ));
                assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            }
        }
    }

    #[test]
    fn raw_array_types_resolve_the_nal_table_even_for_unpermitted_arrays() {
        for code in 0..64u8 {
            let mut data = HEADER.to_vec();
            data[22] = 1;
            data.extend_from_slice(&[0x80 | code, 0, 0]);
            let plain = HevcDecoderConfigurationRecord::decode_exact(&data[..]).unwrap();
            let report = HevcDecoderConfigurationRecord::inspect_slice(&data);
            assert_eq!(report.parsed.unwrap(), plain);
            assert_eq!(plain.arrays[0].nal_unit_type.as_u8(), code);
            let node = report
                .tree
                .find_by_path("arrays[0].array_header.NAL_unit_type")
                .unwrap();
            assert_eq!(node.span.start, BitPos::new(23, 2));
            assert_eq!(node.span.end, BitPos::new(24, 0));
            assert!(std::ptr::eq(
                node.value_info().unwrap(),
                HevcNaluType::TABLE.lookup(u64::from(code)).unwrap()
            ));
            assert!(node.semantics().refs().any(|source| {
                *source
                    == media_standards::ISO_14496_15_2024
                        .reference(RefRole::Constraint, Some("8.3.2.1.1"))
            }));
        }
    }
}
