//! VVC declarations in H.222.0 V9 Tables 2-34, 2-133 and 2-139.
//! DCI/SPS/VUI agreement requires elementary-stream evidence outside the PMT.

use std::num::NonZeroU32;

use wire_codec::{
    BitCursor, ByteWriter, FieldSpec, InspectLabel, InspectValues, ValueInfo, ValueKey, ValueTable,
    WireSchema,
};

use super::{descriptor::reserved_ones, stream_type};
use crate::{MpegTsFormatError as Error, MpegTsFormatResult as Result};

/// Only the two Table 2-34 assignments for VVC. Classification does not resolve dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VvcStreamType {
    /// A VVC video stream or the temporal sub-bitstream containing TemporalId 0.
    VideoOrTemporalSubBitstream = stream_type::VVC,
    /// Additional temporal sublayers requiring the associated sub-bitstream.
    TemporalSubset = stream_type::VVC_TEMPORAL_SUBSET,
}

impl InspectValues for VvcStreamType {
    // Keep the narrow enum's table while sharing both assignments with the PMT.
    const TABLE: &'static ValueTable = {
        const fn assignment(kind: VvcStreamType) -> ValueInfo {
            let mut rows = mpeg2_formats::StreamType::TABLE.entries();
            while let Some((entry, rest)) = rows.split_first() {
                if matches!(entry.key, ValueKey::Exact(code) if code == kind as u64) {
                    return *entry;
                }
                rows = rest;
            }
            panic!("missing VVC stream type in Table 2-34")
        }
        &ValueTable::new(
            "mpegts.vvc_stream_type",
            mpeg2_formats::StreamType::TABLE.refs,
            &[
                assignment(Self::VideoOrTemporalSubBitstream),
                assignment(Self::TemporalSubset),
            ],
        )
    };
}

impl InspectLabel for VvcStreamType {
    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        self.value_info().map(|entry| entry.label.into())
    }

    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(*self as u64)
    }
}

impl VvcStreamType {
    pub const fn from_stream_type(code: u8) -> Option<Self> {
        match code {
            stream_type::VVC => Some(Self::VideoOrTemporalSubBitstream),
            stream_type::VVC_TEMPORAL_SUBSET => Some(Self::TemporalSubset),
            _ => None,
        }
    }
}

impl From<VvcStreamType> for u8 {
    fn from(value: VvcStreamType) -> Self {
        value as u8
    }
}

/// H.222.0 V9 Table 2-134. The HDR indication requires at least ten coded bits per sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
#[inspect(table = "mpegts.vvc_hdr_wcg_idc", spec = media_standards::H222_0_V9, clause = "Table 2-134")]
pub enum VvcHdrWcg {
    /// Standard dynamic range with BT.709 primaries.
    Sdr = 0,
    /// Wide colour gamut only.
    WcgOnly = 1,
    /// Both HDR and wide colour gamut.
    HdrWcg = 2,
    /// No HDR, WCG or SDR indication.
    #[inspect(status = unspecified)]
    NoIndication = 3,
}

impl TryFrom<u8> for VvcHdrWcg {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Sdr),
            1 => Ok(Self::WcgOnly),
            2 => Ok(Self::HdrWcg),
            3 => Ok(Self::NoIndication),
            _ => Err(Error::descriptor_field(
                VvcVideoProperties::F.hdr_wcg_idc,
                value,
                "expected a two-bit indication",
            )),
        }
    }
}

impl From<VvcHdrWcg> for u8 {
    fn from(value: VvcHdrWcg) -> Self {
        value as u8
    }
}

wire_codec::value_table! {
    SdrVideoProperties, "mpegts.vvc_video_properties.sdr", media_standards::H222_0_V9, "Table 2-135",
    [
        (Exact(0), Unspecified, "Unspecified", "The CICP combination is unspecified or unknown."),
        (Exact(1), Assigned, "BT709_YCC", "BT.709 YCbCr with CICP [1, 1, 1, 0]."),
        (Exact(2), Assigned, "BT709_RGB", "BT.709 RGB with CICP [1, 1, 0, 0]."),
        (Exact(3), Assigned, "BT601_525", "525-line BT.601 with CICP [6, 6, 6, 0]."),
        (Exact(4), Assigned, "BT601_625", "625-line BT.601 with CICP [5, 6, 5, 0]."),
        (Exact(5), Assigned, "FR709_RGB", "Full-range BT.709 RGB with CICP [1, 1, 0, 1]."),
        (Range(6, 15), Reserved, "Reserved", "Reserved for future SDR combinations."),
    ]
}

