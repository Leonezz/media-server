use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    boxes::{
        CompactSampleToGroupBox, LevelAssignmentBox, ProtectionSystemSpecificHeaderBox,
        SampleDependencyTypeBox, SampleGroupDescriptionBox, SampleGroupMapping, SampleToGroupBox,
        TrackExtensionPropertiesBox,
        cenc::{
            SampleAuxiliaryInformationOffsetsBox, SampleAuxiliaryInformationSizesBox,
            SampleEncryptionBox,
        },
    },
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{FullBoxHeader, decode_child_boxes, encode_box, finish_exact_sub},
};

// The four two-bit codes have different meanings, including for code 3.
// They also occupy the corresponding bit pairs of each packed sdtp byte.
wire_codec::value_table! {
    LeadingSample, "mp4.sample_flags.is_leading", media_standards::ISO_14496_12_2026, "8.6.4.3",
    [
        (Exact(0), Unspecified, "Unknown", "Leading status is unknown."),
        (Exact(1), Assigned, "DependentLeading", "A leading sample requiring data before the referenced intra picture."),
        (Exact(2), Assigned, "NotLeading", "The sample is not a leading sample."),
        (Exact(3), Assigned, "DecodableLeading", "A leading sample decodable without data before the referenced intra picture."),
    ]
}

wire_codec::value_table! {
    SampleDependency, "mp4.sample_flags.depends_on", media_standards::ISO_14496_12_2026, "8.6.4.3",
    [
        (Exact(0), Unspecified, "Unknown", "Dependencies of this sample are unknown."),
        (Exact(1), Assigned, "Dependent", "Decoding requires other samples."),
        (Exact(2), Assigned, "Independent", "Decoding requires no other samples."),
        (Exact(3), Reserved, "Reserved", "Reserved dependency indicator."),
    ]
}

wire_codec::value_table! {
    SampleDependants, "mp4.sample_flags.is_depended_on", media_standards::ISO_14496_12_2026, "8.6.4.3",
    [
        (Exact(0), Unspecified, "Unknown", "It is unknown whether other samples depend on this one."),
        (Exact(1), Assigned, "Referenced", "Other samples may depend on this sample."),
        (Exact(2), Assigned, "Disposable", "No other sample depends on this sample."),
        (Exact(3), Reserved, "Reserved", "Reserved dependency indicator."),
    ]
}

wire_codec::value_table! {
    SampleRedundancy, "mp4.sample_flags.has_redundancy", media_standards::ISO_14496_12_2026, "8.6.4.3",
    [
        (Exact(0), Unspecified, "Unknown", "The presence of redundant coding is unknown."),
        (Exact(1), Assigned, "Redundant", "The sample contains redundant coding."),
        (Exact(2), Assigned, "NoRedundancy", "The sample has no redundant coding."),
        (Exact(3), Reserved, "Reserved", "Reserved redundancy indicator."),
    ]
}

/// 32-bit `SampleFlags` bitfield.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, WireSchema)]
#[wire(name = "sample_flags", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.3.1")]
#[wire_scope(
    bits,
    doc = "32-bit big-endian packed bitfield encoding sample dependency, padding, sync, and degradation priority flags."
)]
#[wire_transient(
    reserved_4bits,
    domain = Reserved,
    doc = "4 reserved leading bits (MSB bits 31..28, written as 0)."
)]
pub struct SampleFlags {
    /// 2-bit leading-sample flag (0 = unknown, 1 = leading with prior dependency, 2 = not leading, 3 = decodable leading).
    #[wire(values = LeadingSample)]
    pub is_leading: u8,
    /// 2-bit sample dependency indicator (0 = unknown, 1 = depends on others, 2 = independent / I-picture, 3 = reserved).
    #[wire(values = SampleDependency)]
    pub sample_depends_on: u8,
    /// 2-bit indicator of whether other samples depend on this one (0 = unknown, 1 = depended on, 2 = disposable, 3 = reserved).
    #[wire(values = SampleDependants)]
    pub sample_is_depended_on: u8,
    /// 2-bit redundant-coding indicator (0 = unknown, 1 = has redundant coding, 2 = no redundant coding, 3 = reserved).
    #[wire(values = SampleRedundancy)]
    pub sample_has_redundancy: u8,
    /// 3-bit count (0..=7) of trailing padding bits at the end of the sample.
    #[wire(domain = Numeric)]
    pub sample_padding_value: u8,
    /// A set bit marks a non-sync sample. A clear bit marks a sync sample.
    #[wire(domain = Flag)]
    pub sample_is_non_sync_sample: bool,
    /// Priority assigned to this sample for deciding which samples to drop when delivery bandwidth is constrained.
    #[wire(domain = Numeric)]
    pub sample_degradation_priority: u16,
}

impl SampleFlags {
    pub const fn from_raw(raw: u32) -> Self {
        Self {
            is_leading: ((raw >> 26) & 0x03) as u8,
            sample_depends_on: ((raw >> 24) & 0x03) as u8,
            sample_is_depended_on: ((raw >> 22) & 0x03) as u8,
            sample_has_redundancy: ((raw >> 20) & 0x03) as u8,
            sample_padding_value: ((raw >> 17) & 0x07) as u8,
            sample_is_non_sync_sample: ((raw >> 16) & 0x01) != 0,
            sample_degradation_priority: (raw & 0xFFFF) as u16,
        }
    }

    pub const fn to_raw(self) -> u32 {
        (((self.is_leading as u32) & 0x03) << 26)
            | (((self.sample_depends_on as u32) & 0x03) << 24)
            | (((self.sample_is_depended_on as u32) & 0x03) << 22)
            | (((self.sample_has_redundancy as u32) & 0x03) << 20)
            | (((self.sample_padding_value as u32) & 0x07) << 17)
            | (if self.sample_is_non_sync_sample {
                1u32 << 16
            } else {
                0
            })
            | (self.sample_degradation_priority as u32)
    }

    #[inline]
    pub const fn is_sync(self) -> bool {
        !self.sample_is_non_sync_sample
    }

    /// Standard IDR / sync sample flags (`sample_depends_on = 2`, `non_sync = false`).
    pub const fn keyframe() -> Self {
        Self {
            is_leading: 0,
            sample_depends_on: 2,
            sample_is_depended_on: 0,
            sample_has_redundancy: 0,
            sample_padding_value: 0,
            sample_is_non_sync_sample: false,
            sample_degradation_priority: 0,
        }
    }

