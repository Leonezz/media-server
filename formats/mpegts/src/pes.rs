//! ISO/IEC 13818-1 PES headers, 33-bit PTS/DTS timestamps, and SMPTE RDD 47 Opus control headers.

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::errors::{MpegTsFormatError, MpegTsFormatResult};

pub const PES_START_CODE_PREFIX: [u8; 3] = [0x00, 0x00, 0x01];
pub const TIMESTAMP_33_MAX: u64 = (1u64 << 33) - 1;
pub const OPUS_CONTROL_SYNCWORD: u16 = 0x3FF;
const MAX_OPUS_AU_SIZE_BYTES: usize = 64 * 1024;

pub mod stream_id {
    pub const PROGRAM_STREAM_MAP: u8 = 0xBC;
    pub const PRIVATE_STREAM_1: u8 = 0xBD;
    pub const PADDING_STREAM: u8 = 0xBE;
    pub const PRIVATE_STREAM_2: u8 = 0xBF;
    pub const AUDIO_MIN: u8 = 0xC0;
    pub const AUDIO_MAX: u8 = 0xDF;
    pub const VIDEO_MIN: u8 = 0xE0;
    pub const VIDEO_MAX: u8 = 0xEF;
    pub const ECM_STREAM: u8 = 0xF0;
    pub const EMM_STREAM: u8 = 0xF1;
    pub const DSMCC_STREAM: u8 = 0xF2;
    pub const H222_TYPE_E: u8 = 0xF8;
    pub const PROGRAM_STREAM_DIRECTORY: u8 = 0xFF;
}

#[inline]
pub const fn stream_id_is_video(stream_id: u8) -> bool {
    stream_id >= stream_id::VIDEO_MIN && stream_id <= stream_id::VIDEO_MAX
}

/// ISO/IEC 13818-1 Table 2-21: whether `stream_id` carries the optional PES header fields.
#[inline]
pub const fn stream_id_has_optional_pes_header(stream_id: u8) -> bool {
    !matches!(
        stream_id,
        stream_id::PROGRAM_STREAM_MAP
            | stream_id::PADDING_STREAM
            | stream_id::PRIVATE_STREAM_2
            | stream_id::ECM_STREAM
            | stream_id::EMM_STREAM
            | stream_id::PROGRAM_STREAM_DIRECTORY
            | stream_id::DSMCC_STREAM
            | stream_id::H222_TYPE_E
    )
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
pub enum PtsDtsFlags {
    #[default]
    None = 0b00,
    PtsOnly = 0b10,
    PtsAndDts = 0b11,
}

impl PtsDtsFlags {
    pub fn try_from_bits(bits: u8) -> MpegTsFormatResult<Self> {
        match bits {
            0b00 => Ok(Self::None),
            0b10 => Ok(Self::PtsOnly),
            0b11 => Ok(Self::PtsAndDts),
            _ => Err(MpegTsFormatError::ForbiddenPtsDtsFlags),
        }
    }
}

/// 33-bit 90 kHz presentation or decode timestamp.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, WireSchema)]
#[wire(
    name = "timestamp_33",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.3.6",
    semantics = "2.4.3.7"
)]
#[wire_transient(
    guard,
    doc = "4-bit prefix distinguishing PTS-only (0010), PTS-with-DTS (0011), and DTS (0001)."
)]
#[wire_transient(marker_1, doc = "Single marker bit fixed to 1 after bits 32..30.")]
#[wire_transient(marker_2, doc = "Single marker bit fixed to 1 after bits 29..15.")]
#[wire_transient(marker_3, doc = "Single marker bit fixed to 1 after bits 14..0.")]
#[wire_transient(
    ts_32_30,
    doc = "Most significant 3 bits (32..30) of the 33-bit timestamp."
)]
#[wire_transient(ts_29_15, doc = "Middle 15 bits (29..15) of the 33-bit timestamp.")]
#[wire_transient(
    ts_14_0,
    doc = "Least significant 15 bits (14..0) of the 33-bit timestamp."
)]
pub struct Timestamp33(u64);

impl Timestamp33 {
    pub const LEN: usize = 5;

    #[inline]
    pub const fn new_masked(value: u64) -> Self {
        Self(value & TIMESTAMP_33_MAX)
    }

    #[inline]
    pub const fn get(self) -> u64 {
        self.0
    }

