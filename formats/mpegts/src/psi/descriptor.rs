//! H.222.0 V9 §2.6, descriptors in the program and elementary stream loops.

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, FieldSpec, InspectLabel, InspectValues, RefRole,
    StructSchema, ValueInfo, ValueKey, ValueTable, WireDecode, WireEncode, WireFrame, WireInspect,
    WireSchema,
};

use super::{
    DVB_EXT_OPUS_AUDIO, VvcStreamType, VvcTimingAndHrdDescriptor, VvcVideoDescriptor,
    descriptor_tag, extension_descriptor_tag, profile_entry,
};
use crate::{MpegTsFormatError as Error, MpegTsFormatResult as Result};

const HEADER_BYTES: usize = 2;
const EXTENSION_TAG_BYTES: usize = 1;

/// H.222.0 V9 §2.6.7 assigns the six-bit indices across the entire
/// program, including elements with a different stream_type.
#[derive(Default)]
pub(super) struct HierarchyIndices(u64);

impl HierarchyIndices {
    pub(super) fn claim(&mut self, index: u8) -> Result<u8> {
        // Both the six-bit reader and the writer's preflight check the width.
        let bit = 1_u64 << index;
        if self.0 & bit != 0 {
            return Err(Error::descriptor_field(
                HierarchyDescriptor::F.hierarchy_layer_index,
                index,
                "hierarchy layer index already assigned in this program",
            ));
        }
        self.0 |= bit;
        Ok(index)
    }
}

#[derive(Clone, Copy)]
pub(super) enum DescriptorLocation {
    Standalone,
    Program,
    Elementary(u8),
}

impl DescriptorLocation {
    fn vvc(self) -> Option<VvcStreamType> {
        match self {
            Self::Elementary(code) => VvcStreamType::from_stream_type(code),
            _ => None,
        }
    }

    fn check_tag(self, tag: u8) -> Result<u8> {
        // §2.23.1 specifies the elementary stream loop, but does not require
        // a video descriptor to be present to identify a VVC stream.
        if tag == descriptor_tag::VVC_VIDEO
            && !matches!(self, Self::Standalone)
            && self.vvc().is_none()
        {
            return Err(Error::descriptor_field(
                TsDescriptor::F.descriptor_tag,
                tag,
                "VVC video descriptor requires a VVC elementary stream",
            ));
        }
        Ok(tag)
    }
}