    /// Standard non-sync sample flags (`sample_depends_on = 1`, `non_sync = true`).
    pub const fn non_sync() -> Self {
        Self {
            is_leading: 0,
            sample_depends_on: 1,
            sample_is_depended_on: 0,
            sample_has_redundancy: 0,
            sample_padding_value: 0,
            sample_is_non_sync_sample: true,
            sample_degradation_priority: 0,
        }
    }
}

impl WireInspect for SampleFlags {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        c.msb_fields::<4, _, _, Mp4FormatError, _>(f.bits, |b| {
            let _reserved = b.u8_bits(f.reserved_4bits, 4)?;
            let is_leading = b.u8_bits(f.is_leading, 2)?;
            let sample_depends_on = b.u8_bits(f.sample_depends_on, 2)?;
            let sample_is_depended_on = b.u8_bits(f.sample_is_depended_on, 2)?;
            let sample_has_redundancy = b.u8_bits(f.sample_has_redundancy, 2)?;
            let sample_padding_value = b.u8_bits(f.sample_padding_value, 3)?;
            let sample_is_non_sync_sample = b.bit(f.sample_is_non_sync_sample)?;
            let sample_degradation_priority = b.u16_bits(f.sample_degradation_priority, 16)?;
            Ok(Self {
                is_leading,
                sample_depends_on,
                sample_is_depended_on,
                sample_has_redundancy,
                sample_padding_value,
                sample_is_non_sync_sample,
                sample_degradation_priority,
            })
        })
    }
}

impl WireDecode for SampleFlags {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleFlags {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u32_be(self.to_raw());
        Ok(())
    }
}

/// `MovieExtendsHeaderBox` (`mehd` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "mehd", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.2.2", semantics = "8.8.2.3", constraint = "8.8.2.1")]
pub struct MovieExtendsHeaderBox {
    /// FullBox version and flags. Version 0 stores fragment_duration as 32-bit and version 1 as 64-bit.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Total duration of the movie including all movie fragments in mvhd timescale ticks (32-bit in v0, 64-bit in v1).
    #[wire(domain = Numeric, unit = "ticks")]
    pub fragment_duration: u64,
}

impl WireInspect for MovieExtendsHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::MEHD)
        })?;
        let fragment_duration = if full_header.version == 0 {
            u64::from(c.u32_be(f.fragment_duration)?)
        } else {
            c.u64_be(f.fragment_duration)?
        };
        Ok(Self {
            full_header,
            fragment_duration,
        })
    }
}

impl WireDecode for MovieExtendsHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MovieExtendsHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        FullBoxHeader::require_v0_v1(FourCC::MEHD, self.full_header.version)?;
        if self.full_header.version == 0 {
            let value = u32::try_from(self.fragment_duration)
                .map_err(|_| Mp4FormatError::SizeOverflow("mehd v0 fragment_duration"))?;
            self.full_header.encode(writer)?;
            writer.write_u32_be(value);
        } else {
            self.full_header.encode(writer)?;
            writer.write_u64_be(self.fragment_duration);
        }
        Ok(())
    }
}

/// `TrackExtendsBox` (`trex` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "trex", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.3.2", semantics = "8.8.3.3", constraint = "8.8.3.1")]
pub struct TrackExtendsBox {
    /// Version 0. Flag bit 0 indicates that timescale divided by default_sample_duration also estimates the sample rate.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Track identifier matching tkhd.track_id for which these fragment defaults apply.
    #[wire(domain = Identifier)]
    pub track_id: u32,
    /// Default 1-based sample description index into stsd used when tfhd omits sample_description_index.
    #[wire(domain = Numeric)]
    pub default_sample_description_index: u32,
    /// Default sample duration in track mdhd timescale ticks used when omitted from tfhd and trun.
    #[wire(domain = Numeric, unit = "ticks")]
    pub default_sample_duration: u32,
    /// Default sample size in bytes used when omitted from tfhd and trun.
    #[wire(domain = Numeric, unit = "bytes")]
    pub default_sample_size: u32,
    /// Default 32-bit sample flags applied to samples when omitted from tfhd and trun.
    #[wire(domain = Structure)]
    pub default_sample_flags: SampleFlags,
}

impl TrackExtendsBox {
    fn check_duration(flags: u32, duration: u32) -> Mp4FormatResult<u32> {
        const IS_FRAMERATE_ESTIMATE: u32 = 1;
        if flags & IS_FRAMERATE_ESTIMATE != 0 && duration == 0 {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::TREX,
                field: "default_sample_duration",
                reason: "a frame rate estimate requires a nonzero duration".into(),
            });
        }
        Ok(duration)
    }
}

impl WireInspect for TrackExtendsBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::TREX))?;
        let track_id = c.u32_be(f.track_id)?;
        let default_sample_description_index = c.u32_be(f.default_sample_description_index)?;
        let default_sample_duration = c.try_map_u32_be(f.default_sample_duration, |duration| {
            Self::check_duration(full_header.flags, duration)
        })?;
        let default_sample_size = c.u32_be(f.default_sample_size)?;
        let default_sample_flags = c.scope(f.default_sample_flags, SampleFlags::decode_wire)?;
        Ok(Self {
            full_header,
            track_id,
            default_sample_description_index,
            default_sample_duration,
            default_sample_size,
            default_sample_flags,
        })
    }
}

impl WireDecode for TrackExtendsBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackExtendsBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        Self::check_duration(self.full_header.flags, self.default_sample_duration)?;
        self.full_header.encode_v0(writer, FourCC::TREX)?;
        writer.write_u32_be(self.track_id);
        writer.write_u32_be(self.default_sample_description_index);
        writer.write_u32_be(self.default_sample_duration);
        writer.write_u32_be(self.default_sample_size);
        self.default_sample_flags.encode(writer)?;
        Ok(())
    }
}

/// `MovieExtendsBox` (`mvex`).
#[derive(Debug, Clone, PartialEq, Eq, Default, WireSchema)]
#[wire(name = "mvex", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.1.2", constraint = "8.8.1.1")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry parsed sequentially inside mvex."
)]
#[wire_scope(
    box_header,
    doc = "Standard box header delimiting a child box inside mvex."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload byte range of a child box inside mvex."
)]
#[wire_transient(
    unknown_box,
    domain = Opaque,
    doc = "Unrecognized or duplicate child box payload skipped inside mvex."
)]
pub struct MovieExtendsBox {
    /// Optional MovieExtendsHeaderBox (mehd) declaring the overall duration across all movie fragments.
    #[wire(domain = Structure)]
    pub mehd: Option<MovieExtendsHeaderBox>,
    /// Per-track TrackExtendsBox (trex) entries supplying default fragment sample metadata, indexed in encounter order.
    #[wire(domain = Structure)]
    pub trexs: Vec<TrackExtendsBox>,
    /// Optional LevelAssignmentBox (leva) assigning tracks or sample groups to scalability or indexing levels.
    #[wire(domain = Structure)]
    pub leva: Option<LevelAssignmentBox>,
    /// Optional TrackExtensionPropertiesBox (trep) entries carrying additional per-track extension boxes, indexed in encounter order.
    #[wire(domain = Structure)]
    pub treps: Vec<TrackExtensionPropertiesBox>,
}

