mod compact;
mod sap;
mod visual;
pub use compact::{
    CompactGroupIndex, CompactGroupPattern, CompactGroupWidth, CompactSampleToGroupBox,
};
pub use sap::{SapEntry, SapGroupParameter, SapType, UnassignedSapType};

#[cfg(feature = "av2")]
pub use sap::{Av2LayerIdentifier, Av2OperatingPointIdentifier, Av2SapTarget};

use std::{borrow::Cow, collections::BTreeSet};

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, FieldSpec, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};

/// Alternative sample-to-group representations, retained in wire order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampleGroupMapping {
    Runs(SampleToGroupBox),
    Compact(CompactSampleToGroupBox),
}

impl SampleGroupMapping {
    pub fn grouping_type(&self) -> FourCC {
        match self {
            Self::Runs(v) => v.grouping_type,
            Self::Compact(v) => v.grouping_type,
        }
    }

    pub fn grouping_type_parameter(&self) -> Option<u32> {
        match self {
            Self::Runs(v) => v.grouping_type_parameter,
            Self::Compact(v) => v.grouping_type_parameter,
        }
    }

    pub(super) fn encode_box(&self, in_fragment: bool) -> Mp4FormatResult<Bytes> {
        match self {
            Self::Runs(v) => encode_box(FourCC::SBGP, v),
            Self::Compact(v) => {
                v.check_scope(in_fragment)?;
                encode_box(FourCC::CSGP, v)
            }
        }
    }
}

pub(super) struct GroupingType;
struct HierarchyType;

// An esgh entry names transformations as well as essential sample groups.
// The hierarchy itself is a grouping criterion, not a transformation.
macro_rules! sample_group_types {
    ($($group:expr,)+) => {
        crate::fourcc::fourcc_table! {
            GroupingType, "mp4.grouping_type",
            [
                (media_standards::ISO_14496_12_2026, Some("8.9.3.3")),
                (media_standards::MP4RA_SAMPLE_GROUPS_20261120, None),
            ],
            [
                FourCC::ESGH.value("Hierarchy of essential sample descriptions and transformations."),
                $($group,)+
            ]
        }

        crate::fourcc::fourcc_table! {
            HierarchyType, "mp4.esgh.sample_group_description_type",
            [
                (media_standards::ISO_14496_12_2026, Some("10.12.3")),
                (media_standards::MP4RA_SAMPLE_GROUPS_20261120, None),
            ],
            [
                FourCC::STSD.value("Processing specified by the sample description."),
                FourCC::CENC.value("Common encryption processing. This hierarchy must also name stsd."),
                $($group,)+
            ]
        }
    };
}