wire_codec::value_table! {
    WcgVideoProperties, "mpegts.vvc_video_properties.wcg", media_standards::H222_0_V9, "Table 2-136",
    [
        (Exact(0), Unspecified, "Unspecified", "The CICP combination is unspecified or unknown."),
        (Exact(1), Assigned, "BT2020_YCC_NCL", "BT.2020 non-constant luminance YCbCr with CICP [9, 14, 9, 0]."),
        (Exact(2), Assigned, "BT2020_RGB", "BT.2020 RGB with CICP [9, 14, 0, 0]."),
        (Exact(3), Assigned, "FR2020_RGB", "Full-range BT.2020 RGB with CICP [9, 14, 0, 1]."),
        (Exact(4), Assigned, "FRP3D65_YCC", "Full-range P3-D65 YCbCr with CICP [12, 1, 6, 1]."),
        (Range(5, 15), Reserved, "Reserved", "Reserved for future WCG combinations."),
    ]
}

wire_codec::value_table! {
    HdrWcgVideoProperties, "mpegts.vvc_video_properties.hdr_wcg", media_standards::H222_0_V9, "Table 2-137",
    [
        (Exact(0), Unspecified, "Unspecified", "The CICP combination is unspecified or unknown."),
        (Exact(1), Assigned, "BT2100_PQ_YCC", "BT.2100 PQ YCbCr with CICP [9, 16, 9, 0]."),
        (Exact(2), Assigned, "BT2100_HLG_YCC", "BT.2100 HLG YCbCr with CICP [9, 18, 9, 0]."),
        (Exact(3), Assigned, "BT2100_PQ_ICTCP", "BT.2100 PQ ICtCp with CICP [9, 16, 14, 0]."),
        (Exact(4), Assigned, "BT2100_PQ_RGB", "BT.2100 PQ RGB with CICP [9, 16, 0, 0]."),
        (Exact(5), Assigned, "BT2100_HLG_RGB", "BT.2100 HLG RGB with CICP [9, 18, 0, 0]."),
        (Range(6, 15), Reserved, "Reserved", "Reserved for future HDR and WCG combinations."),
    ]
}

wire_codec::value_table! {
    UnsignalledVideoProperties, "mpegts.vvc_video_properties.no_indication", media_standards::H222_0_V9, "Table 2-138",
    [
        (Exact(0), Unspecified, "Unspecified", "The CICP combination is unspecified or unknown."),
        (Range(1, 15), Private, "Reserved or private", "A private convention may apply. No standard CICP combination is signalled."),
    ]
}

impl VvcHdrWcg {
    /// The selected tag table lists CICP values in primaries, transfer,
    /// matrix and full-range order. A tag alone cannot select a combination.
    pub const fn video_properties_table(self) -> &'static ValueTable {
        match self {
            Self::Sdr => SdrVideoProperties::TABLE,
            Self::WcgOnly => WcgVideoProperties::TABLE,
            Self::HdrWcg => HdrWcgVideoProperties::TABLE,
            Self::NoIndication => UnsignalledVideoProperties::TABLE,
        }
    }
}

/// The interpretation of a four-bit video_properties_tag depends on HDR_WCG_idc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_video_properties", spec = media_standards::H222_0_V9, syntax = "2.6.129", semantics = "2.6.130")]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Two reserved one bits before the property tag.",
    constraint = "2.1.131"
)]
pub struct VvcVideoProperties {
    /// Dynamic range and colour gamut indication.
    #[wire(values = VvcHdrWcg)]
    hdr_wcg_idc: VvcHdrWcg,
    /// CICP combination code in the table selected by hdr_wcg_idc.
    #[wire(
        domain = Contextual,
        table = "Table 2-135",
        table = "Table 2-136",
        table = "Table 2-137",
        table = "Table 2-138"
    )]
    video_properties_tag: u8,
}

