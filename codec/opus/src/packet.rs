//! RFC 6716 §3.2 Opus Packet Framing (Codes 0..=3, CBR/VBR, Frame Length Coding, Padding)
//! and §4.2.3 SILK Low-Bit-Rate Redundancy (LBRR / In-Band FEC) & DTX inspection.

use std::{num::NonZeroU8, time::Duration};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, BitRead, ByteCursor, ByteReader, ByteWriter, MsbBitReader, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{OpusCodecError, OpusCodecResult},
    toc::{OpusChannelMode, OpusFrameCountCode, OpusMode, OpusToc, OpusTocConfig},
};

/// Maximum total PCM samples per Opus packet at 48 kHz (`120 ms` = `5760` samples, RFC 6716 §3.2.5 `[R5]`).
pub const MAX_OPUS_PACKET_SAMPLES_48K: u32 = 5_760;

/// Maximum number of sub-frames allowed in an Opus packet (`120 ms / 2.5 ms = 48`).
pub const MAX_OPUS_FRAMES_PER_PACKET: usize = 48;

/// Maximum size of any frame (RFC 6716 §3.2.1 and R2) (`4 * 255 + 255`).
pub const MAX_CODED_FRAME_LEN: usize = 1_275;

/// Concrete RFC 6716 §3.2 packet framing mode (`Code 0`..=`Code 3`).
///
/// Captures the exact wire packing structure so `Code 0/1/2` cannot carry illegal padding
/// and `Code 3` preserves both its explicit `vbr` flag and trailing padding data length `P`
/// bit-for-bit across decode/encode roundtrips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpusFramePacking {
    /// Code 0 (`c = 0`, §3.2.2): Single frame, no padding.
    SingleFrame,
    /// Code 1 (`c = 1`, §3.2.3): Two equal-size frames, no padding.
    TwoEqualFrames,
    /// Code 2 (`c = 2`, §3.2.4) explicitly codes the first of two frame lengths.
    /// The lengths may be equal. No padding is present.
    TwoVariableFrames,
    /// Code 3 (`c = 3`, §3.2.5): Arbitrary `1..=48` frames with explicit CBR/VBR flag and
    /// optional trailing padding data length `P` (`None` => `p = 0`, `Some(P)` => `p = 1`).
    ArbitraryFrames {
        vbr: bool,
        padding_data_len: Option<usize>,
    },
}

impl OpusFramePacking {
    #[inline]
    pub const fn frame_count_code(self) -> OpusFrameCountCode {
        match self {
            Self::SingleFrame => OpusFrameCountCode::SingleFrame,
            Self::TwoEqualFrames => OpusFrameCountCode::TwoEqualFrames,
            Self::TwoVariableFrames => OpusFrameCountCode::TwoDifferentFrames,
            Self::ArbitraryFrames { .. } => OpusFrameCountCode::ArbitraryFrames,
        }
    }

    #[inline]
    pub const fn is_vbr(self) -> bool {
        match self {
            Self::SingleFrame | Self::TwoEqualFrames => false,
            Self::TwoVariableFrames => true,
            Self::ArbitraryFrames { vbr, .. } => vbr,
        }
    }

    #[inline]
    pub const fn padding_data_len(self) -> Option<usize> {
        match self {
            Self::ArbitraryFrames {
                padding_data_len, ..
            } => padding_data_len,
            _ => None,
        }
    }

    /// Choose the most compact canonical RFC 6716 packing mode for `frames` without padding.
    pub fn canonical_for_frames(frames: &[Bytes]) -> Self {
        match frames {
            [_] => Self::SingleFrame,
            [f0, f1] if f0.len() == f1.len() => Self::TwoEqualFrames,
            [_, _] => Self::TwoVariableFrames,
            many => {
                let first_len = many.first().map_or(0, Bytes::len);
                let vbr = many.iter().any(|f| f.len() != first_len);
                Self::ArbitraryFrames {
                    vbr,
                    padding_data_len: None,
                }
            }
        }
    }
}

impl From<OpusFramePacking> for OpusFrameCountCode {
    #[inline]
    fn from(packing: OpusFramePacking) -> Self {
        packing.frame_count_code()
    }
}

/// Zero-allocation packet header summary (TOC, frame count, 48 kHz sample count, packing mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusPacketSummary {
    pub toc: OpusToc,
    pub frame_count: NonZeroU8,
    pub packing: OpusFramePacking,
    pub packet_byte_len: usize,
}

impl OpusPacketSummary {
    /// Validate a complete, normally framed Opus packet (RFC 6716 R1–R7).
    pub fn inspect(raw: &[u8]) -> OpusCodecResult<Self> {
        Self::inspect_stream(&mut ByteReader::from_slice(raw), false)
    }

    /// Read only the TOC and, for Code 3, its frame count. This is the
    /// per-channel duration of an **already validated** packet or multistream
    /// access unit. It does not validate lengths, padding, or later streams.
    /// Use [`Self::inspect`] or [`crate::access_unit::OpusAccessUnit::samples_48k`]
    /// to validate the complete input first.
    pub fn samples_48k_from_header(data: &[u8]) -> OpusCodecResult<u32> {
        let header = Header::read(&mut ByteReader::from_slice(data))?;
        Ok(u32::from(header.count.get()) * header.toc.frame_duration().samples_48k())
    }

