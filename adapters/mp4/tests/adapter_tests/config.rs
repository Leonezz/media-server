use super::*;

fn unsupported_video_samples() -> [MediaFrame; 2] {
    use codec_common::video::reader::parse_to_nal_units;
    let vtm = include_bytes!("../../../../analyzer/inputs/tests/vtm.vvc");
    let ivf = include_bytes!("../../../../analyzer/inputs/tests/svt-av2.ivf");
    // First complete VTM picture and the first IVF temporal unit.
    [
        (VideoCodecCommon::VVC, &vtm[..364]),
        (VideoCodecCommon::AV2, &ivf[44..286]),
    ]
    .map(|(codec, bytes)| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            codec,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(0),
        ),
        payload: parse_to_nal_units(bytes, codec, None).unwrap(),
    })
}

#[test]
fn muxers_reject_vvc_and_av2_before_video_config_without_pinning_the_track() {
    use mp4_adapter::errors::Mp4AdapterError;
    let unsupported = unsupported_video_samples();
    let valid = build_h264_and_opus_test_frames();
    let exercise = |push: &mut dyn FnMut(&MediaFrame) -> Result<(), Mp4AdapterError>| {
        for frame in &unsupported {
            let mut disguised = frame.clone();
            let MediaFrame::Video { frame_info, .. } = &mut disguised else {
                unreachable!()
            };
            frame_info.codec_id = VideoCodecCommon::AVC;
            for bad in [frame, &disguised] {
                assert!(matches!(
                    push(bad),
                    Err(Mp4AdapterError::UnsupportedCodec(_))
                ));
            }
        }
        for frame in &valid {
            push(frame).unwrap();
        }
    };
    let mut file = Mp4Muxer::new(Cursor::new(Vec::new()));
    exercise(&mut |f| file.write_frame(f));
    let mut fmp4 = Fmp4Muxer::new(Vec::new(), Default::default());
    exercise(&mut |f| fmp4.write_frame(f));
    let mut live = Fmp4StreamMuxEngine::new(Default::default()).unwrap();
    exercise(&mut |f| live.push_frame(f).map(drop));
    live.finish_eof().unwrap();
    let mut ingest = Fmp4StreamMuxEngine::new_cmaf(Default::default()).unwrap();
    exercise(&mut |f| ingest.push_frame(f).map(drop));
    ingest.finish_eof().unwrap();
    let mut cmaf = CmafSegmenter::new(Default::default()).unwrap();
    exercise(&mut |f| cmaf.push_frame(f).map(drop));
    cmaf.finish().unwrap();
    for stats in [
        file.finish().unwrap(),
        fmp4.finish().unwrap(),
        live.stats(),
        ingest.stats(),
        cmaf.stats(),
    ] {
        assert_eq!((stats.video_frames, stats.audio_frames), (4, 4));
    }
}

#[test]
fn fragment_mux_ignores_disabled_video_other_layers_and_supported_samples_awaiting_config() {
    let mut audio = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: false,
        ..Default::default()
    })
    .unwrap();
    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: false,
        ..Default::default()
    })
    .unwrap();
    let mut video = Fmp4StreamMuxEngine::new(Default::default()).unwrap();
    let valid = build_h264_and_opus_test_frames();
    assert!(!video.push_frame_traced(&valid[2]).unwrap().accepted);
    assert!(video.push_frame_traced(&valid[0]).unwrap().accepted);
    for sample in unsupported_video_samples() {
        assert!(!audio.push_frame_traced(&sample).unwrap().accepted);
        assert!(cmaf.push_frame(&sample).unwrap().is_empty());
        let sample = sample.with_video_layer(Some("other".into()));
        assert!(!video.push_frame_traced(&sample).unwrap().accepted);
    }
    assert_eq!(video.pending_samples(), 0);
    for frame in [&valid[1], &valid[3]] {
        assert!(audio.push_frame_traced(frame).unwrap().accepted);
        cmaf.push_frame(frame).unwrap();
    }
    audio.finish_eof().unwrap();
    cmaf.finish().unwrap();
    for stats in [audio.stats(), cmaf.stats()] {
        assert_eq!((stats.video_frames, stats.audio_frames), (0, 1));
    }
}

#[test]
fn assigned_extended_audio_object_keeps_its_codec_identity_without_a_decoder() {
    use mp4_adapter::{
        errors::Mp4AdapterError,
        track::{decode_sample_entry, rfc6381_codec_string},
    };
    use mp4_formats::{boxes::AudioSampleEntryHeader, descriptors::EsdsBox};

    let entry = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(
            1,
            Bytes::from_static(&[0xf9, 0x46, 0x40]),
            0,
        ),
        btrt: None,
        chnl: None,
    };
    assert_eq!(rfc6381_codec_string(&entry).as_deref(), Some("mp4a.40.42"));
    assert!(matches!(
        decode_sample_entry(&entry),
        Err(Mp4AdapterError::UnsupportedAudioObjectType { aot: 42 })
    ));
}

