//! RFC 6716 §4, including the corrections in RFC 8251. One decoder per
//! consecutive run. Packet framing and channel mapping belong to the codec.
mod celt;
mod frame;
mod playout;
mod range;
mod silk;
#[cfg(test)]
mod tests;

pub use celt::{CeltBand, CeltPartition, CeltPostFilter, CeltTrace};
pub use frame::{Entropy, FrameEvidence, Transition, TransitionPosition};
pub use playout::{
    Concealment, GapFill, GapSource, LostDuration, PlayoutDecoder, PlayoutGap, PlayoutPacket,
    PlayoutPair,
};
pub use silk::{
    LbrrChannels, LbrrInterval, SilkFrameTrace, SilkSignal, SilkSubframeTrace, SilkTrace,
};

use std::ops::Range;

use bytes::Bytes;
use wire_codec::{
    ByteCursor, ByteReader, InspectOptions, InspectReport, StructSchema, WireCodecError,
    WireInspectWith,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::{
    access_unit::{self, OpusAccessUnit},
    errors::OpusCodecError,
    head::{ChannelMapEntry, OpusChannelMapping, OpusHead},
    packet::{OpusPacket, walk_packet},
    toc::OpusFrameCountCode,
};
use frame::Stream;

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("Opus decoding cancelled")]
    Cancelled,
    #[error("Opus frame contains no coded audio (DTX or packet loss)")]
    NoAudio,
    #[error(transparent)]
    Packet(#[from] OpusCodecError),
    #[error("invalid Opus frame: {0}")]
    Invalid(&'static str),
    #[error("Opus frame needs {used} bits but provides {available}")]
    BitBudget { used: u32, available: u32 },
    #[error("unsupported Opus channel mapping family {0}")]
    Mapping(u8),
    #[error("Opus stream {stream}, frame {frame}: {source}")]
    Frame {
        stream: usize,
        frame: usize,
        #[source]
        source: Box<DecodeError>,
    },
}

impl Diagnostic for DecodeError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Cancelled => reason!("opus.cancelled"),
            Self::NoAudio => reason!("opus.no_audio"),
            Self::Packet(error) => return error.diagnostic(),
            Self::Invalid(_) => reason!("opus.invalid_data"),
            Self::BitBudget { used, available } => {
                reason!("opus.bit_budget", used = *used, available = *available)
            }
            Self::Mapping(family) => reason!("opus.mapping", family = *family),
            Self::Frame { source, .. } => return source.diagnostic(),
        })
    }
}

impl From<WireCodecError> for DecodeError {
    fn from(error: WireCodecError) -> Self {
        Self::Packet(error.into())
    }
}

/// A frame with duration but no usable entropy payload. RFC 7845 §4.1
/// allows it to share a packet with valid frames. No PLC is synthesized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingFrame {
    pub stream: usize,
    pub index: usize,
    pub toc_offset: usize,
    pub bytes: Range<usize>,
    pub samples: Range<usize>,
    pub affects_output: bool,
}

/// Select how much output a caller needs. The same syntax and predictor
/// updates run in each mode, including for frames beyond the evidence budget.
#[derive(Clone, Copy, Debug)]
pub enum DecodeMode {
    /// Advance the predictor and overlap state without mixing output channels.
    History,
    Pcm,
    /// Limit retained analysis per elementary stream, never decoded audio.
    Analysis {
        frames_per_stream: usize,
    },
}

/// Interleaved 48 kHz samples in the declared output order, with the header
/// gain applied. Container pre-skip and end trimming belong to the timeline.
#[derive(Debug, PartialEq)]
pub struct DecodedPacket {
    pub samples: Vec<f32>,
    pub frames: Vec<FrameEvidence>,
    /// Present frames beyond the requested analysis budget. Always zero
    /// for PCM or history-only requests, which never collect evidence.
    pub omitted_frames: usize,
    /// Only timing placeholders are stored at missing sample positions.
    /// Other elementary streams at the same instant are still decoded.
    pub missing: Vec<MissingFrame>,
    /// XOR of the last frame range of each elementary stream.
    pub final_range: u32,
}

