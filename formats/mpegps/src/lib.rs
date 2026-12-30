//! ISO/IEC 13818-1 MPEG-2 Program Stream (`PS`) syntax with single-cursor `WireInspect`.
//!
//! Covers `Pack Header` (`0xBA`), `System Header` (`0xBB`), `Program Stream Map` (`0xBC`) with
//! MPEG-2 CRC-32 validation, `PES` packets (`0xBD..=0xFF`), and `Program End` (`0xB9`).

pub mod errors;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectValues, LengthPrefix, RefRole,
    StructSchema, ValueInfo, ValueKey, ValueStatus, ValueTable, WireDecode, WireEncode, WireFrame,
    WireInspect, WireSchema,
};

pub use errors::{MpegPsFormatError, MpegPsFormatResult};

use mpeg2_formats::TimestampKind;
pub use mpeg2_formats::{
    PES_START_CODE_PREFIX, PtsDtsFlags, TIMESCALE, TIMESTAMP_33_MAX, Timestamp33, stream_id,
};
pub const MAX_PSM_LENGTH: usize = 1018;
const SCR_TICKS_PER_BASE: u16 = 300;
const MAX_PROGRAM_MUX_RATE: u32 = (1 << 22) - 1;
const MAX_PACK_STUFFING: u8 = 7;
const PSM_VERSION_MASK: u8 = (1 << 5) - 1;
const PSM_RESERVED_1: u8 = 0b0010_0000;
const PSM_RESERVED_2_AND_MARKER: u8 = 0xff;
const PSM_ENTRY_HEADER_LEN: usize = 4;
const PSEUDO_DESCRIPTOR_TAG: u8 = 0x01;
const PSEUDO_DESCRIPTOR_PAYLOAD_LEN: u8 = 1;
const PSEUDO_DESCRIPTOR_TOTAL_LEN: usize = 2 + PSEUDO_DESCRIPTOR_PAYLOAD_LEN as usize;
const STREAM_ID_EXTENSION_BITS: u32 = 7;
const STREAM_BOUND_MARKER: u8 = 0b11;
const STREAM_BOUND_EXTENSION_SUFFIX: u8 = 0xB6;
const MAX_BUFFER_SIZE_BOUND: u16 = (1 << 13) - 1;

// ISO/IEC 13818-1 §§2.5.3–2.5.4. The PSM includes the flags, two
// descriptor loop lengths and CRC. System headers contain whole P-STD bounds.
const MIN_PSM_LENGTH: usize = 2 + 2 + 2 + 4;
const SYSTEM_HEADER_FIXED_LEN: usize = 6;
// A bound consumes one three-byte unit, or two for a 0xB7 selector.
const STREAM_BOUND_LEN: usize = 3;
const PES_HEADER_LEN: usize = 3;

fn check_map_length(len: usize) -> MpegPsFormatResult<()> {
    if !(MIN_PSM_LENGTH..=MAX_PSM_LENGTH).contains(&len) {
        return Err(MpegPsFormatError::InvalidPsmLength { len });
    }
    Ok(())
}

fn check_stream_extension(
    field: &'static str,
    stream_id: u8,
    required: bool,
    extension: Option<u8>,
) -> MpegPsFormatResult<()> {
    if required != extension.is_some() {
        return Err(MpegPsFormatError::StreamIdExtensionPresence {
            field,
            stream_id,
            required,
        });
    }
    if let Some(value) = extension
        && value >= 1 << STREAM_ID_EXTENSION_BITS
    {
        return Err(MpegPsFormatError::InvalidValue {
            field,
            value: value.into(),
        });
    }
    Ok(())
}

fn expect_literal(field: &'static str, actual: u8, expected: u8) -> MpegPsFormatResult<()> {
    (actual == expected)
        .then_some(())
        .ok_or(MpegPsFormatError::InvalidValue {
            field,
            value: actual.into(),
        })
}

// Use the same checks before buffering a record and when tracing its length
// field. A bad declaration cannot become valid by supplying more bytes.
fn checked_record_length(id: u8, raw: u16) -> MpegPsFormatResult<u16> {
    let len = usize::from(raw);
    match id {
        stream_id::SYSTEM_HEADER => {
            let bounds = len.checked_sub(SYSTEM_HEADER_FIXED_LEN).ok_or(
                MpegPsFormatError::InvalidLength {
                    field: "system_header.header_length",
                    len,
                },
            )?;
            let remaining = bounds % STREAM_BOUND_LEN;
            if remaining != 0 {
                return Err(MpegPsFormatError::TrailingBytes {
                    field: "system_header",
                    remaining,
                });
            }
        }
        stream_id::PROGRAM_STREAM_MAP => check_map_length(len)?,
        stream_id if len == 0 => return Err(MpegPsFormatError::UnboundedPesLength { stream_id }),
        stream_id if stream_id::has_optional_pes_header(stream_id) && len < PES_HEADER_LEN => {
            return Err(MpegPsFormatError::InvalidLength {
                field: "pes_packet_length",
                len,
            });
        }
        _ => {}
    }
    Ok(raw)
}

/// ISO/IEC 13818-1 stream types and private assignments including GB/T 28181-2022 Annex C.1.
pub mod stream_type {
    pub use mpeg2_formats::stream_type::{
        AAC_ADTS, AVC as H264, HEVC, MPEG1_AUDIO as MP3_11172, MPEG2_AUDIO as MP3_13818,
        MPEG2_VIDEO, MPEG4_VIDEO,
    };
    pub const SVAC_VIDEO: u8 = 0x80;
    pub const AC3: u8 = 0x81;
    pub const G711A: u8 = 0x90;
    pub const G711U: u8 = 0x91;
    pub const G722_1: u8 = 0x92;
    pub const G723_1: u8 = 0x93;
    pub const G729: u8 = 0x99;
    pub const SVAC_AUDIO: u8 = 0x9B;
}

use wire_codec::crc::{crc32_mpeg2, crc32_mpeg2_chunks};

/// 6-byte ISO/IEC 13818-1 System Clock Reference.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "scr_clock", spec = media_standards::ISO_13818_1_2019, syntax = "2.5.3.3")]
#[wire_scope(fields, doc = "Packed 48-bit system clock reference bitfields.")]
#[wire_transient(
    prefix,
    domain = Fixed,
    doc = "Fixed two-bit 01 prefix identifying MPEG-2 pack headers."
)]
#[wire_transient(
    base_32_30,
    domain = Numeric,
    doc = "Most-significant bits 32..30 of the 90 kHz SCR base."
)]
#[wire_transient(marker_1, domain = Fixed, doc = "Fixed marker bit equal to 1.")]
#[wire_transient(base_29_15, domain = Numeric, doc = "Middle bits 29..15 of the 90 kHz SCR base.")]
#[wire_transient(marker_2, domain = Fixed, doc = "Fixed marker bit equal to 1.")]
#[wire_transient(
    base_14_0,
    domain = Numeric,
    doc = "Least-significant bits 14..0 of the 90 kHz SCR base."
)]
#[wire_transient(marker_3, domain = Fixed, doc = "Fixed marker bit equal to 1.")]
#[wire_transient(marker_4, domain = Fixed, doc = "Fixed trailing marker bit equal to 1.")]
pub struct ScrClock {
    /// Thirty-three-bit 90 kHz system clock reference base.
    #[wire(domain = Numeric, unit = "90kHz")]
    base: u64,
    /// Nine-bit 27 MHz system clock reference extension modulo 300.
    #[wire(domain = Numeric, unit = "27MHz_mod_300")]
    extension: u16,
}

impl ScrClock {
    pub const LEN: usize = 6;

    pub fn try_new(base: u64, extension: u16) -> MpegPsFormatResult<Self> {
        if base > TIMESTAMP_33_MAX {
            return Err(MpegPsFormatError::InvalidValue {
                field: "scr.base",
                value: base,
            });
        }
        Ok(Self {
            base,
            extension: Self::check_extension(extension)?,
        })
    }

    fn check_extension(value: u16) -> MpegPsFormatResult<u16> {
        (value < SCR_TICKS_PER_BASE)
            .then_some(value)
            .ok_or(MpegPsFormatError::InvalidValue {
                field: "scr.extension",
                value: u64::from(value),
            })
    }

    pub const fn base(self) -> u64 {
        self.base
    }
    pub const fn extension(self) -> u16 {
        self.extension
    }
    pub const fn to_27mhz(self) -> u64 {
        self.base * SCR_TICKS_PER_BASE as u64 + self.extension as u64
    }
}

impl WireInspect for ScrClock {
    type Error = MpegPsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> MpegPsFormatResult<Self> {
        let f = &Self::F;
        c.msb_fields::<6, _, _, MpegPsFormatError, _>(f.fields, |b| {
            b.try_map_bits(f.prefix, 2, |v| {
                (v == 0b01)
                    .then_some(())
                    .ok_or(MpegPsFormatError::InvalidMarker {
                        field: "scr.prefix",
                        value: v as u8,
                    })
            })?;
            let hi = b.bits(f.base_32_30, 3)?;
            b.try_map_bits(f.marker_1, 1, |v| {
                (v == 1)
                    .then_some(())
                    .ok_or(MpegPsFormatError::InvalidMarker {
                        field: "scr.marker_1",
                        value: v as u8,
                    })
            })?;
            let mid = b.bits(f.base_29_15, 15)?;
            b.try_map_bits(f.marker_2, 1, |v| {
                (v == 1)
                    .then_some(())
                    .ok_or(MpegPsFormatError::InvalidMarker {
                        field: "scr.marker_2",
                        value: v as u8,
                    })
            })?;
            let lo = b.bits(f.base_14_0, 15)?;
            b.try_map_bits(f.marker_3, 1, |v| {
                (v == 1)
                    .then_some(())
                    .ok_or(MpegPsFormatError::InvalidMarker {
                        field: "scr.marker_3",
                        value: v as u8,
                    })
            })?;
            let ext = b.try_map_bits(f.extension, 9, |v| Self::check_extension(v as u16))?;
            b.try_map_bits(f.marker_4, 1, |v| {
                (v == 1)
                    .then_some(())
                    .ok_or(MpegPsFormatError::InvalidMarker {
                        field: "scr.marker_4",
                        value: v as u8,
                    })
            })?;
            Ok(Self {
                base: (hi << 30) | (mid << 15) | lo,
                extension: ext,
            })
        })
    }
}

impl WireDecode for ScrClock {
    type Error = MpegPsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MpegPsFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ScrClock {
    type Error = MpegPsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> MpegPsFormatResult<()> {
        let base = self.base;
        let ext = self.extension;
        let hi = (base >> 30) & 0x07;
        let mid = (base >> 15) & 0x7FFF;
        let lo = base & 0x7FFF;
        let packed = (0b01u64 << 46)
            | (hi << 43)
            | (1u64 << 42)
            | (mid << 27)
            | (1u64 << 26)
            | (lo << 11)
            | (1u64 << 10)
            | (u64::from(ext) << 1)
            | 1u64;
        writer.write_slice(&packed.to_be_bytes()[2..8]);
        Ok(())
    }
}

/// ISO/IEC 13818-1 MPEG-2 Program Stream Pack Header (`0x000001BA`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ps_pack_header", spec = media_standards::ISO_13818_1_2019, syntax = "2.5.3.3")]
#[wire_transient(start_code, domain = Fixed, doc = "Four-byte pack start code 0x000001BA.")]
#[wire_transient(rate_bits, domain = Structure, doc = "Packed 24-bit program mux rate and marker field.")]
#[wire_transient(marker_1, domain = Fixed, doc = "Fixed marker bit equal to 1.")]
#[wire_transient(marker_2, domain = Fixed, doc = "Fixed marker bit equal to 1.")]
#[wire_transient(
    stuffing_flags,
    domain = Structure,
    doc = "Reserved bits and three-bit pack stuffing length byte."
)]
#[wire_transient(reserved, domain = Reserved, doc = "Five reserved bits set to 1.")]
#[wire_transient(stuffing_bytes, domain = Reserved, doc = "Trailing pack stuffing octets.")]
pub struct PsPackHeader {
    /// System clock reference field carried in the pack header.
    #[wire(domain = Structure)]
    pub scr: ScrClock,
    /// Program multiplexing rate in units of 50 bytes per second (400 bps).
    #[wire(domain = Numeric, unit = "400bps")]
    program_mux_rate: u32,
    /// Number of stuffing bytes following the pack header flags byte.
    #[wire(domain = Numeric)]
    pack_stuffing_length: u8,
}