sample_group_types! {
    FourCC::registered(b"2dsr", "Spatial relationship in two dimensions."),
    FourCC::registered(b"3gag", "Video buffering parameters for 3GPP streaming."),
    FourCC::registered(b"alst", "Alternative sample sequence for startup."),
    FourCC::registered(b"aud ", "Access unit delimiters."),
    FourCC::registered(b"av1f", "AV1 forward key frames."),
    FourCC::registered(b"av1m", "AV1 samples containing multiple frames."),
    FourCC::registered(b"av1M", "AV1 metadata samples."),
    FourCC::registered(b"av1s", "AV1 switch frames."),
    FourCC::registered(b"avcb", "AVC hypothetical reference decoder parameters."),
    FourCC::registered(b"avll", "AVC layer descriptions."),
    FourCC::registered(b"avss", "AVC subsequences."),
    FourCC::registered(b"dcfi", "VVC decoding capabilities."),
    FourCC::registered(b"drap", "Dependent random access points."),
    FourCC::registered(b"dtrt", "SVC decoding time adjustments."),
    FourCC::registered(b"eob ", "End of a coded bitstream."),
    FourCC::registered(b"eos ", "End of a coded sequence."),
    FourCC::registered(b"eqiv", "Equivalent image samples."),
    FourCC::registered(b"lbli", "External HEVC base layer."),
    FourCC::registered(b"linf", "Layer information for layered HEVC or VVC."),
    FourCC::registered(b"minp", "VVC pictures containing mixed NAL unit types."),
    FourCC::registered(b"mvif", "Scalability information for multiview video."),
    FourCC::registered(b"nalm", "Mapping of NAL units."),
    FourCC::registered(b"oinf", "Operating points for layered HEVC."),
    FourCC::registered(b"opth", "Decoding time hints for operating points."),
    FourCC::registered(b"pase", "Parameter sets."),
    FourCC::registered(b"prol", "Audio pre-roll samples."),
    FourCC::registered(b"pss1", "Presence of in-band parameter sets."),
    FourCC::registered(b"rap ", "Random access points."),
    FourCC::registered(b"rash", "Bitrate sharing across tracks."),
    FourCC::registered(b"refs", "Direct reference samples."),
    FourCC::ROLL.value("Recovery using pre-roll or post-roll samples."),
    FourCC::registered(b"rror", "Ordering of rectangular regions."),
    FourCC::registered(b"sap ", "Stream access points."),
    FourCC::registered(b"seam", "Matching samples in overlapping, independently stored segments."),
    FourCC::registered(b"seig", "Sample encryption parameters."),
    FourCC::registered(b"scif", "SVC scalability information."),
    FourCC::registered(b"scnm", "AVC, SVC and MVC group mapping."),
    FourCC::registered(b"spid", "VVC subpicture identifiers."),
    FourCC::registered(b"spli", "VVC subpicture levels."),
    FourCC::registered(b"spor", "Ordering of VVC subpictures."),
    FourCC::registered(b"stsa", "Stepwise temporal layer access."),
    FourCC::registered(b"stmi", "Association of a sample with a metadata item."),
    FourCC::registered(b"sulm", "Layout of VVC subpictures."),
    FourCC::SYNC.value("Synchronization samples in NAL unit streams."),
    FourCC::registered(b"tele", "Temporal level of a sample."),
    FourCC::registered(b"tmsh", "Tile mesh layout."),
    FourCC::registered(b"trif", "Rectangular regions."),
    FourCC::registered(b"tsas", "Access to a temporal sublayer."),
    FourCC::registered(b"tscl", "Temporal layer membership."),
    FourCC::registered(b"vaps", "V3C atlas parameter sets."),
    FourCC::registered(b"vipr", "View priorities."),
    FourCC::registered(b"vopi", "VVC operating points."),
    FourCC::registered(b"aebr", "Automatic exposure bracketing."),
    FourCC::registered(b"afbr", "Flash exposure bracketing."),
    FourCC::registered(b"dobr", "Depth-of-field bracketing."),
    FourCC::registered(b"fobr", "Focus bracketing."),
    FourCC::registered(b"pano", "Samples forming a panorama."),
    FourCC::registered(b"wbbr", "White balance bracketing."),
    FourCC::registered(b"ilce", "Field interlacing mode."),
    FourCC::registered(b"pprr", "Picture-in-picture region replacement."),
    FourCC::registered(b"pasr", "Sample-specific pixel aspect ratio."),
    FourCC::registered(b"casg", "Sample-specific clean aperture."),
    FourCC::registered(b"edrp", "Extended dependent random access points."),
    FourCC::registered(b"it35", "ITU-T T.35 data for a group of samples."),
    FourCC::registered(b"nfas", "Samples with an active neural-network post-filter."),
    FourCC::registered(b"nfcs", "Neural-network post-filter characteristics."),
}

/// Packed 8-bit sample dependency byte inside `sdtp` (ISO/IEC 14496-12 §8.6.4).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SampleDependencyFlags(pub u8);

impl SampleDependencyFlags {
    #[inline]
    pub const fn is_leading(self) -> u8 {
        (self.0 >> 6) & 0x03
    }

    #[inline]
    pub const fn sample_depends_on(self) -> u8 {
        (self.0 >> 4) & 0x03
    }

    #[inline]
    pub const fn sample_is_depended_on(self) -> u8 {
        (self.0 >> 2) & 0x03
    }

    #[inline]
    pub const fn sample_has_redundancy(self) -> u8 {
        self.0 & 0x03
    }
}

impl InspectLabel for SampleDependencyFlags {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!("0x{:02x}", self.0)))
    }
}

/// `SampleDependencyTypeBox` (`sdtp` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sdtp", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.4.2", semantics = "8.6.4.3")]
pub struct SampleDependencyTypeBox {
    /// Version 0 and the 24-bit FullBox flags.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Each sample byte packs leading status (bits 7–6), dependency on other samples (5–4), dependence by other samples (3–2) and redundancy (1–0).
    /// Zero means unknown in each pair. Leading status 1, 2 and 3 indicate dependent leading, non-leading and decodable leading respectively.
    /// The other pairs use 1 for yes, 2 for no and reserve 3.
    #[wire(domain = Bitmask)]
    pub samples: Vec<SampleDependencyFlags>,
}

impl WireInspect for SampleDependencyTypeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::SDTP))?;
        let count = c.remaining();
        let samples = c.table_entries(f.samples, count, |ec, idx| {
            Ok::<_, Mp4FormatError>(SampleDependencyFlags(ec.u8_indexed(f.samples, idx)?))
        })?;
        Ok(Self {
            full_header,
            samples,
        })
    }
}

impl WireDecode for SampleDependencyTypeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleDependencyTypeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::SDTP)?;
        for s in &self.samples {
            writer.write_u8(s.0);
        }
        Ok(())
    }
}