impl VvcVideoProperties {
    pub fn try_new(hdr_wcg_idc: VvcHdrWcg, video_properties_tag: u8) -> Result<Self> {
        let max = match hdr_wcg_idc {
            VvcHdrWcg::Sdr | VvcHdrWcg::HdrWcg => 5,
            VvcHdrWcg::WcgOnly => 4,
            // Table 2-138 expressly allows private codes. Do not reinterpret them as CICP.
            VvcHdrWcg::NoIndication => 15,
        };
        if video_properties_tag > max {
            return Err(Error::descriptor_field(
                Self::F.video_properties_tag,
                video_properties_tag,
                "outside the assigned or private range for HDR_WCG_idc",
            ));
        }
        Ok(Self {
            hdr_wcg_idc,
            video_properties_tag,
        })
    }

    pub const fn hdr_wcg_idc(self) -> VvcHdrWcg {
        self.hdr_wcg_idc
    }

    pub const fn video_properties_tag(self) -> u8 {
        self.video_properties_tag
    }

    fn read(b: &mut impl BitCursor) -> Result<Self> {
        let f = Self::F;
        let hdr = b.try_map_bits(f.hdr_wcg_idc, 2, |v| VvcHdrWcg::try_from(v as u8))?;
        reserved_ones(b, f.reserved, 2)?;
        b.try_map_bits(f.video_properties_tag, 4, |v| Self::try_new(hdr, v as u8))
    }
}

impl InspectLabel for VvcVideoProperties {}

/// Inclusive bounds on TemporalId, not a guarantee that every layer is always present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_temporal_range", spec = media_standards::H222_0_V9, syntax = "2.6.129", semantics = "2.6.130")]
#[wire_transient(
    reserved_min,
    domain = Reserved,
    doc = "Five reserved one bits before temporal_id_min.",
    constraint = "2.1.131"
)]
#[wire_transient(
    reserved_max,
    domain = Reserved,
    doc = "Five reserved one bits before temporal_id_max.",
    constraint = "2.1.131"
)]
pub struct VvcTemporalRange {
    /// Lowest TemporalId carried by this elementary stream.
    #[wire(domain = Numeric, constraint = "2.1.160", constraint = "2.1.161")]
    temporal_id_min: u8,
    /// Highest TemporalId carried by this elementary stream.
    #[wire(domain = Numeric)]
    temporal_id_max: u8,
}

// H.266 §7.4.2.2 derives TemporalId from a nonzero three-bit nuh_temporal_id_plus1.
pub(super) const MAX_TEMPORAL_ID: u8 = 6;
const TEMPORAL_ID_PREFIX: u8 = 0b1111_1000;

impl VvcTemporalRange {
    pub fn try_new(temporal_id_min: u8, temporal_id_max: u8) -> Result<Self> {
        Self::check_min(temporal_id_min, None)?;
        if !(temporal_id_min..=MAX_TEMPORAL_ID).contains(&temporal_id_max) {
            return Err(Error::descriptor_field(
                Self::F.temporal_id_max,
                temporal_id_max,
                "expected temporal_id_min through 6",
            ));
        }
        Ok(Self {
            temporal_id_min,
            temporal_id_max,
        })
    }

    pub const fn temporal_id_min(self) -> u8 {
        self.temporal_id_min
    }

    pub const fn temporal_id_max(self) -> u8 {
        self.temporal_id_max
    }

    fn check_min(min: u8, stream: Option<VvcStreamType>) -> Result<u8> {
        let valid = match stream {
            Some(VvcStreamType::TemporalSubset) => (1..=MAX_TEMPORAL_ID).contains(&min),
            Some(VvcStreamType::VideoOrTemporalSubBitstream) => min == 0,
            None => min <= MAX_TEMPORAL_ID,
        };
        if !valid {
            return Err(Error::descriptor_field(
                Self::F.temporal_id_min,
                min,
                "TemporalId must be 0..=6, with layer zero only in the base stream",
            ));
        }
        Ok(min)
    }