impl PsPackHeader {
    pub const START_CODE: [u8; 4] = [0, 0, 1, stream_id::PACK_HEADER];
    const FIXED_LEN: usize = Self::START_CODE.len() + ScrClock::LEN + 4;

    pub fn try_new(
        scr: ScrClock,
        program_mux_rate: u32,
        pack_stuffing_length: u8,
    ) -> MpegPsFormatResult<Self> {
        if pack_stuffing_length > MAX_PACK_STUFFING {
            return Err(MpegPsFormatError::InvalidLength {
                field: "pack_stuffing_length",
                len: usize::from(pack_stuffing_length),
            });
        }
        Ok(Self {
            scr,
            program_mux_rate: Self::check_rate(program_mux_rate)?,
            pack_stuffing_length,
        })
    }

    pub const fn program_mux_rate(&self) -> u32 {
        self.program_mux_rate
    }
    pub const fn pack_stuffing_length(&self) -> u8 {
        self.pack_stuffing_length
    }

    fn check_rate(value: u32) -> MpegPsFormatResult<u32> {
        (1..=MAX_PROGRAM_MUX_RATE)
            .contains(&value)
            .then_some(value)
            .ok_or(MpegPsFormatError::InvalidValue {
                field: "program_mux_rate",
                value: u64::from(value),
            })
    }

    fn decode_fields<C: ByteCursor>(c: &mut C) -> MpegPsFormatResult<Self> {
        let f = &Self::F;
        let sc = c.bytes(f.start_code, 4)?;
        if sc.as_ref() != Self::START_CODE {
            return Err(MpegPsFormatError::UnexpectedStreamId {
                stream_id: sc.get(3).copied().unwrap_or(0),
            });
        }
        let scr = ScrClock::decode_wire(c)?;
        let program_mux_rate = c.msb_fields::<3, _, _, MpegPsFormatError, _>(f.rate_bits, |b| {
            let rate = b.try_map_bits(f.program_mux_rate, 22, |v| Self::check_rate(v as u32))?;
            b.try_map_bits(f.marker_1, 1, |v| {
                (v == 1)
                    .then_some(())
                    .ok_or(MpegPsFormatError::InvalidMarker {
                        field: "pack.marker_1",
                        value: v as u8,
                    })
            })?;
            b.try_map_bits(f.marker_2, 1, |v| {
                (v == 1)
                    .then_some(())
                    .ok_or(MpegPsFormatError::InvalidMarker {
                        field: "pack.marker_2",
                        value: v as u8,
                    })
            })?;
            Ok(rate)
        })?;
        let pack_stuffing_length =
            c.msb_fields::<1, _, _, MpegPsFormatError, _>(f.stuffing_flags, |b| {
                b.u8_bits(f.reserved, 5)?;
                Ok(b.u8_bits(f.pack_stuffing_length, 3)?)
            })?;
        Ok(Self {
            scr,
            program_mux_rate,
            pack_stuffing_length,
        })
    }
}

impl WireInspect for PsPackHeader {
    type Error = MpegPsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> MpegPsFormatResult<Self> {
        let pack = Self::decode_fields(c)?;
        if pack.pack_stuffing_length > 0 {
            c.bytes(
                Self::F.stuffing_bytes,
                usize::from(pack.pack_stuffing_length),
            )?;
        }
        Ok(pack)
    }
}

impl WireDecode for PsPackHeader {
    type Error = MpegPsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MpegPsFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for PsPackHeader {
    type Error = MpegPsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> MpegPsFormatResult<()> {
        writer.transaction(|w| {
            w.write_slice(&Self::START_CODE);
            self.scr.encode(w)?;
            let rate = self.program_mux_rate;
            let rate_bytes = (rate << 2) | 0b11;
            w.write_slice(&rate_bytes.to_be_bytes()[1..4]);
            w.write_u8(0xF8 | self.pack_stuffing_length);
            for _ in 0..self.pack_stuffing_length {
                w.write_u8(0xFF);
            }
            Ok(())
        })
    }
}

wire_codec::value_table! {
    BufferBoundScale, "mpegps.buffer_bound_scale", media_standards::ISO_13818_1_2019, "2.5.3.6",
    [
        (Exact(0), Assigned, "128 bytes", "Each unit of the buffer size bound represents 128 bytes."),
        (Exact(1), Assigned, "1024 bytes", "Each unit of the buffer size bound represents 1024 bytes."),
    ]
}

/// One P-STD stream buffer bound entry inside [`PsSystemHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ps_stream_bound", version = 2, spec = media_standards::ISO_13818_1_2019, syntax = "2.5.3.5")]
#[wire_scope(extension, doc = "Extended selector word preceding the buffer bound.")]
#[wire_transient(extension_marker, domain = Fixed, doc = "Fixed 11 prefix of the extended selector.")]
#[wire_transient(extension_zeros, domain = Fixed, doc = "Seven zero bits preceding the extension ID.")]
#[wire_transient(extension_suffix, domain = Fixed, doc = "Fixed 0xB6 byte following the extended selector.")]
#[wire_scope(flags, doc = "Packed P-STD buffer bound scale and size word.")]
#[wire_transient(marker, domain = Fixed, doc = "Fixed two-bit 11 marker prefix.")]
pub struct PsStreamBound {
    /// PES stream ID or system-header selector for a group of streams or an extended ID.
    #[wire(values = mpeg2_formats::SystemStreamId)]
    pub stream_id: u8,
    /// Seven-bit identity of the extended stream selected by 0xB7.
    #[wire(values = mpeg2_formats::StreamIdExtension, semantics = "2.5.3.6")]
    pub stream_id_extension: Option<u8>,
    /// Scale multiplier selector (0 for 128 bytes, 1 for 1024 bytes).
    #[wire(values = BufferBoundScale)]
    pub buffer_bound_scale: bool,
    /// Thirteen-bit P-STD buffer size bound in scaled units.
    #[wire(domain = Numeric)]
    pub buffer_size_bound: u16,
}

impl PsStreamBound {
    fn check_id(id: u8) -> MpegPsFormatResult<u8> {
        match id {
            stream_id::SYSTEM_EXTENSION
            | stream_id::SYSTEM_ALL_AUDIO
            | stream_id::SYSTEM_ALL_VIDEO
            | stream_id::PROGRAM_STREAM_MAP.. => Ok(id),
            stream_id => Err(MpegPsFormatError::UnexpectedStreamId { stream_id }),
        }
    }

    fn decode_bound<C: ByteCursor>(c: &mut C) -> MpegPsFormatResult<Self> {
        let f = &Self::F;
        let stream_id = c.try_map_u8(f.stream_id, Self::check_id)?;
        let stream_id_extension = if stream_id == stream_id::SYSTEM_EXTENSION {
            let id = c.msb_fields::<2, _, _, MpegPsFormatError, _>(f.extension, |b| {
                b.try_map_bits(f.extension_marker, 2, |v| {
                    expect_literal("sys.extension_marker", v as u8, STREAM_BOUND_MARKER)
                })?;
                b.try_map_bits(f.extension_zeros, 7, |v| {
                    expect_literal("sys.extension_zeros", v as u8, 0)
                })?;
                Ok(b.u8_bits(f.stream_id_extension, STREAM_ID_EXTENSION_BITS)?)
            })?;
            c.try_map_u8(f.extension_suffix, |v| {
                expect_literal("sys.extension_suffix", v, STREAM_BOUND_EXTENSION_SUFFIX)
            })?;
            Some(id)
        } else {
            None
        };
        let (buffer_bound_scale, buffer_size_bound) = c
            .msb_fields::<2, _, _, MpegPsFormatError, _>(f.flags, |b| {
                b.try_map_bits(f.marker, 2, |v| {
                    (v == u64::from(STREAM_BOUND_MARKER)).then_some(()).ok_or(
                        MpegPsFormatError::InvalidMarker {
                            field: "sys.bound_marker",
                            value: v as u8,
                        },
                    )
                })?;
                Ok((
                    b.bit(f.buffer_bound_scale)?,
                    b.u16_bits(f.buffer_size_bound, 13)?,
                ))
            })?;
        Ok(Self {
            stream_id,
            stream_id_extension,
            buffer_bound_scale,
            buffer_size_bound,
        })
    }

    fn write_bound(&self, w: &mut ByteWriter<'_>) -> MpegPsFormatResult<()> {
        Self::check_id(self.stream_id)?;
        check_stream_extension(
            "sys.stream_id_extension",
            self.stream_id,
            self.stream_id == stream_id::SYSTEM_EXTENSION,
            self.stream_id_extension,
        )?;
        if self.buffer_size_bound > MAX_BUFFER_SIZE_BOUND {
            return Err(MpegPsFormatError::InvalidValue {
                field: "sys.buffer_size_bound",
                value: self.buffer_size_bound.into(),
            });
        }
        w.write_u8(self.stream_id);
        let marker = u16::from(STREAM_BOUND_MARKER) << 14;
        if let Some(id) = self.stream_id_extension {
            w.write_u16_be(marker | u16::from(id));
            w.write_u8(STREAM_BOUND_EXTENSION_SUFFIX);
        }
        w.write_u16_be(
            marker | (u16::from(self.buffer_bound_scale) << 13) | self.buffer_size_bound,
        );
        Ok(())
    }
}

/// ISO/IEC 13818-1 System Header (`0x000001BB`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ps_system_header", spec = media_standards::ISO_13818_1_2019, syntax = "2.5.3.5")]
#[wire_scope(body, doc = "Bounded system header payload after header_length.")]
#[wire_transient(start_code, domain = Fixed, doc = "Four-byte system header start code 0x000001BB.")]
#[wire_transient(rate_bits, domain = Structure, doc = "Packed 24-bit rate bound and marker field.")]
#[wire_transient(
    audio_video_flags,
    domain = Structure,
    doc = "Packed audio bound, fixed, and CSPS flags byte."
)]
#[wire_transient(
    video_packet_flags,
    domain = Structure,
    doc = "Audio and video lock flags, marker bit and video stream bound."
)]
#[wire_transient(marker_1, domain = Fixed, doc = "Fixed marker bit equal to 1.")]
#[wire_transient(marker_2, domain = Fixed, doc = "Fixed marker bit equal to 1.")]
#[wire_transient(marker_3, domain = Fixed, doc = "Fixed marker bit equal to 1.")]
#[wire_transient(
    reserved_byte,
    domain = Structure,
    doc = "Packet rate restriction flag followed by seven reserved bits."
)]
#[wire_transient(
    reserved_bits,
    domain = Reserved,
    doc = "Reserved seven bits in the packet rate restriction byte."
)]
pub struct PsSystemHeader {
    /// Number of bytes in the system header immediately following this field.
    #[wire(domain = Numeric)]
    pub header_length: u16,
    /// Upper bound on program_mux_rate in units of 50 bytes per second.
    #[wire(domain = Numeric)]
    pub rate_bound: u32,
    /// Maximum number of active audio streams.
    #[wire(domain = Numeric)]
    pub audio_bound: u8,
    /// Set when the program multiplex rate remains constant throughout the program stream.
    #[wire(domain = Flag)]
    pub fixed_flag: bool,
    /// Set when the stream satisfies the constrained system parameter stream limits.
    #[wire(domain = Flag)]
    pub csps_flag: bool,
    /// Flag indicating audio clock lock to system clock.
    #[wire(domain = Flag)]
    pub system_audio_lock_flag: bool,
    /// Flag indicating video clock lock to system clock.
    #[wire(domain = Flag)]
    pub system_video_lock_flag: bool,
    /// Maximum number of active video streams.
    #[wire(domain = Numeric)]
    pub video_bound: u8,
    /// With CSPS set, one selects equation 2-27 and zero selects 2-28. Otherwise undefined.
    #[wire(domain = Flag, constraint = "2.7.9")]
    pub packet_rate_restriction_flag: bool,
    /// List of per-stream P-STD buffer size bound entries.
    #[wire(domain = Structure)]
    pub stream_bounds: Vec<PsStreamBound>,
}