    pub(crate) fn inspect_stream(
        cursor: &mut impl ByteCursor,
        delimited: bool,
    ) -> OpusCodecResult<Self> {
        walk_packet(cursor, delimited, |cursor, _, _, len| {
            cursor.advance(OpusPacket::F.frames, len)?;
            Ok(())
        })
    }

    #[inline]
    pub const fn is_vbr(self) -> bool {
        self.packing.is_vbr()
    }

    #[inline]
    pub const fn has_padding(self) -> bool {
        self.packing.padding_data_len().is_some()
    }

    /// Total decoded PCM samples per channel at 48 kHz (`120..=5760`).
    #[inline]
    pub const fn total_samples_48k(self) -> u32 {
        (self.frame_count.get() as u32) * self.toc.frame_duration().samples_48k()
    }

    /// Total audio duration of this packet.
    #[inline]
    pub const fn duration(self) -> Duration {
        Duration::from_micros(
            (self.frame_count.get() as u64) * self.toc.frame_duration().as_micros(),
        )
    }
}

wire_codec::value_table! {
    SingleByteLength, "opus.frame_length", media_standards::RFC6716, "3.2.1",
    [
        (Exact(0), Assigned, "Missing frame", "No frame data is present, including discontinuous transmission."),
        (Range(1, 251), Assigned, "Frame bytes", "The octet gives the complete frame length."),
    ]
}

wire_codec::value_table! {
    PaddingIndicator, "opus.padding_len_indicator", media_standards::RFC6716, "3.2.5",
    [
        (Range(0, 254), Assigned, "Final length", "Add this many padding bytes and finish reading indicators."),
        (Exact(255), Assigned, "Continuation", "Add 254 padding bytes and read another indicator."),
    ]
}

/// Zero-copy parsed RFC 6716 Opus packet containing `1..=48` sub-frames and explicit [`OpusFramePacking`].
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "opus_packet",
    doc = "Opus packet carrying 1..=48 coded frames under Code 0..=3 framing.",
    spec = media_standards::RFC6716,
    syntax = "3.2",
    semantics = "3.2",
    reference(spec = media_standards::RFC6716, clause = "Appendix B", role = syntax),
    reference(spec = media_standards::RFC8251, clause = "4", role = semantics)
)]
#[wire_scope(
    toc,
    doc = "1-byte Opus Table of Contents header signaling config, stereo flag, and frame count code.",
    syntax = "3.1",
    semantics = "3.1"
)]
#[wire_scope(
    code3_header,
    doc = "Code 3 frame count byte packing the VBR flag, padding flag, and 6-bit frame count M.",
    syntax = "3.2.5",
    semantics = "3.2.5"
)]
#[wire_scope(
    code3_payload,
    doc = "Code 3 frame length table (for VBR or self-delimited CBR) and coded audio frames.",
    syntax = "3.2.5",
    semantics = "3.2.5",
    reference(spec = media_standards::RFC6716, clause = "Appendix B", role = syntax)
)]
#[wire_scope(
    frame_length_entry,
    doc = "1- or 2-byte coded frame length entry.",
    syntax = "3.2.1",
    semantics = "3.2.1"
)]
#[wire_transient(
    frame_length,
    values = SingleByteLength,
    unit = "bytes",
    doc = "Single-byte coded frame length (0..=251 bytes).",
    note = "0 indicates DTX or missing frame data; values >= 252 select 2-byte length coding.",
    syntax = "3.2.1",
    semantics = "3.2.1"
)]
#[wire_transient(
    frame_length_b1,
    domain = Numeric,
    doc = "First byte of a 2-byte frame length code (252..=255).",
    note = "Contributes b1 to the decoded length b1 + 4 * b2.",
    syntax = "3.2.1",
    constraint = "3.2.1"
)]
#[wire_transient(
    frame_length_b2,
    domain = Numeric,
    doc = "Second byte of a 2-byte frame length code (0..=255).",
    note = "Contributes 4 * b2 to the decoded length b1 + 4 * b2 (maximum 1275 bytes).",
    syntax = "3.2.1",
    constraint = "3.2.1"
)]
#[wire_computed(
    frame_length_decoded,
    domain = Numeric,
    unit = "bytes",
    doc = "Decoded frame byte length computed as frame_length_b1 + 4 * frame_length_b2.",
    note = "Derived from frame_length_b1 and frame_length_b2 (range 252..=1275 bytes); occupies zero wire bits.",
    semantics = "3.2.1",
    constraint = "3.2.1"
)]
#[wire_transient(
    vbr,
    domain = Flag,
    doc = "Code 3 variable-bitrate flag (0 = CBR equal frame sizes, 1 = VBR explicit lengths).",
    syntax = "3.2.5",
    semantics = "3.2.5"
)]
#[wire_transient(
    padding_flag,
    domain = Flag,
    doc = "Code 3 padding presence flag (1 = padding length indicators and trailing padding follow).",
    syntax = "3.2.5",
    semantics = "3.2.5",
    reference(spec = media_standards::RFC8251, clause = "4", role = semantics)
)]
#[wire_transient(
    frame_count,
    domain = Numeric,
    unit = "frames",
    doc = "6-bit Code 3 frame count M.",
    note = "Must be in 1..=48 and total packet duration (M * frame_duration) must not exceed 120 ms (5760 samples at 48 kHz).",
    syntax = "3.2.5",
    constraint = "3.2.5"
)]
#[wire_transient(
    padding_len_indicator,
    values = PaddingIndicator,
    unit = "bytes",
    doc = "Code 3 padding length indicator byte; 255 adds 254 padding bytes and continues to another indicator byte.",
    note = "Final indicator below 255 adds its literal value; total padding must not exceed remaining packet bytes.",
    syntax = "3.2.5",
    semantics = "3.2.5",
    reference(spec = media_standards::RFC8251, clause = "4", role = constraint)
)]
#[wire_transient(
    padding_bytes,
    domain = Reserved,
    doc = "Trailing Opus-layer padding bytes at the end of a Code 3 packet.",
    note = "Ignored by decoders; must be zero-filled by encoders.",
    syntax = "3.2.5",
    semantics = "3.2.5",
    reference(spec = media_standards::RFC8251, clause = "4", role = semantics)
)]
pub struct OpusPacket {
    /// 5-bit TOC configuration index selecting coding mode, audio bandwidth, and frame duration.
    #[wire(syntax = "3.1", table = "Table 2", values = OpusTocConfig)]
    pub config: OpusTocConfig,
    /// 1-bit TOC stereo flag selecting mono (0) or stereo (1) for this elementary stream.
    #[wire(syntax = "3.1", semantics = "3.1", values = OpusChannelMode)]
    pub channel_mode: OpusChannelMode,
    /// Combines the TOC frame count code with the optional Code 3 VBR flag and padding length.
    #[wire(domain = Structure, syntax = "3.2", semantics = "3.2")]
    pub packing: OpusFramePacking,
    /// Coded frame partitions expanded into SILK or CELT symbols during decoding. Empty frames signal DTX or missing audio.
    #[wire(domain = Structure, syntax = "3.2", constraint = "3.2.1")]
    pub frames: Vec<Bytes>,
}