    fn read(b: &mut impl BitCursor, stream: Option<VvcStreamType>) -> Result<Self> {
        let f = Self::F;
        reserved_ones(b, f.reserved_min, 5)?;
        let min = b.try_map_bits(f.temporal_id_min, 3, |v| Self::check_min(v as u8, stream))?;
        reserved_ones(b, f.reserved_max, 5)?;
        b.try_map_bits(f.temporal_id_max, 3, |v| Self::try_new(min, v as u8))
    }
}

impl InspectLabel for VvcTemporalRange {}

/// H.222.0 V9 Table 2-133, excluding the common descriptor header.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_video_descriptor", spec = media_standards::H222_0_V9, syntax = "2.6.129", semantics = "2.6.130")]
#[wire_transient(
    num_sub_profiles,
    domain = Numeric,
    doc = "Number of following 32-bit sub-profile identifiers."
)]
#[wire_scope(sub_profile, doc = "One sub-profile in signalling order.")]
#[wire_transient(
    reserved_zero_4bits,
    domain = Reserved,
    doc = "Four bits explicitly fixed to zero.",
    constraint = "2.6.130"
)]
#[wire_transient(
    temporal_layer_subset_flag,
    domain = Flag,
    doc = "Whether the descriptor contains temporal bounds.",
    constraint = "2.6.130"
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Five reserved one bits after the picture flags.",
    constraint = "2.1.131"
)]
pub struct VvcVideoDescriptor {
    /// Seven-bit H.266 profile indication for the stream or complete representation.
    #[wire(values = media_standards::VvcProfileIdc)]
    pub profile_idc: u8,
    /// Select the high tier instead of the main tier.
    #[wire(domain = Flag)]
    pub tier_flag: bool,
    /// H.266 general_sub_profile_idc values in signalling order.
    #[wire(domain = Identifier)]
    pub sub_profile_idc: Vec<u32>,
    /// VUI indication of progressive source pictures.
    #[wire(domain = Flag)]
    pub progressive_source_flag: bool,
    /// VUI indication of interlaced source pictures.
    #[wire(domain = Flag)]
    pub interlaced_source_flag: bool,
    /// Set to exclude frame packing arrangement SEI messages from the stream.
    #[wire(domain = Flag)]
    pub non_packed_constraint_flag: bool,
    /// Restrict the stream or complete representation to frame pictures.
    #[wire(domain = Flag)]
    pub frame_only_constraint_flag: bool,
    /// Level of the stream, complete representation or highest temporal sublayer.
    #[wire(values = media_standards::VvcLevelIdc)]
    pub level_idc: u8,
    /// VVC still pictures may be present.
    #[wire(domain = Flag)]
    pub vvc_still_present_flag: bool,
    /// VVC 24-hour pictures may be present.
    #[wire(domain = Flag)]
    pub vvc_24hr_picture_present_flag: bool,
    /// Signalled CICP combination and dynamic range category.
    #[wire(domain = Structure)]
    pub video_properties: VvcVideoProperties,
    /// Optional minimum and maximum temporal identifiers.
    #[wire(domain = Structure)]
    pub temporal_range: Option<VvcTemporalRange>,
}

const PROFILE_IDC_BITS: u32 = 7;
const SUB_PROFILE_BYTES: usize = 4;
const VIDEO_FIXED_BYTES: usize = 6;
const TEMPORAL_RANGE_BYTES: usize = 2;
const PICTURE_RESERVED: u8 = 0b0001_1111;
const PROPERTIES_RESERVED: u8 = 0b0011_0000;

impl VvcVideoDescriptor {
    pub(super) fn valid_length(len: usize) -> bool {
        len >= VIDEO_FIXED_BYTES && len.is_multiple_of(TEMPORAL_RANGE_BYTES)
    }

    fn check_presence(present: bool, stream: Option<VvcStreamType>) -> Result<bool> {
        if !present && stream == Some(VvcStreamType::TemporalSubset) {
            return Err(Error::descriptor_field(
                Self::F.temporal_layer_subset_flag,
                present,
                "a temporal video subset must signal its temporal bounds",
            ));
        }
        Ok(present)
    }

