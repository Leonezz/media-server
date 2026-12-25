use super::*;

#[test]
fn live_uuid_headers_use_the_same_user_type_check_at_every_split() {
    use mp4_adapter::errors::Mp4AdapterError;
    use mp4_formats::{errors::Mp4FormatError, header::BoxHeader};
    use wire_codec::WireInspect;

    let reserved = b"moov\0\x11\0\x10\x80\0\0\xaa\0\x38\x9b\x71";
    let free = b"\0\0\0\x08free";
    for prefix in [
        b"\0\0\0\x18uuid".as_slice(),
        b"\0\0\0\x01uuid\0\0\0\0\0\0\0\x20",
    ] {
        let mut raw = [prefix, reserved].concat();
        for result in [
            BoxHeader::decode_exact(&raw[..]),
            BoxHeader::inspect_slice(&raw).parsed,
            BoxHeader::read_from_reader(&mut &raw[..]).map(Option::unwrap),
        ] {
            assert!(matches!(
                result,
                Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::UUID,
                    field: "user_type",
                    ..
                })
            ));
        }
        for split in 0..raw.len() {
            let mut demux = Fmp4StreamDemuxEngine::new(Default::default());
            let mut frames = Vec::new();
            let mut seen = Vec::new();
            demux
                .push_bytes_with_boxes(
                    &[free.as_slice(), &raw[..split]].concat(),
                    &mut frames,
                    |kind, _| seen.push(kind),
                )
                .unwrap();
            let result = demux.push_bytes_with_boxes(
                &[&raw[split..], free].concat(),
                &mut frames,
                |kind, _| seen.push(kind),
            );
            assert!(
                matches!(
                    result,
                    Err(Mp4AdapterError::Format(Mp4FormatError::InvalidField {
                        box_type: FourCC::UUID,
                        field: "user_type",
                        ..
                    }))
                ),
                "split={split} {result:?}"
            );
            assert_eq!(seen, [FourCC::FREE]);
            assert_eq!(demux.bytes_consumed(), free.len() as u64);
            assert_eq!(demux.buffered_bytes(), raw.len() + free.len());
            assert!(frames.is_empty());
        }
        *raw.last_mut().unwrap() ^= 1;
        let mut demux = Fmp4StreamDemuxEngine::new(Default::default());
        let mut seen = Vec::new();
        for byte in raw.iter().chain(free) {
            demux
                .push_bytes_with_boxes(&[*byte], &mut vec![], |kind, _| seen.push(kind))
                .unwrap();
        }
        assert_eq!(seen, [FourCC::UUID, FourCC::FREE]);
        assert!(demux.is_at_box_boundary());
    }
}