impl DecodedPacket {
    /// Intervals where at least one routed component is missing. The stream
    /// annotations in `missing` preserve finer-grained source provenance.
    pub fn gaps(&self) -> Vec<Range<usize>> {
        let mut intervals: Vec<_> = self
            .missing
            .iter()
            .filter(|g| g.affects_output)
            .map(|g| g.samples.clone())
            .collect();
        intervals.sort_unstable_by_key(|r| r.start);
        let mut gaps: Vec<Range<usize>> = Vec::new();
        for range in intervals {
            if let Some(last) = gaps.last_mut()
                && range.start <= last.end
            {
                last.end = last.end.max(range.end);
            } else {
                gaps.push(range);
            }
        }
        gaps
    }
}

/// Holds independent synthesis and entropy history for every coded stream.
/// An invalid packet leaves all stream histories at the preceding boundary.
pub struct Decoder {
    head: OpusHead,
    gain: f32,
    coupled: usize,
    streams: Vec<Stream>,
}

impl Decoder {
    pub fn new(head: &OpusHead) -> Result<Self, DecodeError> {
        head.validate()?;
        let coupled = match &head.channel_mapping {
            OpusChannelMapping::Family0 => head.output_channel_count.get() - 1,
            OpusChannelMapping::Family1Vorbis { coupled_count, .. }
            | OpusChannelMapping::Family2Ambisonics { coupled_count, .. }
            | OpusChannelMapping::Family3ProjectionAmbisonics { coupled_count, .. }
            | OpusChannelMapping::Family255Discrete { coupled_count, .. } => *coupled_count,
            OpusChannelMapping::Unknown { family, .. } => {
                return Err(DecodeError::Mapping(*family));
            }
        } as usize;
        Ok(Self {
            head: head.clone(),
            gain: head.output_gain.linear_amplitude_scale() as f32,
            coupled,
            streams: vec![Stream::default(); head.channel_mapping.stream_count().get() as usize],
        })
    }

    pub fn head(&self) -> &OpusHead {
        &self.head
    }

    /// Advance synthesis without retaining coefficients, pulse vectors or symbols.
    pub fn decode_pcm(&mut self, bytes: Bytes) -> Result<DecodedPacket, DecodeError> {
        self.decode_with(bytes, DecodeMode::Pcm, &mut || false)
    }

    pub fn decode(&mut self, bytes: Bytes) -> Result<DecodedPacket, DecodeError> {
        self.decode_with(
            bytes,
            DecodeMode::Analysis {
                frames_per_stream: usize::MAX,
            },
            &mut || false,
        )
    }