    pub(super) fn body_len(&self, stream: Option<VvcStreamType>) -> Result<usize> {
        if self.profile_idc >= 1 << PROFILE_IDC_BITS {
            return Err(Error::descriptor_field(
                Self::F.profile_idc,
                self.profile_idc,
                "expected a seven-bit profile",
            ));
        }
        Self::check_presence(self.temporal_range.is_some(), stream)?;
        if let Some(range) = self.temporal_range {
            VvcTemporalRange::check_min(range.temporal_id_min, stream)?;
        }
        let fixed =
            VIDEO_FIXED_BYTES + usize::from(self.temporal_range.is_some()) * TEMPORAL_RANGE_BYTES;
        if self.sub_profile_idc.len() > (usize::from(u8::MAX) - fixed) / SUB_PROFILE_BYTES {
            return Err(Error::descriptor_field(
                Self::F.num_sub_profiles,
                self.sub_profile_idc.len() as u64,
                "sub-profiles do not fit in descriptor_length",
            ));
        }
        Ok(fixed + self.sub_profile_idc.len() * SUB_PROFILE_BYTES)
    }

    pub(super) fn read(
        b: &mut impl BitCursor,
        len: usize,
        stream: Option<VvcStreamType>,
    ) -> Result<Self> {
        let f = Self::F;
        let profile_idc = b.u8_bits(f.profile_idc, PROFILE_IDC_BITS)?;
        let tier_flag = b.bit(f.tier_flag)?;
        // Four bytes per sub-profile and zero or two bytes for the temporal bounds.
        // This also bounds allocation before reading any repeated item.
        let variable = len - VIDEO_FIXED_BYTES;
        let count = b.try_map_bits(f.num_sub_profiles, 8, |v| {
            if v as usize != variable / SUB_PROFILE_BYTES {
                return Err(Error::descriptor_field(
                    f.num_sub_profiles,
                    v,
                    "count disagrees with descriptor_length",
                ));
            }
            Ok(v as u8)
        })?;
        let mut sub_profile_idc = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            sub_profile_idc.push(b.scope_indexed(f.sub_profile, u32::from(i), |b| {
                b.u32_bits(f.sub_profile_idc, 32)
            })?);
        }
        let progressive_source_flag = b.bit(f.progressive_source_flag)?;
        let interlaced_source_flag = b.bit(f.interlaced_source_flag)?;
        let non_packed_constraint_flag = b.bit(f.non_packed_constraint_flag)?;
        let frame_only_constraint_flag = b.bit(f.frame_only_constraint_flag)?;
        b.try_map_bits(f.reserved_zero_4bits, 4, |v| {
            if v != 0 {
                return Err(Error::descriptor_field(
                    f.reserved_zero_4bits,
                    v,
                    "expected zero",
                ));
            }
            Ok(())
        })?;
        let level_idc = b.u8_bits(f.level_idc, 8)?;
        let has_range = b.try_map_bit(f.temporal_layer_subset_flag, |flag| {
            if flag != (variable % SUB_PROFILE_BYTES == TEMPORAL_RANGE_BYTES) {
                return Err(Error::descriptor_field(
                    f.temporal_layer_subset_flag,
                    flag,
                    "temporal bounds disagree with descriptor_length",
                ));
            }
            Self::check_presence(flag, stream)
        })?;
        let vvc_still_present_flag = b.bit(f.vvc_still_present_flag)?;
        let vvc_24hr_picture_present_flag = b.bit(f.vvc_24hr_picture_present_flag)?;
        reserved_ones(b, f.reserved, 5)?;
        let video_properties = b.scope(f.video_properties, VvcVideoProperties::read)?;
        let temporal_range = has_range
            .then(|| b.scope(f.temporal_range, |b| VvcTemporalRange::read(b, stream)))
            .transpose()?;
        Ok(Self {
            profile_idc,
            tier_flag,
            sub_profile_idc,
            progressive_source_flag,
            interlaced_source_flag,
            non_packed_constraint_flag,
            frame_only_constraint_flag,
            level_idc,
            vvc_still_present_flag,
            vvc_24hr_picture_present_flag,
            video_properties,
            temporal_range,
        })
    }

    pub(super) fn write(&self, w: &mut ByteWriter<'_>) {
        w.write_u8((self.profile_idc << 1) | u8::from(self.tier_flag));
        w.write_u8(self.sub_profile_idc.len() as u8);
        for &id in &self.sub_profile_idc {
            w.write_u32_be(id);
        }
        w.write_u8(
            (u8::from(self.progressive_source_flag) << 7)
                | (u8::from(self.interlaced_source_flag) << 6)
                | (u8::from(self.non_packed_constraint_flag) << 5)
                | (u8::from(self.frame_only_constraint_flag) << 4),
        );
        w.write_u8(self.level_idc);
        w.write_u8(
            (u8::from(self.temporal_range.is_some()) << 7)
                | (u8::from(self.vvc_still_present_flag) << 6)
                | (u8::from(self.vvc_24hr_picture_present_flag) << 5)
                | PICTURE_RESERVED,
        );
        w.write_u8(
            (u8::from(self.video_properties.hdr_wcg_idc) << 6)
                | PROPERTIES_RESERVED
                | self.video_properties.video_properties_tag,
        );
        if let Some(range) = self.temporal_range {
            w.write_u8(TEMPORAL_ID_PREFIX | range.temporal_id_min);
            w.write_u8(TEMPORAL_ID_PREFIX | range.temporal_id_max);
        }
    }
}