impl WireInspect for PsSystemHeader {
    type Error = MpegPsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> MpegPsFormatResult<Self> {
        let f = &Self::F;
        let sc = c.bytes(f.start_code, 4)?;
        if sc.as_ref() != [0x00, 0x00, 0x01, stream_id::SYSTEM_HEADER] {
            return Err(MpegPsFormatError::UnexpectedStreamId {
                stream_id: sc.get(3).copied().unwrap_or(0),
            });
        }
        let header_length = c.try_map_u16_be(f.header_length, |len| {
            checked_record_length(stream_id::SYSTEM_HEADER, len)
        })?;
        c.sub_bytes(f.body, usize::from(header_length), |sub| {
            let rate_bound = sub.msb_fields::<3, _, _, MpegPsFormatError, _>(f.rate_bits, |b| {
                b.try_map_bits(f.marker_1, 1, |v| {
                    (v == 1)
                        .then_some(())
                        .ok_or(MpegPsFormatError::InvalidMarker {
                            field: "sys.marker_1",
                            value: v as u8,
                        })
                })?;
                let rate = b.u32_bits(f.rate_bound, 22)?;
                b.try_map_bits(f.marker_2, 1, |v| {
                    (v == 1)
                        .then_some(())
                        .ok_or(MpegPsFormatError::InvalidMarker {
                            field: "sys.marker_2",
                            value: v as u8,
                        })
                })?;
                Ok(rate)
            })?;
            let (audio_bound, fixed_flag, csps_flag) = sub
                .msb_fields::<1, _, _, MpegPsFormatError, _>(f.audio_video_flags, |b| {
                    Ok((
                        b.u8_bits(f.audio_bound, 6)?,
                        b.bit(f.fixed_flag)?,
                        b.bit(f.csps_flag)?,
                    ))
                })?;
            let (system_audio_lock_flag, system_video_lock_flag, video_bound) =
                sub.msb_fields::<1, _, _, MpegPsFormatError, _>(f.video_packet_flags, |b| {
                    let al = b.bit(f.system_audio_lock_flag)?;
                    let vl = b.bit(f.system_video_lock_flag)?;
                    b.try_map_bits(f.marker_3, 1, |v| {
                        (v == 1)
                            .then_some(())
                            .ok_or(MpegPsFormatError::InvalidMarker {
                                field: "sys.marker_3",
                                value: v as u8,
                            })
                    })?;
                    Ok((al, vl, b.u8_bits(f.video_bound, 5)?))
                })?;
            let packet_rate_restriction_flag =
                sub.msb_fields::<1, _, _, MpegPsFormatError, _>(f.reserved_byte, |b| {
                    let flag = b.bit(f.packet_rate_restriction_flag)?;
                    let _ = b.u8_bits(f.reserved_bits, 7)?;
                    Ok(flag)
                })?;
            let mut stream_bounds = Vec::new();
            let mut idx = 0u32;
            while sub.remaining() != 0 {
                let entry = sub.scope_indexed(f.stream_bounds, idx, PsStreamBound::decode_bound)?;
                stream_bounds.push(entry);
                idx = idx.saturating_add(1);
            }
            Ok(Self {
                header_length,
                rate_bound,
                audio_bound,
                fixed_flag,
                csps_flag,
                system_audio_lock_flag,
                system_video_lock_flag,
                video_bound,
                packet_rate_restriction_flag,
                stream_bounds,
            })
        })
    }
}

impl WireDecode for PsSystemHeader {
    type Error = MpegPsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MpegPsFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for PsSystemHeader {
    type Error = MpegPsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> MpegPsFormatResult<()> {
        let len = SYSTEM_HEADER_FIXED_LEN
            + self
                .stream_bounds
                .iter()
                .map(|b| STREAM_BOUND_LEN * (1 + usize::from(b.stream_id_extension.is_some())))
                .sum::<usize>();
        let header_length = u16::try_from(len).map_err(|_| MpegPsFormatError::InvalidLength {
            field: "system_header.header_length",
            len,
        })?;
        writer.transaction(|w| {
            w.write_slice(&[0x00, 0x00, 0x01, stream_id::SYSTEM_HEADER]);
            w.write_u16_be(header_length);
            let rb = (1u32 << 23) | ((self.rate_bound & 0x3F_FFFF) << 1) | 1;
            w.write_slice(&rb.to_be_bytes()[1..4]);
            w.write_u8(
                ((self.audio_bound & 0x3F) << 2)
                    | (u8::from(self.fixed_flag) << 1)
                    | u8::from(self.csps_flag),
            );
            w.write_u8(
                (u8::from(self.system_audio_lock_flag) << 7)
                    | (u8::from(self.system_video_lock_flag) << 6)
                    | 0x20
                    | (self.video_bound & 0x1F),
            );
            w.write_u8(if self.packet_rate_restriction_flag {
                0xFF
            } else {
                0x7F
            });
            for bound in &self.stream_bounds {
                bound.write_bound(w)?;
            }
            Ok(())
        })
    }
}

// The private values below have a registered meaning only within GB/T 28181.
// Keep both the profile qualification and the private status in an arbitrary PS.
struct PsmStreamType;

impl InspectValues for PsmStreamType {
    const TABLE: &'static ValueTable = {
        const MPEG: &ValueTable = mpeg2_formats::StreamType::TABLE;
        const USER: ValueInfo = *MPEG.entries().last().unwrap();
        const GB: &[wire_codec::SpecRef] =
            &[media_standards::GB_T_28181_2022.reference(RefRole::ValueTable, Some("Annex C.1"))];
        const PROHIBITION: &[wire_codec::SpecRef] =
            &[media_standards::ISO_13818_1_2019.reference(RefRole::Constraint, Some("2.5.4.2"))];

        const fn gb(code: u8, label: &'static str) -> ValueInfo {
            ValueInfo {
                key: ValueKey::Exact(code as u64),
                label,
                summary: Some(
                    "GB/T 28181 defines this private stream type for video surveillance. Other profiles can reuse it.",
                ),
                refs: GB,
                ..USER
            }
        }
        const PRIVATE: &[ValueInfo] = &[
            gb(stream_type::SVAC_VIDEO, "GB/T 28181 SVAC video"),
            ValueInfo {
                key: ValueKey::Range(0x81, 0x8f),
                ..USER
            },
            gb(stream_type::G711A, "GB/T 28181 G.711 A-law"),
            gb(stream_type::G711U, "GB/T 28181 G.711 μ-law"),
            gb(stream_type::G722_1, "GB/T 28181 G.722.1"),
            gb(stream_type::G723_1, "GB/T 28181 G.723.1"),
            ValueInfo {
                key: ValueKey::Range(0x94, 0x98),
                ..USER
            },
            gb(stream_type::G729, "GB/T 28181 G.729"),
            ValueInfo {
                key: ValueKey::Exact(0x9a),
                ..USER
            },
            gb(stream_type::SVAC_AUDIO, "GB/T 28181 SVAC audio"),
            ValueInfo {
                key: ValueKey::Range(0x9c, 0xff),
                ..USER
            },
        ];
        const N: usize = MPEG.entries().len() - 1 + PRIVATE.len();
        const ROWS: [ValueInfo; N] = {
            let mut rows = mpeg2_formats::with_private_assignments::<N>(MPEG, PRIVATE);
            let sections = &mut rows[mpeg2_formats::stream_type::PRIVATE_SECTIONS as usize];
            assert!(matches!(sections.key, ValueKey::Exact(0x05)));
            sections.status = ValueStatus::Forbidden;
            sections.summary = Some(
                "Program stream maps can only identify PES streams. Private sections are prohibited.",
            );
            sections.refs = PROHIBITION;
            rows
        };
        &ValueTable::new("mpegps.stream_type", MPEG.refs, &ROWS)
    };
}

/// Elementary stream descriptor entry inside [`ProgramStreamMap`].
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "psm_stream_entry", version = 2, spec = media_standards::ISO_13818_1_2019, syntax = "2.5.4.1")]
#[wire_scope(
    info,
    doc = "Bounded elementary stream information, including any extension selector."
)]
#[wire_transient(pseudo_descriptor_tag, domain = Fixed, doc = "Fixed tag 0x01 introducing the extended stream identity.")]
#[wire_transient(pseudo_descriptor_length, domain = Fixed, doc = "Fixed one-byte pseudo-descriptor payload length.")]
#[wire_scope(
    extension,
    doc = "Marker and seven-bit elementary stream ID extension."
)]
#[wire_transient(marker, domain = Fixed, doc = "Fixed one bit preceding the extended stream ID.")]
pub struct PsmStreamEntry {
    /// Stream type of a PES-carried element. Private values depend on the enclosing system.
    #[wire(values = PsmStreamType, constraint = "2.5.4.2",
        note = "Program stream maps prohibit the private sections code 0x05.")]
    pub stream_type: u8,
    /// Eight-bit elementary stream identifier within the program stream.
    #[wire(values = mpeg2_formats::PesStreamId)]
    pub elementary_stream_id: u8,
    /// Byte length of the descriptor loop including any three-byte pseudo-descriptor.
    #[wire(domain = Numeric)]
    pub es_info_length: u16,
    /// Seven-bit identifier for 0xFD when single_extension_stream_flag is clear.
    #[wire(values = mpeg2_formats::StreamIdExtension, semantics = "2.5.4.2")]
    pub elementary_stream_id_extension: Option<u8>,
    /// Raw elementary stream descriptors after any extended stream identity.
    #[wire(domain = Opaque)]
    pub es_info: Bytes,
}

impl PsmStreamEntry {
    fn check_id(id: u8, single: bool, previous: &[Self]) -> MpegPsFormatResult<u8> {
        if single
            && id == stream_id::EXTENDED_STREAM_ID
            && previous.iter().any(|e| e.elementary_stream_id == id)
        {
            return Err(MpegPsFormatError::UnexpectedStreamId { stream_id: id });
        }
        Ok(id)
    }

    fn needs_extension(id: u8, single: bool) -> bool {
        id == stream_id::EXTENDED_STREAM_ID && !single
    }

    fn decode_entry<C: ByteCursor>(
        c: &mut C,
        single: bool,
        previous: &[Self],
    ) -> MpegPsFormatResult<Self> {
        let f = &Self::F;
        let stream_type = c.u8(f.stream_type)?;
        let elementary_stream_id = c.try_map_u8(f.elementary_stream_id, |id| {
            Self::check_id(id, single, previous)
        })?;
        let extended = Self::needs_extension(elementary_stream_id, single);
        let (es_info_length, elementary_stream_id_extension, es_info) = c.try_length_prefixed(
            f.es_info_length,
            LengthPrefix::U16Be,
            f.info,
            |len| {
                if extended && len < PSEUDO_DESCRIPTOR_TOTAL_LEN {
                    return Err(MpegPsFormatError::InvalidLength {
                        field: "psm.es_info_length",
                        len,
                    });
                }
                Ok(())
            },
            |info| {
                let len = info.remaining() as u16;
                let extension = if extended {
                    info.try_map_u8(f.pseudo_descriptor_tag, |v| {
                        expect_literal("psm.pseudo_descriptor_tag", v, PSEUDO_DESCRIPTOR_TAG)
                    })?;
                    info.try_map_u8(f.pseudo_descriptor_length, |v| {
                        expect_literal(
                            "psm.pseudo_descriptor_length",
                            v,
                            PSEUDO_DESCRIPTOR_PAYLOAD_LEN,
                        )
                    })?;
                    Some(
                        info.msb_fields::<1, _, _, MpegPsFormatError, _>(f.extension, |b| {
                            b.try_map_bits(f.marker, 1, |v| {
                                (v == 1)
                                    .then_some(())
                                    .ok_or(MpegPsFormatError::InvalidMarker {
                                        field: "psm.extension_marker",
                                        value: v as u8,
                                    })
                            })?;
                            Ok(b.u8_bits(
                                f.elementary_stream_id_extension,
                                STREAM_ID_EXTENSION_BITS,
                            )?)
                        })?,
                    )
                } else {
                    None
                };
                let descriptors = if info.has_remaining() {
                    info.remaining_bytes(f.es_info)
                } else {
                    Bytes::new()
                };
                Ok((len, extension, descriptors))
            },
        )?;
        Ok(Self {
            stream_type,
            elementary_stream_id,
            es_info_length,
            elementary_stream_id_extension,
            es_info,
        })
    }

