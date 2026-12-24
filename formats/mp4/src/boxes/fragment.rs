use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    boxes::{
        LevelAssignmentBox, ProtectionSystemSpecificHeaderBox, SampleDependencyTypeBox,
        SampleGroupDescriptionBox, SampleToGroupBox, TrackExtensionPropertiesBox,
        cenc::{
            SampleAuxiliaryInformationOffsetsBox, SampleAuxiliaryInformationSizesBox,
            SampleEncryptionBox,
        },
    },
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{FullBoxHeader, decode_child_boxes, encode_box, finish_exact_sub},
};

/// 32-bit `SampleFlags` bitfield.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, WireSchema)]
#[wire(name = "sample_flags", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.3")]
#[wire_scope(
    bits,
    doc = "32-bit big-endian packed bitfield encoding sample dependency, padding, sync, and degradation priority flags."
)]
#[wire_transient(
    reserved_4bits,
    doc = "4 reserved leading bits (MSB bits 31..28, written as 0)."
)]
pub struct SampleFlags {
    /// 2-bit leading-sample flag (0 = unknown, 1 = leading with prior dependency, 2 = not leading, 3 = independent leading).
    pub is_leading: u8,
    /// 2-bit sample dependency indicator (0 = unknown, 1 = depends on others, 2 = independent / I-picture, 3 = reserved).
    pub sample_depends_on: u8,
    /// 2-bit indicator of whether other samples depend on this one (0 = unknown, 1 = depended on, 2 = disposable, 3 = reserved).
    pub sample_is_depended_on: u8,
    /// 2-bit redundant-coding indicator (0 = unknown, 1 = has redundant coding, 2 = no redundant coding, 3 = reserved).
    pub sample_has_redundancy: u8,
    /// 3-bit count (0..=7) of trailing padding bits at the end of the sample.
    pub sample_padding_value: u8,
    /// A set bit marks a non-sync sample. A clear bit marks a sync sample.
    pub sample_is_non_sync_sample: bool,
    /// Priority assigned to this sample for deciding which samples to drop when delivery bandwidth is constrained.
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
#[wire(name = "mehd", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.2")]
pub struct MovieExtendsHeaderBox {
    /// FullBox version and flags. Version 0 stores fragment_duration as 32-bit and version 1 as 64-bit.
    pub full_header: FullBoxHeader,
    /// Total duration of the movie including all movie fragments in mvhd timescale ticks (32-bit in v0, 64-bit in v1).
    #[wire(unit = "ticks")]
    pub fragment_duration: u64,
}

impl WireInspect for MovieExtendsHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        let fragment_duration = match full_header.version {
            0 => u64::from(c.u32_be(f.fragment_duration)?),
            1 => c.u64_be(f.fragment_duration)?,
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::MEHD,
                    version: v,
                });
            }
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
        self.full_header.encode(writer)?;
        match self.full_header.version {
            0 => writer.write_u32_be(self.fragment_duration as u32),
            1 => writer.write_u64_be(self.fragment_duration),
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::MEHD,
                    version: v,
                });
            }
        }
        Ok(())
    }
}

/// `TrackExtendsBox` (`trex` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "trex", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.3")]
pub struct TrackExtendsBox {
    /// FullBox version and flags for this track extends defaults box.
    pub full_header: FullBoxHeader,
    /// Track identifier matching tkhd.track_id for which these fragment defaults apply.
    pub track_id: u32,
    /// Default 1-based sample description index into stsd used when tfhd omits sample_description_index.
    pub default_sample_description_index: u32,
    /// Default sample duration in track mdhd timescale ticks used when omitted from tfhd and trun.
    #[wire(unit = "ticks")]
    pub default_sample_duration: u32,
    /// Default sample size in bytes used when omitted from tfhd and trun.
    #[wire(unit = "bytes")]
    pub default_sample_size: u32,
    /// Default 32-bit sample flags applied to samples when omitted from tfhd and trun.
    pub default_sample_flags: SampleFlags,
}

impl WireInspect for TrackExtendsBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        let track_id = c.u32_be(f.track_id)?;
        let default_sample_description_index = c.u32_be(f.default_sample_description_index)?;
        let default_sample_duration = c.u32_be(f.default_sample_duration)?;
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
        self.full_header.encode(writer)?;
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
#[wire(name = "mvex", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.1")]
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
    doc = "Unrecognized or duplicate child box payload skipped inside mvex."
)]
pub struct MovieExtendsBox {
    /// Optional MovieExtendsHeaderBox (mehd) declaring the overall duration across all movie fragments.
    pub mehd: Option<MovieExtendsHeaderBox>,
    /// Per-track TrackExtendsBox (trex) entries supplying default fragment sample metadata, indexed in encounter order.
    pub trexs: Vec<TrackExtendsBox>,
    /// Optional LevelAssignmentBox (leva) assigning tracks or sample groups to scalability or indexing levels.
    pub leva: Option<LevelAssignmentBox>,
    /// Optional TrackExtensionPropertiesBox (trep) entries carrying additional per-track extension boxes, indexed in encounter order.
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
    }
}