wire_codec::value_table! {
    MpegDescriptorTag, "mpegts.mpeg_descriptor_tag", media_standards::H222_0_V9, "Table 2-45",
    [
        (Exact(0), Reserved, "Reserved", "Reserved for future descriptor assignments."),
        (Exact(1), Forbidden, "Forbidden", "This descriptor tag must not be used."),
        (Exact(2), Assigned, "Video stream", "Video coding parameters for MPEG-1 or MPEG-2 video."),
        (Exact(3), Assigned, "Audio stream", "Audio coding parameters for MPEG-1 or MPEG-2 audio."),
        (Exact(descriptor_tag::HIERARCHY as u64), Assigned, "Hierarchy", "Layer dependencies between program elements."),
        (Exact(descriptor_tag::REGISTRATION as u64), Assigned, "Registration", "A registered identifier specifies the format of private data."),
        (Exact(6), Assigned, "Data stream alignment", "Alignment of PES packets with elementary stream units."),
        (Exact(7), Assigned, "Target background grid", "Dimensions and aspect ratio of the target display grid."),
        (Exact(8), Assigned, "Video window", "Position of a video window on the target grid."),
        (Exact(9), Assigned, "Conditional access", "Conditional access system and associated PID."),
        (Exact(descriptor_tag::ISO_639_LANGUAGE as u64), Assigned, "ISO 639 language", "Language identifiers and audio types."),
        (Exact(11), Assigned, "System clock", "External clock reference and clock accuracy."),
        (Exact(12), Assigned, "Multiplex buffer utilization", "Upper and lower bounds on multiplex buffer utilization."),
        (Exact(13), Assigned, "Copyright", "Registered copyright identifier and additional information."),
        (Exact(14), Assigned, "Maximum bitrate", "Upper bound on the bitrate of a program or program element."),
        (Exact(15), Assigned, "Private data indicator", "Type of private data in the adaptation field."),
        (Exact(16), Assigned, "Smoothing buffer", "Leak rate and size of the smoothing buffer."),
        (Exact(17), Assigned, "STD", "System target decoder leak control."),
        (Exact(18), Assigned, "IBP", "Picture reordering and group of pictures constraints."),
        (Range(19, 26), Assigned, "DSM-CC", "Descriptor assignments defined in ISO/IEC 13818-6."),
        (Exact(27), Assigned, "MPEG-4 video", "Visual profile and level indication."),
        (Exact(28), Assigned, "MPEG-4 audio", "Audio profile and level indication."),
        (Exact(29), Assigned, "IOD", "MPEG-4 Systems initial object descriptor."),
        (Exact(30), Assigned, "SL", "MPEG-4 synchronization layer stream association."),
        (Exact(31), Assigned, "FMC", "Association of elementary streams with M4Mux channels."),
        (Exact(32), Assigned, "External ES ID", "Reference to an externally identified elementary stream."),
        (Exact(33), Assigned, "MuxCode", "Coding of M4Mux multiplex slots."),
        (Exact(34), Assigned, "M4Mux buffer size", "Buffer size requirements for M4Mux."),
        (Exact(35), Assigned, "Multiplex buffer", "Size and leak rate of a multiplex buffer."),
        (Exact(36), Assigned, "Content labeling", "Identifies program or program element content."),
        (Exact(37), Assigned, "Metadata pointer", "Locator for a metadata service."),
        (Exact(38), Assigned, "Metadata", "Format and identification of a metadata service."),
        (Exact(39), Assigned, "Metadata STD", "Metadata decoder buffer parameters."),
        (Exact(40), Assigned, "AVC video", "H.264 profile, level and picture constraints."),
        (Exact(41), Assigned, "IPMP", "MPEG-2 protection descriptor defined in ISO/IEC 13818-11."),
        (Exact(42), Assigned, "AVC timing and HRD", "H.264 timing and hypothetical reference decoder parameters."),
        (Exact(43), Assigned, "MPEG-2 AAC audio", "Profile, channel and additional AAC information."),
        (Exact(44), Assigned, "M4Mux timing", "Time base for an M4Mux stream."),
        (Exact(45), Assigned, "MPEG-4 text", "Configuration for MPEG-4 streaming text."),
        (Exact(46), Assigned, "MPEG-4 audio extension", "Extended audio profile and configuration information."),
        (Exact(47), Assigned, "Auxiliary video stream", "Auxiliary picture format and payload information."),
        (Exact(48), Assigned, "SVC extension", "Parameters for scalable AVC video."),
        (Exact(49), Assigned, "MVC extension", "Parameters for multiview AVC video."),
        (Exact(50), Assigned, "JPEG 2000 video", "JPEG 2000 codestream and display parameters."),
        (Exact(51), Assigned, "MVC operation point", "Operation points of a multiview AVC representation."),
        (Exact(52), Assigned, "MPEG-2 stereoscopic video format", "Stereoscopic format of MPEG-2 video."),
        (Exact(53), Assigned, "Stereoscopic program information", "Program-level stereoscopic signalling."),
        (Exact(54), Assigned, "Stereoscopic video information", "Video-level stereoscopic signalling."),
        (Exact(55), Assigned, "Transport profile", "Identifies the transport profile."),
        (Exact(56), Assigned, "HEVC video", "H.265 profile, tier, level and picture constraints."),
        (Exact(descriptor_tag::VVC_VIDEO as u64), Assigned, "VVC video", "H.266 profile, tier, level and picture properties."),
        (Exact(58), Assigned, "EVC video", "Essential video coding stream parameters."),
        (Range(59, 62), Reserved, "Reserved", "Reserved for future MPEG-2 Systems descriptors."),
        (Exact(descriptor_tag::EXTENSION as u64), Assigned, "MPEG extension", "The next tag selects an MPEG extension descriptor."),
        (Range(64, 255), Private, "User private", "The applicable registration or system profile defines this descriptor."),
    ]
}

struct DescriptorTag;