    fn info_len(&self) -> usize {
        self.es_info.len()
            + usize::from(self.elementary_stream_id_extension.is_some())
                * PSEUDO_DESCRIPTOR_TOTAL_LEN
    }

    fn write_entry(
        &self,
        w: &mut ByteWriter<'_>,
        single: bool,
        previous: &[Self],
    ) -> MpegPsFormatResult<()> {
        let id = Self::check_id(self.elementary_stream_id, single, previous)?;
        check_stream_extension(
            "psm.elementary_stream_id_extension",
            id,
            Self::needs_extension(id, single),
            self.elementary_stream_id_extension,
        )?;
        w.write_u8(self.stream_type);
        w.write_u8(id);
        // The enclosing map has already been checked against MAX_PSM_LENGTH.
        w.write_u16_be(self.info_len() as u16);
        if let Some(extension) = self.elementary_stream_id_extension {
            w.write_u8(PSEUDO_DESCRIPTOR_TAG);
            w.write_u8(PSEUDO_DESCRIPTOR_PAYLOAD_LEN);
            w.write_u8((1 << STREAM_ID_EXTENSION_BITS) | extension);
        }
        w.write_slice(&self.es_info);
        Ok(())
    }
}

/// ISO/IEC 13818-1 Program Stream Map (`0x000001BC`) with MPEG-2 CRC-32.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "program_stream_map", version = 2, spec = media_standards::ISO_13818_1_2019, syntax = "2.5.4.1")]
#[wire_scope(body, doc = "Bounded Program Stream Map payload after map_length.")]
#[wire_scope(
    elementary_stream_map,
    doc = "Bounded elementary stream descriptor map."
)]
#[wire_transient(
    start_code,
    domain = Fixed,
    doc = "Four-byte Program Stream Map start code 0x000001BC."
)]
#[wire_scope(
    flags,
    doc = "Current/next indicator, extension flag, version, reserved bits and marker."
)]
#[wire_transient(reserved_1, domain = Reserved, doc = "One reserved bit set to 1.")]
#[wire_transient(reserved_2, domain = Reserved, doc = "Seven reserved bits set to 1.")]
#[wire_transient(marker, domain = Fixed, doc = "Fixed marker bit equal to 1.")]
pub struct ProgramStreamMap {
    /// Number of bytes in the Program Stream Map immediately following this field.
    #[wire(domain = Numeric)]
    pub map_length: u16,
    /// Set for the current map, clear for the next applicable map.
    #[wire(domain = Flag)]
    pub current_next_indicator: bool,
    /// When set, at most one 0xFD stream is present and its identity is carried in PES headers.
    #[wire(domain = Flag, semantics = "2.5.4.2")]
    pub single_extension_stream_flag: bool,
    /// Five-bit version number incremented on map updates.
    #[wire(domain = Numeric)]
    pub psm_version: u8,
    /// Byte length of program_stream_info descriptors.
    #[wire(domain = Numeric)]
    pub program_stream_info_length: u16,
    /// Raw program-level descriptor bytes.
    #[wire(domain = Opaque)]
    pub program_stream_info: Bytes,
    /// Byte length of the elementary stream map loop.
    #[wire(domain = Numeric)]
    pub elementary_stream_map_length: u16,
    /// Elementary stream declarations mapped by stream_id and stream_type.
    #[wire(domain = Structure)]
    pub elementary_streams: Vec<PsmStreamEntry>,
    /// MPEG-2 CRC-32 checksum covering the map bytes preceding this field.
    #[wire(domain = Bytes)]
    pub crc32: u32,
}

impl ProgramStreamMap {
    pub fn with_streams(psm_version: u8, streams: Vec<(u8, u8)>) -> MpegPsFormatResult<Self> {
        let elementary_streams: Vec<PsmStreamEntry> = streams
            .into_iter()
            .map(|(stream_type, elementary_stream_id)| PsmStreamEntry {
                stream_type,
                elementary_stream_id,
                es_info_length: 0,
                elementary_stream_id_extension: None,
                es_info: Bytes::new(),
            })
            .collect();
        let es_map_len = elementary_streams.len() * PSM_ENTRY_HEADER_LEN;
        let map_len = MIN_PSM_LENGTH + es_map_len;
        check_map_length(map_len)?;
        let mut psm = Self {
            map_length: map_len as u16,
            current_next_indicator: true,
            single_extension_stream_flag: true,
            psm_version,
            program_stream_info_length: 0,
            program_stream_info: Bytes::new(),
            elementary_stream_map_length: es_map_len as u16,
            elementary_streams,
            crc32: 0,
        };
        let encoded = psm.encode_to_vec()?;
        psm.crc32 = u32::from_be_bytes(encoded[encoded.len() - 4..].try_into().unwrap());
        Ok(psm)
    }

    /// Look up an unqualified ID. A 0xFD entry with an explicit extension requires that identity.
    pub fn lookup_stream_type(&self, elem_id: u8) -> Option<u8> {
        self.lookup_entry(elem_id, None)
    }

    /// Look up only a stream explicitly identified by the map's pseudo-descriptor.
    pub fn lookup_extended_stream_type(&self, extension: u8) -> Option<u8> {
        self.lookup_entry(stream_id::EXTENDED_STREAM_ID, Some(extension))
    }

    fn lookup_entry(&self, elem_id: u8, extension: Option<u8>) -> Option<u8> {
        self.elementary_streams
            .iter()
            .find(|s| {
                s.elementary_stream_id == elem_id && s.elementary_stream_id_extension == extension
            })
            .map(|s| s.stream_type)
    }
}

impl WireInspect for ProgramStreamMap {
    type Error = MpegPsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> MpegPsFormatResult<Self> {
        let f = &Self::F;
        let sc = c.bytes(f.start_code, 4)?;
        if sc.as_ref() != [0x00, 0x00, 0x01, stream_id::PROGRAM_STREAM_MAP] {
            return Err(MpegPsFormatError::UnexpectedStreamId {
                stream_id: sc.get(3).copied().unwrap_or(0),
            });
        }
        let map_length = c.try_map_u16_be(f.map_length, |len| {
            checked_record_length(stream_id::PROGRAM_STREAM_MAP, len)
        })?;
        let len = usize::from(map_length);
        // Snapshot the full section bytes for MPEG-2 CRC-32 validation over header + body + CRC.
        if c.remaining() < len {
            return Err(wire_codec::WireCodecError::UnexpectedEof {
                needed: len,
                remaining: c.remaining(),
                unit: "bytes",
                origin: yams_diagnostics::SourceLocation::caller(),
            }
            .into());
        }
        let mut section = vec![0u8; len];
        let copied = c.peek_up_to(&mut section);
        debug_assert_eq!(copied, len);
        let computed = crc32_mpeg2_chunks(&[
            &sc,
            &map_length.to_be_bytes(),
            &section[..len - size_of::<u32>()],
        ]);

        c.sub_bytes(f.body, len, |sub| {
            let (current_next_indicator, single_extension_stream_flag, psm_version) =
                sub.msb_fields::<2, _, _, MpegPsFormatError, _>(f.flags, |b| {
                    let cni = b.bit(f.current_next_indicator)?;
                    let single = b.bit(f.single_extension_stream_flag)?;
                    b.bit(f.reserved_1)?;
                    let ver = b.u8_bits(f.psm_version, 5)?;
                    b.u8_bits(f.reserved_2, 7)?;
                    b.try_map_bits(f.marker, 1, |v| {
                        (v == 1)
                            .then_some(())
                            .ok_or(MpegPsFormatError::InvalidMarker {
                                field: "psm.marker",
                                value: v as u8,
                            })
                    })?;
                    Ok((cni, single, ver))
                })?;
            let program_stream_info_length = sub.u16_be(f.program_stream_info_length)?;
            let program_stream_info = if program_stream_info_length > 0 {
                sub.bytes(
                    f.program_stream_info,
                    usize::from(program_stream_info_length),
                )?
            } else {
                Bytes::new()
            };
            let elementary_stream_map_length = sub.u16_be(f.elementary_stream_map_length)?;
            let mut elementary_streams = Vec::new();
            sub.sub_bytes(
                f.elementary_stream_map,
                usize::from(elementary_stream_map_length),
                |map_sub| {
                    let mut idx = 0u32;
                    while map_sub.remaining() > 0 {
                        let entry = map_sub.scope_indexed(f.elementary_streams, idx, |ec| {
                            PsmStreamEntry::decode_entry(
                                ec,
                                single_extension_stream_flag,
                                &elementary_streams,
                            )
                        })?;
                        elementary_streams.push(entry);
                        idx = idx.saturating_add(1);
                    }
                    Ok::<_, MpegPsFormatError>(())
                },
            )?;
            let crc32 = sub.try_map_u32_be(f.crc32, |actual| {
                if actual != computed {
                    return Err(MpegPsFormatError::PsmCrcMismatch {
                        expected: computed,
                        actual,
                    });
                }
                Ok(actual)
            })?;
            if sub.remaining() > 0 {
                return Err(MpegPsFormatError::TrailingBytes {
                    field: "program_stream_map",
                    remaining: sub.remaining(),
                });
            }
            Ok(Self {
                map_length,
                current_next_indicator,
                single_extension_stream_flag,
                psm_version,
                program_stream_info_length,
                program_stream_info,
                elementary_stream_map_length,
                elementary_streams,
                crc32,
            })
        })
    }
}

