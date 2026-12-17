use super::*;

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
    let hevc_cfg = VideoConfig::from(hvcc);
    let (hevc_entry, _, _, hevc_nalu_len) = encode_video_sample_entry(&hevc_cfg).unwrap();
    assert_eq!(hevc_nalu_len, Some(4));
    if let SampleEntry::Hevc { hvcc: raw_hvcc, .. } = hevc_entry {
        let parsed = HevcDecoderConfigurationRecord::decode_exact(raw_hvcc).unwrap();
        assert_eq!(parsed.length_size, HevcNaluLengthSize::FourBytes);
    } else {
        panic!("expected Hevc sample entry");
    }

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
    assert!(live_mux.push_frame(&vcfg_incompat).is_err());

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
        vpcc: Bytes::from_static(&[0x01, 0x00, 0x00, 0x00, 0x00, 0x0A, 0x80]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert_eq!(rfc6381_codec_string(&vp8).as_deref(), Some("vp08.00.10.08"));

    let mut mp3_esds = EsdsBox::from_aac_audio_specific_config(0, Bytes::new(), 128_000);
    mp3_esds
        .es_descriptor
        .decoder_config
        .as_mut()
        .unwrap()
        .object_type_indication = ObjectTypeIndication::Mp3Mpeg1;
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

    // 1. Late audio samples in Fmp4Muxer: VideoConfig + AudioConfig -> 2 video IDRs (flushes init + frag 1)
    //    -> 4 Opus audio frames -> finish() -> demux verifies BOTH tracks and 2 video + 4 audio frames!
    let mut out_late_audio = Vec::new();
    let mut mux_late_audio = Fmp4Muxer::new(&mut out_late_audio, Fmp4MuxConfig::default());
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

    // 3. Uninitialized track arriving AFTER init_written in Fmp4Muxer must return an explicit Err.
    let mut out_uninit = Vec::new();
    let mut mux_uninit = Fmp4Muxer::new(&mut out_uninit, Fmp4MuxConfig::default());
    mux_uninit.write_frame(&vcfg).unwrap();
    mux_uninit.write_frame(&mk_video_idr(0)).unwrap();
    mux_uninit.write_frame(&mk_video_idr(33_333_333)).unwrap(); // writes video-only init
    assert!(mux_uninit.write_frame(&acfg).is_err());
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
    assert!(
        mp4.finish().is_err(),
        "an unconfigured audio track was dropped"
    );
}

