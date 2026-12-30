//! ISO/IEC 13818-1 Program Specific Information (PAT, PMT, descriptors, CRC-32 verification).

use bytes::{Buf, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectValues, RefRole, StructSchema, ValueInfo,
    ValueKey, ValueTable, WireCodecError, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{MpegTsFormatError, MpegTsFormatResult},
    packet::Pid,
};
use wire_codec::crc::crc32_mpeg2;

mod descriptor;
mod temporal;
mod vvc;
mod vvc_program;

use descriptor::{DescriptorLocation, HierarchyIndices};
pub use descriptor::{HierarchyDescriptor, HierarchyType, TsDescriptor};
pub use temporal::VvcTemporalPlan;
pub use vvc::{
    VvcClock, VvcClockRatio, VvcHdrWcg, VvcStreamType, VvcTemporalRange, VvcTimingAndHrdDescriptor,
    VvcTimingInfo, VvcVideoDescriptor, VvcVideoProperties,
};
pub use vvc_program::{VvcProgram, VvcProgramCheck, VvcProgramElement, VvcTemporalObservations};

pub mod table_id {
    pub const PAT: u8 = 0x00;
    pub const CAT: u8 = 0x01;
    pub const PMT: u8 = 0x02;
    pub const TSDT: u8 = 0x03;
    pub const STUFFING: u8 = 0xFF;
}

pub mod stream_type {
    pub use mpeg2_formats::stream_type::{
        AAC_ADTS, AAC_LATM, AVC, HEVC, MPEG1_AUDIO, MPEG1_VIDEO, MPEG2_AUDIO, MPEG2_VIDEO,
        PES_PRIVATE_DATA, PRIVATE_SECTIONS, TIMED_METADATA, VVC, VVC_TEMPORAL_SUBSET,
    };
    pub const AC3_ATSC: u8 = 0x81;
    pub const SCTE35: u8 = 0x86;
    pub const EAC3_ATSC: u8 = 0x87;
}

// PMT stream types and descriptor tags can be reused by other systems.
// Retain the MPEG private status even when the cited profile assigns a name.
const fn profile_entry(
    code: u8,
    label: &'static str,
    summary: &'static str,
    refs: &'static [wire_codec::SpecRef],
) -> ValueInfo {
    ValueInfo {
        key: ValueKey::Exact(code as u64),
        label,
        summary: Some(summary),
        status: wire_codec::ValueStatus::Private,
        refs,
    }
}

struct PmtStreamType;

impl InspectValues for PmtStreamType {
    const TABLE: &'static ValueTable = {
        const MPEG: &ValueTable = mpeg2_formats::StreamType::TABLE;
        const USER: ValueInfo = *MPEG.entries().last().unwrap();
        const AC3: &[wire_codec::SpecRef] =
            &[media_standards::ATSC_A53_3_2023.reference(RefRole::ValueTable, Some("5.7.1"))];
        const SPLICE: &[wire_codec::SpecRef] =
            &[media_standards::SCTE_35_2023.reference(RefRole::ValueTable, Some("9.9.1"))];
        const EAC3: &[wire_codec::SpecRef] =
            &[media_standards::ATSC_A53_3_2023.reference(RefRole::ValueTable, Some("5.7.3"))];
        const PRIVATE: &[ValueInfo] = &[
            ValueInfo {
                key: ValueKey::Exact(0x80),
                ..USER
            },
            profile_entry(
                stream_type::AC3_ATSC,
                "ATSC AC-3",
                "ATSC uses this private type for AC-3 audio.",
                AC3,
            ),
            ValueInfo {
                key: ValueKey::Range(0x82, 0x85),
                ..USER
            },
            profile_entry(
                stream_type::SCTE35,
                "SCTE 35 splice information",
                "SCTE 35 uses this private type for splice information sections.",
                SPLICE,
            ),
            profile_entry(
                stream_type::EAC3_ATSC,
                "ATSC E-AC-3",
                "ATSC uses this private type for Enhanced AC-3 audio.",
                EAC3,
            ),
            ValueInfo {
                key: ValueKey::Range(0x88, 0xff),
                ..USER
            },
        ];
        const ROWS: [ValueInfo; MPEG.entries().len() - 1 + PRIVATE.len()] =
            mpeg2_formats::with_private_assignments(MPEG, PRIVATE);
        &ValueTable::new("mpegts.stream_type", MPEG.refs, &ROWS)
    };
}

/// H.222.0 V9 Table 2-45 and private assignments used by supported audio formats.
pub mod descriptor_tag {
    pub const HIERARCHY: u8 = 0x04;
    pub const REGISTRATION: u8 = 0x05;
    pub const ISO_639_LANGUAGE: u8 = 0x0A;
    pub const VVC_VIDEO: u8 = 0x39;
    pub const EXTENSION: u8 = 0x3F;
    pub const AC3_DVB: u8 = 0x6A;
    pub const EAC3_DVB: u8 = 0x7A;
    pub const EXTENSION_DVB: u8 = 0x7F;
    pub const AC3_ATSC: u8 = 0x81;
    pub const EAC3_ATSC: u8 = 0xCC;
}