impl WireDecode for ProgramStreamMap {
    type Error = MpegPsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MpegPsFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ProgramStreamMap {
    type Error = MpegPsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> MpegPsFormatResult<()> {
        if self.psm_version > PSM_VERSION_MASK {
            return Err(MpegPsFormatError::InvalidValue {
                field: "psm_version",
                value: u64::from(self.psm_version),
            });
        }
        let es_map_len = self.elementary_streams.iter().fold(0usize, |total, e| {
            total.saturating_add(PSM_ENTRY_HEADER_LEN + e.info_len())
        });
        let map_len = (MIN_PSM_LENGTH + self.program_stream_info.len()).saturating_add(es_map_len);
        check_map_length(map_len)?;
        writer.transaction(|w| {
            let start = w.len();
            w.write_slice(&[0x00, 0x00, 0x01, stream_id::PROGRAM_STREAM_MAP]);
            w.write_u16_be(map_len as u16);
            w.write_u8(
                (u8::from(self.current_next_indicator) << 7)
                    | (u8::from(self.single_extension_stream_flag) << 6)
                    | PSM_RESERVED_1
                    | self.psm_version,
            );
            w.write_u8(PSM_RESERVED_2_AND_MARKER);
            w.write_u16_be(self.program_stream_info.len() as u16);
            w.write_slice(&self.program_stream_info);
            w.write_u16_be(es_map_len as u16);
            for (i, entry) in self.elementary_streams.iter().enumerate() {
                entry.write_entry(
                    w,
                    self.single_extension_stream_flag,
                    &self.elementary_streams[..i],
                )?;
            }
            let crc = crc32_mpeg2(&w.as_slice()[start..]);
            w.write_u32_be(crc);
            Ok(())
        })
    }
}

/// Optional PES flags excluding the presence bits derived from the timestamps.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ps_pes_flags", spec = media_standards::ISO_13818_1_2019, syntax = "2.4.3.6")]
#[wire_transient(marker_10, domain = Fixed, doc = "Fixed two-bit 10 marker prefix.")]
#[wire_transient(
    pts_dts_flags,
    values = PtsDtsFlags,
    doc = "Presence of the presentation and decoding timestamp fields."
)]
pub struct PsPesFlags {
    /// Two-bit PES scrambling control indicator.
    #[wire(values = mpeg2_formats::PesScramblingControl)]
    pub scrambling: u8,
    /// Set for a payload of higher priority within its elementary stream.
    #[wire(domain = Flag)]
    pub priority: bool,
    /// Set for data aligned as specified by the alignment descriptor or default. Clear gives no guarantee.
    #[wire(domain = Flag)]
    pub data_alignment: bool,
    /// Set for copyright-protected material. Clear makes no copyright assertion.
    #[wire(domain = Flag)]
    pub copyright: bool,
    /// Set for an original payload, clear for a copy.
    #[wire(domain = Flag)]
    pub original: bool,
    /// Elementary stream clock reference present.
    #[wire(domain = Flag)]
    pub escr_flag: bool,
    /// Elementary stream rate present.
    #[wire(domain = Flag)]
    pub es_rate_flag: bool,
    /// DSM trick mode present.
    #[wire(domain = Flag)]
    pub trick_mode_flag: bool,
    /// Additional copy info present.
    #[wire(domain = Flag)]
    pub additional_copy_info_flag: bool,
    /// Previous packet CRC present.
    #[wire(domain = Flag)]
    pub crc_flag: bool,
    /// Extended header present.
    #[wire(domain = Flag)]
    pub extension_flag: bool,
}

impl PsPesFlags {
    fn min_extra_len(self) -> usize {
        usize::from(self.escr_flag) * 6
            + usize::from(self.es_rate_flag) * 3
            + usize::from(self.trick_mode_flag)
            + usize::from(self.additional_copy_info_flag)
            + usize::from(self.crc_flag) * 2
            + usize::from(self.extension_flag)
    }

    fn write(self, writer: &mut ByteWriter<'_>, timing: PtsDtsFlags) {
        writer.write_u8(
            0b1000_0000
                | (self.scrambling << 4)
                | (u8::from(self.priority) << 3)
                | (u8::from(self.data_alignment) << 2)
                | (u8::from(self.copyright) << 1)
                | u8::from(self.original),
        );
        writer.write_u8(
            ((timing as u8) << 6)
                | (u8::from(self.escr_flag) << 5)
                | (u8::from(self.es_rate_flag) << 4)
                | (u8::from(self.trick_mode_flag) << 3)
                | (u8::from(self.additional_copy_info_flag) << 2)
                | (u8::from(self.crc_flag) << 1)
                | u8::from(self.extension_flag),
        );
    }
}

/// ISO/IEC 13818-1 PES packet inside a Program Stream (`0x000001BD..=0x000001FF`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ps_pes_packet", spec = media_standards::ISO_13818_1_2019, syntax = "2.4.3.6")]
#[wire_scope(pes_body, doc = "Bounded PES packet body after pes_packet_length.")]
#[wire_scope(pes_header_data, doc = "Bounded optional PES header data bytes.")]
#[wire_scope(pts_scope, doc = "Five-byte presentation timestamp field.")]
#[wire_scope(dts_scope, doc = "Five-byte decoding timestamp field.")]
#[wire_transient(start_code, domain = Fixed, doc = "Three-byte packet start code prefix 0x000001.")]
#[wire_transient(
    pes_header_data_length,
    domain = Numeric,
    doc = "Byte length of optional header fields before payload."
)]
#[wire_transient(pes_packet_length, domain = Numeric, doc = "Number of bytes in the bounded PES body.")]
pub struct PsPesPacket {
    /// Eight-bit stream identifier discriminating PES payload streams.
    #[wire(values = mpeg2_formats::PesStreamId)]
    pub stream_id: u8,
    /// Non-timing header flags. Streams without an optional header use the empty value.
    #[wire(domain = Structure)]
    pub header_flags: PsPesFlags,
    /// Original optional fields and stuffing following the timestamps.
    #[wire(domain = Opaque)]
    pub extra_header_bytes: Bytes,
    /// Optional 33-bit presentation timestamp in 90 kHz ticks.
    #[wire(domain = Structure)]
    pub pts: Option<Timestamp33>,
    /// Optional 33-bit decoding timestamp in 90 kHz ticks.
    #[wire(domain = Structure)]
    pub dts: Option<Timestamp33>,
    /// Elementary stream payload bytes carried in this PES packet.
    #[wire(domain = Opaque)]
    pub payload: Bytes,
}

impl WireInspect for PsPesPacket {
    type Error = MpegPsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> MpegPsFormatResult<Self> {
        let f = &Self::F;
        let sc = c.bytes(f.start_code, 3)?;
        if sc.as_ref() != PES_START_CODE_PREFIX {
            return Err(MpegPsFormatError::InvalidStartCodePrefix);
        }
        let stream_id = c.u8(f.stream_id)?;
        let pes_packet_length = c.try_map_u16_be(f.pes_packet_length, |len| {
            checked_record_length(stream_id, len)
        })?;
        let packet_len = usize::from(pes_packet_length);
        if !stream_id::has_optional_pes_header(stream_id) {
            let payload = c.bytes(f.payload, packet_len)?;
            return Ok(Self {
                stream_id,
                header_flags: PsPesFlags::default(),
                extra_header_bytes: Bytes::new(),
                pts: None,
                dts: None,
                payload,
            });
        }
        c.sub_bytes(f.pes_body, packet_len, |sub| {
            let (header_flags, pts_dts_flags) =
                sub.msb_fields::<2, _, _, MpegPsFormatError, _>(f.header_flags, |b| {
                    let f = &PsPesFlags::F;
                    b.try_map_bits(f.marker_10, 2, |v| {
                        (v == 0b10)
                            .then_some(())
                            .ok_or(MpegPsFormatError::InvalidMarker {
                                field: "pes.marker_10",
                                value: v as u8,
                            })
                    })?;
                    let scrambling = b.u8_bits(f.scrambling, 2)?;
                    let priority = b.bit(f.priority)?;
                    let data_alignment = b.bit(f.data_alignment)?;
                    let copyright = b.bit(f.copyright)?;
                    let original = b.bit(f.original)?;
                    let pts_dts = b.try_map_bits(f.pts_dts_flags, 2, |v| {
                        PtsDtsFlags::try_from(v as u8)
                            .map_err(|_| MpegPsFormatError::ForbiddenPtsDtsFlags)
                    })?;
                    let flags = PsPesFlags {
                        scrambling,
                        priority,
                        data_alignment,
                        copyright,
                        original,
                        escr_flag: b.bit(f.escr_flag)?,
                        es_rate_flag: b.bit(f.es_rate_flag)?,
                        trick_mode_flag: b.bit(f.trick_mode_flag)?,
                        additional_copy_info_flag: b.bit(f.additional_copy_info_flag)?,
                        crc_flag: b.bit(f.crc_flag)?,
                        extension_flag: b.bit(f.extension_flag)?,
                    };
                    Ok((flags, pts_dts))
                })?;
            let pes_header_data_length = usize::from(sub.u8(f.pes_header_data_length)?);
            if PES_HEADER_LEN + pes_header_data_length > packet_len {
                return Err(MpegPsFormatError::PesHeaderOverflow {
                    header_len: pes_header_data_length,
                    packet_len,
                });
            }
            let (pts, dts, extra_header_bytes) =
                sub.sub_bytes(f.pes_header_data, pes_header_data_length, |hdr| {
                    let (pts, dts) = match pts_dts_flags {
                        PtsDtsFlags::None => (None, None),
                        PtsDtsFlags::PtsOnly => {
                            let pts = Timestamp33::decode_field(
                                hdr,
                                f.pts_scope,
                                TimestampKind::PtsOnly,
                            )?;
                            (Some(pts), None)
                        }
                        PtsDtsFlags::PtsAndDts => {
                            let pts = Timestamp33::decode_field(
                                hdr,
                                f.pts_scope,
                                TimestampKind::PtsWithDts,
                            )?;
                            let dts =
                                Timestamp33::decode_field(hdr, f.dts_scope, TimestampKind::Dts)?;
                            (Some(pts), Some(dts))
                        }
                    };
                    if hdr.remaining() < header_flags.min_extra_len() {
                        return Err(MpegPsFormatError::InvalidLength {
                            field: "pes.optional_fields",
                            len: hdr.remaining(),
                        });
                    }
                    let extra = if hdr.remaining() > 0 {
                        hdr.bytes(f.extra_header_bytes, hdr.remaining())?
                    } else {
                        Bytes::new()
                    };
                    Ok::<_, MpegPsFormatError>((pts, dts, extra))
                })?;
            let payload_len = sub.remaining();
            let payload = if payload_len > 0 {
                sub.bytes(f.payload, payload_len)?
            } else {
                Bytes::new()
            };
            Ok(Self {
                stream_id,
                header_flags,
                extra_header_bytes,
                pts,
                dts,
                payload,
            })
        })
    }
}

impl WireDecode for PsPesPacket {
    type Error = MpegPsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MpegPsFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for PsPesPacket {
    type Error = MpegPsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> MpegPsFormatResult<()> {
        if !stream_id::has_optional_pes_header(self.stream_id) {
            if self.pts.is_some() || self.dts.is_some() {
                return Err(MpegPsFormatError::ForbiddenPtsDtsFlags);
            }
            if self.header_flags != PsPesFlags::default() || !self.extra_header_bytes.is_empty() {
                return Err(MpegPsFormatError::InvalidLength {
                    field: "pes.optional_fields",
                    len: self.extra_header_bytes.len(),
                });
            }
            let len = u16::try_from(self.payload.len()).map_err(|_| {
                MpegPsFormatError::InvalidLength {
                    field: "pes.payload",
                    len: self.payload.len(),
                }
            })?;
            checked_record_length(self.stream_id, len)?;
            writer.transaction::<_, MpegPsFormatError>(|w| {
                w.write_slice(&PES_START_CODE_PREFIX);
                w.write_u8(self.stream_id);
                w.write_u16_be(len);
                w.write_slice(&self.payload);
                Ok(())
            })?;
            return Ok(());
        }
        if self.header_flags.scrambling > 3 {
            return Err(MpegPsFormatError::InvalidValue {
                field: "pes.scrambling",
                value: self.header_flags.scrambling.into(),
            });
        }
        let flags = PtsDtsFlags::for_timestamps(self.pts, self.dts)
            .map_err(|_| MpegPsFormatError::ForbiddenPtsDtsFlags)?;
        let hdr_len = flags.timestamp_bytes() + self.extra_header_bytes.len();
        if self.extra_header_bytes.len() < self.header_flags.min_extra_len()
            || hdr_len > usize::from(u8::MAX)
        {
            return Err(MpegPsFormatError::InvalidLength {
                field: "pes.optional_fields",
                len: hdr_len,
            });
        }
        let total = PES_HEADER_LEN + hdr_len + self.payload.len();
        let pes_packet_length =
            u16::try_from(total).map_err(|_| MpegPsFormatError::InvalidLength {
                field: "pes_packet_length",
                len: total,
            })?;
        writer.transaction(|w| {
            w.write_slice(&PES_START_CODE_PREFIX);
            w.write_u8(self.stream_id);
            w.write_u16_be(pes_packet_length);
            self.header_flags.write(w, flags);
            w.write_u8(hdr_len as u8);
            match (self.pts, self.dts) {
                (Some(pts), Some(dts)) => {
                    pts.write_field(w, TimestampKind::PtsWithDts);
                    dts.write_field(w, TimestampKind::Dts);
                }
                (Some(pts), None) => {
                    pts.write_field(w, TimestampKind::PtsOnly);
                }
                _ => {}
            }
            w.write_slice(&self.extra_header_bytes);
            w.write_slice(&self.payload);
            Ok(())
        })
    }
}

/// Top-level Program Stream record discriminated by its 4-byte start code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PsRecord {
    PackHeader(PsPackHeader),
    SystemHeader(PsSystemHeader),
    ProgramStreamMap(ProgramStreamMap),
    Pes(PsPesPacket),
    ProgramEnd,
}