impl InspectValues for DescriptorTag {
    const TABLE: &'static ValueTable = {
        const MPEG: &ValueTable = MpegDescriptorTag::TABLE;
        const USER: ValueInfo = *MPEG.entries().last().unwrap();
        const DVB: &[wire_codec::SpecRef] =
            &[media_standards::ETSI_EN_300_468_V1161
                .reference(RefRole::ValueTable, Some("Table 12"))];
        const AC3: &[wire_codec::SpecRef] =
            &[media_standards::ATSC_A53_3_2023.reference(RefRole::ValueTable, Some("5.8.1.1"))];
        const EAC3: &[wire_codec::SpecRef] =
            &[media_standards::ATSC_A53_3_2023.reference(RefRole::ValueTable, Some("5.8.1.3"))];
        const PRIVATE: &[ValueInfo] = &[
            ValueInfo {
                key: ValueKey::Range(0x40, 0x69),
                ..USER
            },
            profile_entry(
                descriptor_tag::AC3_DVB,
                "DVB AC-3",
                "DVB signalling for an AC-3 audio component.",
                DVB,
            ),
            ValueInfo {
                key: ValueKey::Range(0x6b, 0x79),
                ..USER
            },
            profile_entry(
                descriptor_tag::EAC3_DVB,
                "DVB Enhanced AC-3",
                "DVB signalling for an Enhanced AC-3 audio component.",
                DVB,
            ),
            ValueInfo {
                key: ValueKey::Range(0x7b, 0x7e),
                ..USER
            },
            profile_entry(
                descriptor_tag::EXTENSION_DVB,
                "DVB extension",
                "DVB defines a separate extension tag space for this descriptor.",
                DVB,
            ),
            ValueInfo {
                key: ValueKey::Exact(0x80),
                ..USER
            },
            profile_entry(
                descriptor_tag::AC3_ATSC,
                "ATSC AC-3",
                "ATSC signalling for an AC-3 audio elementary stream.",
                AC3,
            ),
            ValueInfo {
                key: ValueKey::Range(0x82, 0xcb),
                ..USER
            },
            profile_entry(
                descriptor_tag::EAC3_ATSC,
                "ATSC E-AC-3",
                "ATSC signalling for an Enhanced AC-3 audio elementary stream.",
                EAC3,
            ),
            ValueInfo {
                key: ValueKey::Range(0xcd, 0xff),
                ..USER
            },
        ];
        const ROWS: [ValueInfo; MPEG.entries().len() - 1 + PRIVATE.len()] =
            mpeg2_formats::with_private_assignments(MPEG, PRIVATE);
        &ValueTable::new("mpegts.descriptor_tag", MPEG.refs, &ROWS)
    };
}

wire_codec::value_table! {
    ExtensionDescriptorTag, "mpegts.extension_descriptor_tag", media_standards::H222_0_V9, "Table 2-110",
    [
        (Exact(0), Reserved, "Reserved", "Reserved for future extension assignments."),
        (Exact(1), Forbidden, "Forbidden", "This extension tag must not be used."),
        (Exact(2), Assigned, "ODUpdate", "MPEG-4 object descriptor update."),
        (Exact(3), Assigned, "HEVC timing and HRD", "H.265 timing and hypothetical reference decoder parameters."),
        (Exact(4), Assigned, "Adaptation field extensions", "Extension signalling for the transport packet adaptation field."),
        (Exact(5), Assigned, "HEVC operation point", "Operation points of a layered H.265 representation."),
        (Exact(6), Assigned, "HEVC hierarchy extension", "Extended H.265 layer dependencies."),
        (Exact(7), Assigned, "Green extension", "Power efficiency signalling."),
        (Exact(8), Assigned, "MPEG-H 3D audio", "MPEG-H audio profile and stream information."),
        (Exact(9), Assigned, "MPEG-H 3D audio configuration", "Configuration of an MPEG-H audio stream."),
        (Exact(10), Assigned, "MPEG-H 3D audio scene", "MPEG-H audio scene information."),
        (Exact(11), Assigned, "MPEG-H 3D audio text label", "Text labels for MPEG-H audio scene elements."),
        (Exact(12), Assigned, "MPEG-H 3D audio multi-stream", "Relationships between MPEG-H audio streams."),
        (Exact(13), Assigned, "MPEG-H 3D audio DRC and loudness", "Dynamic range control and loudness signalling."),
        (Exact(14), Assigned, "MPEG-H 3D audio command", "Commands for MPEG-H audio presentation."),
        (Exact(15), Assigned, "Quality extension", "Information about quality access units."),
        (Exact(16), Assigned, "Virtual segmentation", "Access unit boundaries for virtual segments."),
        (Exact(17), Assigned, "Timed metadata extension", "Additional timed metadata signalling."),
        (Exact(18), Assigned, "HEVC tile substream", "H.265 tile substream identification."),
        (Exact(19), Assigned, "HEVC subregion", "H.265 picture subregion signalling."),
        (Exact(20), Assigned, "JPEG XS video", "JPEG XS codestream and display parameters."),
        (Exact(extension_descriptor_tag::VVC_TIMING_AND_HRD as u64), Assigned, "VVC timing and HRD", "H.266 timing and hypothetical reference decoder parameters."),
        (Exact(22), Assigned, "EVC timing and HRD", "EVC timing and hypothetical reference decoder parameters."),
        (Exact(23), Assigned, "LCEVC video", "Low complexity enhancement video coding parameters."),
        (Exact(24), Assigned, "LCEVC linkage", "Relationship of LCEVC enhancement data to a base stream."),
        (Exact(25), Assigned, "Media service kind", "Kind and language of a media service."),
        (Range(0x1A, 0xFF), Reserved, "Reserved", "Reserved for future MPEG-2 Systems extensions."),
    ]
}