impl OpusPacket {
    /// Construct a packet choosing the most compact canonical RFC 6716 packing (`Code 0..=3`) for `frames`.
    pub fn from_frames(
        config: OpusTocConfig,
        channel_mode: OpusChannelMode,
        frames: Vec<Bytes>,
    ) -> OpusCodecResult<Self> {
        let packing = OpusFramePacking::canonical_for_frames(&frames);
        Self::with_packing(config, channel_mode, packing, frames)
    }

    /// Construct a packet with an explicit [`OpusFramePacking`] (e.g. padded `Code 3`).
    pub fn with_packing(
        config: OpusTocConfig,
        channel_mode: OpusChannelMode,
        packing: OpusFramePacking,
        frames: Vec<Bytes>,
    ) -> OpusCodecResult<Self> {
        let pkt = Self {
            config,
            channel_mode,
            packing,
            frames,
        };
        pkt.validate()?;
        Ok(pkt)
    }

    #[inline]
    pub const fn toc(&self) -> OpusToc {
        OpusToc {
            config: self.config,
            channel_mode: self.channel_mode,
            frame_count_code: self.packing.frame_count_code(),
        }
    }

    pub fn validate(&self) -> OpusCodecResult<()> {
        self.validated_len().map(|_| ())
    }

    // The size hint can be requested before encode() validates the packet.
    // Keep both paths on the same checks, including for public field edits.
    fn validated_len(&self) -> OpusCodecResult<usize> {
        let m = self.frames.len();
        checked_count(self.config, m)?;
        if let Some(frame) = self
            .frames
            .iter()
            .find(|frame| frame.len() > MAX_CODED_FRAME_LEN)
        {
            return Err(OpusCodecError::FrameLengthTooLarge(frame.len()));
        }
        let inconsistent = |reason| OpusCodecError::InconsistentFramePacking {
            packing: self.packing,
            frame_count: m,
            reason,
        };
        // At most 48 frames of 1275 bytes and two length bytes each. Only
        // the optional padding can overflow a packet or a buffer capacity.
        let mut len = 1 + self.frames.iter().map(Bytes::len).sum::<usize>();
        match self.packing {
            OpusFramePacking::SingleFrame => {
                if m != 1 {
                    return Err(inconsistent("Code 0 requires exactly 1 frame"));
                }
            }
            OpusFramePacking::TwoEqualFrames => {
                if m != 2 {
                    return Err(inconsistent("Code 1 requires exactly 2 frames"));
                }
                if self.frames[0].len() != self.frames[1].len() {
                    return Err(inconsistent(
                        "Code 1 requires both frames to have identical byte length",
                    ));
                }
            }
            OpusFramePacking::TwoVariableFrames => {
                if m != 2 {
                    return Err(inconsistent("Code 2 requires exactly 2 frames"));
                }
                len += coded_frame_length_size(self.frames[0].len());
            }
            OpusFramePacking::ArbitraryFrames {
                vbr,
                padding_data_len,
            } => {
                len += 1;
                if vbr {
                    len += self.frames[..m - 1]
                        .iter()
                        .map(|f| coded_frame_length_size(f.len()))
                        .sum::<usize>();
                } else if self.frames.iter().any(|f| f.len() != self.frames[0].len()) {
                    return Err(inconsistent(
                        "Code 3 CBR requires all frames to have identical byte length",
                    ));
                }
                if let Some(padding) = padding_data_len {
                    let indicators = padding_indicator_byte_count(padding);
                    len = len
                        .checked_add(indicators)
                        .and_then(|n| n.checked_add(padding))
                        .filter(|&n| n <= isize::MAX as usize && u32::try_from(indicators).is_ok())
                        .ok_or(OpusCodecError::PacketSizeOverflow { padding })?;
                }
            }
        }
        Ok(len)
    }