/// Ratio N/K mapping the system clock frequency to the VVC time scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_clock_ratio", spec = media_standards::H222_0_V9, syntax = "2.6.131", semantics = "2.6.132")]
pub struct VvcClockRatio {
    /// Explicit numerator of the system clock ratio.
    #[wire(domain = Numeric, rename = "N")]
    pub n: NonZeroU32,
    /// Explicit denominator of the system clock ratio.
    #[wire(domain = Numeric, rename = "K")]
    pub k: NonZeroU32,
}

/// Preserve the original choice even when explicit parameters also represent 90 kHz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_clock", spec = media_standards::H222_0_V9, syntax = "2.6.131", semantics = "2.6.132")]
#[wire_transient(
    clock_90khz_flag,
    domain = Flag,
    rename = "90kHz_flag",
    doc = "Use the implicit 1/300 system clock ratio."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Seven reserved one bits after 90kHz_flag.",
    constraint = "2.1.131"
)]
pub enum VvcClock {
    Khz90,
    Explicit(VvcClockRatio),
}

/// Picture timing information present only when the descriptor signals a clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_timing_info", spec = media_standards::H222_0_V9, syntax = "2.6.131", semantics = "2.6.132")]
pub struct VvcTimingInfo {
    /// Mapping between the VVC time base and the system clock.
    #[wire(domain = Structure)]
    pub clock: VvcClock,
    /// Number of time_scale units per clock tick.
    #[wire(domain = Numeric)]
    pub num_units_in_tick: NonZeroU32,
}

impl VvcTimingInfo {
    /// §2.6.132 allows both the implicit 90-kHz clock and a coded N/K
    /// ratio. Compare their values without changing the wire representation.
    pub(super) fn equivalent(self, other: Self) -> bool {
        fn ratio(clock: VvcClock) -> (u64, u64) {
            match clock {
                VvcClock::Khz90 => (1, crate::PCR_EXTENSION_MOD),
                VvcClock::Explicit(r) => (u64::from(r.n.get()), u64::from(r.k.get())),
            }
        }
        let (n, k) = ratio(self.clock);
        let (other_n, other_k) = ratio(other.clock);
        self.num_units_in_tick == other.num_units_in_tick && n * other_k == other_n * k
    }
}

/// H.222.0 V9 Table 2-139, carried by the MPEG extension descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vvc_timing_and_hrd_descriptor", spec = media_standards::H222_0_V9, syntax = "2.6.131", semantics = "2.6.132")]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Six reserved one bits after the HRD flag.",
    constraint = "2.1.131"
)]
#[wire_transient(
    picture_and_timing_info_present_flag,
    domain = Flag,
    doc = "Whether clock and tick information follow."
)]
pub struct VvcTimingAndHrdDescriptor {
    /// Select the NAL HRD delivery schedule instead of the leak method.
    #[wire(domain = Flag)]
    pub hrd_management_valid_flag: bool,
    /// Optional time base and tick duration.
    #[wire(domain = Structure)]
    pub picture_and_timing_info: Option<VvcTimingInfo>,
}