#[derive(WireSchema)]
#[wire(name = "ps_record", spec = media_standards::ISO_13818_1_2019, syntax = "2.5.3.1")]
#[wire_scope(pack_header, doc = "MPEG-2 Program Stream pack header record.")]
#[wire_scope(system_header, doc = "MPEG-2 Program Stream system header record.")]
#[wire_scope(program_stream_map, doc = "MPEG-2 Program Stream map record.")]
#[wire_scope(pes, doc = "Packetized elementary stream packet record.")]
#[wire_transient(program_end_code, domain = Fixed, doc = "Four-byte MPEG program end code 0x000001B9.")]
struct PsRecordSchema;

impl WireInspect for PsRecord {
    type Error = MpegPsFormatError;
    const SCHEMA: &'static StructSchema = &PsRecordSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> MpegPsFormatResult<Self> {
        let mut peek = [0u8; 4];
        let got = c.peek_up_to(&mut peek);
        if got < 4 {
            return Err(wire_codec::WireCodecError::UnexpectedEof {
                needed: 4,
                remaining: got,
                unit: "bytes",
                origin: yams_diagnostics::SourceLocation::caller(),
            }
            .into());
        }
        if peek[..3] != PES_START_CODE_PREFIX {
            return Err(MpegPsFormatError::InvalidStartCodePrefix);
        }
        match peek[3] {
            stream_id::PROGRAM_END => {
                let _ = c.bytes(PsRecordSchema::F.program_end_code, 4)?;
                Ok(Self::ProgramEnd)
            }
            stream_id::PACK_HEADER => c.scope(PsRecordSchema::F.pack_header, |sc| {
                Ok(Self::PackHeader(PsPackHeader::decode_wire(sc)?))
            }),
            stream_id::SYSTEM_HEADER => c.scope(PsRecordSchema::F.system_header, |sc| {
                Ok(Self::SystemHeader(PsSystemHeader::decode_wire(sc)?))
            }),
            stream_id::PROGRAM_STREAM_MAP => c.scope(PsRecordSchema::F.program_stream_map, |sc| {
                Ok(Self::ProgramStreamMap(ProgramStreamMap::decode_wire(sc)?))
            }),
            id if id >= stream_id::PRIVATE_STREAM_1 => c.scope(PsRecordSchema::F.pes, |sc| {
                Ok(Self::Pes(PsPesPacket::decode_wire(sc)?))
            }),
            other => Err(MpegPsFormatError::UnexpectedStreamId { stream_id: other }),
        }
    }
}

// ISO/IEC 13818-1 §2.5.3. Pack lengths depend on the bitstream's
// stuffing count. All length-prefixed records use the same six-byte prefix.
impl WireFrame for PsRecord {
    fn peek_frame_len(buf: &[u8]) -> MpegPsFormatResult<Option<usize>> {
        const CODE_LEN: usize = PES_START_CODE_PREFIX.len() + 1;
        const LENGTH_HEADER: usize = CODE_LEN + size_of::<u16>();
        let Some(&id) = buf.get(PES_START_CODE_PREFIX.len()) else {
            return Ok(None);
        };
        if !buf.starts_with(&PES_START_CODE_PREFIX) {
            return Err(MpegPsFormatError::InvalidStartCodePrefix);
        }
        let total = match id {
            stream_id::PROGRAM_END => CODE_LEN,
            stream_id::PACK_HEADER => {
                if buf.len() < PsPackHeader::FIXED_LEN {
                    return Ok(None);
                }
                let pack = PsPackHeader::decode_fields(&mut ByteReader::from_slice(buf))?;
                PsPackHeader::FIXED_LEN + usize::from(pack.pack_stuffing_length)
            }
            stream_id::SYSTEM_HEADER.. => {
                let Some(bytes) = buf.get(CODE_LEN..LENGTH_HEADER) else {
                    return Ok(None);
                };
                let length = checked_record_length(id, u16::from_be_bytes([bytes[0], bytes[1]]))?;
                LENGTH_HEADER + usize::from(length)
            }
            stream_id => return Err(MpegPsFormatError::UnexpectedStreamId { stream_id }),
        };
        Ok(Some(total))
    }
}

impl WireDecode for PsRecord {
    type Error = MpegPsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MpegPsFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use wire_codec::{BitHit, BitPos, FieldRole, NodeStatus, SyntaxTree, SyntaxValue};

    // ISO/IEC 13818-1:2019 Tables 2-40 and 2-41, independent of the writers.
    const EXTENDED_BOUND: &[u8] = &[
        0, 0, 1, 0xbb, 0, 12, 0x80, 0, 3, 0, 0x21, 0x7f, 0xb7, 0xc0, 0x10, 0xb6, 0xe0, 1,
    ];
    const EXTENDED_MAP: &[u8] = &[
        0, 0, 1, 0xbc, 0, 24, 0xa1, 0xff, 0, 0, 0, 14, 0xa0, 0xfd, 0, 3, 1, 1, 0xc0, 0xa1, 0xfd, 0,
        3, 1, 1, 0xc1, 5, 0x40, 0x29, 0x72,
    ];

    fn check_coverage(tree: &SyntaxTree, len: usize) {
        assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
        assert!(tree.diagnostics.is_empty());
        for node in &tree.nodes {
            assert_eq!(node.status, NodeStatus::Ok);
            let mut end = node.span.start;
            let mut children = tree
                .nodes
                .iter()
                .filter(|child| child.parent == Some(node.id))
                .peekable();
            if children.peek().is_none() {
                if node.span.effective_bits != 0 {
                    assert_eq!(tree.node_at_bit(end), BitHit::Node(node.id));
                }
                continue;
            }
            for child in children {
                assert_eq!(child.span.start, end, "{child:?}");
                end = child.span.end;
            }
            assert_eq!(end, node.span.end, "{node:?}");
        }
    }

    #[test]
    fn extended_ps_records_keep_their_boundaries_at_every_split_and_truncation() {
        for input in [EXTENDED_BOUND, EXTENDED_MAP] {
            let expected = PsRecord::decode_exact(input).unwrap();
            let tail = [0, 0, 1, 0xb9];
            let full = [input, &tail].concat();
            let (report, rest) = PsRecord::inspect_prefix(Bytes::copy_from_slice(&full));
            assert_eq!(report.parsed.unwrap(), expected);
            assert_eq!(rest.as_ref(), tail);
            check_coverage(&report.tree, input.len());
            assert_eq!(PsRecord::peek_frame_len(&full).unwrap(), Some(input.len()));
            assert!(PsRecord::decode_exact(&full[..]).is_err());
            assert!(PsRecord::inspect_slice(&full).parsed.is_err());
            for split in 0..=input.len() {
                let mut segmented = std::collections::VecDeque::with_capacity(full.len());
                for &byte in full[..split].iter().rev() {
                    segmented.push_front(byte);
                }
                segmented.extend(&full[split..]);
                let (record, suffix) = PsRecord::decode_prefix(segmented).unwrap();
                assert_eq!(record, expected);
                assert_eq!(suffix, tail);
                if split < input.len() {
                    let mut plain = ByteReader::from_slice(&input[..split]);
                    let error = PsRecord::decode(&mut plain).unwrap_err();
                    let (traced, rest) =
                        PsRecord::inspect_prefix(Bytes::copy_from_slice(&input[..split]));
                    assert_eq!(traced.parsed.unwrap_err().to_string(), error.to_string());
                    assert_eq!(rest.len(), plain.remaining());
                }
            }
        }
    }

    #[test]
    fn extended_system_bound_uses_the_second_word_for_scale_and_size() {
        let report = PsSystemHeader::inspect_slice(EXTENDED_BOUND);
        let header = report.parsed.unwrap();
        assert_eq!(
            header,
            PsSystemHeader::decode_exact(EXTENDED_BOUND).unwrap()
        );
        assert_eq!(header.encode_to_vec().unwrap(), EXTENDED_BOUND);
        assert_eq!(
            header.stream_bounds,
            [PsStreamBound {
                stream_id: 0xb7,
                stream_id_extension: Some(0x10),
                buffer_bound_scale: true,
                buffer_size_bound: 1,
            }]
        );
        let field = |name| {
            report
                .tree
                .find_by_path(&format!("body.stream_bounds[0].{name}"))
                .unwrap()
        };
        let extension = field("extension.stream_id_extension");
        assert_eq!(extension.role(), FieldRole::Stored);
        assert_eq!(extension.value_info().unwrap().label, "Auxiliary video");
        assert_eq!(extension.span.start, BitPos::new(14, 1));
        assert_eq!(extension.span.wire_bits(), 7);
        assert_eq!(field("extension_suffix").span.byte_range(), 15..16);
        assert_eq!(
            field("flags.buffer_bound_scale")
                .value_info()
                .unwrap()
                .label,
            "1024 bytes"
        );
        assert_eq!(
            field("flags.buffer_size_bound").span.start,
            BitPos::new(16, 3)
        );
        assert_eq!(field("flags.buffer_size_bound").value, SyntaxValue::UInt(1));

        // A following ordinary bound stays a separate entry. The 0xFD selector
        // applies to all extended streams and takes no extension word.
        let mut mixed = EXTENDED_BOUND.to_vec();
        mixed[5] = 15;
        mixed.extend_from_slice(&[0xc0, 0xc0, 9]);
        let mixed_header = PsSystemHeader::decode_exact(&mixed[..]).unwrap();
        assert_eq!(mixed_header.stream_bounds.len(), 2);
        assert_eq!(mixed_header.stream_bounds[1].stream_id_extension, None);
        assert_eq!(mixed_header.encode_to_vec().unwrap(), mixed);
        let mut all = EXTENDED_BOUND[..12].to_vec();
        all[5] = 9;
        all.extend_from_slice(&[0xfd, 0xe0, 1]);
        let all_header = PsSystemHeader::decode_exact(&all[..]).unwrap();
        assert_eq!(all_header.stream_bounds[0].stream_id_extension, None);
        assert_eq!(all_header.encode_to_vec().unwrap(), all);
    }

    #[test]
    fn extended_bound_rejects_bad_literals_and_cannot_borrow_the_next_record() {
        for (index, mask, path) in [
            (12, 1, "stream_id"),
            (13, 0x40, "extension.extension_marker"),
            (14, 0x80, "extension.extension_zeros"),
            (15, 1, "extension_suffix"),
            (16, 0x40, "flags.marker"),
        ] {
            let mut bytes = EXTENDED_BOUND.to_vec();
            bytes[index] ^= mask;
            let report = PsSystemHeader::inspect_slice(&bytes);
            let error = PsSystemHeader::decode_exact(&bytes[..]).unwrap_err();
            assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            let node = report
                .tree
                .find_by_path(&format!("body.stream_bounds[0].{path}"))
                .unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
        }
        let mut short = EXTENDED_BOUND.to_vec();
        short[5] = 9;
        let (report, suffix) = PsSystemHeader::inspect_prefix(Bytes::copy_from_slice(&short));
        assert!(report.parsed.is_err());
        assert_eq!(suffix.as_ref(), &short[15..]);
        assert_eq!(
            report
                .tree
                .find_by_path("body.stream_bounds[0].extension_suffix")
                .unwrap()
                .status,
            NodeStatus::Truncated
        );
        let mut reader = ByteReader::from_slice(&short);
        assert!(PsSystemHeader::decode(&mut reader).is_err());
        assert_eq!(reader.remaining(), suffix.len());
    }

