//! Decode a demuxed Opus access unit. Preserve the untrimmed block for
//! inspection. Pre-skip and the end of an edit belong to the timeline.
mod probe;

use std::sync::Arc;

use analyzer_core::{AnalysisSession, FrameId, InspectView, MediaFrame, SessionOrigin, SubUnit};
use analyzer_inputs::{codecs::OPUS_ID, units};
use analyzer_playback::{
    AudioChannels, AudioPlayout, AudioPurpose, AudioSharing, ChannelLayout, FrameError, GapSource,
    PlayoutChunk, PlayoutGap, Speaker,
};
use codec_opus::{
    OPUS_SAMPLE_RATE_HZ,
    access_unit::OpusAccessUnit,
    decode::{DecodeError as OpusError, DecodeMode, Decoder, GapSource as OpusGap, PlayoutDecoder},
    head::{OpusChannelMapping, OpusHead, VorbisSpeaker},
    toc::OpusToc,
};
use tokio_util::bytes::Bytes;
use wire_codec::{InspectFocus, InspectOptions, WireDecode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::audio::{self, Access, MAX_PACKET_BYTES, Position, check};
use crate::{AudioDecoder, DecodeError, DecodeResult, DecodedAudioChunk, errors::AudioIssue};

// A sustained CELT tone can still be several dB low after an 80 ms seek.
// Warm up for 200 ms, at most 80 packets at the minimum 2.5 ms duration.
const PREROLL_SAMPLES: u32 = OPUS_SAMPLE_RATE_HZ / 5;

#[derive(Default)]
pub struct OpusDecoder {
    active: Option<Stream<Decoder>>,
}

#[derive(Default)]
pub(super) struct OpusPlayout {
    active: Option<Stream<PlayoutDecoder>>,
    routes: Option<Routes>,
}

// A clock discontinuity resets prediction but does not change the
// channel projection. Keep one shared list per signal and mapping.
struct Routes {
    head: OpusHead,
    outputs: Vec<Option<AudioChannels>>,
}

impl Routes {
    fn for_head(head: &OpusHead) -> Self {
        Self {
            head: head.clone(),
            outputs: vec![None; usize::from(head.channel_mapping.stream_count().get())],
        }
    }
}

struct Stream<D> {
    at: Position,
    decoder: D,
}

struct Layout {
    head: OpusHead,
    inferred: bool,
}

fn speakers(head: &OpusHead) -> ChannelLayout {
    let count = head.output_channel_count.get();
    match &head.channel_mapping {
        OpusChannelMapping::Family0 if count == 1 => ChannelLayout::mono(),
        OpusChannelMapping::Family0 => ChannelLayout::stereo(),
        OpusChannelMapping::Family1Vorbis { layout, .. } => ChannelLayout::new(
            layout
                .speakers()
                .iter()
                .map(|speaker| match speaker {
                    VorbisSpeaker::Mono => Speaker::Mono,
                    VorbisSpeaker::FrontLeft => Speaker::FrontLeft,
                    VorbisSpeaker::FrontCenter => Speaker::FrontCenter,
                    VorbisSpeaker::FrontRight => Speaker::FrontRight,
                    VorbisSpeaker::SideLeft => Speaker::SideLeft,
                    VorbisSpeaker::SideRight => Speaker::SideRight,
                    VorbisSpeaker::RearLeft => Speaker::BackLeft,
                    VorbisSpeaker::RearRight => Speaker::BackRight,
                    VorbisSpeaker::RearCenter => Speaker::BackCenter,
                    VorbisSpeaker::Lfe => Speaker::Lfe,
                })
                .collect::<Vec<_>>(),
        ),
        // ACN coefficients and application-defined channels do not have
        // individual speaker positions. Preserve their actual output order.
        _ => ChannelLayout::discrete(count.into()),
    }
}

fn layout(
    session: &AnalysisSession,
    frame: &MediaFrame,
    bytes: &[u8],
) -> Result<Layout, AudioIssue> {
    let inferred = || {
        let first = *bytes
            .first()
            .ok_or(codec_opus::errors::OpusCodecError::EmptyPacket)?;
        let head = if OpusToc::from_byte(first).channels().get() == 1 {
            OpusHead::mono_48k(0)
        } else {
            OpusHead::stereo_48k(0)
        };
        Ok::<_, AudioIssue>(Layout {
            head,
            inferred: true,
        })
    };
    let Some(id) = session.sample_binding(frame).configuration else {
        return inferred();
    };
    let header = session.frame(id).ok_or(AudioIssue::MissingHeader)?;
    if header.payload_range.is_empty() {
        if header.is_corrupted {
            return Err(AudioIssue::InvalidHeader(header.id.0));
        }
        let Some(codec_common::audio::AudioConfig::Opus(opus)) =
            analyzer_inputs::effective_audio_config(session, frame.id)
        else {
            return inferred();
        };
        if opus.channel_mapping.is_none() {
            if opus.channels.count() > 2 {
                return Err(AudioIssue::Unsupported("Missing Opus multistream mapping"));
            }
            // A transport default of two channels does not override the TOC.
            let mut layout = inferred()?;
            layout.head.output_gain = opus.output_gain;
            layout.head.pre_skip = opus.pre_skip;
            return Ok(layout);
        }
        let head = opus.to_opus_head().ctx(AudioIssue::OpusHeader, |error| {
            frame!("opus.negotiated", header_id = id.0).with_reason(error.diagnostic())
        })?;
        return Ok(Layout {
            head,
            inferred: false,
        });
    }
    if header.codec != analyzer_inputs::codecs::OPUS {
        return Err(AudioIssue::InvalidHeader(header.id.0));
    }
    let context = || {
        frame!(
            "opus.header",
            header_id = header.id.0,
            offset = header.payload_range.start,
            bytes = header.payload_range.len()
        )
    };
    let bytes = session
        .source
        .slice_bytes(header.payload_range.clone())
        .ctx(AudioIssue::Data, |error| {
            context().with_reason(error.diagnostic())
        })?;
    let head = if header.sub_units.iter().any(|&id| {
        session
            .sub_unit(id)
            .is_some_and(|s| s.kind == analyzer_inputs::units::OPUS_SPECIFIC_BOX)
    }) {
        codec_opus::dops::OpusSpecificBox::decode_exact(bytes).map(OpusHead::from)
    } else {
        OpusHead::decode_exact(bytes)
    }
    .ctx(AudioIssue::OpusHeader, |error| {
        context().with_reason(error.diagnostic())
    })?;
    if header.is_corrupted {
        return Err(AudioIssue::InvalidHeader(header.id.0));
    }
    Ok(Layout {
        head,
        inferred: false,
    })
}

fn routed_outputs(decoder: &Decoder, stream: usize, component: Option<usize>) -> AudioChannels {
    let reason = if matches!(
        decoder.head().channel_mapping,
        OpusChannelMapping::Family3ProjectionAmbisonics { .. }
    ) {
        AudioSharing::Projection
    } else if component.is_none() && decoder.is_coupled(stream) {
        AudioSharing::CoupledStream
    } else {
        AudioSharing::ChannelMapping
    };
    AudioChannels::routed(decoder.stream_outputs(stream, component), reason)
}

// Both consumers must start at exactly the same coded boundary. A
// listening cursor additionally warms the bounded real waveform history.
trait OpusRun: Sized {
    fn create(head: &OpusHead) -> Result<Self, OpusError>;
    fn codec(&self) -> &Decoder;
    fn prime(&mut self, bytes: Bytes, cancelled: &mut dyn FnMut() -> bool)
    -> Result<(), OpusError>;
}

impl OpusRun for Decoder {
    fn create(head: &OpusHead) -> Result<Self, OpusError> {
        Self::new(head)
    }
    fn codec(&self) -> &Decoder {
        self
    }
    fn prime(
        &mut self,
        bytes: Bytes,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(), OpusError> {
        self.decode_with(bytes, DecodeMode::History, cancelled)
            .map(drop)
    }
}

impl OpusRun for PlayoutDecoder {
    fn create(head: &OpusHead) -> Result<Self, OpusError> {
        Self::new(head)
    }
    fn codec(&self) -> &Decoder {
        self.decoder()
    }
    fn prime(
        &mut self,
        bytes: Bytes,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(), OpusError> {
        self.decode(bytes, cancelled).map(drop)
    }
}

fn open<D: OpusRun>(head: &OpusHead) -> Result<D, AudioIssue> {
    D::create(head).ctx(AudioIssue::OpusBackend, |error| {
        frame!(
            "opus.open",
            channels = head.output_channel_count.get(),
            mapping = head.channel_mapping.family()
        )
        .with_reason(error.diagnostic())
    })
}

fn packet(access: &Access<'_>) -> Result<Bytes, AudioIssue> {
    access
        .session
        .sample_bytes(access.frame, MAX_PACKET_BYTES)
        .map_err(Into::into)
}

fn start_stream<D: OpusRun>(
    access: &Access<'_>,
    layout: &Layout,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Stream<D>, AudioIssue> {
    let mut decoder = open::<D>(&layout.head)?;
    let mut depth = 0;
    let mut samples = 0;
    // Retain only the distance. A padded or fragmented packet may be large.
    for distance in 1..=PREROLL_SAMPLES.div_ceil(120) as usize {
        check(cancelled)?;
        let prior = match access.prior(distance) {
            Ok(Some(previous)) => previous,
            Ok(None) | Err(AudioIssue::History(_)) => break,
            Err(error) => return Err(error),
        };
        let bytes = packet(&prior).map_err(|e| e.preroll(prior.frame, "opus.preroll"))?;
        let Ok(n) = OpusAccessUnit::samples_48k(&bytes, layout.head.channel_mapping.stream_count())
        else {
            break;
        };
        if layout.inferred
            && OpusToc::from_byte(bytes[0]).channels() != layout.head.output_channel_count
        {
            break;
        }
        depth = distance;
        samples += n;
        if samples >= PREROLL_SAMPLES {
            break;
        }
    }
    for distance in (1..=depth).rev() {
        check(cancelled)?;
        let prior = access.prior(distance)?.ok_or(AudioIssue::InvalidUnit)?;
        let bytes = packet(&prior).map_err(|e| e.preroll(prior.frame, "opus.preroll"))?;
        match decoder.prime(bytes, cancelled) {
            Ok(_) => {}
            Err(OpusError::Cancelled) => return Err(AudioIssue::Cancelled),
            // A malformed predecessor ends this run. Framed DTX is handled
            // by the codec and resets only the affected elementary streams.
            Err(_) => decoder = open(&layout.head)?,
        }
    }
    Ok(Stream {
        at: access.position,
        decoder,
    })
}

// Bound the number of simultaneously materialized plot groups. All 48
// frames remain available for ordinary surround packets, and the wire
// inspector can page through every frame regardless of channel count.
const MAX_FRAME_DETAILS: usize = 512;

fn feed(
    decoder: &mut Decoder,
    access: &Access<'_>,
    bytes: Bytes,
    purpose: AudioPurpose,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedAudioChunk, AudioIssue> {
    let layout = speakers(decoder.head());
    let channels = layout.len();
    let context = |error: &codec_opus::decode::DecodeError| {
        frame!("opus.decode", channels, rate_hz = OPUS_SAMPLE_RATE_HZ)
            .with_reason(error.diagnostic())
    };
    let mode = match purpose {
        AudioPurpose::Pcm | AudioPurpose::Verify => DecodeMode::Pcm,
        AudioPurpose::Analysis => DecodeMode::Analysis {
            frames_per_stream: MAX_FRAME_DETAILS
                / usize::from(decoder.head().channel_mapping.stream_count().get()),
        },
    };
    let mut decoded = match decoder.decode_with(bytes, mode, cancelled) {
        Err(OpusError::Cancelled) => return Err(AudioIssue::Cancelled),
        other => other.ctx(AudioIssue::OpusBackend, context)?,
    };
    let gaps = decoded.gaps();
    if let [gap] = gaps.as_slice()
        && gap.start == 0
        && gap.end * channels == decoded.samples.len()
    {
        let first = decoded
            .missing
            .iter()
            .find(|g| g.affects_output && g.samples.start == 0)
            .ok_or(AudioIssue::InvalidUnit)?;
        return Err(codec_opus::decode::DecodeError::Frame {
            stream: first.stream,
            frame: first.index,
            source: Box::new(codec_opus::decode::DecodeError::NoAudio),
        })
        .ctx(AudioIssue::OpusBackend, context);
    }
    // The shared chunk contract marks a sample instant unavailable if a
    // routed component is missing. Preserve the clock with zero spacing.
    for gap in &gaps {
        decoded.samples[gap.start * channels..gap.end * channels].fill(0.);
    }
    let probe = (purpose == AudioPurpose::Analysis)
        .then(|| probe::build(access, decoder, &decoded, cancelled).map(Arc::new))
        .transpose()?;
    Ok(DecodedAudioChunk {
        gaps,
        sample_rate: OPUS_SAMPLE_RATE_HZ,
        layout,
        probe,
        samples: decoded.samples,
    })
}

fn run<D: OpusRun, T>(
    active: &mut Option<Stream<D>>,
    session: &AnalysisSession,
    frame_id: FrameId,
    cancelled: &mut dyn FnMut() -> bool,
    consume: impl FnOnce(&mut D, &Access<'_>, Bytes, &mut dyn FnMut() -> bool) -> Result<T, AudioIssue>,
) -> DecodeResult<T> {
    let previous = active.take();
    if cancelled() {
        return Err(DecodeError::Cancelled);
    }
    let frame = session
        .frame(frame_id)
        .ok_or(DecodeError::FrameNotFound(frame_id.0))?;
    if !matches!(
        session.format,
        analyzer_inputs::formats::FLV
            | analyzer_inputs::formats::MP4
            | analyzer_inputs::formats::MATROSKA
            | analyzer_inputs::formats::OGG
    ) && session.origin != SessionOrigin::LiveTransport
    {
        return Err(
            AudioIssue::Unsupported("Opus requires a demuxed recording or live packet")
                .at(frame, "opus.input"),
        );
    }
    let access = Access::new(session, frame, OPUS_ID).map_err(|e| e.at(frame, "opus.sample"))?;
    let bytes = packet(&access).map_err(|e| e.at(frame, "opus.packet"))?;
    let layout = layout(session, frame, &bytes).map_err(|e| e.at(frame, "opus.config"))?;
    if frame.is_corrupted || frame.is_error_propagated || bytes.is_empty() {
        // Reproduce the indexer's typed structural diagnostic, without
        // treating successful framing as proof that a sample is intact.
        let issue =
            match OpusAccessUnit::samples_48k(&bytes, layout.head.channel_mapping.stream_count()) {
                Err(error) => AudioIssue::from(error),
                Ok(_) => AudioIssue::Damaged,
            };
        return Err(issue.at(frame, "opus.packet"));
    }
    let mut stream = match previous
        .filter(|s| s.decoder.codec().head() == &layout.head && access.follows(s.at))
    {
        Some(stream) => stream,
        None => start_stream(&access, &layout, cancelled).map_err(|e| e.at(frame, "opus.start"))?,
    };
    if cancelled() {
        return Err(DecodeError::Cancelled);
    }
    let output = consume(&mut stream.decoder, &access, bytes, cancelled)
        .map_err(|e| e.at(frame, "opus.decode"))?;
    if cancelled() {
        return Err(DecodeError::Cancelled);
    }
    stream.at = access.position;
    *active = Some(stream);
    Ok(output)
}

impl AudioDecoder for OpusDecoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        purpose: AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        run(
            &mut self.active,
            session,
            frame_id,
            cancelled,
            |decoder, access, bytes, stop| feed(decoder, access, bytes, purpose, stop),
        )
    }
}

impl AudioPlayout for OpusPlayout {
    fn play_packet(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<PlayoutChunk> {
        run(
            &mut self.active,
            session,
            frame_id,
            cancelled,
            |player, _, bytes, stop| {
                let layout = speakers(player.decoder().head());
                let packet = match player.decode(bytes, stop) {
                    Err(OpusError::Cancelled) => return Err(AudioIssue::Cancelled),
                    other => other.ctx(AudioIssue::OpusBackend, |error| {
                        frame!(
                            "opus.playout",
                            channels = layout.len(),
                            rate_hz = OPUS_SAMPLE_RATE_HZ
                        )
                        .with_reason(error.diagnostic())
                    })?,
                };
                let head = player.decoder().head();
                let routes = self.routes.get_or_insert_with(|| Routes::for_head(head));
                if &routes.head != head {
                    *routes = Routes::for_head(head);
                }
                let mut gaps: Vec<PlayoutGap> = Vec::with_capacity(packet.gaps.len());
                for gap in packet.gaps {
                    check(stop)?;
                    let source = match gap.source {
                        OpusGap::EmptyFrame { toc_offset, index } => GapSource::EmptyFrame {
                            header: toc_offset,
                            index,
                        },
                        OpusGap::ShortFrame {
                            toc_offset,
                            index,
                            byte_offset,
                        } => GapSource::ShortFrame {
                            header: toc_offset,
                            index,
                            byte: byte_offset,
                        },
                        OpusGap::LostPacket => GapSource::LostPacket,
                    };
                    let outputs = routes.outputs[gap.stream]
                        .get_or_insert_with(|| routed_outputs(player.decoder(), gap.stream, None))
                        .clone();
                    gaps.push(PlayoutGap {
                        source,
                        outputs,
                        stream: gap.stream,
                        synthesized: gap.concealment().map(|prefix| prefix.samples.clone()),
                        samples: gap.samples,
                    });
                }
                Ok(PlayoutChunk {
                    layout,
                    sample_rate: OPUS_SAMPLE_RATE_HZ,
                    samples: packet.samples,
                    gaps,
                })
            },
        )
    }
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect(
        session,
        unit,
        OPUS_ID,
        audio::MAX_PACKET_BYTES,
        focus.clone(),
        cancelled,
        |access, bytes, stop| {
            if unit.kind != units::OPUS_PACKET {
                return Err(AudioIssue::InvalidUnit);
            }
            let layout = layout(session, access.frame, &bytes)?;
            let stream = start_stream::<Decoder>(access, &layout, stop)?;
            check(stop)?;
            let options = InspectOptions::new()
                .with_arithmetic_page(focus.unwrap_or(InspectFocus::Byte(0)), 2048);
            let report = stream.decoder.inspect_syntax(bytes, options, stop);
            if matches!(report.parsed, Err(OpusError::Cancelled)) {
                return Err(AudioIssue::Cancelled);
            }
            Ok((
                report.tree,
                report
                    .parsed
                    .err()
                    .map(|error| analyzer_core::InspectMessage::Invalid(error.to_string())),
            ))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // FFmpeg libopus, 96 kb/s CBR, 20 ms. 140 ms of 500 Hz (L, 0.5) and
    // 1500 Hz (R, 0.25) at 48 kHz. OpusHead and the eight unmodified audio
    // packets are stored as Enhanced FLV SequenceStart and CodedFrames tags.
    const FLV: &[u8] = include_bytes!("test_opus.flv");

    fn session(data: impl Into<Bytes>) -> AnalysisSession {
        analyzer_inputs::Inputs::from_bytes("stereo.flv", data.into(), None).unwrap()
    }

    fn enhanced(head: &OpusHead, packet: &[u8]) -> AnalysisSession {
        use wire_codec::WireEncode;
        let header = head.encode_to_bytes().unwrap();
        let mut file = b"FLV\x01\x04\0\0\0\x09\0\0\0\0".to_vec();
        for (code, data) in [(0x90, header.as_ref()), (0x91, packet)] {
            let size = (5 + data.len()) as u32;
            file.push(8);
            file.extend_from_slice(&size.to_be_bytes()[1..]);
            file.extend_from_slice(&[0; 7]);
            file.push(code);
            file.extend_from_slice(b"Opus");
            file.extend_from_slice(data);
            file.extend_from_slice(&(size + 11).to_be_bytes());
        }
        session(file)
    }

    #[test]
    fn one_hybrid_packet_links_silk_subframes_and_high_band_pvq_to_the_same_source() {
        use wire_codec::{BitHit, SyntaxValue};
        // 10 ms VoIP at 24 kbit/s from independently generated 440 Hz and
        // 11 kHz tones. libopus reports the final range 0x08907800.
        const HYBRID: &[u8] = &[
            112, 129, 167, 194, 83, 21, 95, 51, 17, 247, 220, 58, 114, 38, 32, 68, 217, 97, 130,
            25, 90, 212, 80, 83, 252, 244, 121, 130, 145, 28, 203, 152, 211, 211, 103, 252, 200,
            250, 21,
        ];

        let session = enhanced(&OpusHead::mono_48k(0), HYBRID);
        let frame = &session.frames[1];
        let id = frame.id;
        assert_eq!(session.audio_duration_us(id), Some(10_000));
        let view = audio::expanded_unit(&session, id);
        let tail = view
            .tree
            .find_by_path("raw_bits.spectral_shape[18].pvq_codeword")
            .unwrap();
        assert_eq!(tail.value, SyntaxValue::UInt(46078));
        assert_eq!(
            view.tree.node_at_bit(tail.span.start),
            BitHit::Node(tail.id)
        );
        assert!(view.tree.find_by_path("silk_channel_header[0]").is_some());
        let mut decoder = OpusDecoder::default();
        let chunk = decoder.decode_audio(&session, id).unwrap();
        assert_eq!(chunk.samples.len(), 480);
        let probe = chunk.probe.unwrap();
        assert!(probe.fields.contains(&("Final range", "0x08907800".into())));
        let intervals = probe
            .regions
            .iter()
            .filter(|r| r.label.contains("Subframe"))
            .map(|r| r.samples.clone())
            .collect::<Vec<_>>();
        assert_eq!(intervals, [0..240, 240..480]);
        let subframe = probe
            .regions
            .iter()
            .find(|r| r.label.ends_with("Subframe 1"))
            .unwrap();
        assert_eq!(
            subframe
                .series
                .iter()
                .find(|s| s.label == "Excitation")
                .unwrap()
                .values
                .len(),
            80
        );
        let celt = probe
            .regions
            .iter()
            .find(|r| r.label.starts_with("CELT"))
            .unwrap();
        assert_eq!(celt.samples, 0..480);
        let band = celt
            .series
            .iter()
            .find(|s| s.label == "Lower edge")
            .unwrap();
        assert_eq!(band.first_index, 17);
        assert_eq!(band.values[0], 8000.);
        assert!(
            celt.series
                .iter()
                .any(|s| s.label == "Signed pulse vector" && !s.values.is_empty())
        );
        assert_eq!(subframe.sources, celt.sources);
        let bits = &celt.sources[0].bits;
        assert_eq!(bits.start, (frame.payload_range.start as u64 + 1) * 8);
        assert_eq!(bits.end, frame.payload_range.end as u64 * 8);
        let pcm = decoder
            .decode_request(&session, id, AudioPurpose::Pcm, &mut || false)
            .unwrap();
        assert!(pcm.probe.is_none());
        assert_eq!(pcm.samples, chunk.samples);
        assert!(matches!(
            decoder.decode_request(&session, id, AudioPurpose::Analysis, &mut || true),
            Err(DecodeError::Cancelled)
        ));
        assert!(decoder.active.is_none());
    }

    #[test]
    fn enhanced_surround_keeps_the_declared_streams_and_makes_each_toc_reachable() {
        let head = OpusHead::with_channels_and_sample_rate(6, 16_000, 0).unwrap();
        let bytes = [
            0xe4, 2, 0xff, 0xfe, 0xe4, 2, 0xff, 0xfe, 0xe0, 2, 0xff, 0xfe, 0xe0, 0xff, 0xfe,
        ];
        let session = enhanced(&head, &bytes);
        let frame = &session.frames[1];
        assert!(!frame.is_corrupted);
        assert_eq!(session.audio_duration_us(frame.id), Some(2500));
        assert_eq!(
            session.audio_properties(frame.id).unwrap().channels,
            Some(6)
        );
        let view = audio::expanded_unit(&session, frame.id);
        let sample = OpusDecoder::default()
            .decode_audio(&session, frame.id)
            .unwrap();
        assert_eq!(sample.samples.len(), 120 * 6);
        let probe = sample.probe.unwrap();
        assert_eq!(probe.sources.len(), 4);
        let unit = session.sub_unit(frame.sub_units[0]).unwrap();
        for (i, offset) in [0, 4, 8, 12].into_iter().enumerate() {
            let first = frame.payload_range.start + offset;
            let toc = view.tree.find_by_path(&format!("stream[{i}].toc")).unwrap();
            assert_eq!(toc.span.byte_range().start, first - unit.byte_range.start);
            assert_eq!(
                probe.sources[i].bits,
                (first * 8) as u64..((first + 1) * 8) as u64
            );
        }
    }

    #[test]
    fn an_unrouted_missing_stream_is_not_a_measurement_gap() {
        use codec_opus::head::ChannelMapEntry;
        let mut head = OpusHead::mono_48k(0);
        head.channel_mapping = OpusChannelMapping::Family255Discrete {
            stream_count: std::num::NonZeroU8::new(2).unwrap(),
            coupled_count: 0,
            mapping: vec![ChannelMapEntry::DecodedChannel(1)],
        };
        let session = enhanced(&head, &[0xf8, 0, 0xf8, 0xff, 0xfe]);
        let mut decoder = OpusDecoder::default();
        let chunk = decoder.decode_audio(&session, FrameId(1)).unwrap();
        assert!(chunk.gaps.is_empty());
        let probe = chunk.probe.unwrap();
        let missing = probe
            .regions
            .iter()
            .find(|r| r.label.contains("No coded audio"))
            .unwrap();
        assert!(
            missing
                .fields
                .contains(&("Affects output", "false".to_owned()))
        );
        assert_eq!(
            missing.sources[0].bits.end - missing.sources[0].bits.start,
            8
        );
        let empty = enhanced(&head, &[0xf8, 0, 0xf8]);
        let error = decoder.decode_audio(&empty, FrameId(1)).unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<OpusError>(&error),
            Some(OpusError::Frame { stream: 1, .. })
        ));
    }

    #[test]
    fn enhanced_flv_levels_match_libopus_and_seeking_restores_history() {
        let source = session(FLV);
        let mut decoder = crate::playback().audio();
        assert!(decoder.decode_audio(&source, FrameId(0)).is_err());
        // Per-channel RMS and peak Hz from libopus and an independent direct DFT.
        // Encoder delay and trailing padding shorten the tones in the end packets.
        let reference = [
            (0.29040, 0.14609, 494.44, 1499.62),
            (0.36022, 0.17565, 499.04, 1500.16),
            (0.35354, 0.17623, 499.55, 1500.38),
            (0.35385, 0.17753, 499.55, 1500.40),
            (0.35505, 0.17841, 499.56, 1500.40),
            (0.35275, 0.17888, 499.56, 1500.40),
            (0.35371, 0.17908, 499.55, 1500.40),
            (0.20467, 0.10142, 479.19, 1528.96),
        ];
        assert_eq!(source.frames.len(), reference.len() + 1);
        let mut decoded = Vec::new();
        for (i, &(l, r, left_hz, right_hz)) in reference.iter().enumerate() {
            let chunk = decoder
                .decode_audio(&source, FrameId(i as u32 + 1))
                .unwrap();
            assert_eq!(
                (chunk.sample_rate, chunk.layout.len(), chunk.samples.len()),
                (48_000, 2, 1920)
            );
            let analysis = chunk.analysis();
            for (ch, rms, hz) in [(0, l, left_hz), (1, r, right_hz)] {
                let channel = &analysis.channels[ch];
                assert!(
                    (channel.rms - rms).abs() < 0.005,
                    "packet {i} ch{ch} RMS {}",
                    channel.rms
                );
                assert!(
                    (channel.spectrum.peak_hz.unwrap() - hz).abs() < 1.,
                    "packet {i} ch{ch} expected {hz} Hz got {:?}",
                    channel.spectrum.peak_hz
                );
            }
            decoded.push(chunk);
        }
        for i in [3, 1, 4, 0, 2, 6, 7] {
            let seek = decoder.decode_audio(&source, FrameId(i + 1)).unwrap();
            assert_eq!(seek, decoded[i as usize]);
        }
    }

    #[test]
    fn gain_is_applied_to_the_selected_packet_and_invalid_data_is_rejected() {
        let source = session(FLV);
        let mut decoder = crate::playback().audio();
        let plain = decoder
            .decode_audio(&source, FrameId(1))
            .unwrap()
            .analysis();
        let gain_at = source.frames[0].payload_range.start + 16;
        let mut data = FLV.to_vec();
        data[gain_at..gain_at + 2].copy_from_slice(&(-6_i16 * 256).to_le_bytes());
        let mut quieter = session(data);
        let quiet = decoder
            .decode_audio(&quieter, FrameId(1))
            .unwrap()
            .analysis();
        assert!((quiet.channels[0].rms / plain.channels[0].rms - 0.5012).abs() < 0.001);
        quieter.frames[2].is_corrupted = true;
        assert!(decoder.decode_audio(&quieter, FrameId(2)).is_err());
        quieter.frames[3].payload_range = 0..0;
        assert!(decoder.decode_audio(&quieter, FrameId(3)).is_err());
        quieter.frames[0].payload_range = 0..1;
        assert!(decoder.decode_audio(&quieter, FrameId(4)).is_err());
    }

    #[test]
    fn invalid_opus_packets_and_headers_retain_separate_context() {
        use codec_opus::errors::OpusCodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let original = session(FLV);
        let payload = original.frames[1].payload_range.clone();
        let header = original.frames[0].payload_range.clone();
        let mut decoder = OpusDecoder::default();
        let mut bytes = FLV.to_vec();
        // Code 1 needs an even number of bytes after the TOC.
        bytes[payload.start] = 0xf9;
        let source = session(bytes);
        assert!(source.frames[1].is_corrupted);
        let error = decoder.decode_audio(&source, FrameId(1)).unwrap_err();
        assert!(matches!(error, DecodeError::DecoderFailed(_)));
        assert!(matches!(
            find_source::<OpusCodecError>(&error),
            Some(OpusCodecError::OddCode1PayloadLength(n)) if *n == payload.len() - 1
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "opus.code1_length");
        assert!(report.to_string().contains("stage=opus.packet"));
        assert!(report.to_string().contains("frame_id=1"));

        // Family 1 requires a channel mapping table after this 19-byte head.
        let mut bytes = FLV.to_vec();
        bytes[header.end - 1] = 1;
        let source = session(bytes);
        assert!(source.frames[0].is_corrupted);
        let error = decoder.decode_audio(&source, FrameId(1)).unwrap_err();
        assert!(find_source::<OpusCodecError>(&error).is_some());
        assert!(find_source::<wire_codec::WireCodecError>(&error).is_some());
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "wire.unexpected_eof");
        assert!(report.to_string().contains("stage=opus.config"));
        assert!(report.to_string().contains("header_id=0"));
        assert!(report.to_string().contains("frame_id=1"));

        let mut bytes = FLV.to_vec();
        bytes[header.start..header.start + 8].copy_from_slice(b"PRIVATE!");
        let source = session(bytes);
        assert!(source.frames[0].is_corrupted);
        let error = decoder.decode_audio(&source, FrameId(1)).unwrap_err();
        assert!(matches!(
            find_source::<OpusCodecError>(&error),
            Some(OpusCodecError::InvalidMagicSignature { .. })
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "opus.magic");
        assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
        assert!(decoder.active.is_none());
    }

    #[test]
    fn valid_opus_syntax_cannot_clear_independent_damage() {
        use yams_diagnostics::DiagnosticReport;

        let mut decoder = OpusDecoder::default();
        for (index, expected) in [(0, "audio.invalid_header"), (1, "audio.damaged")] {
            let mut source = session(FLV);
            source.frames[index].is_corrupted = true;
            let error = decoder.decode_audio(&source, FrameId(1)).unwrap_err();
            assert_eq!(DiagnosticReport::capture(&error).code(), expected);
            assert!(decoder.active.is_none());
        }
    }

    #[test]
    fn native_opus_failure_keeps_the_code_and_attempted_pcm_layout() {
        use yams_diagnostics::{DiagnosticReport, find_source};

        let source = session(FLV);
        let mut decoder = Decoder::new(&OpusHead::stereo_48k(0)).unwrap();
        // A valid TOC with no coded frame conveys duration, not measured PCM.
        let error = feed(
            &mut decoder,
            &Access::new(&source, &source.frames[1], OPUS_ID).unwrap(),
            Bytes::from_static(&[0xfc]),
            AudioPurpose::Pcm,
            &mut || false,
        )
        .unwrap_err()
        .at(&source.frames[1], "opus.decode");
        assert!(
            matches!(find_source::<codec_opus::decode::DecodeError>(&error),
            Some(codec_opus::decode::DecodeError::Frame {stream:0,frame:0,source}) if matches!(**source,codec_opus::decode::DecodeError::NoAudio))
        );
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "opus.no_audio");
        assert!(report.to_string().contains("rate_hz=48000"));
        assert!(report.to_string().contains("channels=2"));
        assert!(report.to_string().contains("frame_id=1"));
    }

    #[test]
    fn live_without_head_uses_packet_duration_and_does_not_guess_pcap() {
        let source = session(FLV);
        let mut data = FLV.to_vec();
        let start = source.frames[1].payload_range.start;
        data[start..start + 3].copy_from_slice(&[0xf8, 0xff, 0xfe]); // mono 20ms digital silence
        let mut live = session(data);
        live.frames[1].payload_range = start..start + 3;
        live.format = analyzer_inputs::formats::PCAP;
        let mut decoder = crate::playback().audio();
        assert!(decoder.decode_audio(&live, FrameId(1)).is_err());
        live.origin = SessionOrigin::LiveTransport;
        live.frames[0].payload_range = 0..0;
        let mono = decoder.decode_audio(&live, FrameId(1)).unwrap();
        assert_eq!(mono.layout.len(), 1);
        assert_eq!(mono.samples.len(), 960);
        assert!(mono.analysis().channels[0].spectrum.peak_hz.is_none());
    }
}