#[test]
fn fmp4_stream_demux_traced_rollback_boundary_max_samples_reinit_and_empty_moof() {
    let frames = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    mux.push_frame(&frames[0]).unwrap();
    assert!(mux.push_frame(&frames[2]).unwrap().is_none());
    let init_and_frag1 = mux.finish_eof().unwrap().unwrap();
    let top_boxes = extract_top_level_boxes(&init_and_frag1);
    let ftyp_box = encode_raw_box(FourCC::FTYP, &top_boxes[0].1).unwrap();
    let moov_box = encode_raw_box(FourCC::MOOV, &top_boxes[1].1).unwrap();
    let moof_box = encode_raw_box(FourCC::MOOF, &top_boxes[2].1).unwrap();
    let mdat_box = encode_raw_box(FourCC::MDAT, &top_boxes[3].1).unwrap();

    // 1. is_at_box_boundary + 0-sample moof does not set awaiting_mdat
    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    assert!(demux.is_at_box_boundary());
    let mut out = Vec::new();
    demux.push_bytes(&ftyp_box[..4], &mut out).unwrap();
    assert!(!demux.is_at_box_boundary());
    demux.push_bytes(&ftyp_box[4..], &mut out).unwrap();
    assert!(demux.is_at_box_boundary());
    demux.push_bytes(&moov_box, &mut out).unwrap();
    assert!(demux.is_at_box_boundary());

    let empty_moof = encode_box(
        FourCC::MOOF,
        &MovieFragmentBox {
            mfhd: MovieFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, 0),
                sequence_number: 1,
            },
            pssh: Vec::new(),
            trafs: vec![TrackFragmentBox {
                tfhd: TrackFragmentHeaderBox {
                    full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                    track_id: 1,
                    base_data_offset: None,
                    sample_description_index: None,
                    default_sample_duration: None,
                    default_sample_size: None,
                    default_sample_flags: None,
                },
                tfdt: None,
                truns: Vec::new(),
                sdtp: None,
                sbgp: Vec::new(),
                sgpd: Vec::new(),
                saiz: Vec::new(),
                saio: Vec::new(),
                senc: None,
            }],
        },
    )
    .unwrap();
    demux.push_bytes(&empty_moof, &mut out).unwrap();
    assert!(
        demux.is_at_box_boundary(),
        "0-sample moof must not leave awaiting_mdat=true"
    );
    demux.finish_eof().unwrap();
    // Optional empty 8-byte mdat right after 0-sample moof is also accepted cleanly
    let empty_mdat = encode_raw_box(FourCC::MDAT, &[]).unwrap();
    demux.push_bytes(&empty_mdat, &mut out).unwrap();
    assert!(demux.is_at_box_boundary());

    // Normal non-empty moof sets awaiting_mdat=true until mdat arrives
    demux.push_bytes(&moof_box, &mut out).unwrap();
    assert!(!demux.is_at_box_boundary());
    demux.push_bytes(&mdat_box, &mut out).unwrap();
    assert!(demux.is_at_box_boundary());

    // 2. max_samples_per_fragment rejects 1,000,000 zero-field trun amplification
    let mut raw_trun = Vec::new();
    raw_trun.extend_from_slice(&[0, 0, 0, 0]); // version=0, flags=0 (0 per-sample bytes)
    raw_trun.extend_from_slice(&1_000_000u32.to_be_bytes());
    let trun_box = encode_raw_box(FourCC::TRUN, &raw_trun).unwrap();
    let tfhd_box = encode_box(
        FourCC::TFHD,
        &TrackFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
            track_id: 1,
            base_data_offset: None,
            sample_description_index: None,
            default_sample_duration: None,
            default_sample_size: None,
            default_sample_flags: None,
        },
    )
    .unwrap();
    let mut traf_payload = Vec::new();
    traf_payload.extend_from_slice(&tfhd_box);
    traf_payload.extend_from_slice(&trun_box);
    let traf_box = encode_raw_box(FourCC::TRAF, &traf_payload).unwrap();
    let mfhd_box = encode_box(
        FourCC::MFHD,
        &MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number: 99,
        },
    )
    .unwrap();
    let mut bomb_moof_payload = Vec::new();
    bomb_moof_payload.extend_from_slice(&mfhd_box);
    bomb_moof_payload.extend_from_slice(&traf_box);
    let bomb_moof = encode_raw_box(FourCC::MOOF, &bomb_moof_payload).unwrap();

    let mut capped_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut capped_out = Vec::new();
    capped_demux.push_bytes(&ftyp_box, &mut capped_out).unwrap();
    capped_demux.push_bytes(&moov_box, &mut capped_out).unwrap();
    assert!(
        capped_demux
            .push_bytes(&bomb_moof, &mut capped_out)
            .is_err()
    );

    // 3. push_bytes_traced rolls back partial frames from a failing mdat AND still calls on_box(MDAT, &raw_box, &[])
    let s1 = len_prefixed_sample(TEST_IDR_NALU);
    let mut bad_s2 = vec![0, 0, 0, 99]; // truncated NALU length inside sample 2!
    bad_s2.extend_from_slice(&[0x41, 0x9A]);
    let mut two_sample_mdat_payload = Vec::new();
    two_sample_mdat_payload.extend_from_slice(&s1);
    two_sample_mdat_payload.extend_from_slice(&bad_s2);
    let bad_mdat = encode_raw_box(FourCC::MDAT, &two_sample_mdat_payload).unwrap();

    // Build matching 2-sample moof with exact data_offset (moof_len + 8)
    let mut moof_2 = MovieFragmentBox {
        mfhd: MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number: 2,
        },
        pssh: Vec::new(),
        trafs: vec![TrackFragmentBox {
            tfhd: TrackFragmentHeaderBox {
                full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                track_id: 1,
                base_data_offset: None,
                sample_description_index: None,
                default_sample_duration: Some(3000),
                default_sample_size: None,
                default_sample_flags: Some(SampleFlags::keyframe()),
            },
            tfdt: Some(TrackFragmentDecodeTimeBox {
                full_header: FullBoxHeader::new(1, 0),
                base_media_decode_time: 0,
            }),
            truns: vec![TrackRunBox {
                full_header: FullBoxHeader::new(
                    0,
                    TrunFlags::DATA_OFFSET_PRESENT | TrunFlags::SAMPLE_SIZE_PRESENT,
                ),
                sample_count: 2,
                data_offset: Some(0),
                first_sample_flags: None,
                samples: vec![
                    TrunSample {
                        duration: None,
                        size: Some(s1.len() as u32),
                        flags: None,
                        composition_time_offset: None,
                    },
                    TrunSample {
                        duration: None,
                        size: Some(bad_s2.len() as u32),
                        flags: None,
                        composition_time_offset: None,
                    },
                ],
            }],
            sdtp: None,
            sbgp: Vec::new(),
            sgpd: Vec::new(),
            saiz: Vec::new(),
            saio: Vec::new(),
            senc: None,
        }],
    };
    let dummy_len = encode_box(FourCC::MOOF, &moof_2).unwrap().len();
    moof_2.trafs[0].truns[0].data_offset = Some((dummy_len + 8) as i32);
    let moof_2_bytes = encode_box(FourCC::MOOF, &moof_2).unwrap();

    let mut rollback_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut rollback_out = Vec::new();
    rollback_demux
        .push_bytes(&ftyp_box, &mut rollback_out)
        .unwrap();
    rollback_demux
        .push_bytes(&moov_box, &mut rollback_out)
        .unwrap();
    let count_before_frag = rollback_out.len();
    let mut traced_callbacks: Vec<(FourCC, usize, usize)> = Vec::new();
    let mut bad_frag = Vec::new();
    bad_frag.extend_from_slice(&moof_2_bytes);
    bad_frag.extend_from_slice(&bad_mdat);
    let mut sources = vec![None];
    let err = rollback_demux.push_bytes_with_sources(
        &bad_frag,
        &mut rollback_out,
        Some(&mut sources),
        |cc, raw_bytes: &Bytes, box_frames| {
            traced_callbacks.push((cc, raw_bytes.len(), box_frames.len()));
        },
    );
    assert!(err.is_err());
    assert_eq!(sources, [None]);
    assert_eq!(rollback_demux.file_info().unwrap().total_video_samples, 0);
    assert_eq!(
        rollback_out.len(),
        count_before_frag,
        "partial sample 1 frame from failing mdat must be rolled back"
    );
    assert_eq!(
        traced_callbacks,
        vec![
            (FourCC::MOOF, moof_2_bytes.len(), 0),
            (FourCC::MDAT, bad_mdat.len(), 0),
        ]
    );

    // 4. Second moov re-initialization (allow_reinit_moov = true vs false)
    let new_ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::CMFC,
            minor_version: 0,
            compatible_brands: vec![FourCC::CMFC, FourCC::ISO6],
        },
    )
    .unwrap();

    let mut reinit_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig {
        allow_reinit_moov: true,
        ..Default::default()
    });
    let mut reinit_out = Vec::new();
    reinit_demux.push_bytes(&ftyp_box, &mut reinit_out).unwrap();
    reinit_demux.push_bytes(&moov_box, &mut reinit_out).unwrap();
    // Leave a stale pending moof without mdat, then re-init with new_ftyp + moov + valid fragment!
    reinit_demux.push_bytes(&moof_box, &mut reinit_out).unwrap();
    assert!(!reinit_demux.is_at_box_boundary());
    reinit_demux.push_bytes(&new_ftyp, &mut reinit_out).unwrap();
    reinit_demux.push_bytes(&moov_box, &mut reinit_out).unwrap();
    assert!(reinit_demux.is_at_box_boundary());
    assert_eq!(
        reinit_demux.file_info().unwrap().major_brand.as_deref(),
        Some("cmfc")
    );
    reinit_demux.push_bytes(&moof_box, &mut reinit_out).unwrap();
    reinit_demux.push_bytes(&mdat_box, &mut reinit_out).unwrap();
    reinit_demux.finish_eof().unwrap();

    let mut strict_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig {
        allow_reinit_moov: false,
        ..Default::default()
    });
    let mut strict_out = Vec::new();
    strict_demux.push_bytes(&ftyp_box, &mut strict_out).unwrap();
    strict_demux.push_bytes(&moov_box, &mut strict_out).unwrap();
    assert!(strict_demux.push_bytes(&moov_box, &mut strict_out).is_err());
}