    fn decode_field<C: ByteCursor>(
        c: &mut C,
        field: wire_codec::FieldSpec,
        expected_guard: u8,
    ) -> MpegTsFormatResult<Self> {
        let f = Self::F;
        c.msb_fields::<5, _, _, _, _>(field, |b| {
            let _guard = b.try_map_bits(f.guard, 4, |raw| {
                if raw as u8 == expected_guard {
                    Ok(raw as u8)
                } else {
                    Err(MpegTsFormatError::PesMarkerBits)
                }
            })?;
            let hi = b.bits(f.ts_32_30, 3)?;
            let _m1 = b.try_map_bit(f.marker_1, |bit| {
                if bit {
                    Ok(bit)
                } else {
                    Err(MpegTsFormatError::PesMarkerBits)
                }
            })?;
            let mid = b.bits(f.ts_29_15, 15)?;
            let _m2 = b.try_map_bit(f.marker_2, |bit| {
                if bit {
                    Ok(bit)
                } else {
                    Err(MpegTsFormatError::PesMarkerBits)
                }
            })?;
            let lo = b.bits(f.ts_14_0, 15)?;
            let _m3 = b.try_map_bit(f.marker_3, |bit| {
                if bit {
                    Ok(bit)
                } else {
                    Err(MpegTsFormatError::PesMarkerBits)
                }
            })?;
            Ok(Self((hi << 30) | (mid << 15) | lo))
        })
    }

    fn write_bytes(self, w: &mut ByteWriter<'_>, guard: u8) {
        let v = self.0 & TIMESTAMP_33_MAX;
        w.write_u8(((guard & 0x0F) << 4) | (((v >> 30) as u8) << 1) | 0x01);
        w.write_u16_be((((v >> 15) & 0x7FFF) as u16) << 1 | 0x0001);
        w.write_u16_be(((v & 0x7FFF) as u16) << 1 | 0x0001);
    }
}

/// Decoded PES packet header (prefix + optional PES flags + PTS/DTS/extensions).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "mpegts_pes_header",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.3.6",
    semantics = "2.4.3.7"
)]
#[wire_scope(flags_byte_1, doc = "First byte of optional PES header control flags.")]
#[wire_scope(
    flags_byte_2,
    doc = "Second byte of optional PES header presence flags."
)]
#[wire_scope(
    optional_fields,
    doc = "Variable-length optional PES header fields and stuffing bytes."
)]
#[wire_transient(
    marker_bits,
    doc = "Two fixed marker bits set to 10 at the start of optional PES flags."
)]
#[wire_transient(
    pes_header_data_length,
    unit = "bytes",
    doc = "Length in bytes of optional fields and stuffing following this field."
)]
#[wire_transient(
    extra_optional_bytes,
    unit = "bytes",
    doc = "Optional ESCR, ES rate, trick mode, copy info, CRC, and extension fields."
)]
#[wire_transient(
    stuffing_bytes,
    unit = "bytes",
    doc = "Trailing 0xFF stuffing bytes inside the optional PES header."
)]
pub struct PesHeader {
    /// Fixed 24-bit start code prefix 0x000001 beginning every PES packet.
    #[wire(hex)]
    pub packet_start_code_prefix: [u8; 3],
    /// 8-bit identifier specifying the type and number of the elementary stream.
    #[wire(hex)]
    pub stream_id: u8,
    /// Number of bytes following this field in the PES packet, or 0 for unbounded video PES.
    #[wire(unit = "bytes")]
    pub pes_packet_length: u16,
    /// 2-bit scrambling control mode for the PES packet payload.
    pub pes_scrambling_control: u8,
    /// Priority indicator for the payload data in this PES packet.
    pub pes_priority: bool,
    /// Indicates that the PES header is immediately followed by a defined sync/access-unit start.
    pub data_alignment_indicator: bool,
    /// Indicates whether the associated payload material is copyrighted.
    pub copyright: bool,
    /// Indicates whether the payload represents original content (1) or a copy (0).
    pub original_or_copy: bool,
    /// 2-bit flag indicating whether PTS only, PTS and DTS, or neither are present.
    pub pts_dts_flags: PtsDtsFlags,
    /// Signals presence of the 48-bit elementary stream clock reference field.
    pub escr_flag: bool,
    /// Signals presence of the 22-bit elementary stream rate field.
    pub es_rate_flag: bool,
    /// Signals presence of the 8-bit DSM trick mode field.
    pub dsm_trick_mode_flag: bool,
    /// Signals presence of the 8-bit additional copy info field.
    pub additional_copy_info_flag: bool,
    /// Signals presence of the 16-bit previous PES packet CRC field.
    pub pes_crc_flag: bool,
    /// Signals presence of the variable-length PES extension field.
    pub pes_extension_flag: bool,
    /// Optional 33-bit presentation timestamp sampled at 90 kHz.
    pub pts: Option<Timestamp33>,
    /// Optional 33-bit decoding timestamp sampled at 90 kHz.
    pub dts: Option<Timestamp33>,
    #[wire(skip)]
    pub optional_header_len: Option<u8>,
    /// Raw bytes for optional PES header fields following PTS/DTS.
    pub extra_optional_fields: Bytes,
}