/// `MovieFragmentHeaderBox` (`mfhd` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "mfhd", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.5")]
pub struct MovieFragmentHeaderBox {
    /// FullBox version and flags for this movie fragment header.
    pub full_header: FullBoxHeader,
    /// Sequence number identifying this movie fragment in stream order.
    pub sequence_number: u32,
}

impl WireInspect for MovieFragmentHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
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
        self.full_header.encode(writer)?;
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
#[wire(name = "tfhd", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.7")]
pub struct TrackFragmentHeaderBox {
    /// Flags select optional tfhd fields, an empty duration and a moof-relative base. ISO BMFF defines version 0. YAMS also accepts version 1.
    pub full_header: FullBoxHeader,
    /// Track identifier matching tkhd.track_id for the samples in this track fragment.
    pub track_id: u32,
    /// File byte offset for fragment data. If omitted, use the moof start for the first traf or default-base-is-moof, otherwise the previous traf's data end.
    #[wire(hex)]
    pub base_data_offset: Option<u64>,
    /// Optional 1-based sample description index into stsd overriding trex, present when flags bit 0x000002 is set.
    pub sample_description_index: Option<u32>,
    /// Optional default sample duration in track mdhd timescale ticks overriding trex, present when flags bit 0x000008 is set.
    #[wire(unit = "ticks")]
    pub default_sample_duration: Option<u32>,
    /// Optional default sample size in bytes overriding trex, present when flags bit 0x000010 is set.
    #[wire(unit = "bytes")]
    pub default_sample_size: Option<u32>,
    /// Optional default 32-bit sample flags overriding trex, present when flags bit 0x000020 is set.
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
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::TFHD,
                version: full_header.version,
            });
        }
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
        if self.full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::TFHD,
                version: self.full_header.version,
            });
        }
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
        FullBoxHeader::new(self.full_header.version, effective_flags).encode(writer)?;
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
#[wire(name = "tfdt", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.12")]
pub struct TrackFragmentDecodeTimeBox {
    /// FullBox version and flags. Version 0 stores base_media_decode_time as 32-bit and version 1 as 64-bit.
    pub full_header: FullBoxHeader,
    /// Cumulative decode time of all prior samples before this track fragment in track mdhd timescale ticks (32-bit in v0, 64-bit in v1).
    #[wire(unit = "ticks")]
    pub base_media_decode_time: u64,
}

impl WireInspect for TrackFragmentDecodeTimeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        let base_media_decode_time = match full_header.version {
            0 => u64::from(c.u32_be(f.base_media_decode_time)?),
            1 => c.u64_be(f.base_media_decode_time)?,
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::TFDT,
                    version: v,
                });
            }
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
        self.full_header.encode(writer)?;
        match self.full_header.version {
            0 => writer.write_u32_be(self.base_media_decode_time as u32),
            1 => writer.write_u64_be(self.base_media_decode_time),
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::TFDT,
                    version: v,
                });
            }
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
    const PER_SAMPLE: u32 = Self::SAMPLE_DURATION_PRESENT
        | Self::SAMPLE_SIZE_PRESENT
        | Self::SAMPLE_FLAGS_PRESENT
        | Self::SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT;
}

