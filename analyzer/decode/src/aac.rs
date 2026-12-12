//! Selected-frame AAC-LC decoding for FLV (including reconstructed HTTP-FLV) and ADTS.
use analyzer_core::{
    AnalysisSession, CodecKind, FrameId, FrameKind, InputFormat, MediaFrame, SourceId, TrackId,
};
use symphonia_codec_aac::AacDecoder as Decoder;
use symphonia_core::{
    codecs::audio::{AudioCodecParameters, AudioDecoder as _, well_known::CODEC_ID_AAC},
    packet::PacketRef,
    units::{Duration, Timestamp},
};
use tokio_util::bytes::Bytes;

use crate::{AudioDecoder, DecodeError, DecodeResult, DecodedAudioChunk};

/// A contiguous run keeps the decoder's overlap buffer. A seek replays a bounded
/// prefix on the same track so the selected frame has its preceding window.
#[derive(Default)]
pub struct AacDecoder {
    active: Option<Box<Stream>>,
}

struct Stream {
    source: SourceId,
    track: TrackId,
    next_index: usize,
    config: Bytes,
    decoder: Decoder,
}

fn failed(error: impl std::fmt::Display) -> DecodeError {
    DecodeError::DecoderFailed(error.to_string())
}

fn config(session: &AnalysisSession, frame: &MediaFrame) -> DecodeResult<Bytes> {
    if frame.kind != FrameKind::Audio || frame.codec != CodecKind::Aac {
        return Err(DecodeError::UnsupportedTrack(format!(
            "Expected an AAC audio frame, got {} {}",
            frame.codec.short_name(),
            frame.kind.short_badge()
        )));
    }
    if frame.is_corrupted || frame.payload_range.is_empty() {
        return Err(failed("Damaged or empty AAC access unit"));
    }
    match session.format {
        InputFormat::Flv => {
            // A track's latest decoder_config may belong to a later part of the recording.
            let configs = session.track_configs(frame.track_id);
            let header = configs
                .partition_point(|id| *id < frame.id)
                .checked_sub(1)
                .and_then(|i| session.frame(configs[i]))
                .ok_or_else(|| failed("Missing AAC sequence header before this frame"))?;
            if header.codec != CodecKind::Aac
                || header.is_corrupted
                || header.payload_range.len() < 2
            {
                return Err(failed("Invalid AAC sequence header"));
            }
            session
                .source
                .slice_bytes(header.payload_range.clone())
                .map_err(failed)
        }
        InputFormat::AacAdts => {
            // Use this frame's header, including changes in configuration. The
            // index already excludes the optional CRC from the raw payload.
            let head = session
                .source
                .slice_bytes(frame.byte_range.start..frame.payload_range.start)
                .map_err(failed)?;
            if head.len() < 7 || head[0] != 0xff || head[1] & 0xf6 != 0xf0 {
                return Err(failed("Invalid ADTS header"));
            }
            if head[6] & 3 != 0 {
                return Err(DecodeError::UnsupportedTrack(
                    "ADTS with multiple raw data blocks".into(),
                ));
            }
            let object_type = (head[2] >> 6) + 1;
            let rate_index = (head[2] >> 2) & 0x0f;
            let channels = ((head[2] & 1) << 2) | (head[3] >> 6);
            if rate_index >= 13 {
                return Err(failed("Invalid ADTS sampling frequency"));
            }
            // Two-byte AudioSpecificConfig with default GA flags.
            Ok(Bytes::copy_from_slice(&[
                (object_type << 3) | (rate_index >> 1),
                (rate_index << 7) | (channels << 3),
            ]))
        }
        _ => Err(DecodeError::UnsupportedTrack(
            "AAC requires FLV or ADTS framing".into(),
        )),
    }
}

fn open_decoder(config: &[u8]) -> DecodeResult<Decoder> {
    if config[0] >> 3 != 2 {
        return Err(DecodeError::UnsupportedTrack(
            "Only AAC-LC is supported".into(),
        ));
    }
    let mut params = AudioCodecParameters::new();
    params
        .for_codec(CODEC_ID_AAC)
        .with_extra_data(config.into());
    Decoder::try_new(&params, &Default::default())
        .map_err(|e| failed(format!("Cannot open AAC-LC (mono/stereo): {e}")))
}