/// MPEG extension identifiers (H.222.0 V9 Table 2-110), distinct from DVB extensions.
pub mod extension_descriptor_tag {
    pub const VVC_TIMING_AND_HRD: u8 = 0x15;
}

/// DVB extension descriptor tag for Opus audio (ETSI TS 103 491 §4 / SMPTE RDD 47).
pub const DVB_EXT_OPUS_AUDIO: u8 = 0x80;

pub const MAX_PSI_SECTION_LEN: u16 = 1021;
pub const MAX_PAT_PMT_SECTION_LEN: u16 = 1021;
const PSI_HEADER_AFTER_LEN: usize = 5;
const CRC_LEN: usize = 4;

/// One entry inside a PAT section. `program_number == 0` identifies the NIT PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "pat_program",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.4.3"
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    doc = "Three reserved bits set to 1 preceding the 13-bit PID."
)]
pub struct PatProgram {
    /// Program number mapped to the PID, with 0 reserved for the network PID.
    #[wire(domain = Identifier)]
    pub program_number: u16,
    /// 13-bit PID of the Program Map Table or Network Information Table packets.
    #[wire(domain = Identifier, hex)]
    pub pid: Pid,
}

/// Program Association Table section (`table_id = 0x00`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "mpegts_pat",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.4.3"
)]
#[wire_scope(
    section_flags,
    doc = "16-bit field packing syntax indicator, zero bit, reserved bits, and section_length."
)]
#[wire_scope(
    body,
    doc = "Section bytes covered by section_length excluding the trailing 4-byte CRC."
)]
#[wire_scope(
    version_flags,
    doc = "Byte packing reserved bits, version_number, and current_next_indicator."
)]
#[wire_scope(
    program,
    doc = "One program_number to PID mapping entry in the PAT loop."
)]
#[wire_scope(
    program_bits,
    doc = "16-bit field packing reserved bits and the 13-bit program PID."
)]
#[wire_transient(
    section_syntax_indicator,
    domain = Fixed,
    doc = "1-bit flag fixed to 1 for PAT sections."
)]
#[wire_transient(zero_bit, domain = Fixed, doc = "1-bit field fixed to 0 in PAT sections.")]
#[wire_transient(reserved_1, domain = Reserved, doc = "Two reserved bits in the section length word.")]
#[wire_transient(reserved_2, domain = Reserved, doc = "Two reserved bits in the version byte.")]
#[wire_transient(
    section_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Byte count following section_length through the end of crc32."
)]
pub struct PatSection {
    /// 8-bit table identifier equal to 0x00 for a Program Association Table.
    #[wire(domain = Fixed, hex)]
    pub table_id: u8,
    /// Identifier distinguishing this transport stream from others within a network.
    #[wire(domain = Identifier)]
    pub transport_stream_id: u16,
    /// 5-bit version number incremented modulo 32 whenever the table contents change.
    #[wire(domain = Numeric)]
    pub version_number: u8,
    /// Indicates whether this PAT is currently applicable (1) or next applicable (0).
    #[wire(domain = Flag)]
    pub current_next_indicator: bool,
    /// Index of this section within a multi-section PAT.
    #[wire(domain = Numeric)]
    pub section_number: u8,
    /// Index of the final section in the PAT.
    #[wire(domain = Numeric)]
    pub last_section_number: u8,
    /// Program-to-PID mapping entries contained in this section.
    #[wire(domain = Structure)]
    pub programs: Vec<PatProgram>,
    /// MPEG-2 32-bit CRC protecting the entire section.
    #[wire(domain = Bytes, hex)]
    pub crc32: u32,
}

impl PatSection {
    pub fn new(
        transport_stream_id: u16,
        version_number: u8,
        programs: Vec<PatProgram>,
    ) -> MpegTsFormatResult<Self> {
        let mut section = Self {
            table_id: table_id::PAT,
            transport_stream_id,
            version_number: version_number & 0x1F,
            current_next_indicator: true,
            section_number: 0,
            last_section_number: 0,
            programs,
            crc32: 0,
        };
        section.crc32 = section.compute_crc32()?;
        Ok(section)
    }

