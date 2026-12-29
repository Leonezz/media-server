//! Native AC-3 and Enhanced AC-3 synthesis (TS 102 366, clauses 4–6 and Annex E).
//!
//! One decoder belongs to one consecutive run of complete sync frames. Feed one
//! prior frame after seeking to restore the 256-sample overlap. Exponent,
//! allocation and coupling reuse never crosses a sync-frame boundary.

mod allocation;
mod block;
mod coupling;
mod enhanced;
mod plan;
mod primary;
mod spectrum;
mod transform;

use crate::trailer::{read_aux, remaining};
use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, InspectOptions, InspectReport, StructSchema, WireDecodeWith,
    WireInspectWith, WireSchema,
};

use self::{block::Blocks, plan::FramePlan};
use crate::{Ac3Config, Ac3Error, Ac3Frame, BitStreamInfo, config::DecoderConfig};
pub use enhanced::{DecodedEac3Frame, eac3_channel_layout};
pub use primary::DecodedEac3Primary;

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

fn coded_order(acmod: u8, lfeon: bool) -> Vec<Channel> {
    use Channel::*;
    let mut channels = match acmod {
        0 => vec![DualMono1, DualMono2],
        1 => vec![FrontCenter],
        2 => vec![FrontLeft, FrontRight],
        3 => vec![FrontLeft, FrontCenter, FrontRight],
        4 => vec![FrontLeft, FrontRight, BackCenter],
        5 => vec![FrontLeft, FrontCenter, FrontRight, BackCenter],
        6 => vec![FrontLeft, FrontRight, SideLeft, SideRight],
        7 => vec![FrontLeft, FrontCenter, FrontRight, SideLeft, SideRight],
        _ => unreachable!("validated channel mode"),
    };
    if lfeon {
        channels.push(LowFrequency);
    }
    channels
}

/// The output layout is knowable before PCM is available.
pub fn channel_layout(config: Ac3Config) -> Vec<Channel> {
    ordered(config.acmod(), config.lfeon())
}

fn ordered(acmod: u8, lfeon: bool) -> Vec<Channel> {
    let mut channels = coded_order(acmod, lfeon);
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
    /// Physical [start, end) relative to the input frame or packet, including side information.
    pub start_bit: usize,
    pub end_bit: usize,
    /// Last signalled gain word per programme, or None for implicit unity.
    pub dynamic_range: [Option<u8>; 2],
    /// Effective bands with at least one pair of independent bins in this block.
    pub rematrix: [bool; 4],
    pub coupling: Option<CouplingInfo>,
    /// Same order as the interleaved samples.
    pub channels: Vec<ChannelInfo>,
}

/// Reconstructed interleaved samples and their validated source header.
/// The playback path retains no per-block spectrum or coupling snapshots.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedPcm<H> {
    pub header: H,
    pub samples: Vec<f32>,
    pub channels: Vec<Channel>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DecodedFrame {
    pub frame: Ac3Frame,
    /// 1536 interleaved samples per channel, without downmixing.
    pub samples: Vec<f32>,
    pub channels: Vec<Channel>,
    pub blocks: [BlockInfo; 6],
}

impl DecodedFrame {
    fn from_pcm(pcm: DecodedPcm<Ac3Frame>, blocks: Vec<BlockInfo>) -> Self {
        Self {
            frame: pcm.header,
            samples: pcm.samples,
            channels: pcm.channels,
            blocks: blocks.try_into().expect("six chunks per sync frame"),
        }
    }
}

/// Cross-frame history consists solely of the previous window tails.
/// A failed CRC, malformed block, short frame or trailing bytes never changes it.
#[derive(Clone, Debug, Default)]
pub struct Decoder {
    config: Option<DecoderConfig>,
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
        self.decode_record(input, DecodedFrame::from_pcm)
    }

    pub fn decode_pcm(&mut self, input: &[u8]) -> Result<DecodedPcm<Ac3Frame>, Ac3Error> {
        self.pcm_record(input, None)
    }

    pub fn inspect(&mut self, input: Bytes) -> InspectReport<DecodedFrame, Ac3Error> {
        self.inspect_with_options(input, InspectOptions::default())
    }

    pub fn inspect_with_options(
        &mut self,
        input: Bytes,
        options: InspectOptions,
    ) -> InspectReport<DecodedFrame, Ac3Error> {
        self.inspect_record(input, options, DecodedFrame::from_pcm)
    }

    // Only exact parsing may commit the candidate. The frame grammar
    // validates CRC before returning, and Wire checks the final suffix.
    fn pcm_record<H>(
        &mut self,
        input: &[u8],
        blocks: Option<&mut Vec<BlockInfo>>,
    ) -> Result<DecodedPcm<H>, Ac3Error>
    where
        DecodedPcm<H>: for<'a> WireDecodeWith<Pending<'a>, Error = Ac3Error>,
    {
        let mut candidate = self.clone();
        let output = DecodedPcm::decode_with_exact(
            input,
            Pending {
                decoder: &mut candidate,
                blocks,
                offset: 0,
            },
        )?;
        *self = candidate;
        Ok(output)
    }

    fn decode_record<H, T>(
        &mut self,
        input: &[u8],
        finish: fn(DecodedPcm<H>, Vec<BlockInfo>) -> T,
    ) -> Result<T, Ac3Error>
    where
        DecodedPcm<H>: for<'a> WireDecodeWith<Pending<'a>, Error = Ac3Error>,
    {
        let mut blocks = Vec::new();
        let pcm = self.pcm_record(input, Some(&mut blocks))?;
        Ok(finish(pcm, blocks))
    }

    fn inspect_record<H, T>(
        &mut self,
        input: Bytes,
        options: InspectOptions,
        finish: fn(DecodedPcm<H>, Vec<BlockInfo>) -> T,
    ) -> InspectReport<T, Ac3Error>
    where
        DecodedPcm<H>: for<'a> WireInspectWith<Pending<'a>, Error = Ac3Error>,
    {
        let mut candidate = self.clone();
        let mut blocks = Vec::new();
        let report = DecodedPcm::inspect_bytes_with_options(
            input,
            Pending {
                decoder: &mut candidate,
                blocks: Some(&mut blocks),
                offset: 0,
            },
            options,
        );
        InspectReport {
            parsed: report.parsed.map(|pcm| {
                *self = candidate;
                finish(pcm, blocks)
            }),
            tree: report.tree,
        }
    }
}

