//! Self-describing audio must agree with the container before a dependent packet is delivered.
use super::*;
use codec_mp3::{Mp3Config, Mp3Error, MpegVersion};
use media_core::sample::SamplePayload;
use mp4_adapter::{
    errors::Mp4AdapterError,
    track::{DecodedTrackConfig, decode_sample_entry, encode_audio_sample_entry},
};

pub(super) const AC3: &[u8] = include_bytes!("../../../../codec/ac3/tests/surround.ac3");

pub(super) fn mp3(mpeg1: bool) -> Bytes {
    // Empty side information and main data. MPEG-1 stereo, 48 kHz, 160 kb/s,
    // or MPEG-2 mono, 24 kHz, 64 kb/s. Both last exactly 24 ms.
    let mut frame = if mpeg1 { vec![0; 480] } else { vec![0; 192] };
    frame[..4].copy_from_slice(if mpeg1 {
        &[0xff, 0xfb, 0xa4, 0x44]
    } else {
        &[0xff, 0xf3, 0x84, 0xc0]
    });
    Bytes::from(frame)
}

fn frames(codec: AudioCodecCommon, payload: Bytes) -> [MediaFrame; 2] {
    let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
    let format = config.audio_format().unwrap();
    let frame_info = AudioFrameInfo::new(
        codec,
        FrameType::CodedFrames,
        format.sample_rate,
        format.sample_format,
        format.channels,
        0,
    );
    [
        MediaFrame::audio_config(0, config).unwrap(),
        MediaFrame::Audio {
            frame_info,
            payload,
        },
    ]
}

fn mux(frames: &[MediaFrame], fragmented: bool) -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    if fragmented {
        let mut mux = Fmp4Muxer::new(&mut output, Default::default());
        for frame in frames {
            mux.write_frame(frame).unwrap();
        }
        mux.finish().unwrap();
    } else {
        let mut mux = Mp4Muxer::new(&mut output);
        for frame in frames {
            mux.write_frame(frame).unwrap();
        }
        mux.finish().unwrap();
    }
    output.into_inner()
}

#[test]
fn explicit_aac_extensions_use_the_output_clock_for_file_and_fragment_tails() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;

    // The only access unit has no successor from which to infer a duration.
    for (raw, ticks) in [
        (&[0x2b, 0x11, 0x88, 0][..], 2_048), // HE-AAC, 24 -> 48 kHz
        (&[0xeb, 0x09, 0x88, 0], 2_048),     // HE-AACv2, mono -> stereo
        (&[0x2b, 0x11, 0x8a, 0], 1_920),     // 960 core samples
        (&[0x11, 0x90], 1_024),              // AAC-LC
        (&[0x11, 0x94], 960),
        (&[0xb9, 0x91, 0], 512), // AAC-LD
        (&[0xb9, 0x95, 0], 480),
        (&[0xf8, 0xe6, 0x40, 0], 512), // AAC-ELD
        (&[0xf8, 0xe6, 0x50, 0], 480),
        (&[0xf8, 0xe6, 0x41, 0x2a, 0xc0, 0], 512), // single-rate LD-SBR
        (&[0xf8, 0xec, 0x51, 0xaa, 0xc0, 0], 960), // dual-rate LD-SBR
        (&[0x31, 0x94, 0], 960),                   // AAC Scalable, layer 0
        (&[0xa1, 0x94, 0], 960),                   // ER AAC Scalable, layer 0
    ] {
        let asc = AudioSpecificConfig::parse(raw).unwrap();
        let config = MediaFrame::audio_config(0, AudioConfig::from(asc)).unwrap();
        let frames = [config, aac_frame(0, ChannelLayout::Stereo)];
        for fragmented in [false, true] {
            let data = mux(&frames, fragmented);
            let mut reader = Mp4Demuxer::open(Cursor::new(data), Default::default()).unwrap();
            assert!(matches!(
                reader.next_frame().unwrap(),
                Some(MediaFrame::Metadata { .. })
            ));
            let Some(MediaFrame::AudioConfig { audio_format, .. }) = reader.next_frame().unwrap()
            else {
                panic!("missing ASC");
            };
            assert_eq!(audio_format.sample_rate.as_hz(), 48_000);
            assert_eq!(audio_format.channels.count(), 2);
            let sample = reader.next_frame_with_source().unwrap().unwrap();
            let SamplePayload::Data { clock, .. } = sample.source.unwrap().payload else {
                panic!("missing audio sample");
            };
            assert_eq!(
                (clock.timescale.get(), clock.duration),
                (48_000, ticks),
                "ASC={raw:x?}, fragmented={fragmented}"
            );
            assert!(reader.next_frame().unwrap().is_none());
        }
    }
}

