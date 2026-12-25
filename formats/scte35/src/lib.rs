//! Pure Sans-I/O ANSI/SCTE 35 `splice_info_section` wire syntax, MPEG-2 CRC-32, and `WireInspect`.

pub mod errors;

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

pub use errors::{Scte35Error, Scte35Result};

pub const SCTE35_TABLE_ID: u8 = 0xFC;
pub const SCTE35_SCHEME_ID_URI: &str = "urn:scte:scte35:2013:bin";
pub const MAX_SCTE35_DESCRIPTORS: usize = 64;
const CUEI_IDENTIFIER: u32 = u32::from_be_bytes(*b"CUEI");

/// Compute MSB-first MPEG-2 CRC-32 (polynomial `0x04C11DB7`, init `0xFFFF_FFFF`, no final xor).
pub fn mpeg2_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Format SCTE-35 binary section as uppercase `0x...` hex string for HLS `SCTE35-*` attributes.
pub fn encode_hex_0x(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Parse an HLS `0x...` / `0X...` hexadecimal SCTE-35 payload string.
pub fn decode_hex_0x(raw: &str) -> Scte35Result<Bytes> {
    let s = raw.trim();
    let hex = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .ok_or(Scte35Error::InvalidHex("missing 0x prefix"))?;
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return Err(Scte35Error::InvalidHex(
            "expected non-empty even hex digits",
        ));
    }
    let mut out = BytesMut::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.extend_from_slice(&[(hi << 4) | lo]);
    }
    Ok(out.freeze())
}

fn hex_nibble(b: u8) -> Scte35Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(Scte35Error::InvalidHex("invalid hex character")),
    }
}

/// Optional 33-bit 90 kHz PTS splice time (`splice_time()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_splice_time")]
#[wire_scope(bits)]
#[wire_transient(reserved)]
pub struct SpliceTime {
    pub time_specified_flag: bool,
    #[wire(unit = "90kHz")]
    pub pts_time: Option<u64>,
}

impl SpliceTime {
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let mut peek = [0u8; 1];
        if c.peek_up_to(&mut peek) == 0 {
            return Err(Scte35Error::LengthMismatch {
                declared: 1,
                available: 0,
            });
        }
        if (peek[0] & 0x80) != 0 {
            let (time_specified_flag, pts_time) =
                c.msb_fields::<5, _, _, Scte35Error, _>(f.bits, |b| {
                    let flag = b.bit(f.time_specified_flag)?;
                    let _ = b.u8_bits(f.reserved, 6)?;
                    let pts = b.bits(f.pts_time, 33)?;
                    Ok((flag, Some(pts)))
                })?;
            Ok(Self {
                time_specified_flag,
                pts_time,
            })
        } else {
            let time_specified_flag = c.msb_fields::<1, _, _, Scte35Error, _>(f.bits, |b| {
                let flag = b.bit(f.time_specified_flag)?;
                let _ = b.u8_bits(f.reserved, 7)?;
                Ok(flag)
            })?;
            Ok(Self {
                time_specified_flag,
                pts_time: None,
            })
        }
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        if self.time_specified_flag {
            let pts = self.pts_time.unwrap_or(0);
            if pts >= (1u64 << 33) {
                return Err(Scte35Error::InvalidField {
                    field: "pts_time",
                    reason: "exceeds 33 bits",
                });
            }
            let b0 = 0x80u8 | 0x7Eu8 | (((pts >> 32) as u8) & 0x01);
            w.write_u8(b0);
            w.write_u32_be(pts as u32);
        } else {
            w.write_u8(0x7F);
        }
        Ok(())
    }
}

/// Optional 33-bit 90 kHz break duration (`break_duration()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_break_duration")]
#[wire_scope(bits)]
#[wire_transient(reserved)]
pub struct BreakDuration {
    pub auto_return: bool,
    #[wire(unit = "90kHz")]
    pub duration: u64,
}