#[test]
fn audio_clip_priming_has_one_owner_and_invalid_edits_leave_the_header_intact() {
    use codec_common::audio::AudioPresentation;
    use mp4_adapter::{
        errors::Mp4AdapterError,
        track::{apply_audio_presentation, audio_config_presentation, encode_audio_sample_entry},
    };

    let trim = |skip_samples| AudioPresentation {
        skip_samples,
        play_samples: None,
    };
    let mut config = AudioConfig::Opus(OpusConfig {
        pre_skip: 312,
        ..Default::default()
    });
    assert_eq!(audio_config_presentation(&config), Some(trim(312)));
    let bounded = AudioPresentation {
        skip_samples: 5,
        play_samples: std::num::NonZeroU64::new(720),
    };
    for edit in [trim(65_536), bounded] {
        assert!(matches!(
            apply_audio_presentation(&mut config, Some(edit)),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));
        assert_eq!(audio_config_presentation(&config), Some(trim(312)));
    }
    for (edit, expected) in [(Some(trim(37)), 37), (None, 0)] {
        assert_eq!(apply_audio_presentation(&mut config, edit).unwrap(), None);
        let (SampleEntry::Opus { dops, .. }, _) = encode_audio_sample_entry(1, &config).unwrap()
        else {
            panic!("missing Opus sample description")
        };
        assert_eq!(
            OpusSpecificBox::decode_exact(dops).unwrap().pre_skip,
            expected
        );
        assert_eq!(audio_config_presentation(&config), edit);
    }
    let MediaFrame::AudioConfig { mut config, .. } = aac_config() else {
        unreachable!()
    };
    assert_eq!(audio_config_presentation(&config), None);
    assert_eq!(
        apply_audio_presentation(&mut config, Some(bounded)).unwrap(),
        Some(bounded)
    );
}

#[test]
fn nalu_4byte_normalization_and_parameter_set_validation_across_all_muxers() {
    use codec_common::video::H264VideoConfig;
    use mp4_adapter::track::encode_video_sample_entry;

    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();

    // Build a >255-byte IDR NALU (512 bytes) that would overflow 1-byte NALU length prefixes!
    let mut large_idr_bytes = vec![0x65u8; 512];
    large_idr_bytes[1] = 0x88;
    large_idr_bytes[2] = 0x84;
    let large_idr = NalUnit::decode_exact(Bytes::from(large_idr_bytes.clone())).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    for len_minus_one in [0u8, 1u8] {
        let mut avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
        avcc.length_size_minus_one = len_minus_one;
        let vcfg = VideoConfig::from(avcc);

        let (entry, _, _, nalu_len) = encode_video_sample_entry(&vcfg).unwrap();
        assert_eq!(nalu_len, Some(4));
        if let SampleEntry::Avc { avcc: raw_avcc, .. } = &entry {
            let parsed = AvcDecoderConfigurationRecord::decode_exact(raw_avcc.clone()).unwrap();
            assert_eq!(parsed.length_size_minus_one, 3);
        } else {
            panic!("expected Avc sample entry");
        }

        let pre_cfg_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![large_idr.clone()],
            },
        };
        let cfg_frame = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg.clone()),
            layer_id: None,
        };
        let post_cfg_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(33_333_333),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe.clone()],
            },
        };

        // 1. Mp4Muxer (including pre-config buffered frame!)
        let mut mp4_cur = Cursor::new(Vec::new());
        let mut mp4_mux = Mp4Muxer::new(&mut mp4_cur);
        mp4_mux.write_frame(&pre_cfg_frame).unwrap();
        mp4_mux.write_frame(&cfg_frame).unwrap();
        mp4_mux.write_frame(&post_cfg_frame).unwrap();
        mp4_mux.finish().unwrap();

        let mp4_bytes = mp4_cur.into_inner();
        let boxes = extract_top_level_boxes(&mp4_bytes);
        let (_, mdat_payload) = boxes.iter().find(|(t, _)| *t == FourCC::MDAT).unwrap();
        assert_eq!(&mdat_payload[..4], &512u32.to_be_bytes());
        assert_eq!(&mdat_payload[4..516], &large_idr_bytes[..]);

        let mut demux =
            Mp4Demuxer::open(Cursor::new(mp4_bytes), Mp4DemuxConfig::default()).unwrap();
        let mut decoded_video_sizes = Vec::new();
        while let Some(f) = demux.next_frame().unwrap() {
            if let MediaFrame::Video {
                payload: VideoFrameUnit::H264 { nal_units },
                ..
            } = f
            {
                decoded_video_sizes.push(nal_units[0].encoded_len());
            }
        }
        assert_eq!(decoded_video_sizes, vec![512, TEST_NON_IDR_NALU.len()]);

        // 2. Fmp4Muxer, Fmp4StreamMuxEngine, and CmafSegmenter
        let mut fmp4_out = Vec::new();
        let mut fmp4_mux = Fmp4Muxer::new(&mut fmp4_out, Fmp4MuxConfig::default());
        fmp4_mux.write_frame(&cfg_frame).unwrap();
        fmp4_mux.write_frame(&pre_cfg_frame).unwrap();
        fmp4_mux.write_frame(&post_cfg_frame).unwrap();
        fmp4_mux.finish().unwrap();
        let fmp4_boxes = extract_top_level_boxes(&fmp4_out);
        let (_, fmp4_mdat) = fmp4_boxes.iter().find(|(t, _)| *t == FourCC::MDAT).unwrap();
        assert_eq!(&fmp4_mdat[..4], &512u32.to_be_bytes());

        let mut live_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        live_mux.push_frame(&cfg_frame).unwrap();
        assert!(live_mux.push_frame(&pre_cfg_frame).unwrap().is_none());
        let live_chunk = live_mux.finish_eof().unwrap().unwrap();
        let live_boxes = extract_top_level_boxes(&live_chunk);
        let (_, live_mdat) = live_boxes.iter().find(|(t, _)| *t == FourCC::MDAT).unwrap();
        assert_eq!(&live_mdat[..4], &512u32.to_be_bytes());

        let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let mut cmaf_events = cmaf.push_frame(&cfg_frame).unwrap();
        cmaf_events.extend(cmaf.push_frame(&pre_cfg_frame).unwrap());
        cmaf_events.extend(cmaf.finish().unwrap());
        let part = cmaf_events
            .iter()
            .find_map(|e| match e {
                CmafEvent::Part(p) => Some(p),
                _ => None,
            })
            .unwrap();
        let part_boxes = extract_top_level_boxes(&part.raw_moof_mdat);
        let (_, part_mdat) = part_boxes.iter().find(|(t, _)| *t == FourCC::MDAT).unwrap();
        assert_eq!(&part_mdat[..4], &512u32.to_be_bytes());
    }

    // HEVC 1-byte hvcC normalized to 4-byte hvcC
    let mut hvcc = HevcDecoderConfigurationRecord::decode_exact(hvcc_bytes()).unwrap();
    hvcc.length_size = HevcNaluLengthSize::OneByte;
    let hevc_cfg = VideoConfig::try_from(hvcc).unwrap();
    let (hevc_entry, _, _, hevc_nalu_len) = encode_video_sample_entry(&hevc_cfg).unwrap();
    assert_eq!(hevc_nalu_len, Some(4));
    if let SampleEntry::Hevc { hvcc: raw_hvcc, .. } = hevc_entry {
        let parsed = HevcDecoderConfigurationRecord::decode_exact(raw_hvcc).unwrap();
        assert_eq!(parsed.length_size, HevcNaluLengthSize::FourBytes);
    } else {
        panic!("expected Hevc sample entry");
    }

    let VideoConfig::Hevc(mut parsed) = hevc_cfg else {
        unreachable!()
    };
    parsed.hvcc = None;
    let (_, _, _, width) = encode_video_sample_entry(&VideoConfig::Hevc(parsed.clone())).unwrap();
    assert_eq!(width, Some(4));
    parsed.pps = None;
    assert!(encode_video_sample_entry(&VideoConfig::Hevc(parsed)).is_err());

    // Parameter-set validation rejects mismatched PPS -> SPS ID
    let mut bad_pps = pps.clone();
    bad_pps.seq_parameter_set_id = sps.seq_parameter_set_id + 1;
    let bad_cfg = VideoConfig::from(H264VideoConfig {
        sps: Some(sps),
        pps: Some(bad_pps),
        sps_ext: None,
        avc_decoder_configuration_record: None,
    });
    assert!(encode_video_sample_entry(&bad_cfg).is_err());
}