// Stereo ASC, expected output frequency and samples per access unit.
const AAC_CLOCK_CASES: &[(&[u8], u32, u32)] = &[
    (&[0x11, 0x90], 48_000, 1_024),
    (&[0x10, 0x90], 88_200, 1_024),
    (&[0x10, 0x10], 96_000, 1_024),
    (&[0x17, 0x80, 0x5d, 0xc0, 0x10], 48_000, 1_024),
    (&[0x17, 0x80, 0xac, 0x44, 0x10], 88_200, 1_024),
    (&[0x17, 0x80, 0xbb, 0x80, 0x10], 96_000, 1_024),
    (&[0x2e, 0x17, 0x80, 0x1c, 0xb6, 0x08, 0], 14_700, 2_048),
    (&[0x2b, 0x11, 0x89, 0, 0], 48_000, 2_048),
];

fn aac_clock_outputs(raw: &[u8], rate: u32) -> [(&'static str, Vec<u8>); 3] {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use mp4_adapter::cmaf::merge_init_and_segment;
    let asc = AudioSpecificConfig::parse(raw).unwrap();
    let config = MediaFrame::audio_config(0, AudioConfig::from(asc)).unwrap();
    let frame = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::AAC,
            FrameType::KeyFrame,
            SampleRate::from_hz(rate),
            SampleFormat::S16,
            ChannelLayout::Stereo,
            0,
        ),
        // Complete stereo raw_data_block from the MP4 doctor fixture.
        payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c]),
    };
    let frames = [config, frame];
    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: false,
        ..Default::default()
    })
    .unwrap();
    assert!(cmaf.push_frame(&frames[0]).unwrap().is_empty());
    let init_events = cmaf.push_frame(&frames[1]).unwrap();
    let [CmafEvent::Init(init)] = init_events.as_slice() else {
        panic!("missing audio-only initialization")
    };
    let aot = raw[0] >> 3;
    assert_eq!(init.codecs_attr().unwrap(), format!("mp4a.40.{aot}"));
    let effective = init.audio_config.as_deref().unwrap();
    assert_eq!(effective.audio_format().unwrap().sample_rate.as_hz(), rate);
    let AudioConfig::AAC(effective) = effective else {
        panic!("missing effective ASC");
    };
    let (entry, scale) = encode_audio_sample_entry(
        1,
        &AudioConfig::from(AudioSpecificConfig::parse(raw).unwrap()),
    )
    .unwrap();
    assert_eq!(scale.get(), rate);
    let expected: &[u8] = match (aot, rate) {
        (2, 48_000) => &[0x11, 0x90],
        (2, 88_200) => &[0x10, 0x90],
        (2, 96_000) => &[0x10, 0x10],
        _ => raw,
    };
    assert_eq!(effective.to_bytes().unwrap().as_ref(), expected);
    assert_eq!(entry.decoder_record().unwrap().as_ref(), expected);
    let boxes = extract_top_level_boxes(&init.bytes);
    let brands = FileTypeBox::decode_exact(
        boxes
            .iter()
            .find(|(tag, _)| *tag == FourCC::FTYP)
            .unwrap()
            .1
            .clone(),
    )
    .unwrap();
    assert!(brands.compatible_brands.contains(&FourCC::CMFC));
    assert!(
        !brands
            .compatible_brands
            .iter()
            .any(|b| matches!(&b.0, b"caac" | b"caaa"))
    );
    let media_events = cmaf.finish().unwrap();
    let [CmafEvent::Part(_), CmafEvent::Segment(media)] = media_events.as_slice() else {
        panic!("missing audio-only segment")
    };
    [
        ("MP4", mux(&frames, false)),
        ("fMP4", mux(&frames, true)),
        (
            "CMAF",
            merge_init_and_segment(&init.bytes, &media.bytes).to_vec(),
        ),
    ]
}