impl MovieExtendsBox {
    pub fn trex_for_track(&self, track_id: u32) -> Option<&TrackExtendsBox> {
        self.trexs.iter().find(|t| t.track_id == track_id)
    }
}

impl WireInspect for MovieExtendsBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut mehd = None;
        let mut trexs = Vec::new();
        let mut leva = None;
        let mut treps = Vec::new();
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::MEHD && mehd.is_none() {
                let parsed = sub.scope(f.mehd, MovieExtendsHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                mehd = Some(parsed);
            } else if t == FourCC::TREX {
                let idx = trexs.len() as u32;
                let parsed = sub.scope_indexed(f.trexs, idx, TrackExtendsBox::decode_wire)?;
                finish_exact_sub(sub)?;
                trexs.push(parsed);
            } else if t == FourCC::LEVA && leva.is_none() {
                let parsed = sub.scope(f.leva, LevelAssignmentBox::decode_wire)?;
                finish_exact_sub(sub)?;
                leva = Some(parsed);
            } else if t == FourCC::TREP {
                let idx = treps.len() as u32;
                let parsed =
                    sub.scope_indexed(f.treps, idx, TrackExtensionPropertiesBox::decode_wire)?;
                finish_exact_sub(sub)?;
                treps.push(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        Ok(Self {
            mehd,
            trexs,
            leva,
            treps,
        })
    }
}

impl WireDecode for MovieExtendsBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MovieExtendsBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            if let Some(mehd) = &self.mehd {
                writer.write_slice(&encode_box(FourCC::MEHD, mehd)?);
            }
            for trex in &self.trexs {
                writer.write_slice(&encode_box(FourCC::TREX, trex)?);
            }
            if let Some(leva) = &self.leva {
                writer.write_slice(&encode_box(FourCC::LEVA, leva)?);
            }
            for trep in &self.treps {
                writer.write_slice(&encode_box(FourCC::TREP, trep)?);
            }
            Ok(())
        })
    }
}

/// `MovieFragmentHeaderBox` (`mfhd` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "mfhd", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.5.2", semantics = "8.8.5.3")]
pub struct MovieFragmentHeaderBox {
    /// FullBox version and flags for this movie fragment header.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Sequence number identifying this movie fragment in stream order.
    #[wire(domain = Numeric)]
    pub sequence_number: u32,
}

impl WireInspect for MovieFragmentHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::MFHD))?;
        let sequence_number = c.u32_be(f.sequence_number)?;
        Ok(Self {
            full_header,
            sequence_number,
        })
    }
}

impl WireDecode for MovieFragmentHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MovieFragmentHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::MFHD)?;
        writer.write_u32_be(self.sequence_number);
        Ok(())
    }
}

/// Flags defined for `TrackFragmentHeaderBox` (`tfhd`, ISO/IEC 14496-12 §8.8.7).
pub struct TfhdFlags;

impl TfhdFlags {
    pub const BASE_DATA_OFFSET_PRESENT: u32 = 0x00_0001;
    pub const SAMPLE_DESCRIPTION_INDEX_PRESENT: u32 = 0x00_0002;
    pub const DEFAULT_SAMPLE_DURATION_PRESENT: u32 = 0x00_0008;
    pub const DEFAULT_SAMPLE_SIZE_PRESENT: u32 = 0x00_0010;
    pub const DEFAULT_SAMPLE_FLAGS_PRESENT: u32 = 0x00_0020;
    pub const DURATION_IS_EMPTY: u32 = 0x01_0000;
    pub const DEFAULT_BASE_IS_MOOF: u32 = 0x02_0000;
}

/// `TrackFragmentHeaderBox` (`tfhd` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "tfhd", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.7.2", semantics = "8.8.7.3", constraint = "8.8.7.1")]
pub struct TrackFragmentHeaderBox {
    /// Version 0 flags select optional fields. Bit 16 signals an empty duration and bit 17 selects a moof-relative base.
    /// An explicit base offset takes precedence over default-base-is-moof, which requires iso5 or later.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Track identifier matching tkhd.track_id for the samples in this track fragment.
    #[wire(domain = Identifier)]
    pub track_id: u32,
    /// File byte offset for fragment data. If omitted, use the moof start for the first traf or default-base-is-moof, otherwise the previous traf's data end.
    #[wire(domain = Numeric, hex)]
    pub base_data_offset: Option<u64>,
    /// Optional 1-based sample description index into stsd overriding trex, present when flags bit 0x000002 is set.
    #[wire(domain = Numeric)]
    pub sample_description_index: Option<u32>,
    /// Optional default sample duration in track mdhd timescale ticks overriding trex, present when flags bit 0x000008 is set.
    #[wire(domain = Numeric, unit = "ticks")]
    pub default_sample_duration: Option<u32>,
    /// Optional default sample size in bytes overriding trex, present when flags bit 0x000010 is set.
    #[wire(domain = Numeric, unit = "bytes")]
    pub default_sample_size: Option<u32>,
    /// Optional default 32-bit sample flags overriding trex, present when flags bit 0x000020 is set.
    #[wire(domain = Structure)]
    pub default_sample_flags: Option<SampleFlags>,
}

impl TrackFragmentHeaderBox {
    #[inline]
    pub const fn duration_is_empty(&self) -> bool {
        (self.full_header.flags & TfhdFlags::DURATION_IS_EMPTY) != 0
    }

    #[inline]
    pub const fn default_base_is_moof(&self) -> bool {
        (self.full_header.flags & TfhdFlags::DEFAULT_BASE_IS_MOOF) != 0
    }
}