impl BreakDuration {
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        c.msb_fields::<5, _, _, Scte35Error, _>(f.bits, |b| {
            let auto_return = b.bit(f.auto_return)?;
            let _ = b.u8_bits(f.reserved, 6)?;
            let duration = b.bits(f.duration, 33)?;
            Ok(Self {
                auto_return,
                duration,
            })
        })
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        if self.duration >= (1u64 << 33) {
            return Err(Scte35Error::InvalidField {
                field: "duration",
                reason: "exceeds 33 bits",
            });
        }
        let b0 =
            (u8::from(self.auto_return) << 7) | 0x7Eu8 | (((self.duration >> 32) as u8) & 0x01);
        w.write_u8(b0);
        w.write_u32_be(self.duration as u32);
        Ok(())
    }
}

/// SCTE-35 `splice_insert()` command (command type `0x05`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_splice_insert")]
#[wire_scope(cancel_byte)]
#[wire_scope(flags_byte)]
#[wire_transient(reserved)]
#[wire_transient(component_count)]
pub struct SpliceInsert {
    #[wire(hex)]
    pub splice_event_id: u32,
    pub splice_event_cancel_indicator: bool,
    pub out_of_network_indicator: bool,
    pub program_splice_flag: bool,
    pub duration_flag: bool,
    pub splice_immediate_flag: bool,
    pub splice_time: Option<SpliceTime>,
    pub break_duration: Option<BreakDuration>,
    pub unique_program_id: u16,
    pub avail_num: u8,
    pub avails_expected: u8,
}

impl SpliceInsert {
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let splice_event_id = c.u32_be(f.splice_event_id)?;
        let splice_event_cancel_indicator =
            c.msb_fields::<1, _, _, Scte35Error, _>(f.cancel_byte, |b| {
                let cancel = b.bit(f.splice_event_cancel_indicator)?;
                let _ = b.u8_bits(f.reserved, 7)?;
                Ok(cancel)
            })?;
        if splice_event_cancel_indicator {
            return Ok(Self {
                splice_event_id,
                splice_event_cancel_indicator,
                out_of_network_indicator: false,
                program_splice_flag: false,
                duration_flag: false,
                splice_immediate_flag: false,
                splice_time: None,
                break_duration: None,
                unique_program_id: 0,
                avail_num: 0,
                avails_expected: 0,
            });
        }
        let (out_of_network_indicator, program_splice_flag, duration_flag, splice_immediate_flag) =
            c.msb_fields::<1, _, _, Scte35Error, _>(f.flags_byte, |b| {
                let oon = b.bit(f.out_of_network_indicator)?;
                let prog = b.bit(f.program_splice_flag)?;
                let dur = b.bit(f.duration_flag)?;
                let imm = b.bit(f.splice_immediate_flag)?;
                let _ = b.u8_bits(f.reserved, 4)?;
                Ok((oon, prog, dur, imm))
            })?;
        let splice_time = if program_splice_flag && !splice_immediate_flag {
            Some(c.scope(f.splice_time, SpliceTime::decode_wire)?)
        } else {
            None
        };
        if !program_splice_flag {
            let count = usize::from(c.u8(f.component_count)?);
            for _ in 0..count {
                c.advance(f.reserved, 1)?;
                if !splice_immediate_flag {
                    let _ = c.scope(f.splice_time, SpliceTime::decode_wire)?;
                }
            }
        }
        let break_duration = if duration_flag {
            Some(c.scope(f.break_duration, BreakDuration::decode_wire)?)
        } else {
            None
        };
        let unique_program_id = c.u16_be(f.unique_program_id)?;
        let avail_num = c.u8(f.avail_num)?;
        let avails_expected = c.u8(f.avails_expected)?;
        Ok(Self {
            splice_event_id,
            splice_event_cancel_indicator,
            out_of_network_indicator,
            program_splice_flag,
            duration_flag,
            splice_immediate_flag,
            splice_time,
            break_duration,
            unique_program_id,
            avail_num,
            avails_expected,
        })
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        w.write_u32_be(self.splice_event_id);
        w.write_u8((u8::from(self.splice_event_cancel_indicator) << 7) | 0x7F);
        if self.splice_event_cancel_indicator {
            return Ok(());
        }
        let flags = (u8::from(self.out_of_network_indicator) << 7)
            | (u8::from(self.program_splice_flag) << 6)
            | (u8::from(self.duration_flag) << 5)
            | (u8::from(self.splice_immediate_flag) << 4)
            | 0x0F;
        w.write_u8(flags);
        if self.program_splice_flag && !self.splice_immediate_flag {
            let st = self.splice_time.unwrap_or(SpliceTime {
                time_specified_flag: false,
                pts_time: None,
            });
            st.encode_to(w)?;
        }
        if !self.program_splice_flag {
            w.write_u8(0);
        }
        if self.duration_flag {
            let bd = self.break_duration.ok_or(Scte35Error::InvalidField {
                field: "break_duration",
                reason: "duration_flag requires break_duration",
            })?;
            bd.encode_to(w)?;
        }
        w.write_u16_be(self.unique_program_id);
        w.write_u8(self.avail_num);
        w.write_u8(self.avails_expected);
        Ok(())
    }
}