    pub fn compute_crc32(&self) -> MpegTsFormatResult<u32> {
        let section_length = PSI_HEADER_AFTER_LEN + self.programs.len() * 4 + CRC_LEN;
        if section_length > usize::from(MAX_PAT_PMT_SECTION_LEN) {
            return Err(MpegTsFormatError::SectionLengthOutOfBounds {
                declared: section_length.min(usize::from(u16::MAX)) as u16,
                max: MAX_PAT_PMT_SECTION_LEN,
            });
        }
        let mut buf = BytesMut::with_capacity(8 + self.programs.len() * 4);
        let mut w = ByteWriter::new(&mut buf);
        w.write_u8(self.table_id);
        w.write_u16_be(0xB000 | (section_length as u16));
        w.write_u16_be(self.transport_stream_id);
        w.write_u8(
            0xC0 | ((self.version_number & 0x1F) << 1) | u8::from(self.current_next_indicator),
        );
        w.write_u8(self.section_number);
        w.write_u8(self.last_section_number);
        for prog in &self.programs {
            w.write_u16_be(prog.program_number);
            w.write_u16_be(0xE000 | prog.pid.get());
        }
        Ok(crc32_mpeg2(&buf))
    }
}

#[allow(clippy::too_many_arguments)]
fn read_psi_header<C: ByteCursor>(
    c: &mut C,
    expected_table_id: u8,
    table_id_field: wire_codec::FieldSpec,
    section_flags_scope: impl wire_codec::ScopeTarget,
    ssi_field: wire_codec::FieldSpec,
    zero_field: wire_codec::FieldSpec,
    reserved_field: wire_codec::FieldSpec,
    section_len_field: wire_codec::FieldSpec,
) -> MpegTsFormatResult<(u8, u16)> {
    let tid = c.try_map_u8(table_id_field, |actual| {
        if actual == expected_table_id {
            Ok(actual)
        } else {
            Err(MpegTsFormatError::InvalidTableId {
                expected: expected_table_id,
                actual,
            })
        }
    })?;
    let section_length = c.msb_fields::<2, _, _, _, _>(section_flags_scope, |b| {
        let ssi = b.try_map_bit(ssi_field, |flag| {
            if flag {
                Ok(flag)
            } else {
                Err(MpegTsFormatError::InvalidSectionSyntaxIndicator { table_id: tid })
            }
        })?;
        let _ = ssi;
        let _zero = b.bit(zero_field)?;
        let _reserved = b.u8_bits(reserved_field, 2)?;
        let declared = b.try_map_bits(section_len_field, 12, |raw| {
            let declared = raw as u16;
            if declared > MAX_PAT_PMT_SECTION_LEN {
                Err(MpegTsFormatError::SectionLengthOutOfBounds {
                    declared,
                    max: MAX_PAT_PMT_SECTION_LEN,
                })
            } else if usize::from(declared) < PSI_HEADER_AFTER_LEN + CRC_LEN {
                Err(MpegTsFormatError::SectionTooShort {
                    actual: usize::from(declared),
                })
            } else {
                Ok(declared)
            }
        })?;
        Ok::<_, MpegTsFormatError>(declared)
    })?;
    Ok((tid, section_length))
}

impl WireInspect for PatSection {
    type Error = MpegTsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let mut raw_header = [0u8; 3];
        let peeked_header = c.peek_up_to(&mut raw_header);
        let raw_without_crc = if peeked_header == 3 {
            let section_len =
                usize::from(u16::from_be_bytes([raw_header[1], raw_header[2]]) & 0x0FFF);
            let total_without_crc = 3 + section_len.saturating_sub(CRC_LEN);
            if section_len >= PSI_HEADER_AFTER_LEN + CRC_LEN && c.remaining() >= total_without_crc {
                let mut raw = vec![0u8; total_without_crc];
                let copied = c.peek_up_to(&mut raw);
                (copied == total_without_crc).then_some(raw)
            } else {
                None
            }
        } else {
            None
        };
        let (table_id, section_length) = read_psi_header(
            c,
            table_id::PAT,
            f.table_id,
            f.section_flags,
            f.section_syntax_indicator,
            f.zero_bit,
            f.reserved_1,
            f.section_length,
        )?;
        let body_len = usize::from(section_length) - CRC_LEN;
        let (
            transport_stream_id,
            version_number,
            current_next_indicator,
            section_number,
            last_section_number,
            programs,
        ) = c.sub_bytes(f.body, body_len, |sub| -> MpegTsFormatResult<_> {
            let ts_id = sub.u16_be(f.transport_stream_id)?;
            let (version, current_next) =
                sub.msb_fields::<1, _, _, _, _>(f.version_flags, |b| {
                    let _res = b.u8_bits(f.reserved_2, 2)?;
                    let ver = b.u8_bits(f.version_number, 5)?;
                    let cur = b.bit(f.current_next_indicator)?;
                    Ok::<_, WireCodecError>((ver, cur))
                })?;
            let sec_num = sub.u8(f.section_number)?;
            let last_sec_num = sub.u8(f.last_section_number)?;
            let rem = sub.remaining();
            if rem % 4 != 0 {
                return Err(MpegTsFormatError::SectionTrailingBytes { remaining: rem % 4 });
            }
            let count = rem / 4;
            let mut programs = Vec::with_capacity(count);
            for idx in 0..count {
                let prog = sub.scope_indexed(
                    f.program,
                    idx as u32,
                    |p| -> MpegTsFormatResult<PatProgram> {
                        let program_number = p.u16_be(PatProgram::F.program_number)?;
                        let pid = p.msb_fields::<2, _, _, _, _>(f.program_bits, |b| {
                            let _res = b.u8_bits(PatProgram::F.reserved, 3)?;
                            Ok::<_, WireCodecError>(Pid::from_masked(
                                b.u16_bits(PatProgram::F.pid, 13)?,
                            ))
                        })?;
                        Ok(PatProgram {
                            program_number,
                            pid,
                        })
                    },
                )?;
                programs.push(prog);
            }
            Ok((
                ts_id,
                version,
                current_next,
                sec_num,
                last_sec_num,
                programs,
            ))
        })?;
        let mut pat = Self {
            table_id,
            transport_stream_id,
            version_number,
            current_next_indicator,
            section_number,
            last_section_number,
            programs,
            crc32: 0,
        };
        let calculated = match raw_without_crc {
            Some(ref raw) => crc32_mpeg2(raw),
            None => pat.compute_crc32()?,
        };
        pat.crc32 = c.try_map_u32_be(f.crc32, |expected| {
            if expected == calculated {
                Ok(expected)
            } else {
                Err(MpegTsFormatError::CrcMismatch {
                    expected,
                    calculated,
                })
            }
        })?;
        Ok(pat)
    }
}