impl PesHeader {
    pub fn with_timestamps(
        stream_id: u8,
        pes_payload_len: usize,
        pts: Option<Timestamp33>,
        dts: Option<Timestamp33>,
        data_alignment_indicator: bool,
    ) -> MpegTsFormatResult<Self> {
        let (pts_dts_flags, ts_len) = match (pts, dts) {
            (Some(_), Some(_)) => (PtsDtsFlags::PtsAndDts, 10u8),
            (Some(_), None) => (PtsDtsFlags::PtsOnly, 5u8),
            (None, _) => (PtsDtsFlags::None, 0u8),
        };
        let pes_packet_length = if !stream_id_has_optional_pes_header(stream_id) {
            match u16::try_from(pes_payload_len) {
                Ok(len) if len > 0 || stream_id_is_video(stream_id) => len,
                Ok(_) => return Err(MpegTsFormatError::UnboundedNonVideoPes { stream_id }),
                Err(_) => {
                    return Err(MpegTsFormatError::PayloadOverflow {
                        actual: pes_payload_len,
                        max: usize::from(u16::MAX),
                    });
                }
            }
        } else {
            let total = 3usize + usize::from(ts_len) + pes_payload_len;
            match u16::try_from(total) {
                Ok(len) => len,
                Err(_) if stream_id_is_video(stream_id) => 0,
                Err(_) => {
                    return Err(MpegTsFormatError::PayloadOverflow {
                        actual: total,
                        max: usize::from(u16::MAX),
                    });
                }
            }
        };
        Ok(Self {
            packet_start_code_prefix: PES_START_CODE_PREFIX,
            stream_id,
            pes_packet_length,
            pes_scrambling_control: 0,
            pes_priority: false,
            data_alignment_indicator,
            copyright: false,
            original_or_copy: false,
            pts_dts_flags,
            escr_flag: false,
            es_rate_flag: false,
            dsm_trick_mode_flag: false,
            additional_copy_info_flag: false,
            pes_crc_flag: false,
            pes_extension_flag: false,
            pts,
            dts: if pts.is_some() { dts } else { None },
            optional_header_len: stream_id_has_optional_pes_header(stream_id).then_some(ts_len),
            extra_optional_fields: Bytes::new(),
        })
    }

    pub fn encoded_len(&self) -> usize {
        if !stream_id_has_optional_pes_header(self.stream_id) {
            6
        } else {
            9 + self.header_data_len_usize()
        }
    }

    fn header_data_len_usize(&self) -> usize {
        let ts_len = match self.pts_dts_flags {
            PtsDtsFlags::None => 0usize,
            PtsDtsFlags::PtsOnly => 5,
            PtsDtsFlags::PtsAndDts => 10,
        };
        self.optional_header_len
            .map(usize::from)
            .unwrap_or(ts_len + self.extra_optional_fields.len())
    }

    /// Declared payload length after the PES header (`None` for unbounded video PES `len == 0`).
    pub fn payload_len(&self) -> Option<usize> {
        if self.pes_packet_length == 0 {
            return None;
        }
        if !stream_id_has_optional_pes_header(self.stream_id) {
            return Some(usize::from(self.pes_packet_length));
        }
        let header_extra = 3 + self.header_data_len_usize();
        usize::from(self.pes_packet_length).checked_sub(header_extra)
    }
}

