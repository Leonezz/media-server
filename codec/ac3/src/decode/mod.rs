//! Native AC-3 and Enhanced AC-3 synthesis (TS 102 366, clauses 4–6 and Annex E).
//!
//! One decoder belongs to one consecutive run of complete sync frames. Feed one
//! prior AC-3 frame to restore the 256-sample overlap. For Enhanced AC-3,
//! replay up to [EAC3_PREROLL_BLOCKS] to include transient corrections. Exponent,
//! allocation and coupling reuse never crosses a sync-frame boundary.

mod aht;
mod allocation;
mod block;
mod coupling;
mod enhanced;
mod plan;
mod program;
mod spectrum;
mod spx;
mod transform;
mod transient;

use crate::trailer::{read_aux, remaining};
use bytes::{Buf, Bytes};
use std::ops::Range;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, InspectOptions, InspectReport, StructSchema, WireDecodeWith,
    WireInspectWith, WireSchema,
};

use self::{block::Blocks, plan::FramePlan};
use crate::{Ac3Config, Ac3Error, Ac3Frame, BitStreamInfo, config::DecoderConfig};
pub use aht::{AdaptiveHybridInfo, GaqGain, GaqMode};
pub use coupling::{Amplitude as EnhancedCouplingAmplitude, EnhancedCouplingInfo};
pub use enhanced::{DecodedEac3Frame, Eac3BlockScan, eac3_channel_layout};
pub use program::{DecodedEac3Packet, Eac3Decoder, Eac3FrameBlocks, Eac3Selection};
pub use spx::{SpectralExtensionInfo, SpxBand};
pub use transient::{EAC3_PREROLL_BLOCKS, TransientPhase, TransientSegment, TransientSource};

use crate::{Channel, channel::coded_order};

// The decoder adds the packet offset only once, when taking a snapshot.
// Both production and inspecting cursors share the same bounded frame end.
#[derive(Clone, Copy)]
struct Span {
    before: usize,
    after: usize,
}

impl Span {
    fn bits(self, frame_end: usize) -> Range<usize> {
        frame_end - self.before..frame_end - self.after
    }
}

/// The output layout is knowable before PCM is available.
pub fn channel_layout(config: Ac3Config) -> Vec<Channel> {
    ordered(config.acmod(), config.lfeon(), None)
}

fn ordered(acmod: u8, lfeon: bool, custom: Option<crate::Eac3ChannelMap>) -> Vec<Channel> {
    let mut channels = coded_order(acmod, lfeon, custom);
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
    /// Effective, expanded exponents and BAP (or HEBAP) values, starting at start_bin.
    pub exponents: Vec<u8>,
    pub bit_allocation: Vec<u8>,
    /// Six-block transform and physical source shared by this spectrum.
    pub adaptive_hybrid: Option<AdaptiveHybridInfo>,
    /// Physical bits, counting a packed group once, where it is transmitted.
    pub mantissa_bits: usize,
    /// Combined coarse and fine SNR offset in 3/64 dB units.
    pub snr_offset: i16,
    pub fast_gain_code: u8,
}

/// The two weighted terms at the actual overlap-add operation, after
/// rematrixing, coupling and any requested dynamic range gain, before clipping.
/// A cold decoder contributes zero from its previous window.
#[derive(Clone, PartialEq)]
pub struct Window {
    pub current: Box<[f32; 256]>,
    pub previous: Box<[f32; 256]>,
    /// Additional intervals outside this block needed to reconstruct its
    /// window. In particular AHT mantissas are all carried in block zero.
    pub current_dependencies: Vec<Range<usize>>,
    /// Intervals in the same input as BlockInfo::previous, even after a
    /// PCM-only preroll. Empty for a cold window.
    pub previous_dependencies: Vec<Range<usize>>,
}

impl std::fmt::Debug for Window {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Window").finish_non_exhaustive()
    }
}