    #[inline]
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Total decoded PCM samples per channel at 48 kHz (`120..=5760`).
    #[inline]
    pub fn total_samples_48k(&self) -> u32 {
        (self.frames.len() as u32) * self.config.frame_duration().samples_48k()
    }

    /// Total audio duration of this packet.
    #[inline]
    pub fn duration(&self) -> Duration {
        Duration::from_micros((self.frames.len() as u64) * self.config.frame_duration().as_micros())
    }

    /// Returns `true` if all frames in the packet are zero-length DTX / comfort-noise frames
    /// (e.g. a 1-byte TOC-only packet, RFC 6716 §3.2.2 / §6).
    #[inline]
    pub fn is_dtx(&self) -> bool {
        self.frames.iter().all(Bytes::is_empty)
    }

    /// Detect whether any frame in this packet carries SILK Low-Bit-Rate Redundancy (LBRR / In-Band FEC)
    /// per RFC 6716 §4.2.3 (matching `opus_packet_has_lbrr` in `libopus`).
    pub fn has_inband_fec(&self) -> bool {
        if self.config.mode() == OpusMode::CeltOnly {
            return false;
        }
        let subframes = self.config.frame_duration().silk_subframe_count();
        let stereo = self.channel_mode.is_stereo();
        self.frames
            .iter()
            .any(|frame| frame_has_silk_lbrr(frame, subframes, stereo))
    }

    /// Convert to Code 3 with `pad_data_len` trailing padding data bytes (`P` in RFC 6716 §3.2.5).
    pub fn with_padding_data_len(mut self, pad_data_len: usize) -> Self {
        let first_len = self.frames.first().map_or(0, Bytes::len);
        let vbr = match self.packing {
            OpusFramePacking::ArbitraryFrames { vbr, .. } => vbr,
            _ => self.frames.iter().any(|f| f.len() != first_len),
        };
        self.packing = OpusFramePacking::ArbitraryFrames {
            vbr,
            padding_data_len: Some(pad_data_len),
        };
        self
    }
}

fn frame_has_silk_lbrr(frame: &[u8], silk_subframes: u32, stereo: bool) -> bool {
    if frame.is_empty() {
        return false;
    }
    let mut br = MsbBitReader::new(frame);
    if br.skip_bits(silk_subframes).is_err() {
        return false;
    }
    let Ok(mid_lbrr) = br.read_bit() else {
        return false;
    };
    if mid_lbrr {
        return true;
    }
    if !stereo {
        return false;
    }
    if br.skip_bits(silk_subframes).is_err() {
        return false;
    }
    br.read_bit().unwrap_or(false)
}

/// RFC 6716 §3.2.1 1- or 2-byte frame length decoder (`0..=1275`).
pub fn read_frame_length<B: Buf + Clone>(reader: &mut ByteReader<B>) -> OpusCodecResult<usize> {
    read_frame_length_cursor(reader, None, 0, |_, _| Ok(()))
}

// Validate while the final byte of the length is still the active Wire
// field. A missing byte without padding is a normal truncated cursor read.
fn read_frame_length_cursor<C: ByteCursor>(
    c: &mut C,
    idx: Option<u32>,
    padding: usize,
    validate: impl FnOnce(usize, usize) -> OpusCodecResult<()>,
) -> OpusCodecResult<usize> {
    let f = &OpusPacket::F;
    // The padding length has been validated. Do not read through it when
    // a VBR length or a self-delimiting length is missing.
    let available = c.remaining() - padding;
    let overlap = |needed| OpusCodecError::Code3LengthOverlapsPadding {
        index: idx.unwrap_or(0) as usize,
        needed,
        available,
    };
    if padding != 0 && available == 0 {
        return Err(overlap(1));
    }
    let mut first = [0];
    let two_bytes = c.peek_up_to(&mut first) == 1 && first[0] >= 252;
    let read = |c: &mut C| -> OpusCodecResult<usize> {
        if !two_bytes {
            return c.try_map_u8(f.frame_length, |raw| {
                let len = usize::from(raw);
                validate(len, available - 1)?;
                Ok(len)
            });
        }
        let b1 = c.try_map_u8(f.frame_length_b1, |raw| {
            if padding != 0 && available < 2 {
                return Err(overlap(2));
            }
            Ok(usize::from(raw))
        })?;
        let len = c.try_map_u8(f.frame_length_b2, |raw| -> OpusCodecResult<usize> {
            let len = b1 + 4 * usize::from(raw);
            validate(len, available - 2)?;
            Ok(len)
        })?;
        c.computed(f.frame_length_decoded, || {
            (wire_codec::SyntaxValue::UInt(len as u64), None)
        });
        Ok(len)
    };
    match idx {
        Some(i) => c.scope_indexed(f.frame_length_entry, i, read),
        None if two_bytes => c.scope(f.frame_length_entry, read),
        None => read(c),
    }
}

/// RFC 6716 §3.2.1 1- or 2-byte frame length encoder (`0..=1275`).
pub fn write_frame_length(writer: &mut ByteWriter<'_>, len: usize) -> OpusCodecResult<()> {
    if len > MAX_CODED_FRAME_LEN {
        return Err(OpusCodecError::FrameLengthTooLarge(len));
    }
    if len < 252 {
        writer.write_u8(len as u8);
    } else {
        let rem = len - 252;
        let b1 = (252 + (rem & 0x03)) as u8;
        let b2 = (rem >> 2) as u8;
        writer.write_u8(b1);
        writer.write_u8(b2);
    }
    Ok(())
}

