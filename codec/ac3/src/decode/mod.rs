//! Native AC-3 synthesis and block evidence, ETSI TS 102 366 V1.4.1, clauses 4–6.
//!
//! One decoder belongs to one consecutive run of complete sync frames. Feed one
//! prior frame after seeking to restore the 256-sample overlap. Exponent,
//! allocation and coupling reuse never crosses a sync-frame boundary.

mod allocation;
mod block;
mod coupling;
mod spectrum;
mod transform;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, InspectOptions, InspectReport, StructSchema, WireDecodeWith,
    WireInspectWith, WireSchema,
};

use self::block::Blocks;
use crate::{Ac3Config, Ac3Error, Ac3Frame, BitStreamInfo, SAMPLES_PER_FRAME};

/// PCM order. The two programmes in 1+1 mode are not a stereo pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Channel {
    DualMono1,
    DualMono2,
    FrontLeft,
    FrontRight,
    FrontCenter,
    LowFrequency,
    BackCenter,
    SideLeft,
    SideRight,
}

fn coded_order(config: Ac3Config) -> Vec<Channel> {
    use Channel::*;
    let mut channels = match config.acmod() {
        0 => vec![DualMono1, DualMono2],
        1 => vec![FrontCenter],
        2 => vec![FrontLeft, FrontRight],
        3 => vec![FrontLeft, FrontCenter, FrontRight],
        4 => vec![FrontLeft, FrontRight, BackCenter],
        5 => vec![FrontLeft, FrontCenter, FrontRight, BackCenter],
        6 => vec![FrontLeft, FrontRight, SideLeft, SideRight],
        7 => vec![FrontLeft, FrontCenter, FrontRight, SideLeft, SideRight],
        _ => unreachable!("checked by Ac3Config"),
    };
    if config.lfeon() {
        channels.push(LowFrequency);
    }
    channels
}