/// Entry inside `SampleToGroupBox` (`sbgp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sbgp_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.2.2", semantics = "8.9.2.3")]
pub struct SampleToGroupEntry {
    /// Number of consecutive samples assigned to the same sample group description.
    #[wire(domain = Numeric)]
    pub sample_count: u32,
    /// One-based index into the matching `sgpd` description table, or 0 when the run belongs to no group (values from `0x10001` select fragment-local descriptions).
    #[wire(domain = Numeric)]
    pub group_description_index: u32,
}

impl WireInspect for SampleToGroupEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            sample_count: c.u32_be(f.sample_count)?,
            group_description_index: c.u32_be(f.group_description_index)?,
        })
    }
}

/// `SampleToGroupBox` (`sbgp` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sbgp", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.2.2", semantics = "8.9.2.3")]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "Number of sample-to-group run entries following the header."
)]
pub struct SampleToGroupBox {
    /// FullBox version and flags header. Version 0 omits `grouping_type_parameter` and version 1 includes it.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Four-character code identifying the sample grouping criterion shared with the corresponding `sgpd` box.
    #[wire(values = GroupingType, fourcc)]
    pub grouping_type: FourCC,
    /// Version 1 subtype defined by grouping_type. The esgh hierarchy requires zero.
    #[wire(domain = Contextual, constraint = "10.12.1")]
    pub grouping_type_parameter: Option<u32>,
    /// Run-length entries indexed from zero mapping consecutive samples to `sgpd` group descriptions.
    #[wire(domain = Structure)]
    pub entries: Vec<SampleToGroupEntry>,
}

fn read_grouping_parameter<C: ByteCursor>(
    c: &mut C,
    field: FieldSpec,
    box_type: FourCC,
    grouping_type: FourCC,
) -> Mp4FormatResult<u32> {
    if grouping_type == FourCC::SAP {
        return SapGroupParameter::decode(c, field);
    }
    c.try_map_u32_be(field, |value| {
        check_grouping_parameter(box_type, grouping_type, value)
    })
}

fn check_grouping_parameter(
    box_type: FourCC,
    grouping_type: FourCC,
    parameter: u32,
) -> Mp4FormatResult<u32> {
    if grouping_type == FourCC::SAP {
        return Ok(SapGroupParameter::from(parameter).canonical_word());
    }
    if grouping_type == FourCC::ESGH && parameter != 0 {
        return Err(Mp4FormatError::InvalidField {
            box_type,
            field: "grouping_type_parameter",
            reason: format!("esgh requires zero, got {parameter}"),
        });
    }
    Ok(parameter)
}

impl WireInspect for SampleToGroupBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::SBGP)
        })?;
        let grouping_type = FourCC::from_be_u32(c.u32_be(f.grouping_type)?);
        let grouping_type_parameter = if full_header.version == 1 {
            Some(read_grouping_parameter(
                c,
                f.grouping_type_parameter,
                FourCC::SBGP,
                grouping_type,
            )?)
        } else {
            None
        };
        let entry_count = c.u32_be(f.entry_count)? as usize;
        let expected = entry_count
            .checked_mul(8)
            .ok_or(Mp4FormatError::SizeOverflow("sbgp entries"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::SBGP,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let entries = c.table_entries(f.entries, entry_count, |ec, idx| {
            ec.scope_indexed(f.entries, idx, SampleToGroupEntry::decode_wire)
        })?;
        Ok(Self {
            full_header,
            grouping_type,
            grouping_type_parameter,
            entries,
        })
    }
}

impl WireDecode for SampleToGroupBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleToGroupBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("sbgp entry count"))?;
        FullBoxHeader::require_v0_v1(FourCC::SBGP, self.full_header.version)?;
        let parameter = check_grouping_parameter(
            FourCC::SBGP,
            self.grouping_type,
            self.grouping_type_parameter.unwrap_or(0),
        )?;
        let mut hdr = self.full_header;
        if self.grouping_type_parameter.is_some() && hdr.version == 0 {
            hdr.version = 1;
        }
        hdr.encode(writer)?;
        writer.write_slice(self.grouping_type.as_bytes());
        if hdr.version >= 1 {
            writer.write_u32_be(parameter);
        }
        writer.write_u32_be(count);
        for e in &self.entries {
            writer.write_u32_be(e.sample_count);
            writer.write_u32_be(e.group_description_index);
        }
        Ok(())
    }
}

