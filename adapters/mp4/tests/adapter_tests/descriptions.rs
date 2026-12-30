//! Description selection, configuration changes and fragment rollback across readers.
use super::*;

fn higher_level_avcc() -> AvcDecoderConfigurationRecord {
    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let mut sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();
    sps.level_idc += 1;
    AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap()
}

#[test]
fn mp4_rejects_cross_codec_updates_and_roundtrips_description_changes() {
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
        config: Box::new(VideoConfig::try_from(hevc_rec).unwrap()),
        layer_id: None,
    };
    let aac_stereo_cfg = aac_config();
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
        .write_frame(&aac_frame(0, ChannelLayout::Stereo))
        .unwrap();
    assert!(matches!(
        cross_a.write_frame(&opus_cfg),
        Err(Mp4AdapterError::UnsupportedCodec(_))
    ));

    // 2. Same-codec multi-stsd standard MP4 (AVC level 30 -> 31 -> 30, AAC 48kHz stereo -> mono -> stereo)
    //    roundtrips through Mp4Demuxer (including rewind()), emitting VideoConfig / AudioConfig on switches.
    let avc_cfg2 = MediaFrame::VideoConfig {
        timestamp_nano: 33_333_333,
        config: Box::new(VideoConfig::from(higher_level_avcc())),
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
        .write_frame(&aac_frame(0, ChannelLayout::Stereo))
        .unwrap();
    multi_mux.write_frame(&avc_cfg2).unwrap();
    multi_mux.write_frame(&aac_mono_cfg).unwrap();
    multi_mux.write_frame(&mk_avc_frame(33_333_333)).unwrap();
    multi_mux
        .write_frame(&aac_frame(21_333_333, ChannelLayout::Mono))
        .unwrap();
    multi_mux.write_frame(&avc_cfg).unwrap();
    multi_mux.write_frame(&aac_stereo_cfg).unwrap();
    multi_mux.write_frame(&mk_avc_frame(66_666_667)).unwrap();
    multi_mux
        .write_frame(&aac_frame(42_666_667, ChannelLayout::Stereo))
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
                format!("vcfg:{}", TEST_SPS_NALU[3]),
                "acfg:2".to_owned(),
                "v:0".to_owned(),
                "a:2ch@0".to_owned(),
                "acfg:1".to_owned(),
                "a:1ch@21".to_owned(),
                format!("vcfg:{}", TEST_SPS_NALU[3] + 1),
                "v:33".to_owned(),
                "acfg:2".to_owned(),
                "a:2ch@42".to_owned(),
                format!("vcfg:{}", TEST_SPS_NALU[3]),
                "v:66".to_owned(),
            ],
            "pass {pass} multi-stsd demux sequence mismatch"
        );
    }

    // In a regular file the first stsc entry can point at any slot in stsd.
    let mut reordered = multi_bytes;
    let (_, moov_bytes) = extract_top_level_boxes(&reordered).pop().unwrap();
    let mut moov = MovieBox::decode_exact(moov_bytes.clone()).unwrap();
    for track in &mut moov.tracks {
        let stbl = &mut track.mdia.minf.stbl;
        stbl.stsd.entries.swap(0, 1);
        for run in &mut stbl.stsc.entries {
            run.sample_description_index =
                NonZeroU32::new(3 - run.sample_description_index.get()).unwrap();
        }
    }
    reordered.truncate(reordered.len() - moov_bytes.len() - 8);
    reordered.extend(encode_box(FourCC::MOOV, &moov).unwrap());
    let mut demux = Mp4Demuxer::open(Cursor::new(reordered), Mp4DemuxConfig::default()).unwrap();
    assert_eq!(demux.file_info().channels, Some(2));
    for _ in 0..2 {
        let first = (0..5)
            .map(|_| demux.next_frame().unwrap().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            summarize(&first),
            [
                format!("vcfg:lvl={},len=4", TEST_SPS_NALU[3]),
                "acfg:2ch".into(),
                "v".into(),
                "a:2ch".into()
            ]
        );
        demux.rewind().unwrap();
    }
}

// Entry one uses four-byte AVC lengths and stereo AAC. Entry two uses
// two-byte lengths, a different AVC level and mono AAC.
fn description_init(default_index: u32) -> Vec<u8> {
    edit_init(default_index, |_| {})
}

fn edit_init(default_index: u32, edit: impl FnOnce(&mut MovieBox)) -> Vec<u8> {
    let frames = build_h264_and_opus_test_frames();
    let mut file = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut file, Fmp4MuxConfig::default());
    for frame in [
        &frames[0],
        &aac_config(),
        &frames[2],
        &aac_frame(0, ChannelLayout::Stereo),
    ] {
        mux.write_frame(frame).unwrap();
    }
    mux.finish().unwrap();
    let mut boxes = extract_top_level_boxes(&file).into_iter();
    let (FourCC::FTYP, ftyp) = boxes.next().unwrap() else {
        unreachable!()
    };
    let (FourCC::MOOV, raw) = boxes.next().unwrap() else {
        unreachable!()
    };
    let mut movie = MovieBox::decode_exact(raw).unwrap();
    let mut avcc = higher_level_avcc();
    avcc.length_size_minus_one = 1;
    movie.tracks[0]
        .mdia
        .minf
        .stbl
        .stsd
        .entries
        .push(SampleEntry::Avc {
            kind: AvcSampleEntryKind::Avc1,
            visual: VisualSampleEntryHeader::new(256, 240),
            avcc: avcc.encode_to_bytes().unwrap(),
            pasp: None,
            btrt: None,
            visual_ext: VisualSampleExtensions::default(),
        });
    movie.tracks[1]
        .mdia
        .minf
        .stbl
        .stsd
        .entries
        .push(SampleEntry::Mp4a {
            audio: AudioSampleEntryHeader::new(1, 48_000),
            esds: EsdsBox::from_aac_audio_specific_config(0, Bytes::from_static(&[0x11, 0x88]), 0),
            btrt: None,
            chnl: None,
        });
    for trex in &mut movie.mvex.as_mut().unwrap().trexs {
        trex.default_sample_description_index = default_index;
        trex.default_sample_duration = if trex.track_id == 1 { 3_000 } else { 1_024 };
    }
    edit(&mut movie);
    [
        encode_raw_box(FourCC::FTYP, &ftyp).unwrap(),
        encode_box(FourCC::MOOV, &movie).unwrap(),
    ]
    .concat()
}

fn break_second_avcc(movie: &mut MovieBox) {
    let SampleEntry::Avc { avcc, .. } = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries[1] else {
        unreachable!()
    };
    *avcc = Bytes::from_static(b"\x07PRIVATE");
}