#[test]
fn midstream_codec_reconfig_and_rfc6381_regressions() {
    use mp4_formats::descriptors::ObjectTypeIndication;

    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();

    let mut avcc_1b = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
    avcc_1b.length_size_minus_one = 0;
    let vcfg_1b = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(avcc_1b)),
        layer_id: None,
    };
    let avcc_4b = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
    let vcfg_4b_equiv = MediaFrame::VideoConfig {
        timestamp_nano: 33_333_333,
        config: Box::new(VideoConfig::from(avcc_4b)),
        layer_id: None,
    };

    let mut sps_new = sps.clone();
    sps_new.level_idc = sps.level_idc + 1;
    let avcc_incompat = AvcDecoderConfigurationRecord::try_from((&sps_new, &pps)).unwrap();
    let vcfg_incompat = MediaFrame::VideoConfig {
        timestamp_nano: 66_666_667,
        config: Box::new(VideoConfig::from(avcc_incompat)),
        layer_id: None,
    };

    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let mk_video = |ts| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(ts),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![idr.clone()],
        },
    };

    // 1. Mp4Muxer: ignores byte-equivalent config (after 4-byte normalization) and adds stsd[1] + stsc[1] on new SPS!
    let mut mp4_cur = Cursor::new(Vec::new());
    let mut mp4_mux = Mp4Muxer::new(&mut mp4_cur);
    mp4_mux.write_frame(&vcfg_1b).unwrap();
    mp4_mux.write_frame(&mk_video(0)).unwrap();
    mp4_mux.write_frame(&vcfg_4b_equiv).unwrap();
    mp4_mux.write_frame(&mk_video(33_333_333)).unwrap();
    mp4_mux.write_frame(&vcfg_incompat).unwrap();
    mp4_mux.write_frame(&mk_video(66_666_667)).unwrap();
    mp4_mux.finish().unwrap();

    let mp4_boxes = extract_top_level_boxes(&mp4_cur.into_inner());
    let (_, moov_raw) = mp4_boxes.iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
    let moov = MovieBox::decode_exact(moov_raw.clone()).unwrap();
    let stbl = &moov.tracks[0].mdia.minf.stbl;
    assert_eq!(stbl.stsd.entries.len(), 2);
    assert_eq!(stbl.stsc.entries.len(), 2);
    assert_eq!(stbl.stsc.entries[0].first_chunk.get(), 1);
    assert_eq!(stbl.stsc.entries[0].sample_description_index.get(), 1);
    assert_eq!(stbl.stsc.entries[1].first_chunk.get(), 3);
    assert_eq!(stbl.stsc.entries[1].sample_description_index.get(), 2);

    // 2. Fmp4Muxer, Fmp4StreamMuxEngine, and CmafSegmenter: ignore equivalent duplicate, error on incompatible!
    let mut fmp4_out = Vec::new();
    let mut fmp4_mux = Fmp4Muxer::new(&mut fmp4_out, Fmp4MuxConfig::default());
    fmp4_mux.write_frame(&vcfg_1b).unwrap();
    fmp4_mux.write_frame(&mk_video(0)).unwrap();
    fmp4_mux.write_frame(&mk_video(33_333_333)).unwrap(); // flushes init + frag 1
    fmp4_mux.write_frame(&vcfg_4b_equiv).unwrap(); // equivalent duplicate OK!
    assert!(fmp4_mux.write_frame(&vcfg_incompat).is_err());

    let mut live_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    live_mux.push_frame(&vcfg_1b).unwrap();
    live_mux.push_frame(&mk_video(0)).unwrap();
    live_mux.push_frame(&vcfg_4b_equiv).unwrap();
    assert!(matches!(
        live_mux.push_frame(&vcfg_incompat),
        Err(mp4_adapter::errors::Mp4AdapterError::VideoConfigurationChanged)
    ));

    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    cmaf.push_frame(&vcfg_1b).unwrap();
    cmaf.push_frame(&mk_video(0)).unwrap();
    cmaf.push_frame(&vcfg_4b_equiv).unwrap();
    assert!(cmaf.push_frame(&vcfg_incompat).is_err());

    // 3. RFC 6381 strings: HEVC all-zero constraint bytes stripped, VP8 full string, MP4A non-0x40 OTI
    let mut hvcc_zero_constraints = hvcc_bytes().to_vec();
    hvcc_zero_constraints[6..12].fill(0);
    let hevc_zero = SampleEntry::Hevc {
        kind: HevcSampleEntryKind::Hvc1,
        visual: VisualSampleEntryHeader::new(640, 360),
        hvcc: Bytes::from(hvcc_zero_constraints.clone()),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let hevc_zero_str = rfc6381_codec_string(&hevc_zero).unwrap();
    assert!(
        !hevc_zero_str.ends_with(".00"),
        "HEVC must strip all trailing zero constraint bytes, got {hevc_zero_str}"
    );

    hvcc_zero_constraints[6] = 0xB0;
    let hevc_b0 = SampleEntry::Hevc {
        kind: HevcSampleEntryKind::Hvc1,
        visual: VisualSampleEntryHeader::new(640, 360),
        hvcc: Bytes::from(hvcc_zero_constraints),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert!(rfc6381_codec_string(&hevc_b0).unwrap().ends_with(".B0"));

    let vp8 = SampleEntry::Vp8 {
        visual: VisualSampleEntryHeader::new(640, 360),
        vpcc: Bytes::from_static(&[1, 0, 0, 0, 0, 10, 0x80, 1, 1, 1, 0, 0]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert_eq!(
        rfc6381_codec_string(&vp8).as_deref(),
        Some("vp08.00.10.08.00.01.01.01.00")
    );

    let mp3_esds = EsdsBox::from_mpeg_audio(ObjectTypeIndication::Mpeg1Audio, 128_000).unwrap();
    let mp3_entry = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 44_100),
        esds: mp3_esds,
        btrt: None,
        chnl: None,
    };
    assert_eq!(rfc6381_codec_string(&mp3_entry).as_deref(), Some("mp4a.6b"));
}

#[test]
fn fmp4_track_plan_late_audio_late_video_and_pre_init_config_update() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();

    let mk_video_idr = |ts_ns: u64| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(ts_ns),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![idr.clone()],
        },
    };
    let mk_opus_audio = |ts_ns: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ns,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
    };

    // 1. Late audio samples in Fmp4Muxer: VideoConfig + AudioConfig -> 2 video IDRs (forced cut)
    //    -> 4 Opus audio frames -> finish() -> demux verifies BOTH tracks and 2 video + 4 audio frames!
    let mut out_late_audio = Vec::new();
    let mut mux_late_audio = Fmp4Muxer::new(
        &mut out_late_audio,
        Fmp4MuxConfig {
            max_fragment_duration_ns: 33_333_333,
            ..Default::default()
        },
    );
    mux_late_audio.write_frame(&vcfg).unwrap();
    mux_late_audio.write_frame(&acfg).unwrap();
    mux_late_audio.write_frame(&mk_video_idr(0)).unwrap();
    mux_late_audio
        .write_frame(&mk_video_idr(33_333_333))
        .unwrap(); // triggers flush_fragment #1 before any audio sample arrives!
    for i in 0..4u64 {
        mux_late_audio
            .write_frame(&mk_opus_audio(60_000_000 + i * 20_000_000))
            .unwrap();
    }
    let stats_late_audio = mux_late_audio.finish().unwrap();
    assert!(stats_late_audio.fragments_written > 1);
    assert_eq!(stats_late_audio.video_frames, 2);
    assert_eq!(stats_late_audio.audio_frames, 4);

    let mut demux1 = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded1 = Vec::new();
    demux1.push_bytes(&out_late_audio, &mut decoded1).unwrap();
    demux1.finish_eof().unwrap();
    let info1 = demux1.file_info().unwrap();
    assert_eq!(info1.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info1.audio_codec, Some(AudioCodecCommon::OPUS));
    assert_eq!(
        decoded1
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        2
    );
    assert_eq!(
        decoded1
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .count(),
        4
    );

    // 2. Late video samples in Fmp4Muxer: VideoConfig + AudioConfig -> audio frames exceeding fragment
    //    threshold -> video IDR -> finish() -> demux verifies BOTH tracks and all frames!
    let mut out_late_video = Vec::new();
    let mut mux_late_video = Fmp4Muxer::new(
        &mut out_late_video,
        Fmp4MuxConfig {
            fragment_duration_ns: Some(40_000_000),
            max_fragment_duration_ns: 60_000_000,
            max_fragment_bytes: 12,
        },
    );
    mux_late_video.write_frame(&vcfg).unwrap();
    mux_late_video.write_frame(&acfg).unwrap();
    for i in 0..5u64 {
        mux_late_video
            .write_frame(&mk_opus_audio(i * 20_000_000))
            .unwrap();
    }
    mux_late_video
        .write_frame(&mk_video_idr(100_000_000))
        .unwrap();
    let stats_late_video = mux_late_video.finish().unwrap();
    assert_eq!(stats_late_video.video_frames, 1);
    assert_eq!(stats_late_video.audio_frames, 5);

    let mut demux2 = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded2 = Vec::new();
    demux2.push_bytes(&out_late_video, &mut decoded2).unwrap();
    demux2.finish_eof().unwrap();
    let info2 = demux2.file_info().unwrap();
    assert_eq!(info2.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info2.audio_codec, Some(AudioCodecCommon::OPUS));
    assert_eq!(
        decoded2
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        1
    );
    assert_eq!(
        decoded2
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .count(),
        5
    );

    // A selected RTP audio track may not have produced its configuration
    // record when multiple video keyframes have already arrived.
    let mut delayed = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut delayed, Fmp4MuxConfig::default()).with_expected_audio();
    mux.write_frame(&vcfg).unwrap();
    for n in 0..=5 {
        mux.write_frame(&mk_video_idr(n * 1_000_000_000)).unwrap();
    }
    mux.write_frame(&acfg).unwrap();
    mux.write_frame(&mk_opus_audio(5_320_000_000)).unwrap();
    mux.write_frame(&mk_video_idr(6_000_000_000)).unwrap();
    let stats = mux.finish().unwrap();
    assert_eq!((stats.video_frames, stats.audio_frames), (7, 1));
    assert_eq!(stats.fragments_written, 2);
    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded = Vec::new();
    demux.push_bytes(&delayed, &mut decoded).unwrap();
    demux.finish_eof().unwrap();
    let audio = decoded
        .iter()
        .find(|f| matches!(f, MediaFrame::Audio { .. }))
        .unwrap();
    assert_eq!(audio.get_presentation_timestamp_ns(), 5_320_000_000);

    // A negotiated but silent track must not disable a hard cut.
    for config in [
        Fmp4MuxConfig {
            max_fragment_duration_ns: 40_000_000,
            ..Default::default()
        },
        Fmp4MuxConfig {
            max_fragment_bytes: TEST_IDR_NALU.len() + 4,
            ..Default::default()
        },
    ] {
        let mut out = Vec::new();
        let mut mux = Fmp4Muxer::new(&mut out, config).with_expected_audio();
        mux.write_frame(&vcfg).unwrap();
        mux.write_frame(&mk_video_idr(0)).unwrap();
        mux.write_frame(&mk_video_idr(40_000_000)).unwrap();
        assert!(matches!(
            mux.write_frame(&acfg),
            Err(mp4_adapter::errors::Mp4AdapterError::AudioConfigurationChanged)
        ));
        assert_eq!(mux.finish().unwrap().fragments_written, 2);
    }

    // 3. Uninitialized track arriving AFTER init_written in Fmp4Muxer must return an explicit Err.
    let mut out_uninit = Vec::new();
    let mut mux_uninit = Fmp4Muxer::new(&mut out_uninit, Fmp4MuxConfig::default());
    mux_uninit.write_frame(&vcfg).unwrap();
    mux_uninit.write_frame(&mk_video_idr(0)).unwrap();
    mux_uninit.write_frame(&mk_video_idr(33_333_333)).unwrap(); // writes video-only init
    assert!(matches!(
        mux_uninit.write_frame(&acfg),
        Err(mp4_adapter::errors::Mp4AdapterError::AudioConfigurationChanged)
    ));
    assert!(mux_uninit.write_frame(&mk_opus_audio(40_000_000)).is_err());

    // 4. Pre-init VideoConfig update before init / samples are committed succeeds across Fmp4Muxer,
    //    Fmp4StreamMuxEngine, and CmafSegmenter!
    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();
    let mut sps_updated = sps.clone();
    sps_updated.level_idc = sps.level_idc + 1;
    let updated_avcc = AvcDecoderConfigurationRecord::try_from((&sps_updated, &pps)).unwrap();
    let vcfg_updated = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(updated_avcc)),
        layer_id: None,
    };

    let mut pre_fmp4_out = Vec::new();
    let mut pre_fmp4 = Fmp4Muxer::new(&mut pre_fmp4_out, Fmp4MuxConfig::default());
    pre_fmp4.write_frame(&vcfg).unwrap();
    pre_fmp4.write_frame(&vcfg_updated).unwrap();
    pre_fmp4.write_frame(&mk_video_idr(0)).unwrap();
    assert_eq!(pre_fmp4.finish().unwrap().video_frames, 1);

    let mut pre_live = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    assert!(pre_live.push_frame_traced(&vcfg).unwrap().accepted);
    assert!(pre_live.push_frame_traced(&vcfg_updated).unwrap().accepted);
    assert!(pre_live.push_frame(&mk_video_idr(0)).unwrap().is_none());
    assert!(pre_live.poll_timeout().unwrap().is_some());

    let mut pre_cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    pre_cmaf.push_frame(&vcfg).unwrap();
    pre_cmaf.push_frame(&vcfg_updated).unwrap();
    pre_cmaf.push_frame(&mk_video_idr(0)).unwrap();
    let cmaf_tail = pre_cmaf.finish().unwrap();
    assert!(cmaf_tail.iter().any(|e| matches!(e, CmafEvent::Segment(_))));

    // 5. Fmp4StreamMuxEngine and CmafSegmenter: when both configs are present, BOTH tracks are included
    //    in moov/mvex even when fragment #1 / part #0 only has samples for one track!
    let mut live_dual = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        ..Default::default()
    })
    .unwrap();
    let mut live_dual_bytes = Vec::new();
    live_dual.push_frame(&vcfg).unwrap();
    live_dual.push_frame(&acfg).unwrap();
    if let Some(b) = live_dual.push_frame(&mk_video_idr(0)).unwrap() {
        live_dual_bytes.extend_from_slice(&b);
    }
    for i in 0..4u64 {
        if let Some(b) = live_dual
            .push_frame(&mk_opus_audio(40_000_000 + i * 20_000_000))
            .unwrap()
        {
            live_dual_bytes.extend_from_slice(&b);
        }
    }
    if let Some(b) = live_dual.finish_eof().unwrap() {
        live_dual_bytes.extend_from_slice(&b);
    }
    let mut demux_dual = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded_dual = Vec::new();
    demux_dual
        .push_bytes(&live_dual_bytes, &mut decoded_dual)
        .unwrap();
    demux_dual.finish_eof().unwrap();
    assert_eq!(
        decoded_dual
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        1
    );
    assert_eq!(
        decoded_dual
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .count(),
        4
    );

    // Pre-init conflicting config AFTER a sample was already buffered under the old config must error.
    let mut conflict_pre_init = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        ..Default::default()
    })
    .unwrap();
    conflict_pre_init.push_frame(&vcfg).unwrap();
    conflict_pre_init.push_frame(&mk_video_idr(0)).unwrap(); // buffered while waiting for AudioConfig
    assert!(!conflict_pre_init.init_emitted());
    assert!(conflict_pre_init.push_frame(&vcfg_updated).is_err());
}