/// Entry payload inside `SampleGroupDescriptionBox` (`sgpd`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sgpd_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.3.2", semantics = "8.9.3.3")]
#[wire_scope(
    sap,
    direct_only,
    syntax = "10.6.2",
    semantics = "10.6.3",
    doc = "Stream access point description for the target layers."
)]
#[wire_scope(
    pasr,
    direct_only,
    syntax = "10.9.2",
    semantics = "10.9.3",
    constraint = "10.9.1",
    doc = "Pixel aspect ratio applicable to samples assigned to this description."
)]
#[wire_scope(
    casg,
    direct_only,
    syntax = "10.10.2",
    semantics = "10.10.3",
    constraint = "10.10.1",
    doc = "Clean aperture applicable to samples assigned to this description."
)]
#[wire_opaque(
    unparsed,
    local,
    doc = "Remainder of a bounded visual description after a failed field or unexpected suffix."
)]
#[wire_scope(
    esgh,
    direct_only,
    syntax = "10.12.2",
    constraint = "10.12.1",
    doc = "Processing order of essential sample groups and transformations."
)]
#[wire_transient(
    num_groupings,
    domain = Numeric,
    direct_only,
    syntax = "10.12.2",
    semantics = "10.12.3",
    doc = "Number of four-character codes in this hierarchy entry."
)]
#[wire_transient(
    sample_group_description_type,
    values = HierarchyType,
    fourcc,
    direct_only,
    syntax = "10.12.2",
    semantics = "10.12.3",
    doc = "Transformation or essential grouping type in processing order."
)]
pub struct SampleGroupDescriptionEntry {
    /// The parent grouping_type selects the entry syntax. The esgh hierarchy is decoded into child fields while other descriptions retain the original bytes.
    #[wire(domain = Contextual)]
    pub payload: Bytes,
}

impl SampleGroupDescriptionEntry {
    fn read_hierarchy<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<()> {
        Self::visit_hierarchy(c, |_| {})
    }

    fn visit_hierarchy<C: ByteCursor>(
        c: &mut C,
        mut visit: impl FnMut(FourCC),
    ) -> Mp4FormatResult<()> {
        let f = &Self::F;
        let length = c.remaining();
        let count = c.try_map_u32_be(f.num_groupings, |count| {
            if 4 + 4 * u64::from(count) != length as u64 {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SGPD,
                    field: "num_groupings",
                    reason: format!(
                        "{count} transformations cannot fill a {length}-byte esgh entry"
                    ),
                });
            }
            Ok(count)
        })?;
        let mut has_stsd = false;
        let mut has_cenc = false;
        for index in 0..count {
            let kind =
                FourCC::from_be_u32(c.u32_be_indexed(f.sample_group_description_type, index)?);
            has_stsd |= kind == FourCC::STSD;
            has_cenc |= kind == FourCC::CENC;
            visit(kind);
        }
        if has_cenc && !has_stsd {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SGPD,
                field: "sample_group_description_type",
                reason: "an esgh entry containing cenc must include stsd".into(),
            });
        }
        Ok(())
    }

    /// Parse `roll` audio pre-roll / roll recovery distance (`i16` big-endian) when 2 bytes.
    pub fn as_roll_recovery(&self) -> Option<i16> {
        if self.payload.len() == 2 {
            Some(i16::from_be_bytes([self.payload[0], self.payload[1]]))
        } else {
            None
        }
    }
}

/// `SampleGroupDescriptionBox` (`sgpd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sgpd", spec = media_standards::ISO_14496_12_2026, syntax = "8.9.3.2", semantics = "8.9.3.3", constraint = "8.9.3.1")]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "Number of sample group description entries in the table."
)]
#[wire_transient(
    description_length,
    domain = Numeric,
    doc = "Byte length of the following entry payload, indexed from zero, present only when version is at least 1 and `default_length` is 0."
)]
#[wire_transient(
    entry_payload,
    domain = Opaque,
    doc = "Raw entry bytes for grouping types without a structural reader. Entries of type esgh use the separate hierarchy fields."
)]
pub struct SampleGroupDescriptionBox {
    /// Version 1 adds default_length, version 2 adds default_group_description_index, and version 3 marks an essential group. Flags are zero in a track fragment. In a sample table bits 0 and 1 signal static descriptions and static mapping.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Grouping criterion referenced by matching `sbgp` boxes. The hierarchy `esgh` requires version 3.
    #[wire(values = GroupingType, fourcc, constraint = "10.12.1")]
    pub grouping_type: FourCC,
    /// Common entry byte length for version 1 and later, or 0 when each entry carries its own `description_length` prefix.
    #[wire(domain = Numeric)]
    pub default_length: Option<u32>,
    /// Default description for samples with no group mapping, introduced in version 2. Zero means none, track indices start at 1 and fragment-local indices at 0x10001.
    #[wire(domain = Numeric, rename = "default_group_description_index")]
    pub default_sample_description_index: Option<u32>,
    /// Descriptions in wire order, indexed from zero in the trace. References in sbgp start at 1 for the track and 0x10001 for the fragment.
    #[wire(domain = Structure)]
    pub entries: Vec<SampleGroupDescriptionEntry>,
}

impl SampleGroupDescriptionBox {
    /// ISO/IEC 14496-12 §8.9.3.1. No fragment may add descriptions of this type.
    pub fn static_group_description(&self) -> bool {
        const STATIC_GROUP_DESCRIPTION: u32 = 0x000001;
        self.full_header.flags & STATIC_GROUP_DESCRIPTION != 0
    }