/// Typed descriptor bodies share the tag/length framing. Other bodies retain their original bytes.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ts_descriptor", variant_scopes, spec = media_standards::H222_0_V9, syntax = "2.6", semantics = "2.6.1")]
#[wire_transient(
    descriptor_tag,
    values = DescriptorTag,
    hex,
    doc = "Tag selecting the descriptor syntax. Private assignments apply only in the named profile.",
    table = "Table 2-45"
)]
#[wire_transient(descriptor_length, unit = "bytes", quantity = PayloadBytes, doc = "Bytes after the descriptor length field.")]
#[wire_scope(
    extension,
    doc = "MPEG extension descriptor, including its extension tag.",
    syntax = "2.6.90",
    semantics = "2.6.91"
)]
#[wire_transient(
    extension_descriptor_tag,
    values = ExtensionDescriptorTag,
    hex,
    doc = "Tag selecting the MPEG extension syntax.",
    table = "Table 2-110"
)]
#[wire_opaque(
    extension_data,
    doc = "Payload of an unimplemented MPEG extension following its tag."
)]
#[wire_opaque(
    data,
    doc = "Uninterpreted body of a descriptor without a typed grammar."
)]
pub enum TsDescriptor {
    /// Hierarchy relationship and program-local layer identifiers.
    Hierarchy(HierarchyDescriptor),
    /// VVC profile, level, picture properties and optional temporal bounds.
    VvcVideo(VvcVideoDescriptor),
    /// VVC timing and HRD signalling carried in the MPEG extension descriptor.
    VvcTimingAndHrd(VvcTimingAndHrdDescriptor),
    /// Untyped or private descriptor. The body includes any extension tag.
    #[wire(skip)]
    Other { descriptor_tag: u8, data: Bytes },
}

impl TsDescriptor {
    pub const fn descriptor_tag(&self) -> u8 {
        match self {
            Self::Hierarchy(_) => descriptor_tag::HIERARCHY,
            Self::VvcVideo(_) => descriptor_tag::VVC_VIDEO,
            Self::VvcTimingAndHrd(_) => descriptor_tag::EXTENSION,
            Self::Other { descriptor_tag, .. } => *descriptor_tag,
        }
    }

    pub fn registration(format_identifier: [u8; 4]) -> Self {
        Self::Other {
            descriptor_tag: descriptor_tag::REGISTRATION,
            data: Bytes::copy_from_slice(&format_identifier),
        }
    }

    pub fn opus_extension(channel_config_code: u8) -> Self {
        Self::Other {
            descriptor_tag: descriptor_tag::EXTENSION_DVB,
            data: Bytes::copy_from_slice(&[DVB_EXT_OPUS_AUDIO, channel_config_code]),
        }
    }

    pub fn registration_format_identifier(&self) -> Option<[u8; 4]> {
        match self {
            Self::Other {
                descriptor_tag: descriptor_tag::REGISTRATION,
                data,
            } => data.first_chunk().copied(),
            _ => None,
        }
    }