#[test]
fn fmp4_stream_mux_engine_flush_deadlines_for_low_latency_and_every_keyframe() {
    use std::time::{Duration, Instant};

    use mp4_adapter::live::FragmentMode;

    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mk_video = |ts_ns: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ns),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![if is_key { idr.clone() } else { non_idr.clone() }],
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

    // The frame that triggers lookahead is not part of the preceding
    // fragment, including when a future audio packet remains buffered.
    let mut traced = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig::default()).unwrap();
    traced.push_frame(&vcfg).unwrap();
    traced.push_frame(&acfg).unwrap();
    let now = Instant::now();
    let mut first = mk_video(0, true);
    first.set_ingested_at(now);
    traced.push_frame(&first).unwrap();
    let mut audio = mk_opus_audio(60_000_000);
    audio.set_ingested_at(now + Duration::from_millis(2));
    traced.push_frame(&audio).unwrap();
    let mut next = mk_video(40_000_000, false);
    next.set_ingested_at(now + Duration::from_millis(4));
    let trace = traced.push_frame_traced(&next).unwrap();
    let first_chunk = trace.all_chunks().find(|chunk| !chunk.is_init).unwrap();
    assert_eq!(
        (first_chunk.video_samples, first_chunk.audio_samples),
        (1, 0)
    );
    assert_eq!(first_chunk.last_ingested_at, first.ingested_at());
    let trailing = traced.finish_eof_traced().unwrap();
    assert_eq!(
        (trailing[0].video_samples, trailing[0].audio_samples),
        (1, 1)
    );
    assert_eq!(trailing[0].last_ingested_at, next.ingested_at());

    // 1. LowLatency mode with max_fragment_duration_ns = 200ms:
    //    poll_flush_delay() is None when empty, Some(200ms) (NOT 50ms!) when audio/samples are pending,
    //    poll_deadline at +50ms does NOT flush, and poll_deadline / poll_timeout at +200ms flushes!
    let mut ll_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        fragment_mode: FragmentMode::LowLatency {
            max_fragment_duration_ns: 200_000_000,
            flush_on_video_frame: false,
        },
        ..Default::default()
    })
    .unwrap();
    assert_eq!(ll_mux.poll_flush_delay(), None);
    ll_mux.push_frame(&vcfg).unwrap();
    ll_mux.push_frame(&acfg).unwrap();
    assert_eq!(ll_mux.poll_flush_delay(), None);

    let t0 = Instant::now();
    assert!(ll_mux.push_frame(&mk_opus_audio(0)).unwrap().is_none());
    assert_eq!(ll_mux.pending_samples(), 1);
    assert_eq!(ll_mux.poll_flush_delay(), Some(Duration::from_millis(200)));
    assert_eq!(
        ll_mux.next_deadline(t0),
        Some(t0 + Duration::from_millis(200))
    );

    // At +50ms, must NOT flush prematurely!
    assert!(
        ll_mux
            .poll_deadline(t0, t0 + Duration::from_millis(50))
            .unwrap()
            .is_none()
    );
    assert_eq!(ll_mux.pending_samples(), 1);

    // At +200ms, flushes init + fragment!
    let flushed_ll = ll_mux
        .poll_deadline_traced(t0, t0 + Duration::from_millis(200))
        .unwrap();
    assert_eq!(flushed_ll.len(), 2);
    assert!(flushed_ll[0].is_init);
    assert_eq!(flushed_ll[1].audio_samples, 1);
    assert_eq!(ll_mux.pending_samples(), 0);
    assert_eq!(ll_mux.poll_flush_delay(), None);

    // 2. EveryKeyframe mode:
    //    - With default 10s safety ceiling: poll_flush_delay() is Some(10s), so 50ms / 200ms timers
    //      NEVER cut non-keyframe fragments!
    let mut kf_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_fragment_duration_ns: 10_000_000_000,
        ..Default::default()
    })
    .unwrap();
    kf_mux.push_frame(&vcfg).unwrap();
    assert!(kf_mux.push_frame(&mk_video(0, true)).unwrap().is_none());
    assert!(
        kf_mux
            .push_frame(&mk_video(33_333_333, false))
            .unwrap()
            .is_none()
    );
    assert_eq!(kf_mux.poll_flush_delay(), Some(Duration::from_secs(10)));
    assert!(
        kf_mux
            .poll_deadline(t0, t0 + Duration::from_millis(50))
            .unwrap()
            .is_none()
    );
    assert!(
        kf_mux
            .poll_deadline(t0, t0 + Duration::from_millis(200))
            .unwrap()
            .is_none()
    );
    assert_eq!(kf_mux.pending_samples(), 2);

    // Next IDR cuts the 2-frame GOP cleanly; remaining IDR is drained only by finish_eof() (or 10s ceiling).
    let idr2_trace = kf_mux
        .push_frame_traced(&mk_video(1_000_000_000, true))
        .unwrap();
    assert_eq!(idr2_trace.chunks_before_frame.len(), 2);
    assert_eq!(idr2_trace.chunks_before_frame[1].video_samples, 2);
    assert_eq!(kf_mux.pending_samples(), 1);

    // When max_fragment_duration_ns == 0 in EveryKeyframe, poll_flush_delay() is None and poll_timeout() is a no-op,
    // while finish_eof() still drains at EOF!
    let mut strict_kf = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_fragment_duration_ns: 0,
        ..Default::default()
    })
    .unwrap();
    strict_kf.push_frame(&vcfg).unwrap();
    strict_kf.push_frame(&mk_video(0, true)).unwrap();
    assert_eq!(strict_kf.poll_flush_delay(), None);
    assert!(strict_kf.poll_timeout().unwrap().is_none());
    assert_eq!(strict_kf.pending_samples(), 1);
    assert!(strict_kf.finish_eof().unwrap().is_some());
    assert_eq!(strict_kf.pending_samples(), 0);
}