#[test]
fn mp4_never_silently_drops_samples_waiting_for_configuration() {
    use mp4_adapter::errors::Mp4AdapterError;

    let frames = build_h264_and_opus_test_frames();
    for (index, limit) in [(2, 128), (3, 256)] {
        let mut mp4 = Mp4Muxer::new(Cursor::new(Vec::new()));
        for _ in 0..limit {
            mp4.write_frame(&frames[index]).unwrap();
        }
        assert!(mp4.write_frame(&frames[index]).is_err());
    }
    let mut mp4 = Mp4Muxer::new(Cursor::new(Vec::new()));
    for index in [0, 2, 3] {
        mp4.write_frame(&frames[index]).unwrap();
    }
    assert!(matches!(
        mp4.finish(),
        Err(Mp4AdapterError::MissingTrackConfiguration { kind: "audio" })
    ));
    for (configured, first, orphan, expected) in [(0, 2, 3, "audio"), (1, 3, 2, "video")] {
        let mut out = Vec::new();
        let mut fmp4 = Fmp4Muxer::new(&mut out, Fmp4MuxConfig::default());
        fmp4.write_frame(&frames[configured]).unwrap();
        fmp4.write_frame(&frames[first]).unwrap();
        assert!(matches!(
            fmp4.write_frame(&frames[orphan]),
            Err(Mp4AdapterError::MissingTrackConfiguration { kind }) if kind == expected
        ));
        assert!(out.is_empty());
    }
}