    pub fn opus_channel_config_code(&self) -> Option<u8> {
        match self {
            Self::Other {
                descriptor_tag: descriptor_tag::EXTENSION_DVB,
                data,
            } if data.first() == Some(&DVB_EXT_OPUS_AUDIO) => data.get(1).copied(),
            _ => None,
        }
    }

    pub fn encoded_len(&self) -> Result<usize> {
        self.encoded_len_at(DescriptorLocation::Standalone)
    }

    pub(super) fn encoded_len_at(&self, location: DescriptorLocation) -> Result<usize> {
        Ok(HEADER_BYTES + usize::from(self.body_len(location)?))
    }

    fn body_len(&self, location: DescriptorLocation) -> Result<u8> {
        let tag = location.check_tag(self.descriptor_tag())?;
        let len = match self {
            Self::Hierarchy(hierarchy) => {
                hierarchy.validate(location.vvc())?;
                HierarchyDescriptor::LEN
            }
            Self::VvcVideo(video) => video.body_len(location.vvc())?,
            Self::VvcTimingAndHrd(timing) => EXTENSION_TAG_BYTES + timing.body_len(),
            Self::Other { data, .. } => {
                if matches!(tag, descriptor_tag::HIERARCHY | descriptor_tag::VVC_VIDEO)
                    || (tag == descriptor_tag::EXTENSION
                        && (data.is_empty()
                            || data[0] == extension_descriptor_tag::VVC_TIMING_AND_HRD))
                {
                    return Err(Error::descriptor_field(
                        Self::F.descriptor_tag,
                        tag,
                        "expected a typed descriptor or an unknown extension with a tag",
                    ));
                }
                data.len()
            }
        };
        u8::try_from(len).map_err(|_| {
            Error::descriptor_field(
                Self::F.descriptor_length,
                len as u64,
                "descriptor body does not fit in eight bits",
            )
        })
    }

    pub(super) fn decode_at<C: ByteCursor>(
        c: &mut C,
        location: DescriptorLocation,
        layers: &mut HierarchyIndices,
    ) -> Result<Self> {
        let f = Self::F;
        let tag = c.try_map_u8(f.descriptor_tag, |tag| location.check_tag(tag))?;
        let available = c.remaining().saturating_sub(1);
        let len = c.try_map_u8(f.descriptor_length, |declared| {
            let len = usize::from(declared);
            // A complete ES/program loop cannot be extended by bytes of the next record.
            // A standalone input, in contrast, may still be physically truncated.
            if !matches!(location, DescriptorLocation::Standalone) && len > available {
                return Err(Error::DescriptorLengthOutOfBounds {
                    declared,
                    remaining: available,
                });
            }
            let valid = match tag {
                descriptor_tag::HIERARCHY => len == HierarchyDescriptor::LEN,
                descriptor_tag::VVC_VIDEO => VvcVideoDescriptor::valid_length(len),
                descriptor_tag::EXTENSION => len >= EXTENSION_TAG_BYTES,
                _ => true,
            };
            if !valid {
                return Err(Error::descriptor_field(
                    f.descriptor_length,
                    declared,
                    "impossible size for descriptor syntax",
                ));
            }
            Ok(len)
        })?;
        match tag {
            descriptor_tag::VVC_VIDEO => c
                .msb_bits(f.vvc_video, len, |b| {
                    VvcVideoDescriptor::read(b, len, location.vvc())
                })
                .map(Self::VvcVideo),
            descriptor_tag::HIERARCHY => c
                .msb_bits(f.hierarchy, len, |b| {
                    HierarchyDescriptor::read(b, location.vvc(), layers)
                })
                .map(Self::Hierarchy),
            descriptor_tag::EXTENSION => {
                let (data, timing) =
                    c.sub_bytes_with_raw(f.extension, len, |sub| -> Result<_> {
                        let ext = sub.try_map_u8(f.extension_descriptor_tag, |ext| {
                            if ext == extension_descriptor_tag::VVC_TIMING_AND_HRD
                                && len == EXTENSION_TAG_BYTES
                            {
                                return Err(Error::descriptor_field(
                                    f.extension_descriptor_tag,
                                    ext,
                                    "VVC timing and HRD descriptor lacks the flags byte",
                                ));
                            }
                            Ok(ext)
                        })?;
                        if ext != extension_descriptor_tag::VVC_TIMING_AND_HRD {
                            sub.remaining_bytes(f.extension_data);
                            return Ok(None);
                        }
                        let size = sub.remaining();
                        sub.msb_bits(f.vvc_timing_and_hrd, size, |b| {
                            VvcTimingAndHrdDescriptor::read(b, size)
                        })
                        .map(Some)
                    })?;
                Ok(match timing {
                    Some(timing) => Self::VvcTimingAndHrd(timing),
                    None => Self::Other {
                        descriptor_tag: tag,
                        data,
                    },
                })
            }
            _ => Ok(Self::Other {
                descriptor_tag: tag,
                data: c.bytes(f.data, len)?,
            }),
        }
    }
}