/// The coded slot determines which tools apply. A dependent stream can
/// assign its slots to other speakers and PCM output is speaker-sorted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelCoding {
    FullBand,
    LowFrequency,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChannelInfo {
    pub channel: Channel,
    pub coding: ChannelCoding,
    pub block_switch: bool,
    pub dither: bool,
    pub coupling: Option<ChannelCoupling>,
    pub gain_range: u8,
    /// Independent coefficients. Coupled bins belong to the shared spectrum.
    pub spectrum: SpectrumInfo,
    /// Synthesized upper bands and their signalled parameters, if present.
    pub spectral_extension: Option<SpectralExtensionInfo>,
    /// Raw overlap-add terms, before any time-domain correction.
    pub window: Window,
    /// Final pre-noise corrections in ascending sample order.
    pub transient: Vec<TransientSegment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelCoupling {
    Standard,
    Enhanced(EnhancedCouplingInfo),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CouplingInfo {
    /// Exclusive end of each merged coupling band, in transform bins.
    pub band_ends: Vec<u16>,
    /// Empty for enhanced coupling, which does not use stereo phase flags.
    pub phase_flags: Vec<bool>,
    pub spectrum: SpectrumInfo,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BlockInfo {
    /// Physical [start, end) relative to the input frame or packet, including side information.
    pub start_bit: usize,
    pub end_bit: usize,
    /// Coded range of the block that supplied the previous window for this
    /// substream. For the first temporal block it refers to the preceding
    /// input, otherwise to this input. None means the history was reset.
    pub previous: Option<Range<usize>>,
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

/// Physical inputs of one set of overlap tails. AHT and enhanced coupling can refer to earlier
/// intervals, in the same speaker order as the synthesis buffers.
#[derive(Clone, Debug)]
struct BlockOrigin {
    inputs_back: usize,
    coded: Range<usize>,
    dependencies: Vec<Vec<Range<usize>>>,
}

impl BlockOrigin {
    fn for_slot(&self, slot: usize) -> Vec<Range<usize>> {
        self.dependencies.get(slot).cloned().unwrap_or_default()
    }
}

/// Cross-frame history includes window tails and pending E-AC-3 time scaling.
/// A failed CRC, malformed block, short frame or trailing bytes never changes it.
#[derive(Clone, Debug, Default)]
pub struct Decoder {
    config: Option<DecoderConfig>,
    overlap: Vec<[f32; 256]>,
    previous: Option<BlockOrigin>,
    transients: transient::History,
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
        self.previous = None;
        self.transients = transient::History::default();
    }

    fn next_input(&mut self) {
        if let Some(previous) = &mut self.previous {
            previous.inputs_back += 1;
        }
        self.transients.next_input();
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
        let frame_end = self.offset + end_bit;
        state.announce_transients(self.decoder, frame_end);
        let stride = channels * 256;
        let mut samples = vec![0.; stride * n];
        if let Some(blocks) = &mut self.blocks {
            blocks.reserve(n);
        }
        for (idx, pcm) in samples.chunks_exact_mut(stride).enumerate() {
            let start = self.offset + end_bit - remaining(b);
            state.read(b, idx as u8)?;
            let end = self.offset + end_bit - remaining(b);
            // PCM preroll keeps origins only for outgoing tails and
            // unmodified blocks that a pending transient can still read.
            if self.blocks.is_none() && idx + 1 < n && !self.decoder.transients.active() {
                state.synthesize(self.decoder, pcm, None);
                continue;
            }
            let current = state.origin(start..end, frame_end);
            let previous = self.decoder.previous.take();
            let mut info = self.blocks.as_mut().and_then(|blocks| {
                blocks.push(state.info(&current, previous.as_ref(), frame_end));
                blocks.last_mut()
            });
            state.synthesize(self.decoder, pcm, info.as_deref_mut());
            self.decoder
                .transients
                .apply(pcm, &current, previous.as_ref(), info);
            self.decoder.previous = Some(current);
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