fn feed(decoder: &mut Decoder, session: &AnalysisSession, frame: &MediaFrame) -> DecodeResult<()> {
    let payload = session
        .source
        .slice_bytes(frame.payload_range.clone())
        .map_err(failed)?;
    if payload.len() < 2 || payload[0] >> 5 == 7 {
        return Err(failed("Missing AAC channel data"));
    }
    let packet = PacketRef::new(
        frame.track_id.0,
        Timestamp::new(frame.pts_ms),
        Duration::new(frame.duration_ms.unwrap_or(0).max(0) as u64),
        &payload,
    );
    decoder.decode_ref(&packet).map_err(failed)?;
    Ok(())
}

impl AudioDecoder for AacDecoder {
    fn decode_audio(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
    ) -> DecodeResult<DecodedAudioChunk> {
        let frame = session
            .frame(frame_id)
            .ok_or(DecodeError::FrameNotFound(frame_id.0))?;
        let asc = config(session, frame)?;
        let ids = session.track_frames(frame.track_id);
        let index = ids.partition_point(|id| *id < frame_id);

        let mut stream = match self.active.take().filter(|s| {
            s.source == session.source_id
                && s.track == frame.track_id
                && s.next_index == index
                && s.config == asc
        }) {
            Some(stream) => stream,
            None => {
                let mut decoder = open_decoder(&asc)?;
                // Replay at most two adjacent AAC blocks. Never cross a sequence
                // header, a corrupt frame or a change of sample rate/layout.
                for &id in ids.range(index.saturating_sub(2)..index) {
                    let Some(previous) = session.frame(id) else {
                        continue;
                    };
                    if !config(session, previous).is_ok_and(|c| c == asc)
                        || feed(&mut decoder, session, previous).is_err()
                    {
                        decoder = open_decoder(&asc)?;
                    }
                }
                Box::new(Stream {
                    source: session.source_id,
                    track: frame.track_id,
                    next_index: index,
                    config: asc,
                    decoder,
                })
            }
        };
        // A failed decode must never publish the previous output or reuse a
        // partially updated decoder on the next selection.
        feed(&mut stream.decoder, session, frame)?;
        let buf = stream.decoder.last_decoded();
        let sample_rate = buf.spec().rate();
        let channels = buf.spec().channels().count();
        let mut samples = vec![0.0_f32; buf.frames() * channels];
        buf.copy_to_slice_interleaved(&mut samples);
        if samples.is_empty() || !samples.iter().all(|s| s.is_finite()) {
            return Err(failed("Invalid PCM returned by AAC decoder"));
        }
        stream.next_index = index + 1;
        self.active = Some(stream);
        Ok(DecodedAudioChunk {
            sample_rate,
            channels: channels as u16,
            samples,
        })
    }
}

#[cfg(test)]
mod tests {
    use analyzer_core::demo::{DEMO_AAC_ADTS, build_demo_flv_bytes};

    use super::*;

    fn adts() -> AnalysisSession {
        AnalysisSession::from_bytes("tone.aac", Bytes::from_static(DEMO_AAC_ADTS), None).unwrap()
    }

    fn decode(session: &AnalysisSession, frame: FrameId) -> DecodedAudioChunk {
        AacDecoder::default().decode_audio(session, frame).unwrap()
    }

    #[test]
    fn real_stereo_aac_matches_across_adts_flv_and_seeks() {
        let adts = adts();
        let flv = AnalysisSession::from_bytes("tones.flv", build_demo_flv_bytes(), None).unwrap();
        let mut continuous = AacDecoder::default();
        let mut selected = AacDecoder::default();
        let mut count = 0;
        for frame in flv.frames.iter().filter(|f| f.kind == FrameKind::Audio) {
            let expected = continuous.decode_audio(&adts, FrameId(count)).unwrap();
            let actual = selected.decode_audio(&flv, frame.id).unwrap();
            assert_eq!(actual, expected);
            let analysis = actual.analysis();
            assert_eq!(analysis.sample_rate, 48_000);
            assert_eq!(analysis.samples_per_channel, 1024);
            assert_eq!(analysis.channels.len(), 2);
            // Independently measured with FFmpeg. The first window has no prior overlap.
            let left = &analysis.channels[0];
            let right = &analysis.channels[1];
            assert!(left.peak > 0.55 && right.peak > 0.2);
            if count > 0 {
                assert!((left.rms - 0.459).abs() < 0.02, "left {}", left.rms);
                assert!((right.rms - 0.198).abs() < 0.02, "right {}", right.rms);
                assert!((left.peak - 0.65).abs() < 0.05);
                assert!((right.peak - 0.28).abs() < 0.05);
            }
            let seek = decode(&flv, frame.id);
            assert!(
                seek.samples
                    .iter()
                    .zip(&actual.samples)
                    .all(|(a, b)| (a - b).abs() < 1e-5)
            );
            count += 1;
        }
        assert!(count > 3);
        // Backwards and cross-source requests must not reuse a future overlap window.
        for index in [4, 2, 0, 6] {
            let id = FrameId(index);
            assert_eq!(selected.decode_audio(&adts, id).unwrap(), decode(&adts, id));
        }
    }