#[test]
fn selection_retains_first_failing_description_and_never_logs_a_propagated_error() {
    use codec_h264::errors::H264CodecError;
    use mp4_adapter::errors::Mp4AdapterError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let invalid = edit_init(1, |movie| {
        break_second_avcc(movie);
        movie.tracks[1].mdia.minf.stbl.stsd.entries.clear();
    });
    let explicit = Mp4DemuxConfig {
        video_track_id: Some(1),
        ..Default::default()
    };
    let automatic = Mp4Demuxer::open(Cursor::new(&invalid), Mp4DemuxConfig::default())
        .err()
        .unwrap();
    let requested = Mp4Demuxer::open(Cursor::new(edit_init(1, break_second_avcc)), explicit)
        .err()
        .unwrap();
    for (error, explicit) in [(automatic, false), (requested, true)] {
        assert!(matches!(error, Mp4AdapterError::DecodeTrack(_)));
        assert!(matches!(
            find_source::<H264CodecError>(&error),
            Some(H264CodecError::UnknownAvcDecoderConfigurationVersion(7))
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "h264.config_version");
        assert!(report.to_string().contains("version=7"));
        assert_eq!(report.frames().len(), 2);
        assert!(report.frames()[0].location().ends_with("demux/tracks.rs"));
        let detail = report.to_string();
        assert!(
            detail.contains(&format!("track_id=1 handler=video explicit={explicit}")),
            "{detail}"
        );
        assert!(detail.contains("description_index=2"));
        assert!(!detail.contains("PRIVATE"));
    }
    let audio = Mp4DemuxConfig {
        include_video: false,
        ..Default::default()
    };
    let error = Mp4Demuxer::open(Cursor::new(&invalid), audio)
        .err()
        .unwrap();
    assert_eq!(
        DiagnosticReport::capture(&error).code(),
        "mp4.invalid_sample_table"
    );
    let none = Mp4DemuxConfig {
        include_video: false,
        include_audio: false,
        ..Default::default()
    };
    assert!(matches!(
        Mp4Demuxer::open(Cursor::new(&invalid), none),
        Err(Mp4AdapterError::NoSupportedTracks)
    ));
    assert!(!logs.contents().contains("mp4.select_tracks"));
}

#[test]
fn automatic_selection_tries_each_bad_track_once_then_uses_a_disabled_fallback() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let init = edit_init(1, |movie| {
        let mut fallback = movie.tracks[0].clone();
        fallback.tkhd.track_id = 3;
        fallback.tkhd.full_header.flags &= !mp4_formats::boxes::TrackHeaderFlags::ENABLED;
        movie.tracks.push(fallback);
        break_second_avcc(movie);
    });
    let mut demux = Mp4Demuxer::open(Cursor::new(&init), Mp4DemuxConfig::default()).unwrap();
    assert_eq!(demux.file_info().video_track_id, Some(3));
    assert_eq!(demux.file_info().audio_track_id, Some(2));
    assert_eq!(
        demux.file_info().skipped_track_details,
        [mp4_adapter::demux::SkippedTrack {
            track_id: 1,
            kind: mp4_adapter::fragment::FragmentTrackKind::Video,
            reason: "h264.config_version",
        }]
    );
    let skipped = demux.file_info().skipped_tracks.as_ref().unwrap();
    assert_eq!(skipped.count, 1);
    assert_eq!(skipped.first_failure.code(), "h264.config_version");
    let output = skipped.first_failure.to_string();
    let warnings = demux.take_diagnostics();
    assert_eq!(warnings.samples().len(), 1);
    assert_eq!(warnings.samples()[0].report.code(), "h264.config_version");
    assert!(demux.take_diagnostics().samples().is_empty());
    let initial = warnings;

    let periods = init.repeat(5);
    let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&periods[..]), Default::default()).unwrap();
    while pipe.next_frame().unwrap().is_some() {}
    let pipe_warnings = pipe.take_diagnostics();
    assert_eq!(
        pipe_warnings
            .samples()
            .iter()
            .map(|s| s.count)
            .collect::<Vec<_>>(),
        [1, 2, 4]
    );
    assert!(pipe.take_diagnostics().samples().is_empty());

    // Several successful initializations and a bad suffix can share one read.
    // Drain the accepted prefix once, with a counter spanning all periods.
    let mut live = Fmp4StreamDemuxEngine::new(Default::default());
    let mut bytes = init.repeat(5);
    bytes.extend(encode_raw_box(FourCC::MDAT, &[]).unwrap());
    assert!(matches!(
        live.push_bytes(&bytes, &mut vec![]),
        Err(mp4_adapter::errors::Mp4AdapterError::MissingMoof)
    ));
    let warnings = live.take_diagnostics();
    assert_eq!(
        warnings
            .samples()
            .iter()
            .map(|s| s.count)
            .collect::<Vec<_>>(),
        [1, 2, 4]
    );
    assert!(
        warnings
            .samples()
            .iter()
            .all(|s| s.context.operation() == "mp4.select_tracks"
                && s.report.code() == "h264.config_version"
                && !s.to_string().contains("PRIVATE"))
    );
    assert!(live.take_diagnostics().samples().is_empty());
    assert!(!logs.contents().contains("mp4.select_tracks"));
    assert!(!output.contains("PRIVATE"));
    // Only the caller emits drained samples. No intermediate reader logs twice.
    yams_diagnostics::log_samples!(initial);
    let output = logs.contents();
    assert_eq!(output.matches("mp4.select_tracks").count(), 1, "{output}");
    assert!(
        output.contains("h264.config_version") && output.contains("skipped=1"),
        "{output}"
    );
    assert!(!output.contains("PRIVATE"));
}

fn two_byte_idr() -> Vec<u8> {
    let mut v = (TEST_IDR_NALU.len() as u16).to_be_bytes().to_vec();
    v.extend_from_slice(TEST_IDR_NALU);
    v
}

fn description_fragment(seq: u32, index: Option<u32>, video: &[u8], with_tfdt: bool) -> Vec<u8> {
    fragment_with_payloads(seq, index, video, &[0x21, 0x10, 0x04, 0x60], with_tfdt)
}