impl WireDecode for PatSection {
    type Error = MpegTsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for PatSection {
    type Error = MpegTsFormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let body_len = PSI_HEADER_AFTER_LEN + self.programs.len() * 4 + CRC_LEN;
        if body_len > usize::from(MAX_PAT_PMT_SECTION_LEN) {
            return Err(MpegTsFormatError::SectionLengthOutOfBounds {
                declared: body_len.min(usize::from(u16::MAX)) as u16,
                max: MAX_PAT_PMT_SECTION_LEN,
            });
        }
        let crc = self.compute_crc32()?;
        w.transaction(|w| -> MpegTsFormatResult<()> {
            w.write_u8(self.table_id);
            w.write_u16_be(0xB000 | (body_len as u16));
            w.write_u16_be(self.transport_stream_id);
            w.write_u8(
                0xC0 | ((self.version_number & 0x1F) << 1) | u8::from(self.current_next_indicator),
            );
            w.write_u8(self.section_number);
            w.write_u8(self.last_section_number);
            for prog in &self.programs {
                w.write_u16_be(prog.program_number);
                w.write_u16_be(0xE000 | prog.pid.get());
            }
            w.write_u32_be(crc);
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        3 + PSI_HEADER_AFTER_LEN + self.programs.len() * 4 + CRC_LEN
    }
}

/// Elementary stream descriptor entry in a PMT section.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "pmt_stream",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.4.8"
)]
#[wire_scope(
    pid_bits,
    doc = "16-bit field packing reserved bits and the 13-bit elementary_PID."
)]
#[wire_scope(
    es_info_bits,
    doc = "16-bit field packing reserved bits and ES_info_length."
)]
#[wire_scope(
    descriptor,
    doc = "One elementary stream descriptor inside the ES descriptor loop."
)]
#[wire_transient(reserved_1, domain = Reserved, doc = "Three reserved bits preceding elementary_PID.")]
#[wire_transient(reserved_2, domain = Reserved, doc = "Four reserved bits preceding ES_info_length.")]
#[wire_transient(
    es_info_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Total length in bytes of the descriptors attached to this elementary stream."
)]
pub struct PmtStream {
    /// Elementary stream type on elementary_pid. Private assignments apply only in the named profile.
    #[wire(hex, values = PmtStreamType, spec = media_standards::H222_0_V9, table = "Table 2-34")]
    pub stream_type: u8,
    /// 13-bit PID of transport stream packets carrying this elementary stream.
    #[wire(domain = Identifier, hex)]
    pub elementary_pid: Pid,
    /// Descriptors specifying coding or carriage metadata for this elementary stream.
    #[wire(domain = Structure)]
    pub descriptors: Vec<TsDescriptor>,
}

impl PmtStream {
    /// The PMT alone does not establish whether a 0x33 entry is a whole stream.
    pub const fn vvc_stream_type(&self) -> Option<VvcStreamType> {
        VvcStreamType::from_stream_type(self.stream_type)
    }

    /// Keep each declared dependency in wire order, even if the referenced layer is absent.
    pub fn hierarchies(&self) -> impl Iterator<Item = &HierarchyDescriptor> {
        self.descriptors
            .iter()
            .filter_map(|descriptor| match descriptor {
                TsDescriptor::Hierarchy(hierarchy) => Some(hierarchy),
                _ => None,
            })
    }

