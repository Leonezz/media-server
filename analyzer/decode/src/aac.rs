//! AAC-LC uses the sample-bound ASC, a negotiated configuration or the selected ADTS header.
use analyzer_core::{AnalysisSession, FrameId, FrameKind, MediaFrame};
use codec_aac::{
    adts::AdtsFrame,
    mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, audio_object_type::AudioObjectType,
    },
    raw_data_block::RawDataBlockPrefix,
};
use symphonia_codec_aac::AacDecoder as Decoder;
use symphonia_core::{
    codecs::audio::{AudioCodecParameters, AudioDecoder as _, well_known::CODEC_ID_AAC},
    packet::PacketRef,
    units::{Duration, Timestamp},
};
use tokio_util::bytes::Bytes;
use wire_codec::{BitDecode, MsbBitReader, WireDecode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::audio::{Access, Position, check};
use crate::{AudioDecoder, DecodeError, DecodeResult, DecodedAudioChunk, errors::AudioIssue};

/// A contiguous run keeps the decoder's overlap buffer. A seek replays a bounded
/// prefix on the same track so the selected frame has its preceding window.
#[derive(Default)]
pub struct AacDecoder {
    active: Option<Box<Stream>>,
}

struct Stream {
    at: Position,
    config: Bytes,
    decoder: Decoder,
}

fn config(session: &AnalysisSession, frame: &MediaFrame) -> Result<Bytes, AudioIssue> {
    if frame.kind != FrameKind::Audio || frame.codec != analyzer_inputs::codecs::AAC {
        return Err(AudioIssue::Unsupported("Expected an AAC audio frame"));
    }
    let damaged = frame.is_corrupted || frame.payload_range.is_empty();
    let adts = frame.sub_units.iter().any(|&id| {
        session
            .sub_unit(id)
            .is_some_and(|unit| unit.kind == analyzer_inputs::units::AAC_ADTS_FRAME)
    });
    if !adts {
        if damaged {
            return Err(AudioIssue::Damaged);
        }
        // A track's latest decoder_config may belong to a later part of the recording.
        let header = session
            .sample_binding(frame)
            .configuration
            .and_then(|id| session.frame(id))
            .ok_or(AudioIssue::MissingHeader)?;
        if header.codec != analyzer_inputs::codecs::AAC {
            return Err(AudioIssue::InvalidHeader(header.id.0));
        }
        let context = || {
            frame!(
                "aac.header",
                header_id = header.id.0,
                offset = header.payload_range.start,
                bytes = header.payload_range.len()
            )
        };
        if header.payload_range.is_empty()
            && !header.is_corrupted
            && let Some(codec_common::audio::AudioConfig::AAC(asc)) =
                analyzer_inputs::effective_audio_config(session, frame.id)
        {
            return asc.to_bytes().ctx(AudioIssue::AacHeader, |error| {
                context().with_reason(error.diagnostic())
            });
        }
        let bytes = session
            .source
            .slice_bytes(header.payload_range.clone())
            .ctx(AudioIssue::Data, |error| {
                context().with_reason(error.diagnostic())
            })?;
        if header.is_corrupted || bytes.len() < 2 {
            // Recover the indexer's cause without storing it for every frame.
            // A successful parse cannot clear an independent damage marker.
            AudioSpecificConfig::parse(&bytes).ctx(AudioIssue::AacHeader, |error| {
                context().with_reason(error.diagnostic())
            })?;
            return Err(AudioIssue::InvalidHeader(header.id.0));
        }
        Ok(bytes)
    } else {
        // A readable fixed header can still precede a truncated payload or bad CRC table.
        let bytes = session.source.slice(frame.byte_range.clone())?;
        let header = AdtsFrame::parse(bytes)
            .ctx(AudioIssue::Adts, |error| {
                frame!(
                    "aac.adts",
                    offset = frame.byte_range.start,
                    bytes = bytes.len()
                )
                .with_reason(error.diagnostic())
            })?
            .header;
        if damaged {
            return Err(AudioIssue::Damaged);
        }
        if header.block_count() != 1 {
            return Err(AudioIssue::Unsupported(
                "ADTS with multiple raw data blocks",
            ));
        }
        if header.aac_frame_length != bytes.len()
            || frame.payload_range.start != frame.byte_range.start + header.payload_offset()
            || frame.payload_range.end != frame.byte_range.end
        {
            return Err(AudioIssue::AdtsRange);
        }
        header
            .audio_specific_config()
            .map(|asc| Bytes::copy_from_slice(&asc))
            .ok_or(AudioIssue::Unsupported(
                "ADTS with an in-band program config element",
            ))
    }
}

fn open_decoder(config: &[u8]) -> Result<Decoder, AudioIssue> {
    let object_type = AudioObjectType::decode_bits(&mut MsbBitReader::new(config))
        .diagnose(AudioIssue::ObjectType)?;
    if !analyzer_inputs::model::supports_aac_preview_profile(object_type) {
        return Err(AudioIssue::Unsupported("Only AAC-LC is supported"));
    }
    let mut params = AudioCodecParameters::new();
    params
        .for_codec(CODEC_ID_AAC)
        .with_extra_data(config.into());
    Ok(Decoder::try_new(&params, &Default::default())?)
}

fn feed(
    decoder: &mut Decoder,
    session: &AnalysisSession,
    frame: &MediaFrame,
) -> Result<RawDataBlockPrefix, AudioIssue> {
    let payload = session.sample_bytes(frame, 1024 * 1024)?;
    let prefix =
        RawDataBlockPrefix::decode_exact(payload.clone()).diagnose(AudioIssue::AacBlock)?;
    if payload.len() < 2 || prefix.starts_with_end() {
        return Err(AudioIssue::MissingChannels);
    }
    let packet = PacketRef::new(
        frame.track_id.0,
        Timestamp::new(frame.pts_ms),
        Duration::new(frame.duration_ms.unwrap_or(0).max(0) as u64),
        &payload,
    );
    decoder
        .decode_ref(&packet)
        .map(|_| prefix)
        .ctx(AudioIssue::AacBackend, |_| {
            // A failed packet has no samples. The decoder still owns the stream's PCM layout.
            let buf = decoder.last_decoded();
            frame!(
                "aac.decode",
                rate_hz = buf.spec().rate(),
                channels = buf.spec().channels().count()
            )
        })
}

impl AudioDecoder for AacDecoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        purpose: analyzer_playback::AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        let previous = self.active.take();
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        let frame = session
            .frame(frame_id)
            .ok_or(DecodeError::FrameNotFound(frame_id.0))?;
        let asc = config(session, frame).map_err(|issue| issue.at(frame, "aac.config"))?;
        let access = Access::new(session, frame, analyzer_inputs::codecs::AAC_ID)
            .map_err(|issue| issue.at(frame, "aac.sample"))?
            .in_coded_order();
        let mut stream = match previous.filter(|s| s.config == asc && access.follows(s.at)) {
            Some(stream) => stream,
            None => {
                let mut decoder =
                    open_decoder(&asc).map_err(|issue| issue.at(frame, "aac.open"))?;
                let mut history = Vec::with_capacity(2);
                for distance in 1..=2 {
                    check(cancelled).map_err(|issue| issue.at(frame, "aac.seek"))?;
                    let prior = match access.prior(distance) {
                        Ok(Some(previous)) => previous,
                        Ok(None) | Err(AudioIssue::History(_)) => break,
                        Err(issue) => return Err(issue.at(frame, "aac.seek")),
                    };
                    if !config(session, prior.frame).is_ok_and(|c| c == asc) {
                        break;
                    }
                    history.push(prior.frame);
                }
                for prior in history.into_iter().rev() {
                    if cancelled() {
                        return Err(DecodeError::Cancelled);
                    }
                    if feed(&mut decoder, session, prior).is_err() {
                        // A predictor failing inside the warm-up cannot supply
                        // overlap. Restart at the next independently coded block.
                        decoder =
                            open_decoder(&asc).map_err(|issue| issue.at(frame, "aac.reopen"))?;
                    }
                }
                Box::new(Stream {
                    at: access.position,
                    config: asc,
                    decoder,
                })
            }
        };
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        // A failed decode must never publish the previous output or reuse a
        // partially updated decoder on the next selection.
        let first = feed(&mut stream.decoder, session, frame)
            .map_err(|issue| issue.at(frame, "aac.decode"))?;
        let buf = stream.decoder.last_decoded();
        let sample_rate = buf.spec().rate();
        let channels = buf.spec().channels().count();
        let mut samples = vec![0.0_f32; buf.frames() * channels];
        buf.copy_to_slice_interleaved(&mut samples);
        if samples.is_empty() || !samples.iter().all(|s| s.is_finite()) {
            return Err(AudioIssue::InvalidPcm.at(frame, "aac.pcm"));
        }
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        let probe = if purpose == analyzer_playback::AudioPurpose::Analysis {
            let asc = AudioSpecificConfig::parse(&stream.config)
                .diagnose(AudioIssue::AacHeader)
                .map_err(|issue| issue.at(frame, "aac.configuration"))?;
            Some(std::sync::Arc::new(analyzer_playback::AudioProbe {
                title: "AAC",
                fields: vec![
                    ("Object type", format!("{:?}", asc.audio_object_type)),
                    ("First element", first.element_name().to_owned()),
                    (
                        "Channel configuration",
                        asc.channel_configuration.to_string(),
                    ),
                    ("Sampling rate", format!("{sample_rate} Hz")),
                    ("Samples per channel", buf.frames().to_string()),
                ],
                regions: Vec::new(),
                sources: access
                    .origins(0..RawDataBlockPrefix::ID_BITS as usize)
                    .map_err(|issue| issue.at(frame, "aac.source"))?,
            }))
        } else {
            None
        };
        stream.at = access.position;
        self.active = Some(stream);
        Ok(DecodedAudioChunk {
            gaps: Vec::new(),
            sample_rate,
            layout: match channels {
                1 => analyzer_playback::ChannelLayout::mono(),
                2 => analyzer_playback::ChannelLayout::stereo(),
                n => analyzer_playback::ChannelLayout::discrete(n as u16),
            },
            probe,
            samples,
        })
    }
}

