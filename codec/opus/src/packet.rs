//! RFC 6716 §3.2 Opus Packet Framing (Codes 0..=3, CBR/VBR, Frame Length Coding, Padding)
//! and §4.2.3 SILK Low-Bit-Rate Redundancy (LBRR / In-Band FEC) & DTX inspection.

use std::time::Duration;

use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{BitRead, ByteReader, ByteWriter, MsbBitReader, WireDecode, WireEncode};

use crate::{
    errors::{OpusCodecError, OpusCodecResult},
    toc::{OpusFrameCountCode, OpusMode, OpusToc},
};

/// Maximum total PCM samples per Opus packet at 48 kHz (`120 ms` = `5760` samples, RFC 6716 §3.2.5 `[R5]`).
pub const MAX_OPUS_PACKET_SAMPLES_48K: u32 = 5_760;

/// Maximum number of sub-frames allowed in an Opus packet (`120 ms / 2.5 ms = 48`).
pub const MAX_OPUS_FRAMES_PER_PACKET: usize = 48;

/// Maximum non-final VBR frame size representable by RFC 6716 §3.2.1 2-byte length coding (`4 * 255 + 255`).
pub const MAX_CODED_FRAME_LEN: usize = 1_275;

/// Zero-allocation O(1) packet header summary (TOC, frame count, 48 kHz sample count, VBR/padding flags).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusPacketSummary {
    pub toc: OpusToc,
    pub frame_count: u8,
    pub is_vbr: bool,
    pub has_padding: bool,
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

        let (frame_count, is_vbr, has_padding) = match toc.frame_count_code {
            OpusFrameCountCode::SingleFrame => (1u8, false, false),
            OpusFrameCountCode::TwoEqualFrames => {
                if !reader.remaining().is_multiple_of(2) {
                    return Err(OpusCodecError::OddCode1PayloadLength(reader.remaining()));
                }
                (2, false, false)
            }
            OpusFrameCountCode::TwoDifferentFrames => {
                let n1 = read_frame_length(&mut reader)?;
                if reader.remaining() < n1 {
                    return Err(OpusCodecError::InvalidCode3Packet(
                        "Code 2 first frame length exceeds packet boundary".to_owned(),
                    ));
                }
                (2, true, false)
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
                let m = fc_byte & 0x3F;
                if m == 0 {
                    return Err(OpusCodecError::InvalidFrameCount(0));
                }
                let pad_data_len = if has_pad {
                    read_padding_data_len(&mut reader)?
                } else {
                    0
                };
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
                    for _ in 0..(m as usize - 1) {
                        let n = read_frame_length(&mut frame_reader)?;
                        consumed = consumed.saturating_add(n);
                        if consumed > frame_reader.remaining() {
                            return Err(OpusCodecError::InvalidCode3Packet(
                                "Code 3 VBR frame lengths exceed unpadded payload".to_owned(),
                            ));
                        }
                    }
                } else if !unpadded_rem.is_multiple_of(m as usize) {
                    return Err(OpusCodecError::InvalidCode3Packet(format!(
                        "Code 3 CBR payload ({unpadded_rem} bytes) is not a multiple of M={m}"
                    )));
                }
                (m, vbr, has_pad)
            }
        };

        let total_samples = (frame_count as u32) * toc.frame_duration.samples_48k();
        if total_samples > MAX_OPUS_PACKET_SAMPLES_48K {
            return Err(OpusCodecError::PacketDurationExceeds120Ms {
                total_samples_48k: total_samples,
            });
        }

        Ok(Self {
            toc,
            frame_count,
            is_vbr,
            has_padding,
            packet_byte_len,
        })
    }

    /// Total decoded PCM samples per channel at 48 kHz (`120..=5760`).
    #[inline]
    pub const fn total_samples_48k(self) -> u32 {
        (self.frame_count as u32) * self.toc.frame_duration.samples_48k()
    }

    /// Total audio duration of this packet.
    #[inline]
    pub const fn duration(self) -> Duration {
        Duration::from_micros((self.frame_count as u64) * self.toc.frame_duration.as_micros())
    }
}

/// Zero-copy parsed RFC 6716 Opus packet containing `1..=48` sub-frames and optional Code 3 padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpusPacket {
    pub toc: OpusToc,
    pub frames: Vec<Bytes>,
    /// Optional trailing padding data byte count `P` (RFC 6716 §3.2.5; `None` means `p = 0`).
    pub padding_data_len: Option<usize>,
}