#[test]
fn vp_configuration_and_declaration_share_one_validated_record() {
    use mp4_adapter::track::{DecodedTrackConfig, decode_sample_entry, encode_video_sample_entry};

    let entry = |vpcc| SampleEntry::Vp9 {
        visual: VisualSampleEntryHeader::new(640, 360),
        vpcc,
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let full = Bytes::from_static(&[1, 0, 0, 0, 0, 31, 0x80, 1, 1, 1, 0, 0]);
    for input in [full.slice(4..), full.clone()] {
        let source = entry(input);
        assert_eq!(
            rfc6381_codec_string(&source).as_deref(),
            Some("vp09.00.31.08.00.01.01.01.00")
        );
        let DecodedTrackConfig::Video { config, .. } = decode_sample_entry(&source).unwrap() else {
            panic!("expected video");
        };
        let (SampleEntry::Vp9 { vpcc, .. }, ..) = encode_video_sample_entry(&config).unwrap()
        else {
            panic!("expected vp09");
        };
        assert_eq!(vpcc, full);
    }
    for invalid in [
        full.slice(..7),
        Bytes::from_static(&[0, 9, 0x82, 1, 1, 1, 0, 0]),
        Bytes::from_static(&[1, 0, 0, 0, 0, 31, 0xa0, 1, 1, 1, 0, 0]),
        Bytes::from_static(&[0, 31, 0x84, 1, 1, 1, 0, 0]),
        Bytes::from_static(&[0, 31, 0x80, 1, 1, 0, 0, 0]),
    ] {
        let source = entry(invalid);
        assert!(decode_sample_entry(&source).is_err());
        assert!(rfc6381_codec_string(&source).is_none());
    }
}

#[test]
fn vp_undefined_level_survives_sample_entry_and_codec_string_roundtrip() {
    use mp4_adapter::track::{DecodedTrackConfig, decode_sample_entry, encode_video_sample_entry};
    let full = Bytes::from_static(&[1, 0, 0, 0, 0, 0, 0x82, 2, 2, 2, 0, 0]);
    for vpcc in [full.clone(), full.slice(4..)] {
        for (source, expected) in [
            (
                SampleEntry::Vp8 {
                    visual: VisualSampleEntryHeader::new(320, 192),
                    vpcc: vpcc.clone(),
                    pasp: None,
                    btrt: None,
                    visual_ext: VisualSampleExtensions::default(),
                },
                "vp08.00.00.08.01.02.02.02.00",
            ),
            (
                SampleEntry::Vp9 {
                    visual: VisualSampleEntryHeader::new(320, 192),
                    vpcc,
                    pasp: None,
                    btrt: None,
                    visual_ext: VisualSampleExtensions::default(),
                },
                "vp09.00.00.08.01.02.02.02.00",
            ),
        ] {
            assert_eq!(rfc6381_codec_string(&source).as_deref(), Some(expected));
            let DecodedTrackConfig::Video { config, .. } = decode_sample_entry(&source).unwrap()
            else {
                panic!("expected video");
            };
            assert_eq!(config.dimensions(), Some((320, 192)));
            let (encoded, ..) = encode_video_sample_entry(&config).unwrap();
            assert_eq!(rfc6381_codec_string(&encoded).as_deref(), Some(expected));
            match encoded {
                SampleEntry::Vp8 { vpcc, .. } | SampleEntry::Vp9 { vpcc, .. } => {
                    assert_eq!(vpcc, full)
                }
                _ => panic!("expected VP sample entry"),
            }
        }
    }
}

#[test]
fn vp9_profile_two_is_valid_only_under_its_own_sample_entry() {
    use codec_vp8::errors::Vp8CodecError;
    use mp4_adapter::{
        errors::Mp4AdapterError,
        track::{DecodedTrackConfig, decode_sample_entry, encode_video_sample_entry},
    };

    // FFmpeg vpcC for a 10-bit, 4:2:0 libvpx-vp9 stream. Profile 0 alone
    // cannot detect a swap of the VP8 and VP9 configuration validators.
    let full = Bytes::from_static(&[1, 0, 0, 0, 2, 10, 0xa2, 2, 2, 2, 0, 0]);
    for vpcc in [full.clone(), full.slice(4..)] {
        let vp9 = SampleEntry::Vp9 {
            visual: VisualSampleEntryHeader::new(192, 112),
            vpcc: vpcc.clone(),
            pasp: None,
            btrt: None,
            visual_ext: VisualSampleExtensions::default(),
        };
        assert_eq!(
            rfc6381_codec_string(&vp9).as_deref(),
            Some("vp09.02.10.10.01.02.02.02.00")
        );
        let DecodedTrackConfig::Video {
            codec: VideoCodecCommon::VP9,
            config,
            ..
        } = decode_sample_entry(&vp9).unwrap()
        else {
            panic!("expected VP9");
        };
        let (SampleEntry::Vp9 { vpcc: encoded, .. }, ..) =
            encode_video_sample_entry(&config).unwrap()
        else {
            panic!("expected vp09");
        };
        assert_eq!(encoded, full);

        let vp8 = SampleEntry::Vp8 {
            visual: VisualSampleEntryHeader::new(192, 112),
            vpcc,
            pasp: None,
            btrt: None,
            visual_ext: VisualSampleExtensions::default(),
        };
        assert_eq!(rfc6381_codec_string(&vp8), None);
        assert!(matches!(
            decode_sample_entry(&vp8),
            Err(Mp4AdapterError::Vp8(Vp8CodecError::IncompatibleVpcc {
                codec: "VP8",
                profile: 2,
                depth: 10,
                ..
            }))
        ));
    }
}

#[test]
fn vp8_invisible_samples_cannot_be_muxed_as_independent_mp4_samples() {
    let mut mp4 = Mp4Muxer::new(Cursor::new(Vec::new()));
    let mut sample = vp8_frame();
    let MediaFrame::Video {
        payload: VideoFrameUnit::Vp8 { frame },
        ..
    } = &mut sample
    else {
        unreachable!();
    };
    *frame = Bytes::from_static(&[0x21, 0, 0, 0x55]);
    assert!(mp4.write_frame(&sample).is_err());
    mp4.write_frame(&vp8_frame()).unwrap();
}

#[test]
fn unreferenced_descriptions_do_not_change_movie_dimensions_or_sample_indices() {
    use codec_common::video::Vp8VideoConfig;
    let header = |width| MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
            width: Some(width),
            height: Some(180),
            ..Default::default()
        })),
        layer_id: None,
    };
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    mux.write_frame(&header(640)).unwrap();
    mux.write_frame(&header(320)).unwrap();
    mux.write_frame(&vp8_frame()).unwrap();
    mux.write_frame(&header(960)).unwrap();
    mux.write_frame(&header(320)).unwrap();
    let mut next = vp8_frame();
    next.set_decode_timestamp_ms(60);
    next.set_presentation_timestamp_ms(60);
    mux.write_frame(&next).unwrap();
    mux.write_frame(&header(1280)).unwrap();
    mux.finish().unwrap();
    let boxes = extract_top_level_boxes(&out.into_inner());
    let (_, moov) = boxes.iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
    let movie = MovieBox::decode_exact(moov.clone()).unwrap();
    let track = &movie.tracks[0];
    assert_eq!(track.tkhd.width_px(), 320);
    let stbl = &track.mdia.minf.stbl;
    assert_eq!(stbl.stsd.entries.len(), 1);
    assert_eq!(stbl.stsc.entries.len(), 1);
    assert_eq!(stbl.stsc.entries[0].sample_description_index.get(), 1);
    assert_eq!(stbl.stsz.sample_count(), 2);
}