    #[test]
    fn mono_silence_and_crc_header_produce_only_one_channel() {
        // A silent FFmpeg AAC-LC access unit, 44.1 kHz mono.
        for head in [
            &[0xff, 0xf1, 0x50, 0x40, 0x01, 0x7f, 0xfc][..],
            &[0xff, 0xf0, 0x50, 0x40, 0x01, 0xbf, 0xfc, 0, 0][..],
        ] {
            let bytes = [head, &[1, 0x18, 0x20, 7]].concat();
            let session = AnalysisSession::from_bytes("silent.aac", bytes.into(), None).unwrap();
            let audio = decode(&session, FrameId(0));
            assert_eq!((audio.sample_rate, audio.channels), (44_100, 1));
            assert_eq!(audio.samples, vec![0.; 1024]);
            let analysis = audio.analysis();
            assert_eq!(analysis.channels[0].peak, 0.0);
            assert_eq!(analysis.channels[0].rms, 0.0);
        }
    }

    #[test]
    fn invalid_or_unsupported_frames_never_return_cached_samples() {
        let mut decoder = AacDecoder::default();
        let good = adts();
        let audio = decoder.decode_audio(&good, FrameId(0)).unwrap();
        for mode in 0..4 {
            let mut bytes = DEMO_AAC_ADTS.to_vec();
            match mode {
                0 => bytes.truncate(12), // truncated packet
                1 => bytes[2] &= 0x3f,   // AAC Main
                2 => bytes[6] |= 1,      // multiple raw data blocks
                _ => bytes[7] = 0xe0,    // raw_data_block with no channels
            }
            let damaged = AnalysisSession::from_bytes("bad.aac", bytes.into(), None).unwrap();
            assert!(decoder.decode_audio(&damaged, FrameId(0)).is_err());
        }
        assert!(decoder.decode_audio(&good, FrameId(999)).is_err());
        assert_eq!(decoder.decode_audio(&good, FrameId(0)).unwrap(), audio);
    }

    #[test]
    fn flv_uses_only_the_most_recent_preceding_sequence_header() {
        let bytes = build_demo_flv_bytes();
        let original = AnalysisSession::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        let mut audio = original
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio);
        let first = audio.next().unwrap();
        let next = audio.next().unwrap();
        let config = original
            .frame(original.track_configs(first.track_id)[0])
            .unwrap();
        let mut changed = bytes.to_vec();
        // Place an incompatible config immediately before the second audio tag.
        let mut header = bytes[config.byte_range.start..config.byte_range.end + 4].to_vec();
        header[config.payload_range.start - config.byte_range.start] = 0x09; // AAC Main
        changed.splice(next.byte_range.start..next.byte_range.start, header);
        let updated = AnalysisSession::from_bytes("updated.flv", changed.into(), None).unwrap();
        let mut decoder = AacDecoder::default();
        assert_eq!(
            decoder.decode_audio(&updated, first.id).unwrap(),
            decode(&original, first.id)
        );
        assert!(
            decoder
                .decode_audio(&updated, FrameId(next.id.0 + 1))
                .is_err()
        );
        assert!(decoder.decode_audio(&updated, config.id).is_err());

        let mut missing = bytes.to_vec();
        missing.drain(config.byte_range.start..config.byte_range.end + 4);
        let no_header = AnalysisSession::from_bytes("missing.flv", missing.into(), None).unwrap();
        let first = no_header
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        assert!(decoder.decode_audio(&no_header, first.id).is_err());
    }

    #[test]
    fn analysis_keeps_channel_order_and_last_sample_in_a_partial_bin() {
        let mut samples = vec![0.; 2 * 513];
        samples[0] = -0.8;
        samples[1025] = 0.9;
        let audio = DecodedAudioChunk {
            sample_rate: 48_000,
            channels: 2,
            samples,
        };
        let analysis = audio.analysis();
        let left = &analysis.channels[0];
        let right = &analysis.channels[1];
        assert_eq!(left.waveform.len(), 512);
        assert_eq!(left.waveform[0], (-0.8, -0.8));
        assert_eq!(right.waveform[511], (0., 0.9));
        assert_eq!((left.peak, right.peak), (0.8, 0.9));
        assert!((right.rms - 0.9 / 513_f32.sqrt()).abs() < 1e-6);
    }
}