/// SCTE-35 `splice_command_type` discriminated payload.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_splice_command", variant_scopes)]
#[wire_transient(command_identifier, hex)]
#[wire_transient(private_payload)]
#[wire_transient(unknown_payload)]
pub enum SpliceCommand {
    SpliceNull,
    SpliceInsert(SpliceInsert),
    TimeSignal(SpliceTime),
    BandwidthReservation,
    PrivateCommand {
        #[wire(hex)]
        identifier: u32,
        private_bytes: Bytes,
    },
    Unknown {
        #[wire(hex)]
        command_type: u8,
        bytes: Bytes,
    },
}

impl SpliceCommand {
    pub fn command_type(&self) -> u8 {
        match self {
            Self::SpliceNull => 0x00,
            Self::SpliceInsert(_) => 0x05,
            Self::TimeSignal(_) => 0x06,
            Self::BandwidthReservation => 0x07,
            Self::PrivateCommand { .. } => 0xFF,
            Self::Unknown { command_type, .. } => *command_type,
        }
    }

    fn encode_to_bytes(&self) -> Scte35Result<Bytes> {
        let mut buf = BytesMut::new();
        let mut w = ByteWriter::new(&mut buf);
        match self {
            Self::SpliceNull | Self::BandwidthReservation => {}
            Self::SpliceInsert(ins) => ins.encode_to(&mut w)?,
            Self::TimeSignal(st) => st.encode_to(&mut w)?,
            Self::PrivateCommand {
                identifier,
                private_bytes,
            } => {
                w.write_u32_be(*identifier);
                w.write_slice(private_bytes);
            }
            Self::Unknown { bytes, .. } => w.write_slice(bytes),
        }
        Ok(buf.freeze())
    }

    fn decode_with_type<C: ByteCursor>(c: &mut C, cmd_type: u8) -> Scte35Result<Self> {
        let f = &Self::F;
        match cmd_type {
            0x00 => Ok(Self::SpliceNull),
            0x05 => Ok(Self::SpliceInsert(
                c.scope(f.splice_insert, SpliceInsert::decode_wire)?,
            )),
            0x06 => Ok(Self::TimeSignal(
                c.scope(f.time_signal, SpliceTime::decode_wire)?,
            )),
            0x07 => Ok(Self::BandwidthReservation),
            0xFF => {
                let identifier = c.u32_be(f.command_identifier)?;
                let private_bytes = c.remaining_bytes(f.private_payload);
                Ok(Self::PrivateCommand {
                    identifier,
                    private_bytes,
                })
            }
            other => {
                let bytes = c.remaining_bytes(f.unknown_payload);
                Ok(Self::Unknown {
                    command_type: other,
                    bytes,
                })
            }
        }
    }
}

/// SCTE-35 `segmentation_descriptor()` (tag `0x02`, identifier `"CUEI"`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_segmentation_descriptor")]
#[wire_scope(cancel_byte)]
#[wire_scope(flags_byte)]
#[wire_scope(duration_bits)]
#[wire_transient(program_segmentation_flag)]
#[wire_transient(segmentation_duration_flag)]
#[wire_transient(delivery_not_restricted_flag)]
#[wire_transient(reserved)]
#[wire_transient(upid_length)]
pub struct SegmentationDescriptor {
    #[wire(hex)]
    pub segmentation_event_id: u32,
    pub segmentation_event_cancel_indicator: bool,
    #[wire(unit = "90kHz")]
    pub segmentation_duration: Option<u64>,
    pub upid_type: u8,
    pub upid: Bytes,
    pub segmentation_type_id: u8,
    pub segment_num: u8,
    pub segments_expected: u8,
}