#[test]
fn vp8_container_sync_cannot_promote_an_inter_frame_to_a_restart_point() {
    use codec_common::video::Vp8VideoConfig;

    let mut output = Cursor::new(Vec::new());
    let mut muxer = Mp4Muxer::new(&mut output);
    muxer
        .write_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                width: Some(320),
                height: Some(180),
                ..Default::default()
            })),
            layer_id: None,
        })
        .unwrap();

    // The only sample is marked sync in the movie, but its VP8 tag
    // describes a displayed inter frame with a two-byte first partition.
    let mut sample = vp8_frame();
    let MediaFrame::Video {
        payload: VideoFrameUnit::Vp8 { frame },
        ..
    } = &mut sample
    else {
        unreachable!()
    };
    *frame = Bytes::from_static(&[0x51, 0, 0, 0x55, 0x66]);
    muxer.write_frame(&sample).unwrap();
    muxer.finish().unwrap();

    let mut demux =
        Mp4Demuxer::open(Cursor::new(output.into_inner()), Mp4DemuxConfig::default()).unwrap();
    assert!(matches!(
        demux.next_frame().unwrap(),
        Some(MediaFrame::Metadata { .. })
    ));
    assert!(matches!(
        demux.next_frame().unwrap(),
        Some(MediaFrame::VideoConfig { .. })
    ));
    let Some(MediaFrame::Video {
        frame_info,
        payload,
    }) = demux.next_frame().unwrap()
    else {
        panic!("missing inter frame");
    };
    assert_eq!(frame_info.frame_type, FrameType::CodedFrames);
    assert!(!payload.is_random_access());
    assert!(demux.next_frame().unwrap().is_none());
}