impl WireInspect for TsDescriptor {
    type Error = Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self> {
        Self::decode_at(
            c,
            DescriptorLocation::Standalone,
            &mut HierarchyIndices::default(),
        )
    }
}

impl WireDecode for TsDescriptor {
    type Error = Error;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self> {
        Self::decode_wire(reader)
    }
}

impl WireFrame for TsDescriptor {
    fn peek_frame_len(buf: &[u8]) -> Result<Option<usize>> {
        Ok(buf.get(1).map(|&len| HEADER_BYTES + usize::from(len)))
    }
}

impl WireEncode for TsDescriptor {
    type Error = Error;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<()> {
        let len = self.body_len(DescriptorLocation::Standalone)?;
        w.write_u8(self.descriptor_tag());
        w.write_u8(len);
        match self {
            Self::VvcVideo(video) => video.write(w),
            Self::VvcTimingAndHrd(timing) => {
                w.write_u8(extension_descriptor_tag::VVC_TIMING_AND_HRD);
                timing.write(w);
            }
            Self::Hierarchy(hierarchy) => hierarchy.write(w),
            Self::Other { data, .. } => w.write_slice(data),
        }
        Ok(())
    }
}

/// H.222.0 V9 §2.1.131 specifies ones unless a particular field says otherwise.
pub(super) fn reserved_ones(b: &mut impl BitCursor, field: FieldSpec, width: u32) -> Result<()> {
    b.try_map_bits(field, width, |value| {
        if value != (1 << width) - 1 {
            return Err(Error::descriptor_field(
                field,
                value,
                "expected all one bits",
            ));
        }
        Ok(())
    })
}

/// Program-local hierarchy relations in H.222.0 V9 Table 2-50.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[repr(u8)]
#[inspect(table = "mpegts.hierarchy_type", spec = media_standards::H222_0_V9, clause = "Table 2-50")]
pub enum HierarchyType {
    #[inspect(status = reserved)]
    Reserved0 = 0,
    SpatialScalability = 1,
    SnrScalability = 2,
    TemporalScalability = 3,
    DataPartitioning = 4,
    ExtensionBitstream = 5,
    PrivateStream = 6,
    MultiViewProfile = 7,
    /// Multiple scalability dimensions or an MV-HEVC sub-partition.
    CombinedScalability = 8,
    MvcOrMvcdSubBitstream = 9,
    AuxiliaryPictureLayer = 10,
    #[inspect(status = reserved)]
    Reserved11 = 11,
    #[inspect(status = reserved)]
    Reserved12 = 12,
    #[inspect(status = reserved)]
    Reserved13 = 13,
    #[inspect(status = reserved)]
    Reserved14 = 14,
    /// Base layer, base view or base temporal sub-bitstream for the indicated codec.
    BaseLayer = 15,
}

impl TryFrom<u8> for HierarchyType {
    type Error = Error;

    fn try_from(code: u8) -> Result<Self> {
        use HierarchyType::*;
        Ok(match code {
            0 => Reserved0,
            1 => SpatialScalability,
            2 => SnrScalability,
            3 => TemporalScalability,
            4 => DataPartitioning,
            5 => ExtensionBitstream,
            6 => PrivateStream,
            7 => MultiViewProfile,
            8 => CombinedScalability,
            9 => MvcOrMvcdSubBitstream,
            10 => AuxiliaryPictureLayer,
            11 => Reserved11,
            12 => Reserved12,
            13 => Reserved13,
            14 => Reserved14,
            15 => BaseLayer,
            _ => {
                return Err(Error::descriptor_field(
                    HierarchyDescriptor::F.hierarchy_type,
                    code,
                    "expected a four-bit hierarchy type",
                ));
            }
        })
    }
}

