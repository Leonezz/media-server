//! Decode individual, demuxed Opus packets. The inspector shows the entire
//! packet, including any startup samples a player would trim using pre-skip.
use ::opus::{Channels, Decoder};
use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, SessionOrigin, SourceId, TrackId,
};
use codec_opus::{
    OPUS_SAMPLE_RATE_HZ,
    head::{OpusHead, Q7_8Db},
    packet::{MAX_CODED_FRAME_LEN, OpusPacket, OpusPacketSummary},
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{AudioDecoder, DecodeError, DecodeResult, DecodedAudioChunk, errors::AudioIssue};

// A sustained CELT tone can still be several dB low after an 80 ms seek.
// Warm up for 200 ms, at most 80 packets at the minimum 2.5 ms duration.
const PREROLL_SAMPLES: usize = OPUS_SAMPLE_RATE_HZ as usize / 5;

#[derive(Default)]
pub struct OpusDecoder {
    active: Option<Stream>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    header: Option<FrameId>,
    channels: usize,
    gain: Q7_8Db,
}

struct Stream {
    source: SourceId,
    track: TrackId,
    layout: Layout,
    next_index: usize,
    decoder: Decoder,
}

struct Packet {
    bytes: Bytes,
    channels: usize,
    samples: usize,
}

fn packet(session: &AnalysisSession, frame: &MediaFrame) -> Result<Packet, AudioIssue> {
    if frame.kind != FrameKind::Audio || frame.codec != analyzer_inputs::codecs::OPUS {
        return Err(AudioIssue::Unsupported("Expected an Opus audio frame"));
    }
    let bytes = session.source.slice_bytes(frame.payload_range.clone())?;
    if frame.is_corrupted || bytes.is_empty() {
        // Recover the indexer's structural error without decoding damaged audio.
        OpusPacketSummary::inspect(&bytes)?;
        return Err(AudioIssue::Damaged);
    }
    let parsed = OpusPacket::decode_exact(bytes.clone())?;
    if let Some(oversized) = parsed.frames.iter().find(|f| f.len() > MAX_CODED_FRAME_LEN) {
        return Err(AudioIssue::FrameLimit(oversized.len()));
    }
    Ok(Packet {
        bytes,
        channels: usize::from(parsed.channel_mode.channels().get()),
        samples: parsed.total_samples_48k() as usize,
    })
}

fn layout(
    session: &AnalysisSession,
    frame: &MediaFrame,
    packet: &Packet,
) -> Result<Layout, AudioIssue> {
    // Live transport callbacks supply already demuxed packets. A recording's
    // dynamic RTP payload type alone is not sufficient proof of Opus framing.
    let inferred = Layout {
        header: None,
        channels: packet.channels,
        gain: Q7_8Db::UNITY,
    };
    if session.origin == SessionOrigin::LiveTransport
        && session.format != analyzer_inputs::formats::MP4
    {
        return Ok(inferred);
    }
    let configs = session.track_configs(frame.track_id);
    let Some(index) = configs.partition_point(|id| *id < frame.id).checked_sub(1) else {
        // A capture may start after the sequence header.
        return Ok(inferred);
    };
    let header = session
        .frame(configs[index])
        .ok_or(AudioIssue::MissingHeader)?;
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
    let head = if session.format == analyzer_inputs::formats::MP4 {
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
    if !analyzer_inputs::model::supports_opus_preview(head.channel_mapping.family()) {
        return Err(AudioIssue::Unsupported(
            "Only mono and stereo Opus streams are supported",
        ));
    }
    Ok(Layout {
        header: Some(header.id),
        channels: head.output_channel_count.get().into(),
        gain: head.output_gain,
    })
}

fn feed(decoder: &mut Decoder, packet: &Packet, channels: usize) -> Result<Vec<f32>, AudioIssue> {
    let mut pcm = vec![0.; packet.samples * channels];
    let samples = decoder.decode_float(&packet.bytes, &mut pcm, false).ctx(
        AudioIssue::OpusBackend,
        |error| {
            frame!(
                "opus.decode",
                samples = packet.samples,
                channels,
                rate_hz = OPUS_SAMPLE_RATE_HZ
            )
            .with_reason(AudioIssue::opus_reason(error))
        },
    )?;
    if samples != packet.samples {
        return Err(AudioIssue::Duration {
            expected: packet.samples,
            actual: samples,
        });
    }
    Ok(pcm)
}

fn start_stream(
    session: &AnalysisSession,
    track: TrackId,
    index: usize,
    layout: Layout,
) -> Result<Stream, AudioIssue> {
    let channels = match layout.channels {
        1 => Channels::Mono,
        2 => Channels::Stereo,
        _ => return Err(AudioIssue::Unsupported("Invalid Opus channel count")),
    };
    let mut decoder =
        Decoder::new(OPUS_SAMPLE_RATE_HZ, channels).ctx(AudioIssue::OpusBackend, |error| {
            frame!(
                "opus.open",
                channels = layout.channels,
                rate_hz = OPUS_SAMPLE_RATE_HZ
            )
            .with_reason(AudioIssue::opus_reason(error))
        })?;
    decoder
        .set_gain(i32::from(layout.gain.raw()))
        .ctx(AudioIssue::OpusBackend, |error| {
            frame!("opus.gain", gain_q8 = layout.gain.raw())
                .with_reason(AudioIssue::opus_reason(error))
        })?;
    let mut history = Vec::new();
    let mut samples = 0;
    for &id in session.track_frames(track).range(..index).rev() {
        // A config, a codec switch or a damaged packet breaks prediction.
        let Some(previous) = session.frame(id).and_then(|f| packet(session, f).ok()) else {
            break;
        };
        if layout.header.is_none() && previous.channels != layout.channels {
            break;
        }
        samples += previous.samples;
        history.push((id, previous));
        if samples >= PREROLL_SAMPLES {
            break;
        }
    }
    for (id, previous) in history.iter().rev() {
        if feed(&mut decoder, previous, layout.channels).is_err() {
            decoder
                .reset_state()
                .ctx(AudioIssue::OpusBackend, |error| {
                    frame!("opus.reset", previous_id = id.0)
                        .with_reason(AudioIssue::opus_reason(error))
                })?;
        }
    }
    Ok(Stream {
        source: session.source_id,
        track,
        layout,
        next_index: index,
        decoder,
    })
}

impl AudioDecoder for OpusDecoder {
    fn decode_audio(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
    ) -> DecodeResult<DecodedAudioChunk> {
        let frame = session
            .frame(frame_id)
            .ok_or(DecodeError::FrameNotFound(frame_id.0))?;
        if !matches!(
            session.format,
            analyzer_inputs::formats::FLV | analyzer_inputs::formats::MP4
        ) && session.origin != SessionOrigin::LiveTransport
        {
            return Err(AudioIssue::Unsupported(
                "Opus requires MP4, Enhanced FLV or a demuxed live packet",
            )
            .at(frame, "opus.input"));
        }
        let target = packet(session, frame).map_err(|issue| issue.at(frame, "opus.packet"))?;
        let layout =
            layout(session, frame, &target).map_err(|issue| issue.at(frame, "opus.config"))?;
        let track = frame.track_id;
        let index = session
            .track_frames(track)
            .partition_point(|id| *id < frame_id);
        let mut stream = match self.active.take().filter(|s| {
            s.source == session.source_id
                && s.track == track
                && s.next_index == index
                && s.layout == layout
        }) {
            Some(stream) => stream,
            None => start_stream(session, track, index, layout)
                .map_err(|issue| issue.at(frame, "opus.start"))?,
        };
        let samples = feed(&mut stream.decoder, &target, layout.channels)
            .map_err(|issue| issue.at(frame, "opus.decode"))?;
        stream.next_index += 1;
        self.active = Some(stream);
        Ok(DecodedAudioChunk {
            sample_rate: OPUS_SAMPLE_RATE_HZ,
            channels: layout.channels as u16,
            samples,
        })
    }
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
                (chunk.sample_rate, chunk.channels, chunk.samples.len()),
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
        let mut decoder = Decoder::new(OPUS_SAMPLE_RATE_HZ, Channels::Stereo).unwrap();
        let mut packet = packet(&source, &source.frames[1]).unwrap();
        // Deliberately under-size the output buffer for this 20 ms packet.
        packet.samples = 120;
        let error = feed(&mut decoder, &packet, 2)
            .unwrap_err()
            .at(&source.frames[1], "opus.decode");
        let backend = find_source::<::opus::Error>(&error).unwrap();
        assert_eq!(backend.code(), ::opus::ErrorCode::BufferTooSmall);
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "opus.decoder");
        assert!(report.to_string().contains("samples=120"));
        assert!(report.to_string().contains("rate_hz=48000"));
        assert!(report.to_string().contains("channels=2"));
        assert!(
            report
                .to_string()
                .contains(&format!("status={}", backend.code() as i32))
        );
        assert!(!format!("{error} {error:?} {report}").contains(backend.function()));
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
        assert_eq!(mono.channels, 1);
        assert_eq!(mono.samples.len(), 960);
        assert!(mono.analysis().channels[0].spectrum.peak_hz.is_none());
    }
}