    pub fn encoded_len(&self) -> MpegTsFormatResult<usize> {
        Ok(5 + self.descriptor_bytes()?)
    }

    fn descriptor_bytes(&self) -> MpegTsFormatResult<usize> {
        let mut desc_len = 0usize;
        for desc in &self.descriptors {
            desc_len += desc.encoded_len_at(DescriptorLocation::Elementary(self.stream_type))?;
        }
        if desc_len > 0x0FFF {
            return Err(MpegTsFormatError::EsInfoLengthOutOfBounds {
                declared: desc_len.min(usize::from(u16::MAX)) as u16,
                available: 0x0FFF,
            });
        }
        Ok(desc_len)
    }

    pub fn is_ac3(&self) -> bool {
        self.stream_type == stream_type::AC3_ATSC
            || (self.stream_type == stream_type::PES_PRIVATE_DATA
                && self.descriptors.iter().any(|d| {
                    d.descriptor_tag() == descriptor_tag::AC3_DVB
                        || d.descriptor_tag() == descriptor_tag::AC3_ATSC
                        || d.registration_format_identifier() == Some(*b"AC-3")
                }))
    }

    pub fn opus_channel_config_code(&self) -> Option<u8> {
        if self.stream_type != stream_type::PES_PRIVATE_DATA {
            return None;
        }
        let has_opus_reg = self
            .descriptors
            .iter()
            .any(|d| d.registration_format_identifier() == Some(*b"Opus"));
        let ext_code = self
            .descriptors
            .iter()
            .find_map(TsDescriptor::opus_channel_config_code);
        if has_opus_reg {
            Some(ext_code.unwrap_or(2))
        } else {
            ext_code
        }
    }
}

/// Program Map Table section (`table_id = 0x02`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "mpegts_pmt",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.4.8"
)]
#[wire_scope(
    section_flags,
    doc = "16-bit field packing syntax indicator, zero bit, reserved bits, and section_length."
)]
#[wire_scope(
    version_flags,
    doc = "Byte packing reserved bits, version_number, and current_next_indicator."
)]
#[wire_scope(
    pcr_bits,
    doc = "16-bit field packing reserved bits and the 13-bit PCR_PID."
)]
#[wire_scope(
    program_info_bits,
    doc = "16-bit field packing reserved bits and program_info_length."
)]
#[wire_scope(
    descriptor,
    doc = "One program-level descriptor inside the program descriptor loop."
)]
#[wire_scope(stream, doc = "One elementary stream entry in the PMT stream loop.")]
#[wire_scope(
    body,
    doc = "Section bytes covered by section_length excluding the trailing 4-byte CRC."
)]
#[wire_transient(
    section_syntax_indicator,
    domain = Fixed,
    doc = "1-bit flag fixed to 1 for PMT sections."
)]
#[wire_transient(zero_bit, domain = Fixed, doc = "1-bit field fixed to 0 in PMT sections.")]
#[wire_transient(reserved_1, domain = Reserved, doc = "Two reserved bits in the section length word.")]
#[wire_transient(reserved_2, domain = Reserved, doc = "Two reserved bits in the version byte.")]
#[wire_transient(reserved_3, domain = Reserved, doc = "Three reserved bits preceding PCR_PID.")]
#[wire_transient(reserved_4, domain = Reserved, doc = "Four reserved bits preceding program_info_length.")]
#[wire_transient(
    section_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Byte count following section_length through the end of crc32."
)]
#[wire_transient(
    program_info_length,
    domain = Numeric,
    unit = "bytes",
    doc = "Total length in bytes of the program-level descriptor loop."
)]
pub struct PmtSection {
    /// 8-bit table identifier equal to 0x02 for a Program Map Table.
    #[wire(domain = Fixed, hex)]
    pub table_id: u8,
    /// Program number to which this program map table applies.
    #[wire(domain = Identifier)]
    pub program_number: u16,
    /// 5-bit version number incremented modulo 32 whenever the table contents change.
    #[wire(domain = Numeric)]
    pub version_number: u8,
    /// Indicates whether this PMT is currently applicable (1) or next applicable (0).
    #[wire(domain = Flag)]
    pub current_next_indicator: bool,
    /// Section index, fixed to 0 for PMT sections.
    #[wire(domain = Fixed)]
    pub section_number: u8,
    /// Last section index, fixed to 0 for PMT sections.
    #[wire(domain = Fixed)]
    pub last_section_number: u8,
    /// 13-bit PID carrying PCR fields valid for this program, or 0x1FFF if none.
    #[wire(domain = Identifier, hex)]
    pub pcr_pid: Pid,
    /// Program-level descriptors preceding the elementary stream loop.
    #[wire(domain = Structure)]
    pub program_descriptors: Vec<TsDescriptor>,
    /// Elementary streams belonging to this program.
    #[wire(domain = Structure)]
    pub streams: Vec<PmtStream>,
    /// MPEG-2 32-bit CRC protecting the entire section.
    #[wire(domain = Bytes, hex)]
    pub crc32: u32,
}