impl WireInspect for PesHeader {
    type Error = MpegTsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let prefix = c.try_map_array::<3, _, _, _>(f.packet_start_code_prefix, |actual| {
            if actual == PES_START_CODE_PREFIX {
                Ok(actual)
            } else {
                Err(MpegTsFormatError::PesStartCode { actual })
            }
        })?;
        let stream_id = c.u8(f.stream_id)?;
        let pes_packet_length = c.try_map_u16_be(f.pes_packet_length, |declared| {
            if declared == 0 && !stream_id_is_video(stream_id) {
                Err(MpegTsFormatError::UnboundedNonVideoPes { stream_id })
            } else {
                Ok(declared)
            }
        })?;

        if !stream_id_has_optional_pes_header(stream_id) {
            return Ok(Self {
                packet_start_code_prefix: prefix,
                stream_id,
                pes_packet_length,
                pes_scrambling_control: 0,
                pes_priority: false,
                data_alignment_indicator: false,
                copyright: false,
                original_or_copy: false,
                pts_dts_flags: PtsDtsFlags::None,
                escr_flag: false,
                es_rate_flag: false,
                dsm_trick_mode_flag: false,
                additional_copy_info_flag: false,
                pes_crc_flag: false,
                pes_extension_flag: false,
                pts: None,
                dts: None,
                optional_header_len: None,
                extra_optional_fields: Bytes::new(),
            });
        }

        let (
            pes_scrambling_control,
            pes_priority,
            data_alignment_indicator,
            copyright,
            original_or_copy,
        ) = c.msb_fields::<1, _, _, _, _>(f.flags_byte_1, |b| {
            let _marker = b.try_map_bits(f.marker_bits, 2, |bits| {
                if bits == 0b10 {
                    Ok(bits)
                } else {
                    Err(MpegTsFormatError::PesMarkerBits)
                }
            })?;
            Ok::<_, MpegTsFormatError>((
                b.u8_bits(f.pes_scrambling_control, 2)?,
                b.bit(f.pes_priority)?,
                b.bit(f.data_alignment_indicator)?,
                b.bit(f.copyright)?,
                b.bit(f.original_or_copy)?,
            ))
        })?;

        let (
            pts_dts_flags,
            escr_flag,
            es_rate_flag,
            dsm_trick_mode_flag,
            additional_copy_info_flag,
            pes_crc_flag,
            pes_extension_flag,
        ) = c.msb_fields::<1, _, _, _, _>(f.flags_byte_2, |b| {
            let pts_dts = b.try_map_bits(f.pts_dts_flags, 2, |raw| {
                PtsDtsFlags::try_from_bits(raw as u8)
            })?;
            Ok::<_, MpegTsFormatError>((
                pts_dts,
                b.bit(f.escr_flag)?,
                b.bit(f.es_rate_flag)?,
                b.bit(f.dsm_trick_mode_flag)?,
                b.bit(f.additional_copy_info_flag)?,
                b.bit(f.pes_crc_flag)?,
                b.bit(f.pes_extension_flag)?,
            ))
        })?;

        let header_data_len = c.try_map_u8(f.pes_header_data_length, |declared| {
            if pes_packet_length != 0 && usize::from(pes_packet_length) < 3 + usize::from(declared)
            {
                Err(MpegTsFormatError::PesHeaderLengthOutOfBounds {
                    header_data_len: declared,
                    packet_len: pes_packet_length,
                })
            } else {
                Ok(declared)
            }
        })?;

        let required_extra = usize::from(escr_flag) * 6
            + usize::from(es_rate_flag) * 3
            + usize::from(dsm_trick_mode_flag)
            + usize::from(additional_copy_info_flag)
            + usize::from(pes_crc_flag) * 2
            + usize::from(pes_extension_flag);
        let required_ts = match pts_dts_flags {
            PtsDtsFlags::None => 0usize,
            PtsDtsFlags::PtsOnly => Timestamp33::LEN,
            PtsDtsFlags::PtsAndDts => Timestamp33::LEN * 2,
        };
        let min_required_header = required_ts + required_extra;