#[test]
fn high_rate_aac_keeps_mp4a_version_zero_and_exact_output_clock() {
    // No index represents 96,001 Hz. Preserve all 24 bits in this case.
    let custom = (&[0x17, 0x80, 0xbb, 0x80, 0x90][..], 96_001, 1_024);
    for &(raw, rate, ticks) in AAC_CLOCK_CASES.iter().chain([&custom]) {
        for (kind, data) in aac_clock_outputs(raw, rate) {
            let stsd_offset = data.windows(4).position(|tag| tag == b"stsd").unwrap();
            let mp4a = &data[stsd_offset + 16..];
            assert_eq!(&mp4a[..4], b"mp4a");
            assert_eq!(&mp4a[12..14], &[0, 0]);
            let expected_fixed = if rate > 65_535 {
                rate << 15
            } else {
                rate << 16
            };
            assert_eq!(&mp4a[28..32], &expected_fixed.to_be_bytes());
            let moov = extract_top_level_boxes(&data)
                .into_iter()
                .find(|(tag, _)| *tag == FourCC::MOOV)
                .unwrap()
                .1;
            let movie = MovieBox::decode_exact(moov).unwrap();
            let [track] = movie.tracks.as_slice() else {
                panic!("expected one track in {kind}")
            };
            assert_eq!(track.mdia.mdhd.timescale.get(), rate);
            let stsd = &track.mdia.minf.stbl.stsd;
            assert_eq!(stsd.full_header.version, 0);
            let [SampleEntry::Mp4a { audio, .. }] = stsd.entries.as_slice() else {
                panic!("missing mp4a in {kind}")
            };
            assert_eq!(audio.version, 0);
            assert_eq!(audio.sample_rate_fixed(), expected_fixed);
            assert_eq!(audio.sample_rate_hz, rate);
            // Independent check of the child boundaries. esds comes first, then
            // the optional srat, whose 32-bit rate must agree with the ASC.
            let end = u32::from_be_bytes(mp4a[32..36].try_into().unwrap()) as usize + 32;
            assert_eq!(&mp4a[36..40], b"esds");
            let entry_size =
                u32::from_be_bytes(data[stsd_offset + 12..stsd_offset + 16].try_into().unwrap())
                    as usize;
            if rate > 65_535 {
                assert_eq!(entry_size, end + 16 + 4);
                assert_eq!(&mp4a[end..end + 12], b"\0\0\0\x10srat\0\0\0\0");
                assert_eq!(&mp4a[end + 12..end + 16], &rate.to_be_bytes());
            } else {
                assert_eq!(entry_size, end + 4);
            }
            if rate == custom.1 {
                assert_eq!(stsd.entries[0].decoder_record().unwrap().as_ref(), raw);
            }
            let mut reader = Mp4Demuxer::open(Cursor::new(data), Default::default()).unwrap();
            assert!(matches!(
                reader.next_frame().unwrap(),
                Some(MediaFrame::Metadata { .. })
            ));
            let Some(MediaFrame::AudioConfig { audio_format, .. }) = reader.next_frame().unwrap()
            else {
                panic!("missing ASC");
            };
            assert_eq!(audio_format.sample_rate.as_hz(), rate);
            let sample = reader.next_frame_with_source().unwrap().unwrap();
            let SamplePayload::Data { clock, .. } = sample.source.unwrap().payload else {
                panic!("missing audio sample");
            };
            assert_eq!((clock.timescale.get(), clock.duration), (rate, ticks));
        }
    }
}