pub(super) fn fragment_with_payloads(
    seq: u32,
    index: Option<u32>,
    video: &[u8],
    audio: &[u8],
    with_tfdt: bool,
) -> Vec<u8> {
    let traf = |track_id, len: usize, offset, step: u64| TrackFragmentBox {
        tfhd: TrackFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
            track_id,
            base_data_offset: None,
            sample_description_index: index,
            default_sample_duration: None,
            default_sample_size: None,
            default_sample_flags: None,
        },
        tfdt: with_tfdt.then_some(TrackFragmentDecodeTimeBox {
            full_header: FullBoxHeader::new(1, 0),
            base_media_decode_time: u64::from(seq - 1) * step,
        }),
        truns: vec![TrackRunBox {
            full_header: FullBoxHeader::new(
                0,
                TrunFlags::DATA_OFFSET_PRESENT | TrunFlags::SAMPLE_SIZE_PRESENT,
            ),
            sample_count: 1,
            data_offset: Some(offset),
            first_sample_flags: None,
            samples: vec![TrunSample {
                duration: None,
                size: Some(len as u32),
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
    };
    let moof = |offset| {
        let mut trafs = Vec::new();
        if !video.is_empty() {
            trafs.push(traf(1, video.len(), offset, 3_000));
        }
        if !audio.is_empty() {
            trafs.push(traf(2, audio.len(), offset + video.len() as i32, 1_024));
        }
        encode_box(
            FourCC::MOOF,
            &MovieFragmentBox {
                mfhd: MovieFragmentHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    sequence_number: seq,
                },
                pssh: Vec::new(),
                trafs,
            },
        )
        .unwrap()
    };
    let offset = (moof(0).len() + 8) as i32;
    let mdat = encode_raw_box(FourCC::MDAT, &[video, audio].concat()).unwrap();
    [moof(offset), mdat].concat()
}

fn summarize(frames: &[MediaFrame]) -> Vec<String> {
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
}

fn avc3_description_init() -> Vec<u8> {
    let mut wire = description_init(2);
    let at = wire.windows(4).rposition(|tag| tag == b"avc1").unwrap();
    wire[at..at + 4].copy_from_slice(b"avc3");
    wire
}

fn avc3_pps_update() -> Vec<u8> {
    let mut pps = higher_level_avcc()
        .picture_parameter_sets
        .remove(0)
        .parameter_set;
    pps.pic_init_qp_minus26 += 1;
    let updated = pps.try_to_nalu().unwrap().encode_to_bytes().unwrap();
    [(updated.len() as u16).to_be_bytes().as_slice(), &updated].concat()
}

#[test]
fn interpreted_parameters_follow_the_committed_description_and_picture_boundary() {
    use codec_common::video::{ParameterEffect, ParameterKey, ParameterKind, ParameterPhase};
    use media_core::sample::{SampleClock, SamplePayload, SourceSpan};
    use mp4_adapter::{
        demux::{
            InbandConfigOutcome, ParameterChange, ParameterSnapshot, SampleInterpreter,
            SampleParameters,
        },
        timeline::IndexedSample,
    };

    let (_, raw) = extract_top_level_boxes(&avc3_description_init()).remove(1);
    let movie = MovieBox::decode_exact(raw.clone()).unwrap();
    let (mut reader, _) = SampleInterpreter::new(&movie, &movie.tracks[0], &raw, 8, 0);
    let interpret = |reader: &mut SampleInterpreter, index: u32, bytes: &[u8]| {
        let size = bytes.len() as u32;
        reader.interpret(
            Bytes::copy_from_slice(bytes),
            IndexedSample {
                file_offset: 8,
                size,
                clock: SampleClock {
                    timescale: NonZeroU32::new(90_000).unwrap(),
                    dts: 0,
                    composition_offset: 0,
                    duration: 3000,
                },
                dts_ns: 0,
                pts_ns: 0,
                duration_ns: 33_333_333,
                is_sync: true,
                sample_description_index: index,
            },
            SourceSpan { offset: 8, size },
            0,
        )
    };
    let idr = two_byte_idr();
    let update = avc3_pps_update();
    let first = interpret(&mut reader, 2, &idr).unwrap();
    assert!(first.configuration.is_none());
    let startup = first.parameters.unwrap();
    assert!(!startup.reset && startup.changes.is_empty());
    assert_eq!(startup.inband_config, InbandConfigOutcome::NoCandidate);
    let description = startup.description.unwrap();
    assert!(matches!(description.snapshot, ParameterSnapshot::Avc(_)));
    assert_eq!(description.changes.len(), 2);
    assert_eq!(description.omitted, 0);
    assert!(
        description
            .changes
            .iter()
            .all(|c| c.phase == ParameterPhase::Description)
    );

    let original = [
        (TEST_PPS_NALU.len() as u16).to_be_bytes().as_slice(),
        TEST_PPS_NALU,
    ]
    .concat();
    let restored = [update.as_slice(), &original, &idr].concat();
    let unchanged = interpret(&mut reader, 2, &restored).unwrap();
    assert!(unchanged.configuration.is_none());
    let unchanged = unchanged.parameters.unwrap();
    assert_eq!(unchanged.inband_config, InbandConfigOutcome::Unchanged);
    assert_eq!(unchanged.changes.len(), 2);

    // A complete prefix was staged before the malformed tail failed.
    let rejected = [update.as_slice(), &idr, &[0, 1, 0x68]].concat();
    assert!(interpret(&mut reader, 2, &rejected).is_err());
    let tail = interpret(&mut reader, 2, &[idr.as_slice(), &update].concat()).unwrap();
    assert_eq!(tail.source.generation, first.source.generation);
    assert!(tail.configuration.is_none());
    let pending = tail.parameters.unwrap();
    let pps = ParameterKey::new(ParameterKind::Pps, 0);
    assert_eq!(
        pending.changes,
        [ParameterChange {
            phase: ParameterPhase::Tail,
            ordinal: 1,
            effect: ParameterEffect::Installed(pps),
        }]
    );
    assert_eq!(pending.inband_config, InbandConfigOutcome::NoCandidate);
    assert_eq!(pending.first_tail_ordinal, Some(1));
    assert!(pending.current.is_none() && pending.deferred.is_some());

    let next = interpret(&mut reader, 2, &idr).unwrap();
    assert_eq!(next.source.generation, first.source.generation + 1);
    assert_eq!(next.configuration.unwrap().0.payload, SamplePayload::InBand);
    let applied = next.parameters.unwrap();
    assert_eq!(applied.inband_config, InbandConfigOutcome::Published);
    assert!(applied.current.is_some() && applied.deferred.is_none());
    assert!(applied.changes.is_empty() && applied.description.is_none());

    let same = interpret(&mut reader, 2, &[update.as_slice(), &idr].concat()).unwrap();
    assert!(same.configuration.is_none());
    let duplicate = same.parameters.unwrap();
    assert_eq!(duplicate.inband_config, InbandConfigOutcome::NoCandidate);
    assert!(duplicate.current.is_none());
    assert_eq!(duplicate.changes[0].effect, ParameterEffect::Unchanged(pps));
    let stable = interpret(&mut reader, 2, &idr).unwrap().parameters.unwrap();
    assert!(stable.is_empty());
    assert_eq!(stable.changes.capacity(), 0);

    reader.invalidate();
    let reset = interpret(&mut reader, 2, &idr).unwrap();
    assert!(matches!(
        reset.configuration.unwrap().0.payload,
        SamplePayload::Description(_)
    ));
    let batch = reset.parameters.unwrap();
    assert!(batch.reset && batch.description.is_some());
    assert_eq!(batch.inband_config, InbandConfigOutcome::NoCandidate);
    let fixed = interpret(&mut reader, 1, &len_prefixed_sample(TEST_IDR_NALU)).unwrap();
    assert!(fixed.parameters.is_none());
    let switched = interpret(&mut reader, 2, &update).unwrap();
    assert_eq!(switched.source.description_index, 2);
    let batch = switched.parameters.unwrap();
    assert!(batch.reset && batch.description.is_some());
    assert_eq!(batch.inband_config, InbandConfigOutcome::Published);
    assert!(batch.current.is_some());

    // Only the last PPS actually changes. The evidence budget may hide its
    // ordinal, but must not hide the update from the decoder or its snapshot.
    let mut many = update.repeat(SampleParameters::MAX_CHANGES);
    many.extend_from_slice(&(TEST_PPS_NALU.len() as u16).to_be_bytes());
    many.extend_from_slice(TEST_PPS_NALU);
    let limited = interpret(&mut reader, 2, &many).unwrap();
    assert!(limited.configuration.is_some());
    let batch = limited.parameters.unwrap();
    assert_eq!(batch.changes.len(), SampleParameters::MAX_CHANGES);
    assert_eq!(batch.omitted, 1);
    assert_eq!(batch.first_omitted_phase, Some(ParameterPhase::Prefix));
    assert_eq!(batch.inband_config, InbandConfigOutcome::Published);
    let Some(ParameterSnapshot::Avc(sets)) = batch.current else {
        panic!()
    };
    assert_eq!(sets.decoder_ebsp(0).unwrap().1, &TEST_PPS_NALU[1..]);
}

#[test]
fn failed_mdat_discards_inband_configuration_and_aligned_sources() {
    let mut live = Fmp4StreamDemuxEngine::new(Default::default());
    let mut frames = Vec::new();
    live.push_bytes(&avc3_description_init(), &mut frames)
        .unwrap();
    frames.clear();
    let mut sources = Vec::new();
    let sample = [avc3_pps_update(), two_byte_idr()].concat();
    let mut broken = description_fragment(1, Some(2), &sample, true);
    // The video update succeeds, but the following audio extent is incomplete.
    let mdat = u32::from_be_bytes(broken[..4].try_into().unwrap()) as usize;
    broken.pop();
    let len = (broken.len() - mdat) as u32;
    broken[mdat..mdat + 4].copy_from_slice(&len.to_be_bytes());
    let mut reported = None;
    assert!(
        live.push_bytes_with_sources(&broken, &mut frames, Some(&mut sources), |kind, _, out| {
            if kind == FourCC::MDAT {
                reported = Some(out.len());
            }
        })
        .is_err()
    );
    assert_eq!(reported, Some(0));
    assert!(frames.is_empty() && sources.is_empty());
    live.push_bytes_with_sources(
        &description_fragment(2, Some(2), &sample, true),
        &mut frames,
        Some(&mut sources),
        |_, _, _| {},
    )
    .unwrap();
    live.finish_eof().unwrap();
    assert_eq!(sources.len(), frames.len());
    let config = frames
        .iter()
        .position(|frame| matches!(frame, MediaFrame::VideoConfig { .. }))
        .unwrap();
    assert!(matches!(frames[config + 1], MediaFrame::Video { .. }));
    assert_eq!(
        sources[config].unwrap().payload,
        media_core::sample::SamplePayload::InBand
    );
    assert_eq!(sources[config].unwrap().generation, 1);
    assert_eq!(sources[config + 1].unwrap().generation, 1);
}

#[test]
fn damaged_avc3_pps_preserves_sample_and_parameter_coordinates() {
    use codec_h264::errors::H264CodecError;
    use mp4_adapter::errors::Mp4AdapterError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let mut wire = avc3_description_init();
    let mut sample = vec![0, 1, 0x68];
    sample.extend(two_byte_idr());
    wire.extend(description_fragment(1, Some(2), &sample, true));
    let start = wire.windows(4).rposition(|tag| tag == b"mdat").unwrap() + 4;
    let mut reader = Mp4Demuxer::open(Cursor::new(&wire), Mp4DemuxConfig::default()).unwrap();
    let error = loop {
        match reader.next_frame() {
            Ok(Some(_)) => continue,
            Ok(None) => panic!("truncated PPS was accepted"),
            Err(error) => break error,
        }
    };
    assert!(
        matches!(error, Mp4AdapterError::DecodeVideoSample(_)),
        "{error:?}"
    );
    assert!(matches!(
        find_source::<H264CodecError>(&error),
        Some(H264CodecError::Wire(_))
    ));
    let report = DiagnosticReport::capture(&error).to_string();
    for part in [
        "mp4.decode_sample",
        "track_id=1 description_index=2",
        &format!("file_offset={start}"),
        "codec.avc_parameter",
        "kind=pps index=0",
        "wire.unexpected_eof",
    ] {
        assert!(report.contains(part), "{report}");
    }
}

#[test]
fn avc3_pps_only_update_uses_declared_sps_and_resets_with_description() {
    let mut wire = avc3_description_init();
    let mut sample = avc3_pps_update();
    sample.extend(two_byte_idr());
    wire.extend(description_fragment(1, Some(2), &sample, true));
    wire.extend(description_fragment(2, Some(2), &sample, true));
    wire.extend(description_fragment(
        3,
        Some(1),
        &len_prefixed_sample(TEST_IDR_NALU),
        true,
    ));
    wire.extend(description_fragment(4, Some(2), &two_byte_idr(), true));
    let mut reader = Mp4Demuxer::open(Cursor::new(&wire), Mp4DemuxConfig::default()).unwrap();
    let original = higher_level_avcc().picture_parameter_sets[0]
        .parameter_set
        .pic_init_qp_minus26;
    for _ in 0..2 {
        let mut configs = vec![];
        while let Some(located) = reader.next_frame_with_source().unwrap() {
            if let MediaFrame::VideoConfig { config, .. } = located.frame {
                let src = located.source.unwrap();
                assert_eq!(src.generation, configs.len() as u64);
                assert_eq!(src.description_index, [2, 2, 1, 2][configs.len()]);
                assert_eq!(
                    matches!(src.payload, media_core::sample::SamplePayload::InBand),
                    configs.len() == 1
                );
                config.validate_parameter_sets().unwrap();
                let VideoConfig::H264(c) = *config else {
                    panic!()
                };
                let avcc = c.avc_decoder_configuration_record.unwrap();
                configs.push((
                    avcc.length_size_minus_one + 1,
                    c.pps.unwrap().pic_init_qp_minus26,
                ));
            }
        }
        assert_eq!(
            configs,
            [
                (2, original),
                (2, original + 1),
                (4, original),
                (2, original)
            ]
        );
        reader.rewind().unwrap();
    }
}

#[test]
fn fragmented_description_changes_reconfigure_all_demuxers() {
    let mut fmp4_multi = description_init(1);
    fmp4_multi.extend(description_fragment(
        1,
        Some(1),
        &len_prefixed_sample(TEST_IDR_NALU),
        true,
    ));
    fmp4_multi.extend(description_fragment(2, Some(2), &two_byte_idr(), true));
    let expected_fmp4_seq = vec![
        format!("vcfg:lvl={},len=4", TEST_SPS_NALU[3]),
        "acfg:2ch".to_owned(),
        "v".to_owned(),
        "a:2ch".to_owned(),
        "acfg:1ch".to_owned(),
        "a:1ch".to_owned(),
        format!("vcfg:lvl={},len=2", TEST_SPS_NALU[3] + 1),
        "v".to_owned(),
    ];

    check_fragmented_readers(&fmp4_multi, 2, &expected_fmp4_seq);
}

fn check_fragmented_readers(wire: &[u8], channels: u8, expected: &[String]) {
    let check = |frames: &[MediaFrame]| {
        assert!(matches!(
            frames.first(),
            Some(MediaFrame::Metadata { metadata, .. }) if metadata.audio_channels == Some(channels)
        ));
        assert_eq!(summarize(frames), expected);
    };
    let mut seek = Mp4Demuxer::open(Cursor::new(wire), Mp4DemuxConfig::default()).unwrap();
    for _ in 0..2 {
        assert_eq!(seek.file_info().channels, Some(channels));
        let mut frames = Vec::new();
        while let Some(frame) = seek.next_frame().unwrap() {
            frames.push(frame);
        }
        check(&frames);
        seek.rewind().unwrap();
    }
    let mut live = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut frames = Vec::new();
    live.push_bytes(wire, &mut frames).unwrap();
    live.finish_eof().unwrap();
    assert_eq!(live.file_info().unwrap().channels, Some(channels));
    check(&frames);
    let mut stream =
        Fmp4StreamDemuxer::open(NoSeek(Cursor::new(wire)), Mp4DemuxConfig::default()).unwrap();
    assert_eq!(stream.file_info().channels, Some(channels));
    frames.clear();
    while let Some(frame) = stream.next_frame().unwrap() {
        frames.push(frame);
    }
    check(&frames);
}

pub(super) fn essential_groups(
    default_index: u32,
) -> Vec<mp4_formats::boxes::SampleGroupDescriptionBox> {
    use mp4_formats::boxes::SampleGroupDescriptionBox;
    [
        b"\x03\0\0\0esgh\0\0\0\x08\0\0\0\x01\0\0\0\x01\0\0\0\x01extn".as_slice(),
        b"\x03\0\0\0extn\0\0\0\x01\0\0\0\x01\0\0\0\x01\xff",
    ]
    .into_iter()
    .map(|b| {
        let mut group = SampleGroupDescriptionBox::decode_exact(b).unwrap();
        group.default_sample_description_index = Some(default_index);
        group
    })
    .collect()
}

#[test]
fn essential_groups_keep_track_metadata_but_prevent_selection_and_interpretation() {
    use mp4_adapter::{
        demux::{Mp4File, SampleInterpreter},
        errors::Mp4AdapterError,
        inventory::Mp4TrackCapabilityReason,
    };
    let init = edit_init(1, |movie| {
        movie.tracks[0].mdia.minf.stbl.sgpd = essential_groups(1);
    });
    let (_, raw) = extract_top_level_boxes(&init).remove(1);
    let movie = MovieBox::decode_exact(raw.clone()).unwrap();
    let (reader, failures) = SampleInterpreter::new(&movie, &movie.tracks[0], &raw, 8, 0);
    assert!(reader.initial_configuration().is_none());
    assert!(reader.description(1).is_none() && reader.description(2).is_none());
    assert!(failures.iter().all(|failure| matches!(
        failure,
        Some(Mp4AdapterError::UnsupportedEssentialGroup { track_id: 1, grouping_type })
            if *grouping_type == FourCC(*b"extn")
    )));
    assert!(reader.record(1).is_some());

    let mut wire = init;
    wire.extend(description_fragment(1, None, b"not AVC", true));
    let mut file = Mp4File::scan(Cursor::new(&wire)).unwrap();
    let inventory = file.inventory_tracks().unwrap().remove(0);
    assert_eq!(inventory.tracks.len(), 2);
    let excluded = &inventory.tracks[0];
    assert!(excluded.capabilities.discovered && excluded.capabilities.syntax_inspectable);
    assert!(excluded.box_spans.stsd_range.is_some());
    assert_eq!(excluded.sample_count, 1);
    assert!(!excluded.capabilities.demux_supported);
    assert_eq!(
        excluded.capabilities.reason,
        Some(Mp4TrackCapabilityReason::UnsupportedEssentialGroup {
            grouping_type: FourCC(*b"extn"),
        })
    );
    assert!(!inventory.demux_config().include_video);
    assert_eq!(inventory.demux_config().audio_track_id, Some(2));
    let error = file
        .demux(Mp4DemuxConfig {
            video_track_id: Some(1),
            ..Default::default()
        })
        .err()
        .unwrap();
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&error).code(),
        "mp4.unsupported_essential_group"
    );
    check_fragmented_readers(&wire, 2, &["acfg:2ch".into(), "a:2ch".into()]);
}