#[inline]
const fn coded_frame_length_size(len: usize) -> usize {
    if len < 252 { 1 } else { 2 }
}

fn read_padding_data_len_cursor<C: ByteCursor>(c: &mut C) -> OpusCodecResult<usize> {
    let mut padding = 0usize;
    let mut idx = 0u32;
    loop {
        let val = c.u8_indexed(OpusPacket::F.padding_len_indicator, idx)?;
        idx = idx
            .checked_add(1)
            .ok_or(OpusCodecError::PacketSizeOverflow { padding })?;
        padding = padding
            .checked_add(usize::from(val.min(254)))
            .ok_or(OpusCodecError::PacketSizeOverflow { padding })?;
        if val != 255 {
            let available = c.remaining();
            if padding > available {
                return Err(OpusCodecError::Code3PaddingOverrun { padding, available });
            }
            return Ok(padding);
        }
    }
}

fn write_padding_len_indicators(writer: &mut ByteWriter<'_>, mut pad_data_len: usize) {
    while pad_data_len > 254 {
        writer.write_u8(255);
        pad_data_len -= 254;
    }
    writer.write_u8(pad_data_len as u8);
}

#[inline]
const fn padding_indicator_byte_count(pad_data_len: usize) -> usize {
    if pad_data_len == 0 {
        1
    } else {
        (pad_data_len - 1) / 254 + 1
    }
}

fn checked_count(config: OpusTocConfig, count: usize) -> OpusCodecResult<NonZeroU8> {
    let count = u8::try_from(count)
        .ok()
        .filter(|&n| usize::from(n) <= MAX_OPUS_FRAMES_PER_PACKET)
        .and_then(NonZeroU8::new)
        .ok_or(OpusCodecError::InvalidFrameCount(count))?;
    let total_samples_48k = u32::from(count.get()) * config.frame_duration().samples_48k();
    if total_samples_48k > MAX_OPUS_PACKET_SAMPLES_48K {
        return Err(OpusCodecError::PacketDurationExceeds120Ms { total_samples_48k });
    }
    Ok(count)
}

// The timing prefix ends before the first padding length indicator.
struct Header {
    toc: OpusToc,
    count: NonZeroU8,
    vbr: bool,
    padded: bool,
}

impl Header {
    fn read(c: &mut impl ByteCursor) -> OpusCodecResult<Self> {
        let f = &OpusPacket::F;
        let toc = c.scope(f.toc, OpusToc::decode_wire)?;
        let (count, vbr, padded) = match toc.frame_count_code {
            OpusFrameCountCode::SingleFrame => (NonZeroU8::MIN, false, false),
            OpusFrameCountCode::TwoEqualFrames | OpusFrameCountCode::TwoDifferentFrames => (
                NonZeroU8::new(2).unwrap(),
                toc.frame_count_code == OpusFrameCountCode::TwoDifferentFrames,
                false,
            ),
            OpusFrameCountCode::ArbitraryFrames => {
                c.msb_fields::<1, _, _, OpusCodecError, _>(f.code3_header, |bits| {
                    let vbr = bits.bit(f.vbr)?;
                    let padded = bits.bit(f.padding_flag)?;
                    let count = bits.try_map_bits(f.frame_count, 6, |n| {
                        checked_count(toc.config, n as usize)
                    })?;
                    Ok((count, vbr, padded))
                })?
            }
        };
        Ok(Self {
            toc,
            count,
            vbr,
            padded,
        })
    }
}

fn consume_padding(c: &mut impl ByteCursor, padding: usize) -> OpusCodecResult<()> {
    if padding != 0 {
        c.advance(OpusPacket::F.padding_bytes, padding)?;
    }
    Ok(())
}