#[test]
#[ignore = "requires FFmpeg with an AAC decoder"]
fn ffmpeg_decodes_high_rate_aac_on_the_output_clock() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    for &(raw, rate, ticks) in AAC_CLOCK_CASES {
        for (kind, data) in aac_clock_outputs(raw, rate) {
            let mut decoder = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-xerror",
                    "-i",
                    "pipe:0",
                    "-map",
                    "0:a:0",
                    "-c:a",
                    "pcm_s16le",
                    "-f",
                    "framecrc",
                    "pipe:1",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            decoder.stdin.take().unwrap().write_all(&data).unwrap();
            let output = decoder.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{kind} {raw:x?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let report = String::from_utf8(output.stdout).unwrap();
            assert!(
                report
                    .lines()
                    .any(|line| line == format!("#sample_rate 0: {rate}")),
                "{kind} {raw:x?}: {report}"
            );
            let frames: Vec<_> = report
                .lines()
                .filter(|line| !line.starts_with('#'))
                .collect();
            assert_eq!(frames.len(), 1, "{kind} {raw:x?}: {report}");
            assert_eq!(
                frames[0].split(',').nth(3).unwrap().trim(),
                ticks.to_string(),
                "{kind} {raw:x?}: {report}"
            );
        }
    }
}

#[test]
fn opus_multistream_uses_dops_framing_for_file_fragment_and_remux_clocks() {
    use codec_opus::errors::OpusCodecError;
    use media_core::sample::SampleClock;
    use mp4_adapter::mux::RemuxSample;

    let channels = ChannelLayout::Channels(3);
    let config = MediaFrame::audio_config(
        0,
        AudioConfig::Opus(OpusConfig {
            channels,
            pre_skip: 0,
            ..Default::default()
        }),
    )
    .unwrap();
    // One self-delimited stereo stream (2 × 2.5 ms), then one mono
    // stream (1 × 5 ms). As a single Code 1 packet the payload is odd.
    let payload = Bytes::from_static(&[0xe5, 2, 0xff, 0xfe, 0xff, 0xfe, 0xeb, 1, 0xff, 0xfe]);
    let check = |data: Vec<u8>, ticks| {
        let mut reader = Mp4Demuxer::open(Cursor::new(data), Default::default()).unwrap();
        assert!(matches!(
            reader.next_frame().unwrap(),
            Some(MediaFrame::Metadata { .. })
        ));
        assert!(
            matches!(reader.next_frame().unwrap(), Some(MediaFrame::AudioConfig {audio_format, ..}) if audio_format.channels.count() == 3)
        );
        let unit = reader.next_frame_with_source().unwrap().unwrap();
        assert!(matches!(unit.frame, MediaFrame::Audio {payload: bytes, ..} if bytes == payload));
        let SamplePayload::Data { clock, .. } = unit.source.unwrap().payload else {
            panic!()
        };
        assert_eq!((clock.timescale.get(), clock.duration), (48_000, ticks));
        assert!(reader.next_frame().unwrap().is_none());
    };
    let mut info = AudioFrameInfo::new(
        AudioCodecCommon::OPUS,
        FrameType::CodedFrames,
        SampleRate::Hz48000,
        SampleFormat::S16,
        channels,
        0,
    );
    for (duration, expected) in [(0, 240), (2_500_000, 120), (20_000_000, 240)] {
        info.duration_nano = std::num::NonZeroU64::new(duration);
        let sample = MediaFrame::Audio {
            frame_info: info.clone(),
            payload: payload.clone(),
        };
        for fragmented in [false, true] {
            check(mux(&[config.clone(), sample.clone()], fragmented), expected);
        }
    }
    let mut data = Cursor::new(Vec::new());
    let mut writer = Mp4Muxer::new(&mut data);
    writer.write_frame(&config).unwrap();
    let remux = |payload| RemuxSample {
        sap_groups: None,
        visual_groups: None,
        payload,
        clock: SampleClock {
            timescale: NonZeroU32::new(48_000).unwrap(),
            dts: 0,
            composition_offset: 0,
            duration: 960,
        },
        dts_ns: 0,
        pts_ns: 0,
        is_sync: true,
        presentation: None,
    };
    // Missing second stream must fail before committing a sample or clock.
    assert!(matches!(
        writer.write_sample(&config, remux(payload.slice(..6))),
        Err(Mp4AdapterError::Opus(OpusCodecError::EmptyPacket))
    ));
    writer
        .write_sample(&config, remux(payload.clone()))
        .unwrap();
    assert_eq!(writer.finish().unwrap().audio_frames, 1);
    check(data.into_inner(), 240);
}