impl SegmentationDescriptor {
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let segmentation_event_id = c.u32_be(f.segmentation_event_id)?;
        let cancel = c.msb_fields::<1, _, _, Scte35Error, _>(f.cancel_byte, |b| {
            let v = b.bit(f.segmentation_event_cancel_indicator)?;
            let _ = b.u8_bits(f.reserved, 7)?;
            Ok(v)
        })?;
        if cancel {
            return Ok(Self {
                segmentation_event_id,
                segmentation_event_cancel_indicator: true,
                segmentation_duration: None,
                upid_type: 0,
                upid: Bytes::new(),
                segmentation_type_id: 0,
                segment_num: 0,
                segments_expected: 0,
            });
        }
        let (program_seg, has_dur, delivery_not_restricted) = c
            .msb_fields::<1, _, _, Scte35Error, _>(f.flags_byte, |b| {
                let p = b.bit(f.program_segmentation_flag)?;
                let d = b.bit(f.segmentation_duration_flag)?;
                let n = b.bit(f.delivery_not_restricted_flag)?;
                let _ = b.u8_bits(f.reserved, 5)?;
                Ok((p, d, n))
            })?;
        let _ = (program_seg, delivery_not_restricted);
        let segmentation_duration = if has_dur {
            Some(
                c.msb_fields::<5, _, _, Scte35Error, _>(f.duration_bits, |b| {
                    Ok(b.bits(f.segmentation_duration, 40)?)
                })?,
            )
        } else {
            None
        };
        let upid_type = c.u8(f.upid_type)?;
        let upid_len = usize::from(c.u8(f.upid_length)?);
        let upid = c.bytes(f.upid, upid_len)?;
        let segmentation_type_id = c.u8(f.segmentation_type_id)?;
        let segment_num = c.u8(f.segment_num)?;
        let segments_expected = c.u8(f.segments_expected)?;
        Ok(Self {
            segmentation_event_id,
            segmentation_event_cancel_indicator: false,
            segmentation_duration,
            upid_type,
            upid,
            segmentation_type_id,
            segment_num,
            segments_expected,
        })
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        w.write_u32_be(self.segmentation_event_id);
        w.write_u8((u8::from(self.segmentation_event_cancel_indicator) << 7) | 0x7F);
        if self.segmentation_event_cancel_indicator {
            return Ok(());
        }
        let has_dur = self.segmentation_duration.is_some();
        let flags = 0x80u8 | (u8::from(has_dur) << 6) | 0x20u8 | 0x1Fu8;
        w.write_u8(flags);
        if let Some(dur) = self.segmentation_duration {
            w.write_u8(((dur >> 32) & 0xFF) as u8);
            w.write_u32_be(dur as u32);
        }
        let upid_len = u8::try_from(self.upid.len()).map_err(|_| Scte35Error::InvalidField {
            field: "upid_length",
            reason: "exceeds 255 bytes",
        })?;
        w.write_u8(self.upid_type);
        w.write_u8(upid_len);
        w.write_slice(&self.upid);
        w.write_u8(self.segmentation_type_id);
        w.write_u8(self.segment_num);
        w.write_u8(self.segments_expected);
        Ok(())
    }
}

/// SCTE-35 `splice_descriptor()`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_descriptor", variant_scopes)]
#[wire_transient(descriptor_tag)]
#[wire_transient(descriptor_length)]
#[wire_transient(identifier)]
#[wire_transient(descriptor_data)]
pub enum SpliceDescriptor {
    Segmentation(SegmentationDescriptor),
    Unknown {
        tag: u8,
        #[wire(hex)]
        identifier: u32,
        data: Bytes,
    },
}