    #[test]
    fn map_distinguishes_two_extended_streams_and_binds_each_pseudo_descriptor() {
        let report = ProgramStreamMap::inspect_slice(EXTENDED_MAP);
        let map = report.parsed.unwrap();
        assert_eq!(map, ProgramStreamMap::decode_exact(EXTENDED_MAP).unwrap());
        assert_eq!(map.encode_to_vec().unwrap(), EXTENDED_MAP);
        assert!(!map.single_extension_stream_flag);
        assert_eq!(map.elementary_streams.len(), 2);
        assert_eq!(map.lookup_stream_type(0xfd), None);
        assert_eq!(map.lookup_extended_stream_type(0x42), None);
        let flag = report
            .tree
            .find_by_path("body.flags.single_extension_stream_flag")
            .unwrap();
        assert_eq!(flag.role(), FieldRole::Stored);
        assert_eq!(flag.span.start, BitPos::new(6, 1));
        assert_eq!(flag.value, SyntaxValue::Bool(false));
        assert_eq!(
            report
                .tree
                .find_by_path("body.flags.reserved_1")
                .unwrap()
                .span
                .wire_bits(),
            1
        );
        for (index, ext, ty, offset) in [(0, 0x40, 0xa0, 18), (1, 0x41, 0xa1, 25)] {
            let entry = &map.elementary_streams[index];
            assert_eq!(entry.elementary_stream_id_extension, Some(ext));
            assert_eq!(entry.es_info_length, 3);
            assert!(entry.es_info.is_empty());
            assert_eq!(map.lookup_extended_stream_type(ext), Some(ty));
            let field = |name| {
                report
                    .tree
                    .find_by_path(&format!(
                        "body.elementary_stream_map.elementary_streams[{index}].{name}"
                    ))
                    .unwrap()
            };
            let id = field("info.extension.elementary_stream_id_extension");
            assert_eq!(id.role(), FieldRole::Stored);
            assert_eq!(id.value, SyntaxValue::UInt(ext.into()));
            assert_eq!(id.value_info().unwrap().status, ValueStatus::Private);
            assert_eq!(id.span.start, BitPos::new(offset, 1));
            assert_eq!(id.span.wire_bits(), 7);
            let length = field("es_info_length");
            assert_eq!(
                report.tree.length_bound(length.id).unwrap().payload,
                field("info").id
            );
        }
    }

    #[test]
    fn map_only_consumes_the_extension_when_both_conditions_hold() {
        for (flags, ty, id, crc) in [
            (0xa1, 0x1b, 0xe0, [0x2a, 0x4e, 0xd8, 0x8f]),
            (0xe1, 0xa0, 0xfd, [0xf7, 5, 0xec, 0xc9]),
        ] {
            let mut bytes = vec![
                0, 0, 1, 0xbc, 0, 16, flags, 0xff, 0, 0, 0, 6, ty, id, 0, 2, 0x52, 0,
            ];
            bytes.extend_from_slice(&crc);
            let map = ProgramStreamMap::decode_exact(&bytes[..]).unwrap();
            assert_eq!(map.single_extension_stream_flag, flags == 0xe1);
            assert_eq!(map.lookup_stream_type(id), Some(ty));
            assert_eq!(
                map.elementary_streams[0].elementary_stream_id_extension,
                None
            );
            assert_eq!(map.elementary_streams[0].es_info.as_ref(), [0x52, 0]);
            assert_eq!(map.encode_to_vec().unwrap(), bytes);
        }
        let bytes = Bytes::from_static(&[
            0, 0, 1, 0xbc, 0, 26, 0xa1, 0xff, 0, 0, 0, 16, 0xa0, 0xfd, 0, 5, 1, 1, 0xc0, 0x52, 0,
            0xa1, 0xfd, 0, 3, 1, 1, 0xc1, 0x64, 0xfd, 7, 0x67,
        ]);
        let map = ProgramStreamMap::decode_exact(bytes.clone()).unwrap();
        assert_eq!(
            map.elementary_streams[0].es_info.as_ptr(),
            bytes[19..].as_ptr()
        );
        assert_eq!(map.elementary_streams[0].es_info.as_ref(), [0x52, 0]);
        assert_eq!(map.lookup_extended_stream_type(0x41), Some(0xa1));
        let mut prefixed = BytesMut::from(&b"prefix"[..]);
        map.encode(&mut ByteWriter::new(&mut prefixed)).unwrap();
        assert_eq!(&prefixed[6..], bytes.as_ref());
    }

    #[test]
    fn invalid_extension_headers_fail_at_the_deciding_field() {
        for (index, bad, path) in [
            (15, 2, "es_info_length"),
            (16, 2, "info.pseudo_descriptor_tag"),
            (17, 2, "info.pseudo_descriptor_length"),
            (18, 0x40, "info.extension.marker"),
        ] {
            let mut bytes = EXTENDED_MAP.to_vec();
            bytes[index] = bad;
            let report = ProgramStreamMap::inspect_slice(&bytes);
            let err = ProgramStreamMap::decode_exact(&bytes[..]).unwrap_err();
            assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
            let node = report
                .tree
                .find_by_path(&format!(
                    "body.elementary_stream_map.elementary_streams[0].{path}"
                ))
                .unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert!(report.tree.find_by_path("body.crc32").is_none());
        }
        let duplicate = [
            0, 0, 1, 0xbc, 0, 18, 0xe1, 0xff, 0, 0, 0, 8, 0xa0, 0xfd, 0, 0, 0xa1, 0xfd, 0, 0, 6,
            0x1e, 0xed, 0xb1,
        ];
        let report = ProgramStreamMap::inspect_slice(&duplicate);
        assert!(matches!(
            report.parsed,
            Err(MpegPsFormatError::UnexpectedStreamId { stream_id: 0xfd })
        ));
        assert!(ProgramStreamMap::with_streams(1, vec![(0xa0, 0xfd), (0xa1, 0xfd)]).is_err());
    }

    #[test]
    fn invalid_extension_combinations_cannot_commit_partial_records() {
        let mut output = BytesMut::from(&b"keep"[..]);
        let mut writer = ByteWriter::new(&mut output);
        for (id, extension) in [(0xb7, None), (0xb7, Some(0x80)), (0xfd, Some(1))] {
            let mut header = PsSystemHeader::decode_exact(EXTENDED_BOUND).unwrap();
            header.stream_bounds[0].stream_id = id;
            header.stream_bounds[0].stream_id_extension = extension;
            assert!(header.encode(&mut writer).is_err());
            assert_eq!(writer.as_slice(), b"keep");
        }
        for (id, extension) in [(0xfd, None), (0xfd, Some(0x80)), (0xe0, Some(1))] {
            let mut map = ProgramStreamMap::decode_exact(EXTENDED_MAP).unwrap();
            map.elementary_streams[1].elementary_stream_id = id;
            map.elementary_streams[1].elementary_stream_id_extension = extension;
            assert!(map.encode(&mut writer).is_err());
            assert_eq!(writer.as_slice(), b"keep");
        }
    }

    #[test]
    fn reject_known_invalid_lengths_without_waiting_for_the_body() {
        for (id, len) in [
            (stream_id::SYSTEM_HEADER, 5_u16),
            (stream_id::SYSTEM_HEADER, 8),
            (stream_id::PROGRAM_STREAM_MAP, 9),
            (stream_id::PROGRAM_STREAM_MAP, u16::MAX),
            (stream_id::VIDEO_MIN, 0),
            (stream_id::AUDIO_MIN, 2),
        ] {
            let [hi, lo] = len.to_be_bytes();
            let header = [0, 0, 1, id, hi, lo];
            assert_eq!(PsRecord::peek_frame_len(&header[..5]).unwrap(), None);
            let error = PsRecord::peek_frame_len(&header).unwrap_err();
            let decoded = PsRecord::decode_exact(header.as_slice()).unwrap_err();
            let inspected = PsRecord::inspect_bytes(Bytes::copy_from_slice(&header));
            let traced = inspected.parsed.unwrap_err();
            assert_eq!(error.to_string(), decoded.to_string());
            assert_eq!(error.to_string(), traced.to_string());
            assert!(matches!(
                error,
                MpegPsFormatError::InvalidLength { .. }
                    | MpegPsFormatError::TrailingBytes { .. }
                    | MpegPsFormatError::InvalidPsmLength { .. }
                    | MpegPsFormatError::UnboundedPesLength { .. }
            ));
        }
        // Padding PES has no optional header, so one byte is enough.
        assert_eq!(
            PsRecord::peek_frame_len(&[0, 0, 1, stream_id::PADDING_STREAM, 0, 1]).unwrap(),
            Some(7)
        );
    }

    #[test]
    fn record_lengths_are_known_before_the_body_and_independent_of_the_suffix() {
        fn check(bytes: &[u8], header: usize) {
            let mut with_tail = bytes.to_vec();
            with_tail.extend_from_slice(&PsPackHeader::START_CODE);
            for n in 0..=with_tail.len() {
                assert_eq!(
                    PsRecord::peek_frame_len(&with_tail[..n]).unwrap(),
                    (n >= header).then_some(bytes.len())
                );
            }
            let (record, tail) = PsRecord::decode_prefix(with_tail.as_slice()).unwrap();
            assert_eq!(tail, PsPackHeader::START_CODE);
            assert_eq!(record, PsRecord::decode_exact(bytes).unwrap());
        }
        for stuffing in 0..=7 {
            let pack = PsPackHeader {
                scr: ScrClock::try_new(90_000, 123).unwrap(),
                program_mux_rate: 12_345,
                pack_stuffing_length: stuffing,
            }
            .encode_to_bytes()
            .unwrap();
            check(&pack, PsPackHeader::FIXED_LEN);
            let mut invalid = pack.to_vec();
            invalid[4] = 0;
            assert!(matches!(
                PsRecord::peek_frame_len(&invalid),
                Err(MpegPsFormatError::InvalidMarker { .. })
            ));
            assert!(matches!(
                PsRecord::decode_exact(invalid.as_slice()),
                Err(MpegPsFormatError::InvalidMarker { .. })
            ));
        }
        check(&[0, 0, 1, stream_id::PROGRAM_END], 4);
        check(&[0, 0, 1, stream_id::VIDEO_MIN, 0, 4, 0x80, 0, 0, 0xab], 6);
        assert!(matches!(
            PsRecord::peek_frame_len(&[0, 0, 2, 0]),
            Err(MpegPsFormatError::InvalidStartCodePrefix)
        ));
        assert!(matches!(
            PsRecord::peek_frame_len(&[0, 0, 1, 0]),
            Err(MpegPsFormatError::UnexpectedStreamId { .. })
        ));
    }

    #[test]
    fn program_map_and_system_header_use_their_own_assignments() {
        // A PS buffer bound can use system-only selectors that are not PES IDs.
        let header = [
            0, 0, 1, 0xbb, 0, 12, 0x80, 0, 3, 0, 0x20, 0xff, 0xb8, 0xc0, 1, 0xb9, 0xe0, 1,
        ];
        let report = PsSystemHeader::inspect_slice(&header);
        assert_eq!(report.parsed.unwrap().stream_bounds.len(), 2);
        for (index, id, scale) in [
            (0, "All audio", "128 bytes"),
            (1, "All video", "1024 bytes"),
        ] {
            for (field, label) in [("stream_id", id), ("flags.buffer_bound_scale", scale)] {
                let path = format!("body.stream_bounds[{index}].{field}");
                let node = report.tree.find_by_path(&path).unwrap();
                assert_eq!(node.value_info().unwrap().label, label);
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
            }
        }

        // Table assignments describe restrictions independently of parser acceptance.
        let psm = ProgramStreamMap::with_streams(1, vec![(0x05, 0xc0), (0x90, 0xc1), (0x1b, 0xe0)])
            .unwrap();
        let report = ProgramStreamMap::inspect_bytes(psm.encode_to_bytes().unwrap());
        assert_eq!(report.parsed.unwrap().elementary_streams.len(), 3);
        for (index, label, status) in [
            (0, "Private sections", ValueStatus::Forbidden),
            (1, "GB/T 28181 G.711 A-law", ValueStatus::Private),
            (2, "AVC", ValueStatus::Assigned),
        ] {
            let path =
                format!("body.elementary_stream_map.elementary_streams[{index}].stream_type");
            let field = report.tree.find_by_path(&path).unwrap();
            let entry = field.value_info().unwrap();
            assert_eq!((entry.label, entry.status), (label, status));
        }
        let table = PsmStreamEntry::F
            .stream_type
            .descriptor()
            .semantics
            .values
            .unwrap();
        assert!((0..=0xff).all(|code| table.lookup(code).is_some()));
        assert_eq!(table.lookup(0x86).unwrap().label, "User private");
        assert!(table.lookup(0x86).unwrap().refs.is_empty());
        assert_eq!(
            table.lookup(0x90).unwrap().refs[0].spec,
            &media_standards::GB_T_28181_2022
        );
        assert_eq!(
            table.lookup(0x05).unwrap().refs[0].role,
            RefRole::Constraint
        );
        assert_eq!(table.lookup(0x99).unwrap().label, "GB/T 28181 G.729");
        assert_eq!(table.lookup(0x9a).unwrap().label, "User private");
        assert!(table.lookup(0x100).is_none());
    }