impl PmtSection {
    pub fn new(
        program_number: u16,
        version_number: u8,
        pcr_pid: Pid,
        program_descriptors: Vec<TsDescriptor>,
        streams: Vec<PmtStream>,
    ) -> MpegTsFormatResult<Self> {
        let mut pmt = Self {
            table_id: table_id::PMT,
            program_number,
            version_number: version_number & 0x1F,
            current_next_indicator: true,
            section_number: 0,
            last_section_number: 0,
            pcr_pid,
            program_descriptors,
            streams,
            crc32: 0,
        };
        pmt.crc32 = pmt.compute_crc32()?;
        Ok(pmt)
    }

    pub fn compute_crc32(&self) -> MpegTsFormatResult<u32> {
        let mut buf = BytesMut::new();
        self.write_without_crc(&mut ByteWriter::new(&mut buf))?;
        Ok(crc32_mpeg2(&buf))
    }

    fn section_lengths(&self) -> MpegTsFormatResult<(usize, usize)> {
        let mut prog_desc_len = 0usize;
        for d in &self.program_descriptors {
            prog_desc_len += d.encoded_len_at(DescriptorLocation::Program)?;
        }
        if prog_desc_len > 0x0FFF {
            return Err(MpegTsFormatError::ProgramInfoLengthOutOfBounds {
                declared: prog_desc_len.min(usize::from(u16::MAX)) as u16,
                available: 0x0FFF,
            });
        }
        let mut streams_len = 0usize;
        let mut layers = HierarchyIndices::default();
        for s in &self.streams {
            streams_len += s.encoded_len()?;
            for h in s.hierarchies() {
                layers.claim(h.hierarchy_layer_index)?;
            }
        }
        let section_length = PSI_HEADER_AFTER_LEN + 4 + prog_desc_len + streams_len + CRC_LEN;
        if section_length > usize::from(MAX_PAT_PMT_SECTION_LEN) {
            return Err(MpegTsFormatError::SectionLengthOutOfBounds {
                declared: section_length.min(usize::from(u16::MAX)) as u16,
                max: MAX_PAT_PMT_SECTION_LEN,
            });
        }
        Ok((section_length, prog_desc_len))
    }

    fn write_without_crc(&self, w: &mut ByteWriter<'_>) -> MpegTsFormatResult<()> {
        let (section_length, prog_desc_len) = self.section_lengths()?;
        w.write_u8(self.table_id);
        w.write_u16_be(0xB000 | (section_length as u16));
        w.write_u16_be(self.program_number);
        w.write_u8(
            0xC0 | ((self.version_number & 0x1F) << 1) | u8::from(self.current_next_indicator),
        );
        w.write_u8(self.section_number);
        w.write_u8(self.last_section_number);
        w.write_u16_be(0xE000 | self.pcr_pid.get());
        w.write_u16_be(0xF000 | (prog_desc_len as u16));
        for d in &self.program_descriptors {
            d.encode(w)?;
        }
        for s in &self.streams {
            let es_len = s.descriptor_bytes()?;
            w.write_u8(s.stream_type);
            w.write_u16_be(0xE000 | s.elementary_pid.get());
            w.write_u16_be(0xF000 | (es_len as u16));
            for d in &s.descriptors {
                d.encode(w)?;
            }
        }
        Ok(())
    }
}

impl WireInspect for PmtSection {
    type Error = MpegTsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read_section(c, None)
    }
}

