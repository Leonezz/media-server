//! Spectral band replication, ISO/IEC 14496-3 subpart 4 §4.6.18.
//! FIL binds the preceding element. ELD binds each payload in the ordered tail.
//! Coupling is resolved before any per-channel synthesis.

mod grid;
mod hbe;
mod hf;
mod ps;
mod pvc;
mod scale;
mod syntax;
mod tables;
mod usac;

use std::ops::Range;

use crate::mpeg4_configuration::sbr_header::{
    BandParameters, BsHeaderExtra2, SbrBands, SbrHeader, SbrPatches,
};
use crate::sbr::InverseFilterMode;
use crate::usac_frame::InterTesMode;

use super::{DecodeError, WindowInput, qmf, syntax::Input};
pub use grid::LowDelayGrid;
use grid::{EnvelopeCoding, Grid};
pub use ps::{PsEnvelope, PsEvidence};
pub use pvc::PvcModel;
pub(super) use syntax::{read, read_low_delay};
pub(super) use usac::{UsacState, render_usac};

/// A seek needs an independent starting point. A continuous decoder can
/// already render the LC core when the ASC specifies the output rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbrStartup {
    /// At a known start, accept the ASC or render unresolved HE-AAC as core.
    UseCore,
    /// Verify actual extension data, including valid ASC-supplied LD tables.
    RequireHeader,
    /// Probe a random entry point. An earlier ELD packet may have replaced
    /// individual ASC headers. Do not assume they still describe this packet.
    RequireInBand,
}

/// Source element whose SBR tables have not arrived. No high-band or PS
/// parameters can be inferred from these bits without the header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSbr {
    pub channels: Range<u8>,
    pub bits: Range<usize>,
}

pub(super) enum Payload {
    Decoded(Vec<Packet>),
    Pending(PendingSbr),
}

/// A transmitted scale-factor band and a predicted QMF bin have
/// different frequency grids and cannot carry the same control fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeSource {
    Bands {
        high_resolution: bool,
        /// Explicit gamma zero and absent shaping have distinct syntax.
        inter_tes: Option<InterTesMode>,
    },
    Pvc {
        model: PvcModel,
        id: u8,
        smoothing_slots: usize,
    },
}