impl SpliceDescriptor {
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let tag = c.u8(f.descriptor_tag)?;
        let len = usize::from(c.u8(f.descriptor_length)?);
        if len < 4 {
            return Err(Scte35Error::InvalidField {
                field: "descriptor_length",
                reason: "descriptor_length must be >= 4",
            });
        }
        c.sub_bytes(f.descriptor_data, len, |sub| {
            let ident = sub.u32_be(f.identifier)?;
            if tag == 0x02 && ident == CUEI_IDENTIFIER {
                let seg = sub.scope(f.segmentation, SegmentationDescriptor::decode_wire)?;
                if sub.has_remaining() {
                    let rem = sub.remaining();
                    let _ = sub.bytes(f.descriptor_data, rem)?;
                }
                Ok(Self::Segmentation(seg))
            } else {
                let data = sub.remaining_bytes(f.descriptor_data);
                Ok(Self::Unknown {
                    tag,
                    identifier: ident,
                    data,
                })
            }
        })
    }

    fn encode_to(&self, w: &mut ByteWriter<'_>) -> Scte35Result<()> {
        let mut body = BytesMut::new();
        let (tag, ident) = match self {
            Self::Segmentation(seg) => {
                let mut bw = ByteWriter::new(&mut body);
                seg.encode_to(&mut bw)?;
                (0x02u8, CUEI_IDENTIFIER)
            }
            Self::Unknown {
                tag,
                identifier,
                data,
            } => {
                body.extend_from_slice(data);
                (*tag, *identifier)
            }
        };
        let total = 4usize
            .checked_add(body.len())
            .and_then(|v| u8::try_from(v).ok())
            .ok_or(Scte35Error::InvalidField {
                field: "descriptor_length",
                reason: "descriptor exceeds 255 bytes",
            })?;
        w.write_u8(tag);
        w.write_u8(total);
        w.write_u32_be(ident);
        w.write_slice(&body);
        Ok(())
    }
}

/// Complete ANSI/SCTE 35 `splice_info_section()`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "scte35_splice_info_section")]
#[wire_scope(section_header)]
#[wire_scope(pts_header)]
#[wire_scope(tier_and_cmd_len)]
#[wire_transient(reserved)]
#[wire_transient(section_length)]
#[wire_transient(splice_command_length)]
#[wire_transient(descriptor_loop_length)]
#[wire_transient(crc_32, hex)]
pub struct SpliceInfoSection {
    #[wire(hex)]
    pub table_id: u8,
    pub section_syntax_indicator: bool,
    pub private_indicator: bool,
    pub sap_type: u8,
    pub protocol_version: u8,
    pub encrypted_packet: bool,
    pub encryption_algorithm: u8,
    #[wire(unit = "90kHz")]
    pub pts_adjustment: u64,
    pub cw_index: u8,
    #[wire(hex)]
    pub tier: u16,
    #[wire(hex)]
    pub splice_command_type: u8,
    pub command: SpliceCommand,
    pub descriptors: Vec<SpliceDescriptor>,
}

impl SpliceInfoSection {
    /// Construct a standard clear `SpliceInfoSection` (`table_id = 0xFC`, `tier = 0xFFF`).
    pub fn new(pts_adjustment: u64, command: SpliceCommand) -> Self {
        Self {
            table_id: SCTE35_TABLE_ID,
            section_syntax_indicator: false,
            private_indicator: false,
            sap_type: 0x03,
            protocol_version: 0,
            encrypted_packet: false,
            encryption_algorithm: 0,
            pts_adjustment,
            cw_index: 0,
            tier: 0x0FFF,
            splice_command_type: command.command_type(),
            command,
            descriptors: Vec::new(),
        }
    }

    pub fn with_descriptors(mut self, descriptors: Vec<SpliceDescriptor>) -> Self {
        self.descriptors = descriptors;
        self
    }

    pub fn encode_to_bytes(&self) -> Scte35Result<Bytes> {
        let mut buf = BytesMut::new();
        self.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }

    pub fn encode_hex_0x(&self) -> Scte35Result<String> {
        Ok(encode_hex_0x(&self.encode_to_bytes()?))
    }

    pub fn decode_hex_0x(raw: &str) -> Scte35Result<Self> {
        let bytes = decode_hex_0x(raw)?;
        Self::decode_exact(bytes)
    }

    /// Return `Some(true)` for `SpliceInsert` OUT, `Some(false)` for IN, `None` otherwise.
    pub fn splice_out_of_network(&self) -> Option<bool> {
        match &self.command {
            SpliceCommand::SpliceInsert(ins) if !ins.splice_event_cancel_indicator => {
                Some(ins.out_of_network_indicator)
            }
            _ => None,
        }
    }

