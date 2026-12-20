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
    wire[payload + 1] ^= 4; // flip lfeon
    assert!(matches!(
        Mp4Demuxer::open(Cursor::new(wire), Default::default()),
        Err(Mp4AdapterError::AudioConfigMismatch { codec: "AC3" })
    ));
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