fn vp8_frame() -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(20_000_000),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[
                0x30, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00, 0x00,
            ]),
        },
    }
}

#[test]
fn muxers_reject_codec_changes_without_a_matching_configuration() {
    use mp4_adapter::errors::Mp4AdapterError;

    let frames = build_h264_and_opus_test_frames();
    let mut wrong_unit = vp8_frame();
    if let MediaFrame::Video { frame_info, .. } = &mut wrong_unit {
        frame_info.codec_id = VideoCodecCommon::AVC;
    }
    let exercise = |push: &mut dyn FnMut(&MediaFrame) -> Result<(), Mp4AdapterError>| {
        for frame in [
            &frames[0],
            &aac_config(),
            &frames[2],
            &aac_frame(0, ChannelLayout::Stereo),
        ] {
            push(frame).unwrap();
        }
        // Opus replaces AAC without an AudioConfig. Reject an AVC -> VP8 switch
        // and a VP8 unit incorrectly labelled AVC before they can flush a fragment.
        for frame in [&frames[4], &vp8_frame(), &wrong_unit] {
            assert!(matches!(
                push(frame),
                Err(Mp4AdapterError::UnsupportedCodec(_))
            ));
        }
        push(&frames[5]).unwrap();
        push(&aac_frame(21_333_333, ChannelLayout::Stereo)).unwrap();
    };
    let mut file = Mp4Muxer::new(Cursor::new(Vec::new()));
    exercise(&mut |f| file.write_frame(f));
    let mut fmp4 = Fmp4Muxer::new(Vec::new(), Fmp4MuxConfig::default());
    exercise(&mut |f| fmp4.write_frame(f));
    let mut live = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig::default()).unwrap();
    exercise(&mut |f| live.push_frame(f).map(drop));
    live.finish_eof().unwrap();
    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig::default()).unwrap();
    exercise(&mut |f| cmaf.push_frame(f).map(drop));
    cmaf.finish().unwrap();
    for stats in [
        file.finish().unwrap(),
        fmp4.finish().unwrap(),
        live.stats(),
        cmaf.stats(),
    ] {
        assert_eq!((stats.video_frames, stats.audio_frames), (2, 2));
    }
}

