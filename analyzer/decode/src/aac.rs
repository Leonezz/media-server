//! Selected-frame AAC-LC decoding for FLV (including reconstructed HTTP-FLV) and ADTS.
use analyzer_core::{
    AnalysisSession, CodecKind, FrameId, FrameKind, InputFormat, MediaFrame, SourceId, TrackId,
};
use codec_aac::adts::AdtsHeader;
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
            // Use this frame's wire configuration even if the track changed.
            let bytes = session
                .source
                .slice(frame.byte_range.clone())
                .map_err(failed)?;
            let header = AdtsHeader::parse(bytes).map_err(failed)?;
            if header.block_count() != 1 {
                return Err(DecodeError::UnsupportedTrack(
                    "ADTS with multiple raw data blocks".into(),
                ));
            }
            if header.channel_configuration == 0 {
                return Err(DecodeError::UnsupportedTrack(
                    "ADTS with an in-band program config element".into(),
                ));
            }
            if header.aac_frame_length != bytes.len()
                || frame.payload_range.start != frame.byte_range.start + header.payload_offset()
                || frame.payload_range.end != frame.byte_range.end
            {
                return Err(failed("ADTS payload does not match its header"));
            }
            // Decoder-only AudioSpecificConfig with default GA flags.
            let object_type = header.profile + 1;
            let rate_index = header.sampling_frequency_index;
            Ok(Bytes::copy_from_slice(&[
                (object_type << 3) | (rate_index >> 1),
                (rate_index << 7) | (header.channel_configuration << 3),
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
        let mut continuous = AacDecoder::default();
        let reference: Vec<_> = adts
            .frames
            .iter()
            .map(|frame| continuous.decode_audio(&adts, frame.id).unwrap())
            .collect();
        let mut selected = AacDecoder::default();
        for (bytes, expected_count) in [
            (build_demo_flv_bytes(), 5),
            (crate::build_decodable_demo_flv_bytes(), 6),
        ] {
            let flv = AnalysisSession::from_bytes("tones.flv", bytes, None).unwrap();
            let audio: Vec<_> = flv
                .frames
                .iter()
                .filter(|f| f.kind == FrameKind::Audio)
                .map(|f| f.id)
                .collect();
            assert_eq!(audio.len(), expected_count);
            for (id, expected) in audio.into_iter().zip(&reference) {
                let actual = selected.decode_audio(&flv, id).unwrap();
                assert_eq!(&actual, expected);
                assert_seek_matches(&decode(&flv, id), expected);
            }
        }
        // Backwards and cross-source requests must not reuse a future overlap window.
        for index in [4, 2, 0, 6, 3, 7, 5, 1] {
            let seek = selected.decode_audio(&adts, FrameId(index)).unwrap();
            assert_seek_matches(&seek, &reference[index as usize]);
        }
    }

    fn assert_seek_matches(seek: &DecodedAudioChunk, expected: &DecodedAudioChunk) {
        assert_eq!(seek.sample_rate, expected.sample_rate);
        assert_eq!(seek.channels, expected.channels);
        assert_eq!(seek.samples.len(), expected.samples.len());
        assert!(
            seek.samples
                .iter()
                .zip(&expected.samples)
                .all(|(a, b)| (a - b).abs() < 1e-5)
        );
    }

    #[test]
    fn demo_levels_and_staggered_bursts_match_ffmpeg() {
        // (RMS, peak) per channel from independent FFmpeg f32le decoding.
        let levels = [
            [(0.388, 0.720), (0.167, 0.309)],
            [(0.127, 0.183), (0.459, 0.651)],
            [(0.3182, 0.774), (0.237, 0.575)],
            [(0.001, 0.012), (0.001, 0.002)],
            [(0.150, 0.818), (0.120, 0.667)],
            [(0.294, 0.685), (0.196, 0.472)],
            [(0.170, 0.241), (0.424, 0.600)],
            [(0.254, 0.360), (0.085, 0.121)],
        ];
        let session = adts();
        assert_eq!(session.frames.len(), levels.len());
        let mut decoder = AacDecoder::default();
        for (i, expected) in levels.into_iter().enumerate() {
            let chunk = decoder.decode_audio(&session, FrameId(i as u32)).unwrap();
            let analysis = chunk.analysis();
            assert_eq!(analysis.sample_rate, 48_000);
            assert_eq!(analysis.samples_per_channel, 1024);
            assert_eq!(analysis.channels.len(), 2);
            for (ch, (rms, peak)) in expected.into_iter().enumerate() {
                let actual = &analysis.channels[ch];
                assert!(
                    (actual.rms - rms).abs() < 0.005,
                    "frame {i}, channel {ch}, RMS {}",
                    actual.rms
                );
                assert!(
                    (actual.peak - peak).abs() < 0.02,
                    "frame {i}, channel {ch}, peak {}",
                    actual.peak
                );
                if i < 2 {
                    let hz = [[375., 1125.], [1500., 281.25]][i][ch];
                    assert!((actual.spectrum.peak_hz.unwrap() - hz).abs() < 3.);
                }
                if i == 4 {
                    // Locate each pulse in interleaved PCM, independent of the UI bins.
                    let (stereo, remainder) = chunk.samples.as_chunks::<2>();
                    assert!(remainder.is_empty());
                    let (pos, _) = stereo
                        .iter()
                        .enumerate()
                        .max_by(|(_, a), (_, b)| a[ch].abs().total_cmp(&b[ch].abs()))
                        .unwrap();
                    assert!(pos.abs_diff([256, 768][ch]) < 32);
                }
            }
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
    fn adts_header_alone_cannot_configure_the_decoder() {
        let bytes = Bytes::from_static(&[0xff, 0xf1, 0x4c, 0x80, 0, 0xff, 0xfc]);
        let session =
            AnalysisSession::from_bytes("empty.aac", bytes, Some("empty.aac".as_ref())).unwrap();
        let mut frame = session.frames[0].clone();
        assert!(frame.payload_range.is_empty());
        // Exercise the decoder guard independently of the ingest diagnosis.
        frame.is_corrupted = false;
        assert!(matches!(
            config(&session, &frame),
            Err(DecodeError::DecoderFailed(_))
        ));
    }

    #[test]
    fn adts_decoder_checks_frame_boundaries_and_rejects_unsupported_layouts() {
        let session = adts();
        let mut frame = session.frames[0].clone();
        assert_eq!(&config(&session, &frame).unwrap()[..], &[0x11, 0x90]);
        frame.payload_range.start -= 1;
        assert!(config(&session, &frame).is_err());
        let protected = Bytes::from_static(&[
            0xff, 0xf0, 0x4c, 0x80, 2, 0x3f, 0xfd, 0, 3, 0, 1, 0xe0, 0, 2, 0xe0, 0, 3,
        ]);
        let pce = Bytes::from_static(&[0xff, 0xf1, 0x4c, 0, 1, 0x3f, 0xfc, 0xa0, 0]);
        for bytes in [protected, pce] {
            let session = AnalysisSession::from_bytes("layout.aac", bytes, None).unwrap();
            assert!(matches!(
                config(&session, &session.frames[0]),
                Err(DecodeError::UnsupportedTrack(_))
            ));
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