#[test]
fn sample_entries_and_clocks_roundtrip_without_inventing_an_audio_configuration() {
    for (codec, raw, label, rate, channels, ticks) in [
        (AudioCodecCommon::MP3, mp3(true), "mp4a.6b", 48_000, 2, 1152),
        (AudioCodecCommon::MP3, mp3(false), "mp4a.69", 24_000, 1, 576),
        (
            AudioCodecCommon::AC3,
            Bytes::from_static(AC3),
            "ac-3",
            48_000,
            6,
            1536,
        ),
    ] {
        let input = frames(codec, raw.clone());
        let MediaFrame::AudioConfig { config, .. } = &input[0] else {
            unreachable!()
        };
        let (entry, clock) = encode_audio_sample_entry(1, config).unwrap();
        assert_eq!(clock.get(), rate);
        assert_eq!(rfc6381_codec_string(&entry).as_deref(), Some(label));
        if let SampleEntry::Ac3 { audio, dac3, .. } = &entry {
            assert_eq!(audio.channel_count, 2);
            assert_eq!(&dac3[..], &[0x10, 0x3c, 0xc0]);
        } else {
            assert!(matches!(
                decode_sample_entry(&entry).unwrap(),
                DecodedTrackConfig::MpegAudio { .. }
            ));
            assert!(entry.decoder_record().is_none());
        }
        for fragmented in [false, true] {
            let bytes = mux(&input, fragmented);
            let mut reader = Mp4Demuxer::open(Cursor::new(&bytes), Default::default()).unwrap();
            for _ in 0..2 {
                assert!(matches!(
                    reader.next_frame().unwrap(),
                    Some(MediaFrame::Metadata { .. })
                ));
                let cfg = reader.next_frame_with_source().unwrap().unwrap();
                let MediaFrame::AudioConfig {
                    config: read,
                    audio_format,
                    ..
                } = cfg.frame
                else {
                    panic!("configuration must precede the first sample")
                };
                assert!(read.same_decoder_config(config));
                assert_eq!(audio_format.channels.count(), channels);
                let source = cfg.source.unwrap();
                match source.payload {
                    SamplePayload::Description(span) if codec == AudioCodecCommon::AC3 => {
                        assert_eq!(span.size, 3)
                    }
                    SamplePayload::InBand if codec == AudioCodecCommon::MP3 => {}
                    other => panic!("wrong configuration origin: {other:?}"),
                }
                let sample = reader.next_frame_with_source().unwrap().unwrap();
                assert!(
                    matches!(sample.frame, MediaFrame::Audio { payload, .. } if payload == raw)
                );
                let data = sample.source.unwrap();
                assert_eq!(data.generation, source.generation);
                let SamplePayload::Data { clock, .. } = data.payload else {
                    unreachable!()
                };
                assert_eq!((clock.timescale.get(), clock.duration), (rate, ticks));
                assert!(reader.next_frame().unwrap().is_none());
                assert_eq!(reader.file_info().audio_codec, Some(codec));
                assert_eq!(reader.file_info().channels, Some(channels));
                reader.rewind().unwrap();
            }
            if fragmented {
                let mut live = Fmp4StreamDemuxEngine::new(Default::default());
                let mut out = Vec::new();
                for chunk in bytes.chunks(17) {
                    live.push_bytes(chunk, &mut out).unwrap();
                }
                live.finish_eof().unwrap();
                if codec == AudioCodecCommon::MP3 {
                    assert!(matches!(&out[0], MediaFrame::Metadata { metadata, .. }
                        if metadata.audio_sample_rate == Some(rate) && metadata.audio_codec.is_none()
                            && metadata.audio_channels.is_none()));
                }
                assert!(matches!(
                    &out[..],
                    [MediaFrame::Metadata { .. }, MediaFrame::AudioConfig { .. }, MediaFrame::Audio { payload, .. }]
                        if payload == &raw
                ));
                assert_eq!(live.file_info().unwrap().audio_codec, Some(codec));
            }
        }
    }
}