/// The output layout is knowable before PCM is available.
pub fn channel_layout(config: Ac3Config) -> Vec<Channel> {
    let mut channels = coded_order(config);
    channels.sort_unstable();
    channels
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpectrumInfo {
    /// Half-open interval in the 256 transform bins.
    pub start_bin: u16,
    pub end_bin: u16,
    /// 0 = reuse, 1 = D15, 2 = D25, 3 = D45 (table 6.4).
    pub exponent_strategy: u8,
    /// Effective, expanded exponents and BAP values, starting at start_bin.
    pub exponents: Vec<u8>,
    pub bit_allocation: Vec<u8>,
    /// Physical bits, counting a packed group once, where it is transmitted.
    pub mantissa_bits: usize,
    /// Combined coarse and fine SNR offset in 3/64 dB units.
    pub snr_offset: i16,
    pub fast_gain_code: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelInfo {
    pub channel: Channel,
    pub block_switch: bool,
    pub dither: bool,
    pub coupled: bool,
    pub gain_range: u8,
    /// Independent coefficients. Coupled bins belong to the shared spectrum.
    pub spectrum: SpectrumInfo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CouplingInfo {
    /// Exclusive end of each merged coupling band, in transform bins.
    pub band_ends: Vec<u16>,
    pub phase_flags: Vec<bool>,
    pub spectrum: SpectrumInfo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockInfo {
    /// Physical [start, end) relative to the sync word, including side information.
    pub start_bit: usize,
    pub end_bit: usize,
    /// Last signalled gain word per programme, or None for implicit unity.
    pub dynamic_range: [Option<u8>; 2],
    pub rematrix: [bool; 4],
    pub coupling: Option<CouplingInfo>,
    /// Same order as the interleaved samples.
    pub channels: Vec<ChannelInfo>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedFrame {
    pub frame: Ac3Frame,
    /// 1536 interleaved samples per channel, without downmixing.
    pub samples: Vec<f32>,
    pub channels: Vec<Channel>,
    pub blocks: [BlockInfo; 6],
}

/// Cross-frame history consists solely of the previous window tails.
/// A failed CRC, malformed block, short frame or trailing bytes never changes it.
#[derive(Clone, Debug, Default)]
pub struct Decoder {
    config: Option<Ac3Config>,
    overlap: Vec<[f32; 256]>,
    drc: bool,
    unclipped: bool,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply per-block line-mode dynamic range words before the transform.
    /// Disabled by default to preserve coded levels for analysis.
    pub fn with_dynamic_range(mut self, enabled: bool) -> Self {
        self.drc = enabled;
        self
    }

    /// Preserve excursions beyond digital full scale in f32 for measurement.
    /// The default saturates after overlap/add as required by clause 6.9.4.
    /// Neither setting clips the stored window tail.
    pub fn with_unclipped_output(mut self, enabled: bool) -> Self {
        self.unclipped = enabled;
        self
    }

    pub fn reset(&mut self) {
        self.config = None;
        self.overlap.clear();
    }

    pub fn decode(&mut self, input: &[u8]) -> Result<DecodedFrame, Ac3Error> {
        let mut candidate = self.clone();
        let output = DecodedFrame::decode_with_exact(input, Pending(&mut candidate))?;
        *self = candidate;
        Ok(output)
    }

    pub fn inspect(&mut self, input: Bytes) -> InspectReport<DecodedFrame, Ac3Error> {
        self.inspect_with_options(input, InspectOptions::default())
    }

    pub fn inspect_with_options(
        &mut self,
        input: Bytes,
        options: InspectOptions,
    ) -> InspectReport<DecodedFrame, Ac3Error> {
        let mut candidate = self.clone();
        let report =
            DecodedFrame::inspect_bytes_with_options(input, Pending(&mut candidate), options);
        if report.parsed.is_ok() {
            *self = candidate;
        }
        report
    }
}

// The candidate is private so callers cannot commit it before exact-record
// validation has checked the suffix.
struct Pending<'a>(&'a mut Decoder);

/// Decoded AC-3 sync frame body layout covering BSI, six sequential audio blocks, and auxiliary data bits.
#[derive(WireSchema)]
#[wire(
    id = "frame",
    spec = media_standards::ETSI_TS_102_366_V141,
    syntax = "4.3",
    semantics = "4.4"
)]
#[wire_scope(
    bits,
    local,
    doc = "MSB bit-stream reader scope over the frame body between the 6-byte header and crc2."
)]
#[wire_scope(
    audblk,
    doc = "One of six sequential 256-sample coded audio blocks in the sync frame.",
    syntax = "4.3.3",
    semantics = "4.4.3"
)]
#[wire_scope(
    fill,
    doc = "Partition of unused padding bits between the end of audblk[5] and the start of user auxiliary data (or auxdatae when auxdatae is clear).",
    syntax = "4.3.4",
    semantics = "4.4.4"
)]
#[wire_scope(
    user_data,
    doc = "Partition of user auxiliary data bits of length auxdatal positioned immediately before auxdatal.",
    syntax = "4.3.4",
    semantics = "4.4.4"
)]
#[wire_scope(
    word,
    local,
    doc = "Up-to-64-bit inspection chunk grouping consecutive auxiliary or fill bits."
)]
#[wire_transient(
    auxbits,
    hex,
    doc = "Up to 64 bits of auxiliary fill or user data.",
    syntax = "4.3.4",
    semantics = "4.4.4"
)]
struct Syntax;

impl WireDecodeWith<Pending<'_>> for DecodedFrame {
    type Error = Ac3Error;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        ctx: Pending<'_>,
    ) -> Result<Self, Ac3Error> {
        Self::decode_wire_with(c, ctx)
    }
}