        let (pts, dts, extra_optional_fields) = if header_data_len > 0 {
            c.sub_bytes(
                f.optional_fields,
                usize::from(header_data_len),
                |sub| -> MpegTsFormatResult<_> {
                    if sub.remaining() < min_required_header {
                        return Err(MpegTsFormatError::PesOptionalFieldsTruncated {
                            needed: min_required_header,
                            declared: header_data_len,
                        });
                    }
                    let (pts, dts) = match pts_dts_flags {
                        PtsDtsFlags::None => (None, None),
                        PtsDtsFlags::PtsOnly => {
                            let pts = Timestamp33::decode_field(sub, f.pts, 0b0010)?;
                            (Some(pts), None)
                        }
                        PtsDtsFlags::PtsAndDts => {
                            let pts = Timestamp33::decode_field(sub, f.pts, 0b0011)?;
                            let dts = Timestamp33::decode_field(sub, f.dts, 0b0001)?;
                            (Some(pts), Some(dts))
                        }
                    };
                    let mut optional_len = usize::from(escr_flag) * 6
                        + usize::from(es_rate_flag) * 3
                        + usize::from(dsm_trick_mode_flag)
                        + usize::from(additional_copy_info_flag)
                        + usize::from(pes_crc_flag) * 2;
                    if pes_extension_flag {
                        let rem = sub.remaining();
                        let mut peek = vec![0u8; rem];
                        let copied = sub.peek_up_to(&mut peek);
                        let ext_pos = optional_len;
                        if ext_pos >= copied {
                            return Err(MpegTsFormatError::PesOptionalFieldsTruncated {
                                needed: min_required_header,
                                declared: header_data_len,
                            });
                        }
                        let ext_flags = peek[ext_pos];
                        let mut ext_bytes = 1usize;
                        if (ext_flags & 0x80) != 0 {
                            ext_bytes += 16; // PES_private_data
                        }
                        if (ext_flags & 0x40) != 0 {
                            if ext_pos + ext_bytes >= copied {
                                return Err(MpegTsFormatError::PesOptionalFieldsTruncated {
                                    needed: required_ts + ext_pos + ext_bytes + 1,
                                    declared: header_data_len,
                                });
                            }
                            let pack_len = usize::from(peek[ext_pos + ext_bytes]);
                            ext_bytes += 1 + pack_len;
                        }
                        if (ext_flags & 0x20) != 0 {
                            ext_bytes += 2; // program_packet_sequence_counter
                        }
                        if (ext_flags & 0x10) != 0 {
                            ext_bytes += 2; // P-STD_buffer
                        }
                        if (ext_flags & 0x01) != 0 {
                            if ext_pos + ext_bytes >= copied {
                                return Err(MpegTsFormatError::PesOptionalFieldsTruncated {
                                    needed: required_ts + ext_pos + ext_bytes + 1,
                                    declared: header_data_len,
                                });
                            }
                            let ext2_len = usize::from(peek[ext_pos + ext_bytes] & 0x7F);
                            ext_bytes += 1 + ext2_len;
                        }
                        optional_len += ext_bytes;
                        if optional_len > sub.remaining() {
                            return Err(MpegTsFormatError::PesOptionalFieldsTruncated {
                                needed: required_ts + optional_len,
                                declared: header_data_len,
                            });
                        }
                    }
                    let extra = if optional_len > 0 {
                        sub.bytes(f.extra_optional_bytes, optional_len)?
                    } else {
                        Bytes::new()
                    };
                    if sub.has_remaining() {
                        let _stuffing = sub.bytes(f.stuffing_bytes, sub.remaining())?;
                    }
                    Ok((pts, dts, extra))
                },
            )?
        } else if min_required_header > 0 {
            return Err(MpegTsFormatError::PesOptionalFieldsTruncated {
                needed: min_required_header,
                declared: 0,
            });
        } else {
            (None, None, Bytes::new())
        };

        Ok(Self {
            packet_start_code_prefix: prefix,
            stream_id,
            pes_packet_length,
            pes_scrambling_control,
            pes_priority,
            data_alignment_indicator,
            copyright,
            original_or_copy,
            pts_dts_flags,
            escr_flag,
            es_rate_flag,
            dsm_trick_mode_flag,
            additional_copy_info_flag,
            pes_crc_flag,
            pes_extension_flag,
            pts,
            dts,
            optional_header_len: Some(header_data_len),
            extra_optional_fields,
        })
    }
}