#[test]
fn layer_and_layout_mismatches_do_not_publish_a_false_configuration() {
    let input = frames(AudioCodecCommon::MP3, mp3(true));
    let mut wire = mux(&input, true);
    let sync = wire
        .windows(4)
        .position(|w| w == [0xff, 0xfb, 0xa4, 0x44])
        .unwrap();
    wire[sync + 1] = 0xfd; // same object type, Layer II
    let mut live = Fmp4StreamDemuxEngine::new(Default::default());
    let mut out = Vec::new();
    let error = live.push_bytes(&wire, &mut out).unwrap_err();
    assert!(matches!(error, Mp4AdapterError::DecodeAudioSample(_)));
    assert!(matches!(
        yams_diagnostics::find_source::<Mp3Error>(&error),
        Some(Mp3Error::UnsupportedLayer(2))
    ));
    assert!(matches!(&out[..], [MediaFrame::Metadata { .. }]));
    assert_eq!(live.file_info().unwrap().audio_codec, None);

    let mut wire = mux(&input, false);
    let decoder = wire
        .windows(4)
        .position(|w| w == [4, 13, 0x6b, 0x15])
        .unwrap();
    wire[decoder + 2] = 0x69; // MPEG-2 OTI, but an MPEG-1 Layer III sample.
    assert!(matches!(
        Mp4Demuxer::open(Cursor::new(wire), Default::default()),
        Err(Mp4AdapterError::AudioConfigMismatch { codec: "MP3" })
    ));

    let input = frames(AudioCodecCommon::AC3, Bytes::from_static(AC3));
    let mut wire = mux(&input, false);
    let payload = wire.windows(4).position(|w| w == b"dac3").unwrap() + 4;
    wire[payload + 2] = 0; // #162 has a stale nominal bitrate, despite a correct layout.
    let mut demux = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
    demux.next_frame().unwrap();
    assert!(matches!(
        demux.next_frame().unwrap(),
        Some(MediaFrame::AudioConfig { config, .. })
            if matches!(*config, AudioConfig::Ac3(ac3) if ac3.bit_rate() == 96_000)
    ));
    let correction = demux.file_info().last_ac3_correction.unwrap();
    assert_eq!(Some(correction.track_id), demux.file_info().audio_track_id);
    assert_eq!(correction.actual_bps, 96_000);
    assert_ne!(correction.declared_bps, correction.actual_bps);
    wire[payload + 1] ^= 4; // flip lfeon
    assert!(matches!(
        Mp4Demuxer::open(Cursor::new(wire), Default::default()),
        Err(Mp4AdapterError::AudioConfigMismatch { codec: "AC3" })
    ));
}

#[test]
fn ac3_correction_is_reported_only_after_the_whole_mdat_commits() {
    let [config, first] = frames(AudioCodecCommon::AC3, Bytes::from_static(AC3));
    let mut second = first.clone();
    second.set_decode_timestamp_ns(32_000_000);
    let mut wire = mux(&[config, first, second], true);
    let dac3 = wire.windows(4).position(|w| w == b"dac3").unwrap() + 4;
    wire[dac3 + 2] = 0;
    let mut bad = wire.clone();
    let second = bad.windows(AC3.len()).rposition(|w| w == AC3).unwrap();
    bad[second] ^= 1;

    let mut live = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
    let mut out = vec![];
    assert!(live.push_bytes(&bad, &mut out).is_err());
    assert!(live.file_info().unwrap().last_ac3_correction.is_none());
    assert!(live.take_diagnostics().samples().is_empty());
    live.push_bytes(&wire, &mut out).unwrap();
    let warnings = live.take_diagnostics();
    assert_eq!(warnings.samples().len(), 1);
    assert_eq!(
        warnings.samples()[0].report.code(),
        "mp4.ac3_bitrate_corrected"
    );
    assert_eq!(warnings.samples()[0].count, 1);
    assert!(live.take_diagnostics().samples().is_empty());
}