    #[test]
    fn pack_system_psm_and_pes_roundtrip_and_inspect() {
        let pack = PsPackHeader {
            scr: ScrClock::try_new(90_000, 123).unwrap(),
            program_mux_rate: 12_345,
            pack_stuffing_length: 2,
        };
        let pack_bytes = pack.encode_to_bytes().unwrap();
        assert_eq!(pack_bytes.len(), 16);
        let report = PsPackHeader::inspect_bytes(pack_bytes.clone());
        assert_eq!(report.parsed.unwrap(), pack);
        assert_eq!(
            PsRecord::decode_exact(pack_bytes).unwrap(),
            PsRecord::PackHeader(pack)
        );
        let sc_node = report.tree.find_by_path("start_code").unwrap();
        assert_eq!(sc_node.status, NodeStatus::Ok);
        assert_eq!(sc_node.span.start.to_wire_bits(), 0);
        assert_eq!(sc_node.span.end.to_wire_bits(), 32);
        assert_eq!(
            report.tree.node_at_bit(BitPos::from_total_bits(0, 0)),
            BitHit::Node(sc_node.id)
        );

        let sys = PsSystemHeader {
            header_length: 0,
            rate_bound: 50_000,
            audio_bound: 1,
            fixed_flag: false,
            csps_flag: false,
            system_audio_lock_flag: true,
            system_video_lock_flag: true,
            video_bound: 1,
            packet_rate_restriction_flag: false,
            stream_bounds: vec![PsStreamBound {
                stream_id: 0xE0,
                stream_id_extension: None,
                buffer_bound_scale: true,
                buffer_size_bound: 232,
            }],
        };
        let sys_bytes = sys.encode_to_bytes().unwrap();
        let sys_parsed = PsSystemHeader::decode_exact(sys_bytes).unwrap();
        assert_eq!(sys_parsed.stream_bounds, sys.stream_bounds);
        assert_eq!(sys_parsed.rate_bound, sys.rate_bound);

        let psm = ProgramStreamMap::with_streams(
            1,
            vec![(stream_type::H264, 0xE0), (stream_type::G711A, 0xC0)],
        )
        .unwrap();
        let psm_bytes = psm.encode_to_bytes().unwrap();
        assert_eq!(&psm_bytes[6..8], &[0xe0 | psm.psm_version, 0xff]);
        let psm_report = ProgramStreamMap::inspect_bytes(psm_bytes.clone());
        let parsed_psm = psm_report.parsed.unwrap();
        assert_eq!(parsed_psm.lookup_stream_type(0xE0), Some(stream_type::H264));
        assert_eq!(
            parsed_psm.lookup_stream_type(0xC0),
            Some(stream_type::G711A)
        );

        // Corrupt CRC-32 byte and confirm PsmCrcMismatch on crc32 node.
        let mut bad_crc = psm_bytes.to_vec();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0xFF;
        let bad_report = ProgramStreamMap::inspect_slice(&bad_crc);
        assert!(matches!(
            bad_report.parsed,
            Err(MpegPsFormatError::PsmCrcMismatch { .. })
        ));
        assert_eq!(
            bad_report.tree.find_by_path("body.crc32").unwrap().status,
            NodeStatus::Invalid
        );

        let pes = PsPesPacket {
            stream_id: 0xE0,
            header_flags: Default::default(),
            extra_header_bytes: Bytes::new(),
            pts: Some(Timestamp33::new_masked(93_600)),
            dts: Some(Timestamp33::new_masked(90_000)),
            payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x01, 0x65, 0xAA]),
        };
        let pes_bytes = pes.encode_to_bytes().unwrap();
        let pes_report = PsPesPacket::inspect_bytes(pes_bytes.clone());
        let parsed_pes = pes_report.parsed.unwrap();
        assert_eq!(parsed_pes.pts.unwrap().get(), 93_600);
        assert_eq!(parsed_pes.dts.unwrap().get(), 90_000);
        assert_eq!(parsed_pes.payload, pes.payload);
        assert!(pes_report.tree.find_by_path("pes_body.payload").is_some());
        for (path, label) in [
            ("stream_id", "Video stream"),
            ("pes_body.header_flags.pts_dts_flags", "PtsAndDts"),
            ("pes_body.pes_header_data.pts_scope.guard", "PtsWithDts"),
            ("pes_body.pes_header_data.dts_scope.guard", "Dts"),
        ] {
            assert_eq!(
                pes_report
                    .tree
                    .find_by_path(path)
                    .unwrap()
                    .value_info()
                    .unwrap()
                    .label,
                label
            );
        }
    }

    #[test]
    fn pes_preserves_header_flags_and_rejects_contradictory_timing() {
        // PES priority, data alignment, copyright, original and previous packet CRC.
        let raw = Bytes::from_static(&[0, 0, 1, 0xe0, 0, 7, 0x8f, 0x02, 3, 0x12, 0x34, 0xff, 0x65]);
        let report = PsPesPacket::inspect_bytes(raw.clone());
        let mut packet = report.parsed.unwrap();
        assert_eq!(packet, PsPesPacket::decode_exact(raw.clone()).unwrap());
        assert!(
            packet.header_flags.data_alignment
                && packet.header_flags.priority
                && packet.header_flags.crc_flag
        );
        assert_eq!(packet.extra_header_bytes.as_ref(), &[0x12, 0x34, 0xff]);
        assert_eq!(
            report
                .tree
                .find_by_path("pes_body.header_flags.pts_dts_flags")
                .unwrap()
                .span
                .byte_range(),
            7..8
        );
        assert_eq!(
            report
                .tree
                .find_by_path("pes_body.pes_header_data.extra_header_bytes")
                .unwrap()
                .span
                .byte_range(),
            9..12
        );
        assert_eq!(packet.encode_to_bytes().unwrap(), raw);
        for end in 0..raw.len() {
            assert!(PsPesPacket::decode_exact(raw.slice(..end)).is_err());
            assert!(PsPesPacket::inspect_bytes(raw.slice(..end)).parsed.is_err());
        }
        packet.dts = Some(Timestamp33::new_masked(1));
        assert!(matches!(
            packet.encode_to_bytes(),
            Err(MpegPsFormatError::ForbiddenPtsDtsFlags)
        ));
        packet.pts = Some(Timestamp33::new_masked(2));
        let updated = packet.encode_to_bytes().unwrap();
        assert_eq!(updated[7], 0xc2);
        assert_eq!(updated[8], 13);
        assert_eq!(PsPesPacket::decode_exact(updated).unwrap(), packet);
        packet.extra_header_bytes = Bytes::from_static(&[1]);
        assert!(packet.encode_to_bytes().is_err());
    }

    #[test]
    fn pack_fields_reject_unrepresentable_values_on_both_paths() {
        let scr = ScrClock::try_new(TIMESTAMP_33_MAX, 299).unwrap();
        assert_eq!(scr.to_27mhz(), TIMESTAMP_33_MAX * 300 + 299);
        assert!(ScrClock::try_new(TIMESTAMP_33_MAX + 1, 0).is_err());
        assert!(ScrClock::try_new(0, 300).is_err());
        assert!(PsPackHeader::try_new(scr, 0, 0).is_err());
        assert!(PsPackHeader::try_new(scr, MAX_PROGRAM_MUX_RATE + 1, 0).is_err());
        assert!(PsPackHeader::try_new(scr, 1, 8).is_err());
        let pack = PsPackHeader::try_new(scr, MAX_PROGRAM_MUX_RATE, 0).unwrap();
        let bytes = pack.encode_to_bytes().unwrap();
        assert_eq!(PsPackHeader::decode_exact(bytes.clone()).unwrap(), pack);
        for (idx, raw, field) in [
            (8, &[0xff, 0xff][..], "scr.extension"),
            (10, &[0, 0, 3][..], "program_mux_rate"),
        ] {
            let mut invalid = bytes.to_vec();
            invalid[idx..idx + raw.len()].copy_from_slice(raw);
            let data = Bytes::from(invalid);
            for result in [
                PsPackHeader::decode_exact(data.clone()),
                PsPackHeader::inspect_bytes(data.clone()).parsed,
            ] {
                assert!(
                    matches!(result,Err(MpegPsFormatError::InvalidValue {field: actual,..}) if actual==field)
                );
            }
            assert!(
                matches!(PsRecord::peek_frame_len(&data),Err(MpegPsFormatError::InvalidValue {field: actual,..}) if actual==field)
            );
        }
    }

    #[test]
    fn bad_scr_marker_reports_invalid_node_and_prefix_truncation_keeps_remaining() {
        let pack = PsPackHeader {
            scr: ScrClock::try_new(1000, 0).unwrap(),
            program_mux_rate: 100,
            pack_stuffing_length: 0,
        };
        let mut raw = pack.encode_to_vec().unwrap();
        raw[4] &= 0x3F; // Corrupt '01' prefix marker bits.
        let report = PsPackHeader::inspect_slice(&raw);
        assert!(matches!(
            report.parsed,
            Err(MpegPsFormatError::InvalidMarker {
                field: "scr.prefix",
                ..
            })
        ));

        let (trunc, rest) = PsPackHeader::inspect_prefix(Bytes::copy_from_slice(&raw[..6]));
        assert!(trunc.parsed.is_err());
        assert_eq!(rest.len(), 2);
        assert!(trunc.tree.find_by_path("start_code").is_some());
        let mut plain = ByteReader::from_bytes(Bytes::copy_from_slice(&raw[..6]));
        assert!(PsPackHeader::decode_wire(&mut plain).is_err());
        assert_eq!(plain.remaining(), rest.len());
    }

    #[test]
    fn ps_record_schema_and_system_header_bitfields() {
        assert_eq!(PsRecord::SCHEMA.name(), "ps_record");
        let sys = PsSystemHeader {
            header_length: 6,
            rate_bound: 50_000,
            audio_bound: 1,
            fixed_flag: false,
            csps_flag: true,
            system_audio_lock_flag: true,
            system_video_lock_flag: true,
            video_bound: 1,
            packet_rate_restriction_flag: true,
            stream_bounds: Vec::new(),
        };
        let bytes = sys.encode_to_bytes().unwrap();
        let report = PsRecord::inspect_bytes(bytes);
        assert!(matches!(report.parsed, Ok(PsRecord::SystemHeader(_))));
        let flag = report
            .tree
            .find_by_path("system_header.body.reserved_byte.packet_rate_restriction_flag")
            .expect("packet_rate_restriction_flag bit node");
        assert_eq!(flag.span.wire_bits(), 1);
        let reserved = report
            .tree
            .find_by_path("system_header.body.reserved_byte.reserved_bits")
            .expect("reserved_bits node");
        assert_eq!(reserved.span.wire_bits(), 7);
    }
}
