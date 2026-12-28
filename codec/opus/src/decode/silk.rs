//! LP layer of SILK-only and Hybrid frames, RFC 6716 §4.2 and RFC 8251.
//! Regular frames and redundancy share the syntax and synthesis kernels.
//! Only explicit playout after a confirmed loss can advance an LP history
//! with a complete layer of redundant audio.

mod excitation;
mod parameters;
mod predictor;
mod resample;
mod synthesis;
mod tables;

use std::ops::Range;

use super::{DecodeError, FrameMode, range::RangeDecoder};
use crate::toc::{OpusFrameDuration, OpusMode, OpusTocConfig};
use excitation::MAX_SAMPLES;
use parameters::{Frame, Header, History};
use resample::Resampler;
use synthesis::{Stereo, Synthesis};

// Channel headers precede any redundant frames. The frame index in
// each section is the interval times the channel count plus the channel.
#[derive(wire_codec::WireSchema)]
#[wire(
    doc = "SILK linear-prediction layer entropy-coded syntax symbols for regular and LBRR frames.",
    spec = media_standards::RFC6716,
    syntax = "4.2",
    semantics = "4.2",
    reference(spec = media_standards::RFC8251, clause = "3", role = semantics)
)]
#[wire_scope(
    silk_channel_header,
    doc = "Per-channel SILK header containing per-interval VAD flags and the LBRR presence flag.",
    syntax = "4.2.3",
    semantics = "4.2.3"
)]
#[wire_scope(
    silk_lbrr_flags,
    doc = "Per-channel LBRR interval presence mask for 40 ms or 60 ms SILK frames.",
    syntax = "4.2.4",
    semantics = "4.2.4"
)]
#[wire_scope(
    silk_lbrr_frame,
    doc = "Low-Bit-Rate Redundancy (in-band FEC) SILK frame carrying prior-packet recovery audio.",
    syntax = "4.2.5",
    semantics = "4.2.5"
)]
#[wire_scope(
    silk_frame,
    doc = "Regular 10 ms or 20 ms SILK LP channel frame.",
    syntax = "4.2.7",
    semantics = "4.2.7"
)]
#[wire_transient(
    vad_flag,
    doc = "Voice Activity Detection flag for a 10 ms or 20 ms SILK interval (1 = active speech, 0 = inactive).",
    syntax = "4.2.3",
    semantics = "4.2.3"
)]
#[wire_transient(
    lbrr_flag,
    doc = "Flag indicating whether any LBRR redundant frames follow for this coded channel.",
    syntax = "4.2.3",
    semantics = "4.2.3"
)]
#[wire_transient(
    lbrr_mask,
    doc = "Bitmask selecting which 20 ms intervals within a 40 ms or 60 ms frame carry LBRR data.",
    note = "Must be non-empty (Table 4 assigns zero probability to an empty mask).",
    syntax = "4.2.4",
    semantics = "4.2.4"
)]
#[wire_transient(
    stereo_weight_joint,
    doc = "Joint coarse index (0..=24) splitting into the two stereo mid-to-side predictor coarse indices (pair / 5, pair % 5).",
    syntax = "4.2.7.1",
    semantics = "4.2.7.1"
)]
#[wire_transient(
    stereo_weight_index,
    doc = "Sub-index (0..=2) refining a stereo mid-to-side predictor weight within its coarse bin.",
    syntax = "4.2.7.1",
    semantics = "4.2.7.1"
)]
#[wire_transient(
    stereo_weight_offset,
    doc = "Fine interpolation offset (0..=4) refining a Q13 stereo mid-to-side predictor weight.",
    syntax = "4.2.7.1",
    semantics = "4.2.7.1"
)]
#[wire_transient(
    mid_only_flag,
    doc = "Stereo flag signaling that the side channel is omitted for this SILK interval.",
    note = "Coded only when the side channel is inactive (VAD=0 or LBRR=0).",
    syntax = "4.2.7.2",
    semantics = "4.2.7.2",
    reference(spec = media_standards::RFC8251, clause = "3", role = semantics)
)]
#[wire_transient(
    frame_type,
    doc = "Jointly coded SILK signal type (inactive, unvoiced, or voiced) and quantization offset type (low or high).",
    syntax = "4.2.7.3",
    semantics = "4.2.7.3"
)]
#[wire_transient(
    gain_msb,
    doc = "Coarse MSB index (0..=7) of the first subframe's independent log quantization gain.",
    syntax = "4.2.7.4",
    semantics = "4.2.7.4"
)]
#[wire_transient(
    gain_lsb,
    doc = "Uniform 3-bit LSB index (0..=7) combined with gain_msb as (gain_msb * 8 + gain_lsb) in 0..=63.",
    syntax = "4.2.7.4",
    semantics = "4.2.7.4"
)]
#[wire_transient(
    delta_gain_index,
    doc = "Differential log quantization gain index (0..=40) relative to the preceding subframe gain.",
    syntax = "4.2.7.4",
    semantics = "4.2.7.4"
)]
#[wire_transient(
    nlsf_stage1_index,
    doc = "Stage-1 Normalized Line Spectral Frequency (NLSF) codebook index (0..=31).",
    syntax = "4.2.7.5.1",
    semantics = "4.2.7.5.1"
)]
#[wire_transient(
    nlsf_stage2_index,
    doc = "Stage-2 per-order NLSF residual quantization index (centered by -4 into -4..=+4).",
    syntax = "4.2.7.5.2",
    semantics = "4.2.7.5.2"
)]
#[wire_transient(
    nlsf_index_extension,
    doc = "Non-negative magnitude extension read when |nlsf_stage2_index - 4| == 4.",
    syntax = "4.2.7.5.2",
    semantics = "4.2.7.5.2",
    reference(spec = media_standards::RFC8251, clause = "7", role = semantics)
)]
#[wire_transient(
    nlsf_interpolation_index,
    unit = "1/4",
    doc = "NLSF interpolation factor in quarters (0..=4) blending the prior frame's NLSF for subframes 0..1 of a 20 ms frame.",
    note = "Omitted in 10 ms frames; 4 disables interpolation from the prior frame.",
    syntax = "4.2.7.5.5",
    semantics = "4.2.7.5.5"
)]
#[wire_transient(
    delta_lag_index,
    unit = "samples",
    doc = "Relative primary pitch lag delta (0 = absolute lag follows; 1..=17 maps to prior_lag + delta - 9).",
    syntax = "4.2.7.6.1",
    semantics = "4.2.7.6.1"
)]
#[wire_transient(
    lag_high,
    doc = "Coarse stage index (0..=31) of an absolute primary pitch lag.",
    syntax = "4.2.7.6.1",
    semantics = "4.2.7.6.1"
)]
#[wire_transient(
    lag_low,
    unit = "samples",
    doc = "Fine stage offset (0..3 for NB, 0..5 for MB, 0..7 for WB) of an absolute primary pitch lag.",
    syntax = "4.2.7.6.1",
    semantics = "4.2.7.6.1"
)]
#[wire_transient(
    pitch_contour,
    doc = "Codebook index selecting per-subframe pitch lag offsets around the primary pitch lag.",
    syntax = "4.2.7.6.1",
    semantics = "4.2.7.6.1"
)]
#[wire_transient(
    periodicity_index,
    doc = "Long-Term Prediction (LTP) periodicity class (0..=2) selecting the LTP filter codebook.",
    syntax = "4.2.7.6.2",
    semantics = "4.2.7.6.2"
)]
#[wire_transient(
    ltp_filter_index,
    doc = "Per-subframe 5-tap Q7 LTP filter codebook index selected from the table for periodicity_index.",
    syntax = "4.2.7.6.2",
    semantics = "4.2.7.6.2"
)]
#[wire_transient(
    ltp_scale_index,
    doc = "LTP state scaling index (0..=2) mapping to Q14 scale 15565, 12288, or 8192.",
    note = "Present only in the first interval of a packet or an unconditional LBRR voiced frame.",
    syntax = "4.2.7.6.3",
    semantics = "4.2.7.6.3"
)]
#[wire_transient(
    lcg_seed,
    doc = "2-bit uniform Linear Congruential Generator seed (0..=3) for excitation dithering.",
    syntax = "4.2.7.7",
    semantics = "4.2.7.7"
)]
#[wire_transient(
    rate_level,
    doc = "Excitation rate level index (0..=8) selecting the per-shell pulse-count PDF table.",
    syntax = "4.2.7.8.1",
    semantics = "4.2.7.8.1"
)]
#[wire_transient(
    pulse_count,
    unit = "pulses",
    doc = "Pulse count (0..=16) or escape symbol (17, incrementing LSB count) for a 16-sample excitation shell block.",
    syntax = "4.2.7.8.2",
    semantics = "4.2.7.8.2"
)]
#[wire_transient(
    pulse_split_16,
    unit = "pulses",
    doc = "Shell-tree split count assigning pulses to the left 8-sample half of a 16-sample excitation block.",
    syntax = "4.2.7.8.3",
    semantics = "4.2.7.8.3"
)]
#[wire_transient(
    pulse_split_8,
    unit = "pulses",
    doc = "Shell-tree split count assigning pulses to the left 4-sample half of an 8-sample excitation sub-block.",
    syntax = "4.2.7.8.3",
    semantics = "4.2.7.8.3"
)]
#[wire_transient(
    pulse_split_4,
    unit = "pulses",
    doc = "Shell-tree split count assigning pulses to the left 2-sample half of a 4-sample excitation sub-block.",
    syntax = "4.2.7.8.3",
    semantics = "4.2.7.8.3"
)]
#[wire_transient(
    pulse_split_2,
    unit = "pulses",
    doc = "Shell-tree split count assigning pulses to the first sample of a 2-sample excitation pair.",
    syntax = "4.2.7.8.3",
    semantics = "4.2.7.8.3"
)]
#[wire_transient(
    pulse_lsb,
    doc = "Least-significant-bit refinement appended to each sample in an escaped excitation shell block.",
    syntax = "4.2.7.8.4",
    semantics = "4.2.7.8.4"
)]
#[wire_transient(
    pulse_sign,
    doc = "Sign symbol (0 = negative, 1 = positive) for each non-zero quantized excitation pulse.",
    syntax = "4.2.7.8.5",
    semantics = "4.2.7.8.5"
)]
struct SilkSymbols;