// Block storage belongs to the caller, never to the history cloned for a seek.
// Offset is the syncframe's bit position within a multi-service packet.
struct Pending<'a> {
    decoder: &'a mut Decoder,
    blocks: Option<&'a mut Vec<BlockInfo>>,
    offset: usize,
}

impl Pending<'_> {
    fn read_blocks(
        &mut self,
        b: &mut impl BitCursor,
        end_bit: usize,
        config: DecoderConfig,
        seed: u16,
        plan: Option<FramePlan>,
    ) -> Result<Vec<f32>, Ac3Error> {
        let n = plan.as_ref().map_or(6, |p| p.blocks.len());
        let channels = usize::from(config.channels());
        if self.decoder.config != Some(config) {
            self.decoder.reset();
            self.decoder.overlap.resize(channels, [0.; 256]);
            self.decoder.config = Some(config);
        }
        let mut state = Blocks::new(config, seed, plan);
        let stride = channels * 256;
        let mut samples = vec![0.; stride * n];
        if let Some(blocks) = &mut self.blocks {
            blocks.reserve(n);
        }
        for (idx, pcm) in samples.chunks_exact_mut(stride).enumerate() {
            let start = self.offset + end_bit - remaining(b);
            b.scope_indexed(Syntax::F.audblk, idx as u32, |b| {
                state.read(b, idx as u8, self.decoder, pcm)
            })?;
            if let Some(blocks) = &mut self.blocks {
                blocks.push(state.info(start, self.offset + end_bit - remaining(b)));
            }
        }
        Ok(samples)
    }
}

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
    doc = "Frame body between the six-byte header and crc2, in most-significant-bit order."
)]
#[wire_scope(
    audblk,
    doc = "One 256-sample audio block in coding order. AC-3 has six blocks per frame and Enhanced AC-3 signals the block count.",
    syntax = "4.3.3",
    semantics = "4.4.3",
    syntax = "Annex E.1.2.4",
    semantics = "Annex E.1.3.3"
)]
#[wire_scope(
    fill,
    doc = "Partition of unused padding bits between the end of audblk[5] and the start of user auxiliary data (or auxdatae when auxdatae is clear).",
    syntax = "4.3.4",
    semantics = "4.4.4"
)]
struct Syntax;

impl WireDecodeWith<Pending<'_>> for DecodedPcm<Ac3Frame> {
    type Error = Ac3Error;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        ctx: Pending<'_>,
    ) -> Result<Self, Ac3Error> {
        Self::decode_wire_with(c, ctx)
    }
}

impl WireInspectWith<Pending<'_>> for DecodedPcm<Ac3Frame> {
    type Error = Ac3Error;
    const SCHEMA: &'static StructSchema = &Ac3Frame::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: Pending<'_>) -> Result<Self, Ac3Error> {
        let f = Syntax::F;
        let mut pending = ctx;
        let (frame, samples) = Ac3Frame::read_with(c, |body, header| {
            let body_len = header.frame_size() - 8;
            let available = body.remaining();
            let mut tail = [0; 2];
            body.peek_tail(&mut tail);
            body.msb_bits(f.bits, available, |b| {
                let bsi = b.scope(Ac3Frame::F.bsi, |b| BitStreamInfo::read(b, header.bsid))?;
                let config = header.config(&bsi)?;
                let samples = pending.read_blocks(
                    b,
                    48 + available * 8,
                    config.decoder_config(),
                    header.crc1,
                    None,
                )?;
                let auxdatal = b.scope(Ac3Frame::F.auxdata, |b| {
                    read_aux(
                        b,
                        available == body_len,
                        u16::from_be_bytes(tail),
                        f.fill,
                        Ac3Frame::F.crcrsv,
                    )
                })?;
                Ok::<_, Ac3Error>((bsi, auxdatal, samples))
            })
        })?;
        frame.validate_crc()?;
        Ok(Self {
            header: frame,
            samples,
            channels: channel_layout(frame.config()),
        })
    }
}