impl PmtSection {
    fn read_section<C: ByteCursor>(
        c: &mut C,
        mut origins: Option<&mut vvc_program::ProgramOrigins>,
    ) -> MpegTsFormatResult<Self> {
        let f = Self::F;
        let mut raw_header = [0u8; 3];
        let peeked_header = c.peek_up_to(&mut raw_header);
        let raw_without_crc = if peeked_header == 3 {
            let section_len =
                usize::from(u16::from_be_bytes([raw_header[1], raw_header[2]]) & 0x0FFF);
            let total_without_crc = 3 + section_len.saturating_sub(CRC_LEN);
            if section_len >= PSI_HEADER_AFTER_LEN + 4 + CRC_LEN
                && section_len <= usize::from(MAX_PAT_PMT_SECTION_LEN)
                && c.remaining() >= total_without_crc
            {
                let mut raw = vec![0u8; total_without_crc];
                let copied = c.peek_up_to(&mut raw);
                (copied == total_without_crc).then_some(raw)
            } else {
                None
            }
        } else {
            None
        };
        let (table_id, section_length) = read_psi_header(
            c,
            table_id::PMT,
            f.table_id,
            f.section_flags,
            f.section_syntax_indicator,
            f.zero_bit,
            f.reserved_1,
            f.section_length,
        )?;
        let body_len = usize::from(section_length) - CRC_LEN;
        if body_len < PSI_HEADER_AFTER_LEN + 4 {
            return Err(MpegTsFormatError::SectionTooShort {
                actual: usize::from(section_length),
            });
        }
        let (
            program_number,
            version_number,
            current_next_indicator,
            section_number,
            last_section_number,
            pcr_pid,
            program_descriptors,
            streams,
        ) = c.sub_bytes(f.body, body_len, |sub| -> MpegTsFormatResult<_> {
            let program_number = sub.u16_be(f.program_number)?;
            let (version, current_next) =
                sub.msb_fields::<1, _, _, _, _>(f.version_flags, |b| {
                    let _res = b.u8_bits(f.reserved_2, 2)?;
                    let ver = b.u8_bits(f.version_number, 5)?;
                    let cur = b.bit(f.current_next_indicator)?;
                    Ok::<_, WireCodecError>((ver, cur))
                })?;
            let section_number = sub.u8(f.section_number)?;
            let last_section_number = sub.u8(f.last_section_number)?;
            let pcr_pid = sub.msb_fields::<2, _, _, _, _>(f.pcr_bits, |b| {
                let _res = b.u8_bits(f.reserved_3, 3)?;
                Ok::<_, WireCodecError>(Pid::from_masked(b.u16_bits(f.pcr_pid, 13)?))
            })?;
            let max_prog_info = sub.remaining().saturating_sub(2);
            let prog_info_len = sub.msb_fields::<2, _, _, _, _>(f.program_info_bits, |b| {
                let _res = b.u8_bits(f.reserved_4, 4)?;
                let declared = b.try_map_bits(f.program_info_length, 12, |raw| {
                    let declared = raw as u16;
                    if usize::from(declared) > max_prog_info {
                        Err(MpegTsFormatError::ProgramInfoLengthOutOfBounds {
                            declared,
                            available: max_prog_info,
                        })
                    } else {
                        Ok(declared)
                    }
                })?;
                Ok::<_, MpegTsFormatError>(usize::from(declared))
            })?;
            let program_descriptors = if prog_info_len > 0 {
                sub.sub_bytes(
                    f.program_descriptors,
                    prog_info_len,
                    |desc_sub| -> MpegTsFormatResult<Vec<TsDescriptor>> {
                        let mut descs = Vec::new();
                        let mut idx = 0u32;
                        while desc_sub.has_remaining() {
                            let d = desc_sub.scope_indexed(f.descriptor, idx, |d| {
                                TsDescriptor::decode_at(
                                    d,
                                    DescriptorLocation::Program,
                                    &mut HierarchyIndices::default(),
                                )
                            })?;
                            descs.push(d);
                            idx += 1;
                        }
                        Ok(descs)
                    },
                )?
            } else {
                Vec::new()
            };
            let mut streams = Vec::new();
            let mut stream_idx = 0u32;
            let mut layers = HierarchyIndices::default();
            while sub.has_remaining() {
                if sub.remaining() < 5 {
                    return Err(MpegTsFormatError::SectionTrailingBytes {
                        remaining: sub.remaining(),
                    });
                }
                let stream = sub.scope_indexed(
                    f.stream,
                    stream_idx,
                    |st| -> MpegTsFormatResult<PmtStream> {
                        let sf = PmtStream::F;
                        if let Some(origins) = origins.as_deref_mut() {
                            origins.stream(st.current_byte_offset());
                        }
                        let stream_type = st.u8(sf.stream_type)?;
                        let elementary_pid = st.msb_fields::<2, _, _, _, _>(sf.pid_bits, |b| {
                            let _res = b.u8_bits(sf.reserved_1, 3)?;
                            Ok::<_, WireCodecError>(Pid::from_masked(
                                b.u16_bits(sf.elementary_pid, 13)?,
                            ))
                        })?;
                        let avail_es_info = st.remaining().saturating_sub(2);
                        let es_info_len = st.msb_fields::<2, _, _, _, _>(sf.es_info_bits, |b| {
                            let _res = b.u8_bits(sf.reserved_2, 4)?;
                            let declared = b.try_map_bits(sf.es_info_length, 12, |raw| {
                                let declared = raw as u16;
                                if usize::from(declared) > avail_es_info {
                                    Err(MpegTsFormatError::EsInfoLengthOutOfBounds {
                                        declared,
                                        available: avail_es_info,
                                    })
                                } else {
                                    Ok(declared)
                                }
                            })?;
                            Ok::<_, MpegTsFormatError>(usize::from(declared))
                        })?;
                        let descriptors = if es_info_len > 0 {
                            st.sub_bytes(
                                sf.descriptors,
                                es_info_len,
                                |desc_sub| -> MpegTsFormatResult<Vec<TsDescriptor>> {
                                    let mut descs = Vec::new();
                                    let mut didx = 0u32;
                                    while desc_sub.has_remaining() {
                                        descs.push(desc_sub.scope_indexed(
                                            sf.descriptor,
                                            didx,
                                            |d| {
                                                let start = d.current_byte_offset();
                                                let value = TsDescriptor::decode_at(
                                                    d,
                                                    DescriptorLocation::Elementary(stream_type),
                                                    &mut layers,
                                                )?;
                                                if let Some(origins) = origins.as_deref_mut() {
                                                    origins
                                                        .descriptor(start, d.current_byte_offset());
                                                }
                                                Ok::<_, MpegTsFormatError>(value)
                                            },
                                        )?);
                                        didx += 1;
                                    }
                                    Ok(descs)
                                },
                            )?
                        } else {
                            Vec::new()
                        };
                        Ok(PmtStream {
                            stream_type,
                            elementary_pid,
                            descriptors,
                        })
                    },
                )?;
                streams.push(stream);
                stream_idx += 1;
            }
            Ok((
                program_number,
                version,
                current_next,
                section_number,
                last_section_number,
                pcr_pid,
                program_descriptors,
                streams,
            ))
        })?;
        let mut pmt = Self {
            table_id,
            program_number,
            version_number,
            current_next_indicator,
            section_number,
            last_section_number,
            pcr_pid,
            program_descriptors,
            streams,
            crc32: 0,
        };
        let calculated = match raw_without_crc {
            Some(ref raw) => crc32_mpeg2(raw),
            None => pmt.compute_crc32()?,
        };
        pmt.crc32 = c.try_map_u32_be(f.crc32, |expected| {
            if expected == calculated {
                Ok(expected)
            } else {
                Err(MpegTsFormatError::CrcMismatch {
                    expected,
                    calculated,
                })
            }
        })?;
        Ok(pmt)
    }
}