#[test]
fn selection_skips_an_essential_track_but_keeps_an_optional_group_of_the_same_type() {
    let init = edit_init(1, |movie| {
        let mut first = movie.tracks[0].clone();
        first.tkhd.track_id = 3;
        first.mdia.minf.stbl.sgpd = essential_groups(1);
        let mut optional = first.mdia.minf.stbl.sgpd[1].clone();
        optional.full_header.version = 2;
        movie.tracks[0].mdia.minf.stbl.sgpd.push(optional);
        movie.tracks.insert(0, first);
        let trexs = &mut movie.mvex.as_mut().unwrap().trexs;
        let mut trex = trexs[0];
        trex.track_id = 3;
        trexs.push(trex);
        movie.mvhd.next_track_id = 4;
    });
    let reader = Mp4Demuxer::open(Cursor::new(init), Mp4DemuxConfig::default()).unwrap();
    assert_eq!(reader.file_info().video_track_id, Some(1));
    assert_eq!(reader.file_info().audio_track_id, Some(2));
}

fn two_audio_init(video: bool) -> Vec<u8> {
    edit_init(1, |movie| {
        let mut mono = movie.tracks[1].clone();
        mono.tkhd.track_id = 3;
        movie.tracks.insert(1, mono);
        let trexs = &mut movie.mvex.as_mut().unwrap().trexs;
        let mut trex = trexs[1];
        trex.track_id = 3;
        trex.default_sample_description_index = 2;
        trexs.push(trex);
        movie.mvhd.next_track_id = 4;
        if !video {
            movie.tracks.remove(0);
            trexs.remove(0);
        }
    })
}