/// Single sample entry inside `TrackRunBox` (`trun`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, WireSchema)]
#[wire(name = "trun_sample", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.8")]
pub struct TrunSample {
    /// Optional sample duration in track mdhd timescale ticks, present when trun flags bit 0x000100 is set.
    #[wire(unit = "ticks")]
    pub duration: Option<u32>,
    /// Optional sample size in bytes, present when trun flags bit 0x000200 is set.
    #[wire(unit = "bytes")]
    pub size: Option<u32>,
    /// Optional per-sample 32-bit SampleFlags, present when trun flags bit 0x000400 is set.
    pub flags: Option<SampleFlags>,
    /// Optional PTS-minus-DTS offset in track mdhd timescale ticks (unsigned u32 in trun v0, signed i32 in v1), present when flags bit 0x000800 is set.
    #[wire(unit = "ticks")]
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
#[wire(name = "trun", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.8")]
pub struct TrackRunBox {
    /// FullBox version (0 = unsigned, 1 = signed composition offsets) and trun flags selecting data_offset (0x000001), first_sample_flags (0x000004), and per-sample columns (0x000100..0x000800).
    pub full_header: FullBoxHeader,
    /// Number of samples in this track run, matching the row count of samples.
    pub sample_count: u32,
    /// Optional signed 32-bit byte offset added to the tfhd base data offset to locate the first sample of this run, present when flags bit 0x000001 is set.
    pub data_offset: Option<i32>,
    /// Optional 32-bit SampleFlags applied only to the first sample of this run, present when flags bit 0x000004 is set.
    pub first_sample_flags: Option<SampleFlags>,
    /// Per-sample entries indexed by sample order (0..sample_count) containing the columns enabled by trun flags 0x000100..0x000800.
    pub samples: Vec<TrunSample>,
}

impl TrackRunBox {
    pub(crate) fn read_prefix<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<(FullBoxHeader, u32)> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::TRUN,
                version: full_header.version,
            });
        }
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

        let per_sample_bytes = (flags & TrunFlags::PER_SAMPLE).count_ones() as usize * 4;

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
        if self.full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::TRUN,
                version: self.full_header.version,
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
#[wire(name = "traf", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.6")]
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
#[wire_transient(
    unknown_box,
    doc = "Unrecognized or duplicate child box payload skipped inside traf."
)]
pub struct TrackFragmentBox {
    /// Required TrackFragmentHeaderBox (tfhd) identifying the track and fragment-level defaults.
    pub tfhd: TrackFragmentHeaderBox,
    /// Optional TrackFragmentDecodeTimeBox (tfdt) giving the base media decode time of this fragment.
    pub tfdt: Option<TrackFragmentDecodeTimeBox>,
    /// TrackRunBox (trun) runs describing contiguous sample sequences in this fragment, indexed in encounter order.
    pub truns: Vec<TrackRunBox>,
    /// Optional SampleDependencyTypeBox (sdtp) supplying per-sample dependency flags for this fragment.
    pub sdtp: Option<SampleDependencyTypeBox>,
    /// SampleToGroupBox (sbgp) tables mapping fragment samples to sample groups, indexed in encounter order.
    pub sbgp: Vec<SampleToGroupBox>,
    /// SampleGroupDescriptionBox (sgpd) tables defining fragment-local sample group entries, indexed in encounter order.
    pub sgpd: Vec<SampleGroupDescriptionBox>,
    /// SampleAuxiliaryInformationSizesBox (saiz) tables giving per-sample auxiliary information sizes, indexed in encounter order.
    pub saiz: Vec<SampleAuxiliaryInformationSizesBox>,
    /// Auxiliary data offset tables in file order. Each offset is relative to the base data offset established by the track fragment header.
    pub saio: Vec<SampleAuxiliaryInformationOffsetsBox>,
    /// Optional SampleEncryptionBox (senc) carrying per-sample IVs and subsample encryption maps for this fragment.
    pub senc: Option<SampleEncryptionBox>,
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
            if t == FourCC::TFHD && tfhd.is_none() {
                let parsed = sub.scope(f.tfhd, TrackFragmentHeaderBox::decode_wire)?;
                finish_exact_sub(sub)?;
                tfhd = Some(parsed);
            } else if t == FourCC::TFDT && tfdt.is_none() {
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
                sbgp.push(parsed);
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
        Ok(Self {
            tfhd,
            tfdt,
            truns,
            sdtp,
            sbgp,
            sgpd,
            saiz,
            saio,
            senc,
        })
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
            writer.write_slice(&encode_box(FourCC::SBGP, sbgp)?);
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
    }
}

/// `MovieFragmentBox` (`moof`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "moof", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.4")]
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
    doc = "Unrecognized or duplicate child box payload skipped inside moof."
)]
pub struct MovieFragmentBox {
    /// Required MovieFragmentHeaderBox (mfhd) carrying the movie fragment sequence number.
    pub mfhd: MovieFragmentHeaderBox,
    /// ProtectionSystemSpecificHeaderBox (pssh) headers scoped to this movie fragment, indexed in encounter order.
    pub pssh: Vec<ProtectionSystemSpecificHeaderBox>,
    /// TrackFragmentBox (traf) containers for tracks present in this movie fragment, indexed in encounter order.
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
            if t == FourCC::MFHD && mfhd.is_none() {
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
        writer.write_slice(&encode_box(FourCC::MFHD, &self.mfhd)?);
        for box_pssh in &self.pssh {
            writer.write_slice(&encode_box(FourCC::PSSH, box_pssh)?);
        }
        for traf in &self.trafs {
            writer.write_slice(&encode_box(FourCC::TRAF, traf)?);
        }
        Ok(())
    }
}
