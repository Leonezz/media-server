//! AAC raw data blocks and synthesis (ISO/IEC 14496-3, subpart 4).
//!
//! Each decoder owns one continuous elementary stream. Configuration and
//! packet boundaries come from the caller. Syntax positions are in bits from
//! the start of the raw data block, excluding any transport header.

mod adts;
mod bands;
mod books;
mod checksum;
mod filterbank;
mod huffman;
mod ld_mps;
mod prediction;
mod qmf;
mod sbr;
mod spectral;
mod syntax;

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use thiserror::Error;
use wire_codec::{
    ByteReader, InspectOptions, InspectReport, SyntaxTree, WireCodecError, WireInspectWith,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::{
    mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
    raw_data_block::{AacCoreConfig, AacCoreConfigError, LowDelayProfile},
};
pub use adts::AdtsBlock;
use filterbank::Overlap;
pub use filterbank::origins::{WindowInput, WindowSpan};
pub use ld_mps::{SpatialError, SpatialReconstruction};
pub use prediction::PredictionSource;
pub use sbr::{
    Envelope, LowDelayGrid, PendingSbr, PsEnvelope, PsEvidence, SbrEvidence, SbrHeaderSource,
    SbrStartup,
};
pub use syntax::{
    CouplingEvidence, CouplingPoint, CouplingTarget, ExtensionPayload, ExtensionType,
    LongTermPrediction, LtpCoefficient, LtpLag, MainPrediction, Prediction, PredictorResetGroup,
    RawDataBlock, RawInspector, SsrAdjustment, SsrGainBand, SsrGainControl, SsrGainWindow,
    SsrLevel, SsrLocation, spatial,
};

/// Which extension state a cold parser could not recover from this block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbrReference {
    FrequencyTables,
    Envelope,
    StereoHeader,
    StereoParameters,
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("AAC configuration: {0}")]
    Config(#[from] AacCoreConfigError),
    #[error("AAC low-delay MPEG Surround: {0}")]
    Spatial(#[from] SpatialError),
    #[error("AAC raw data block: {0}")]
    Wire(#[from] WireCodecError),
    #[error("AAC program configuration: {0}")]
    Program(#[source] crate::errors::AACCodecError),
    #[error("AAC transport header: {0}")]
    Adts(#[source] crate::errors::AACCodecError),
    #[error("AAC CRC at bit {bit}: expected {expected:#06x}, got {actual:#06x}")]
    Checksum {
        bit: usize,
        expected: u16,
        actual: u16,
    },
    #[error("AAC raw data block of {bytes} bytes exceeds the limit of {limit} bytes")]
    FrameSize { bytes: usize, limit: usize },
    #[error("invalid AAC {field} at bit {bit}: {value}")]
    Invalid {
        field: &'static str,
        bit: usize,
        value: i64,
    },
    #[error("unsupported AAC {tool} at bit {bit}")]
    Unsupported { tool: &'static str, bit: usize },
    #[error("AAC extension at bit {bit} needs an earlier header or differential reference")]
    MissingHeader { bit: usize, reference: SbrReference },
    #[error("AAC Main {owner} needs earlier prediction state at line {line}")]
    MissingPrediction {
        owner: PredictionSource,
        line: usize,
    },
    #[error("AAC LTP {owner} needs earlier samples for lag {lag}")]
    MissingLtp { owner: PredictionSource, lag: u16 },
    #[error("AAC needs the previous block's overlap after a discontinuity")]
    MissingOverlap,
    #[error("AAC element at bit {bit} does not fit the {channels}-channel layout")]
    Layout { bit: usize, channels: usize },
    #[error("AAC channel {channel} produced a non-finite signal")]
    NonFinite { channel: u8 },
}

impl Diagnostic for DecodeError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Spatial(ref e) => return e.diagnostic(),
            Self::Config(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::Program(ref e) | Self::Adts(ref e) => return e.diagnostic(),
            Self::Checksum {
                bit,
                expected,
                actual,
            } => reason!("aac.checksum", bit, expected, actual),
            Self::FrameSize { bytes, limit } => reason!("aac.frame_size", bytes, limit),
            Self::Invalid { field, bit, value } => reason!("aac.invalid_field", field, bit, value),
            Self::Unsupported { bit, .. } => reason!("aac.unsupported_tool", bit),
            Self::MissingHeader { bit, .. } => reason!("aac.missing_header", bit),
            Self::MissingPrediction { owner, line } => match owner {
                PredictionSource::Output(channel) => {
                    reason!("aac.missing_prediction", channel, line)
                }
                PredictionSource::Coupling(tag) => {
                    reason!("aac.missing_coupling_prediction", tag, line)
                }
            },
            Self::MissingLtp { owner, lag } => match owner {
                PredictionSource::Output(channel) => reason!("aac.missing_ltp", channel, lag),
                PredictionSource::Coupling(tag) => reason!("aac.missing_coupling_ltp", tag, lag),
            },
            Self::MissingOverlap => reason!("aac.missing_overlap"),
            Self::Layout { bit, channels } => reason!("aac.channel_layout", bit, channels),
            Self::NonFinite { channel } => reason!("aac.non_finite", channel),
        })
    }
}

/// 2-bit transform window sequence selector in ics_info().
#[derive(Clone, Copy, Debug, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(
    rename_all = "SCREAMING_SNAKE_CASE",
    table = "aac.window_sequence",
    spec = media_standards::ISO_14496_3_2019,
    clause = "4.5.2"
)]
pub enum WindowSequence {
    /// Single long MDCT block (1024/960 or 512/480 samples).
    #[inspect(value = 0)]
    OnlyLong,
    /// Long-to-short transition window.
    #[inspect(value = 1)]
    LongStart,
    /// Eight consecutive short MDCT blocks (128 or 120 samples each).
    #[inspect(value = 2)]
    EightShort,
    /// Short-to-long transition window.
    #[inspect(value = 3)]
    LongStop,
}