fn two_audio_fragment(seq: u32, video: bool, restricted: &[u32]) -> Vec<u8> {
    let idr = len_prefixed_sample(TEST_IDR_NALU);
    let video = if video { &idr[..] } else { &[] };
    let base = description_fragment(seq, None, video, seq == 1);
    let mut moof =
        MovieFragmentBox::decode_exact(extract_top_level_boxes(&base).remove(0).1).unwrap();
    let mut stereo = moof.trafs.pop().unwrap();
    let mut mono = stereo.clone();
    mono.tfhd.track_id = 3;
    // The alternate starts at the end of the restricted track's run.
    stereo.tfhd.full_header.flags &= !TfhdFlags::DEFAULT_BASE_IS_MOOF;
    stereo.truns[0].data_offset = None;
    stereo.truns[0].full_header.flags &= !TrunFlags::DATA_OFFSET_PRESENT;
    moof.trafs.extend([mono, stereo]);
    for traf in &mut moof.trafs {
        if restricted.contains(&traf.tfhd.track_id) {
            traf.sgpd = essential_groups(0x10001);
        }
    }
    let mut offset = (encode_box(FourCC::MOOF, &moof).unwrap().len() + 8) as i32;
    for traf in &mut moof.trafs {
        let run = &mut traf.truns[0];
        if run.data_offset.is_some() {
            run.data_offset = Some(offset);
        }
        offset += run.samples[0].size.unwrap() as i32;
    }
    let payload = [video, b"\x01\x18\x20\x07", b"\x21\x10\x04\x60"].concat();
    [
        encode_box(FourCC::MOOF, &moof).unwrap(),
        encode_raw_box(FourCC::MDAT, &payload).unwrap(),
    ]
    .concat()
}

#[test]
fn repeated_initialization_reselects_tracks_and_honors_explicit_ids_in_a_pipe() {
    use mp4_adapter::errors::Mp4AdapterError;

    let mut wire = two_audio_init(false);
    wire.extend(two_audio_fragment(1, false, &[]));
    // Previously selected mono track 3 disappears, stereo track 2 remains.
    wire.extend(description_init(1));
    wire.extend(description_fragment(
        2,
        None,
        &len_prefixed_sample(TEST_IDR_NALU),
        true,
    ));
    let mut file = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
    let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&wire[..]), Default::default()).unwrap();
    for info in [file.file_info(), pipe.file_info()] {
        assert_eq!((info.audio_track_id, info.channels), (Some(3), Some(1)));
    }
    for frames in [
        std::iter::from_fn(|| file.next_frame().unwrap()).collect::<Vec<_>>(),
        std::iter::from_fn(|| pipe.next_frame().unwrap()).collect::<Vec<_>>(),
    ] {
        let metadata = frames
            .iter()
            .filter_map(|frame| match frame {
                MediaFrame::Metadata { metadata, .. } => metadata.audio_channels,
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(metadata, [1, 2]);
        assert_eq!(
            summarize(&frames),
            [
                "acfg:1ch".to_owned(),
                "a:1ch".to_owned(),
                format!("vcfg:lvl={},len=4", TEST_SPS_NALU[3]),
                "acfg:2ch".to_owned(),
                "a:2ch".to_owned(),
                "v".to_owned(),
            ]
        );
    }
    for info in [file.file_info(), pipe.file_info()] {
        assert_eq!((info.audio_track_id, info.channels), (Some(2), Some(2)));
        assert_eq!((info.total_video_samples, info.total_audio_samples), (1, 1));
    }

    let config = Mp4DemuxConfig {
        audio_track_id: Some(3),
        ..Default::default()
    };
    let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&wire[..]), config).unwrap();
    for _ in 0..3 {
        assert!(pipe.next_frame().unwrap().is_some());
    }
    assert!(matches!(
        pipe.next_frame(),
        Err(Mp4AdapterError::TrackNotFound(3))
    ));
    assert_eq!(pipe.file_info().audio_track_id, Some(3));
    assert_eq!(pipe.file_info().total_audio_samples, 1);
}

#[test]
fn partial_reinitialization_cannot_publish_new_tracks_or_hide_missing_mdat() {
    use mp4_adapter::errors::Mp4AdapterError;

    let init = two_audio_init(false);
    let mut second = description_init(1);
    second.pop();
    let wire = [&init[..], &second].concat();
    let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&wire[..]), Default::default()).unwrap();
    assert!(matches!(
        pipe.next_frame().unwrap(),
        Some(MediaFrame::Metadata { .. })
    ));
    assert!(matches!(
        pipe.next_frame().unwrap(),
        Some(MediaFrame::AudioConfig { .. })
    ));
    assert!(
        matches!(pipe.next_frame(), Err(Mp4AdapterError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof)
    );
    assert_eq!(pipe.file_info().audio_track_id, Some(3));

    let fragment = two_audio_fragment(1, false, &[]);
    let moof_len = u32::from_be_bytes(fragment[..4].try_into().unwrap()) as usize;
    let mut wire = [init.as_slice(), &fragment[..moof_len]].concat();
    let boundary = wire.len() as u64;
    for with_replacement in [false, true] {
        if with_replacement {
            let second = description_init(1);
            let moov = &extract_top_level_boxes(&second)[1].1;
            wire.extend(encode_raw_box(FourCC::MOOV, moov).unwrap());
            wire.extend_from_slice(&fragment[moof_len..]);
        }
        let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&wire[..]), Default::default()).unwrap();
        assert!(pipe.next_frame().unwrap().is_some());
        assert!(pipe.next_frame().unwrap().is_some());
        assert!(
            matches!(pipe.next_frame(), Err(Mp4AdapterError::TruncatedFragment { offset }) if offset == boundary)
        );
        assert_eq!(pipe.file_info().audio_track_id, Some(3));
        assert_eq!(pipe.file_info().total_audio_samples, 0);
    }
}

#[test]
fn first_fragment_essential_group_reselects_automatic_audio_before_its_first_sample() {
    use media_core::sample::SamplePayload;
    for video in [false, true] {
        let mut wire = two_audio_init(video);
        wire.extend(two_audio_fragment(1, video, &[3]));
        wire.extend(two_audio_fragment(2, video, &[]));
        let check = |frames: &[MediaFrame], info: &mp4_adapter::demux::Mp4FileInfo| {
            assert_eq!((info.audio_track_id, info.channels), (Some(2), Some(2)));
            assert_eq!(info.skipped_essential_groups, [(3, FourCC::new(*b"extn"))]);
            assert_eq!(
                info.skipped_track_details,
                [mp4_adapter::demux::SkippedTrack {
                    track_id: 3,
                    kind: mp4_adapter::fragment::FragmentTrackKind::Audio,
                    reason: "mp4.unsupported_essential_group",
                }]
            );
            assert_eq!(info.total_audio_samples, 2);
            assert_eq!(info.total_video_samples, if video { 2 } else { 0 });
            let mut channels = None;
            let mut timestamps = Vec::new();
            for frame in frames {
                match frame {
                    MediaFrame::AudioConfig { audio_format, .. } => {
                        channels = Some(audio_format.channels.count());
                    }
                    MediaFrame::Audio { payload, .. } => {
                        assert_eq!(channels, Some(2));
                        assert_eq!(payload.as_ref(), b"\x21\x10\x04\x60");
                        timestamps.push(frame.get_decode_timestamp_ns());
                    }
                    _ => {}
                }
            }
            assert_eq!(timestamps, [0, 21_333_333]);
        };

        let check_warning = |warnings: yams_diagnostics::DiagnosticSamples| {
            let [warning] = warnings.samples() else {
                panic!("expected a single group warning: {warnings:?}")
            };
            assert_eq!(warning.report.code(), "mp4.unsupported_essential_group");
            assert!(warning.to_string().contains("track_id=3"));
        };
        let mut file = Mp4Demuxer::open(Cursor::new(&wire), Mp4DemuxConfig::default()).unwrap();
        for _ in 0..2 {
            assert_eq!(file.file_info().audio_track_id, Some(3));
            let mut frames = Vec::new();
            while let Some(next) = file.next_frame_with_source().unwrap() {
                if let MediaFrame::Audio { .. } = next.frame {
                    assert_eq!(next.source.unwrap().track_id, 2);
                }
                frames.push(next.frame);
            }
            check(&frames, file.file_info());
            check_warning(file.take_diagnostics());
            file.rewind().unwrap();
        }
        let mut pipe =
            Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&wire)), Default::default()).unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = pipe.next_frame().unwrap() {
            frames.push(frame);
        }
        check(&frames, pipe.file_info());
        check_warning(pipe.take_diagnostics());

        let mut live = Fmp4StreamDemuxEngine::new(Default::default());
        frames.clear();
        let mut sources = Vec::new();
        for chunk in wire.chunks(17) {
            live.push_bytes_with_sources(chunk, &mut frames, Some(&mut sources), |_, _, _| {})
                .unwrap();
        }
        live.finish_eof().unwrap();
        check(&frames, live.file_info().unwrap());
        check_warning(live.take_diagnostics());
        assert_eq!(sources.len(), frames.len());
        let first = frames
            .iter()
            .position(|f| matches!(f, MediaFrame::Audio { .. }))
            .unwrap();
        let cfg = sources[first - 1].unwrap();
        assert_eq!((cfg.track_id, cfg.description_index), (2, 1));
        assert!(matches!(cfg.payload, SamplePayload::Description(_)));
        assert_eq!(sources[first].unwrap().generation, cfg.generation);
    }
}