    /// ISO/IEC 14496-12 §8.9.3.1. All samples use the applicable default.
    pub fn static_mapping(&self) -> bool {
        const STATIC_MAPPING: u32 = 0x000002;
        self.full_header.flags & STATIC_MAPPING != 0
    }

    /// ISO/IEC 14496-12 §8.9.3.1. A reader must understand these descriptions
    /// before processing the track, even if no explicit mapping is present.
    pub fn is_essential(&self) -> bool {
        self.full_header.version == 3
    }

    /// §10.12.1 applies to the complete set of descriptions for one track.
    /// Bound the set by the declared groups, independent of the number of transformations.
    pub(super) fn check_essential_hierarchy(track_id: u32, groups: &[Self]) -> Mp4FormatResult<()> {
        let mut missing: BTreeSet<_> = groups
            .iter()
            .filter(|g| g.is_essential() && g.grouping_type != FourCC::ESGH)
            .map(|g| g.grouping_type)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        for entry in groups
            .iter()
            .filter(|g| g.grouping_type == FourCC::ESGH)
            .flat_map(|g| &g.entries)
        {
            SampleGroupDescriptionEntry::visit_hierarchy(
                &mut ByteReader::from_slice(&entry.payload),
                |kind| {
                    missing.remove(&kind);
                },
            )?;
            if missing.is_empty() {
                return Ok(());
            }
        }
        if let Some(kind) = missing.first() {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::STBL,
                field: "sgpd",
                reason: format!(
                    "track {track_id} must list essential group {kind} in an esgh entry"
                ),
            });
        }
        Ok(())
    }

    fn check_version(version: u8) -> Mp4FormatResult<u8> {
        match version {
            0..=3 => Ok(version),
            _ => Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SGPD,
                version,
            }),
        }
    }

    fn check_grouping_type(version: u8, grouping_type: FourCC) -> Mp4FormatResult<FourCC> {
        if grouping_type == FourCC::ESGH && version != 3 {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SGPD,
                field: "grouping_type",
                reason: format!("esgh requires version 3, got {version}"),
            });
        }
        Ok(grouping_type)
    }

    /// Check the expanded table budget before growing a description dictionary.
    pub fn check_entry_count(count: usize) -> Mp4FormatResult<()> {
        if count > (64 * 1024 * 1024) / size_of::<SampleGroupDescriptionEntry>() {
            return Err(Mp4FormatError::SizeOverflow("expanded sgpd entries"));
        }
        Ok(())
    }
}

impl WireInspect for SampleGroupDescriptionBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_checked(c, Self::check_version)
        })?;
        let grouping_type = c.try_map_u32_be(f.grouping_type, |value| {
            Self::check_grouping_type(full_header.version, FourCC::from_be_u32(value))
        })?;
        let default_length = if full_header.version >= 1 {
            Some(c.try_map_u32_be(f.default_length, |length| {
                if grouping_type == FourCC::SAP && length != 0 {
                    SapEntry::check_length("default_length", length as usize)?;
                }
                Ok::<_, Mp4FormatError>(length)
            })?)
        } else {
            None
        };
        let default_sample_description_index = if full_header.version >= 2 {
            Some(c.u32_be(f.default_sample_description_index)?)
        } else {
            None
        };
        let entry_count = c.u32_be(f.entry_count)? as usize;

        let fixed_v0_len = if full_header.version == 0 {
            if entry_count == 0 {
                Some(0usize)
            } else if grouping_type == FourCC::SAP {
                Some(SapEntry::LEN)
            } else if let Some(len) = visual::fixed_len(grouping_type) {
                Some(len)
            } else if grouping_type == FourCC::ROLL {
                let expected = entry_count
                    .checked_mul(2)
                    .ok_or(Mp4FormatError::SizeOverflow("sgpd roll entries"))?;
                if c.remaining() < expected {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::SGPD,
                        expected: expected as u64,
                        actual: c.remaining() as u64,
                    });
                }
                Some(2usize)
            } else if c.remaining() < entry_count {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::SGPD,
                    expected: entry_count as u64,
                    actual: c.remaining() as u64,
                });
            } else if c.remaining().is_multiple_of(entry_count) {
                Some(c.remaining() / entry_count)
            } else {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SGPD,
                    field: "entries",
                    reason: format!(
                        "cannot frame {entry_count} v0 {grouping_type} entries from {} bytes",
                        c.remaining()
                    ),
                });
            }
        } else {
            None
        };

        // Each versioned entry consumes either a length word or a non-zero
        // fixed size. Let the cursor locate a short read at the exact entry.
        Self::check_entry_count(entry_count)?;
        let entries = c.table_entries(f.entries, entry_count, |c, idx| {
            let entry_len = if let Some(def_len) = default_length {
                if def_len == 0 {
                    let length = c.u32_be_indexed(f.description_length, idx)? as usize;
                    if grouping_type == FourCC::SAP {
                        SapEntry::check_length("description_length", length)
                            .map_err(|err| c.field_error(f.description_length, err))?;
                    }
                    length
                } else {
                    def_len as usize
                }
            } else {
                fixed_v0_len.unwrap_or(0)
            };
            let payload = if grouping_type == FourCC::SAP {
                c.scope_indexed(f.entries, idx, |c| {
                    c.sub_bytes_with_raw(
                        SampleGroupDescriptionEntry::F.sap,
                        entry_len,
                        SapEntry::decode_wire,
                    )
                })?
                .0
            } else if grouping_type == FourCC::ESGH {
                c.scope_indexed(f.entries, idx, |c| {
                    c.sub_bytes_with_raw(
                        SampleGroupDescriptionEntry::F.esgh,
                        entry_len,
                        SampleGroupDescriptionEntry::read_hierarchy,
                    )
                })?
                .0
            } else if C::TRACING && matches!(grouping_type, FourCC::PASR | FourCC::CASG) {
                c.scope_indexed(f.entries, idx, |c| {
                    visual::inspect_entry(c, grouping_type, entry_len)
                })?
            } else {
                c.bytes_indexed(f.entry_payload, idx, entry_len)?
            };
            Ok::<_, Mp4FormatError>(SampleGroupDescriptionEntry { payload })
        })?;

        Ok(Self {
            full_header,
            grouping_type,
            default_length,
            default_sample_description_index,
            entries,
        })
    }
}

