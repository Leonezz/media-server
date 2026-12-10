//! RFC 6716 §3.2 Opus Packet Framing (Codes 0..=3, CBR/VBR, Frame Length Coding, Padding)
//! and §4.2.3 SILK Low-Bit-Rate Redundancy (LBRR / In-Band FEC) & DTX inspection.

use std::{num::NonZeroU8, time::Duration};

use tokio_util::bytes::{Buf, Bytes};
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

/// Maximum non-final VBR frame size representable by RFC 6716 §3.2.1 2-byte length coding (`4 * 255 + 255`).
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
    /// Code 2 (`c = 2`, §3.2.4): Two variable-size frames, no padding.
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

/// Zero-allocation O(1) packet header summary (TOC, frame count, 48 kHz sample count, packing mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusPacketSummary {
    pub toc: OpusToc,
    pub frame_count: NonZeroU8,
    pub packing: OpusFramePacking,
    pub packet_byte_len: usize,
}

impl OpusPacketSummary {
    /// Inspect an Opus packet header without allocating or slicing sub-frames, while still
    /// enforcing RFC 6716 `[R1]..[R7]` structural invariants.
    pub fn inspect(raw: &[u8]) -> OpusCodecResult<Self> {
        let mut reader = ByteReader::from_slice(raw);
        if !reader.has_remaining() {
            return Err(OpusCodecError::EmptyPacket);
        }
        let packet_byte_len = raw.len();
        let toc = OpusToc::from_byte(reader.read_u8()?);

        let (frame_count, packing) = match toc.frame_count_code {
            OpusFrameCountCode::SingleFrame => {
                (NonZeroU8::new(1).unwrap(), OpusFramePacking::SingleFrame)
            }
            OpusFrameCountCode::TwoEqualFrames => {
                if !reader.remaining().is_multiple_of(2) {
                    return Err(OpusCodecError::OddCode1PayloadLength(reader.remaining()));
                }
                (NonZeroU8::new(2).unwrap(), OpusFramePacking::TwoEqualFrames)
            }
            OpusFrameCountCode::TwoDifferentFrames => {
                let n1 = read_frame_length(&mut reader)?;
                if reader.remaining() < n1 {
                    return Err(OpusCodecError::InvalidCode3Packet(
                        "Code 2 first frame length exceeds packet boundary".to_owned(),
                    ));
                }
                (
                    NonZeroU8::new(2).unwrap(),
                    OpusFramePacking::TwoVariableFrames,
                )
            }
            OpusFrameCountCode::ArbitraryFrames => {
                if !reader.has_remaining() {
                    return Err(OpusCodecError::InvalidCode3Packet(
                        "Code 3 packet missing frame count byte".to_owned(),
                    ));
                }
                let fc_byte = reader.read_u8()?;
                let vbr = (fc_byte & 0x80) != 0;
                let has_pad = (fc_byte & 0x40) != 0;
                let m =
                    NonZeroU8::new(fc_byte & 0x3F).ok_or(OpusCodecError::InvalidFrameCount(0))?;
                let pad_opt = if has_pad {
                    Some(read_padding_data_len_cursor(&mut reader)?)
                } else {
                    None
                };
                let pad_data_len = pad_opt.unwrap_or(0);
                if reader.remaining() < pad_data_len {
                    return Err(OpusCodecError::InvalidCode3Packet(format!(
                        "Code 3 padding data ({pad_data_len}) exceeds remaining bytes ({})",
                        reader.remaining()
                    )));
                }
                let unpadded_rem = reader.remaining() - pad_data_len;
                let mut frame_reader = reader.split_sub_reader(unpadded_rem)?;
                if vbr {
                    let mut consumed = 0usize;
                    for _ in 0..(m.get() as usize - 1) {
                        let n = read_frame_length(&mut frame_reader)?;
                        consumed = consumed.saturating_add(n);
                        if consumed > frame_reader.remaining() {
                            return Err(OpusCodecError::InvalidCode3Packet(
                                "Code 3 VBR frame lengths exceed unpadded payload".to_owned(),
                            ));
                        }
                    }
                } else if !unpadded_rem.is_multiple_of(m.get() as usize) {
                    return Err(OpusCodecError::InvalidCode3Packet(format!(
                        "Code 3 CBR payload ({unpadded_rem} bytes) is not a multiple of M={m}"
                    )));
                }
                (
                    m,
                    OpusFramePacking::ArbitraryFrames {
                        vbr,
                        padding_data_len: pad_opt,
                    },
                )
            }
        };

        let total_samples = u32::from(frame_count.get()) * toc.frame_duration().samples_48k();
        if total_samples > MAX_OPUS_PACKET_SAMPLES_48K {
            return Err(OpusCodecError::PacketDurationExceeds120Ms {
                total_samples_48k: total_samples,
            });
        }

        Ok(Self {
            toc,
            frame_count,
            packing,
            packet_byte_len,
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

/// Zero-copy parsed RFC 6716 Opus packet containing `1..=48` sub-frames and explicit [`OpusFramePacking`].
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "opus_packet")]
#[wire_scope(toc)]
#[wire_scope(code3_header)]
#[wire_scope(code3_payload)]
#[wire_scope(frame_length_entry)]
#[wire_transient(frame_length, unit = "bytes")]
#[wire_transient(frame_length_b1)]
#[wire_transient(frame_length_b2)]
#[wire_computed(frame_length_decoded, unit = "bytes")]
#[wire_transient(vbr)]
#[wire_transient(padding_flag)]
#[wire_transient(frame_count)]
#[wire_transient(padding_len_indicator)]
#[wire_transient(padding_bytes)]
pub struct OpusPacket {
    pub config: OpusTocConfig,
    pub channel_mode: OpusChannelMode,
    pub packing: OpusFramePacking,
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
        let m = self.frames.len();
        if m == 0 || m > MAX_OPUS_FRAMES_PER_PACKET {
            return Err(OpusCodecError::InvalidFrameCount(m));
        }
        let total_samples = self.total_samples_48k();
        if total_samples > MAX_OPUS_PACKET_SAMPLES_48K {
            return Err(OpusCodecError::PacketDurationExceeds120Ms {
                total_samples_48k: total_samples,
            });
        }
        match self.packing {
            OpusFramePacking::SingleFrame => {
                if m != 1 {
                    return Err(OpusCodecError::InconsistentFramePacking {
                        packing: self.packing,
                        frame_count: m,
                        reason: "Code 0 requires exactly 1 frame",
                    });
                }
            }
            OpusFramePacking::TwoEqualFrames => {
                if m != 2 {
                    return Err(OpusCodecError::InconsistentFramePacking {
                        packing: self.packing,
                        frame_count: m,
                        reason: "Code 1 requires exactly 2 frames",
                    });
                }
                if self.frames[0].len() != self.frames[1].len() {
                    return Err(OpusCodecError::InconsistentFramePacking {
                        packing: self.packing,
                        frame_count: m,
                        reason: "Code 1 requires both frames to have identical byte length",
                    });
                }
            }
            OpusFramePacking::TwoVariableFrames => {
                if m != 2 {
                    return Err(OpusCodecError::InconsistentFramePacking {
                        packing: self.packing,
                        frame_count: m,
                        reason: "Code 2 requires exactly 2 frames",
                    });
                }
                if self.frames[0].len() > MAX_CODED_FRAME_LEN {
                    return Err(OpusCodecError::FrameLengthTooLarge(self.frames[0].len()));
                }
            }
            OpusFramePacking::ArbitraryFrames { vbr, .. } => {
                if vbr {
                    for f in &self.frames[..m - 1] {
                        if f.len() > MAX_CODED_FRAME_LEN {
                            return Err(OpusCodecError::FrameLengthTooLarge(f.len()));
                        }
                    }
                } else {
                    let first_len = self.frames[0].len();
                    if self.frames.iter().any(|f| f.len() != first_len) {
                        return Err(OpusCodecError::InconsistentFramePacking {
                            packing: self.packing,
                            frame_count: m,
                            reason: "Code 3 CBR requires all frames to have identical byte length",
                        });
                    }
                }
            }
        }
        Ok(())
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
    read_frame_length_cursor(reader, None)
}

fn read_frame_length_cursor<C: ByteCursor>(c: &mut C, idx: Option<u32>) -> OpusCodecResult<usize> {
    let f = &OpusPacket::F;
    let mut peek = [0u8; 1];
    if c.peek_up_to(&mut peek) == 1 && peek[0] < 252 {
        let b1 = match idx {
            Some(i) => c.u8_indexed(f.frame_length, i)? as usize,
            None => c.u8(f.frame_length)? as usize,
        };
        return Ok(b1);
    }
    let read_two = |lc: &mut C| -> OpusCodecResult<usize> {
        let b1 = lc.u8(f.frame_length_b1)? as usize;
        if b1 < 252 {
            return Ok(b1);
        }
        let b2 = lc.u8(f.frame_length_b2)? as usize;
        let len = b2 * 4 + b1;
        lc.computed(f.frame_length_decoded, || {
            (wire_codec::SyntaxValue::UInt(len as u64), None)
        });
        Ok(len)
    };
    match idx {
        Some(i) => c.scope_indexed(f.frame_length_entry, i, read_two),
        None => c.scope(f.frame_length_entry, read_two),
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
    let mut pad_data_len = 0usize;
    let mut idx = 0u32;
    loop {
        let val = c
            .u8_indexed(OpusPacket::F.padding_len_indicator, idx)
            .map_err(|_| {
                OpusCodecError::InvalidCode3Packet("truncated Code 3 padding length".to_owned())
            })?;
        idx += 1;
        if val == 255 {
            pad_data_len = pad_data_len.checked_add(254).ok_or_else(|| {
                OpusCodecError::InvalidCode3Packet("Code 3 padding length overflow".to_owned())
            })?;
        } else {
            pad_data_len = pad_data_len.checked_add(val as usize).ok_or_else(|| {
                OpusCodecError::InvalidCode3Packet("Code 3 padding length overflow".to_owned())
            })?;
            return Ok(pad_data_len);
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

impl WireInspect for OpusPacket {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        if !c.has_remaining() {
            return Err(OpusCodecError::EmptyPacket);
        }
        let toc = c.scope(f.toc, OpusToc::decode_wire)?;

        let (packing, frames) = match toc.frame_count_code {
            OpusFrameCountCode::SingleFrame => (
                OpusFramePacking::SingleFrame,
                vec![c.remaining_bytes(f.frames)],
            ),
            OpusFrameCountCode::TwoEqualFrames => {
                let rem = c.remaining();
                if !rem.is_multiple_of(2) {
                    return Err(OpusCodecError::OddCode1PayloadLength(rem));
                }
                let half = rem / 2;
                let f1 = c.bytes_indexed(f.frames, 0, half)?;
                let f2 = c.bytes_indexed(f.frames, 1, half)?;
                (OpusFramePacking::TwoEqualFrames, vec![f1, f2])
            }
            OpusFrameCountCode::TwoDifferentFrames => {
                let n1 = read_frame_length_cursor(c, None)?;
                if c.remaining() < n1 {
                    return Err(OpusCodecError::InvalidCode3Packet(
                        "Code 2 first frame length exceeds remaining packet bytes".to_owned(),
                    ));
                }
                let f1 = c.bytes_indexed(f.frames, 0, n1)?;
                let rem = c.remaining();
                let f2 = c.bytes_indexed(f.frames, 1, rem)?;
                (OpusFramePacking::TwoVariableFrames, vec![f1, f2])
            }
            OpusFrameCountCode::ArbitraryFrames => {
                if !c.has_remaining() {
                    return Err(OpusCodecError::InvalidCode3Packet(
                        "Code 3 packet missing frame count byte".to_owned(),
                    ));
                }
                let (vbr, has_pad, m) =
                    c.msb_fields::<1, _, _, OpusCodecError, _>(f.code3_header, |b| {
                        let vbr = b.bit(f.vbr)?;
                        let has_pad = b.bit(f.padding_flag)?;
                        let m = b.try_map_bits(f.frame_count, 6, |v| {
                            let m = v as usize;
                            if m == 0 {
                                return Err(OpusCodecError::InvalidFrameCount(0));
                            }
                            Ok(m)
                        })?;
                        Ok((vbr, has_pad, m))
                    })?;

                let pad_opt = if has_pad {
                    Some(read_padding_data_len_cursor(c)?)
                } else {
                    None
                };
                let pad_len = pad_opt.unwrap_or(0);
                if c.remaining() < pad_len {
                    return Err(OpusCodecError::InvalidCode3Packet(format!(
                        "Code 3 padding data ({pad_len}) exceeds remaining bytes ({})",
                        c.remaining()
                    )));
                }
                let unpadded_len = c.remaining() - pad_len;
                let frames = c.sub_bytes(f.code3_payload, unpadded_len, |fc| {
                    let mut frames = Vec::with_capacity(m);
                    if vbr {
                        let mut lengths = Vec::with_capacity(m - 1);
                        let mut sum = 0usize;
                        for idx in 0..(m - 1) {
                            let n = read_frame_length_cursor(fc, Some(idx as u32))?;
                            sum = sum.checked_add(n).ok_or_else(|| {
                                OpusCodecError::InvalidCode3Packet(
                                    "VBR length sum overflow".to_owned(),
                                )
                            })?;
                            lengths.push(n);
                        }
                        if sum > fc.remaining() {
                            return Err(OpusCodecError::InvalidCode3Packet(
                                "Code 3 VBR frame lengths exceed unpadded payload".to_owned(),
                            ));
                        }
                        for (idx, n) in lengths.into_iter().enumerate() {
                            frames.push(fc.bytes_indexed(f.frames, idx as u32, n)?);
                        }
                        let tail_len = fc.remaining();
                        frames.push(fc.bytes_indexed(f.frames, (m - 1) as u32, tail_len)?);
                    } else {
                        if !unpadded_len.is_multiple_of(m) {
                            return Err(OpusCodecError::InvalidCode3Packet(format!(
                                "Code 3 CBR payload ({unpadded_len} bytes) is not a multiple of M={m}"
                            )));
                        }
                        let each = unpadded_len / m;
                        for idx in 0..m {
                            frames.push(fc.bytes_indexed(f.frames, idx as u32, each)?);
                        }
                    }
                    Ok::<_, OpusCodecError>(frames)
                })?;
                if pad_len > 0 {
                    c.advance(f.padding_bytes, pad_len)?;
                }
                (
                    OpusFramePacking::ArbitraryFrames {
                        vbr,
                        padding_data_len: pad_opt,
                    },
                    frames,
                )
            }
        };

        Self::with_packing(toc.config, toc.channel_mode, packing, frames)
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
        self.validate()?;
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
        let payload_sum: usize = self.frames.iter().map(Bytes::len).sum();
        match self.packing {
            OpusFramePacking::SingleFrame | OpusFramePacking::TwoEqualFrames => 1 + payload_sum,
            OpusFramePacking::TwoVariableFrames => {
                let n1 = self.frames.first().map_or(0, Bytes::len);
                1 + coded_frame_length_size(n1) + payload_sum
            }
            OpusFramePacking::ArbitraryFrames {
                vbr,
                padding_data_len,
            } => {
                let m = self.frames.len();
                let vbr_hdr: usize = if vbr && m > 1 {
                    self.frames[..m - 1]
                        .iter()
                        .map(|f| coded_frame_length_size(f.len()))
                        .sum()
                } else {
                    0
                };
                let pad_bytes = padding_data_len.map_or(0, |p| padding_indicator_byte_count(p) + p);
                2 + vbr_hdr + payload_sum + pad_bytes
            }
        }
    }
}