/// Effective MDCT window after interpreting window_shape for the core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowShape {
    Sine,
    KaiserBessel,
    LowOverlap,
    /// Fixed asymmetric low-delay window, inferred from the ELD profile.
    Eld,
}

/// Stereo reconstruction actually applied to a band. The transmitted
/// ms_used flag also controls intensity phase and PNS correlation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StereoBand {
    Independent,
    MidSide,
    Intensity,
    CorrelatedNoise,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BandEvidence {
    pub window: u8,
    pub band: u8,
    /// Half-open range in the channel's deinterleaved spectral arrays.
    pub lines: Range<usize>,
    pub codebook: u8,
    /// Reconstructed DPCM scalefactor, intensity position or PNS energy index.
    pub scalefactor: i16,
    /// Inverse quantization multiplier, signed stereo ratio or noise amplitude.
    pub gain: f32,
    /// Sum of squared spectral values after stereo, PNS and TNS.
    pub energy: f32,
    pub ms_used: bool,
    pub stereo: StereoBand,
    pub noise: bool,
    /// Codewords, signs and escapes. Empty when no coefficients were sent.
    pub bits: Range<usize>,
    /// Differential codeword, or the first absolute noise energy.
    pub scale_bits: Range<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TnsFilter {
    pub window: u8,
    pub bits: Range<usize>,
    pub lines: Range<usize>,
    pub reverse: bool,
    /// LPC coefficients in ascending delay order, without the leading one.
    pub coefficients: Vec<f32>,
}

impl TnsFilter {
    // ISO/IEC 14496-3 §4.6.9.4. The largest supported order also
    // bounds the LPC conversion and the synthesis delay line.
    const MAIN_LONG_ORDER: usize = 20;
    const OTHER_LONG_ORDER: usize = 12;
    const SHORT_ORDER: usize = 7;

    fn max_order(config: AacCoreConfig, short: bool) -> usize {
        if short {
            Self::SHORT_ORDER
        } else if config.is_main() {
            Self::MAIN_LONG_ORDER
        } else {
            Self::OTHER_LONG_ORDER
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct ChannelEvidence {
    /// Output index after rearranging elements into interleaved speaker order.
    pub channel: u8,
    pub element: &'static str,
    /// The element instance tag is absent in the ordered ELD syntax.
    pub tag: Option<u8>,
    /// Coded identifier, tag and shared window control. Empty for an ELD SCE.
    pub header_bits: Range<usize>,
    /// The individual_channel_stream, excluding the shared header.
    pub bits: Range<usize>,
    pub common_window: bool,
    pub ms_mask_present: crate::raw_data_block::MsMask,
    pub global_gain: u8,
    pub window_sequence: WindowSequence,
    pub window_shape: WindowShape,
    /// Sequence and shape selector in ics_info. ELD implies both.
    pub window_bits: Option<Range<usize>>,
    /// Peer ICS actually read by a stereo transform for this output.
    stereo_peer: Option<Range<usize>>,
    pub max_sfb: u8,
    /// Profile-specific controls from this channel's own or shared ics_info().
    pub prediction: Prediction,
    pub window_groups: Vec<u8>,
    pub tns_filters: Vec<TnsFilter>,
    /// Per-channel SSR gain changes. A transmitted zero-band control is
    /// distinct from an absent gain_control_data_present flag.
    pub gain_control: Option<SsrGainControl>,
    pub pulses: u8,
    /// One entry per window and scalefactor band, in transmission order.
    pub bands: Vec<BandEvidence>,
    /// Corrected for pulse escapes, separated into natural window order.
    pub quantized: Vec<i16>,
    /// Input to the inverse transform, after stereo, PNS and TNS.
    pub spectrum: Vec<f32>,
    /// Unwindowed transform samples in window order. SSR groups these by
    /// PQF band first, then by window within the band.
    pub imdct: Vec<f32>,
    /// Full-rate contribution including short overlaps, ELD or SSR filter tails.
    pub windowed: Vec<f32>,
    /// Sum of prior window tails added to the first N current samples.
    pub overlap: Vec<f32>,
    /// Input intervals for the final two-term sum, when requested and
    /// when no later coupling or extension filter changes this output.
    pub windows: Vec<WindowSpan>,
}

/// Coded inputs grouped by the point where they enter a core output.
/// Ranges are relative to the start of the raw data block.
#[derive(Debug, PartialEq, Eq)]
pub struct CoreInputs {
    /// Inputs to this channel's inverse transform, including spectral CCEs.
    pub transform: Vec<Range<usize>>,
    /// Independently switched CCEs enter after the channel's overlap-add.
    pub independent: Vec<Range<usize>>,
}

/// Synthesis active for this block, including extensions carried across
/// access units. Only the current block's actual packets appear in `sbr`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputProfile {
    Main,
    Ssr,
    Ltp,
    Lc,
    Ld,
    Eld,
    EldSbr,
    EldMps(SpatialReconstruction),
    He,
    HeV2,
}

#[derive(Debug)]
pub struct DecodedFrame {
    pub profile: OutputProfile,
    pub first_element: &'static str,
    /// Extension types and physical payload positions in stream order.
    pub extensions: Vec<ExtensionPayload>,
    /// Untrimmed interleaved PCM in normalized sample units. The order is
    /// given by `AacCoreConfig::speakers`, or L/R after stereo expansion.
    pub pcm: Vec<f32>,
    pub channels: Vec<ChannelEvidence>,
    /// Auxiliary channel elements and their actual routed gain lists.
    pub coupling: Vec<CouplingEvidence>,
    pub sbr: Vec<SbrEvidence>,
    pub pending_sbr: Vec<PendingSbr>,
    pub tree: Option<SyntaxTree>,
}

/// A newly encountered element can start with zeros only at a known
/// stream boundary. An optional CCE may first appear long after a loss.
#[derive(Clone, Copy)]
enum Origin {
    StreamStart,
    AfterLoss,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SynthesisMode {
    Preroll,
    Playback,
    Verify,
    Analyze,
}

/// The block ordinal advances history independently of its physical
/// offset. One ADTS payload may contain several blocks separated by CRCs.
#[derive(Clone, Copy)]
struct PayloadBlock {
    index: usize,
    bit_offset: usize,
}

pub struct Decoder {
    config: AacCoreConfig,
    origin: Origin,
    history: Vec<Overlap>,
    coupling_history: Vec<Arc<prediction::CouplingTail>>,
    predictors: prediction::History,
    sbr: Vec<sbr::Channel>,
    spatial: Option<Box<ld_mps::State>>,
    sbr_startup: SbrStartup,
    frame_index: u64,
    initial_window_shape: Option<WindowShape>,
    track_windows: bool,
}

impl Decoder {
    pub fn try_new(asc: &AudioSpecificConfig) -> Result<Self, DecodeError> {
        Ok(Self::new(asc.try_into()?))
    }

    pub fn new(config: AacCoreConfig) -> Self {
        Self {
            config,
            origin: Origin::StreamStart,
            history: Vec::new(),
            coupling_history: Vec::new(),
            predictors: prediction::History::new(config, Origin::StreamStart),
            sbr: Vec::new(),
            spatial: None,
            sbr_startup: SbrStartup::UseCore,
            frame_index: 0,
            initial_window_shape: None,
            track_windows: false,
        }
    }

    /// Retain coded ranges with the filterbank tails, including during
    /// PCM-only preroll. Starting with a new cursor ensures that every
    /// retained tail has matching provenance.
    pub fn tracking_windows(config: AacCoreConfig) -> Self {
        Self {
            track_windows: true,
            ..Self::new(config)
        }
    }

    pub fn with_sbr_startup(mut self, startup: SbrStartup) -> Self {
        self.sbr_startup = startup;
        self
    }

    pub fn reset(&mut self) {
        self.restart(Origin::StreamStart);
    }

    /// Break the run at a lost block or an exhausted seek budget. Prior
    /// registers and time samples are unknown until rebuilt by preroll.
    pub fn reset_after_loss(&mut self) {
        self.restart(Origin::AfterLoss);
    }

    fn restart(&mut self, origin: Origin) {
        self.origin = origin;
        self.history.clear();
        self.coupling_history.clear();
        self.predictors = prediction::History::new(self.config, origin);
        self.sbr.clear();
        self.spatial = None;
        self.frame_index = 0;
    }

    /// An excerpt cut midstream may start without the preceding window.
    /// Override its missing shape, for example to match a player that
    /// initializes a cold filterbank with a sine window. Without an
    /// override the first block uses its own shape on both sides (§4.6.11).
    pub fn with_initial_sine_window(mut self) -> Self {
        self.initial_window_shape = Some(WindowShape::Sine);
        self
    }

    /// Select the next coded block's position in the elementary stream. A
    /// stable ordinal keeps PNS and fixed-grid LD-SBR phase reproducible
    /// on a seek with bounded pre-roll.
    /// Successful decodes advance automatically.
    pub fn set_frame_index(&mut self, index: u64) {
        self.frame_index = index;
    }

    /// Configuration of the core coder, before bandwidth or stereo extension.
    pub fn config(&self) -> AacCoreConfig {
        self.config
    }

    pub fn sample_rate(&self) -> u32 {
        if self.sbr.is_empty() || self.config.has_sbr() {
            self.config.output_sample_rate()
        } else {
            self.config.sample_rate() * 2
        }
    }

    pub fn channels(&self) -> usize {
        if self.sbr.first().is_some_and(sbr::Channel::stereo_output) {
            2
        } else {
            self.config.output_channels()
        }
    }

    pub fn samples_per_frame(&self) -> usize {
        self.config.samples_per_frame() * (self.sample_rate() / self.config.sample_rate()) as usize
    }

    /// Synthesize one raw data block without allocating a syntax tree.
    pub fn decode(&mut self, bytes: Bytes) -> Result<DecodedFrame, DecodeError> {
        let raw = RawDataBlock::decode_wire_with(&mut ByteReader::from_bytes(bytes), &*self)?;
        self.reconstruct(raw, SynthesisMode::Analyze)
    }

    /// Synthesis warm-up in complete coded blocks, including filterbank
    /// latency. Older blocks can still carry persistent grid changes.
    pub const SBR_WARMUP: usize = 32;

    /// Advance a raw block during a seek, with the requested block at
    /// distance zero. A complete block is validated before its history is
    /// committed. Distant LD-SBR and multi-element HE-AAC records only
    /// need predictors, not an inverse transform or filterbank synthesis.
    /// Feed consecutive records in order, counting down to one before
    /// decoding the target block. Restart at any discontinuity.
    pub fn preroll(&mut self, bytes: Bytes, distance: usize) -> Result<(), DecodeError> {
        let block = RawDataBlock::decode_wire_with(&mut ByteReader::from_bytes(bytes), &*self)?;
        // Prediction and spatial smoothing can depend on the entire bounded
        // replay run. Only extension headers can use the fast path.
        if self.config.is_main()
            || self.config.is_ltp()
            || self.config.is_ssr()
            || self.config.has_ld_mps()
            || !self.config.needs_ordered_replay()
            || distance <= Self::SBR_WARMUP
        {
            return self.reconstruct(block, SynthesisMode::Preroll).map(drop);
        }
        if !self.history.is_empty() {
            for channel in &mut self.sbr {
                channel.discard_filterbanks();
            }
        }
        sbr::advance_predictors(&mut self.sbr, block.sbr, self.config, self.frame_index);
        self.history.clear();
        self.coupling_history.clear();
        self.frame_index = self.frame_index.wrapping_add(1);
        Ok(())
    }

    /// Playback and pre-roll need no history snapshots or analysis series.
    pub fn decode_pcm(&mut self, bytes: Bytes) -> Result<Vec<f32>, DecodeError> {
        let raw = RawDataBlock::decode_wire_with(&mut ByteReader::from_bytes(bytes), &*self)?;
        Ok(self.reconstruct(raw, SynthesisMode::Playback)?.pcm)
    }

    /// Like playback, but reject an incomplete spatial tail before
    /// committing any state. SBR header policy is selected independently.
    pub fn decode_complete_pcm(&mut self, bytes: Bytes) -> Result<Vec<f32>, DecodeError> {
        let raw = RawDataBlock::decode_wire_with(&mut ByteReader::from_bytes(bytes), &*self)?;
        Ok(self.reconstruct(raw, SynthesisMode::Verify)?.pcm)
    }

    /// Inspect with the active extension predictors, without advancing them.
    pub fn inspect(&self, bytes: Bytes) -> InspectReport<RawDataBlock, DecodeError> {
        self.inspect_with_options(bytes, InspectOptions::default())
    }

    pub fn inspect_with_options(
        &self,
        bytes: Bytes,
        options: InspectOptions,
    ) -> InspectReport<RawDataBlock, DecodeError> {
        RawDataBlock::inspect_bytes_with_options(bytes, self, options)
    }

    /// Return the same PCM and evidence with the exact syntax trace attached.
    pub fn decode_inspected(&mut self, bytes: Bytes) -> Result<DecodedFrame, DecodeError> {
        let report = self.inspect(bytes);
        let mut frame = self.reconstruct(report.parsed?, SynthesisMode::Analyze)?;
        frame.tree = Some(report.tree);
        Ok(frame)
    }

    fn reconstruct(
        &mut self,
        raw: RawDataBlock,
        mode: SynthesisMode,
    ) -> Result<DecodedFrame, DecodeError> {
        let (next, frame) = self.synthesize(
            raw,
            mode,
            PayloadBlock {
                index: 0,
                bit_offset: 0,
            },
        )?;
        *self = next;
        Ok(frame)
    }

    fn synthesize(
        &self,
        mut raw: RawDataBlock,
        mode: SynthesisMode,
        block: PayloadBlock,
    ) -> Result<(Self, DecodedFrame), DecodeError> {
        let evidence = mode == SynthesisMode::Analyze;
        // Stage all mutable state so an invalid block or late numerical error
        // cannot change either the overlap or the next noise vector.
        let first_element = raw.first_element;
        let mut noise = spectral::Noise::new(self.frame_index);
        let mut prediction = prediction::Update::new(self, mode);
        raw.spectra(&mut noise, evidence, &mut prediction)?;
        let spatial = self
            .config
            .spatial()
            .map(|cfg| {
                ld_mps::Plan::prepare(cfg, self.config.output_sample_rate(), &raw.extensions, mode)
            })
            .transpose()?;
        let mut channels = raw.channels;
        let mut coupling = raw.coupling;
        let packets = raw.sbr;
        let count = self.config.channels();
        let mut pcm = vec![0.; count * self.config.samples_per_frame()];
        let mut next = Vec::with_capacity(count);
        let bank = if self.config.is_ssr() {
            filterbank::Bank::Ssr(self.origin)
        } else {
            filterbank::Bank::Regular
        };
        for (index, ch) in channels.iter_mut().enumerate() {
            let previous = self.history.get(index);
            if previous.is_some_and(|state| state.tag != ch.tag) {
                return Err(DecodeError::Layout {
                    bit: ch.header_bits.start,
                    channels: count,
                });
            }
            let state = bank.synthesize(ch, previous, self.initial_window_shape, mode)?;
            for (i, &head) in ch
                .windowed
                .iter()
                .take(self.config.samples_per_frame())
                .enumerate()
            {
                let tail = previous.map_or(0., |state| state.samples[i]);
                let sample = head + tail;
                if !sample.is_finite() {
                    return Err(DecodeError::NonFinite {
                        channel: ch.channel,
                    });
                }
                pcm[i * count + index] = sample;
            }
            next.push(state);
        }
        let mut coupling_history = Vec::new();
        for cce in &mut coupling {
            if cce.point == CouplingPoint::TimeDomain {
                let previous = self
                    .coupling_history
                    .iter()
                    .map(|state| &state.overlap)
                    .find(|v| v.tag == cce.source.tag);
                let state =
                    bank.synthesize(&mut cce.source, previous, self.initial_window_shape, mode)?;
                cce.mix_samples(&mut pcm, count, previous)?;
                coupling_history.push(Arc::new(prediction.coupling_tail(&cce.source, state)?));
            }
        }
        if self.config.is_ltp() || self.config.is_ssr() {
            // Optional CCEs resume at their next occurrence. A dormant
            // tag contributes no samples and consumes no new history.
            for prior in &self.coupling_history {
                if !coupling_history
                    .iter()
                    .any(|next| next.overlap.tag == prior.overlap.tag)
                {
                    coupling_history.push(Arc::clone(prior));
                }
            }
        }
        let predictors = prediction.finish(mode, &channels)?;
        let mut sbr = Vec::new();
        let mut extension_history = Vec::new();
        let mut next_spatial = None;
        let mut reconstruction = None;
        if let Some(plan) = spatial {
            let source = if self.config.has_sbr() {
                let [packet] = <[_; 1]>::try_from(packets).map_err(|_| SpatialError::Downmix)?;
                if evidence {
                    sbr.push(packet.evidence());
                }
                let (channel, rows) =
                    sbr::Channel::downmix(self.sbr.first(), packet, &pcm, self.frame_index);
                extension_history.push(channel);
                ld_mps::Downmix::Replicated(rows)
            } else {
                ld_mps::Downmix::Core(&pcm)
            };
            let (state, stereo) = plan.render(self.spatial.as_deref(), source)?;
            next_spatial = Some(state);
            pcm = stereo;
            reconstruction = Some(plan.reconstruction);
        } else if self.config.has_sbr() || !self.sbr.is_empty() || !packets.is_empty() {
            let rendered = sbr::render(
                &self.sbr,
                packets,
                &pcm,
                self.config,
                self.frame_index,
                !raw.pending_sbr.is_empty(),
                evidence,
            )?;
            extension_history = rendered.channels;
            pcm = rendered.pcm;
            sbr = rendered.evidence;
        }
        let mut state = Self {
            config: self.config,
            origin: self.origin,
            track_windows: self.track_windows,
            history: next,
            coupling_history,
            predictors,
            sbr: extension_history,
            spatial: next_spatial,
            sbr_startup: self.sbr_startup,
            frame_index: self.frame_index.wrapping_add(1),
            initial_window_shape: self.initial_window_shape,
        };
        let profile = if let Some(reconstruction) = reconstruction {
            OutputProfile::EldMps(reconstruction)
        } else if let Some(low_delay) = state.config.low_delay() {
            match low_delay {
                LowDelayProfile::Ld => OutputProfile::Ld,
                LowDelayProfile::Eld if state.config.has_sbr() => OutputProfile::EldSbr,
                LowDelayProfile::Eld => OutputProfile::Eld,
            }
        } else if state.config.is_main() {
            OutputProfile::Main
        } else if state.config.is_ssr() {
            OutputProfile::Ssr
        } else if state.config.is_ltp() {
            OutputProfile::Ltp
        } else if state.sbr.first().is_some_and(sbr::Channel::has_ps) {
            OutputProfile::HeV2
        } else if !state.sbr.is_empty() {
            OutputProfile::He
        } else {
            OutputProfile::Lc
        };
        if self.track_windows
            && matches!(
                profile,
                OutputProfile::Lc | OutputProfile::Ld | OutputProfile::Eld
            )
        {
            for (index, (tail, channel)) in state.history.iter_mut().zip(&mut channels).enumerate()
            {
                tail.trace(
                    channel,
                    self.history.get(index),
                    self.initial_window_shape,
                    &coupling,
                    block,
                    evidence,
                );
            }
        }
        Ok((
            state,
            DecodedFrame {
                profile,
                first_element,
                extensions: raw.extensions,
                pcm,
                channels,
                coupling,
                sbr,
                pending_sbr: raw.pending_sbr,
                tree: None,
            },
        ))
    }
}

#[cfg(test)]
mod tests;