    /// A failed or cancelled access unit leaves all elementary histories intact.
    pub fn decode_with(
        &mut self,
        bytes: Bytes,
        mode: DecodeMode,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<DecodedPacket, DecodeError> {
        let (streams, packet) = self.prepare(bytes, PacketMode::Regular(mode), cancelled)?;
        let packet = packet.mix(self, cancelled)?;
        check(cancelled)?;
        self.streams = streams;
        Ok(packet)
    }

    // Keep the elementary signals separate through the final framing
    // and duration checks. Only the caller that successfully mixes them
    // can commit the predictors for the next access unit.
    fn prepare(
        &self,
        bytes: Bytes,
        mode: PacketMode,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(Vec<Stream>, ElementaryPacket), DecodeError> {
        check(cancelled)?;
        let mut candidates = self.streams.clone();
        let packet = ElementaryPacket::decode_wire_with(
            &mut ByteReader::from_bytes(bytes),
            Context {
                decoder: self,
                candidates: &mut candidates,
                mode,
                cancelled,
            },
        )?;
        check(cancelled)?;
        Ok((candidates, packet))
    }

    /// Inspect the next access unit without advancing playback state.
    pub fn inspect(
        &self,
        bytes: Bytes,
        options: InspectOptions,
    ) -> InspectReport<DecodedPacket, DecodeError> {
        let report = ElementaryPacket::inspect_bytes_with_options(
            bytes,
            Context {
                decoder: self,
                candidates: &mut self.streams.clone(),
                mode: PacketMode::Regular(DecodeMode::Analysis {
                    frames_per_stream: usize::MAX,
                }),
                cancelled: &mut || false,
            },
            options,
        );
        InspectReport {
            parsed: report.parsed.and_then(|p| p.mix(self, &mut || false)),
            tree: report.tree,
        }
    }

    /// Request only the paged syntax tree. No sample mixing or parallel
    /// collection of plot data is needed when expanding a wire field.
    pub fn inspect_syntax(
        &self,
        bytes: Bytes,
        options: InspectOptions,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> InspectReport<(), DecodeError> {
        let report = ElementaryPacket::inspect_bytes_with_options(
            bytes,
            Context {
                decoder: self,
                candidates: &mut self.streams.clone(),
                mode: PacketMode::Regular(DecodeMode::History),
                cancelled,
            },
            options,
        );
        InspectReport {
            parsed: report.parsed.map(drop),
            tree: report.tree,
        }
    }

    /// Coupled streams own two adjacent output columns, even for a mono TOC.
    /// Out-of-range indices never name a coupled stream.
    pub fn is_coupled(&self, stream: usize) -> bool {
        stream < self.coupled
    }

    fn stream_width(&self, stream: usize) -> usize {
        1 + usize::from(self.is_coupled(stream))
    }

    /// PCM outputs fed by an elementary stream, in interleaved order.
    /// A silent mapping or an all-zero projection adds no edge.
    /// Pass a stream-local output index for a single component, or None
    /// for the union of all components (shared coding and gap handling).
    pub fn stream_outputs(
        &self,
        stream: usize,
        component: Option<usize>,
    ) -> impl Iterator<Item = usize> + '_ {
        let width = usize::from(self.head.output_channel_count.get());
        (0..width).filter(move |&row| {
            if stream >= self.streams.len() {
                return false;
            }
            let start = stream + stream.min(self.coupled);
            let end = start + self.stream_width(stream);
            let mut columns = match component {
                None => start..end,
                Some(i) if i < end - start => start+i..start+i+1,
                Some(_) => return false,
            };
            match &self.head.channel_mapping {
                OpusChannelMapping::Family0 => columns.contains(&row),
                OpusChannelMapping::Family1Vorbis { mapping, .. }
                | OpusChannelMapping::Family2Ambisonics { mapping, .. }
                | OpusChannelMapping::Family255Discrete { mapping, .. } => {
                    matches!(mapping[row], ChannelMapEntry::DecodedChannel(i) if columns.contains(&usize::from(i)))
                }
                OpusChannelMapping::Family3ProjectionAmbisonics { demixing_matrix_q15, .. } =>
                    columns.any(|column| demixing_matrix_q15[column * width + row] != 0),
                OpusChannelMapping::Unknown { .. } => false,
            }
        })
    }

    fn render(
        &self,
        blocks: Vec<Vec<f32>>,
        duration: usize,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<f32>, DecodeError> {
        if matches!(self.head.channel_mapping, OpusChannelMapping::Family0) {
            let mut out = blocks.into_iter().next().expect("at least one stream");
            if self.gain != 1.0 {
                for sample in &mut out {
                    *sample *= self.gain;
                }
            }
            return Ok(out);
        }
        let channels = usize::from(self.head.output_channel_count.get());
        // The first M streams each contribute L,R. All remaining streams
        // contribute one channel, regardless of their per-frame TOC flags.
        let mut columns = Vec::with_capacity(self.streams.len() + self.coupled);
        for (i, block) in blocks.iter().enumerate() {
            let width = self.stream_width(i);
            for offset in 0..width {
                columns.push(block.iter().skip(offset).step_by(width));
            }
        }
        let mut out = vec![0.0; duration * channels];
        match &self.head.channel_mapping {
            OpusChannelMapping::Family0 => unreachable!("handled before remapping"),
            OpusChannelMapping::Family1Vorbis { mapping, .. }
            | OpusChannelMapping::Family2Ambisonics { mapping, .. }
            | OpusChannelMapping::Family255Discrete { mapping, .. } => {
                for (row, entry) in mapping.iter().enumerate() {
                    check(cancelled)?;
                    if let ChannelMapEntry::DecodedChannel(i) = entry {
                        for (dest, value) in out[row..]
                            .iter_mut()
                            .step_by(channels)
                            .zip(columns[*i as usize].clone())
                        {
                            *dest = *value * self.gain;
                        }
                    }
                }
            }
            OpusChannelMapping::Family3ProjectionAmbisonics {
                demixing_matrix_q15,
                ..
            } => {
                for (column, weights) in columns
                    .into_iter()
                    .zip(demixing_matrix_q15.chunks_exact(channels))
                {
                    check(cancelled)?;
                    for (row, &weight) in weights.iter().enumerate().filter(|&(_, w)| *w != 0) {
                        let factor = self.gain * f32::from(weight) / 32768.;
                        for (dest, value) in
                            out[row..].iter_mut().step_by(channels).zip(column.clone())
                        {
                            *dest += value * factor;
                        }
                    }
                }
            }
            OpusChannelMapping::Unknown { .. } => unreachable!("validated at construction"),
        }
        Ok(out)
    }
}

fn check(cancelled: &mut dyn FnMut() -> bool) -> Result<(), DecodeError> {
    if cancelled() {
        Err(DecodeError::Cancelled)
    } else {
        Ok(())
    }
}

// Only the listening decoder can supply a verified preceding loss. The
// ordinary decode and inspection APIs cannot request synthetic or LBRR PCM.
#[derive(Clone, Copy)]
enum PacketMode {
    Regular(DecodeMode),
    AfterLoss(LostDuration),
}

#[derive(Clone, Copy)]
enum FrameMode {
    Pcm,
    Evidence,
    AfterLoss(LostDuration),
}

struct Context<'a> {
    decoder: &'a Decoder,
    candidates: &'a mut [Stream],
    mode: PacketMode,
    cancelled: &'a mut dyn FnMut() -> bool,
}

// The carrier location belongs to the packet reader. SILK provides
// the protected intervals without assuming how frames were packed.
struct Recovered {
    stream: usize,
    toc_offset: usize,
    bytes: Range<usize>,
    audio: silk::RedundantAudio,
}

// Physical gaps are attached to these unmixed stream signals. Optional
// playout can repair one stream without replacing any of the others.
struct ElementaryPacket {
    recovered: Vec<Recovered>,
    blocks: Vec<Vec<f32>>,
    duration: usize,
    frames: Vec<FrameEvidence>,
    missing: Vec<MissingFrame>,
    final_range: u32,
    omitted_frames: usize,
}

impl ElementaryPacket {
    fn mix(
        self,
        decoder: &Decoder,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<DecodedPacket, DecodeError> {
        let samples = if self.blocks.is_empty() {
            Vec::new() // History only.
        } else {
            decoder.render(self.blocks, self.duration, cancelled)?
        };
        Ok(DecodedPacket {
            samples,
            frames: self.frames,
            missing: self.missing,
            final_range: self.final_range,
            omitted_frames: self.omitted_frames,
        })
    }
}

impl WireInspectWith<Context<'_>> for ElementaryPacket {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &OpusAccessUnit::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        context: Context<'_>,
    ) -> Result<Self, DecodeError> {
        let Context {
            decoder,
            candidates,
            mode,
            cancelled,
        } = context;
        let (mode, lost) = match mode {
            PacketMode::Regular(mode) => (mode, None),
            PacketMode::AfterLoss(duration) => (DecodeMode::Pcm, Some(duration)),
        };
        let mut recovered = Vec::new();
        let render = !matches!(mode, DecodeMode::History);
        let mut omitted_frames = 0;
        let start = cursor.remaining();
        let mut blocks = Vec::with_capacity(candidates.len());
        let mut frames = Vec::new();
        let mut missing = Vec::new();
        let mut final_range = 0;
        let count = decoder.head.channel_mapping.stream_count();
        let duration = access_unit::streams::<_, DecodeError>(
            cursor,
            count,
            |c, stream, delimited| {
                let toc_offset = start - c.remaining();
                let mut output = Vec::new();
                let mut last_range = 0;
                let mut written = 0;
                let channels = decoder.stream_width(stream);
                // Unrouted streams must still pass the full packet grammar.
                // Their lost signals need no synthesis or recovery buffer.
                let mut audible = None;
                let mut routed = || {
                    *audible.get_or_insert_with(|| {
                        decoder.stream_outputs(stream, None).next().is_some()
                    })
                };
                let loss = if lost.is_some() && !routed() {
                    candidates[stream] = Stream::default();
                    None
                } else {
                    lost
                };
                let summary = walk_packet::<_, DecodeError>(c, delimited, |c, toc, index, len| {
                    check(cancelled)?;
                    let evidence = matches!(mode,DecodeMode::Analysis{frames_per_stream} if index<frames_per_stream);
                    let at = start - c.remaining();
                    let frame_index = (toc.frame_count_code != OpusFrameCountCode::SingleFrame)
                        .then_some(index as u32);
                    let (bytes, mut trace) =
                        c.take_partition(OpusPacket::F.frames, frame_index, len)?;
                    // Redundancy in later frames covers audio inside this
                    // packet, not the missing interval before the packet.
                    let request = match (index, loss) {
                        (0, Some(duration)) => FrameMode::AfterLoss(duration),
                        _ if evidence => FrameMode::Evidence,
                        _ => FrameMode::Pcm,
                    };
                    let result = candidates[stream].decode(
                        &bytes,
                        toc.config,
                        usize::from(toc.channels().get()),
                        channels,
                        request,
                        C::TRACING.then_some(&mut trace),
                    );
                    c.finish_partition(trace);
                    let first = written;
                    let frame = match result {
                        Ok(frame) => frame,
                        Err(DecodeError::NoAudio) => {
                            // Missing coded data breaks this elementary history
                            // only. Preserve the full packet clock and parse all
                            // subsequent streams and frames at their real offsets.
                            candidates[stream] = Stream::default();
                            last_range = 0;
                            let end = first + toc.frame_duration().samples_48k() as usize;
                            missing.push(MissingFrame {
                                stream,
                                index,
                                toc_offset,
                                bytes: at..at + len,
                                samples: first..end,
                                affects_output: routed(),
                            });
                            written = end;
                            if render {
                                output.resize(end * channels, 0.);
                            }
                            return Ok(());
                        }
                        Err(source) => {
                            return Err(DecodeError::Frame {
                                stream,
                                frame: index,
                                source: Box::new(source),
                            });
                        }
                    };
                    if let Some(audio) = frame.recovered {
                        recovered.push(Recovered {
                            stream,
                            toc_offset,
                            bytes: at..at + len,
                            audio,
                        });
                    }
                    last_range = frame.final_range;
                    written += frame.pcm.len() / channels;
                    if render {
                        output.extend_from_slice(&frame.pcm);
                    }
                    if !evidence && matches!(mode, DecodeMode::Analysis { .. }) {
                        omitted_frames += 1;
                    }
                    if evidence {
                        frames.push(FrameEvidence {
                            stream,
                            toc_offset,
                            index,
                            bytes: at..at + len,
                            samples: first..written,
                            toc,
                            output_channels: channels,
                            entropy: frame.entropy,
                            silk: frame.silk,
                            celt: frame.celt,
                            transition: frame.transition,
                            final_range: last_range,
                        });
                    }
                    Ok(())
                })?;
                let n = summary.total_samples_48k();
                if written != n as usize {
                    return Err(DecodeError::Invalid("inconsistent decoded duration"));
                }
                if render {
                    blocks.push(output);
                }
                final_range ^= last_range;
                Ok(n)
            },
        )?;
        Ok(Self {
            recovered,
            blocks,
            duration: duration as usize,
            frames,
            missing,
            final_range,
            omitted_frames,
        })
    }
}