impl WireDecode for SampleGroupDescriptionBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleGroupDescriptionBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        Self::check_version(self.full_header.version)?;
        Self::check_grouping_type(self.full_header.version, self.grouping_type)?;
        Self::check_entry_count(self.entries.len())?;
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("sgpd entry count"))?;
        let version = if self.default_sample_description_index.is_some() {
            self.full_header.version.max(2)
        } else if self.default_length.is_some() {
            self.full_header.version.max(1)
        } else {
            self.full_header.version
        };
        if version == 0 {
            if let Some(first) = self.entries.first() {
                let first_len = first.payload.len();
                if first_len == 0 {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::SGPD,
                        field: "entries",
                        reason: "sgpd v0 entries must have non-zero length".to_owned(),
                    });
                }
                if self.grouping_type == FourCC::ROLL && first_len != 2 {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::SGPD,
                        field: "entries",
                        reason: "sgpd v0 roll entries must be 2 bytes".to_owned(),
                    });
                }
                if let Some(len) = visual::fixed_len(self.grouping_type)
                    && first_len != len
                {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::SGPD,
                        field: "entries",
                        reason: format!(
                            "sgpd v0 {} entries must be {len} bytes",
                            self.grouping_type
                        ),
                    });
                }
                if self.entries.iter().any(|e| e.payload.len() != first_len) {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::SGPD,
                        field: "entries",
                        reason: "sgpd v0 entries must all have identical length".to_owned(),
                    });
                }
            }
        } else {
            let dl = self.default_length.unwrap_or(0);
            if self.grouping_type == FourCC::SAP && dl != 0 {
                SapEntry::check_length("default_length", dl as usize)?;
            }
            if dl > 0 && self.entries.iter().any(|e| e.payload.len() != dl as usize) {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SGPD,
                    field: "entries",
                    reason: format!("sgpd entry payload length does not match default_length {dl}"),
                });
            }
        }
        let hdr = FullBoxHeader::new(version, self.full_header.flags);
        writer.transaction(|writer| {
            hdr.encode(writer)?;
            writer.write_slice(self.grouping_type.as_bytes());
            let def_len = if version >= 1 {
                let dl = self.default_length.unwrap_or(0);
                writer.write_u32_be(dl);
                Some(dl)
            } else {
                None
            };
            if version >= 2 {
                writer.write_u32_be(self.default_sample_description_index.unwrap_or(0));
            }
            writer.write_u32_be(count);
            for entry in &self.entries {
                if self.grouping_type == FourCC::ESGH {
                    SampleGroupDescriptionEntry::read_hierarchy(&mut ByteReader::from_slice(
                        &entry.payload,
                    ))?;
                }
                if def_len == Some(0) {
                    let len = u32::try_from(entry.payload.len())
                        .map_err(|_| Mp4FormatError::SizeOverflow("sgpd entry length"))?;
                    writer.write_u32_be(len);
                }
                if self.grouping_type == FourCC::SAP {
                    entry.as_sap()?.encode(writer)?;
                } else {
                    writer.write_slice(&entry.payload);
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    const HIERARCHY: &[u8] = b"\x03\0\0\0esgh\0\0\0\x08\0\0\0\x01\0\0\0\x01\0\0\0\x01stsd";

    #[test]
    fn sgpd_v3_hierarchy_is_bounded_and_traced_in_wire_order() {
        let report = SampleGroupDescriptionBox::inspect_slice(HIERARCHY);
        let group = report.parsed.unwrap();
        assert_eq!(group.full_header.version, 3);
        assert_eq!(group.entries[0].payload.as_ref(), &HIERARCHY[20..]);
        assert_eq!(group.encode_to_bytes().unwrap().as_ref(), HIERARCHY);
        for split in 1..HIERARCHY.len() {
            let (a, b) = HIERARCHY.split_at(split);
            let mut input = std::collections::VecDeque::from([b, a].concat());
            input.rotate_right(split);
            assert_eq!(input.as_slices(), (a, b));
            assert_eq!(
                SampleGroupDescriptionBox::decode_exact(input).unwrap(),
                group
            );
        }
        for (path, range, value) in [
            ("full_header.version", 0..1, 3),
            ("full_header.flags", 1..4, 0),
            ("grouping_type", 4..8, u32::from_be_bytes(*b"esgh")),
            ("default_length", 8..12, 8),
            ("default_group_description_index", 12..16, 1),
            ("entry_count", 16..20, 1),
            ("entries[0].esgh.num_groupings", 20..24, 1),
            (
                "entries[0].esgh.sample_group_description_type[0]",
                24..28,
                FourCC::STSD.to_be_u32(),
            ),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.value, SyntaxValue::UInt(u64::from(value)));
            assert_eq!(
                report.tree.node_at_bit(BitPos::new(range.start as u32, 0)),
                BitHit::Node(node.id)
            );
        }
        let criterion = report.tree.find_by_path("grouping_type").unwrap();
        let transform = report
            .tree
            .find_by_path("entries[0].esgh.sample_group_description_type[0]")
            .unwrap();
        assert_eq!(criterion.value_info().unwrap().label, "esgh");
        assert_eq!(transform.value_info().unwrap().label, "stsd");
        let types = transform.desc.semantics.values.unwrap();
        assert!(types.lookup(u32::from_be_bytes(*b"esgh").into()).is_none());
        assert!(types.lookup(u32::from_be_bytes(*b"cenc").into()).is_some());
        for end in 0..HIERARCHY.len() {
            let input = &HIERARCHY[..end];
            let report = SampleGroupDescriptionBox::inspect_slice(input);
            let plain = SampleGroupDescriptionBox::decode_exact(input).unwrap_err();
            assert_eq!(
                std::mem::discriminant(&plain),
                std::mem::discriminant(&report.parsed.unwrap_err())
            );
            if end >= 20 {
                let entry = report.tree.find_by_path("entries[0].esgh").unwrap();
                assert_eq!(entry.status, NodeStatus::Truncated);
                assert_eq!(entry.span.byte_range(), 20..end);
            }
        }
        let mut raw = HIERARCHY.to_vec();
        raw.extend_from_slice(b"tail");
        let (plain, tail) = SampleGroupDescriptionBox::decode_prefix(&raw[..]).unwrap();
        let (report, rest) =
            SampleGroupDescriptionBox::inspect_prefix(Bytes::copy_from_slice(&raw));
        assert_eq!(report.parsed.unwrap(), plain);
        assert_eq!(tail, b"tail");
        assert_eq!(rest.as_ref(), tail);

        let variable = b"\x03\0\0\0esgh\0\0\0\0\0\0\0\x01\0\0\0\x02\
                         \0\0\0\x04\0\0\0\0\0\0\0\x0c\0\0\0\x02cencstsd";
        let report = SampleGroupDescriptionBox::inspect_slice(variable);
        let parsed = SampleGroupDescriptionBox::decode_exact(&variable[..]).unwrap();
        assert_eq!(report.parsed.unwrap(), parsed);
        assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), variable);
        let last = report
            .tree
            .find_by_path("entries[1].esgh.sample_group_description_type[1]")
            .unwrap();
        assert_eq!(last.span.byte_range(), 40..44);
        assert_eq!(&variable[last.span.byte_range()], b"stsd");
    }

    #[test]
    fn sgpd_rejects_future_versions_and_invalid_hierarchies_on_both_paths() {
        let mut raw = HIERARCHY.to_vec();
        raw[4..8].copy_from_slice(b"extn");
        raw[20..].copy_from_slice(b"opaque!!");
        let opaque = SampleGroupDescriptionBox::decode_exact(&raw[..]).unwrap();
        assert_eq!(opaque.encode_to_bytes().unwrap().as_ref(), raw);
        let report = SampleGroupDescriptionBox::inspect_slice(&raw);
        assert_eq!(report.parsed.unwrap(), opaque);
        assert_eq!(
            report
                .tree
                .find_by_path("entry_payload[0]")
                .unwrap()
                .span
                .byte_range(),
            20..28
        );
        for (version, path, range) in [
            (4, "full_header.version", 0..1),
            (2, "grouping_type", 4..8),
            (1, "grouping_type", 4..8),
            (0, "grouping_type", 4..8),
        ] {
            let mut invalid = HIERARCHY.to_vec();
            invalid[0] = version;
            let report = SampleGroupDescriptionBox::inspect_slice(&invalid);
            let mut group = SampleGroupDescriptionBox::decode_exact(HIERARCHY).unwrap();
            group.full_header.version = version;
            for error in [
                SampleGroupDescriptionBox::decode_exact(&invalid[..]).unwrap_err(),
                report.parsed.unwrap_err(),
                group.encode_to_bytes().unwrap_err(),
            ] {
                if version == 4 {
                    assert!(matches!(
                        error,
                        Mp4FormatError::UnsupportedVersion {
                            box_type: FourCC::SGPD,
                            version: 4
                        }
                    ));
                } else {
                    assert!(matches!(
                        error,
                        Mp4FormatError::InvalidField {
                            box_type: FourCC::SGPD,
                            field: "grouping_type",
                            ..
                        }
                    ));
                }
            }
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.byte_range(), range);
        }
        for payload in [b"\xff\xff\xff\xffstsd", b"\0\0\0\0stsd", b"\0\0\0\x01cenc"] {
            let mut invalid = HIERARCHY.to_vec();
            invalid[20..].copy_from_slice(payload);
            let report = SampleGroupDescriptionBox::inspect_slice(&invalid);
            let mut group = SampleGroupDescriptionBox::decode_exact(HIERARCHY).unwrap();
            group.entries[0].payload = Bytes::from_static(payload);
            let mut bytes = BytesMut::from(&b"prefix"[..]);
            for error in [
                SampleGroupDescriptionBox::decode_exact(&invalid[..]).unwrap_err(),
                report.parsed.unwrap_err(),
                group.encode(&mut ByteWriter::new(&mut bytes)).unwrap_err(),
            ] {
                assert!(matches!(
                    error,
                    Mp4FormatError::InvalidField {
                        box_type: FourCC::SGPD,
                        ..
                    }
                ));
            }
            assert_eq!(&bytes[..], b"prefix");
            assert_eq!(
                report.tree.find_by_path("entries[0].esgh").unwrap().status,
                NodeStatus::Invalid
            );
        }
    }

    #[test]
    fn esgh_mapping_parameter_must_be_zero() {
        let raw = b"\x01\0\0\0esgh\0\0\0\x01\0\0\0\0";
        let report = SampleToGroupBox::inspect_slice(raw);
        let mapping = SampleToGroupBox {
            full_header: FullBoxHeader::new(1, 0),
            grouping_type: FourCC(*b"esgh"),
            grouping_type_parameter: Some(1),
            entries: vec![],
        };
        for error in [
            SampleToGroupBox::decode_exact(&raw[..]).unwrap_err(),
            report.parsed.unwrap_err(),
            mapping.encode_to_bytes().unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Mp4FormatError::InvalidField {
                    box_type: FourCC::SBGP,
                    field: "grouping_type_parameter",
                    ..
                }
            ));
        }
        let node = report.tree.find_by_path("grouping_type_parameter").unwrap();
        assert_eq!(node.span.byte_range(), 8..12);
        assert_eq!(node.status, NodeStatus::Invalid);
    }

    #[test]
    fn sgpd_v2_default_group_index_and_sbgp_version_are_inspectable() {
        let raw = b"\x02\0\0\0roll\0\0\0\x02\0\0\0\x01\0\0\0\x01\xff\xff";
        let report = SampleGroupDescriptionBox::inspect_slice(raw);
        let group = report.parsed.unwrap();
        assert_eq!(
            group,
            SampleGroupDescriptionBox::decode_exact(&raw[..]).unwrap()
        );
        assert_eq!(group.default_sample_description_index, Some(1));
        assert_eq!(group.entries[0].as_roll_recovery(), Some(-1));
        let node = report
            .tree
            .find_by_path("default_group_description_index")
            .unwrap();
        assert_eq!(node.span.byte_range(), 12..16);
        assert_eq!(node.value, SyntaxValue::UInt(1));
        let report = SampleToGroupBox::inspect_slice(raw);
        assert!(matches!(
            report.parsed,
            Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SBGP,
                version: 2
            })
        ));
        assert_eq!(
            report
                .tree
                .find_by_path("full_header.version")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
        let mapping = SampleToGroupBox {
            full_header: group.full_header,
            grouping_type: group.grouping_type,
            grouping_type_parameter: None,
            entries: vec![],
        };
        assert!(matches!(
            mapping.encode_to_bytes(),
            Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SBGP,
                version: 2
            })
        ));
    }
}