#[cfg(test)]
mod tests {
    use analyzer_inputs::demo::{DEMO_AAC_ADTS, build_demo_flv_bytes};

    use super::*;

    fn adts() -> AnalysisSession {
        analyzer_inputs::Inputs::from_bytes("tone.aac", Bytes::from_static(DEMO_AAC_ADTS), None)
            .unwrap()
    }

    fn decode(session: &AnalysisSession, frame: FrameId) -> DecodedAudioChunk {
        AacDecoder::default().decode_audio(session, frame).unwrap()
    }

    #[test]
    fn inventory_agrees_with_the_aac_preview_backend() {
        for (bytes, supported) in [
            (&[0x11, 0x88][..], true),             // mono
            (&[0x11, 0x90, 0x56, 0xe5, 0], true),  // stereo
            (&[0x11, 0xb0, 0x56, 0xe5, 0], false), // 5.1
            (&[0x11, 0x94], false),                // 960 samples
            (&[0x2b, 0x11, 0x88, 0], false),       // explicit HE-AAC
        ] {
            let asc = AudioSpecificConfig::parse(bytes).unwrap();
            assert_eq!(
                analyzer_inputs::model::aac_preview_limit(&asc).is_none(),
                supported
            );
            assert_eq!(open_decoder(bytes).is_ok(), supported);
        }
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
            let flv = analyzer_inputs::Inputs::from_bytes("tones.flv", bytes, None).unwrap();
            let audio: Vec<_> = flv
                .frames
                .iter()
                .filter(|f| f.kind == FrameKind::Audio)
                .map(|f| f.id)
                .collect();
            assert_eq!(audio.len(), expected_count);
            for (id, expected) in audio.into_iter().zip(&reference) {
                let actual = selected.decode_audio(&flv, id).unwrap();
                assert_eq!(actual.layout, expected.layout);
                assert_eq!(actual.sample_rate, expected.sample_rate);
                assert_eq!(actual.samples, expected.samples);
                let coded = flv.frame(id).unwrap().payload_range.start as u64 * 8;
                let probe = actual.probe.unwrap();
                assert_eq!(probe.fields, expected.probe.as_ref().unwrap().fields);
                assert_eq!(
                    probe.sources,
                    [analyzer_playback::AudioOrigin {
                        frame_id: id,
                        bits: coded..coded + 3
                    }]
                );
                let unit = flv.sub_units_of(id)[0];
                let stack = flv.resolve_lineage(analyzer_core::EntityAnchor::SubUnit(unit.id));
                let view = analyzer_core::inspect_lineage_node(&flv, stack.active_node().unwrap())
                    .unwrap();
                let field = view.tree.find_by_path("first_element.id_syn_ele").unwrap();
                assert_eq!(field.span.wire_bits(), 3);
                assert_eq!(
                    view.backing.local_byte((coded / 8) as usize),
                    Some(field.span.byte_range().start)
                );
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
        assert_eq!(seek.layout, expected.layout);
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
            let session =
                analyzer_inputs::Inputs::from_bytes("silent.aac", bytes.into(), None).unwrap();
            let audio = decode(&session, FrameId(0));
            assert_eq!((audio.sample_rate, audio.layout.len()), (44_100, 1));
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
            analyzer_inputs::Inputs::from_bytes("empty.aac", bytes, Some("empty.aac".as_ref()))
                .unwrap();
        assert!(session.frames[0].is_corrupted);
        assert!(session.frames[0].payload_range.is_empty());
        let error = AacDecoder::default()
            .decode_audio(&session, FrameId(0))
            .unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<codec_aac::errors::AACCodecError>(&error),
            Some(codec_aac::errors::AACCodecError::InvalidSyntax(_))
        ));
    }

    #[test]
    fn adts_decoder_checks_frame_boundaries_and_rejects_unsupported_layouts() {
        let session = adts();
        let mut frame = session.frames[0].clone();
        assert_eq!(&config(&session, &frame).unwrap()[..], &[0x11, 0x90]);
        frame.payload_range.start -= 1;
        assert!(matches!(
            config(&session, &frame),
            Err(AudioIssue::AdtsRange)
        ));
        let mut marked = session.frames[0].clone();
        marked.is_corrupted = true;
        assert!(matches!(
            config(&session, &marked),
            Err(AudioIssue::Damaged)
        ));
        let protected = Bytes::from_static(&[
            0xff, 0xf0, 0x4c, 0x80, 2, 0x3f, 0xfd, 0, 3, 0, 1, 0xe0, 0, 2, 0xe0, 0, 3,
        ]);
        let pce = Bytes::from_static(&[0xff, 0xf1, 0x4c, 0, 1, 0x3f, 0xfc, 0xa0, 0]);
        for bytes in [protected, pce] {
            let session = analyzer_inputs::Inputs::from_bytes("layout.aac", bytes, None).unwrap();
            assert!(matches!(
                config(&session, &session.frames[0]),
                Err(AudioIssue::Unsupported(_))
            ));
        }
    }

    #[test]
    fn malformed_header_and_backend_failure_keep_their_sources_and_sample_context() {
        use codec_aac::errors::AACCodecError;
        use symphonia_core::errors::Error as BackendError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let source = adts();
        let original = source.frames[1].byte_range.clone();
        let mut decoder = AacDecoder::default();
        // Truncation can occur in the fixed header or after a complete header.
        for end in [original.start + 2, original.end - 1] {
            let bytes = Bytes::from_static(&DEMO_AAC_ADTS[..end]);
            let truncated =
                analyzer_inputs::Inputs::from_bytes("private.aac", bytes, None).unwrap();
            assert!(truncated.frames[1].is_corrupted);
            let error = decoder.decode_audio(&truncated, FrameId(1)).unwrap_err();
            assert!(matches!(error, DecodeError::DecoderFailed(_)));
            assert!(find_source::<AACCodecError>(&error).is_some());
            assert!(find_source::<wire_codec::WireCodecError>(&error).is_some());
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "wire.unexpected_eof");
            assert!(report.to_string().contains("stage=aac.config"));
            assert!(report.to_string().contains("frame_id=1"));
            assert!(
                report
                    .to_string()
                    .contains(&format!("offset={}", original.start))
            );
            assert!(decoder.active.is_none());
        }

        // A coupling channel element is valid framing but unsupported by Symphonia.
        let mut bytes = DEMO_AAC_ADTS.to_vec();
        bytes[source.frames[1].payload_range.start] = 0x40;
        let broken =
            analyzer_inputs::Inputs::from_bytes("private.aac", bytes.into(), None).unwrap();
        decoder.decode_audio(&broken, FrameId(0)).unwrap();
        let error = decoder.decode_audio(&broken, FrameId(1)).unwrap_err();
        assert!(matches!(
            find_source::<BackendError>(&error),
            Some(BackendError::Unsupported(_))
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "aac.unsupported");
        assert!(report.to_string().contains("stage=aac.decode"));
        assert!(report.to_string().contains("rate_hz=48000"));
        assert!(report.to_string().contains("channels=2"));
        assert!(report.to_string().contains("frame_id=1"));
        let rendered = format!("{error} {error:?} {report}");
        assert!(!rendered.contains("coupling channel element"));
        assert!(!rendered.contains("private.aac"));
        assert!(decoder.active.is_none());
        // A failed warm-up is a prediction boundary, not a failed selection.
        decoder.decode_audio(&broken, FrameId(2)).unwrap();
    }

    #[test]
    fn damaged_flv_asc_retains_the_indexers_cause_and_header_location() {
        use codec_aac::errors::AACCodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let bytes = build_demo_flv_bytes();
        let mut original =
            analyzer_inputs::Inputs::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        let first = original
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        let header = original.config_before(first.track_id, first.id).unwrap();
        let id = first.id;
        let header_id = header.id;
        let range = header.payload_range.clone();
        let mut damaged = bytes.to_vec();
        // Channel configuration zero requires a program config element in the ASC.
        damaged[range.clone()].copy_from_slice(&[0x11, 0x80]);
        let source =
            analyzer_inputs::Inputs::from_bytes("private.flv", damaged.into(), None).unwrap();
        assert!(source.frame(header_id).unwrap().is_corrupted);
        let mut decoder = AacDecoder::default();
        let error = decoder.decode_audio(&source, id).unwrap_err();
        assert!(matches!(error, DecodeError::DecoderFailed(_)));
        assert!(find_source::<AACCodecError>(&error).is_some());
        assert!(find_source::<wire_codec::WireCodecError>(&error).is_some());
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "wire.unexpected_eof");
        let text = report.to_string();
        assert!(text.contains("stage=aac.config"));
        assert!(text.contains(&format!("frame_id={}", id.0)));
        assert!(text.contains(&format!("header_id={}", header_id.0)));
        assert!(text.contains(&format!("offset={}", range.start)));
        assert!(!format!("{error} {error:?} {text}").contains("private.flv"));

        // Independent damage remains fatal even if the ASC itself parses.
        original.frames[header_id.0 as usize].is_corrupted = true;
        let error = decoder.decode_audio(&original, id).unwrap_err();
        assert_eq!(
            DiagnosticReport::capture(&error).code(),
            "audio.invalid_header"
        );
        assert!(decoder.active.is_none());
    }

    #[test]
    fn truncated_aac_object_keeps_the_parser_error_and_unsupported_classification() {
        use codec_aac::errors::AACCodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let source = adts();
        // Object type 31 requires a six-bit extension after the five-bit prefix.
        let Err(issue) = open_decoder(&[0xf8]) else {
            panic!("expected a truncated audio object type");
        };
        let error = issue.at(&source.frames[0], "aac.open");
        assert!(matches!(error, DecodeError::UnsupportedTrack(_)));
        assert!(matches!(
            find_source::<AACCodecError>(&error),
            Some(AACCodecError::Wire(
                wire_codec::WireCodecError::UnexpectedEof { .. }
            ))
        ));
        assert_eq!(
            DiagnosticReport::capture(&error).code(),
            "wire.unexpected_eof"
        );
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
            let damaged =
                analyzer_inputs::Inputs::from_bytes("bad.aac", bytes.into(), None).unwrap();
            assert!(decoder.decode_audio(&damaged, FrameId(0)).is_err());
        }
        assert!(decoder.decode_audio(&good, FrameId(999)).is_err());
        assert_eq!(decoder.decode_audio(&good, FrameId(0)).unwrap(), audio);
    }

    #[test]
    fn flv_uses_only_the_most_recent_preceding_sequence_header() {
        let bytes = build_demo_flv_bytes();
        let original =
            analyzer_inputs::Inputs::from_bytes("demo.flv", bytes.clone(), None).unwrap();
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
        let updated =
            analyzer_inputs::Inputs::from_bytes("updated.flv", changed.into(), None).unwrap();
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
        let no_header =
            analyzer_inputs::Inputs::from_bytes("missing.flv", missing.into(), None).unwrap();
        let first = no_header
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        assert!(decoder.decode_audio(&no_header, first.id).is_err());
    }

    #[test]
    fn analysis_keeps_channel_order_and_exact_sample_positions() {
        let mut samples = vec![0.; 2 * 513];
        samples[0] = -0.8;
        samples[1025] = 0.9;
        let audio = DecodedAudioChunk {
            gaps: Vec::new(),
            sample_rate: 48_000,
            layout: analyzer_playback::ChannelLayout::stereo(),
            probe: None,
            samples,
        };
        let analysis = audio.analysis();
        let left = &analysis.channels[0];
        let right = &analysis.channels[1];
        assert_eq!(left.samples.len(), 513);
        assert_eq!(right.samples.len(), 513);
        for (i, pair) in audio.samples.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!(left.samples[i], pair[0]);
            assert_eq!(right.samples[i], pair[1]);
        }
        assert_eq!(right.samples[512], 0.9);
        assert_eq!((left.peak, right.peak), (0.8, 0.9));
        assert!((right.rms - 0.9 / 513_f32.sqrt()).abs() < 1e-6);
    }
}