impl WireInspect for TrackFragmentHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::TFHD))?;
        let flags = full_header.flags;
        let track_id = c.u32_be(f.track_id)?;
        let base_data_offset = if (flags & TfhdFlags::BASE_DATA_OFFSET_PRESENT) != 0 {
            Some(c.u64_be(f.base_data_offset)?)
        } else {
            None
        };
        let sample_description_index = if (flags & TfhdFlags::SAMPLE_DESCRIPTION_INDEX_PRESENT) != 0
        {
            Some(c.u32_be(f.sample_description_index)?)
        } else {
            None
        };
        let default_sample_duration = if (flags & TfhdFlags::DEFAULT_SAMPLE_DURATION_PRESENT) != 0 {
            Some(c.u32_be(f.default_sample_duration)?)
        } else {
            None
        };
        let default_sample_size = if (flags & TfhdFlags::DEFAULT_SAMPLE_SIZE_PRESENT) != 0 {
            Some(c.u32_be(f.default_sample_size)?)
        } else {
            None
        };
        let default_sample_flags = if (flags & TfhdFlags::DEFAULT_SAMPLE_FLAGS_PRESENT) != 0 {
            Some(c.scope(f.default_sample_flags, SampleFlags::decode_wire)?)
        } else {
            None
        };
        Ok(Self {
            full_header,
            track_id,
            base_data_offset,
            sample_description_index,
            default_sample_duration,
            default_sample_size,
            default_sample_flags,
        })
    }
}

impl WireDecode for TrackFragmentHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackFragmentHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let mut effective_flags = self.full_header.flags
            & (TfhdFlags::DURATION_IS_EMPTY | TfhdFlags::DEFAULT_BASE_IS_MOOF);
        if self.base_data_offset.is_some() {
            effective_flags |= TfhdFlags::BASE_DATA_OFFSET_PRESENT;
        }
        if self.sample_description_index.is_some() {
            effective_flags |= TfhdFlags::SAMPLE_DESCRIPTION_INDEX_PRESENT;
        }
        if self.default_sample_duration.is_some() {
            effective_flags |= TfhdFlags::DEFAULT_SAMPLE_DURATION_PRESENT;
        }
        if self.default_sample_size.is_some() {
            effective_flags |= TfhdFlags::DEFAULT_SAMPLE_SIZE_PRESENT;
        }
        if self.default_sample_flags.is_some() {
            effective_flags |= TfhdFlags::DEFAULT_SAMPLE_FLAGS_PRESENT;
        }
        FullBoxHeader::new(self.full_header.version, effective_flags)
            .encode_v0(writer, FourCC::TFHD)?;
        writer.write_u32_be(self.track_id);
        if let Some(v) = self.base_data_offset {
            writer.write_u64_be(v);
        }
        if let Some(v) = self.sample_description_index {
            writer.write_u32_be(v);
        }
        if let Some(v) = self.default_sample_duration {
            writer.write_u32_be(v);
        }
        if let Some(v) = self.default_sample_size {
            writer.write_u32_be(v);
        }
        if let Some(v) = self.default_sample_flags {
            v.encode(writer)?;
        }
        Ok(())
    }
}

/// `TrackFragmentBaseMediaDecodeTimeBox` (`tfdt` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "tfdt", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.12.2", semantics = "8.8.12.3", constraint = "8.8.12.1", reference(spec = media_standards::ISO_14496_12_2026, role = informative, clause = "3.1.10"))]
pub struct TrackFragmentDecodeTimeBox {
    /// FullBox version and flags. Version 0 stores base_media_decode_time as 32-bit and version 1 as 64-bit.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Decode time of the first sample in this fragment before applying edits, in track timescale ticks.
    /// It equals the sum of earlier decode durations, extending the preceding sample if necessary.
    #[wire(domain = Numeric, unit = "ticks")]
    pub base_media_decode_time: u64,
}

impl WireInspect for TrackFragmentDecodeTimeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::TFDT)
        })?;
        let base_media_decode_time = if full_header.version == 0 {
            u64::from(c.u32_be(f.base_media_decode_time)?)
        } else {
            c.u64_be(f.base_media_decode_time)?
        };
        Ok(Self {
            full_header,
            base_media_decode_time,
        })
    }
}

impl WireDecode for TrackFragmentDecodeTimeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackFragmentDecodeTimeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        FullBoxHeader::require_v0_v1(FourCC::TFDT, self.full_header.version)?;
        if self.full_header.version == 0 {
            let value = u32::try_from(self.base_media_decode_time)
                .map_err(|_| Mp4FormatError::SizeOverflow("tfdt v0 base_media_decode_time"))?;
            self.full_header.encode(writer)?;
            writer.write_u32_be(value);
        } else {
            self.full_header.encode(writer)?;
            writer.write_u64_be(self.base_media_decode_time);
        }
        Ok(())
    }
}

/// Flags defined for `TrackRunBox` (`trun`, ISO/IEC 14496-12 §8.8.8).
pub struct TrunFlags;

impl TrunFlags {
    pub const DATA_OFFSET_PRESENT: u32 = 0x00_0001;
    pub const FIRST_SAMPLE_FLAGS_PRESENT: u32 = 0x00_0004;
    pub const SAMPLE_DURATION_PRESENT: u32 = 0x00_0100;
    pub const SAMPLE_SIZE_PRESENT: u32 = 0x00_0200;
    pub const SAMPLE_FLAGS_PRESENT: u32 = 0x00_0400;
    pub const SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT: u32 = 0x00_0800;
    const PER_RUN: u32 = Self::DATA_OFFSET_PRESENT | Self::FIRST_SAMPLE_FLAGS_PRESENT;
    const PER_SAMPLE: u32 = Self::SAMPLE_DURATION_PRESENT
        | Self::SAMPLE_SIZE_PRESENT
        | Self::SAMPLE_FLAGS_PRESENT
        | Self::SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT;

    fn check_sample_flags(flags: u32) -> Mp4FormatResult<()> {
        if flags & Self::FIRST_SAMPLE_FLAGS_PRESENT != 0 && flags & Self::SAMPLE_FLAGS_PRESENT != 0
        {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::TRUN,
                field: "flags",
                reason: "first_sample_flags and per-sample flags are mutually exclusive".into(),
            });
        }
        Ok(())
    }
}

/// Single sample entry inside `TrackRunBox` (`trun`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, WireSchema)]
#[wire(name = "trun_sample", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.8.2", semantics = "8.8.8.3", constraint = "8.8.8.1")]
#[wire_transient(
    extra_sample_word,
    domain = Contextual,
    doc = "One word per unrecognized set bit in trun flags 8 to 15 for this sample. The extension defining that bit supplies the meaning."
)]
pub struct TrunSample {
    /// Optional sample duration in track mdhd timescale ticks, present when trun flags bit 0x000100 is set.
    #[wire(domain = Numeric, unit = "ticks")]
    pub duration: Option<u32>,
    /// Optional sample size in bytes, present when trun flags bit 0x000200 is set.
    #[wire(domain = Numeric, unit = "bytes")]
    pub size: Option<u32>,
    /// Optional per-sample 32-bit SampleFlags, present when trun flags bit 0x000400 is set.
    #[wire(domain = Structure)]
    pub flags: Option<SampleFlags>,
    /// Optional PTS-minus-DTS offset in track mdhd timescale ticks (unsigned u32 in trun v0, signed i32 in v1), present when flags bit 0x000800 is set.
    #[wire(domain = Numeric, unit = "ticks")]
    pub composition_time_offset: Option<i64>,
}

