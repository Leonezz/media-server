//! Optional listening-only concealment (RFC 6716 §4.4, RFC 7845 §4.1).
//! Only complete SILK redundancy may advance a lost predictor. Waveform
//! substitution runs on separate per-stream signals before channel mapping
//! and gain, and is never fed back into a predictor or an inspection.

use std::ops::Range;

use bytes::Bytes;

use super::{
    DecodeError, DecodeMode, Decoder, ElementaryPacket, LbrrInterval, MissingFrame, OpusHead,
    PacketMode, Recovered, Stream, check,
};
use crate::{OPUS_SAMPLE_RATE_HZ, packet::MAX_OPUS_PACKET_SAMPLES_48K, toc::OpusFrameDuration};

const QUANTUM: usize = OpusFrameDuration::Ms2_5.samples_48k() as usize;
const HISTORY: usize = OpusFrameDuration::Ms20.samples_48k() as usize;
const MAX_CONCEALMENT: usize = OpusFrameDuration::Ms60.samples_48k() as usize;
const BRIDGE: usize = OPUS_SAMPLE_RATE_HZ as usize / 2000;
const SHORT_FADE: usize = OpusFrameDuration::Ms5.samples_48k() as usize;

/// A confirmed missing packet, measured on the 48 kHz clock. An empty
/// transport payload carries no TOC and cannot establish this duration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LostDuration(u32);