impl WireDecode for PmtSection {
    type Error = MpegTsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for PmtSection {
    type Error = MpegTsFormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let mut tmp = BytesMut::new();
        self.write_without_crc(&mut ByteWriter::new(&mut tmp))?;
        let crc = crc32_mpeg2(&tmp);
        w.transaction(|w| -> MpegTsFormatResult<()> {
            w.write_slice(&tmp);
            w.write_u32_be(crc);
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        3 + PSI_HEADER_AFTER_LEN + 4 + CRC_LEN + self.streams.len() * 5
    }
}

/// Inspect the 1-byte `pointer_field` and optional filler prefix at `PUSI == 1` of a PSI packet.
#[track_caller]
pub fn strip_psi_pointer(payload: &[u8]) -> MpegTsFormatResult<(&[u8], &[u8])> {
    let Some((&pointer, rest)) = payload.split_first() else {
        return Err(MpegTsFormatError::Wire(WireCodecError::UnexpectedEof {
            needed: 1,
            remaining: 0,
            unit: "bytes",
            origin: yams_diagnostics::SourceLocation::caller(),
        }));
    };
    let pointer_usize = usize::from(pointer);
    if pointer_usize > rest.len() {
        return Err(MpegTsFormatError::PointerFieldOutOfBounds {
            pointer,
            available: rest.len(),
        });
    }
    Ok(rest.split_at(pointer_usize))
}

/// Peek `section_length` from the start of a PSI section (returns `3 + section_length`).
pub fn psi_section_total_len(bytes: &[u8]) -> MpegTsFormatResult<Option<usize>> {
    if bytes.len() < 3 {
        return Ok(None);
    }
    let section_length = u16::from_be_bytes([bytes[1], bytes[2]]) & 0x0FFF;
    if section_length > MAX_PSI_SECTION_LEN {
        return Err(MpegTsFormatError::SectionLengthOutOfBounds {
            declared: section_length,
            max: MAX_PSI_SECTION_LEN,
        });
    }
    Ok(Some(3 + usize::from(section_length)))
}

/// Verify the raw MPEG-2 CRC-32 directly over `section[..section.len()]` (residue must equal 0).
/// Useful for real-world streams whose reserved bits may differ from canonical `1`s.
pub fn verify_psi_crc_raw(section: &[u8]) -> MpegTsFormatResult<()> {
    if section.len() < 3 + CRC_LEN {
        return Err(MpegTsFormatError::SectionTooShort {
            actual: section.len(),
        });
    }
    let split = section.len() - CRC_LEN;
    let calculated = crc32_mpeg2(&section[..split]);
    let expected = u32::from_be_bytes(section[split..].try_into().expect("4 bytes"));
    if expected != calculated {
        return Err(MpegTsFormatError::CrcMismatch {
            expected,
            calculated,
        });
    }
    Ok(())
}