/// Framing, summary, self-delimited streams and synthesis all visit the same
/// ordered fields. No length is inferred from the contents of a coded frame.
pub(crate) fn walk_packet<C, E>(
    c: &mut C,
    delimited: bool,
    mut frame: impl FnMut(&mut C, OpusToc, usize, usize) -> Result<(), E>,
) -> Result<OpusPacketSummary, E>
where
    C: ByteCursor,
    E: From<OpusCodecError> + std::fmt::Display,
{
    let start = c.remaining();
    let f = &OpusPacket::F;
    let Header {
        toc,
        count,
        vbr,
        padded,
    } = Header::read(c)?;
    let padding_data_len = padded
        .then(|| read_padding_data_len_cursor(c))
        .transpose()?;
    let packing = match toc.frame_count_code {
        OpusFrameCountCode::SingleFrame => OpusFramePacking::SingleFrame,
        OpusFrameCountCode::TwoEqualFrames => OpusFramePacking::TwoEqualFrames,
        OpusFrameCountCode::TwoDifferentFrames => OpusFramePacking::TwoVariableFrames,
        OpusFrameCountCode::ArbitraryFrames => OpusFramePacking::ArbitraryFrames {
            vbr,
            padding_data_len,
        },
    };
    let padding = padding_data_len.unwrap_or(0);
    let mut payload = |c: &mut C| -> Result<(), E> {
        let mut lengths = [0usize; MAX_OPUS_FRAMES_PER_PACKET];
        let lengths = &mut lengths[..usize::from(count.get())];
        let frame_count = lengths.len();
        let explicit = if vbr { frame_count - 1 } else { 0 };
        // In Appendix B an additional length is present immediately before
        // the frame data. For CBR it applies to every frame of this stream.
        let entries = explicit + usize::from(delimited);
        let copies = if vbr { 1 } else { frame_count };
        let mut declared = 0;
        for (index, len) in lengths[..entries].iter_mut().enumerate() {
            let idx = (entries > 1 || toc.frame_count_code == OpusFrameCountCode::ArbitraryFrames)
                .then_some(index as u32);
            *len = read_frame_length_cursor(c, idx, padding, |len, available| {
                // Bounded by 48 frames of at most 1275 bytes each.
                declared += len * copies;
                if declared > available {
                    return Err(OpusCodecError::FrameDataOverrun {
                        code: toc.frame_count_code,
                        index,
                        frame_count,
                        required: declared,
                        available,
                        self_delimited: delimited,
                    });
                }
                Ok(())
            })?;
        }
        if !delimited {
            let available = c.remaining() - padding;
            if vbr {
                lengths[explicit] = available - declared;
            } else if !available.is_multiple_of(frame_count) {
                return Err(match packing {
                    OpusFramePacking::TwoEqualFrames => {
                        OpusCodecError::OddCode1PayloadLength(available)
                    }
                    _ => OpusCodecError::Code3CbrLength {
                        payload: available,
                        frame_count,
                    },
                }
                .into());
            } else {
                lengths[0] = available / frame_count;
            }
        }
        if !vbr {
            let each = lengths[0];
            lengths.fill(each);
        }
        if let Some(&oversized) = lengths.iter().find(|&&n| n > MAX_CODED_FRAME_LEN) {
            return Err(OpusCodecError::FrameLengthTooLarge(oversized).into());
        }
        for (i, &len) in lengths.iter().enumerate() {
            frame(c, toc, i, len)?;
        }
        Ok(())
    };
    if matches!(packing, OpusFramePacking::ArbitraryFrames { .. }) {
        c.scope(f.code3_payload, payload)?;
    } else {
        payload(c)?;
    }
    consume_padding(c, padding)?;
    Ok(OpusPacketSummary {
        toc,
        frame_count: count,
        packing,
        packet_byte_len: start - c.remaining(),
    })
}

impl OpusPacket {
    pub(crate) fn read_stream<C: ByteCursor>(c: &mut C, delimited: bool) -> OpusCodecResult<Self> {
        let mut frames = Vec::new();
        let info = walk_packet::<_, OpusCodecError>(c, delimited, |c, toc, index, len| {
            frames.push(if toc.frame_count_code == OpusFrameCountCode::SingleFrame {
                c.bytes(Self::F.frames, len)?
            } else {
                c.bytes_indexed(Self::F.frames, index as u32, len)?
            });
            Ok(())
        })?;
        Ok(Self {
            config: info.toc.config,
            channel_mode: info.toc.channel_mode,
            packing: info.packing,
            frames,
        })
    }
}

impl WireInspect for OpusPacket {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> OpusCodecResult<Self> {
        Self::read_stream(c, false)
    }
}