/// The VAD and LBRR maps are indexed by coded channel and then by
/// 10 or 20 ms interval. The frames follow the entropy decoder's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SilkTrace {
    pub rate_hz: u32,
    pub vad: Vec<Vec<bool>>,
    pub lbrr: Vec<Vec<bool>>,
    pub frames: Vec<SilkFrameTrace>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SilkFrameTrace {
    /// Time interval within the regular or redundant portion of the frame.
    pub index: u8,
    /// 0 is mono or mid, 1 is side.
    pub channel: u8,
    pub lbrr: bool,
    pub vad: bool,
    pub stereo_weights_q13: Option<[i16; 2]>,
    pub mid_only: bool,
    pub signal: SilkSignal,
    pub high_offset: bool,
    pub seed: u8,
    pub rate_level: u8,
    /// One count per 16-sample shell, before refinements and signs.
    pub shell_pulses: Vec<u8>,
    pub shell_extra_bits: Vec<u8>,
    pub nlsf_stage1: u8,
    pub nlsf_residual: Vec<i8>,
    pub nlsf_q15: Vec<i16>,
    pub coded_interpolation_q2: Option<u8>,
    /// The effective factor is 4 for a reset or a 10 ms frame.
    pub interpolation_q2: u8,
    pub pitch_base: Option<i16>,
    pub periodicity: Option<u8>,
    pub ltp_scale_q14: Option<i16>,
    pub subframes: Vec<SilkSubframeTrace>,
    /// Range-coder accounting in eighths of a bit. A symbol does not own
    /// an independently addressable run of bits in an arithmetic stream.
    pub bits_q3: Range<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SilkSignal {
    Inactive,
    Unvoiced,
    Voiced,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SilkSubframeTrace {
    pub log_gain: u8,
    pub gain_q16: i32,
    /// Measured at the internal LP sampling rate.
    pub pitch_lag: Option<u16>,
    pub ltp_q7: Option<[i8; 5]>,
    pub lpc_q12: Vec<i16>,
    /// Signed levels after the shell refinements and before dithering.
    pub pulses: Vec<i16>,
    pub excitation_q23: Vec<i32>,
}

#[derive(Clone, Copy)]
struct Layout {
    khz: usize,
    subframes: usize,
    intervals: usize,
    channels: usize,
}

impl Layout {
    fn new(config: OpusTocConfig, channels: usize) -> Result<Self, DecodeError> {
        if config.mode() == OpusMode::CeltOnly || !(1..=2).contains(&channels) {
            return Err(DecodeError::Invalid("invalid SILK layout"));
        }
        let duration = config.frame_duration();
        Ok(Self {
            khz: (config.bandwidth().effective_sample_rate_hz() / 1000).min(16) as usize,
            subframes: if duration.samples_48k() == 480 { 2 } else { 4 },
            intervals: duration.silk_subframe_count() as usize,
            channels,
        })
    }

    fn subframe_samples(self) -> usize {
        self.khz * 5
    }
    fn samples(self) -> usize {
        self.subframes * self.subframe_samples()
    }
    fn order(self) -> usize {
        if self.khz == 16 { 16 } else { 10 }
    }
}

#[derive(Default)]
struct Flags {
    vad: [[bool; 3]; 2],
    lbrr: [[bool; 3]; 2],
}

impl Flags {
    fn read(rd: &mut RangeDecoder<'_>, layout: Layout) -> Result<Self, DecodeError> {
        let mut flags = Self::default();
        let mut redundant = [false; 2];
        for (channel, present) in redundant.iter_mut().enumerate().take(layout.channels) {
            rd.group(SilkSymbols::F.silk_channel_header, channel as u32);
            rd.field(SilkSymbols::F.vad_flag);
            for bit in &mut flags.vad[channel][..layout.intervals] {
                *bit = rd.header_bit()?;
            }
            rd.field(SilkSymbols::F.lbrr_flag);
            *present = rd.header_bit()?;
        }
        for (channel, &present) in redundant.iter().enumerate().take(layout.channels) {
            if present {
                // Table 4 assigns zero mass to an empty set.
                let mask = if layout.intervals == 1 {
                    1
                } else {
                    rd.group(SilkSymbols::F.silk_lbrr_flags, channel as u32);
                    rd.field(SilkSymbols::F.lbrr_mask);
                    rd.cdf(tables::LBRR[layout.intervals - 2])?
                };
                for (i, bit) in flags.lbrr[channel]
                    .iter_mut()
                    .enumerate()
                    .take(layout.intervals)
                {
                    *bit = mask & (1 << i) != 0;
                }
            }
        }
        Ok(flags)
    }

    // Side coverage is known only after reading the mid-only flag.
    fn complete_mid(&self, layout: Layout) -> bool {
        self.lbrr[0][..layout.intervals].iter().all(|&bit| bit)
    }

    // Only called after complete_mid. A side without LBRR is usable
    // only when the encoder explicitly requested zero side residual.
    fn protected_channels(
        &self,
        layout: Layout,
        index: usize,
        mid_only: bool,
    ) -> Option<LbrrChannels> {
        if layout.channels == 1 {
            Some(LbrrChannels::Mono)
        } else if mid_only {
            Some(LbrrChannels::MidOnly)
        } else if self.lbrr[1][index] {
            Some(LbrrChannels::MidSide)
        } else {
            None
        }
    }

    fn trace(&self, layout: Layout) -> SilkTrace {
        let rows = |bits: &[[bool; 3]; 2]| {
            bits[..layout.channels]
                .iter()
                .map(|row| row[..layout.intervals].to_vec())
                .collect()
        };
        SilkTrace {
            rate_hz: layout.khz as u32 * 1000,
            vad: rows(&self.vad),
            lbrr: rows(&self.lbrr),
            frames: Vec::new(),
        }
    }
}

// One refinement of the integer reciprocal from §4.2.7.5.8. The
// returned mantissa approximates 2^(30 + bits) / divisor. The same
// rounding is used for the stability check and pitch rewhitening.
fn reciprocal(divisor: i64) -> (i64, u32) {
    let bits = 64 - divisor.leading_zeros();
    let normalized = divisor << (31 - bits);
    let estimate = ((1i64 << 29) - 1) / (normalized >> 16);
    let error = (1i64 << 29) - ((normalized * estimate) >> 16);
    ((estimate << 16) + ((error * estimate) >> 13), bits)
}

fn stereo_weights(rd: &mut RangeDecoder<'_>) -> Result<[i16; 2], DecodeError> {
    rd.field(SilkSymbols::F.stereo_weight_joint);
    let pair = rd.cdf(tables::STEREO[0])?;
    let mut weights = [0; 2];
    for (value, coarse) in weights.iter_mut().zip([pair / 5, pair % 5]) {
        rd.field(SilkSymbols::F.stereo_weight_index);
        let k = 3 * coarse + rd.cdf(tables::STEREO[1])?;
        rd.field(SilkSymbols::F.stereo_weight_offset);
        let offset = rd.cdf(tables::STEREO[2])? as i32;
        let base = tables::STEREO_Q13[k];
        let step = ((tables::STEREO_Q13[k + 1] - base) * 6554) >> 16;
        *value = (base + step * (2 * offset + 1)) as i16;
    }
    weights[0] -= weights[1];
    Ok(weights)
}

#[derive(Clone, Default)]
pub(super) struct SilkDecoder {
    rate_khz: usize,
    channels: usize,
    history: [History; 2],
    synthesis: [Synthesis; 2],
    stereo: Stereo,
    resamplers: [Resampler; 2],
}

/// Components actually encoded for one protected SILK interval. A
/// mid-only interval still has stereo weights, but no side residual.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LbrrChannels {
    Mono,
    MidOnly,
    MidSide,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LbrrInterval {
    /// Per-channel positions within the lost packet at 48 kHz.
    pub samples: Range<usize>,
    pub channels: LbrrChannels,
}

pub(super) struct RedundantAudio {
    pub samples: Vec<f32>,
    pub intervals: Vec<LbrrInterval>,
}

pub(super) struct SilkAudio {
    pub pcm: Vec<f32>,
    pub trace: Option<SilkTrace>,
    pub recovered: Option<RedundantAudio>,
}

impl SilkDecoder {
    pub(super) fn decode_to(
        &mut self,
        rd: &mut RangeDecoder<'_>,
        config: OpusTocConfig,
        channels: usize,
        output_channels: usize,
        request: FrameMode,
    ) -> Result<SilkAudio, DecodeError> {
        let layout = Layout::new(config, channels)?;
        if !matches!(output_channels, 1 | 2) {
            return Err(DecodeError::Invalid("invalid SILK output channels"));
        }
        let flags = Flags::read(rd, layout)?;
        let trace = matches!(request, FrameMode::Evidence);
        let after_loss = matches!(request, FrameMode::AfterLoss(_));
        let recover = after_loss && flags.complete_mid(layout);
        let mut evidence = trace.then(|| flags.trace(layout));
        // The access-unit decoder commits all stream states together.
        if self.rate_khz != layout.khz || (after_loss && !recover) {
            *self = Self::default();
            self.rate_khz = layout.khz;
        }
        let mut prior_channels = self.channels;
        if prior_channels == 1 && channels == 2 {
            self.resamplers[1] = self.resamplers[0].clone();
        }
        self.channels = channels;
        let span = layout.subframes * OpusFrameDuration::Ms5.samples_48k() as usize;
        let step = span * output_channels;
        let mut current = vec![0.; layout.intervals * step];
        let mut recovered = recover.then(|| vec![0.; current.len()]);
        let mut intervals = Vec::new();
        let mut redundant: [History; 2] = Default::default();

        for lbrr in [true, false] {
            let mut output = if lbrr {
                recovered.as_mut()
            } else {
                Some(&mut current)
            };
            let mut prior_coded = [false; 2];
            for index in 0..layout.intervals {
                let mut plane = [[0i16; MAX_SAMPLES]; 2];
                let mut weights = None;
                let mut mid_only = false;
                for channel in 0..channels {
                    let present = if lbrr {
                        flags.lbrr[channel][index]
                    } else {
                        !mid_only
                    };
                    if !present {
                        prior_coded[channel] = false;
                        if output.is_none() {
                            redundant[channel] = History::default();
                        } else {
                            // RFC 6716 §4.2.7.2. Mid-only feeds a zero side
                            // residual into the stereo unmixing process.
                            self.history[channel] = History::default();
                            self.synthesis[channel] = Synthesis::default();
                        }
                        continue;
                    }
                    let section = if lbrr {
                        SilkSymbols::F.silk_lbrr_frame
                    } else {
                        SilkSymbols::F.silk_frame
                    };
                    rd.group(section, (index * channels + channel) as u32);
                    let start_q3 = if trace { rd.tell_frac() } else { 0 };
                    let stereo = channels == 2 && channel == 0;
                    if stereo {
                        weights = Some(stereo_weights(rd)?);
                        let side_active = if lbrr {
                            flags.lbrr[1][index]
                        } else {
                            flags.vad[1][index]
                        };
                        rd.field(SilkSymbols::F.mid_only_flag);
                        mid_only = !side_active && rd.cdf(&[192, 64])? != 0;
                    }
                    let header = Header {
                        index,
                        channel,
                        lbrr,
                        mid_only,
                        start_q3,
                        vad: lbrr || flags.vad[channel][index],
                        conditional: prior_coded[channel],
                        weights: if stereo { weights } else { None },
                    };
                    let history = if output.is_none() {
                        &mut redundant[channel]
                    } else {
                        &mut self.history[channel]
                    };
                    let frame = Frame::read(rd, layout, &header, history)?;
                    // SILK-only arithmetic termination can omit trailing zeros
                    // (RFC 6716 §§4.1.2 and 5.1.5). The entropy estimate can
                    // exceed the number of physical bits in a valid frame.
                    if output.is_some() {
                        self.synthesis[channel]
                            .render(&frame, &mut plane[channel][..layout.samples()]);
                    }
                    if let Some(trace) = evidence.as_mut() {
                        trace.frames.push(frame.trace(header, rd.tell_frac()));
                    }
                    prior_coded[channel] = true;
                }
                if let Some(output) = output.as_deref_mut() {
                    if lbrr
                        && let Some(channels) = flags.protected_channels(layout, index, mid_only)
                    {
                        intervals.push(LbrrInterval {
                            samples: index * span..(index + 1) * span,
                            channels,
                        });
                    }
                    let [mid, side] = &mut plane;
                    let n = layout.samples();
                    self.render_interval(
                        &mut mid[..n],
                        &mut side[..n],
                        weights,
                        &mut output[index * step..(index + 1) * step],
                        output_channels,
                        index == 0 && prior_channels == 2,
                    );
                }
            }
            if lbrr && output.is_some() {
                // Implicit termination zeros are legal at the end of a
                // SILK frame. The LBRR prefix must still fit *before* the
                // primary layer for us to certify a redundant signal.
                if intervals.len() != layout.intervals || rd.tell() > rd.storage() as u32 * 8 {
                    *self = Self {
                        rate_khz: layout.khz,
                        channels,
                        ..Self::default()
                    };
                    recovered = None;
                    prior_channels = 0;
                } else {
                    prior_channels = channels;
                }
            }
        }
        if channels == 1 {
            self.history[1] = History::default();
            self.synthesis[1] = Synthesis::default();
        }
        Ok(SilkAudio {
            pcm: current,
            trace: evidence,
            recovered: recovered.map(|samples| RedundantAudio { samples, intervals }),
        })
    }

    fn render_interval(
        &mut self,
        mid: &mut [i16],
        side: &mut [i16],
        weights: Option<[i16; 2]>,
        output: &mut [f32],
        output_channels: usize,
        drain_right: bool,
    ) {
        // Mono uses the mid signal directly. Averaging the clipped
        // stereo outputs would discard its headroom.
        let stereo = if output_channels == 2 { weights } else { None };
        self.stereo.unmix(mid, side, stereo, self.rate_khz);
        self.resamplers[0].interpolate(self.rate_khz, mid, output, output_channels);
        if output_channels == 1 {
            return;
        }
        // On stereo -> mono the second filter still contains the end
        // of the right channel. Drain it before duplicating the left.
        if self.channels == 2 || drain_right {
            let right = if self.channels == 2 { side } else { mid };
            self.resamplers[1].interpolate(self.rate_khz, right, &mut output[1..], 2);
        } else {
            for pair in output.as_chunks_mut::<2>().0 {
                pair[1] = pair[0];
            }
        }
    }
}

#[cfg(test)]
mod tests;