impl EnvelopeSource {
    pub fn inter_tes(self) -> Option<InterTesMode> {
        match self {
            Self::Bands { inter_tes, .. } => inter_tes,
            Self::Pvc { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Envelope {
    /// Time in QMF slots. A variable grid can extend past the output frame.
    pub slots: Range<usize>,
    pub source: EnvelopeSource,
    /// Target energy by scale-factor band or by QMF bin starting at kx.
    pub energy: Vec<f32>,
    /// Noise-to-signal ratios per noise band (QOrig), before limiting.
    pub noise: Vec<f32>,
}

/// Origin of the frequency tables actually used for this element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SbrHeaderSource {
    Configuration,
    InBand,
    PreviousFrame,
}

/// QMF rows whose generation started in the preceding PVC frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PvcOverlap {
    pub slots: usize,
    pub input: WindowInput,
    pub signal: PvcSignal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PvcSignal {
    /// Current predictions combined with the preceding controls.
    Predicted {
        high_bands: Vec<u8>,
        low_bands: Vec<u8>,
        noise_bands: Vec<u8>,
        harmonic: Vec<bool>,
    },
    /// The next conventional envelope starts after these rows.
    LowOnly { kx: u8 },
}

/// The low-frequency signal used for this output. The transmitted SBR
/// controls always belong to the selected frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LowBandInput {
    Current,
    /// The first HBE frame has no predecessor or embedded pre-roll.
    StartupSilence,
    /// Earlier QMF analysis, possibly from a child of this very input.
    Delayed(WindowInput),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SbrEvidence {
    pub low_band_input: LowBandInput,
    /// Selected generator, before inverse filtering and envelope adjustment.
    pub patches: SbrPatches,
    pub channel: u8,
    /// Nominal QMF block length, excluding overlap and predictor rows.
    pub frame_slots: usize,
    pub bits: Range<usize>,
    pub header: SbrHeaderSource,
    pub coupled: bool,
    /// The effective USAC SBR info enabled low-band envelope flattening.
    pub preprocessing: bool,
    pub low_delay_grid: Option<LowDelayGrid>,
    pub kx: u8,
    pub high_bands: Vec<u8>,
    pub low_bands: Vec<u8>,
    pub noise_bands: Vec<u8>,
    pub pvc_overlap: Option<PvcOverlap>,
    pub envelopes: Vec<Envelope>,
    pub inverse_filter: Vec<InverseFilterMode>,
    pub harmonic: Vec<bool>,
    pub ps: Option<PsEvidence>,
}

/// Effective controls shared by the synthesis paths. Header grammar
/// and the provenance of the crossover stay with each payload reader.
#[derive(Clone, Copy, Debug)]
struct Settings {
    bands: BandParameters,
    coarse: bool,
    preprocessing: bool,
    extra2: Option<BsHeaderExtra2>,
}

impl From<SbrHeader> for Settings {
    fn from(header: SbrHeader) -> Self {
        Self {
            bands: header.band_parameters(),
            coarse: header.bs_amp_res,
            preprocessing: false,
            extra2: header.extra2,
        }
    }
}

#[derive(Debug)]
pub(super) struct Packet {
    channel: u8,
    bits: Range<usize>,
    header: SbrHeaderSource,
    coupled: bool,
    settings: Settings,
    bands: SbrBands,
    // The core owner for analysis held until the next AU (USAC HBE only).
    lookahead: Option<Range<usize>>,
    grid: Grid,
    invf: Vec<InverseFilterMode>,
    harmonics: Vec<bool>,
    // Quantized values remain available as temporal predictors even after
    // a coupled level/balance pair has been converted to left and right.
    levels: Vec<Vec<i16>>,
    // Replaces the transmitted rows after dequantization on a PVC-capable channel.
    envelope_memory: Option<scale::EnvelopeMemory>,
    floors: Vec<Vec<i16>>,
    energy: Vec<Vec<f64>>,
    noise: Vec<Vec<f64>>,
    ps: Option<ps::Data>,
}

impl Packet {
    fn new(
        channel: u8,
        bits: Range<usize>,
        header: SbrHeaderSource,
        coupled: bool,
        settings: Settings,
        bands: SbrBands,
        grid: Grid,
    ) -> Self {
        Self {
            channel,
            bits,
            header,
            coupled,
            settings,
            bands,
            lookahead: None,
            grid,
            invf: Vec::new(),
            harmonics: Vec::new(),
            levels: Vec::new(),
            envelope_memory: None,
            floors: Vec::new(),
            energy: Vec::new(),
            noise: Vec::new(),
            ps: None,
        }
    }

    fn dequantize_element(channels: &mut [Self]) {
        match channels {
            [level, balance] if level.coupled => {
                level.dequantize();
                level.uncouple(balance);
            }
            _ => {
                for channel in channels {
                    channel.dequantize();
                }
            }
        }
    }

    // One source for noise selection in the renderer and probe.
    fn noise_floor(&self, i: usize) -> &[f64] {
        &self.noise[usize::from(i >= self.grid.middle)]
    }

    pub(super) fn evidence(
        &self,
        frame_slots: usize,
        previous: Option<(&Self, usize)>,
        low_band_input: LowBandInput,
    ) -> SbrEvidence {
        let overlap = previous.and_then(|(packet, inputs_back)| {
            pvc::Overlap::new(&self.grid, Some(packet)).map(|o| (o, inputs_back))
        });
        SbrEvidence {
            low_band_input,
            patches: self.bands.patches().clone(),
            pvc_overlap: overlap.map(|(o, inputs_back)| {
                let frequencies = o.packet.bands.frequencies();
                PvcOverlap {
                    slots: o.slots,
                    input: WindowInput {
                        inputs_back,
                        bits: o.packet.bits.clone(),
                    },
                    signal: if self.grid.pvc().is_some() {
                        PvcSignal::Predicted {
                            high_bands: frequencies.grid(true).to_vec(),
                            low_bands: frequencies.grid(false).to_vec(),
                            noise_bands: frequencies.noise_borders().to_vec(),
                            harmonic: o.packet.harmonics.clone(),
                        }
                    } else {
                        PvcSignal::LowOnly {
                            kx: frequencies.grid(true)[0],
                        }
                    },
                }
            }),
            frame_slots,
            channel: self.channel,
            bits: self.bits.clone(),
            header: self.header,
            coupled: self.coupled,
            preprocessing: self.settings.preprocessing
                && matches!(self.bands.patches(), SbrPatches::Conventional(_)),
            low_delay_grid: self.grid.ld,
            kx: self.bands.frequencies().grid(true)[0],
            high_bands: self.bands.frequencies().grid(true).to_vec(),
            low_bands: self.bands.frequencies().grid(false).to_vec(),
            noise_bands: self.bands.frequencies().noise_borders().to_vec(),
            envelopes: self
                .energy
                .iter()
                .enumerate()
                .map(|(i, values)| Envelope {
                    slots: self.grid.borders[i]..self.grid.borders[i + 1],
                    source: self.grid.source(i),
                    energy: values.iter().map(|&x| x as f32).collect(),
                    noise: match overlap {
                        Some((o, _)) if self.grid.borders[i] < o.slots => {
                            o.packet.noise_floor(o.packet.grid.count() - 1)
                        }
                        _ => self.noise_floor(i),
                    }
                    .iter()
                    .map(|&x| x as f32)
                    .collect(),
                })
                .collect(),
            inverse_filter: self.invf.clone(),
            harmonic: self.harmonics.clone(),
            ps: self.ps.as_ref().map(ps::Data::evidence),
        }
    }

    fn dequantize(&mut self) {
        let step = if self.grid.coarse { 1.0 } else { 0.5 };
        self.energy = self
            .levels
            .iter()
            .map(|row| {
                row.iter()
                    .map(|&v| 64. * (f64::from(v) * step).exp2())
                    .collect()
            })
            .collect();
        self.noise = self
            .floors
            .iter()
            .map(|row| row.iter().map(|&v| (6. - f64::from(v)).exp2()).collect())
            .collect();
    }

    fn uncouple(&mut self, balance: &mut Self) {
        let step = if self.grid.coarse { 1.0 } else { 0.5 };
        let pan = |values: &mut [Vec<f64>], ratios: &[Vec<i16>], step: f64| {
            values
                .iter_mut()
                .zip(ratios)
                .map(|(row, ratios)| {
                    row.iter_mut()
                        .zip(ratios)
                        .map(|(left, &balance)| {
                            let total = 2. * *left;
                            let ratio = (12. - f64::from(balance) * step).exp2();
                            *left = total / (1. + ratio);
                            *left * ratio
                        })
                        .collect()
                })
                .collect()
        };
        balance.energy = pan(&mut self.energy, &balance.levels, step);
        balance.noise = pan(&mut self.noise, &balance.floors, 1.);
    }
}

// Preserve ownership even when the preceding request was PCM-only.
struct HeldAnalysis {
    bits: Range<usize>,
    rows: Vec<qmf::Row>,
    // The older analysis required when rebuilding the transposer.
    prefix: Option<hbe::Prefix>,
}

#[derive(Clone, Copy)]
struct BandInput<'a> {
    /// The low frequencies delivered to this output.
    low: &'a [qmf::Row],
    /// The newest analysis. HBE reads it ahead of delivery.
    current: &'a [qmf::Row],
    prefix: Option<&'a hbe::Prefix>,
    previous: Option<&'a Packet>,
}

#[derive(Default)]
pub(super) struct Channel {
    last: Option<Packet>,
    analysis: qmf::Analysis,
    // Held rows include the predictor and overlap prefix from their
    // own analysis epoch. They are only borrowed during the next AU.
    held: Option<HeldAnalysis>,
    adjustment: hf::Adjustment,
    synthesis: qmf::Synthesis,
    stereo: Option<ps::State>,
    ps_active: bool,
}

/// A later block in the same ADTS frame can already refer to an earlier
/// packet, even though no synthesis state has been committed yet.
#[derive(Clone, Copy)]
pub(super) enum History<'a> {
    Rendered(&'a [Channel], SbrStartup),
    Parsed(&'a [Packet], SbrStartup),
}

impl<'a> History<'a> {
    fn startup(self) -> SbrStartup {
        match self {
            Self::Rendered(_, startup) | Self::Parsed(_, startup) => startup,
        }
    }

    fn previous(self, channel: usize) -> Option<&'a Packet> {
        match self {
            Self::Rendered(channels, _) => channels.get(channel)?.last.as_ref(),
            Self::Parsed(packets, _) => packets.iter().find(|p| usize::from(p.channel) == channel),
        }
    }
}

impl Channel {
    fn stage(previous: Option<&Self>, packet: Option<Packet>, ps_active: bool) -> Self {
        if let Some(old) = previous {
            Channel {
                last: packet,
                analysis: old.analysis.clone(),
                held: None,
                synthesis: old.synthesis.clone(),
                adjustment: old.adjustment.clone(),
                stereo: old.stereo.clone(),
                ps_active,
            }
        } else {
            Channel {
                last: packet,
                ps_active,
                ..Default::default()
            }
        }
    }

    /// A completed grid can feed ordinary synthesis, PS or the external
    /// LD-MPS renderer. All three consume the same replicated bands.
    fn subbands(
        &mut self,
        previous: Option<&Self>,
        core: &[f32],
        channels: usize,
        i: usize,
        bank: qmf::Bank,
        frame_index: u64,
    ) -> Vec<qmf::Row> {
        let low = self.analysis.split(core, channels, i, bank);
        if let Some(p) = &mut self.last {
            // ISO/IEC 23003-3:2020 §7.5. HBE reserves one frame even
            // when this channel explicitly selects conventional patches.
            let silence;
            let held = previous.and_then(|c| c.held.as_ref());
            let signal = if p.lookahead.is_some() {
                let count = low.len();
                // The decoder's configuration is fixed across an epoch.
                // Layout changes require a fresh analysis bank.
                if let Some(held) = held {
                    debug_assert_eq!(held.rows.len(), count);
                    &held.rows[..]
                } else {
                    debug_assert!(previous.is_none());
                    silence = vec![qmf::SILENCE; count];
                    &silence
                }
            } else {
                &low
            };
            let rows = self.adjustment.process(
                BandInput {
                    low: signal,
                    current: &low,
                    prefix: held.and_then(|p| p.prefix.as_ref()),
                    previous: previous.and_then(|c| c.last.as_ref()),
                },
                bank,
                p,
                frame_index,
            );
            if let Some(bits) = p.lookahead.take() {
                let prefix = held.map(|old| hbe::Prefix::capture(&old.rows, bank));
                self.held = Some(HeldAnalysis {
                    bits,
                    rows: low,
                    prefix,
                });
            }
            rows
        } else {
            // LFE and channels awaiting a header use the low bands only.
            // Advance the filterbanks at the same cadence as normal SBR.
            low[2..].to_vec()
        }
    }

    fn finish(
        &mut self,
        old: Option<&Self>,
        slots: usize,
        evidence_inputs_back: Option<usize>,
        evidence: &mut Vec<SbrEvidence>,
    ) {
        // PVC obtains target energies from the actual analysis samples.
        if let Some(p) = &mut self.last {
            if let Some(inputs_back) = evidence_inputs_back {
                let prior = old.and_then(|c| c.last.as_ref()).map(|p| (p, inputs_back));
                let input = match (&self.held, old.and_then(|c| c.held.as_ref())) {
                    (None, _) => LowBandInput::Current,
                    (Some(_), None) => LowBandInput::StartupSilence,
                    (Some(_), Some(held)) => LowBandInput::Delayed(WindowInput {
                        bits: held.bits.clone(),
                        inputs_back,
                    }),
                };
                evidence.push(p.evidence(slots, prior, input));
            }
            // Only quantized levels and the grouped PVC history are
            // predictors. Release per-bin targets before retaining the AU.
            p.energy.clear();
        }
    }

    pub(super) fn downmix(
        previous: Option<&Self>,
        packet: Packet,
        core: &[f32],
        frame_index: u64,
    ) -> (Self, Vec<qmf::Row>) {
        let mut next = Self::stage(previous, Some(packet), false);
        let mut rows = next.subbands(previous, core, 1, 0, qmf::Bank::Spatial, frame_index);
        rows.truncate(qmf::Bank::Spatial.slots(core.len()));
        (next, rows)
    }

    pub(super) fn discard_filterbanks(&mut self) {
        self.analysis = qmf::Analysis::default();
        self.held = None;
        self.synthesis = qmf::Synthesis::default();
    }

    pub(super) fn has_ps(&self) -> bool {
        self.ps_active
    }

    pub(super) fn stereo_output(&self) -> bool {
        self.stereo.is_some()
    }
}

pub(super) struct Output {
    pub channels: Vec<Channel>,
    pub evidence: Vec<SbrEvidence>,
    pub pcm: Vec<f32>,
}

impl Output {
    fn new(channels: usize, samples: usize) -> Self {
        Self {
            channels: Vec::with_capacity(channels),
            evidence: Vec::new(),
            pcm: vec![0.; samples],
        }
    }

    fn write(&mut self, index: usize, width: usize, samples: Vec<f32>) -> Result<(), NonFinite> {
        for (j, sample) in samples.into_iter().enumerate() {
            if !sample.is_finite() {
                return Err(NonFinite(index));
            }
            self.pcm[j * width + index] = sample;
        }
        Ok(())
    }
}

/// Match the transmitted packets to PCM channels. LFE, an absent FIL and
/// a channel waiting for its first header have no valid predictor here.
fn channel_packets(
    mut packets: Vec<Packet>,
    channels: usize,
) -> impl Iterator<Item = Option<Packet>> {
    packets.sort_unstable_by_key(|p| std::cmp::Reverse(p.channel));
    (0..channels).map(move |i| {
        if packets.last().is_some_and(|p| p.channel as usize == i) {
            packets.pop()
        } else {
            None
        }
    })
}

/// Advance the state that can survive beyond the filter warm-up. Only
/// ordered ELD and multi-element HE-AAC can enter this path. Neither
/// profile admits a mono PS decorrelator.
pub(super) fn advance_predictors(
    channels: &mut Vec<Channel>,
    packets: Vec<Packet>,
    config: super::AacCoreConfig,
    frame_index: u64,
) {
    debug_assert!(config.needs_ordered_syntax());
    let slots = qmf::Bank::Standard.slots(config.samples_per_frame());
    channels.resize_with(config.channels(), Channel::default);
    for (channel, packet) in channels
        .iter_mut()
        .zip(channel_packets(packets, config.channels()))
    {
        if let Some(current) = &packet {
            channel.adjustment.advance_predictors(
                slots,
                current,
                channel.last.as_ref(),
                frame_index,
            );
        }
        channel.last = packet;
    }
}

pub(super) fn render(
    previous: &[Channel],
    packets: Vec<Packet>,
    core: &[f32],
    config: super::AacCoreConfig,
    frame_index: u64,
    pending_header: bool,
    evidence: bool,
) -> Result<Output, DecodeError> {
    let channels = config.channels();
    let bank = if config.low_delay().is_some() {
        qmf::Bank::LowDelay
    } else {
        qmf::Bank::Standard
    };
    let full_width = !config.has_sbr() || config.output_sample_rate() > config.sample_rate();
    let ps_active = config.has_ps()
        || previous.first().is_some_and(Channel::has_ps)
        || packets.iter().any(|p| p.ps.is_some());
    // PS may first be signalled in-band. Keep both synthesis filters warm
    // with identical samples until the first header resolves a mono core.
    let mode = if ps_active {
        ChannelMode::ParametricStereo
    } else if pending_header && config.allows_ps() {
        ChannelMode::PendingStereo
    } else {
        ChannelMode::Elements
    };
    Synthesis {
        channels,
        bank,
        full_width,
        mode,
        frame_index,
    }
    // AAC and ELD measurements only address the current input.
    .render(previous, packets, core, evidence.then_some(0))
    .map_err(|NonFinite(channel)| DecodeError::NonFinite {
        channel: channel as u8,
    })
}

enum ChannelMode {
    Elements,
    PendingStereo,
    ParametricStereo,
}

/// Only resolved filterbank choices enter the common renderer.
struct Synthesis {
    channels: usize,
    bank: qmf::Bank,
    full_width: bool,
    mode: ChannelMode,
    frame_index: u64,
}

struct NonFinite(usize);

impl Synthesis {
    fn render(
        self,
        previous: &[Channel],
        packets: Vec<Packet>,
        core: &[f32],
        // None skips measurements. On a cold USAC pre-roll the preceding
        // frame is embedded in this input, so its distance is zero.
        evidence_inputs_back: Option<usize>,
    ) -> Result<Output, NonFinite> {
        let Self {
            channels,
            bank,
            full_width,
            mode,
            frame_index,
        } = self;
        let ps_active = matches!(mode, ChannelMode::ParametricStereo);
        let stereo = !matches!(mode, ChannelMode::Elements);
        let width = if stereo { 2 } else { channels };
        let slots = bank.slots(core.len() / channels);
        let mut output = Output::new(channels, slots * width * if full_width { 64 } else { 32 });
        for (i, packet) in channel_packets(packets, channels).enumerate() {
            let old = previous.get(i);
            let mut next = Channel::stage(old, packet, ps_active);
            let rows = next.subbands(old, core, channels, i, bank, frame_index);
            next.finish(old, slots, evidence_inputs_back, &mut output.evidence);
            let mut write = |index, samples| output.write(index, width, samples);
            if stereo {
                let state = next.stereo.get_or_insert_default();
                if let Some((ps, upper)) = next
                    .last
                    .as_ref()
                    .and_then(|p| p.ps.as_ref().map(|ps| (ps, p.bands.range().end)))
                {
                    let (left, right) = state.stereo(&rows, ps, upper);
                    write(0, next.synthesis.join(&left, full_width, bank))?;
                    write(1, state.right.join(&right, full_width, bank))?;
                } else {
                    // A missing PS element resets decorrelation while the
                    // two output filterbanks retain their own delayed samples.
                    let mut right = std::mem::take(&mut state.right);
                    write(0, next.synthesis.join(&rows[..slots], full_width, bank))?;
                    write(1, right.join(&rows[..slots], full_width, bank))?;
                    *state = ps::State::default();
                    state.right = right;
                }
            } else {
                next.stereo = None;
                write(i, next.synthesis.join(&rows[..slots], full_width, bank))?;
            }
            output.channels.push(next);
        }
        Ok(output)
    }
}