impl WireDecode for PesHeader {
    type Error = MpegTsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for PesHeader {
    type Error = MpegTsFormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.packet_start_code_prefix != PES_START_CODE_PREFIX {
            return Err(MpegTsFormatError::PesStartCode {
                actual: self.packet_start_code_prefix,
            });
        }
        if self.pes_packet_length == 0 && !stream_id_is_video(self.stream_id) {
            return Err(MpegTsFormatError::UnboundedNonVideoPes {
                stream_id: self.stream_id,
            });
        }
        if !stream_id_has_optional_pes_header(self.stream_id) {
            w.transaction(|w| -> MpegTsFormatResult<()> {
                w.write_slice(&PES_START_CODE_PREFIX);
                w.write_u8(self.stream_id);
                w.write_u16_be(self.pes_packet_length);
                Ok(())
            })?;
            return Ok(());
        }
        if self.pes_scrambling_control > 0x03 {
            return Err(MpegTsFormatError::FieldOutOfRange(
                "pes_scrambling_control exceeds 2 bits",
            ));
        }
        let ts_len = match self.pts_dts_flags {
            PtsDtsFlags::None => 0usize,
            PtsDtsFlags::PtsOnly => {
                if self.pts.is_none() {
                    return Err(MpegTsFormatError::FieldOutOfRange("missing PTS"));
                }
                5
            }
            PtsDtsFlags::PtsAndDts => {
                if self.pts.is_none() || self.dts.is_none() {
                    return Err(MpegTsFormatError::FieldOutOfRange("missing PTS or DTS"));
                }
                10
            }
        };
        let min_header_len = ts_len + self.extra_optional_fields.len();
        let header_data_len = self.header_data_len_usize();
        let header_data_len_u8 = u8::try_from(header_data_len).map_err(|_| {
            MpegTsFormatError::PesOptionalFieldsTruncated {
                needed: min_header_len,
                declared: u8::MAX,
            }
        })?;
        if header_data_len < min_header_len {
            return Err(MpegTsFormatError::PesOptionalFieldsTruncated {
                needed: min_header_len,
                declared: header_data_len_u8,
            });
        }
        if self.pes_packet_length != 0 && usize::from(self.pes_packet_length) < 3 + header_data_len
        {
            return Err(MpegTsFormatError::PesHeaderLengthOutOfBounds {
                header_data_len: header_data_len_u8,
                packet_len: self.pes_packet_length,
            });
        }
        w.transaction(|w| -> MpegTsFormatResult<()> {
            w.write_slice(&PES_START_CODE_PREFIX);
            w.write_u8(self.stream_id);
            w.write_u16_be(self.pes_packet_length);
            let b1 = 0x80
                | ((self.pes_scrambling_control & 0x03) << 4)
                | (u8::from(self.pes_priority) << 3)
                | (u8::from(self.data_alignment_indicator) << 2)
                | (u8::from(self.copyright) << 1)
                | u8::from(self.original_or_copy);
            let b2 = ((self.pts_dts_flags as u8) << 6)
                | (u8::from(self.escr_flag) << 5)
                | (u8::from(self.es_rate_flag) << 4)
                | (u8::from(self.dsm_trick_mode_flag) << 3)
                | (u8::from(self.additional_copy_info_flag) << 2)
                | (u8::from(self.pes_crc_flag) << 1)
                | u8::from(self.pes_extension_flag);
            w.write_u8(b1);
            w.write_u8(b2);
            w.write_u8(header_data_len_u8);
            match self.pts_dts_flags {
                PtsDtsFlags::None => {}
                PtsDtsFlags::PtsOnly => {
                    self.pts.expect("checked").write_bytes(w, 0b0010);
                }
                PtsDtsFlags::PtsAndDts => {
                    self.pts.expect("checked").write_bytes(w, 0b0011);
                    self.dts.expect("checked").write_bytes(w, 0b0001);
                }
            }
            w.write_slice(&self.extra_optional_fields);
            for _ in 0..(header_data_len - min_header_len) {
                w.write_u8(0xFF);
            }
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

/// Complete PES packet (header + elementary stream payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "mpegts_pes_packet",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.3.6",
    semantics = "2.4.3.7"
)]
pub struct PesPacket {
    /// Leading PES packet header with stream identification and optional timing fields.
    pub header: PesHeader,
    /// Elementary stream data bytes carried by the PES packet.
    pub payload: Bytes,
}

impl WireInspect for PesPacket {
    type Error = MpegTsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let header = c.scope(f.header, PesHeader::decode_wire)?;
        let payload = match header.payload_len() {
            Some(len) => c.bytes(f.payload, len)?,
            None => c.remaining_bytes(f.payload),
        };
        Ok(Self { header, payload })
    }
}

impl WireDecode for PesPacket {
    type Error = MpegTsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for PesPacket {
    type Error = MpegTsFormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if let Some(declared) = self.header.payload_len()
            && declared != self.payload.len()
        {
            return Err(MpegTsFormatError::PayloadOverflow {
                actual: self.payload.len(),
                max: declared,
            });
        }
        w.transaction(|w| -> MpegTsFormatResult<()> {
            self.header.encode(w)?;
            w.write_slice(&self.payload);
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        self.header.encoded_len() + self.payload.len()
    }
}

/// SMPTE RDD 47 / ETSI TS 103 491 `opus_audio_header()` carried inside `private_stream_1` PES.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mpegts_opus_control_header", spec = media_standards::OPUS_MPEG2_TS)]
#[wire_scope(
    prefix_and_flags,
    doc = "Leading 16-bit word containing the 11-bit syncword, flags, and reserved bits."
)]
#[wire_scope(
    start_trim_word,
    doc = "Optional 16-bit word carrying leading-sample trim metadata."
)]
#[wire_scope(
    end_trim_word,
    doc = "Optional 16-bit word carrying trailing-sample trim metadata."
)]
#[wire_scope(
    au_size_bytes,
    doc = "Base-255 continuation bytes encoding the Opus access unit payload size."
)]
#[wire_transient(
    control_header_prefix,
    hex,
    doc = "11-bit control header prefix fixed to 0x3FF."
)]
#[wire_transient(reserved, doc = "Two reserved bits following control_extension_flag.")]
#[wire_transient(start_trim_reserved, doc = "Three reserved bits preceding start_trim.")]
#[wire_transient(end_trim_reserved, doc = "Three reserved bits preceding end_trim.")]
#[wire_transient(
    au_size_byte,
    doc = "One byte of the variable-length au_size sum (0xFF continues)."
)]
#[wire_transient(
    control_extension_length,
    unit = "bytes",
    doc = "Length in bytes of optional control_extension_data."
)]
pub struct OpusAudioHeader {
    /// Signals presence of the 16-bit start trim word.
    pub start_trim_flag: bool,
    /// Signals presence of the 16-bit end trim word.
    pub end_trim_flag: bool,
    /// Signals presence of length-prefixed control extension bytes.
    pub control_extension_flag: bool,
    /// Total byte length of the Opus access unit payload following this control header.
    #[wire(unit = "bytes")]
    pub au_size: usize,
    /// Number of decoded 48 kHz samples to discard from the start of the access unit.
    pub start_trim: Option<u16>,
    /// Number of decoded 48 kHz samples to discard from the end of the access unit.
    pub end_trim: Option<u16>,
    /// Optional extension bytes attached to the Opus control header.
    pub control_extension_data: Option<Bytes>,
}