impl WireInspectWith<Pending<'_>> for DecodedFrame {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Ac3Frame::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: Pending<'_>) -> Result<Self, Ac3Error> {
        let f = Syntax::F;
        let d = ctx.0;
        let (frame, (samples, blocks)) = Ac3Frame::read_with(c, |body, header| {
            let body_len = header.frame_size() - 8;
            let available = body.remaining();
            let mut tail = [0; 2];
            body.peek_tail(&mut tail);
            body.msb_bits(f.bits, available, |b| {
                let bsi = b.scope(Ac3Frame::F.bsi, |b| BitStreamInfo::read(b, header.bsid))?;
                let config = header.config(&bsi)?;
                if !d.config.is_some_and(|old| old.same_decoder_config(&config)) {
                    d.reset();
                    d.overlap.resize(usize::from(config.channels()), [0.0; 256]);
                }
                d.config = Some(config);
                let mut state = Blocks::new(config, header.crc1);
                let stride = usize::from(config.channels()) * 256;
                let mut samples =
                    vec![0.; usize::from(config.channels()) * SAMPLES_PER_FRAME as usize];
                let mut blocks = Vec::with_capacity(6);
                for (idx, pcm) in samples.chunks_exact_mut(stride).enumerate() {
                    let start_bit = 48 + available * 8 - remaining(b);
                    let block = b.scope_indexed(f.audblk, idx as u32, |b| {
                        state.read(b, idx as u8, start_bit, d, pcm)
                    })?;
                    blocks.push(block);
                }
                let auxdatal = b.scope(Ac3Frame::F.auxdata, |b| {
                    read_aux(b, available == body_len, u16::from_be_bytes(tail))
                })?;
                Ok::<_, Ac3Error>((bsi, auxdatal, (samples, blocks)))
            })
        })?;
        frame.validate_crc()?;
        Ok(Self {
            frame,
            samples,
            channels: channel_layout(frame.config()),
            blocks: blocks.try_into().expect("six chunks per sync frame"),
        })
    }
}

/// BitCursor provides has_bits on both borrowed and tracing readers. The
/// largest permitted sync frame is 1920 words (table 4.13).
fn remaining(b: &impl BitCursor) -> usize {
    let (mut low, mut high) = (0, 1920 * 16 + 1);
    while low + 1 < high {
        let mid = (low + high) / 2;
        if b.has_bits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    low
}

fn read_aux(b: &mut impl BitCursor, complete: bool, tail: u16) -> Result<Option<u16>, Ac3Error> {
    let f = Syntax::F;
    let left = remaining(b);
    // Look ahead at the two flags immediately before CRC2 to locate the
    // variable-width fill. Consume the actual fields only on the shared cursor.
    let present = complete && tail & 2 != 0;
    let overhead = if present { 16 } else { 2 };
    let available = if complete {
        left.saturating_sub(overhead)
    } else {
        left
    };
    let data = if present {
        usize::from(tail >> 2).min(available)
    } else {
        0
    };
    if available > data {
        b.scope(f.fill, |b| read_aux_bits(b, available - data))?;
    }
    if data > 0 {
        b.scope(f.user_data, |b| read_aux_bits(b, data))?;
    }
    let length = if present {
        Some(b.try_map_bits(Ac3Frame::F.auxdatal, 14, |v| {
            let bits = v as u16;
            if usize::from(bits) > available {
                return Err(Ac3Error::InvalidAuxLength { bits, available });
            }
            Ok(bits)
        })?)
    } else {
        None
    };
    b.bit(Ac3Frame::F.auxdatae)?;
    b.bit(Ac3Frame::F.crcrsv)?;
    Ok(length)
}

fn read_aux_bits(b: &mut impl BitCursor, count: usize) -> Result<(), Ac3Error> {
    for (idx, chunk) in (0..count).step_by(64).enumerate() {
        b.scope_indexed(Syntax::F.word, idx as u32, |b| {
            b.bits(Syntax::F.auxbits, (count - chunk).min(64) as u32)
        })?;
    }
    Ok(())
}