const MAX_ZERO_FIELD_SAMPLES: u32 = 1_000_000;

impl TrunSample {
    fn column_flags(&self) -> u32 {
        let mut flags = 0;
        if self.duration.is_some() {
            flags |= TrunFlags::SAMPLE_DURATION_PRESENT;
        }
        if self.size.is_some() {
            flags |= TrunFlags::SAMPLE_SIZE_PRESENT;
        }
        if self.flags.is_some() {
            flags |= TrunFlags::SAMPLE_FLAGS_PRESENT;
        }
        if self.composition_time_offset.is_some() {
            flags |= TrunFlags::SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT;
        }
        flags
    }
}

impl WireInspectWith<(u8, u32)> for TrunSample {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (version, flags): (u8, u32),
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let duration = if (flags & TrunFlags::SAMPLE_DURATION_PRESENT) != 0 {
            Some(c.u32_be(f.duration)?)
        } else {
            None
        };
        let size = if (flags & TrunFlags::SAMPLE_SIZE_PRESENT) != 0 {
            Some(c.u32_be(f.size)?)
        } else {
            None
        };
        let sample_flags = if (flags & TrunFlags::SAMPLE_FLAGS_PRESENT) != 0 {
            Some(c.scope(f.flags, SampleFlags::decode_wire)?)
        } else {
            None
        };
        let composition_time_offset =
            if (flags & TrunFlags::SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT) != 0 {
                let off = if version == 0 {
                    i64::from(c.u32_be(f.composition_time_offset)?)
                } else {
                    i64::from(c.i32_be(f.composition_time_offset)?)
                };
                Some(off)
            } else {
                None
            };
        for idx in 0..(flags & 0xff00 & !TrunFlags::PER_SAMPLE).count_ones() {
            c.u32_be_indexed(f.extra_sample_word, idx)?;
        }
        Ok(Self {
            duration,
            size,
            flags: sample_flags,
            composition_time_offset,
        })
    }
}

/// `TrackRunBox` (`trun` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "trun", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.8.2", semantics = "8.8.8.3", constraint = "8.8.8.1")]
#[wire_transient(
    extra_run_word,
    domain = Contextual,
    doc = "One word per unrecognized set bit in trun flags 0 to 7 for the whole run. The extension defining that bit supplies the meaning."
)]
pub struct TrackRunBox {
    /// FullBox version (0 = unsigned, 1 = signed composition offsets) and trun flags selecting data_offset (0x000001), first_sample_flags (0x000004), and per-sample columns (0x000100..0x000800).
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Number of samples in this track run, matching the row count of samples.
    #[wire(domain = Numeric)]
    pub sample_count: u32,
    /// Optional signed 32-bit byte offset added to the tfhd base data offset to locate the first sample of this run, present when flags bit 0x000001 is set.
    #[wire(domain = Numeric)]
    pub data_offset: Option<i32>,
    /// Optional first-sample override (0x000004). It excludes the per-sample flags column (0x000400).
    #[wire(domain = Structure)]
    pub first_sample_flags: Option<SampleFlags>,
    /// Per-sample entries indexed by sample order (0..sample_count) containing the columns enabled by trun flags 0x000100..0x000800.
    #[wire(domain = Structure)]
    pub samples: Vec<TrunSample>,
}

impl TrackRunBox {
    pub(crate) fn read_prefix<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<(FullBoxHeader, u32)> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            let header = FullBoxHeader::decode_v0_v1(c, FourCC::TRUN)?;
            TrunFlags::check_sample_flags(header.flags)
                .map_err(|e| c.field_error(FullBoxHeader::F.flags, e))?;
            Ok::<_, Mp4FormatError>(header)
        })?;
        let sample_count = c.u32_be(f.sample_count)?;
        Ok((full_header, sample_count))
    }
}

impl WireInspect for TrackRunBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (full_header, sample_count) = Self::read_prefix(c)?;
        let flags = full_header.flags;
        let data_offset = if (flags & TrunFlags::DATA_OFFSET_PRESENT) != 0 {
            Some(c.i32_be(f.data_offset)?)
        } else {
            None
        };
        let first_sample_flags = if (flags & TrunFlags::FIRST_SAMPLE_FLAGS_PRESENT) != 0 {
            Some(c.scope(f.first_sample_flags, SampleFlags::decode_wire)?)
        } else {
            None
        };

        // §8.8.8.1 sizes both parts by the set bits, including columns
        // added by later specifications. Unknown words still have a wire span.
        let extra = flags & 0xff & !TrunFlags::PER_RUN;
        for idx in 0..extra.count_ones() {
            c.u32_be_indexed(f.extra_run_word, idx)?;
        }
        let per_sample_bytes = (flags & 0xff00).count_ones() as usize * 4;

        let count = sample_count as usize;
        if per_sample_bytes == 0 {
            if sample_count > MAX_ZERO_FIELD_SAMPLES {
                return Err(Mp4FormatError::SizeOverflow("trun zero-field sample count"));
            }
            return Ok(Self {
                full_header,
                sample_count,
                data_offset,
                first_sample_flags,
                samples: vec![TrunSample::default(); count],
            });
        }

        let expected = count
            .checked_mul(per_sample_bytes)
            .ok_or(Mp4FormatError::SizeOverflow("trun samples"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::TRUN,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }

        let samples = c.table_entries(f.samples, count, |ec, idx| {
            ec.scope_indexed(f.samples, idx, |sc| {
                TrunSample::decode_wire_with(sc, (full_header.version, flags))
            })
        })?;

        Ok(Self {
            full_header,
            sample_count,
            data_offset,
            first_sample_flags,
            samples,
        })
    }
}