#[test]
fn mp4_cross_codec_stsd_rejection_and_multi_stsd_demux_switching_across_all_demuxers() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use mp4_adapter::errors::Mp4AdapterError;

    // 1. Mp4Muxer rejects cross-codec-family mid-stream transitions (AVC -> HEVC and 48kHz AAC -> 48kHz Opus)
    //    after samples have been written, even when audio timescale (48,000 Hz) matches!
    let avc_rec = AvcDecoderConfigurationRecord::decode_exact(avcc_bytes()).unwrap();
    let avc_cfg = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::from(avc_rec.clone())),
        layer_id: None,
    };
    let hevc_rec = HevcDecoderConfigurationRecord::decode_exact(hvcc_bytes()).unwrap();
    let hevc_cfg = MediaFrame::VideoConfig {
        timestamp_nano: 33_333_333,
        config: Box::new(VideoConfig::from(hevc_rec)),
        layer_id: None,
    };
    let aac_stereo_asc =
        AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap();
    let aac_stereo_acfg = AudioConfig::from(aac_stereo_asc);
    let aac_stereo_cfg = MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: aac_stereo_acfg.audio_format().unwrap(),
        config: Box::new(aac_stereo_acfg),
    };
    let opus_acfg = AudioConfig::Opus(OpusConfig::default());
    let opus_cfg = MediaFrame::AudioConfig {
        timestamp_nano: 20_000_000,
        audio_format: opus_acfg.audio_format().unwrap(),
        config: Box::new(opus_acfg),
    };

    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let mk_avc_frame = |ts_ns: u64| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_nano(ts_ns),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![idr.clone()],
        },
    };
    let mk_aac_frame = |ts_ns: u64, ch: ChannelLayout| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::AAC,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ch,
            ts_ns,
        ),
        payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
    };

    let mut cross_v = Mp4Muxer::new(Cursor::new(Vec::new()));
    cross_v.write_frame(&avc_cfg).unwrap();
    cross_v.write_frame(&mk_avc_frame(0)).unwrap();
    assert!(matches!(
        cross_v.write_frame(&hevc_cfg),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));

    let mut cross_a = Mp4Muxer::new(Cursor::new(Vec::new()));
    cross_a.write_frame(&aac_stereo_cfg).unwrap();
    cross_a
        .write_frame(&mk_aac_frame(0, ChannelLayout::Stereo))
        .unwrap();
    assert!(matches!(
        cross_a.write_frame(&opus_cfg),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));

    // 2. Same-codec multi-stsd standard MP4 (AVC level 30 -> 31 -> 30, AAC 48kHz stereo -> mono -> stereo)
    //    roundtrips through Mp4Demuxer (including rewind()), emitting VideoConfig / AudioConfig on switches.
    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps1 = Sps::try_from(&sps_nal).unwrap();
    let pps1 = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();
    let mut sps2 = sps1.clone();
    sps2.level_idc = sps1.level_idc + 1;
    let avcc2 = AvcDecoderConfigurationRecord::try_from((&sps2, &pps1)).unwrap();
    let avc_cfg2 = MediaFrame::VideoConfig {
        timestamp_nano: 33_333_333,
        config: Box::new(VideoConfig::from(avcc2)),
        layer_id: None,
    };
    // AAC-LC 48kHz Mono: 0x11, 0x88
    let aac_mono_asc =
        AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x88])).unwrap();
    let aac_mono_acfg = AudioConfig::from(aac_mono_asc);
    let aac_mono_cfg = MediaFrame::AudioConfig {
        timestamp_nano: 21_333_333,
        audio_format: aac_mono_acfg.audio_format().unwrap(),
        config: Box::new(aac_mono_acfg),
    };

    let mut multi_cur = Cursor::new(Vec::new());
    let mut multi_mux = Mp4Muxer::new(&mut multi_cur);
    multi_mux.write_frame(&avc_cfg).unwrap();
    multi_mux.write_frame(&aac_stereo_cfg).unwrap();
    multi_mux.write_frame(&mk_avc_frame(0)).unwrap();
    multi_mux
        .write_frame(&mk_aac_frame(0, ChannelLayout::Stereo))
        .unwrap();
    multi_mux.write_frame(&avc_cfg2).unwrap();
    multi_mux.write_frame(&aac_mono_cfg).unwrap();
    multi_mux.write_frame(&mk_avc_frame(33_333_333)).unwrap();
    multi_mux
        .write_frame(&mk_aac_frame(21_333_333, ChannelLayout::Mono))
        .unwrap();
    multi_mux.write_frame(&avc_cfg).unwrap();
    multi_mux.write_frame(&aac_stereo_cfg).unwrap();
    multi_mux.write_frame(&mk_avc_frame(66_666_667)).unwrap();
    multi_mux
        .write_frame(&mk_aac_frame(42_666_667, ChannelLayout::Stereo))
        .unwrap();
    multi_mux.finish().unwrap();

    let multi_bytes = multi_cur.into_inner();
    let mut multi_demux =
        Mp4Demuxer::open(Cursor::new(&multi_bytes), Mp4DemuxConfig::default()).unwrap();
    for pass in 0..2 {
        if pass == 1 {
            multi_demux.rewind().unwrap();
        }
        let mut events = Vec::new();
        while let Some(f) = multi_demux.next_frame().unwrap() {
            match f {
                MediaFrame::VideoConfig { config, .. } => {
                    let VideoConfig::H264(h) = config.as_ref() else {
                        panic!("expected H264 config");
                    };
                    let lvl = h
                        .avc_decoder_configuration_record
                        .as_ref()
                        .unwrap()
                        .avc_level_indication;
                    events.push(format!("vcfg:{lvl}"));
                }
                MediaFrame::Video { frame_info, .. } => {
                    events.push(format!("v:{}", frame_info.timestamp.dts() / 1_000_000));
                }
                MediaFrame::AudioConfig { audio_format, .. } => {
                    events.push(format!("acfg:{}", audio_format.channels.count()));
                }
                MediaFrame::Audio { frame_info, .. } => {
                    events.push(format!(
                        "a:{}ch@{}",
                        frame_info.format.channels.count(),
                        frame_info.timestamp_nano / 1_000_000
                    ));
                }
                MediaFrame::Metadata { .. } => {}
            }
        }
        assert_eq!(
            events,
            vec![
                format!("vcfg:{}", sps1.level_idc),
                "acfg:2".to_owned(),
                "v:0".to_owned(),
                "a:2ch@0".to_owned(),
                "acfg:1".to_owned(),
                "a:1ch@21".to_owned(),
                format!("vcfg:{}", sps2.level_idc),
                "v:33".to_owned(),
                "acfg:2".to_owned(),
                "a:2ch@42".to_owned(),
                format!("vcfg:{}", sps1.level_idc),
                "v:66".to_owned(),
            ],
            "pass {pass} multi-stsd demux sequence mismatch"
        );
    }

    // 3. Fragmented MP4 with 2 stsd entries where stsd[0] uses 4-byte NALU lengths + stereo AAC
    //    and stsd[1] uses 2-byte NALU lengths + level+1 SPS + mono AAC, tested across Mp4Demuxer,
    //    Fmp4StreamDemuxEngine, and Fmp4StreamDemuxer, plus out-of-range sample_description_index rejection!
    let avcc_4b = AvcDecoderConfigurationRecord::try_from((&sps1, &pps1))
        .unwrap()
        .encode_to_bytes()
        .unwrap();
    let mut rec_2b = AvcDecoderConfigurationRecord::try_from((&sps2, &pps1)).unwrap();
    rec_2b.length_size_minus_one = 1; // 2-byte NALU length prefix!
    let avcc_2b = rec_2b.encode_to_bytes().unwrap();

    let v_entry_1 = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(256, 240),
        avcc: avcc_4b,
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let v_entry_2 = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(256, 240),
        avcc: avcc_2b,
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let a_entry_1 = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(0, Bytes::from_static(&[0x11, 0x90]), 0),
        btrt: None,
        chnl: None,
    };
    let a_entry_2 = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(1, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(0, Bytes::from_static(&[0x11, 0x88]), 0),
        btrt: None,
        chnl: None,
    };

    let mut v_stbl = empty_stbl(v_entry_1);
    v_stbl.stsd.entries.push(v_entry_2);
    let mut a_stbl = empty_stbl(a_entry_1);
    a_stbl.stsd.entries.push(a_entry_2);

    let init_ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISO5,
            minor_version: 0x200,
            compatible_brands: vec![FourCC::ISO5, FourCC::ISO6],
        },
    )
    .unwrap();
    let init_moov = encode_box(
        FourCC::MOOV,
        &MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(1_000).unwrap(),
                duration: 0,
                next_track_id: 3,
                ..Default::default()
            },
            tracks: vec![
                TrackBox {
                    tkhd: TrackHeaderBox::default_video(1, 256, 240, 0),
                    tref: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(90_000).unwrap(),
                            ..Default::default()
                        },
                        hdlr: HandlerBox::video("VideoHandler"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: v_stbl,
                        },
                    },
                    udta: None,
                    meta: None,
                },
                TrackBox {
                    tkhd: TrackHeaderBox::default_audio(2, 0),
                    tref: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(48_000).unwrap(),
                            ..Default::default()
                        },
                        hdlr: HandlerBox::audio("SoundHandler"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: a_stbl,
                        },
                    },
                    udta: None,
                    meta: None,
                },
            ],
            mvex: Some(MovieExtendsBox {
                mehd: Some(MovieExtendsHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    fragment_duration: 0,
                }),
                trexs: vec![
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 1,
                        default_sample_description_index: 1,
                        default_sample_duration: 3_000,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::keyframe(),
                    },
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 2,
                        default_sample_description_index: 1,
                        default_sample_duration: 1_024,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::keyframe(),
                    },
                ],
                leva: None,
                treps: Vec::new(),
            }),
            udta: None,
            meta: None,
            pssh: Vec::new(),
        },
    )
    .unwrap();

    let build_desc_frag =
        |seq: u32, desc_idx: u32, v_raw: &[u8], a_raw: &[u8], v_dts: u64, a_dts: u64| {
            let mut mdat_payload = Vec::with_capacity(v_raw.len() + a_raw.len());
            mdat_payload.extend_from_slice(v_raw);
            mdat_payload.extend_from_slice(a_raw);
            let mk_moof = |v_off: i32, a_off: i32| {
                encode_box(
                    FourCC::MOOF,
                    &MovieFragmentBox {
                        mfhd: MovieFragmentHeaderBox {
                            full_header: FullBoxHeader::new(0, 0),
                            sequence_number: seq,
                        },
                        pssh: Vec::new(),
                        trafs: vec![
                            TrackFragmentBox {
                                tfhd: TrackFragmentHeaderBox {
                                    full_header: FullBoxHeader::new(
                                        0,
                                        TfhdFlags::DEFAULT_BASE_IS_MOOF
                                            | TfhdFlags::SAMPLE_DESCRIPTION_INDEX_PRESENT,
                                    ),
                                    track_id: 1,
                                    base_data_offset: None,
                                    sample_description_index: Some(desc_idx),
                                    default_sample_duration: None,
                                    default_sample_size: None,
                                    default_sample_flags: None,
                                },
                                tfdt: Some(TrackFragmentDecodeTimeBox {
                                    full_header: FullBoxHeader::new(1, 0),
                                    base_media_decode_time: v_dts,
                                }),
                                truns: vec![TrackRunBox {
                                    full_header: FullBoxHeader::new(
                                        0,
                                        TrunFlags::DATA_OFFSET_PRESENT
                                            | TrunFlags::SAMPLE_SIZE_PRESENT,
                                    ),
                                    sample_count: 1,
                                    data_offset: Some(v_off),
                                    first_sample_flags: None,
                                    samples: vec![TrunSample {
                                        duration: None,
                                        size: Some(v_raw.len() as u32),
                                        flags: None,
                                        composition_time_offset: None,
                                    }],
                                }],
                                sdtp: None,
                                sbgp: Vec::new(),
                                sgpd: Vec::new(),
                                saiz: Vec::new(),
                                saio: Vec::new(),
                                senc: None,
                            },
                            TrackFragmentBox {
                                tfhd: TrackFragmentHeaderBox {
                                    full_header: FullBoxHeader::new(
                                        0,
                                        TfhdFlags::DEFAULT_BASE_IS_MOOF
                                            | TfhdFlags::SAMPLE_DESCRIPTION_INDEX_PRESENT,
                                    ),
                                    track_id: 2,
                                    base_data_offset: None,
                                    sample_description_index: Some(desc_idx),
                                    default_sample_duration: None,
                                    default_sample_size: None,
                                    default_sample_flags: None,
                                },
                                tfdt: Some(TrackFragmentDecodeTimeBox {
                                    full_header: FullBoxHeader::new(1, 0),
                                    base_media_decode_time: a_dts,
                                }),
                                truns: vec![TrackRunBox {
                                    full_header: FullBoxHeader::new(
                                        0,
                                        TrunFlags::DATA_OFFSET_PRESENT
                                            | TrunFlags::SAMPLE_SIZE_PRESENT,
                                    ),
                                    sample_count: 1,
                                    data_offset: Some(a_off),
                                    first_sample_flags: None,
                                    samples: vec![TrunSample {
                                        duration: None,
                                        size: Some(a_raw.len() as u32),
                                        flags: None,
                                        composition_time_offset: None,
                                    }],
                                }],
                                sdtp: None,
                                sbgp: Vec::new(),
                                sgpd: Vec::new(),
                                saiz: Vec::new(),
                                saio: Vec::new(),
                                senc: None,
                            },
                        ],
                    },
                )
                .unwrap()
            };
            let dummy = mk_moof(0, 0);
            let v_off = (dummy.len() + 8) as i32;
            let a_off = v_off + v_raw.len() as i32;
            let real_moof = mk_moof(v_off, a_off);
            let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();
            let mut out = Vec::with_capacity(real_moof.len() + mdat.len());
            out.extend_from_slice(&real_moof);
            out.extend_from_slice(&mdat);
            out
        };

    let v_sample_4b = len_prefixed_sample(TEST_IDR_NALU);
    let mut v_sample_2b = Vec::with_capacity(2 + TEST_IDR_NALU.len());
    v_sample_2b.extend_from_slice(&(TEST_IDR_NALU.len() as u16).to_be_bytes());
    v_sample_2b.extend_from_slice(TEST_IDR_NALU);
    let a_sample = [0x21u8, 0x10, 0x04, 0x60];

    let mut fmp4_multi = Vec::new();
    fmp4_multi.extend_from_slice(&init_ftyp);
    fmp4_multi.extend_from_slice(&init_moov);
    fmp4_multi.extend_from_slice(&build_desc_frag(1, 1, &v_sample_4b, &a_sample, 0, 0));
    fmp4_multi.extend_from_slice(&build_desc_frag(
        2,
        2,
        &v_sample_2b,
        &a_sample,
        3_000,
        1_024,
    ));

    let summarize = |frames: &[MediaFrame]| -> Vec<String> {
        frames
            .iter()
            .filter_map(|f| match f {
                MediaFrame::VideoConfig { config, .. } => {
                    let VideoConfig::H264(h) = config.as_ref() else {
                        unreachable!()
                    };
                    let rec = h.avc_decoder_configuration_record.as_ref().unwrap();
                    Some(format!(
                        "vcfg:lvl={},len={}",
                        rec.avc_level_indication,
                        rec.length_size_minus_one + 1
                    ))
                }
                MediaFrame::Video { .. } => Some("v".to_owned()),
                MediaFrame::AudioConfig { audio_format, .. } => {
                    Some(format!("acfg:{}ch", audio_format.channels.count()))
                }
                MediaFrame::Audio { frame_info, .. } => {
                    Some(format!("a:{}ch", frame_info.format.channels.count()))
                }
                MediaFrame::Metadata { .. } => None,
            })
            .collect()
    };
    let expected_fmp4_seq = vec![
        format!("vcfg:lvl={},len=4", sps1.level_idc),
        "acfg:2ch".to_owned(),
        "v".to_owned(),
        "a:2ch".to_owned(),
        "acfg:1ch".to_owned(),
        "a:1ch".to_owned(),
        format!("vcfg:lvl={},len=2", sps2.level_idc),
        "v".to_owned(),
    ];

    // (a) Mp4Demuxer
    let mut d_seek = Mp4Demuxer::open(Cursor::new(&fmp4_multi), Mp4DemuxConfig::default()).unwrap();
    let mut d_seek_frames = Vec::new();
    while let Some(f) = d_seek.next_frame().unwrap() {
        d_seek_frames.push(f);
    }
    assert_eq!(summarize(&d_seek_frames), expected_fmp4_seq);

    // (b) Fmp4StreamDemuxEngine
    let mut d_live = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut d_live_frames = Vec::new();
    d_live.push_bytes(&fmp4_multi, &mut d_live_frames).unwrap();
    d_live.finish_eof().unwrap();
    assert_eq!(summarize(&d_live_frames), expected_fmp4_seq);

    // (c) Fmp4StreamDemuxer
    let mut d_stream =
        Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&fmp4_multi)), Mp4DemuxConfig::default())
            .unwrap();
    let mut d_stream_frames = Vec::new();
    while let Some(f) = d_stream.next_frame().unwrap() {
        d_stream_frames.push(f);
    }
    assert_eq!(summarize(&d_stream_frames), expected_fmp4_seq);

    // (d) Out-of-range sample_description_index (0 and 3 > 2) fails with InvalidSampleTable across all 3 demuxers.
    for bad_idx in [0u32, 3u32] {
        let mut bad_wire = Vec::new();
        bad_wire.extend_from_slice(&init_ftyp);
        bad_wire.extend_from_slice(&init_moov);
        bad_wire.extend_from_slice(&build_desc_frag(1, bad_idx, &v_sample_4b, &a_sample, 0, 0));

        let mut bad_seek =
            Mp4Demuxer::open(Cursor::new(&bad_wire), Mp4DemuxConfig::default()).unwrap();
        let mut seek_err = None;
        loop {
            match bad_seek.next_frame() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    seek_err = Some(e);
                    break;
                }
            }
        }
        assert!(matches!(
            seek_err,
            Some(Mp4AdapterError::InvalidSampleTable(_))
        ));

        let mut bad_live = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut tmp = Vec::new();
        assert!(matches!(
            bad_live.push_bytes(&bad_wire, &mut tmp),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));

        let mut bad_stream =
            Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&bad_wire)), Mp4DemuxConfig::default())
                .unwrap();
        let mut stream_err = None;
        loop {
            match bad_stream.next_frame() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            }
        }
        assert!(matches!(
            stream_err,
            Some(Mp4AdapterError::InvalidSampleTable(_))
        ));
    }
}