#[test]
fn fragment_restrictions_do_not_replace_explicit_or_already_playing_tracks() {
    use mp4_adapter::errors::Mp4AdapterError;
    for explicit in [false, true] {
        let mut wire = two_audio_init(false);
        if !explicit {
            wire.extend(two_audio_fragment(1, false, &[]));
        }
        wire.extend(two_audio_fragment(
            if explicit { 1 } else { 2 },
            false,
            &[3],
        ));
        let config = Mp4DemuxConfig {
            audio_track_id: explicit.then_some(3),
            ..Default::default()
        };
        let mut reader = Mp4Demuxer::open(Cursor::new(&wire), config).unwrap();
        let mut count = 0;
        let error = loop {
            match reader.next_frame() {
                Ok(Some(MediaFrame::Audio { .. })) => count += 1,
                Ok(Some(_)) => {}
                Ok(None) => panic!("restriction lost"),
                Err(err) => break err,
            }
        };
        assert_eq!(count, usize::from(!explicit));
        assert!(matches!(
            error,
            Mp4AdapterError::UnsupportedEssentialGroup { track_id: 3, .. }
        ));
        assert_eq!(reader.file_info().audio_track_id, None);
    }
}

#[test]
fn pending_alternate_preserves_prior_fragment_clock_and_restrictions() {
    for restricted in [false, true] {
        // No samples yet. Only the alternate's earlier traf establishes its
        // decode time; no later tfdt can supply it or erase its restriction.
        let base = two_audio_fragment(1, true, if restricted { &[2] } else { &[] });
        let mut moof =
            MovieFragmentBox::decode_exact(extract_top_level_boxes(&base).remove(0).1).unwrap();
        moof.trafs.retain(|t| t.tfhd.track_id == 2);
        moof.trafs[0].truns.clear();
        moof.trafs[0].tfdt.as_mut().unwrap().base_media_decode_time = 2048;
        let mut wire = two_audio_init(true);
        wire.extend(encode_box(FourCC::MOOF, &moof).unwrap());
        wire.extend(two_audio_fragment(2, true, &[3]));
        let mut live = Fmp4StreamDemuxEngine::new(Default::default());
        let mut frames = Vec::new();
        live.push_bytes(&wire, &mut frames).unwrap();
        live.finish_eof().unwrap();
        let info = live.file_info().unwrap();
        assert_eq!(info.total_video_samples, 1);
        let audio = frames
            .iter()
            .find(|f| matches!(f, MediaFrame::Audio { .. }));
        if restricted {
            assert!(audio.is_none() && info.audio_track_id.is_none());
        } else {
            assert_eq!(audio.unwrap().get_decode_timestamp_ns(), 42_666_666);
            assert_eq!(info.audio_track_id, Some(2));
        }
    }
}

#[test]
fn failed_mdat_keeps_the_restriction_but_not_the_alternates_sample_clock() {
    use mp4_adapter::errors::Mp4AdapterError;
    let mut live = Fmp4StreamDemuxEngine::new(Default::default());
    let mut frames = Vec::new();
    live.push_bytes(&two_audio_init(false), &mut frames)
        .unwrap();
    frames.clear();
    let mut bad = two_audio_fragment(1, false, &[3]);
    let mdat = u32::from_be_bytes(bad[..4].try_into().unwrap()) as usize;
    bad.pop();
    let len = (bad.len() - mdat) as u32;
    bad[mdat..mdat + 4].copy_from_slice(&len.to_be_bytes());
    assert!(matches!(
        live.push_bytes(&bad, &mut frames),
        Err(Mp4AdapterError::InvalidFragment(_))
    ));
    assert!(frames.is_empty());
    let info = live.file_info().unwrap();
    assert_eq!(
        (info.audio_track_id, info.total_audio_samples),
        (Some(2), 0)
    );
    live.push_bytes(&two_audio_fragment(2, false, &[]), &mut frames)
        .unwrap();
    live.finish_eof().unwrap();
    assert_eq!(summarize(&frames), ["acfg:2ch", "a:2ch"]);
    assert_eq!(frames[1].get_decode_timestamp_ns(), 0);
}