impl WireDecode for TrackRunBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackRunBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        FullBoxHeader::require_v0_v1(FourCC::TRUN, self.full_header.version)?;
        TrunFlags::check_sample_flags(self.full_header.flags)?;
        if self.full_header.flags & !(TrunFlags::PER_RUN | TrunFlags::PER_SAMPLE) != 0 {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::TRUN,
                field: "flags",
                reason: "cannot write unrecognized trun extensions without their data".into(),
            });
        }
        let mut effective_flags = 0u32;
        if self.data_offset.is_some() {
            effective_flags |= TrunFlags::DATA_OFFSET_PRESENT;
        }
        if self.first_sample_flags.is_some() {
            effective_flags |= TrunFlags::FIRST_SAMPLE_FLAGS_PRESENT;
        }
        // A trun describes columns, not per-row presence bits. No row may
        // lose a value or acquire a fabricated zero from another row.
        let columns = self.full_header.flags & TrunFlags::PER_SAMPLE
            | self.samples.first().map_or(0, TrunSample::column_flags);
        TrunFlags::check_sample_flags(effective_flags | columns)?;
        let count = if self.samples.is_empty() {
            if self.sample_count != 0 && columns != 0 {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::TRUN,
                    field: "sample_count",
                    reason: "sample fields require a row for each sample".into(),
                });
            }
            self.sample_count
        } else {
            u32::try_from(self.samples.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("trun sample count"))?
        };
        if columns == 0 && count > MAX_ZERO_FIELD_SAMPLES {
            return Err(Mp4FormatError::SizeOverflow("trun zero-field sample count"));
        }
        writer.transaction(|writer| {
            FullBoxHeader::new(self.full_header.version, effective_flags | columns)
                .encode(writer)?;
            writer.write_u32_be(count);
            if let Some(off) = self.data_offset {
                writer.write_i32_be(off);
            }
            if let Some(flags) = self.first_sample_flags {
                flags.encode(writer)?;
            }
            for sample in &self.samples {
                if sample.column_flags() != columns {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::TRUN,
                        field: "samples",
                        reason: "all samples must contain the same declared fields".into(),
                    });
                }
                if let Some(duration) = sample.duration {
                    writer.write_u32_be(duration);
                }
                if let Some(size) = sample.size {
                    writer.write_u32_be(size);
                }
                if let Some(flags) = sample.flags {
                    flags.encode(writer)?;
                }
                if let Some(raw) = sample.composition_time_offset {
                    if self.full_header.version == 0 {
                        let v = u32::try_from(raw).map_err(|_| Mp4FormatError::InvalidField {
                            box_type: FourCC::TRUN,
                            field: "composition_time_offset",
                            reason: format!(
                                "trun v0 requires unsigned u32 composition_time_offset, got {raw}"
                            ),
                        })?;
                        writer.write_u32_be(v);
                    } else {
                        let v = i32::try_from(raw).map_err(|_| Mp4FormatError::InvalidField {
                            box_type: FourCC::TRUN,
                            field: "composition_time_offset",
                            reason: format!(
                                "trun v1 requires signed i32 composition_time_offset, got {raw}"
                            ),
                        })?;
                        writer.write_i32_be(v);
                    }
                }
            }
            Ok(())
        })
    }
}

/// `TrackFragmentBox` (`traf`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "traf", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.6.2", constraint = "8.8.6.1")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry parsed sequentially inside traf."
)]
#[wire_scope(
    box_header,
    doc = "Standard box header delimiting a child box inside traf."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload byte range of a child box inside traf."
)]
#[wire_scope(
    csgp,
    doc = "Compact mapping in the ordered list of sample group mappings."
)]
#[wire_transient(
    unknown_box,
    domain = Opaque,
    doc = "Unrecognized or duplicate child box payload skipped inside traf."
)]
pub struct TrackFragmentBox {
    /// Required TrackFragmentHeaderBox (tfhd) identifying the track and fragment-level defaults.
    #[wire(domain = Structure)]
    pub tfhd: TrackFragmentHeaderBox,
    /// Optional base decode time following tfhd and preceding the first trun.
    #[wire(domain = Structure, constraint = "8.8.12.1")]
    pub tfdt: Option<TrackFragmentDecodeTimeBox>,
    /// Contiguous sample sequences in encounter order. No runs occur in an empty-duration fragment.
    #[wire(domain = Structure, constraint = "8.8.8.1")]
    pub truns: Vec<TrackRunBox>,
    /// Optional SampleDependencyTypeBox (sdtp) supplying per-sample dependency flags for this fragment.
    #[wire(domain = Structure)]
    pub sdtp: Option<SampleDependencyTypeBox>,
    /// Run and compact mappings of fragment samples to sample groups, in encounter order.
    #[wire(domain = Structure)]
    pub sbgp: Vec<SampleGroupMapping>,
    /// SampleGroupDescriptionBox (sgpd) tables defining fragment-local sample group entries, indexed in encounter order.
    #[wire(domain = Structure)]
    pub sgpd: Vec<SampleGroupDescriptionBox>,
    /// SampleAuxiliaryInformationSizesBox (saiz) tables giving per-sample auxiliary information sizes, indexed in encounter order.
    #[wire(domain = Structure)]
    pub saiz: Vec<SampleAuxiliaryInformationSizesBox>,
    /// Auxiliary data offset tables in file order. Each offset is relative to the base data offset established by the track fragment header.
    #[wire(domain = Structure)]
    pub saio: Vec<SampleAuxiliaryInformationOffsetsBox>,
    /// Optional SampleEncryptionBox (senc) carrying per-sample IVs and subsample encryption maps for this fragment.
    #[wire(domain = Structure)]
    pub senc: Option<SampleEncryptionBox>,
}

impl TrackFragmentBox {
    fn check_contents(&self) -> Mp4FormatResult<()> {
        if self.tfhd.duration_is_empty() && !self.truns.is_empty() {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::TRAF,
                field: "truns",
                reason: "an empty-duration fragment cannot contain a run".into(),
            });
        }
        if self.sgpd.iter().any(|group| group.full_header.flags != 0) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SGPD,
                field: "flags",
                reason: "sample group description flags must be zero in a track fragment".into(),
            });
        }
        Ok(())
    }
}