    /// Return `BreakDuration` in seconds when carried on a `SpliceInsert`.
    pub fn break_duration_secs(&self) -> Option<f64> {
        match &self.command {
            SpliceCommand::SpliceInsert(ins) => {
                ins.break_duration.map(|bd| (bd.duration as f64) / 90_000.0)
            }
            _ => None,
        }
    }
}

impl WireInspect for SpliceInfoSection {
    type Error = Scte35Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Scte35Result<Self> {
        let f = &Self::F;
        let total_avail = c.remaining();
        let mut raw_buf = vec![0u8; total_avail];
        let peeked = c.peek_up_to(&mut raw_buf);
        let raw_slice = &raw_buf[..peeked];

        let table_id = c.try_map_u8(f.table_id, |id| {
            if id == SCTE35_TABLE_ID {
                Ok(id)
            } else {
                Err(Scte35Error::InvalidTableId(id))
            }
        })?;
        let (section_syntax_indicator, private_indicator, sap_type, section_length) =
            c.msb_fields::<2, _, _, Scte35Error, _>(f.section_header, |b| {
                let ssi = b.bit(f.section_syntax_indicator)?;
                let pi = b.bit(f.private_indicator)?;
                let sap = b.u8_bits(f.sap_type, 2)?;
                let len = b.u16_bits(f.section_length, 12)? as usize;
                Ok((ssi, pi, sap, len))
            })?;
        if section_length < 15 || c.remaining() < section_length {
            return Err(Scte35Error::LengthMismatch {
                declared: section_length,
                available: c.remaining(),
            });
        }

        let body_and_crc_len = section_length;
        let protocol_version = c.u8(f.protocol_version)?;
        let (encrypted_packet, encryption_algorithm, pts_adjustment) = c
            .msb_fields::<5, _, _, Scte35Error, _>(f.pts_header, |b| {
                let enc = b.bit(f.encrypted_packet)?;
                let alg = b.u8_bits(f.encryption_algorithm, 6)?;
                let adj = b.bits(f.pts_adjustment, 33)?;
                Ok((enc, alg, adj))
            })?;
        let cw_index = c.u8(f.cw_index)?;
        let (tier, splice_command_length) =
            c.msb_fields::<3, _, _, Scte35Error, _>(f.tier_and_cmd_len, |b| {
                let tier = b.u16_bits(f.tier, 12)?;
                let cmd_len = b.u16_bits(f.splice_command_length, 12)?;
                Ok((tier, cmd_len))
            })?;
        let splice_command_type = c.u8(f.splice_command_type)?;

        // Bytes left inside `section_length` after the 11-byte fixed section body header
        // (`protocol_version` 1 + `pts_header` 5 + `cw_index` 1 + `tier_and_cmd_len` 3 + `cmd_type` 1).
        let after_cmd_type = body_and_crc_len - 11;
        // Minimum trailing bytes: 2 (`descriptor_loop_length`) + 4 (`CRC_32`).
        if after_cmd_type < 6 {
            return Err(Scte35Error::LengthMismatch {
                declared: section_length,
                available: after_cmd_type,
            });
        }
        let max_cmd_len = after_cmd_type - 6;
        let command = if splice_command_length == 0x0FFF {
            // Legacy unbounded splice command: cannot reliably separate descriptors if present,
            // consume up to descriptor_loop_length + CRC_32? Per SCTE-35 §9.2, read descriptor loop at end.
            c.sub_bytes(f.command, max_cmd_len, |sub| {
                SpliceCommand::decode_with_type(sub, splice_command_type)
            })?
        } else {
            let cmd_len = usize::from(splice_command_length);
            if cmd_len > max_cmd_len {
                return Err(Scte35Error::LengthMismatch {
                    declared: cmd_len,
                    available: max_cmd_len,
                });
            }
            c.sub_bytes(f.command, cmd_len, |sub| {
                let cmd = SpliceCommand::decode_with_type(sub, splice_command_type)?;
                if sub.has_remaining() {
                    let rem = sub.remaining();
                    let _ = sub.bytes(f.reserved, rem)?;
                }
                Ok::<_, Scte35Error>(cmd)
            })?
        };

        let desc_loop_len = usize::from(c.u16_be(f.descriptor_loop_length)?);
        let remaining_after_desc_len = body_and_crc_len
            .saturating_sub(11)
            .saturating_sub(if splice_command_length == 0x0FFF {
                max_cmd_len
            } else {
                usize::from(splice_command_length)
            })
            .saturating_sub(2);
        if desc_loop_len + 4 > remaining_after_desc_len {
            return Err(Scte35Error::LengthMismatch {
                declared: desc_loop_len + 4,
                available: remaining_after_desc_len,
            });
        }

        let descriptors = c.sub_bytes(f.descriptors, desc_loop_len, |sub| {
            let mut out = Vec::new();
            let mut idx = 0u32;
            while sub.has_remaining() {
                if out.len() >= MAX_SCTE35_DESCRIPTORS {
                    return Err(Scte35Error::BudgetExceeded {
                        limit: MAX_SCTE35_DESCRIPTORS,
                    });
                }
                let d = sub.scope_indexed(f.descriptors, idx, SpliceDescriptor::decode_wire)?;
                out.push(d);
                idx += 1;
            }
            Ok(out)
        })?;

        let section_total_no_crc = 3 + body_and_crc_len - 4;
        let expected_crc = if raw_slice.len() >= section_total_no_crc {
            mpeg2_crc32(&raw_slice[..section_total_no_crc])
        } else {
            0
        };
        let _crc = c.try_map_u32_be(f.crc_32, |actual| {
            if actual == expected_crc {
                Ok(actual)
            } else {
                Err(Scte35Error::CrcMismatch {
                    expected: expected_crc,
                    actual,
                })
            }
        })?;

        Ok(Self {
            table_id,
            section_syntax_indicator,
            private_indicator,
            sap_type,
            protocol_version,
            encrypted_packet,
            encryption_algorithm,
            pts_adjustment,
            cw_index,
            tier,
            splice_command_type,
            command,
            descriptors,
        })
    }
}