#[test]
fn pending_samples_only_drain_under_their_own_configuration() {
    use mp4_adapter::errors::Mp4AdapterError;
    let frames = build_h264_and_opus_test_frames();
    let hevc = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(
            VideoConfig::try_from(
                HevcDecoderConfigurationRecord::decode_exact(hvcc_bytes()).unwrap(),
            )
            .unwrap(),
        ),
        layer_id: None,
    };
    let mut file = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut file);
    let mut unsupported = frames[3].clone();
    if let MediaFrame::Audio { frame_info, .. } = &mut unsupported {
        frame_info.codec_id = AudioCodecCommon::G722;
    }
    assert!(matches!(
        mux.write_frame(&unsupported),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));
    mux.write_frame(&frames[2]).unwrap();
    mux.write_frame(&frames[3]).unwrap();
    let mut other_layer_config = frames[0].clone();
    let mut other_layer_sample = frames[2].clone();
    if let MediaFrame::VideoConfig { layer_id, .. } = &mut other_layer_config {
        *layer_id = Some("other".into());
    }
    if let MediaFrame::Video { frame_info, .. } = &mut other_layer_sample {
        frame_info.layer_id = Some("other".into());
    }
    for invalid in [
        &aac_config(),
        &hevc,
        &aac_frame(0, ChannelLayout::Stereo),
        &vp8_frame(),
        &other_layer_config,
        &other_layer_sample,
    ] {
        assert!(matches!(
            mux.write_frame(invalid),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
    }
    mux.write_frame(&frames[0]).unwrap();
    mux.write_frame(&frames[1]).unwrap();
    let stats = mux.finish().unwrap();
    assert_eq!((stats.video_frames, stats.audio_frames), (1, 1));
    let demux = Mp4Demuxer::open(file, Mp4DemuxConfig::default()).unwrap();
    assert_eq!(demux.file_info().audio_codec, Some(AudioCodecCommon::OPUS));
    assert_eq!(demux.file_info().video_codec, Some(VideoCodecCommon::AVC));
}