#[test]
fn fmp4_stream_demux_preserves_timeline_shift_across_reinit_moov_until_reset() {
    let frames = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    let mut chunks = Vec::new();
    for frame in [&frames[0], &frames[2], &frames[5]] {
        chunks.extend(mux.push_frame_traced(frame).unwrap().into_chunks());
    }
    chunks.extend(mux.flush_traced().unwrap());
    let init_bytes = chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
    let frag_bytes = chunks.iter().find(|c| !c.is_init).unwrap().bytes.clone();
    let init_boxes = extract_top_level_boxes(&init_bytes);
    let frag_boxes = extract_top_level_boxes(&frag_bytes);
    let ftyp = encode_raw_box(FourCC::FTYP, &init_boxes[0].1).unwrap();
    let mut moov_box = MovieBox::decode_exact(init_boxes[1].1.clone()).unwrap();
    // Give the init moov an explicit media_time=3000 (33.33ms @ 90 kHz) edit list so
    // edited sample 0 starts at -33.33ms and establishes timeline_shift_ns = 33.33ms.
    moov_box.tracks[0].edts = Some(mp4_formats::boxes::EditBox {
        elst: Some(mp4_formats::boxes::EditListBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![mp4_formats::boxes::EditListEntry {
                segment_duration: 0,
                media_time: 3_000,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            }],
        }),
    });
    let moov = encode_box(FourCC::MOOV, &moov_box).unwrap();
    let moof_raw = MovieFragmentBox::decode_exact(frag_boxes[0].1.clone()).unwrap();
    let mdat = encode_raw_box(FourCC::MDAT, &frag_boxes[1].1).unwrap();

    let mut moof_later = moof_raw.clone();
    // Advance tfdt by 1s (90_000 ticks @ 90 kHz) so edited DTS is > 0 on its own.
    moof_later.trafs[0]
        .tfdt
        .as_mut()
        .unwrap()
        .base_media_decode_time += 90_000;
    let moof_later_bytes = encode_box(FourCC::MOOF, &moof_later).unwrap();
    let moof1_bytes = encode_raw_box(FourCC::MOOF, &frag_boxes[0].1).unwrap();

    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out1 = Vec::new();
    demux.push_bytes(&ftyp, &mut out1).unwrap();
    demux.push_bytes(&moov, &mut out1).unwrap();
    demux.push_bytes(&moof1_bytes, &mut out1).unwrap();
    demux.push_bytes(&mdat, &mut out1).unwrap();
    let first_video_dts: Vec<u64> = out1
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.dts()),
            _ => None,
        })
        .collect();
    assert!(!first_video_dts.is_empty());

    // Continuous re-init moov preserves the established timeline_shift_ns.
    let mut out2 = Vec::new();
    demux.push_bytes(&ftyp, &mut out2).unwrap();
    demux.push_bytes(&moov, &mut out2).unwrap();
    demux.push_bytes(&moof_later_bytes, &mut out2).unwrap();
    demux.push_bytes(&mdat, &mut out2).unwrap();
    let reinit_dts = out2
        .iter()
        .find_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.dts()),
            _ => None,
        })
        .unwrap();
    assert_eq!(reinit_dts, first_video_dts[0] + 1_000_000_000);

    // Explicit reset_timeline() clears the shift for a discontinuity moov.
    demux.reset_timeline();
    let mut out3 = Vec::new();
    demux.push_bytes(&ftyp, &mut out3).unwrap();
    demux.push_bytes(&moov, &mut out3).unwrap();
    demux.push_bytes(&moof_later_bytes, &mut out3).unwrap();
    demux.push_bytes(&mdat, &mut out3).unwrap();
    let reset_dts = out3
        .iter()
        .find_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.dts()),
            _ => None,
        })
        .unwrap();
    assert!(
        reset_dts < reinit_dts,
        "expected reset_timeline() to clear preroll shift (reset={reset_dts}, reinit={reinit_dts})"
    );
    assert!(reset_dts.abs_diff(966_666_667) <= 1);
}
