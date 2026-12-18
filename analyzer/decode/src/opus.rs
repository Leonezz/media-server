//! Decode individual, demuxed Opus packets. The inspector shows the entire
//! packet, including any startup samples a player would trim using pre-skip.
use ::opus::{Channels, Decoder};
use analyzer_core::{
    AnalysisSession, CodecKind, FrameId, FrameKind, InputFormat, MediaFrame, SessionOrigin,
    SourceId, TrackId,
};
use codec_opus::{
    OPUS_SAMPLE_RATE_HZ,
    head::{OpusChannelMapping, OpusHead, Q7_8Db},
    packet::{MAX_CODED_FRAME_LEN, OpusPacket},
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use crate::{AudioDecoder, DecodeError, DecodeResult, DecodedAudioChunk};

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

fn failed(error: impl std::fmt::Display) -> DecodeError {
    DecodeError::DecoderFailed(format!("Opus: {error}"))
}

fn packet(session: &AnalysisSession, frame: &MediaFrame) -> DecodeResult<Packet> {
    if frame.kind != FrameKind::Audio || frame.codec != CodecKind::Opus {
        return Err(DecodeError::UnsupportedTrack(
            "Expected an Opus audio frame".into(),
        ));
    }
    if frame.is_corrupted || frame.payload_range.is_empty() {
        return Err(failed("damaged or missing packet"));
    }
    let bytes = session
        .source
        .slice_bytes(frame.payload_range.clone())
        .map_err(failed)?;
    let parsed = OpusPacket::decode_exact(bytes.clone()).map_err(failed)?;
    if parsed.frames.iter().any(|f| f.len() > MAX_CODED_FRAME_LEN) {
        return Err(failed("coded frame exceeds the Opus size limit"));
    }
    Ok(Packet {
        bytes,
        channels: usize::from(parsed.channel_mode.channels().get()),
        samples: parsed.total_samples_48k() as usize,
    })
}

fn layout(session: &AnalysisSession, frame: &MediaFrame, packet: &Packet) -> DecodeResult<Layout> {
    // Live transport callbacks supply already demuxed packets. A recording's
    // dynamic RTP payload type alone is not sufficient proof of Opus framing.
    let inferred = Layout {
        header: None,
        channels: packet.channels,
        gain: Q7_8Db::UNITY,
    };
    if session.origin == SessionOrigin::LiveTransport && session.format != InputFormat::Mp4 {
        return Ok(inferred);
    }
    let configs = session.track_configs(frame.track_id);
    let Some(index) = configs.partition_point(|id| *id < frame.id).checked_sub(1) else {
        // A capture may start after the sequence header.
        return Ok(inferred);
    };
    let header = session
        .frame(configs[index])
        .ok_or_else(|| failed("missing configuration"))?;
    if header.codec != CodecKind::Opus || header.is_corrupted {
        return Err(failed("invalid sequence header"));
    }
    let bytes = session
        .source
        .slice_bytes(header.payload_range.clone())
        .map_err(failed)?;
    let head = if session.format == InputFormat::Mp4 {
        OpusHead::from(codec_opus::dops::OpusSpecificBox::decode_exact(bytes).map_err(failed)?)
    } else {
        OpusHead::decode_exact(bytes).map_err(failed)?
    };
    if !matches!(head.channel_mapping, OpusChannelMapping::Family0) {
        return Err(DecodeError::UnsupportedTrack(
            "Only mono and stereo Opus streams are supported".into(),
        ));
    }
    Ok(Layout {
        header: Some(header.id),
        channels: head.output_channel_count.get().into(),
        gain: head.output_gain,
    })
}

fn feed(decoder: &mut Decoder, packet: &Packet, channels: usize) -> DecodeResult<Vec<f32>> {
    let mut pcm = vec![0.; packet.samples * channels];
    let samples = decoder
        .decode_float(&packet.bytes, &mut pcm, false)
        .map_err(failed)?;
    if samples != packet.samples {
        return Err(failed("decoded duration does not match the packet"));
    }
    Ok(pcm)
}

fn start_stream(
    session: &AnalysisSession,
    track: TrackId,
    index: usize,
    layout: Layout,
) -> DecodeResult<Stream> {
    let channels = match layout.channels {
        1 => Channels::Mono,
        2 => Channels::Stereo,
        _ => {
            return Err(DecodeError::UnsupportedTrack(
                "Invalid Opus channel count".into(),
            ));
        }
    };
    let mut decoder = Decoder::new(OPUS_SAMPLE_RATE_HZ, channels).map_err(failed)?;
    decoder
        .set_gain(i32::from(layout.gain.raw()))
        .map_err(failed)?;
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
        history.push(previous);
        if samples >= PREROLL_SAMPLES {
            break;
        }
    }
    for previous in history.iter().rev() {
        if feed(&mut decoder, previous, layout.channels).is_err() {
            decoder.reset_state().map_err(failed)?;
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
        if !matches!(session.format, InputFormat::Flv | InputFormat::Mp4)
            && session.origin != SessionOrigin::LiveTransport
        {
            return Err(DecodeError::UnsupportedTrack(
                "Opus requires MP4, Enhanced FLV or a demuxed live packet".into(),
            ));
        }
        let target = packet(session, frame)?;
        let layout = layout(session, frame, &target)?;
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
            None => start_stream(session, track, index, layout)?,
        };
        let samples = feed(&mut stream.decoder, &target, layout.channels)?;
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
    use crate::SessionAudioDecoder;

    // FFmpeg libopus, 96 kb/s CBR, 20 ms. 140 ms of 500 Hz (L, 0.5) and
    // 1500 Hz (R, 0.25) at 48 kHz. OpusHead and the eight unmodified audio
    // packets are stored as Enhanced FLV SequenceStart and CodedFrames tags.
    const FLV: &[u8] = include_bytes!("test_opus.flv");

    fn session(data: impl Into<Bytes>) -> AnalysisSession {
        AnalysisSession::from_bytes("stereo.flv", data.into(), None).unwrap()
    }

    #[test]
    fn enhanced_flv_levels_match_libopus_and_seeking_restores_history() {
        let source = session(FLV);
        let mut decoder = SessionAudioDecoder::default();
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
        let mut decoder = SessionAudioDecoder::default();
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
    fn live_without_head_uses_packet_duration_and_does_not_guess_pcap() {
        let source = session(FLV);
        let mut data = FLV.to_vec();
        let start = source.frames[1].payload_range.start;
        data[start..start + 3].copy_from_slice(&[0xf8, 0xff, 0xfe]); // mono 20ms digital silence
        let mut live = session(data);
        live.frames[1].payload_range = start..start + 3;
        live.format = InputFormat::Pcap;
        let mut decoder = SessionAudioDecoder::default();
        assert!(decoder.decode_audio(&live, FrameId(1)).is_err());
        live.origin = SessionOrigin::LiveTransport;
        live.frames[0].payload_range = 0..0;
        let mono = decoder.decode_audio(&live, FrameId(1)).unwrap();
        assert_eq!(mono.channels, 1);
        assert_eq!(mono.samples.len(), 960);
        assert!(mono.analysis().channels[0].spectrum.peak_hz.is_none());
    }
}