impl WireInspect for TrackFragmentBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut tfhd = None;
        let mut tfdt = None;
        let mut truns = Vec::new();
        let mut sdtp = None;
        let mut sbgp = Vec::new();
        let mut sgpd = Vec::new();
        let mut saiz = Vec::new();
        let mut saio = Vec::new();
        let mut senc = None;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::TFHD {
                if tfhd.is_some() {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::TRAF,
                        field: "tfhd",
                        reason: "duplicate track fragment header".into(),
                    });
                }
                let parsed = sub.scope(f.tfhd, TrackFragmentHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                tfhd = Some(parsed);
            } else if t == FourCC::TFDT {
                if tfdt.is_some() || tfhd.is_none() || !truns.is_empty() {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::TRAF,
                        field: "tfdt",
                        reason: "tfdt may occur once, after tfhd and before any trun".into(),
                    });
                }
                let parsed = sub.scope(f.tfdt, TrackFragmentDecodeTimeBox::decode_wire)?;
                finish_exact_sub(sub)?;
                tfdt = Some(parsed);
            } else if t == FourCC::TRUN {
                let idx = truns.len() as u32;
                let parsed = sub.scope_indexed(f.truns, idx, TrackRunBox::decode_wire)?;
                finish_exact_sub(sub)?;
                truns.push(parsed);
            } else if t == FourCC::SDTP && sdtp.is_none() {
                let parsed = sub.scope(f.sdtp, SampleDependencyTypeBox::decode_wire)?;
                finish_exact_sub(sub)?;
                sdtp = Some(parsed);
            } else if t == FourCC::SBGP {
                let idx = sbgp.len() as u32;
                let parsed = sub.scope_indexed(f.sbgp, idx, SampleToGroupBox::decode_wire)?;
                finish_exact_sub(sub)?;
                sbgp.push(SampleGroupMapping::Runs(parsed));
            } else if t == FourCC::CSGP {
                let idx = sbgp.len() as u32;
                let parsed =
                    sub.scope_indexed(f.csgp, idx, CompactSampleToGroupBox::decode_wire)?;
                finish_exact_sub(sub)?;
                sbgp.push(SampleGroupMapping::Compact(parsed));
            } else if t == FourCC::SGPD {
                let idx = sgpd.len() as u32;
                let parsed =
                    sub.scope_indexed(f.sgpd, idx, SampleGroupDescriptionBox::decode_wire)?;
                finish_exact_sub(sub)?;
                sgpd.push(parsed);
            } else if t == FourCC::SAIZ {
                let idx = saiz.len() as u32;
                let parsed = sub.scope_indexed(
                    f.saiz,
                    idx,
                    SampleAuxiliaryInformationSizesBox::decode_wire,
                )?;
                finish_exact_sub(sub)?;
                saiz.push(parsed);
            } else if t == FourCC::SAIO {
                let idx = saio.len() as u32;
                let parsed = sub.scope_indexed(
                    f.saio,
                    idx,
                    SampleAuxiliaryInformationOffsetsBox::decode_wire,
                )?;
                finish_exact_sub(sub)?;
                saio.push(parsed);
            } else if t == FourCC::SENC && senc.is_none() {
                let parsed = sub.scope(f.senc, SampleEncryptionBox::decode_wire)?;
                finish_exact_sub(sub)?;
                senc = Some(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        let tfhd = tfhd.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::TRAF,
            child: FourCC::TFHD,
        })?;
        let fragment = Self {
            tfhd,
            tfdt,
            truns,
            sdtp,
            sbgp,
            sgpd,
            saiz,
            saio,
            senc,
        };
        fragment.check_contents()?;
        Ok(fragment)
    }
}

impl WireDecode for TrackFragmentBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackFragmentBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            self.check_contents()?;
            writer.write_slice(&encode_box(FourCC::TFHD, &self.tfhd)?);
            if let Some(tfdt) = &self.tfdt {
                writer.write_slice(&encode_box(FourCC::TFDT, tfdt)?);
            }
            for trun in &self.truns {
                writer.write_slice(&encode_box(FourCC::TRUN, trun)?);
            }
            if let Some(sdtp) = &self.sdtp {
                writer.write_slice(&encode_box(FourCC::SDTP, sdtp)?);
            }
            for sbgp in &self.sbgp {
                writer.write_slice(&sbgp.encode_box(true)?);
            }
            for sgpd in &self.sgpd {
                writer.write_slice(&encode_box(FourCC::SGPD, sgpd)?);
            }
            for saiz in &self.saiz {
                writer.write_slice(&encode_box(FourCC::SAIZ, saiz)?);
            }
            for saio in &self.saio {
                writer.write_slice(&encode_box(FourCC::SAIO, saio)?);
            }
            if let Some(senc) = &self.senc {
                writer.write_slice(&encode_box(FourCC::SENC, senc)?);
            }
            Ok(())
        })
    }
}

/// `MovieFragmentBox` (`moof`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "moof", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.4.2", constraint = "8.8.4.1")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry parsed sequentially inside moof."
)]
#[wire_scope(
    box_header,
    doc = "Standard box header delimiting a child box inside moof."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload byte range of a child box inside moof."
)]
#[wire_transient(
    unknown_box,
    domain = Opaque,
    doc = "Payload bytes of an unrecognized child box inside moof."
)]
pub struct MovieFragmentBox {
    /// Required MovieFragmentHeaderBox (mfhd) carrying the movie fragment sequence number.
    #[wire(domain = Structure)]
    pub mfhd: MovieFragmentHeaderBox,
    /// ProtectionSystemSpecificHeaderBox (pssh) headers scoped to this movie fragment, indexed in encounter order.
    #[wire(domain = Structure)]
    pub pssh: Vec<ProtectionSystemSpecificHeaderBox>,
    /// TrackFragmentBox (traf) containers for tracks present in this movie fragment, indexed in encounter order.
    #[wire(domain = Structure)]
    pub trafs: Vec<TrackFragmentBox>,
}

impl WireInspect for MovieFragmentBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut mfhd = None;
        let mut pssh = Vec::new();
        let mut trafs = Vec::new();
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::MFHD {
                if mfhd.is_some() {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::MOOF,
                        field: "mfhd",
                        reason: "duplicate movie fragment header".into(),
                    });
                }
                let parsed = sub.scope(f.mfhd, MovieFragmentHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                mfhd = Some(parsed);
            } else if t == FourCC::PSSH {
                let idx = pssh.len() as u32;
                let parsed =
                    sub.scope_indexed(f.pssh, idx, ProtectionSystemSpecificHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                pssh.push(parsed);
            } else if t == FourCC::TRAF {
                let idx = trafs.len() as u32;
                let parsed = sub.scope_indexed(f.trafs, idx, TrackFragmentBox::decode_wire)?;
                finish_exact_sub(sub)?;
                trafs.push(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        let mfhd = mfhd.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::MOOF,
            child: FourCC::MFHD,
        })?;
        Ok(Self { mfhd, pssh, trafs })
    }
}