impl From<HierarchyType> for u8 {
    fn from(value: HierarchyType) -> Self {
        value as u8
    }
}

impl HierarchyType {
    fn check(self, stream: Option<VvcStreamType>) -> Result<Self> {
        let valid = match stream {
            Some(VvcStreamType::VideoOrTemporalSubBitstream) => self == Self::BaseLayer,
            Some(VvcStreamType::TemporalSubset) => self == Self::TemporalScalability,
            None => true,
        };
        if !valid {
            return Err(Error::descriptor_field(
                HierarchyDescriptor::F.hierarchy_type,
                u8::from(self),
                "hierarchy type conflicts with the VVC stream type",
            ));
        }
        Ok(self)
    }
}

// Section 2.6.7 gives zero a specific meaning and reserves one. These
// one-bit fields cannot be interpreted as ordinary true/false predicates.
wire_codec::value_table! {
    ViewScalability, "mpegts.hierarchy.no_view_scalability_flag", media_standards::H222_0_V9, "2.6.7",
    [
        (Exact(0), Assigned, "Additional views", "This element adds views."),
        (Exact(1), Reserved, "Reserved", "The reserved one bit makes no positive assertion."),
    ]
}

wire_codec::value_table! {
    TemporalScalability, "mpegts.hierarchy.no_temporal_scalability_flag", media_standards::H222_0_V9, "2.6.7",
    [
        (Exact(0), Assigned, "Higher frame rate", "This element enhances frame rate."),
        (Exact(1), Reserved, "Reserved", "The reserved one bit makes no positive assertion."),
    ]
}

wire_codec::value_table! {
    SpatialScalability, "mpegts.hierarchy.no_spatial_scalability_flag", media_standards::H222_0_V9, "2.6.7",
    [
        (Exact(0), Assigned, "Higher spatial resolution", "This element enhances spatial resolution."),
        (Exact(1), Reserved, "Reserved", "The reserved one bit makes no positive assertion."),
    ]
}

wire_codec::value_table! {
    QualityScalability, "mpegts.hierarchy.no_quality_scalability_flag", media_standards::H222_0_V9, "2.6.7",
    [
        (Exact(0), Assigned, "Higher fidelity", "This element enhances fidelity."),
        (Exact(1), Reserved, "Reserved", "The reserved one bit makes no positive assertion."),
    ]
}

wire_codec::value_table! {
    TrefIndication, "mpegts.hierarchy.tref_present_flag", media_standards::H222_0_V9, "2.6.7",
    [
        (Exact(0), Assigned, "TREF permitted", "This element may carry TREF in PES packet headers."),
        (Exact(1), Reserved, "Reserved", "The reserved one bit makes no positive assertion."),
    ]
}

/// H.222.0 V9 Table 2-49. Indices refer to the program, never directly to a PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "mpegts_hierarchy_descriptor", spec = media_standards::H222_0_V9, syntax = "2.6.6", semantics = "2.6.7")]
#[wire_transient(
    reserved_1,
    domain = Reserved,
    doc = "Two reserved one bits before the layer index.",
    constraint = "2.1.131"
)]
#[wire_transient(
    reserved_2,
    domain = Reserved,
    doc = "Reserved one bit before the embedded layer index.",
    constraint = "2.1.131"
)]
#[wire_transient(
    reserved_3,
    domain = Reserved,
    doc = "Two reserved one bits before the channel.",
    constraint = "2.1.131"
)]
pub struct HierarchyDescriptor {
    /// Zero indicates that this element adds views. One is reserved.
    #[wire(values = ViewScalability)]
    pub no_view_scalability_flag: bool,
    /// Zero indicates that this element enhances frame rate. One is reserved.
    #[wire(values = TemporalScalability)]
    pub no_temporal_scalability_flag: bool,
    /// Zero indicates that this element enhances spatial resolution. One is reserved.
    #[wire(values = SpatialScalability)]
    pub no_spatial_scalability_flag: bool,
    /// Zero indicates that this element enhances fidelity. One is reserved.
    #[wire(values = QualityScalability)]
    pub no_quality_scalability_flag: bool,
    /// Relationship to the embedded layer, restricted for VVC elementary streams.
    #[wire(values = HierarchyType, constraint = "2.23.1")]
    pub hierarchy_type: HierarchyType,
    /// Six-bit identifier of this element in the program's hierarchy.
    #[wire(domain = Identifier)]
    pub hierarchy_layer_index: u8,
    /// Zero indicates that this element may carry TREF in PES packet headers. One is reserved.
    #[wire(values = TrefIndication)]
    pub tref_present_flag: bool,
    /// Raw referenced layer index, undefined but preserved for the base layer.
    #[wire(domain = Identifier)]
    pub hierarchy_embedded_layer_index: u8,
    /// Ordered transmission channel number. The lowest number is the most robust channel.
    #[wire(domain = Numeric)]
    pub hierarchy_channel: u8,
}