impl OpusPacket {
    pub fn new(
        mut toc: OpusToc,
        frames: Vec<Bytes>,
        padding_data_len: Option<usize>,
    ) -> OpusCodecResult<Self> {
        toc.frame_count_code =
            canonical_frame_count_code(toc.frame_count_code, &frames, padding_data_len);
        let pkt = Self {
            toc,
            frames,
            padding_data_len,
        };
        pkt.validate()?;
        Ok(pkt)
    }

    pub fn validate(&self) -> OpusCodecResult<()> {
        if self.frames.is_empty() || self.frames.len() > MAX_OPUS_FRAMES_PER_PACKET {
            return Err(OpusCodecError::InvalidFrameCount(self.frames.len()));
        }
        let total_samples = self.total_samples_48k();
        if total_samples > MAX_OPUS_PACKET_SAMPLES_48K {
            return Err(OpusCodecError::PacketDurationExceeds120Ms {
                total_samples_48k: total_samples,
            });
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
        (self.frames.len() as u32) * self.toc.frame_duration.samples_48k()
    }

    /// Total audio duration of this packet.
    #[inline]
    pub fn duration(&self) -> Duration {
        Duration::from_micros((self.frames.len() as u64) * self.toc.frame_duration.as_micros())
    }

    /// Returns `true` if all frames in the packet are zero-length DTX / comfort-noise frames
    /// (e.g. a 1-byte TOC-only packet, RFC 6716 §3.2.2 / §6).
    #[inline]
    pub fn is_dtx(&self) -> bool {
        self.frames.iter().all(Bytes::is_empty)
    }

    /// Detect whether any frame in this packet carries SILK Low-Bit-Rate Redundancy (LBRR / In-Band FEC)
    /// per RFC 6716 §4.2.3 (matching `opus_packet_has_lbrr` in `libopus`).
    ///
    /// CELT-only packets never carry LBRR (`false`). In SILK-only and Hybrid modes, the leading
    /// MSB bits of each frame contain `nb_silk_frames` VAD flag bits followed by 1 `LBRR` flag bit
    /// (repeated for the side channel when `toc.stereo == true`).
    pub fn has_inband_fec(&self) -> bool {
        if self.toc.mode == OpusMode::CeltOnly {
            return false;
        }
        let subframes = self.toc.frame_duration.silk_subframe_count();
        self.frames
            .iter()
            .any(|frame| frame_has_silk_lbrr(frame, subframes, self.toc.stereo))
    }

    /// Pad this packet by appending `additional_bytes` to its wire representation using RFC 6716 §3.2.5
    /// Code 3 padding indicators + zero bytes.
    pub fn with_added_wire_padding(mut self, additional_bytes: usize) -> Self {
        if additional_bytes == 0 {
            return self;
        }
        // Entering Code 3 + padding requires at least 1 frame-count byte (if not already Code 3) + 1 pad-len byte.
        // Here we expose direct control via `padding_data_len`: if `additional_bytes == 1` on an already
        // Code-3 packet, `padding_data_len = Some(0)` adds exactly 1 indicator byte (`0x00`) + 0 data bytes.
        let existing_pad = self.padding_data_len.unwrap_or(0);
        let added_data = if self.padding_data_len.is_some() {
            additional_bytes
        } else {
            additional_bytes.saturating_sub(1)
        };
        self.padding_data_len = Some(existing_pad + added_data);
        self.toc.frame_count_code = OpusFrameCountCode::ArbitraryFrames;
        self
    }
}

fn frame_has_silk_lbrr(frame: &[u8], silk_subframes: u32, stereo: bool) -> bool {
    if frame.is_empty() {
        return false;
    }
    let mut br = MsbBitReader::new(frame);
    // Mid (or Mono) channel: `silk_subframes` VAD bits + 1 LBRR flag bit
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
    // Side channel: `silk_subframes` VAD bits + 1 LBRR flag bit
    if br.skip_bits(silk_subframes).is_err() {
        return false;
    }
    br.read_bit().unwrap_or(false)
}

/// RFC 6716 §3.2.1 1- or 2-byte frame length decoder (`0..=1275`).
pub fn read_frame_length<B: Buf + Clone>(reader: &mut ByteReader<B>) -> OpusCodecResult<usize> {
    let b1 = reader.read_u8()? as usize;
    if b1 < 252 {
        Ok(b1)
    } else {
        let b2 = reader.read_u8()? as usize;
        Ok(b2 * 4 + b1)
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

fn read_padding_data_len<B: Buf + Clone>(reader: &mut ByteReader<B>) -> OpusCodecResult<usize> {
    let mut pad_data_len = 0usize;
    loop {
        let val = reader.read_u8().map_err(|_| {
            OpusCodecError::InvalidCode3Packet("truncated Code 3 padding length".to_owned())
        })?;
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

fn canonical_frame_count_code(
    requested: OpusFrameCountCode,
    frames: &[Bytes],
    padding_data_len: Option<usize>,
) -> OpusFrameCountCode {
    if padding_data_len.is_some()
        || frames.len() >= 3
        || requested == OpusFrameCountCode::ArbitraryFrames
    {
        OpusFrameCountCode::ArbitraryFrames
    } else if frames.len() <= 1 {
        OpusFrameCountCode::SingleFrame
    } else if frames[0].len() == frames[1].len()
        && requested != OpusFrameCountCode::TwoDifferentFrames
    {
        OpusFrameCountCode::TwoEqualFrames
    } else {
        OpusFrameCountCode::TwoDifferentFrames
    }
}

impl WireDecode for OpusPacket {
    type Error = OpusCodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        if !reader.has_remaining() {
            return Err(OpusCodecError::EmptyPacket);
        }
        let toc = OpusToc::from_byte(reader.read_u8()?);

        let (frames, padding_data_len) = match toc.frame_count_code {
            OpusFrameCountCode::SingleFrame => (vec![reader.read_remaining_bytes()], None),
            OpusFrameCountCode::TwoEqualFrames => {
                let rem = reader.remaining();
                if !rem.is_multiple_of(2) {
                    return Err(OpusCodecError::OddCode1PayloadLength(rem));
                }
                let half = rem / 2;
                let f1 = reader.read_bytes(half)?;
                let f2 = reader.read_bytes(half)?;
                (vec![f1, f2], None)
            }
            OpusFrameCountCode::TwoDifferentFrames => {
                let n1 = read_frame_length(reader)?;
                if reader.remaining() < n1 {
                    return Err(OpusCodecError::InvalidCode3Packet(
                        "Code 2 first frame length exceeds remaining packet bytes".to_owned(),
                    ));
                }
                let f1 = reader.read_bytes(n1)?;
                let f2 = reader.read_remaining_bytes();
                (vec![f1, f2], None)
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
                let m = (fc_byte & 0x3F) as usize;
                if m == 0 {
                    return Err(OpusCodecError::InvalidFrameCount(0));
                }

                let pad_opt = if has_pad {
                    Some(read_padding_data_len(reader)?)
                } else {
                    None
                };
                let pad_len = pad_opt.unwrap_or(0);
                if reader.remaining() < pad_len {
                    return Err(OpusCodecError::InvalidCode3Packet(format!(
                        "Code 3 padding data ({pad_len}) exceeds remaining bytes ({})",
                        reader.remaining()
                    )));
                }
                let unpadded_len = reader.remaining() - pad_len;
                let mut frame_reader = reader.split_sub_reader(unpadded_len)?;
                // Consume trailing padding bytes from outer reader
                reader.advance(pad_len)?;

                let mut frames = Vec::with_capacity(m);
                if vbr {
                    let mut lengths = Vec::with_capacity(m - 1);
                    let mut sum = 0usize;
                    for _ in 0..(m - 1) {
                        let n = read_frame_length(&mut frame_reader)?;
                        sum = sum.checked_add(n).ok_or_else(|| {
                            OpusCodecError::InvalidCode3Packet("VBR length sum overflow".to_owned())
                        })?;
                        lengths.push(n);
                    }
                    if sum > frame_reader.remaining() {
                        return Err(OpusCodecError::InvalidCode3Packet(
                            "Code 3 VBR frame lengths exceed unpadded payload".to_owned(),
                        ));
                    }
                    for n in lengths {
                        frames.push(frame_reader.read_bytes(n)?);
                    }
                    frames.push(frame_reader.read_remaining_bytes());
                } else {
                    if !unpadded_len.is_multiple_of(m) {
                        return Err(OpusCodecError::InvalidCode3Packet(format!(
                            "Code 3 CBR payload ({unpadded_len} bytes) is not a multiple of M={m}"
                        )));
                    }
                    let each = unpadded_len / m;
                    for _ in 0..m {
                        frames.push(frame_reader.read_bytes(each)?);
                    }
                }
                (frames, pad_opt)
            }
        };

        let pkt = Self {
            toc,
            frames,
            padding_data_len,
        };
        pkt.validate()?;
        Ok(pkt)
    }
}

impl WireEncode for OpusPacket {
    type Error = OpusCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;

        let m = self.frames.len();
        let force_code3 = self.padding_data_len.is_some()
            || m >= 3
            || self.toc.frame_count_code == OpusFrameCountCode::ArbitraryFrames;

        if !force_code3 && m == 1 {
            writer.write_u8(
                self.toc
                    .with_frame_count_code(OpusFrameCountCode::SingleFrame)
                    .to_byte(),
            );
            writer.write_slice(&self.frames[0]);
            return Ok(());
        }

        if !force_code3 && m == 2 {
            let f0 = &self.frames[0];
            let f1 = &self.frames[1];
            if f0.len() == f1.len()
                && self.toc.frame_count_code != OpusFrameCountCode::TwoDifferentFrames
            {
                writer.write_u8(
                    self.toc
                        .with_frame_count_code(OpusFrameCountCode::TwoEqualFrames)
                        .to_byte(),
                );
                writer.write_slice(f0);
                writer.write_slice(f1);
                return Ok(());
            }
            writer.write_u8(
                self.toc
                    .with_frame_count_code(OpusFrameCountCode::TwoDifferentFrames)
                    .to_byte(),
            );
            write_frame_length(writer, f0.len())?;
            writer.write_slice(f0);
            writer.write_slice(f1);
            return Ok(());
        }

        // Code 3 (CBR or VBR, with optional padding)
        let first_len = self.frames[0].len();
        let is_cbr = self.frames.iter().all(|f| f.len() == first_len);
        let is_vbr = !is_cbr;
        if is_vbr {
            for f in &self.frames[..m - 1] {
                if f.len() > MAX_CODED_FRAME_LEN {
                    return Err(OpusCodecError::FrameLengthTooLarge(f.len()));
                }
            }
        }

        writer.write_u8(
            self.toc
                .with_frame_count_code(OpusFrameCountCode::ArbitraryFrames)
                .to_byte(),
        );
        let fc_byte =
            ((is_vbr as u8) << 7) | ((self.padding_data_len.is_some() as u8) << 6) | (m as u8);
        writer.write_u8(fc_byte);

        if let Some(pad_data_len) = self.padding_data_len {
            write_padding_len_indicators(writer, pad_data_len);
        }
        if is_vbr {
            for f in &self.frames[..m - 1] {
                write_frame_length(writer, f.len())?;
            }
        }
        for f in &self.frames {
            writer.write_slice(f);
        }
        if let Some(pad_data_len) = self.padding_data_len {
            writer.write_zeros(pad_data_len);
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        let payload_sum: usize = self.frames.iter().map(Bytes::len).sum();
        let m = self.frames.len();
        let force_code3 = self.padding_data_len.is_some()
            || m >= 3
            || self.toc.frame_count_code == OpusFrameCountCode::ArbitraryFrames;
        if !force_code3 && m == 1 {
            1 + payload_sum
        } else if !force_code3 && m == 2 {
            let extra = if self.frames[0].len() == self.frames[1].len()
                && self.toc.frame_count_code != OpusFrameCountCode::TwoDifferentFrames
            {
                0
            } else {
                coded_frame_length_size(self.frames[0].len())
            };
            1 + extra + payload_sum
        } else {
            let first_len = self.frames.first().map_or(0, Bytes::len);
            let is_vbr = self.frames.iter().any(|f| f.len() != first_len);
            let vbr_hdr: usize = if is_vbr && m > 1 {
                self.frames[..m - 1]
                    .iter()
                    .map(|f| coded_frame_length_size(f.len()))
                    .sum()
            } else {
                0
            };
            let pad_bytes = self
                .padding_data_len
                .map_or(0, |p| padding_indicator_byte_count(p) + p);
            2 + vbr_hdr + payload_sum + pad_bytes
        }
    }
}