const HRD_FLAGS_BYTES: usize = 1;
const HRD_90KHZ_BYTES: usize = HRD_FLAGS_BYTES + 1 + 4;
const HRD_EXPLICIT_BYTES: usize = HRD_90KHZ_BYTES + 2 * 4;
const HRD_RESERVED: u8 = 0b0111_1110;
const CLOCK_RESERVED: u8 = 0b0111_1111;

fn nonzero(b: &mut impl BitCursor, field: FieldSpec) -> Result<NonZeroU32> {
    b.try_map_bits(field, 32, |v| {
        NonZeroU32::new(v as u32)
            .ok_or_else(|| Error::descriptor_field(field, v, "clock parameter must be positive"))
    })
}

impl VvcTimingAndHrdDescriptor {
    pub(super) fn body_len(self) -> usize {
        match self.picture_and_timing_info.map(|info| info.clock) {
            None => HRD_FLAGS_BYTES,
            Some(VvcClock::Khz90) => HRD_90KHZ_BYTES,
            Some(VvcClock::Explicit(_)) => HRD_EXPLICIT_BYTES,
        }
    }

    pub(super) fn read(b: &mut impl BitCursor, len: usize) -> Result<Self> {
        let f = Self::F;
        let hrd_management_valid_flag = b.bit(f.hrd_management_valid_flag)?;
        reserved_ones(b, f.reserved, 6)?;
        let has_timing = b.try_map_bit(f.picture_and_timing_info_present_flag, |present| {
            if present != (len != HRD_FLAGS_BYTES) {
                return Err(Error::descriptor_field(
                    f.picture_and_timing_info_present_flag,
                    present,
                    "timing info disagrees with descriptor_length",
                ));
            }
            Ok(present)
        })?;
        let picture_and_timing_info = if has_timing {
            Some(b.scope(f.picture_and_timing_info, |b| -> Result<_> {
                let tf = VvcTimingInfo::F;
                let clock = b.scope(tf.clock, |b| -> Result<_> {
                    let cf = VvcClock::F;
                    let khz90 = b.try_map_bit(cf.clock_90khz_flag, |flag| {
                        if len
                            != if flag {
                                HRD_90KHZ_BYTES
                            } else {
                                HRD_EXPLICIT_BYTES
                            }
                        {
                            return Err(Error::descriptor_field(
                                cf.clock_90khz_flag,
                                flag,
                                "clock parameters disagree with descriptor_length",
                            ));
                        }
                        Ok(flag)
                    })?;
                    reserved_ones(b, cf.reserved, 7)?;
                    if khz90 {
                        Ok(VvcClock::Khz90)
                    } else {
                        let rf = VvcClockRatio::F;
                        Ok(VvcClock::Explicit(VvcClockRatio {
                            n: nonzero(b, rf.n)?,
                            k: nonzero(b, rf.k)?,
                        }))
                    }
                })?;
                Ok(VvcTimingInfo {
                    clock,
                    num_units_in_tick: nonzero(b, tf.num_units_in_tick)?,
                })
            })?)
        } else {
            None
        };
        Ok(Self {
            hrd_management_valid_flag,
            picture_and_timing_info,
        })
    }

    pub(super) fn write(self, w: &mut ByteWriter<'_>) {
        w.write_u8(
            (u8::from(self.hrd_management_valid_flag) << 7)
                | HRD_RESERVED
                | u8::from(self.picture_and_timing_info.is_some()),
        );
        if let Some(info) = self.picture_and_timing_info {
            w.write_u8((u8::from(info.clock == VvcClock::Khz90) << 7) | CLOCK_RESERVED);
            if let VvcClock::Explicit(VvcClockRatio { n, k }) = info.clock {
                w.write_u32_be(n.get());
                w.write_u32_be(k.get());
            }
            w.write_u32_be(info.num_units_in_tick.get());
        }
    }
}