impl WireDecode for OpusPacket {
    type Error = OpusCodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for OpusPacket {
    type Error = OpusCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let len = self.validated_len()?;
        if writer.len() > isize::MAX as usize - len {
            return Err(OpusCodecError::PacketSizeOverflow {
                padding: self.packing.padding_data_len().unwrap_or(0),
            });
        }
        writer.write_u8(self.toc().to_byte());

        match self.packing {
            OpusFramePacking::SingleFrame => {
                writer.write_slice(&self.frames[0]);
            }
            OpusFramePacking::TwoEqualFrames => {
                writer.write_slice(&self.frames[0]);
                writer.write_slice(&self.frames[1]);
            }
            OpusFramePacking::TwoVariableFrames => {
                write_frame_length(writer, self.frames[0].len())?;
                writer.write_slice(&self.frames[0]);
                writer.write_slice(&self.frames[1]);
            }
            OpusFramePacking::ArbitraryFrames {
                vbr,
                padding_data_len,
            } => {
                let m = self.frames.len();
                let fc_byte =
                    ((vbr as u8) << 7) | ((padding_data_len.is_some() as u8) << 6) | (m as u8);
                writer.write_u8(fc_byte);
                if let Some(pad_len) = padding_data_len {
                    write_padding_len_indicators(writer, pad_len);
                }
                if vbr {
                    for f in &self.frames[..m - 1] {
                        write_frame_length(writer, f.len())?;
                    }
                }
                for f in &self.frames {
                    writer.write_slice(f);
                }
                if let Some(pad_len) = padding_data_len {
                    writer.write_zeros(pad_len);
                }
            }
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        // An invalid packet will fail before encode writes any bytes.
        self.validated_len().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use bytes::BytesMut;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, WireCodecError};

    #[test]
    fn invalid_duration_stops_at_frame_count_before_padding() {
        let data = Bytes::from_static(&[0xfb, 0x47, 0xff]);
        let mut plain = ByteReader::from_slice(&data);
        let (report, suffix) = OpusPacket::inspect_prefix(data.clone());
        for err in [
            OpusPacket::decode(&mut plain).unwrap_err(),
            report.parsed.unwrap_err(),
            OpusPacketSummary::inspect(&data).unwrap_err(),
            OpusPacketSummary::samples_48k_from_header(&data).unwrap_err(),
        ] {
            assert!(matches!(
                err,
                OpusCodecError::PacketDurationExceeds120Ms {
                    total_samples_48k: 6720
                }
            ));
        }
        assert_eq!(plain.into_inner(), &data[2..]);
        assert_eq!(suffix, data.slice(2..));
        let tree = report.tree;
        let count = tree.find_by_path("code3_header.frame_count").unwrap();
        assert_eq!(count.status, NodeStatus::Invalid);
        assert_eq!(count.value, SyntaxValue::UInt(7));
        assert_eq!(count.span.start, BitPos::new(1, 2));
        assert_eq!(count.span.end, BitPos::new(2, 0));
        assert_eq!(tree.node_at_bit(BitPos::new(1, 7)), BitHit::Node(count.id));
        assert_eq!(tree.diagnostics[0].node_id, count.id);
        assert_eq!(tree.diagnostics[0].span, count.span);
        assert!(tree.find_by_path("padding_len_indicator[0]").is_none());
    }

    #[test]
    fn code_2_preserves_the_explicit_first_length_even_for_equal_frames() {
        for raw in [&[0x02, 1, 0xaa, 0xbb][..], &[0x02, 0]] {
            let plain = OpusPacket::decode_exact(raw).unwrap();
            let report = OpusPacket::inspect_slice(raw);
            assert_eq!(report.parsed.unwrap(), plain);
            assert_eq!(plain.packing, OpusFramePacking::TwoVariableFrames);
            assert_eq!(plain.encode_to_bytes().unwrap().as_ref(), raw);
            let len = usize::from(raw[1]);
            assert_eq!(plain.frames.len(), 2);
            assert_eq!(plain.frames[0].as_ref(), &raw[2..2 + len]);
            assert_eq!(plain.frames[1].as_ref(), &raw[2 + len..]);
            let summary = OpusPacketSummary::inspect(raw).unwrap();
            assert_eq!(summary.frame_count.get(), 2);
            assert_eq!(summary.packing, plain.packing);

            for (field, label) in [("config", "SilkNb10Ms"), ("s", "Mono")] {
                let node = report
                    .tree
                    .find_by_path(&format!("toc.bits.{field}"))
                    .unwrap();
                assert_eq!(node.desc.key, format!("codec-opus/opus_toc@1.{field}"));
                assert_eq!(node.value_info().unwrap().label, label);
            }
            let code = report.tree.find_by_path("toc.bits.c").unwrap();
            assert_eq!(code.value, SyntaxValue::UInt(2));
            let info = code.value_info().unwrap();
            assert_eq!(code.meaning.as_deref(), Some(info.label));
            assert_eq!(info.label, "TwoVariableFrames");
            let description = info.summary.unwrap();
            assert!(description.contains("first frame length"));
            assert!(description.contains("may be equal"));
            assert_eq!(info.refs[0].citation(), "RFC 6716 §3.2.4");
            assert!(
                code.semantics()
                    .refs()
                    .any(|r| r.citation() == "RFC 6716 §3.1")
            );
            let length = report.tree.find_by_path("frame_length").unwrap();
            assert_eq!(length.value, SyntaxValue::UInt(raw[1].into()));
            assert_eq!(
                length.value_info().unwrap().label,
                if len == 0 {
                    "Missing frame"
                } else {
                    "Frame bytes"
                }
            );
            assert_eq!(length.span.byte_range(), 1..2);
            assert_eq!(
                report.tree.node_at_bit(length.span.start),
                BitHit::Node(length.id)
            );
        }
    }

    #[test]
    fn variable_length_overrun_identifies_the_declaring_byte() {
        for (raw, path, offset, required) in [
            (&[0xfa, 3, 0xff, 0xfe][..], "frame_length", 1, 3),
            (
                &[0xfa, 252, 1, 0xff, 0xfe],
                "frame_length_entry.frame_length_b2",
                2,
                256,
            ),
        ] {
            let mut plain = ByteReader::from_slice(raw);
            let (report, suffix) = OpusPacket::inspect_prefix(Bytes::copy_from_slice(raw));
            for err in [
                OpusPacket::decode(&mut plain).unwrap_err(),
                report.parsed.unwrap_err(),
                OpusPacketSummary::inspect(raw).unwrap_err(),
            ] {
                assert!(matches!(err, OpusCodecError::FrameDataOverrun {
                    code: OpusFrameCountCode::TwoDifferentFrames,
                    index: 0, frame_count: 2, required: n, available: 2, self_delimited: false,
                } if n == required));
            }
            assert_eq!(plain.into_inner(), &raw[offset + 1..]);
            assert_eq!(suffix.as_ref(), &raw[offset + 1..]);
            let bad = report.tree.find_by_path(path).unwrap();
            assert_eq!(bad.status, NodeStatus::Invalid);
            assert_eq!(bad.value, SyntaxValue::UInt(raw[offset].into()));
            assert_eq!(bad.span.byte_range(), offset..offset + 1);
            assert_eq!(report.tree.diagnostics[0].node_id, bad.id);
            assert_eq!(
                report.tree.node_at_bit(bad.span.start),
                BitHit::Node(bad.id)
            );
        }
    }

    #[test]
    fn indexed_vbr_lengths_share_a_scope_for_both_widths() {
        let mut data = vec![0xe3, 0x83, 1, 252, 0, 0xa1];
        data.resize(258, 0xa2);
        data.push(0xa3);
        let data = Bytes::from(data);
        let report = OpusPacket::inspect_bytes(data.clone());
        let packet = report.parsed.unwrap();
        assert_eq!(
            packet.frames,
            [data.slice(5..6), data.slice(6..258), data.slice(258..)]
        );
        assert_eq!(packet.encode_to_bytes().unwrap(), data);
        for (index, range, parts) in [
            (0, 2..3, &["frame_length"][..]),
            (1, 3..5, &["frame_length_b1", "frame_length_b2"]),
        ] {
            let path = format!("code3_payload.frame_length_entry[{index}]");
            let entry = report.tree.find_by_path(&path).unwrap();
            assert_eq!(entry.span.byte_range(), range);
            for (offset, part) in range.zip(parts) {
                let node = report.tree.find_by_path(&format!("{path}.{part}")).unwrap();
                assert_eq!(node.value, SyntaxValue::UInt(data[offset].into()));
                assert_eq!(node.span.byte_range(), offset..offset + 1);
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
            }
        }
        let length = report
            .tree
            .find_by_path("code3_payload.frame_length_entry[1].frame_length_decoded")
            .unwrap();
        assert_eq!(length.value, SyntaxValue::UInt(252));
        assert_eq!(length.span.wire_bits(), 0);
    }

    #[test]
    fn missing_length_bytes_and_padding_boundaries_are_distinct() {
        for (data, path) in [
            (&[0x03][..], "code3_header"),
            (&[0xfa], "frame_length"),
            (&[0xfa, 0xfc], "frame_length_entry.frame_length_b2"),
            (&[0xfb, 0x41, 0xff], "padding_len_indicator[1]"),
        ] {
            let report = OpusPacket::inspect_bytes(Bytes::copy_from_slice(data));
            for err in [
                OpusPacket::decode_exact(data).unwrap_err(),
                OpusPacketSummary::inspect(data).unwrap_err(),
                report.parsed.unwrap_err(),
            ] {
                assert!(matches!(
                    err,
                    OpusCodecError::Wire(WireCodecError::UnexpectedEof {
                        needed: 1,
                        remaining: 0,
                        ..
                    })
                ));
            }
            let missing = report.tree.find_by_path(path).unwrap();
            assert_eq!(missing.status, NodeStatus::Truncated);
            assert!(missing.value_info().is_none());
            if path == "padding_len_indicator[1]" {
                let first = report
                    .tree
                    .find_by_path("padding_len_indicator[0]")
                    .unwrap();
                assert_eq!(first.value_info().unwrap().label, "Continuation");
                let table = first.desc.semantics.values.unwrap();
                assert_eq!(table.lookup(254).unwrap().label, "Final length");
            }
            assert_eq!(missing.span.byte_range(), data.len()..data.len());
            assert_eq!(report.tree.diagnostics[0].node_id, missing.id);
        }
        let (report, suffix) =
            OpusPacket::inspect_prefix(Bytes::from_static(&[0xfb, 0xc2, 1, 252, 0]));
        assert!(matches!(
            report.parsed,
            Err(OpusCodecError::Code3LengthOverlapsPadding {
                index: 0,
                needed: 2,
                available: 1,
            })
        ));
        assert_eq!(&suffix[..], &[0]);
        let first = report
            .tree
            .find_by_path("code3_payload.frame_length_entry[0].frame_length_b1")
            .unwrap();
        assert_eq!(first.status, NodeStatus::Invalid);
        assert_eq!(first.span.byte_range(), 3..4);
        assert!(matches!(
            OpusPacketSummary::inspect(&[0xfb, 0x41, 3, 0]),
            Err(OpusCodecError::Code3PaddingOverrun {
                padding: 3,
                available: 1
            })
        ));
        assert!(matches!(
            OpusPacketSummary::inspect(&[0xfb, 0x02, 0]),
            Err(OpusCodecError::Code3CbrLength {
                frame_count: 2,
                payload: 1
            })
        ));
    }

    #[test]
    fn padded_size_is_checked_before_reserving_or_writing() {
        let packet = OpusPacket::from_frames(
            OpusTocConfig::CeltFb20Ms,
            OpusChannelMode::Mono,
            vec![Bytes::from_static(b"a"), Bytes::from_static(b"bc")],
        )
        .unwrap();
        for padding in [usize::MAX, isize::MAX as usize] {
            let invalid = packet.clone().with_padding_data_len(padding);
            let mut buf = BytesMut::from(&b"prefix"[..]);
            assert_eq!(invalid.encoded_size_hint(), 0);
            for err in [
                invalid.validate().unwrap_err(),
                invalid.encode_to_bytes().unwrap_err(),
                invalid.encode(&mut ByteWriter::new(&mut buf)).unwrap_err(),
            ] {
                assert!(
                    matches!(err, OpusCodecError::PacketSizeOverflow {padding: n} if n == padding)
                );
            }
            assert_eq!(&buf[..], b"prefix");
        }
        for (padding, indicators) in [(0, 1), (1, 1), (254, 1), (255, 2), (508, 2), (509, 3)] {
            let padded = packet.clone().with_padding_data_len(padding);
            let encoded = padded.encode_to_bytes().unwrap();
            assert_eq!(encoded.len(), 6 + indicators + padding);
            assert_eq!(padded.encoded_size_hint(), encoded.len());
            assert_eq!(OpusPacket::decode_exact(encoded).unwrap(), padded);
        }
    }
}