impl WireDecode for MovieFragmentBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MovieFragmentBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            writer.write_slice(&encode_box(FourCC::MFHD, &self.mfhd)?);
            for box_pssh in &self.pssh {
                writer.write_slice(&encode_box(FourCC::PSSH, box_pssh)?);
            }
            for traf in &self.trafs {
                writer.write_slice(&encode_box(FourCC::TRAF, traf)?);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{NodeStatus, SyntaxValue};

    #[test]
    fn dependency_fields_with_identical_bits_have_distinct_meanings() {
        use wire_codec::{ValueDomain, ValueStatus};

        let report = SampleFlags::inspect_slice(&[0x0f, 0x65, 0x12, 0x34]);
        let flags = report.parsed.unwrap();
        assert_eq!(flags.is_leading, 3);
        assert_eq!(flags.sample_depends_on, 3);
        assert!(flags.sample_is_non_sync_sample);
        for (path, label, status) in [
            ("bits.is_leading", "DecodableLeading", ValueStatus::Assigned),
            ("bits.sample_depends_on", "Reserved", ValueStatus::Reserved),
            (
                "bits.sample_is_depended_on",
                "Referenced",
                ValueStatus::Assigned,
            ),
            (
                "bits.sample_has_redundancy",
                "NoRedundancy",
                ValueStatus::Assigned,
            ),
        ] {
            let info = report
                .tree
                .find_by_path(path)
                .unwrap()
                .value_info()
                .unwrap();
            assert_eq!((info.label, info.status), (label, status), "{path}");
        }
        let sync = report
            .tree
            .find_by_path("bits.sample_is_non_sync_sample")
            .unwrap();
        assert_eq!(sync.desc.semantics.domain, Some(ValueDomain::Flag));
    }

    #[test]
    fn trun_preserves_column_alignment_in_the_presence_of_new_fields() {
        // One extra run field and one extra per-sample field, in addition to duration.
        let raw = [
            0, 0, 0x11, 8, 0, 0, 0, 2, 0, 0, 0, 42, 0, 0, 0, 7, 0, 0, 0, 22, 0, 0, 0, 8, 0, 0, 0,
            33,
        ];
        let report = TrackRunBox::inspect_slice(&raw);
        let run = report.parsed.unwrap();
        assert_eq!(run, TrackRunBox::decode_exact(&raw[..]).unwrap());
        assert_eq!(run.samples[1].duration, Some(8));
        for (path, range, value) in [
            ("extra_run_word[0]", 8..12, 42),
            ("samples[0].extra_sample_word[0]", 16..20, 22),
            ("samples[1].duration", 20..24, 8),
            ("samples[1].extra_sample_word[0]", 24..28, 33),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.value, SyntaxValue::UInt(value));
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                wire_codec::BitHit::Node(node.id)
            );
        }
        assert!(matches!(
            run.encode_to_bytes(),
            Err(Mp4FormatError::InvalidField { field: "flags", .. })
        ));
        assert!(matches!(
            TrackRunBox::decode_exact(&raw[..24]),
            Err(Mp4FormatError::BoxTruncated {
                expected: 16,
                actual: 12,
                ..
            })
        ));
    }

    #[test]
    fn trun_first_and_per_sample_flags_are_mutually_exclusive() {
        let raw = [0, 0, 4, 4, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        let report = TrackRunBox::inspect_slice(&raw);
        for result in [report.parsed, TrackRunBox::decode_exact(&raw[..])] {
            assert!(matches!(
                result,
                Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::TRUN,
                    field: "flags",
                    ..
                })
            ));
        }
        let flags = report.tree.find_by_path("full_header.flags").unwrap();
        assert_eq!(flags.value, SyntaxValue::UInt(0x404));
        assert_eq!(flags.status, NodeStatus::Invalid);
        assert_eq!(flags.span.byte_range(), 1..4);
        assert_eq!(
            report.tree.node_at_bit(flags.span.start),
            wire_codec::BitHit::Node(flags.id)
        );
        assert_eq!(report.tree.diagnostics[0].node_id, flags.id);
        assert_eq!(report.tree.diagnostics[0].span, flags.span);
        let run = TrackRunBox {
            full_header: FullBoxHeader::new(0, 0),
            sample_count: 1,
            data_offset: None,
            first_sample_flags: Some(SampleFlags::keyframe()),
            samples: vec![TrunSample {
                flags: Some(SampleFlags::keyframe()),
                ..Default::default()
            }],
        };
        assert!(matches!(
            run.encode_to_bytes(),
            Err(Mp4FormatError::InvalidField { field: "flags", .. })
        ));
    }

    #[test]
    fn frame_rate_estimate_requires_a_duration_and_tfdt_v0_never_wraps() {
        let mut raw = [0_u8; 24];
        raw[3] = 1;
        raw[7] = 1;
        raw[11] = 1;
        let report = TrackExtendsBox::inspect_slice(&raw);
        assert!(matches!(
            report.parsed,
            Err(Mp4FormatError::InvalidField {
                field: "default_sample_duration",
                ..
            })
        ));
        let node = report.tree.find_by_path("default_sample_duration").unwrap();
        assert_eq!(node.span.byte_range(), 12..16);
        assert_eq!(node.status, NodeStatus::Invalid);
        raw[3] = 0;
        let mut trex = TrackExtendsBox::decode_exact(&raw[..]).unwrap();
        trex.full_header.flags = 1;
        assert!(matches!(
            trex.encode_to_bytes(),
            Err(Mp4FormatError::InvalidField {
                field: "default_sample_duration",
                ..
            })
        ));
        let tfdt = TrackFragmentDecodeTimeBox {
            full_header: FullBoxHeader::new(0, 0),
            base_media_decode_time: u64::from(u32::MAX) + 1,
        };
        assert!(matches!(
            tfdt.encode_to_bytes(),
            Err(Mp4FormatError::SizeOverflow(_))
        ));
    }

    #[test]
    fn track_fragment_decode_time_follows_header_and_precedes_runs() {
        let tfdt = b"\0\0\0\x10tfdt\0\0\0\0\0\0\0\0";
        let tfhd = b"\0\0\0\x10tfhd\0\0\0\0\0\0\0\x01";
        let trun = b"\0\0\0\x10trun\0\0\0\0\0\0\0\x01";
        let valid = [tfhd.as_slice(), tfdt, trun].concat();
        let report = TrackFragmentBox::inspect_slice(&valid);
        assert_eq!(
            report.parsed.unwrap(),
            TrackFragmentBox::decode_exact(&valid[..]).unwrap()
        );
        assert_eq!(
            report
                .tree
                .find_by_path("child_box[1].box_payload.tfdt.base_media_decode_time")
                .unwrap()
                .span
                .byte_range(),
            28..32
        );
        for children in [[tfdt, tfhd, trun], [tfhd, trun, tfdt], [tfhd, tfdt, tfdt]] {
            let raw = children.map(|v| v.as_slice()).concat();
            for result in [
                TrackFragmentBox::decode_exact(&raw[..]),
                TrackFragmentBox::inspect_slice(&raw).parsed,
            ] {
                assert!(matches!(
                    result,
                    Err(Mp4FormatError::InvalidField { field: "tfdt", .. })
                ));
            }
        }
    }
}