impl WireDecode for SpliceInfoSection {
    type Error = Scte35Error;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Scte35Result<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SpliceInfoSection {
    type Error = Scte35Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Scte35Result<()> {
        if self.table_id != SCTE35_TABLE_ID {
            return Err(Scte35Error::InvalidTableId(self.table_id));
        }
        if self.pts_adjustment >= (1u64 << 33) {
            return Err(Scte35Error::InvalidField {
                field: "pts_adjustment",
                reason: "exceeds 33 bits",
            });
        }
        let cmd_bytes = self.command.encode_to_bytes()?;
        let cmd_len = u16::try_from(cmd_bytes.len())
            .ok()
            .filter(|&n| n < 0x0FFF)
            .ok_or(Scte35Error::InvalidField {
                field: "splice_command_length",
                reason: "exceeds 12-bit maximum",
            })?;
        let mut desc_buf = BytesMut::new();
        {
            let mut dw = ByteWriter::new(&mut desc_buf);
            for d in &self.descriptors {
                d.encode_to(&mut dw)?;
            }
        }
        let desc_len = u16::try_from(desc_buf.len()).map_err(|_| Scte35Error::InvalidField {
            field: "descriptor_loop_length",
            reason: "exceeds u16",
        })?;
        let section_length = 11usize
            .checked_add(cmd_bytes.len())
            .and_then(|v| v.checked_add(2))
            .and_then(|v| v.checked_add(desc_buf.len()))
            .and_then(|v| v.checked_add(4))
            .filter(|&v| v <= 0x0FFF)
            .ok_or(Scte35Error::InvalidField {
                field: "section_length",
                reason: "exceeds 12-bit maximum",
            })?;

        let mut sec = BytesMut::with_capacity(3 + section_length);
        {
            let mut w = ByteWriter::new(&mut sec);
            w.write_u8(self.table_id);
            let hdr = (u16::from(self.section_syntax_indicator) << 15)
                | (u16::from(self.private_indicator) << 14)
                | (u16::from(self.sap_type & 0x03) << 12)
                | (section_length as u16);
            w.write_u16_be(hdr);
            w.write_u8(self.protocol_version);
            let pts_b0 = (u8::from(self.encrypted_packet) << 7)
                | ((self.encryption_algorithm & 0x3F) << 1)
                | (((self.pts_adjustment >> 32) as u8) & 0x01);
            w.write_u8(pts_b0);
            w.write_u32_be(self.pts_adjustment as u32);
            w.write_u8(self.cw_index);
            let tier_cmd = (u32::from(self.tier & 0x0FFF) << 12) | u32::from(cmd_len);
            w.write_u24_be(tier_cmd)?;
            w.write_u8(self.command.command_type());
            w.write_slice(&cmd_bytes);
            w.write_u16_be(desc_len);
            w.write_slice(&desc_buf);
        }
        let crc = mpeg2_crc32(&sec);
        sec.extend_from_slice(&crc.to_be_bytes());
        writer.write_slice(&sec);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, BitPos};

    use super::*;

    #[test]
    fn splice_insert_roundtrip_inspect_and_crc_check() {
        let section = SpliceInfoSection::new(
            90_000,
            SpliceCommand::SpliceInsert(SpliceInsert {
                splice_event_id: 0x1020_3040,
                splice_event_cancel_indicator: false,
                out_of_network_indicator: true,
                program_splice_flag: true,
                duration_flag: true,
                splice_immediate_flag: false,
                splice_time: Some(SpliceTime {
                    time_specified_flag: true,
                    pts_time: Some(0x1_0000_1234),
                }),
                break_duration: Some(BreakDuration {
                    auto_return: true,
                    duration: 30 * 90_000,
                }),
                unique_program_id: 1,
                avail_num: 1,
                avails_expected: 2,
            }),
        );
        let raw = section.encode_to_bytes().unwrap();
        let hex = encode_hex_0x(&raw);
        let decoded = SpliceInfoSection::decode_hex_0x(&hex).unwrap();
        assert_eq!(decoded, section);
        assert_eq!(decoded.splice_out_of_network(), Some(true));
        assert_eq!(decoded.break_duration_secs(), Some(30.0));

        let rep = SpliceInfoSection::inspect_bytes(raw.clone());
        assert!(rep.parsed.is_ok());
        let tid = rep.tree.find_by_path("table_id").unwrap();
        assert_eq!(
            rep.tree.node_at_bit(BitPos::from_total_bits(0, 0)),
            BitHit::Node(tid.id)
        );
        assert!(
            rep.tree
                .find_by_path("section_header.section_length")
                .is_some()
        );
        assert!(rep.tree.find_by_path("pts_header.pts_adjustment").is_some());
        assert!(
            rep.tree
                .find_by_path("command.splice_insert.splice_event_id")
                .is_some()
        );

        // Corrupt CRC must fail cleanly.
        let mut bad = raw.to_vec();
        *bad.last_mut().unwrap() ^= 0xFF;
        let err = SpliceInfoSection::decode_exact(Bytes::from(bad)).unwrap_err();
        assert!(matches!(err, Scte35Error::CrcMismatch { .. }));

        // Truncated input fails cleanly.
        assert!(SpliceInfoSection::decode_exact(raw.slice(..6)).is_err());
    }

    #[test]
    fn time_signal_with_segmentation_descriptor_roundtrips() {
        let section = SpliceInfoSection::new(
            0,
            SpliceCommand::TimeSignal(SpliceTime {
                time_specified_flag: true,
                pts_time: Some(450_000),
            }),
        )
        .with_descriptors(vec![SpliceDescriptor::Segmentation(
            SegmentationDescriptor {
                segmentation_event_id: 77,
                segmentation_event_cancel_indicator: false,
                segmentation_duration: Some(15 * 90_000),
                upid_type: 0x09,
                upid: Bytes::from_static(b"SIGNAL"),
                segmentation_type_id: 0x34,
                segment_num: 1,
                segments_expected: 1,
            },
        )]);
        let raw = section.encode_to_bytes().unwrap();
        let rep = SpliceInfoSection::inspect_bytes(raw);
        let parsed = rep.parsed.unwrap();
        assert_eq!(parsed, section);
        assert!(
            rep.tree
                .find_by_path("descriptors.descriptors[0].segmentation.segmentation_event_id")
                .is_some()
                || rep
                    .tree
                    .nodes
                    .iter()
                    .any(|n| n.name() == "segmentation_event_id")
        );
    }
}