impl OpusAudioHeader {
    pub fn simple(au_size: usize) -> Self {
        Self {
            start_trim_flag: false,
            end_trim_flag: false,
            control_extension_flag: false,
            au_size,
            start_trim: None,
            end_trim: None,
            control_extension_data: None,
        }
    }

    pub fn encoded_len(&self) -> usize {
        let size_bytes = (self.au_size / 255) + 1;
        2 + size_bytes
            + if self.start_trim.is_some() { 2 } else { 0 }
            + if self.end_trim.is_some() { 2 } else { 0 }
            + self
                .control_extension_data
                .as_ref()
                .map_or(0, |ext| 1 + ext.len())
    }
}

impl WireInspect for OpusAudioHeader {
    type Error = MpegTsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let (start_trim_flag, end_trim_flag, control_extension_flag) = c
            .msb_fields::<2, _, _, _, _>(f.prefix_and_flags, |b| {
                let _prefix = b.try_map_bits(f.control_header_prefix, 11, |raw| {
                    let actual = raw as u16;
                    if actual == OPUS_CONTROL_SYNCWORD {
                        Ok(actual)
                    } else {
                        Err(MpegTsFormatError::OpusSyncword { actual })
                    }
                })?;
                let start_trim_flag = b.bit(f.start_trim_flag)?;
                let end_trim_flag = b.bit(f.end_trim_flag)?;
                let control_extension_flag = b.bit(f.control_extension_flag)?;
                let _res = b.u8_bits(f.reserved, 2)?;
                Ok::<_, MpegTsFormatError>((start_trim_flag, end_trim_flag, control_extension_flag))
            })?;