#[test]
fn cmaf_checks_profile_before_emitting_or_accepting_initialization() {
    let input = frames(AudioCodecCommon::MP3, mp3(true));
    let mut cmaf = CmafSegmenter::new(Default::default()).unwrap();
    assert!(matches!(
        cmaf.push_frame(&input[0]),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    assert!(!cmaf.init_emitted());
    let mut live = Fmp4StreamMuxEngine::new_cmaf(Default::default()).unwrap();
    assert!(matches!(
        live.push_frame(&input[0]),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    assert!(!live.init_emitted());
    let wire = mux(&input, true);
    let mut reader = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
    let mut out = Vec::new();
    assert!(matches!(
        reader.push_bytes(&wire, &mut out),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    assert!(out.is_empty());
    assert!(reader.file_info().is_none());
    let mpeg25 = Mp3Config::try_new(MpegVersion::Mpeg25, 8_000, 1).unwrap();
    assert!(matches!(
        encode_audio_sample_entry(1, &AudioConfig::Mp3(mpeg25)),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
}

#[test]
fn cmaf_accepts_ac3_but_rejects_an_unselected_mpeg_audio_track() {
    let input = frames(AudioCodecCommon::AC3, Bytes::from_static(AC3));
    let mut segmenter = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: false,
        ..Default::default()
    })
    .unwrap();
    let mut events = Vec::new();
    for frame in &input {
        events.extend(segmenter.push_frame(frame).unwrap());
    }
    events.extend(segmenter.finish().unwrap());
    let CmafEvent::Init(init) = &events[0] else {
        panic!("missing AC-3 init")
    };
    assert_eq!(init.codecs_attr().as_deref(), Some("ac-3"));
    assert!(matches!(
        init.audio_config.as_deref(),
        Some(AudioConfig::Ac3(cfg)) if cfg.channels() == 6
    ));
    let mut reader = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
    let mut out = Vec::new();
    reader.push_bytes(&init.bytes, &mut out).unwrap();
    for event in &events {
        if let CmafEvent::Part(part) = event {
            reader.push_bytes(&part.bytes, &mut out).unwrap();
        }
    }
    reader.finish_eof().unwrap();
    assert!(matches!(out.last(), Some(MediaFrame::Audio { payload, .. }) if payload == AC3));

    let (_, moov) = extract_top_level_boxes(&init.bytes).pop().unwrap();
    let mut mixed = init.bytes[..init.bytes.len() - moov.len() - 8].to_vec();
    let mut movie = MovieBox::decode_exact(moov).unwrap();
    let mut other = movie.tracks[0].clone();
    other.tkhd.track_id += 1;
    let codec = AudioConfig::from_inband_frame(AudioCodecCommon::MP3, mp3(true)).unwrap();
    other.mdia.minf.stbl.stsd.entries[0] = encode_audio_sample_entry(0, &codec).unwrap().0;
    movie.tracks.push(other);
    mixed.extend(encode_box(FourCC::MOOV, &movie).unwrap());
    let mut reader = Fmp4StreamDemuxEngine::new_cmaf(Default::default());
    out.clear();
    assert!(matches!(
        reader.push_bytes(&mixed, &mut out),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    assert!(out.is_empty());
    assert!(reader.file_info().is_none());
}

#[test]
fn rejected_mp3_packet_does_not_mutate_mux_state() {
    let [config, sample] = frames(AudioCodecCommon::MP3, mp3(true));
    let [_, wrong] = frames(AudioCodecCommon::MP3, mp3(false));
    let mut file = Mp4Muxer::new(Cursor::new(Vec::new()));
    let mut stream = Fmp4StreamMuxEngine::new(Default::default()).unwrap();
    file.write_frame(&config).unwrap();
    stream.push_frame(&config).unwrap();
    for result in [
        file.write_frame(&wrong),
        stream.push_frame(&wrong).map(drop),
    ] {
        assert!(matches!(
            result,
            Err(Mp4AdapterError::AudioConfigMismatch { codec: "MP3" })
        ));
    }
    assert!(!stream.init_emitted());
    file.write_frame(&sample).unwrap();
    stream.push_frame(&sample).unwrap();
    stream.finish_eof().unwrap();
    assert_eq!(file.finish().unwrap().audio_frames, 1);
    assert_eq!(stream.stats().audio_frames, 1);
}