impl LostDuration {
    pub const fn samples_48k(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for LostDuration {
    type Error = DecodeError;
    fn try_from(samples: u32) -> Result<Self, Self::Error> {
        if !(1..=MAX_OPUS_PACKET_SAMPLES_48K).contains(&samples)
            || !samples.is_multiple_of(QUANTUM as u32)
        {
            return Err(DecodeError::Invalid(
                "invalid lost packet duration at 48 kHz",
            ));
        }
        Ok(Self(samples))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GapSource {
    /// Explicit loss reported by the caller. No packet bytes exist.
    LostPacket,
    /// Legal empty frame. Its timing is known but the wire alone cannot
    /// distinguish DTX from loss signalled by an enclosing muxer.
    EmptyFrame { toc_offset: usize, index: usize },
    /// A single entropy byte gives this decoder no usable audio. Never
    /// relabel it as a sender's request for concealment.
    ShortFrame {
        toc_offset: usize,
        index: usize,
        byte_offset: usize,
    },
}

/// Only this prefix of a gap is synthesized. The remainder of this
/// elementary stream is unavailable. Lengths count samples per channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Concealment {
    pub samples: Range<usize>,
    /// Repeated segment length in samples, not a measured pitch.
    pub period: usize,
}

/// What the device can use for one routed gap. A waveform may cover a
/// prefix only. LBRR is reported only for a full protected interval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GapFill {
    Unavailable,
    Waveform(Concealment),
    /// Byte offsets within the following access unit. The range is the
    /// complete carrier frame, not an independently decodable LBRR slice.
    Lbrr {
        toc_offset: usize,
        bytes: Range<usize>,
        /// One to three consecutive intervals, covering the whole gap.
        intervals: Vec<LbrrInterval>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayoutGap {
    pub stream: usize,
    pub samples: Range<usize>,
    pub source: GapSource,
    pub fill: GapFill,
}

/// Interleaved, gain-adjusted 48 kHz output for listening only. A gap
/// names one routed elementary stream, never all channels at that instant.
pub struct PlayoutPacket {
    pub samples: Vec<f32>,
    pub gaps: Vec<PlayoutGap>,
}

/// Consecutive packets in time order. The missing packet always retains
/// the source and fill for every affected signal.
pub struct PlayoutPair {
    pub lost: PlayoutPacket,
    pub following: PlayoutPacket,
}

/// Owns one uninterrupted configuration and run. Create a fresh player
/// on a seek or discontinuity. Neither analysis nor PCM export uses it.
pub struct PlayoutDecoder {
    decoder: Decoder,
    history: Vec<History>,
}

impl PlayoutDecoder {
    pub fn new(head: &OpusHead) -> Result<Self, DecodeError> {
        let decoder = Decoder::new(head)?;
        let history = (0..decoder.streams.len())
            .map(|stream| History::for_stream(&decoder, stream))
            .collect();
        Ok(Self { decoder, history })
    }

    /// Configuration and output routing for the current run.
    pub fn decoder(&self) -> &Decoder {
        &self.decoder
    }

    /// Decode an entire access unit before considering any of its holes.
    /// Parse, synthesis, mapping and cancellation failures commit nothing.
    pub fn decode(
        &mut self,
        bytes: Bytes,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<PlayoutPacket, DecodeError> {
        let (streams, packet) =
            self.decoder
                .prepare(bytes, PacketMode::Regular(DecodeMode::Pcm), cancelled)?;
        self.finish(streams, packet, self.history.clone(), cancelled)
    }

    /// Advance by exactly one known missing packet without waiting for
    /// another access unit. Do not derive the duration from rounded PTS.
    pub fn lost(
        &mut self,
        duration: LostDuration,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<PlayoutPacket, DecodeError> {
        check(cancelled)?;
        let mut history = self.history.clone();
        let packet = self.render_loss(duration, &mut history, Vec::new(), cancelled)?;
        check(cancelled)?;
        self.decoder.streams.fill_with(Stream::default);
        self.history = history;
        Ok(packet)
    }

    /// The immediate successor is already available. Decode both instants
    /// together. Commit neither on error or cancellation. Streams without
    /// exact, complete SILK coverage take the same fallback as lost() followed
    /// by decode(). The caller must not submit the successor twice.
    pub fn decode_after_loss(
        &mut self,
        duration: LostDuration,
        following: Bytes,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<PlayoutPair, DecodeError> {
        let (streams, mut packet) =
            self.decoder
                .prepare(following, PacketMode::AfterLoss(duration), cancelled)?;
        let mut history = self.history.clone();
        let lost = self.render_loss(
            duration,
            &mut history,
            std::mem::take(&mut packet.recovered),
            cancelled,
        )?;
        let following = self.finish(streams, packet, history, cancelled)?;
        Ok(PlayoutPair { lost, following })
    }

    fn render_loss(
        &self,
        duration: LostDuration,
        history: &mut [History],
        recovered: Vec<Recovered>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<PlayoutPacket, DecodeError> {
        let n = duration.samples_48k() as usize;
        let mut blocks = Vec::with_capacity(history.len());
        let mut gaps = Vec::new();
        let mut protected = recovered.into_iter().peekable();
        for (stream, state) in history.iter_mut().enumerate() {
            check(cancelled)?;
            let signal = protected.next_if(|entry| entry.stream == stream);
            if state.audible.is_empty() {
                // Keep column indices stable without materializing unused silence.
                blocks.push(Vec::new());
                continue;
            }
            let width = self.decoder.stream_width(stream);
            let fill = if let Some(signal) = signal {
                if signal.audio.samples.len() != n * width {
                    return Err(DecodeError::Invalid("inconsistent LBRR duration"));
                }
                blocks.push(signal.audio.samples);
                // A redundant signal may advance SILK, but is never used
                // as fresh source audio by the waveform predictor.
                state.clear();
                GapFill::Lbrr {
                    toc_offset: signal.toc_offset,
                    bytes: signal.bytes,
                    intervals: signal.audio.intervals,
                }
            } else {
                let mut block = vec![0.; n * width];
                let fill = state.fill(&mut block, width, 0);
                blocks.push(block);
                fill
            };
            gaps.push(PlayoutGap {
                stream,
                samples: 0..n,
                source: GapSource::LostPacket,
                fill,
            });
        }
        let samples = self.decoder.render(blocks, n, cancelled)?;
        Ok(PlayoutPacket { samples, gaps })
    }

    fn finish(
        &mut self,
        streams: Vec<Stream>,
        packet: ElementaryPacket,
        mut history: Vec<History>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<PlayoutPacket, DecodeError> {
        let ElementaryPacket {
            mut blocks,
            duration,
            missing,
            ..
        } = packet;
        let mut gaps: Vec<_> = missing
            .into_iter()
            .filter(|m| m.affects_output)
            .map(PlayoutGap::from_missing)
            .collect();
        // The shared packet reader visits streams in order, then frames
        // in time order. All bounds have been checked against the TOCs.
        let mut pending = gaps.iter_mut().peekable();
        for (stream, (state, block)) in history.iter_mut().zip(&mut blocks).enumerate() {
            check(cancelled)?;
            if state.audible.is_empty() {
                continue;
            }
            let width = self.decoder.stream_width(stream);
            let mut start = 0;
            while let Some(gap) = pending.next_if(|gap| gap.stream == stream) {
                check(cancelled)?;
                let end = gap.samples.start * width;
                state.record(&block[start..end], width);
                start = gap.samples.end * width;
                if matches!(gap.source, GapSource::ShortFrame { .. }) {
                    state.clear();
                } else {
                    gap.fill = state.fill(&mut block[end..start], width, gap.samples.start);
                }
            }
            state.record(&block[start..], width);
        }
        let samples = self.decoder.render(blocks, duration, cancelled)?;
        check(cancelled)?;
        self.decoder.streams = streams;
        self.history = history;
        Ok(PlayoutPacket { samples, gaps })
    }
}

impl PlayoutGap {
    /// Only the inferred waveform counts as synthesized audio.
    pub fn concealment(&self) -> Option<&Concealment> {
        match &self.fill {
            GapFill::Waveform(prefix) => Some(prefix),
            _ => None,
        }
    }

    fn from_missing(frame: MissingFrame) -> Self {
        let MissingFrame {
            stream,
            toc_offset,
            index,
            bytes,
            samples,
            ..
        } = frame;
        let source = if bytes.is_empty() {
            GapSource::EmptyFrame { toc_offset, index }
        } else {
            GapSource::ShortFrame {
                toc_offset,
                index,
                byte_offset: bytes.start,
            }
        };
        Self {
            stream,
            samples,
            source,
            fill: GapFill::Unavailable,
        }
    }
}

#[derive(Clone)]
struct History {
    // Each elementary signal has at most two components. A silent
    // projection column must not influence its audible sibling's pitch.
    audible: Range<usize>,
    real: Vec<f32>,
    repeat: Option<Repeat>,
}

#[derive(Clone)]
struct Repeat {
    period: usize,
    limit: usize,
    elapsed: usize,
}

impl History {
    fn for_stream(decoder: &Decoder, stream: usize) -> Self {
        let mut active = (0..decoder.stream_width(stream))
            .filter(|&ch| decoder.stream_outputs(stream, Some(ch)).next().is_some());
        let audible = match active.next() {
            Some(first) => first..active.next().unwrap_or(first) + 1,
            None => 0..0,
        };
        Self {
            audible,
            real: Vec::new(),
            repeat: None,
        }
    }

    fn clear(&mut self) {
        self.real.clear();
        self.repeat = None;
    }

    fn record(&mut self, real: &[f32], width: usize) {
        if real.is_empty() {
            return;
        }
        if self.repeat.take().is_some() {
            self.real.clear();
        }
        let cap = HISTORY * width;
        let recent = &real[real.len().saturating_sub(cap)..];
        self.real
            .drain(..(self.real.len() + recent.len()).saturating_sub(cap));
        self.real.extend_from_slice(recent);
    }

    fn fill(&mut self, out: &mut [f32], width: usize, start: usize) -> GapFill {
        self.conceal(out, width, start)
            .map_or(GapFill::Unavailable, GapFill::Waveform)
    }

    fn conceal(&mut self, out: &mut [f32], width: usize, start: usize) -> Option<Concealment> {
        if self.real.is_empty() {
            return None;
        }
        let repeat = self
            .repeat
            .get_or_insert_with(|| Repeat::estimate(&self.real, width, self.audible.clone()));
        let count = (out.len() / width).min(repeat.limit - repeat.elapsed);
        if count == 0 {
            return None;
        }
        let cycle = &self.real[self.real.len() - repeat.period * width..];
        for (i, frame) in out.chunks_exact_mut(width).take(count).enumerate() {
            let at = repeat.elapsed + i;
            let gain = 1. - at as f32 / (repeat.limit - 1) as f32;
            let base = at % repeat.period * width;
            for (ch, sample) in frame.iter_mut().enumerate() {
                let value = cycle[base + ch];
                // A weak match may start far from the last real sample.
                // Ease into this short fade over the first half millisecond.
                let value = if repeat.limit <= SHORT_FADE && at < BRIDGE {
                    let last = cycle[cycle.len() - width + ch];
                    last + (value - last) * (at as f32 / BRIDGE as f32)
                } else {
                    value
                };
                *sample = value * gain;
            }
        }
        repeat.elapsed += count;
        Some(Concealment {
            samples: start..start + count,
            period: repeat.period,
        })
    }
}

impl Repeat {
    // Compare up to 5 ms of the routed components together. Coarse search and
    // local refinement bound the work even for the longest loss burst.
    fn estimate(signal: &[f32], width: usize, audible: Range<usize>) -> Self {
        const STRIDE: usize = 4;
        const MIN_LAG: usize = OPUS_SAMPLE_RATE_HZ as usize / 1000;
        let frames = signal.len() / width;
        let window = SHORT_FADE.min(frames / 2);
        let max_lag = frames - window;
        let score = |lag: usize, stride: usize| {
            let mut energy = 0.;
            let mut cross = 0.;
            for i in (frames - window..frames).step_by(stride) {
                for ch in audible.clone() {
                    let a = f64::from(signal[i * width + ch]);
                    let b = f64::from(signal[(i - lag) * width + ch]);
                    energy += a * a + b * b;
                    cross += a * b;
                }
            }
            if energy > 0. { 2. * cross / energy } else { 0. }
        };
        let mut best = 0.;
        let mut period = MIN_LAG;
        for lag in (MIN_LAG..=max_lag).step_by(STRIDE) {
            let value = score(lag, STRIDE);
            if value > best {
                (best, period) = (value, lag);
            }
        }
        let coarse = period;
        best = 0.;
        for lag in coarse.saturating_sub(STRIDE).max(MIN_LAG)..=(coarse + STRIDE).min(max_lag) {
            let value = score(lag, 1);
            if value > best {
                (best, period) = (value, lag);
            }
        }
        // Avoid a sustained buzz on unvoiced or very short signals.
        let (period, limit) = if best >= 0.6 {
            (period, MAX_CONCEALMENT)
        } else {
            // Do not loop a weakly matched transient at half gain. The
            // final sample in this single pass is always attenuated to zero.
            let tail = frames.min(SHORT_FADE);
            (tail, tail)
        };
        Self {
            period,
            limit,
            elapsed: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shared_stereo_period_survives_packet_boundaries_and_fades_only_once() {
        const PERIOD: usize = 160;
        let tone = |i: usize| {
            let phase = (i % PERIOD) as f32 * std::f32::consts::TAU / PERIOD as f32;
            [0.5 * phase.sin(), 0.25 * phase.cos()]
        };
        let mut whole = History::for_stream(&Decoder::new(&OpusHead::stereo_48k(0)).unwrap(), 0);
        whole.record(&(0..HISTORY * 2).flat_map(tone).collect::<Vec<_>>(), 2);
        assert_eq!(whole.real.len(), HISTORY * 2);
        let mut pieces = whole.clone();
        let mut out = vec![0.; MAX_CONCEALMENT * 4];
        let prefix = whole.conceal(&mut out, 2, QUANTUM).unwrap();
        assert_eq!(prefix.samples, QUANTUM..QUANTUM + MAX_CONCEALMENT);
        assert_eq!(prefix.period, PERIOD);
        for (i, row) in out.as_chunks::<2>().0.iter().enumerate() {
            let fade = (1. - i as f32 / (MAX_CONCEALMENT - 1) as f32).max(0.);
            assert_eq!(*row, tone(i).map(|v| v * fade));
        }
        for (i, expected) in out.as_chunks::<{ 2 * QUANTUM }>().0.iter().enumerate() {
            let mut block = [0.; 2 * QUANTUM];
            let patch = pieces.conceal(&mut block, 2, 0);
            assert_eq!(patch.is_some(), i * QUANTUM < MAX_CONCEALMENT);
            assert_eq!(block.as_slice(), expected);
        }
        assert_eq!(pieces.real, whole.real);
        pieces.record(&[0.; 2 * QUANTUM], 2);
        assert_eq!(pieces.real, [0.; 2 * QUANTUM]);
        assert!(pieces.repeat.is_none());
    }

    #[test]
    fn a_silent_projection_column_cannot_select_the_audible_period() {
        use crate::head::{AmbisonicsLayout, OpusChannelMapping};
        use std::num::NonZeroU8;
        let mut head = OpusHead::stereo_48k(0);
        head.output_channel_count = NonZeroU8::new(4).unwrap();
        for active in [0, 1] {
            let mut weights = vec![0; 8];
            weights[4 * active] = 16384;
            head.channel_mapping = OpusChannelMapping::Family3ProjectionAmbisonics {
                layout: AmbisonicsLayout {
                    order: 1,
                    non_diegetic_stereo: false,
                },
                stream_count: NonZeroU8::new(1).unwrap(),
                coupled_count: 1,
                demixing_matrix_q15: weights,
            };
            let mut decoder = PlayoutDecoder::new(&head).unwrap();
            let real = (0..HISTORY)
                .flat_map(|i| {
                    let mut row = [((i % 100) as f32 - 50.) / 50.; 2];
                    row[active] = 0.02 * ((i % 160) as f32 * std::f32::consts::TAU / 160.).sin();
                    row
                })
                .collect::<Vec<_>>();
            decoder.history[0].record(&real, 2);
            let lost = decoder
                .lost(LostDuration::try_from(960).unwrap(), &mut || false)
                .unwrap();
            let repaired = lost.gaps[0].concealment().unwrap();
            assert_eq!(repaired.period, 160);
            assert_eq!(repaired.samples, 0..960);
            assert!(
                lost.samples
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|row| row[1..] == [0.; 3])
            );
        }
    }

    #[test]
    fn weak_correlation_bridges_from_real_pcm_and_times_out_early() {
        let mut history = History::for_stream(&Decoder::new(&OpusHead::mono_48k(0)).unwrap(), 0);
        let mut real = [0.; HISTORY];
        real[HISTORY - 1] = 0.6;
        history.record(&real, 1);
        let mut out = [0.; HISTORY];
        assert_eq!(
            history.conceal(&mut out, 1, 0).unwrap().samples,
            0..SHORT_FADE
        );
        assert_eq!(out[0], 0.6);
        assert!(out[1] < out[0] && out[1] > 0.);
        assert!(out[BRIDGE..].iter().all(|&v| v == 0.));
        history.record(&real[HISTORY - QUANTUM..], 1);
        let mut short = [0.; SHORT_FADE];
        let fade = history.conceal(&mut short, 1, 0).unwrap();
        assert_eq!(fade.samples, 0..QUANTUM);
        assert!(short[BRIDGE..].iter().all(|&v| v == 0.));
        assert!(history.conceal(&mut out, 1, 0).is_none());
    }
}