        let au_size = c.scope(f.au_size_bytes, |sub| -> MpegTsFormatResult<usize> {
            let mut total = 0usize;
            let mut idx = 0u32;
            loop {
                let byte = sub.u8_indexed(f.au_size_byte, idx)?;
                total = total
                    .checked_add(usize::from(byte))
                    .ok_or(MpegTsFormatError::OpusHeaderInvalid("au_size overflow"))?;
                if total > MAX_OPUS_AU_SIZE_BYTES {
                    return Err(MpegTsFormatError::OpusHeaderInvalid(
                        "au_size exceeds maximum Opus access unit budget",
                    ));
                }
                if byte < 0xFF {
                    break;
                }
                idx = idx
                    .checked_add(1)
                    .ok_or(MpegTsFormatError::OpusHeaderInvalid("au_size overflow"))?;
            }
            Ok(total)
        })?;

        let start_trim = if start_trim_flag {
            Some(c.msb_fields::<2, _, _, _, _>(f.start_trim_word, |b| {
                let _res = b.u8_bits(f.start_trim_reserved, 3)?;
                b.u16_bits(f.start_trim, 13)
            })?)
        } else {
            None
        };
        let end_trim = if end_trim_flag {
            Some(c.msb_fields::<2, _, _, _, _>(f.end_trim_word, |b| {
                let _res = b.u8_bits(f.end_trim_reserved, 3)?;
                b.u16_bits(f.end_trim, 13)
            })?)
        } else {
            None
        };
        let control_extension_data = if control_extension_flag {
            let len = usize::from(c.u8(f.control_extension_length)?);
            Some(c.bytes(f.control_extension_data, len)?)
        } else {
            None
        };

        Ok(Self {
            start_trim_flag,
            end_trim_flag,
            control_extension_flag,
            au_size,
            start_trim,
            end_trim,
            control_extension_data,
        })
    }
}

impl WireDecode for OpusAudioHeader {
    type Error = MpegTsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for OpusAudioHeader {
    type Error = MpegTsFormatError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.au_size > MAX_OPUS_AU_SIZE_BYTES {
            return Err(MpegTsFormatError::OpusHeaderInvalid(
                "au_size exceeds maximum Opus access unit budget",
            ));
        }
        if let Some(trim) = self.start_trim
            && trim > 0x1FFF
        {
            return Err(MpegTsFormatError::OpusHeaderInvalid(
                "start_trim exceeds 13 bits",
            ));
        }
        if let Some(trim) = self.end_trim
            && trim > 0x1FFF
        {
            return Err(MpegTsFormatError::OpusHeaderInvalid(
                "end_trim exceeds 13 bits",
            ));
        }
        if let Some(ext) = &self.control_extension_data
            && ext.len() > u8::MAX as usize
        {
            return Err(MpegTsFormatError::OpusHeaderInvalid(
                "control_extension_data exceeds 255 bytes",
            ));
        }
        let start_flag = self.start_trim.is_some();
        let end_flag = self.end_trim.is_some();
        let ext_flag = self.control_extension_data.is_some();
        w.transaction(|w| -> MpegTsFormatResult<()> {
            let word = (OPUS_CONTROL_SYNCWORD << 5)
                | (u16::from(start_flag) << 4)
                | (u16::from(end_flag) << 3)
                | (u16::from(ext_flag) << 2);
            w.write_u16_be(word);
            let mut rem = self.au_size;
            while rem >= 0xFF {
                w.write_u8(0xFF);
                rem -= 0xFF;
            }
            w.write_u8(rem as u8);
            if let Some(trim) = self.start_trim {
                w.write_u16_be(trim & 0x1FFF);
            }
            if let Some(trim) = self.end_trim {
                w.write_u16_be(trim & 0x1FFF);
            }
            if let Some(ext) = &self.control_extension_data {
                w.write_u8(ext.len() as u8);
                w.write_slice(ext);
            }
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