#[test]
fn fragment_essential_groups_isolate_all_runs_until_the_next_initialization() {
    use mp4_adapter::{demux::Mp4File, errors::Mp4AdapterError};
    let init = description_init(1);
    let fragment = description_fragment(1, None, b"not AVC", true);
    let mut boxes = extract_top_level_boxes(&fragment);
    let mut moof = MovieFragmentBox::decode_exact(boxes.remove(0).1).unwrap();
    let mut restricted = moof.trafs[0].clone();
    restricted.truns.clear();
    restricted.sgpd = essential_groups(0x10001);
    // Even an earlier traf of the same track must be excluded. The next
    // track uses the end of its bytes as the implicit base data offset.
    moof.trafs.push(restricted);
    moof.trafs[1].tfhd.full_header.flags &= !TfhdFlags::DEFAULT_BASE_IS_MOOF;
    moof.trafs[1].truns[0].data_offset = None;
    moof.trafs[1].truns[0].full_header.flags &= !TrunFlags::DATA_OFFSET_PRESENT;
    let offset = encode_box(FourCC::MOOF, &moof).unwrap().len() + 8;
    moof.trafs[0].truns[0].data_offset = Some(offset as i32);
    let mut wire = init.clone();
    wire.extend(encode_box(FourCC::MOOF, &moof).unwrap());
    wire.extend(encode_raw_box(FourCC::MDAT, &boxes.remove(0).1).unwrap());
    wire.extend(description_fragment(2, None, b"still not AVC", true));
    let mut file = Mp4File::scan(Cursor::new(&wire)).unwrap();
    let inventory = file.inventory_tracks().unwrap().remove(0);
    assert_eq!(inventory.tracks[0].sample_count, 2);
    assert!(!inventory.tracks[0].capabilities.demux_supported);
    assert_eq!(inventory.tracks[1].sample_count, 2);
    assert!(inventory.tracks[1].capabilities.demux_supported);
    let expected = [
        format!("vcfg:lvl={},len=4", TEST_SPS_NALU[3]),
        "acfg:2ch".into(),
        "a:2ch".into(),
        "a:2ch".into(),
    ];
    check_fragmented_readers(&wire, 2, &expected);
    let mut required = Mp4Demuxer::open(
        Cursor::new(&wire),
        Mp4DemuxConfig {
            video_track_id: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    let error = loop {
        match required.next_frame() {
            Ok(Some(_)) => continue,
            Ok(None) => panic!("explicit video must not be silently discarded"),
            Err(error) => break error,
        }
    };
    assert!(matches!(
        error,
        Mp4AdapterError::UnsupportedEssentialGroup { track_id: 1, .. }
    ));
    assert_eq!(required.file_info().video_track_id, None);
    let mut video_only = Mp4Demuxer::open(
        Cursor::new(&wire),
        Mp4DemuxConfig {
            include_audio: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(matches!(
        video_only.next_frame(),
        Ok(Some(MediaFrame::Metadata { .. }))
    ));
    assert!(matches!(
        video_only.next_frame(),
        Ok(Some(MediaFrame::VideoConfig { .. }))
    ));
    assert!(matches!(
        video_only.next_frame(),
        Err(Mp4AdapterError::UnsupportedEssentialGroup { track_id: 1, grouping_type })
            if grouping_type == FourCC(*b"extn")
    ));
    assert_eq!(video_only.file_info().video_track_id, None);
    let mut live = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut frames = Vec::new();
    live.push_bytes(&wire, &mut frames).unwrap();
    assert_eq!(live.file_info().unwrap().video_track_id, None);
    frames.clear();
    wire = init;
    wire.extend(description_fragment(
        1,
        None,
        &len_prefixed_sample(TEST_IDR_NALU),
        true,
    ));
    live.push_bytes(&wire, &mut frames).unwrap();
    assert!(frames.iter().any(|f| matches!(f, MediaFrame::Video { .. })));
    assert_eq!(live.file_info().unwrap().video_track_id, Some(1));
}

#[test]
fn a_failed_fragment_layout_does_not_clear_an_essential_group() {
    use mp4_adapter::{
        errors::Mp4AdapterError,
        fragment::{FragmentTrackKind, TrackFragmentDefaults, resolve_moof_samples},
    };
    let fragment = description_fragment(1, None, b"not AVC", true);
    let (_, raw) = extract_top_level_boxes(&fragment).remove(0);
    let mut moof = MovieFragmentBox::decode_exact(raw).unwrap();
    moof.trafs[0].sgpd = essential_groups(0x10001);
    for traf in &mut moof.trafs {
        traf.tfhd.default_sample_duration = Some(1);
    }
    moof.trafs[1].tfdt.as_mut().unwrap().base_media_decode_time = u64::MAX;
    let mut video = TrackFragmentDefaults {
        track_id: 1,
        timescale: NonZeroU32::new(90_000).unwrap(),
        edit_shift_ns: 0,
        next_dts_ticks: Some(7),
        stsd_entry_count: 2,
        unsupported_essential_group: None,
    };
    let mut audio = TrackFragmentDefaults {
        track_id: 2,
        timescale: NonZeroU32::new(48_000).unwrap(),
        ..video.clone()
    };
    assert!(matches!(
        resolve_moof_samples(&moof, 0, Some(&mut video), Some(&mut audio), &[]),
        Err(Mp4AdapterError::FragmentLayout(issue)) if issue.track_id == 2
    ));
    assert_eq!(
        (video.next_dts_ticks, audio.next_dts_ticks),
        (Some(7), Some(7))
    );
    moof.trafs[0].sgpd.clear();
    moof.trafs[1].tfdt.as_mut().unwrap().base_media_decode_time = 0;
    let samples = resolve_moof_samples(&moof, 0, Some(&mut video), Some(&mut audio), &[]).unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].kind, FragmentTrackKind::Audio);
}

#[test]
fn trex_selects_startup_metadata_and_configuration_for_every_demuxer() {
    let mut wire = description_init(2);
    wire.extend(description_fragment(1, None, &two_byte_idr(), true));
    // Leave the reader on the other description to exercise rewind.
    wire.extend(description_fragment(
        2,
        Some(1),
        &len_prefixed_sample(TEST_IDR_NALU),
        true,
    ));
    check_fragmented_readers(
        &wire,
        1,
        &[
            format!("vcfg:lvl={},len=2", TEST_SPS_NALU[3] + 1),
            "acfg:1ch".into(),
            "v".into(),
            "a:1ch".into(),
            "acfg:2ch".into(),
            "a:2ch".into(),
            format!("vcfg:lvl={},len=4", TEST_SPS_NALU[3]),
            "v".into(),
        ],
    );
}

#[test]
fn one_init_preserves_preroll_when_tracks_arrive_in_separate_fragments() {
    let mut init = description_init(1);
    let (_, raw) = extract_top_level_boxes(&init).pop().unwrap();
    init.truncate(init.len() - raw.len() - 8);
    let mut movie = MovieBox::decode_exact(raw).unwrap();
    movie.tracks[1].edts = Some(EditBox {
        elst: Some(EditListBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![EditListEntry {
                segment_duration: 0,
                media_time: 1024,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            }],
        }),
    });
    init.extend(encode_box(FourCC::MOOV, &movie).unwrap());
    let video = len_prefixed_sample(TEST_IDR_NALU);
    let audio = [0x21, 0x10, 0x04, 0x60];
    for audio_first in [false, true] {
        let mut wire = init.clone();
        for (seq, send_audio) in [(1, audio_first), (2, !audio_first)] {
            let (v, a): (&[u8], &[u8]) = if send_audio {
                (&[], &audio)
            } else {
                (&video, &[])
            };
            wire.extend(fragment_with_payloads(seq, None, v, a, false));
        }
        let mut reader = Fmp4StreamDemuxEngine::new(Default::default());
        let mut frames = Vec::new();
        reader.push_bytes(&wire, &mut frames).unwrap();
        reader.finish_eof().unwrap();
        let clock = |video: bool| {
            frames
                .iter()
                .find(|frame| match frame {
                    MediaFrame::Video { .. } => video,
                    MediaFrame::Audio { .. } => !video,
                    _ => false,
                })
                .unwrap()
                .get_decode_timestamp_ns()
        };
        assert_eq!((clock(true), clock(false)), (21_333_333, 0));
    }
}

#[test]
fn first_fragment_applies_the_edit_on_the_clock_selected_by_tfhd() {
    let mut wire = description_init(1);
    let (_, raw) = extract_top_level_boxes(&wire).pop().unwrap();
    wire.truncate(wire.len() - raw.len() - 8);
    let mut movie = MovieBox::decode_exact(raw).unwrap();
    movie.mvhd.timescale = NonZeroU32::new(1000).unwrap();
    let audio = &mut movie.tracks[1];
    // mdhd and the default entry use 48 kHz. The first fragment actually
    // selects a 44.1 kHz AAC description with 10 ms preroll and 10 ms of audio.
    audio.mdia.minf.stbl.stsd.entries[1] = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(1, 44_100),
        esds: EsdsBox::from_aac_audio_specific_config(0, Bytes::from_static(&[0x12, 0x08]), 0),
        btrt: None,
        chnl: None,
    };
    audio.edts = Some(EditBox {
        elst: Some(EditListBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![EditListEntry {
                segment_duration: 10,
                media_time: 480,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            }],
        }),
    });
    wire.extend(encode_box(FourCC::MOOV, &movie).unwrap());
    for seq in [1, 2] {
        wire.extend(description_fragment(seq, Some(2), &two_byte_idr(), true));
    }
    let mut source = Mp4Demuxer::open(Cursor::new(wire), Default::default()).unwrap();
    let mut windows = Vec::new();
    while let Some(frame) = source.next_frame().unwrap() {
        if let MediaFrame::Audio { frame_info, .. } = frame {
            assert_eq!(frame_info.format.sample_rate, SampleRate::Hz44100);
            windows.push(
                frame_info
                    .presentation
                    .map(|p| (p.skip_samples, p.play_samples.unwrap().get())),
            );
        }
    }
    assert_eq!(windows, [Some((441, 441)), None]);
}

#[test]
fn invalid_trex_cannot_publish_startup_or_discard_a_pending_fragment() {
    use mp4_adapter::errors::Mp4AdapterError;
    for index in [0, 3] {
        let bad = description_init(index);
        assert!(matches!(
            Mp4Demuxer::open(Cursor::new(&bad), Mp4DemuxConfig::default()),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));
        assert!(matches!(
            Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&bad)), Mp4DemuxConfig::default()),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));
        let mut live = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut out = Vec::new();
        assert!(matches!(
            live.push_bytes(&bad, &mut out),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));
        assert!(out.is_empty() && live.file_info().is_none());
        live.push_bytes(&description_init(2), &mut out).unwrap();
        let fragment = description_fragment(1, None, &two_byte_idr(), true);
        let split = u32::from_be_bytes(fragment[..4].try_into().unwrap()) as usize;
        live.push_bytes(&fragment[..split], &mut out).unwrap();
        assert!(live.push_bytes(&bad, &mut out).is_err());
        assert!(!live.is_at_box_boundary());
        assert_eq!(live.file_info().unwrap().channels, Some(1));
    }
}

#[test]
fn invalid_later_traf_cannot_advance_an_earlier_tracks_clock() {
    use mp4_adapter::fragment::{TrackFragmentDefaults, resolve_moof_samples};
    let fragment = description_fragment(1, Some(1), &len_prefixed_sample(TEST_IDR_NALU), false);
    let (_, raw) = extract_top_level_boxes(&fragment).remove(0);
    let mut moof = MovieFragmentBox::decode_exact(raw).unwrap();
    moof.trafs[0].tfhd.default_sample_duration = Some(3_000);
    moof.trafs[1].tfhd.sample_description_index = Some(3);
    let mut video = TrackFragmentDefaults {
        track_id: 1,
        timescale: NonZeroU32::new(90_000).unwrap(),
        edit_shift_ns: 0,
        next_dts_ticks: Some(7),
        stsd_entry_count: 2,
        unsupported_essential_group: None,
    };
    let mut audio = TrackFragmentDefaults {
        track_id: 2,
        ..video.clone()
    };
    assert!(resolve_moof_samples(&moof, 0, Some(&mut video), Some(&mut audio), &[]).is_err());
    assert_eq!(
        (video.next_dts_ticks, audio.next_dts_ticks),
        (Some(7), Some(7))
    );
}