impl HierarchyDescriptor {
    const LEN: usize = 4;
    pub(super) const INDEX_BITS: u32 = 6;
    const INDEX_RESERVED: u8 = 0b1100_0000;
    const EMBEDDED_RESERVED: u8 = 0b0100_0000;

    pub const fn dependency_layer_index(&self) -> Option<u8> {
        match self.hierarchy_type {
            HierarchyType::BaseLayer => None,
            _ => Some(self.hierarchy_embedded_layer_index),
        }
    }

    fn read(
        b: &mut impl BitCursor,
        stream: Option<VvcStreamType>,
        layers: &mut HierarchyIndices,
    ) -> Result<Self> {
        let f = Self::F;
        let no_view_scalability_flag = b.bit(f.no_view_scalability_flag)?;
        let no_temporal_scalability_flag = b.bit(f.no_temporal_scalability_flag)?;
        let no_spatial_scalability_flag = b.bit(f.no_spatial_scalability_flag)?;
        let no_quality_scalability_flag = b.bit(f.no_quality_scalability_flag)?;
        let hierarchy_type = b.try_map_bits(f.hierarchy_type, 4, |v| {
            HierarchyType::try_from(v as u8)?.check(stream)
        })?;
        reserved_ones(b, f.reserved_1, 2)?;
        let hierarchy_layer_index =
            b.try_map_bits(f.hierarchy_layer_index, Self::INDEX_BITS, |v| {
                layers.claim(v as u8)
            })?;
        let tref_present_flag = b.bit(f.tref_present_flag)?;
        reserved_ones(b, f.reserved_2, 1)?;
        let hierarchy_embedded_layer_index =
            b.u8_bits(f.hierarchy_embedded_layer_index, Self::INDEX_BITS)?;
        reserved_ones(b, f.reserved_3, 2)?;
        let hierarchy_channel = b.u8_bits(f.hierarchy_channel, Self::INDEX_BITS)?;
        Ok(Self {
            no_view_scalability_flag,
            no_temporal_scalability_flag,
            no_spatial_scalability_flag,
            no_quality_scalability_flag,
            hierarchy_type,
            hierarchy_layer_index,
            tref_present_flag,
            hierarchy_embedded_layer_index,
            hierarchy_channel,
        })
    }

    fn validate(&self, stream: Option<VvcStreamType>) -> Result<()> {
        self.hierarchy_type.check(stream)?;
        let f = Self::F;
        for (field, value) in [
            (f.hierarchy_layer_index, self.hierarchy_layer_index),
            (
                f.hierarchy_embedded_layer_index,
                self.hierarchy_embedded_layer_index,
            ),
            (f.hierarchy_channel, self.hierarchy_channel),
        ] {
            if value >= 1 << Self::INDEX_BITS {
                return Err(Error::descriptor_field(
                    field,
                    value,
                    "expected a six-bit value",
                ));
            }
        }
        Ok(())
    }

    fn write(&self, w: &mut ByteWriter<'_>) {
        w.write_u8(
            (u8::from(self.no_view_scalability_flag) << 7)
                | (u8::from(self.no_temporal_scalability_flag) << 6)
                | (u8::from(self.no_spatial_scalability_flag) << 5)
                | (u8::from(self.no_quality_scalability_flag) << 4)
                | u8::from(self.hierarchy_type),
        );
        w.write_u8(Self::INDEX_RESERVED | self.hierarchy_layer_index);
        w.write_u8(
            (u8::from(self.tref_present_flag) << 7)
                | Self::EMBEDDED_RESERVED
                | self.hierarchy_embedded_layer_index,
        );
        w.write_u8(Self::INDEX_RESERVED | self.hierarchy_channel);
    }
}