#[test]
fn a_lost_fragment_clock_requires_its_own_tfdt_even_with_known_offsets() {
    use std::collections::HashMap;

    use mp4_adapter::{
        errors::Mp4AdapterError,
        fragment::{TrackFragmentDefaults, index_fragment, resolve_moof_samples},
    };

    let init = description_init(1);
    let (_, raw) = extract_top_level_boxes(&init).remove(1);
    let defaults = MovieBox::decode_exact(raw).unwrap().mvex.unwrap().trexs;
    let fragment = description_fragment(1, None, &len_prefixed_sample(TEST_IDR_NALU), true);
    let (_, raw) = extract_top_level_boxes(&fragment).remove(0);
    let mut moof = MovieFragmentBox::decode_exact(raw).unwrap();
    moof.trafs[0].tfdt.as_mut().unwrap().base_media_decode_time = u64::MAX;
    let mut video = TrackFragmentDefaults {
        track_id: 1,
        timescale: NonZeroU32::new(90_000).unwrap(),
        edit_shift_ns: 0,
        next_dts_ticks: Some(7),
        stsd_entry_count: 2,
        unsupported_essential_group: None,
    };
    let mut audio = TrackFragmentDefaults {
        track_id: 2,
        timescale: NonZeroU32::new(48_000).unwrap(),
        ..video.clone()
    };
    let err =
        resolve_moof_samples(&moof, 0, Some(&mut video), Some(&mut audio), &defaults).unwrap_err();
    let Mp4AdapterError::FragmentLayout(issue) = err else {
        panic!("unexpected layout error {err:?}")
    };
    assert_eq!(
        (issue.track_id, issue.traf, issue.run, issue.sample),
        (1, 0, 0, 0)
    );
    assert_eq!(
        (video.next_dts_ticks, audio.next_dts_ticks),
        (Some(7), Some(7))
    );

    let mut tracks = HashMap::from([(1, video), (2, audio)]);
    let mut tfdt = moof.trafs[0].tfdt;
    for step in 0..2 {
        let index =
            index_fragment(moof.encode_to_bytes().unwrap(), 0, &mut tracks, &defaults).unwrap();
        assert_eq!(index.issues.len(), 1);
        assert_eq!(index.issues[0].track_id, 1);
        assert!(index.trailing_gaps.contains(&1));
        assert_eq!(tracks[&1].next_dts_ticks, None);
        assert_eq!(index.samples.len(), 1);
        assert_eq!(index.samples[0].track_id, 2);
        assert_eq!(index.samples[0].sample.clock.dts, step * 1024);
        for traf in &mut moof.trafs {
            traf.tfdt = None;
        }
    }
    tfdt.as_mut().unwrap().base_media_decode_time = 6000;
    moof.trafs[0].tfdt = tfdt;
    let recovered =
        index_fragment(moof.encode_to_bytes().unwrap(), 0, &mut tracks, &defaults).unwrap();
    assert!(recovered.issues.is_empty() && recovered.trailing_gaps.is_empty());
    assert_eq!(recovered.samples.len(), 2);
    assert_eq!(tracks[&1].next_dts_ticks, Some(9000));
    assert_eq!(tracks[&2].next_dts_ticks, Some(3072));
}

#[test]
fn an_empty_duration_traf_does_not_move_either_decode_cursor() {
    use mp4_adapter::fragment::{TrackFragmentDefaults, index_fragment, resolve_moof_samples};
    use std::collections::HashMap;

    let fragment = description_fragment(4, None, &len_prefixed_sample(TEST_IDR_NALU), true);
    let (_, raw) = extract_top_level_boxes(&fragment).remove(0);
    let mut moof = MovieFragmentBox::decode_exact(raw).unwrap();
    moof.trafs.truncate(1);
    let traf = &mut moof.trafs[0];
    traf.tfhd.full_header.flags |= TfhdFlags::DURATION_IS_EMPTY;
    traf.truns.clear();
    assert_eq!(traf.tfdt.unwrap().base_media_decode_time, 9_000);
    let mut video = TrackFragmentDefaults {
        track_id: 1,
        timescale: NonZeroU32::new(90_000).unwrap(),
        edit_shift_ns: 0,
        next_dts_ticks: Some(7),
        stsd_entry_count: 2,
        unsupported_essential_group: None,
    };
    let mut tracks = HashMap::from([(1, video.clone())]);
    assert!(
        resolve_moof_samples(&moof, 0, Some(&mut video), None, &[])
            .unwrap()
            .is_empty()
    );
    let index = index_fragment(moof.encode_to_bytes().unwrap(), 0, &mut tracks, &[]).unwrap();
    assert_eq!(index.declared_counts, [(1, 0)]);
    assert!(index.samples.is_empty());
    assert_eq!(video.next_dts_ticks, Some(7));
    assert_eq!(tracks[&1].next_dts_ticks, Some(7));
}

#[test]
fn empty_moof_commits_explicit_clocks_without_waiting_for_mdat() {
    let fragment = description_fragment(2, None, &len_prefixed_sample(TEST_IDR_NALU), true);
    let (_, raw) = extract_top_level_boxes(&fragment).remove(0);
    let mut moof = MovieFragmentBox::decode_exact(raw).unwrap();
    for traf in &mut moof.trafs {
        traf.truns.clear();
    }
    let mut wire = description_init(1);
    wire.extend(encode_box(FourCC::MOOF, &moof).unwrap());
    wire.extend(description_fragment(
        3,
        None,
        &len_prefixed_sample(TEST_IDR_NALU),
        false,
    ));
    let check = |frames: &[MediaFrame]| {
        assert!(
            matches!(frames, [MediaFrame::Audio { frame_info: a, .. }, MediaFrame::Video { frame_info: v, .. }]
            if a.timestamp_nano == 21_333_333 && v.timestamp.dts() == 33_333_333)
        );
    };
    let mut live = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out = Vec::new();
    live.push_bytes(&wire, &mut out).unwrap();
    live.finish_eof().unwrap();
    check(&out[3..]);

    let mut stream =
        Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&wire)), Mp4DemuxConfig::default()).unwrap();
    out.clear();
    while let Some(frame) = stream.next_frame().unwrap() {
        out.push(frame);
    }
    check(&out[3..]);
}

#[test]
fn failed_mdat_rolls_back_description_changes_and_implicit_clocks() {
    let mut start = description_init(1);
    start.extend(description_fragment(
        1,
        None,
        &len_prefixed_sample(TEST_IDR_NALU),
        true,
    ));
    // The mono config and sample sort before the invalid video sample.
    let bad = description_fragment(2, Some(2), &[0, 8, 0x65], true);
    let retry = description_fragment(3, Some(2), &two_byte_idr(), false);
    let check = |frames: &[MediaFrame]| {
        assert_eq!(
            summarize(frames),
            [
                "acfg:1ch".to_owned(),
                "a:1ch".to_owned(),
                format!("vcfg:lvl={},len=2", TEST_SPS_NALU[3] + 1),
                "v".to_owned(),
            ]
        );
        assert!(matches!(&frames[1], MediaFrame::Audio { frame_info, .. }
            if frame_info.timestamp_nano == 21_333_333));
        assert!(matches!(&frames[3], MediaFrame::Video { frame_info, .. }
            if frame_info.timestamp.dts() == 33_333_333));
    };
    let mut live = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut frames = Vec::new();
    live.push_bytes(&start, &mut frames).unwrap();
    frames.clear();
    assert!(live.push_bytes(&bad, &mut frames).is_err());
    assert!(frames.is_empty());
    live.push_bytes(&retry, &mut frames).unwrap();
    live.finish_eof().unwrap();
    check(&frames);

    let wire = [start, bad, retry].concat();
    let mut stream =
        Fmp4StreamDemuxer::open(NoSeek(Cursor::new(wire)), Mp4DemuxConfig::default()).unwrap();
    for _ in 0..5 {
        stream.next_frame().unwrap().unwrap();
    }
    assert!(stream.next_frame().is_err());
    frames.clear();
    while let Some(frame) = stream.next_frame().unwrap() {
        frames.push(frame);
    }
    check(&frames);
}

#[test]
fn out_of_range_tfhd_index_is_rejected_by_all_demuxers() {
    use mp4_adapter::errors::Mp4AdapterError;
    for bad_idx in [0u32, 3u32] {
        let mut bad_wire = description_init(1);
        bad_wire.extend(description_fragment(
            1,
            Some(bad_idx),
            &len_prefixed_sample(TEST_IDR_NALU),
            true,
        ));

        let mut seek = Mp4Demuxer::open(Cursor::new(&bad_wire), Mp4DemuxConfig::default()).unwrap();
        let mut stream =
            Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&bad_wire)), Mp4DemuxConfig::default())
                .unwrap();
        // Both readers expose the valid initialization prefix before the invalid moof.
        for _ in 0..3 {
            seek.next_frame().unwrap().unwrap();
            stream.next_frame().unwrap().unwrap();
        }
        assert!(matches!(
            seek.next_frame(),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));
        assert!(matches!(
            stream.next_frame(),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));

        let mut live = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut out = Vec::new();
        assert!(matches!(
            live.push_bytes(&bad_wire, &mut out),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));
        assert_eq!(out.len(), 3);
    }
}
