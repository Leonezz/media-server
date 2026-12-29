use super::*;

fn flat_movie(fast_start: bool, reverse_chunks: bool) -> Vec<u8> {
    let mut storage = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut storage);
    for frame in build_h264_and_opus_test_frames() {
        mux.write_frame(&frame).unwrap();
    }
    mux.finish().unwrap();
    let data = storage.into_inner();
    if !fast_start {
        return data;
    }
    fast_start_movie(data, reverse_chunks)
}

fn fast_start_movie(data: Vec<u8>, reverse_chunks: bool) -> Vec<u8> {
    edit_fast_start(data, |movie| {
        if reverse_chunks {
            for track in &mut movie.tracks {
                track.mdia.minf.stbl.stco.offsets.swap(0, 1);
            }
        }
    })
}

pub(super) fn edit_fast_start(data: Vec<u8>, edit: impl FnOnce(&mut MovieBox)) -> Vec<u8> {
    let boxes = extract_top_level_boxes(&data);
    let [
        (FourCC::FTYP, ftyp),
        (FourCC::MDAT, mdat),
        (FourCC::MOOV, moov),
    ] = boxes.as_slice()
    else {
        panic!("expected a flat movie")
    };
    let mut movie = MovieBox::decode_exact(moov.clone()).unwrap();
    edit(&mut movie);
    let ftyp = encode_raw_box(FourCC::FTYP, ftyp).unwrap();
    let old_media_start =
        data.len() - mdat.len() - encode_raw_box(FourCC::MOOV, moov).unwrap().len();
    let new_media_start = ftyp.len()
        + encode_box(FourCC::MOOV, &movie).unwrap().len()
        + encode_raw_box(FourCC::MDAT, &[]).unwrap().len();
    for track in &mut movie.tracks {
        for offset in &mut track.mdia.minf.stbl.stco.offsets {
            *offset += (new_media_start - old_media_start) as u64;
        }
    }
    [
        ftyp,
        encode_box(FourCC::MOOV, &movie).unwrap(),
        encode_raw_box(FourCC::MDAT, mdat).unwrap(),
    ]
    .concat()
}

#[test]
fn flat_empty_track_is_reported_and_cannot_shadow_a_populated_alternate() {
    use mp4_adapter::{demux::SkippedTrack, errors::Mp4AdapterError, fragment::FragmentTrackKind};

    let data = edit_fast_start(flat_movie(false, false), |movie| {
        let mut empty = movie.tracks[1].clone();
        empty.tkhd.track_id = 3;
        empty.tkhd.duration = 0;
        empty.mdia.mdhd.duration = 0;
        let stbl = &mut empty.mdia.minf.stbl;
        *stbl = empty_stbl(stbl.stsd.entries[0].clone());
        movie.tracks.insert(1, empty);
        movie.mvhd.next_track_id = 4;
    });
    let mut file = Mp4Demuxer::open(Cursor::new(&data), Default::default()).unwrap();
    let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&data[..]), Default::default()).unwrap();
    for info in [file.file_info(), pipe.file_info()] {
        assert_eq!(info.audio_track_id, Some(2));
        assert_eq!(info.total_audio_samples, 4);
        assert_eq!(
            info.skipped_track_details,
            [SkippedTrack {
                track_id: 3,
                kind: FragmentTrackKind::Audio,
                reason: "mp4.empty_track",
            }]
        );
    }
    let mut count = 0;
    while let Some(expected) = file.next_frame().unwrap() {
        let actual = pipe.next_frame().unwrap().unwrap();
        if let MediaFrame::Audio { payload, .. } = expected {
            assert!(matches!(actual, MediaFrame::Audio { payload: got, .. } if got == payload));
            count += 1;
        }
    }
    assert_eq!(count, 4);
    assert!(pipe.next_frame().unwrap().is_none());
    let explicit = Mp4DemuxConfig {
        audio_track_id: Some(3),
        ..Default::default()
    };
    assert!(matches!(
        Mp4Demuxer::open(Cursor::new(&data), explicit.clone()),
        Err(Mp4AdapterError::EmptyTrack(3))
    ));
    assert!(matches!(
        Fmp4StreamDemuxer::open(NoSeek(&data[..]), explicit),
        Err(Mp4AdapterError::EmptyTrack(3))
    ));
}

#[test]
fn flat_inventory_playback_omits_only_the_empty_kind() {
    use mp4_adapter::demux::Mp4File;

    for empty in [0, 1] {
        let data = edit_fast_start(flat_movie(false, false), |movie| {
            let track = &mut movie.tracks[empty];
            track.tkhd.duration = 0;
            track.mdia.mdhd.duration = 0;
            track.edts = None;
            let stbl = &mut track.mdia.minf.stbl;
            *stbl = empty_stbl(stbl.stsd.entries[0].clone());
        });
        let mut file = Mp4File::scan(Cursor::new(&data)).unwrap();
        let inventory = file.inventory_tracks().unwrap().remove(0);
        assert_eq!(inventory.tracks.len(), 2);
        assert_eq!(inventory.tracks[empty].sample_count, 0);
        let config = inventory.demux_config();
        assert_eq!(config.video_track_id, (empty == 1).then_some(1));
        assert_eq!(config.audio_track_id, (empty == 0).then_some(2));
        assert_eq!(config.include_video, empty == 1);
        assert_eq!(config.include_audio, empty == 0);
        let mut demux = file.demux(config).unwrap();
        let mut count = 0;
        while let Some(frame) = demux.next_frame().unwrap() {
            if !frame.is_metadata() && !frame.is_sequence_header() {
                assert_eq!(frame.is_audio(), empty == 0);
                count += 1;
            }
        }
        assert!(count > 0);
    }
}

#[test]
fn all_empty_flat_movie_is_not_a_fragment_initialization_on_stdin() {
    use mp4_adapter::errors::Mp4AdapterError;

    let data = edit_fast_start(flat_movie(false, false), |movie| {
        assert!(!movie.has_mvex());
        movie.mvhd.duration = 0;
        for track in &mut movie.tracks {
            track.tkhd.duration = 0;
            track.mdia.mdhd.duration = 0;
            track.edts = None;
            let stbl = &mut track.mdia.minf.stbl;
            *stbl = empty_stbl(stbl.stsd.entries[0].clone());
        }
    });
    for (audio_track_id, expected) in [(Some(2), 2), (None, 1)] {
        let config = Mp4DemuxConfig {
            audio_track_id,
            ..Default::default()
        };
        assert!(matches!(
            Mp4Demuxer::open(Cursor::new(&data), config.clone()),
            Err(Mp4AdapterError::EmptyTrack(id)) if id == expected
        ));
        assert!(matches!(
            Fmp4StreamDemuxer::open(NoSeek(&data[..]), config),
            Err(Mp4AdapterError::EmptyTrack(id)) if id == expected
        ));
    }
}

#[test]
fn fast_start_index_budget_charges_only_selected_tracks_before_expansion() {
    use mp4_adapter::{errors::Mp4AdapterError, timeline::IndexedSample};

    // The audio index alone fits, but adding four video samples exceeds
    // the shared budget. No large table or media allocation is necessary.
    let data = edit_fast_start(flat_movie(false, false), |movie| {
        let audio = &mut movie.tracks[1].mdia.minf.stbl;
        audio.stsz.mode = SampleSizeMode::Uniform {
            sample_size: NonZeroU32::new(1).unwrap(),
            sample_count: ((512 * 1024 * 1024) / size_of::<IndexedSample>()) as u32,
        };
    });
    assert!(matches!(
        Fmp4StreamDemuxer::open(NoSeek(&data[..]), Default::default()),
        Err(Mp4AdapterError::SeekRequired {
            layout: "sample_index_budget"
        })
    ));
    let config = Mp4DemuxConfig {
        include_audio: false,
        ..Default::default()
    };
    let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&data[..]), config).unwrap();
    assert_eq!(pipe.file_info().audio_track_id, None);
    assert!(pipe.file_info().skipped_track_details.is_empty());
    assert!(pipe.file_info().skipped_tracks.is_none());
    let video = std::iter::from_fn(|| pipe.next_frame().unwrap())
        .filter(|frame| matches!(frame, MediaFrame::Video { .. }))
        .count();
    assert_eq!(video, 4);
    assert_eq!(pipe.bytes_read(), data.len() as u64);
}

#[test]
fn neither_implicit_nor_explicit_sync_flags_can_promote_dependent_avc_samples() {
    for all_sync in [true, false] {
        let mut frames = build_h264_and_opus_test_frames();
        let mut flat = Cursor::new(Vec::new());
        let mut file = Mp4Muxer::new(&mut flat);
        let mut fragments = Vec::new();
        let mut stream = Fmp4Muxer::new(&mut fragments, Fmp4MuxConfig::default());
        for frame in &mut frames {
            // Model a bad source with either no stss (all sync), explicit
            // stss entries, or sync flags on the first sample of each run.
            if let MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::H264 { nal_units },
            } = frame
            {
                nal_units[0] = NalUnit::decode_exact(TEST_NON_IDR_NALU).unwrap();
                if all_sync {
                    frame_info.frame_type = FrameType::KeyFrame;
                }
            }
            file.write_frame(frame).unwrap();
            stream.write_frame(frame).unwrap();
        }
        file.finish().unwrap();
        stream.finish().unwrap();
        let movie = fast_start_movie(flat.into_inner(), false);
        let boxes = extract_top_level_boxes(&movie);
        let moov = MovieBox::decode_exact(boxes[1].1.clone()).unwrap();
        assert_eq!(moov.tracks[0].mdia.minf.stbl.stss.is_none(), all_sync);
        for bytes in [movie, fragments] {
            let mut file =
                Mp4Demuxer::open(Cursor::new(&bytes), Mp4DemuxConfig::default()).unwrap();
            let mut pipe =
                Fmp4StreamDemuxer::open(NoSeek(&bytes[..]), Mp4DemuxConfig::default()).unwrap();
            let mut count = 0;
            while let Some(frame) = file.next_frame().unwrap() {
                let streamed = pipe.next_frame().unwrap().unwrap();
                if matches!(frame, MediaFrame::Video { .. }) {
                    count += 1;
                    for output in [frame, streamed] {
                        assert!(matches!(output, MediaFrame::Video { .. }));
                        assert!(!output.is_video_key_frame());
                    }
                }
            }
            assert_eq!(count, 4);
            assert!(pipe.next_frame().unwrap().is_none());
        }
    }
}

#[test]
fn fast_start_pipe_and_file_emit_identical_interleaved_sample_clocks() {
    let data = flat_movie(true, false);
    let mut seekable = Mp4Demuxer::open(Cursor::new(&data), Mp4DemuxConfig::default()).unwrap();
    let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&data[..]), Mp4DemuxConfig::default()).unwrap();
    assert!(!pipe.file_info().is_fragmented);
    assert!(pipe.bytes_read() < data.len() as u64);
    let mut counts = (0, 0);
    while let Some(expected) = seekable.next_frame().unwrap() {
        let actual = pipe.next_frame().unwrap().unwrap();
        assert_eq!(
            std::mem::discriminant(&actual),
            std::mem::discriminant(&expected)
        );
        assert_eq!(
            actual.get_presentation_timestamp_ns(),
            expected.get_presentation_timestamp_ns()
        );
        assert_eq!(
            actual.get_decode_timestamp_ns(),
            expected.get_decode_timestamp_ns()
        );
        assert_eq!(actual.is_video_key_frame(), expected.is_video_key_frame());
        match (actual, expected) {
            (MediaFrame::Audio { payload, .. }, MediaFrame::Audio { payload: other, .. }) => {
                counts.1 += 1;
                assert_eq!(payload, other);
            }
            (MediaFrame::Video { payload, .. }, MediaFrame::Video { payload: other, .. }) => {
                counts.0 += 1;
                assert_eq!(payload.bytes_cnt(0), other.bytes_cnt(0));
            }
            _ => {}
        }
    }
    assert_eq!(counts, (4, 4));
    assert!(pipe.next_frame().unwrap().is_none());
    assert_eq!(pipe.bytes_read(), data.len() as u64);
}

#[test]
fn late_moov_and_backward_chunks_need_seeking_but_truncation_is_a_data_error() {
    use mp4_adapter::errors::Mp4AdapterError;
    for (fast, reverse, expected) in [
        (false, false, "media_before_moov"),
        (true, true, "backward_sample"),
    ] {
        let data = flat_movie(fast, reverse);
        assert!(matches!(
            Fmp4StreamDemuxer::open(NoSeek(&data[..]), Default::default()),
            Err(Mp4AdapterError::SeekRequired { layout }) if layout == expected
        ));
    }
    let mut data = flat_movie(true, false);
    data.pop();
    let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&data[..]), Default::default()).unwrap();
    let err = loop {
        match pipe.next_frame() {
            Ok(Some(_)) => {}
            Ok(None) => panic!("the last sample was truncated"),
            Err(e) => break e,
        }
    };
    assert!(matches!(err, Mp4AdapterError::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof));
}

#[test]
fn mux_and_demux_standard_mp4_h264_bframes_and_opus_roundtrip() {
    let frames = build_h264_and_opus_test_frames();
    let mut cursor = Cursor::new(Vec::new());
    let mut muxer = Mp4Muxer::new(&mut cursor);
    for frame in &frames {
        muxer.write_frame(frame).unwrap();
    }
    let stats = muxer.finish().unwrap();
    assert_eq!(stats.video_frames, 4);
    assert_eq!(stats.audio_frames, 4);
    assert_eq!(stats.fragments_written, 0);

    let bytes = cursor.into_inner();
    let mut demuxer = Mp4Demuxer::open(Cursor::new(bytes), Mp4DemuxConfig::default()).unwrap();
    assert!(!demuxer.file_info().is_fragmented);
    assert_eq!(demuxer.file_info().total_video_samples, 4);
    assert_eq!(demuxer.file_info().total_audio_samples, 4);

    let mut video_out = Vec::new();
    let mut audio_out = 0usize;
    let mut saw_vcfg = false;
    let mut saw_acfg = false;
    while let Some(frame) = demuxer.next_frame().unwrap() {
        match frame {
            MediaFrame::VideoConfig { config, .. } => {
                assert!(matches!(*config, VideoConfig::H264(_)));
                saw_vcfg = true;
            }
            MediaFrame::AudioConfig { config, .. } => {
                assert!(matches!(*config, AudioConfig::Opus(_)));
                saw_acfg = true;
            }
            MediaFrame::Video { frame_info, .. } => {
                video_out.push((
                    frame_info.frame_type,
                    frame_info.timestamp.dts(),
                    frame_info.timestamp.pts(),
                ));
            }
            MediaFrame::Audio { .. } => {
                audio_out += 1;
            }
            MediaFrame::Metadata { .. } => {}
        }
    }
    assert!(saw_vcfg && saw_acfg);
    assert_eq!(video_out.len(), 4);
    assert_eq!(audio_out, 4);
    assert_eq!(video_out[0].0, FrameType::KeyFrame);
    assert!(video_out[0].2 > video_out[0].1); // CTS > 0 preserved
    assert_eq!(video_out[1].0, FrameType::CodedFrames);
    assert_eq!(video_out[2].0, FrameType::KeyFrame);
}

#[test]
fn mux_and_demux_fmp4_non_seekable_roundtrip() {
    let frames = build_h264_and_opus_test_frames();
    let mut out = Vec::new();
    let mut muxer = Fmp4Muxer::new(&mut out, Fmp4MuxConfig::default());
    for frame in &frames {
        muxer.write_frame(frame).unwrap();
    }
    let stats = muxer.finish().unwrap();
    assert_eq!(stats.video_frames, 4);
    assert_eq!(stats.audio_frames, 4);
    assert_eq!(stats.fragments_written, 2);
    assert!(!out.is_empty());

    // mvex is sufficient for immediate selection on a live pipe. Opening
    // must not need a moof or a probe for EOF.
    let init_len = extract_top_level_boxes(&out)
        .into_iter()
        .take_while(|(kind, _)| *kind != FourCC::MOOF)
        .map(|(kind, data)| encode_raw_box(kind, &data).unwrap().len())
        .sum::<usize>();
    let init = Fmp4StreamDemuxer::open(
        NoSeek(&out[..init_len]),
        Mp4DemuxConfig {
            audio_track_id: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(init.file_info().is_fragmented);
    assert_eq!(init.file_info().audio_track_id, Some(2));
    assert_eq!(init.bytes_read(), init_len as u64);

    // Stream demuxer over sequential non-seekable reader.
    let mut stream_demuxer =
        Fmp4StreamDemuxer::open(Cursor::new(&out), Mp4DemuxConfig::default()).unwrap();
    let mut stream_video = 0usize;
    let mut stream_audio = 0usize;
    while let Some(frame) = stream_demuxer.next_frame().unwrap() {
        match frame {
            MediaFrame::Video { .. } => stream_video += 1,
            MediaFrame::Audio { .. } => stream_audio += 1,
            _ => {}
        }
    }
    assert_eq!(stream_video, 4);
    assert_eq!(stream_audio, 4);

    // Seekable demuxer over the same fMP4 bytes.
    let mut seek_demuxer = Mp4Demuxer::open(Cursor::new(&out), Mp4DemuxConfig::default()).unwrap();
    assert!(seek_demuxer.file_info().is_fragmented);
    let mut seek_video = 0usize;
    let mut seek_audio = 0usize;
    while let Some(frame) = seek_demuxer.next_frame().unwrap() {
        match frame {
            MediaFrame::Video { .. } => seek_video += 1,
            MediaFrame::Audio { .. } => seek_audio += 1,
            _ => {}
        }
    }
    assert_eq!(seek_video, 4);
    assert_eq!(seek_audio, 4);
}

#[test]
fn tref_free_space_keeps_samples_readable_from_file_pipe_and_incremental_input() {
    use mp4_formats::{
        boxes::moov::MovieInventory,
        header::{BoxHeader, RawBox, parse_child_boxes},
    };

    fn join(boxes: Vec<RawBox>) -> Bytes {
        boxes
            .into_iter()
            .flat_map(|b| b.encode_to_bytes().unwrap())
            .collect()
    }

    fn counts(frames: impl Iterator<Item = MediaFrame>) -> (usize, usize) {
        let (mut video, mut audio) = (0, 0);
        for frame in frames {
            match frame {
                MediaFrame::Video { .. } => video += 1,
                MediaFrame::Audio { .. } => audio += 1,
                _ => {}
            }
        }
        (video, audio)
    }

    let mut bytes = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut bytes, Fmp4MuxConfig::default());
    for frame in build_h264_and_opus_test_frames() {
        mux.write_frame(&frame).unwrap();
    }
    mux.finish().unwrap();
    let bytes = Bytes::from(bytes);
    // Insert the wire fixture without going through the typed reference writer.
    // The fragments use moof-relative offsets, so extending moov keeps them valid.
    let tref = b"\0\0\0\x20tref\0\0\0\x0cthmb\0\0\0\x02\0\0\0\x0cfree\0\0\0\0";
    let padded = [
        b"\0\0\0\x44tref".as_slice(),
        &tref[8..],
        b"\0\0\0\x08free\0\0\0\x01skip\0\0\0\0\0\0\0\x13abc\0\0\0\x09skip\xff",
    ]
    .concat();
    for tref in [tref.as_slice(), &padded] {
        let mut boxes = parse_child_boxes(bytes.clone()).unwrap();
        let moov = boxes
            .iter_mut()
            .find(|b| b.header.box_type == FourCC::MOOV)
            .unwrap();
        let mut children = parse_child_boxes(moov.payload.clone()).unwrap();
        let track = children
            .iter_mut()
            .find(|b| b.header.box_type == FourCC::TRAK)
            .unwrap();
        let (header, _) = BoxHeader::decode_prefix(&track.payload[..]).unwrap();
        assert_eq!(header.box_type, FourCC::TKHD);
        let (tkhd, rest) = track
            .payload
            .split_at(header.total_size().unwrap() as usize);
        track.payload = [tkhd, tref, rest].concat().into();
        moov.payload = join(children);

        let report = MovieInventory::inspect(moov.payload.clone());
        assert!(report.tree.diagnostics.is_empty());
        let inventory = report.parsed.unwrap();
        assert_eq!(inventory.tracks[0].movie_index, Some(0));
        let entry = &inventory.tracks[0].entries[0];
        assert_eq!(
            &moov.payload[entry.range.start + 4..entry.range.start + 8],
            b"avc1"
        );
        let references = &inventory.movie.tracks[0].tref.as_ref().unwrap().references;
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].track_ids, [2]);
        let wire = join(boxes);

        let mut file = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
        assert_eq!(
            counts(std::iter::from_fn(|| file.next_frame().unwrap())),
            (4, 4)
        );
        let mut pipe = Fmp4StreamDemuxer::open(NoSeek(&wire[..]), Default::default()).unwrap();
        assert_eq!(
            counts(std::iter::from_fn(|| pipe.next_frame().unwrap())),
            (4, 4)
        );
        let mut live = Fmp4StreamDemuxEngine::new(Default::default());
        let mut frames = Vec::new();
        for byte in wire.chunks(1) {
            live.push_bytes(byte, &mut frames).unwrap();
        }
        live.finish_eof().unwrap();
        assert_eq!(counts(frames.into_iter()), (4, 4));
    }
}

#[test]
fn reinitialized_recording_rewinds_the_description_and_box_identity_together() {
    let mut bytes = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut bytes, Fmp4MuxConfig::default());
    for frame in build_h264_and_opus_test_frames() {
        mux.write_frame(&frame).unwrap();
    }
    mux.finish().unwrap();
    let len = bytes.len();
    bytes.extend_from_within(..);
    let mut demux = Mp4Demuxer::open(Cursor::new(bytes), Default::default()).unwrap();
    for _ in 0..2 {
        let mut counts = [0; 2];
        while let Some(sample) = demux.next_frame_with_source().unwrap() {
            let init = demux.boxes()[sample.init_box];
            let epoch = usize::from(init.start >= len as u64);
            if let Some(mdat) = sample.media_box {
                assert_eq!(epoch, usize::from(demux.boxes()[mdat].start >= len as u64));
                counts[epoch] += 1;
            }
        }
        assert_eq!(counts, [8, 8]);
        demux.rewind().unwrap();
    }
}

#[test]
fn sans_io_live_fmp4_mux_and_byte_by_byte_demux_roundtrip() {
    let frames = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig::default()).unwrap();

    let mut wire = Vec::new();
    for frame in &frames {
        if let Some(chunk) = mux.push_frame(frame).unwrap() {
            wire.extend_from_slice(&chunk);
        }
    }
    if let Some(tail) = mux.flush().unwrap() {
        wire.extend_from_slice(&tail);
    }
    assert!(mux.init_emitted());
    assert!(mux.stats().fragments_written >= 2);

    // Feed byte-by-byte plus auxiliary `styp` & `free` boxes into Sans-I/O demux engine.
    let styp = encode_box(
        FourCC::STYP,
        &FileTypeBox {
            major_brand: FourCC::MSDH,
            minor_version: 0,
            compatible_brands: vec![FourCC::MSDH, FourCC::ISO5],
        },
    )
    .unwrap();
    let free = encode_raw_box(FourCC::FREE, &[0u8; 8]).unwrap();
    let mut full_wire = Vec::new();
    full_wire.extend_from_slice(&wire);
    full_wire.extend_from_slice(&styp);
    full_wire.extend_from_slice(&free);

    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_frames = Vec::new();
    let mut seen_boxes = Vec::new();
    for byte in full_wire.chunks(1) {
        demux
            .push_bytes_with_boxes(byte, &mut out_frames, |fourcc, raw| {
                seen_boxes.push((fourcc, raw.len()));
            })
            .unwrap();
    }
    demux.finish_eof().unwrap();

    let info = demux.file_info().unwrap();
    assert!(info.is_fragmented);
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::OPUS));
    assert!(seen_boxes.iter().any(|(c, _)| *c == FourCC::FTYP));
    assert!(seen_boxes.iter().any(|(c, _)| *c == FourCC::MOOV));
    assert!(seen_boxes.iter().any(|(c, _)| *c == FourCC::MOOF));
    assert!(seen_boxes.iter().any(|(c, _)| *c == FourCC::MDAT));

    let v_count = out_frames
        .iter()
        .filter(|f| matches!(f, MediaFrame::Video { .. }))
        .count();
    let a_count = out_frames
        .iter()
        .filter(|f| matches!(f, MediaFrame::Audio { .. }))
        .count();
    assert_eq!(v_count, 4);
    assert_eq!(a_count, 4);

    // Reject truncated trailing box and oversized box pre-allocation.
    let mut trunc_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut tmp = Vec::new();
    trunc_demux
        .push_bytes(&wire[..wire.len() - 3], &mut tmp)
        .unwrap();
    use mp4_adapter::errors::Mp4AdapterError;
    use yams_diagnostics::Diagnostic;
    let truncated = trunc_demux.finish_eof().unwrap_err();
    assert!(
        matches!(truncated,Mp4AdapterError::TruncatedBox{offset,buffered}
        if offset == trunc_demux.bytes_consumed() && buffered==trunc_demux.buffered_bytes() && buffered>0)
    );
    assert_eq!(truncated.diagnostic().unwrap().code(), "mp4.truncated_box");
    let mdat_start = seen_boxes
        .iter()
        .take_while(|(kind, _)| *kind != FourCC::MDAT)
        .map(|(_, len)| *len)
        .sum::<usize>();
    let mut pending = Fmp4StreamDemuxEngine::new(Default::default());
    pending
        .push_bytes(&full_wire[..mdat_start], &mut Vec::new())
        .unwrap();
    let missing = pending.finish_eof().unwrap_err();
    assert!(
        matches!(missing,Mp4AdapterError::TruncatedFragment{offset} if offset==mdat_start as u64)
    );
    assert_eq!(missing.diagnostic().unwrap().code(), "mp4.missing_mdat");
    assert!(truncated.is_truncated_fragment() && missing.is_truncated_fragment());
    assert!(!Mp4AdapterError::MissingMoov.is_truncated_fragment());

    let small_cfg = Fmp4StreamDemuxConfig {
        max_box_size: 64,
        ..Default::default()
    };
    let mut capped = Fmp4StreamDemuxEngine::new(small_cfg);
    assert!(capped.push_bytes(&wire[..40], &mut tmp).is_err());
}

#[test]
fn rfc6381_codec_strings_cover_supported_sample_entries() {
    use mp4_formats::{boxes::VisualSampleExtensions, descriptors::EsdsBox, header::FullBoxHeader};

    let avc = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(1280, 720),
        avcc: Bytes::from_static(&[1, 0x64, 0x00, 0x1F, 0xFF, 0xE1]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert_eq!(rfc6381_codec_string(&avc).as_deref(), Some("avc1.64001f"));

    let hevc = SampleEntry::Hevc {
        kind: HevcSampleEntryKind::Hvc1,
        visual: VisualSampleEntryHeader::new(1920, 1080),
        hvcc: hvcc_bytes(),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let hevc_str = rfc6381_codec_string(&hevc).unwrap();
    assert!(hevc_str.starts_with("hvc1."), "got {hevc_str}");

    let av1 = SampleEntry::Av1 {
        visual: VisualSampleEntryHeader::new(1280, 720),
        av1c: Bytes::from_static(&[0x81, 0x08, 0x0C, 0x00]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert_eq!(rfc6381_codec_string(&av1).as_deref(), Some("av01.0.08M.08"));

    let vp9 = SampleEntry::Vp9 {
        visual: VisualSampleEntryHeader::new(1280, 720),
        vpcc: Bytes::from_static(&[1, 0, 0, 0, 0, 31, 0x82, 1, 1, 1, 0, 0]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    assert_eq!(rfc6381_codec_string(&vp9).as_deref(), Some("vp09.00.31.08"));

    let aac = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(
            1,
            Bytes::from_static(&[0x11, 0x90]),
            128_000,
        ),
        btrt: None,
        chnl: None,
    };
    assert_eq!(rfc6381_codec_string(&aac).as_deref(), Some("mp4a.40.2"));

    let opus = SampleEntry::Opus {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        dops: Bytes::new(),
        btrt: None,
        chnl: None,
    };
    assert_eq!(rfc6381_codec_string(&opus).as_deref(), Some("Opus"));
    let _ = FullBoxHeader::new(0, 0);
}

#[test]
fn av1_codec_string_uses_nclx_then_sequence_color_and_keeps_sampling() {
    use codec_av1::{
        av1c::Av1CodecConfigurationRecord,
        seq::{Av1ColorConfig, Av1SequenceHeader},
    };
    use mp4_formats::boxes::{ColourInformationBox, ColourType};

    let codec = |av1c: &[u8], colour_type: Option<ColourType>| {
        rfc6381_codec_string(&SampleEntry::Av1 {
            visual: VisualSampleEntryHeader::new(1, 1),
            av1c: Bytes::copy_from_slice(av1c),
            pasp: None,
            btrt: None,
            visual_ext: VisualSampleExtensions {
                colr: colour_type.map(|colour_type| ColourInformationBox { colour_type }),
                ..Default::default()
            },
        })
    };
    let nclx = |[cp, tc, mc]: [u16; 3], full_range_flag| {
        Some(ColourType::Nclx {
            colour_primaries: cp,
            transfer_characteristics: tc,
            matrix_coefficients: mc,
            full_range_flag,
        })
    };

    // Explicitly signalled unspecified colour is distinct from an absent description.
    let mut seq = Av1SequenceHeader::parse_payload(&[0x18, 0, 0, 0x11]).unwrap();
    seq.color_config = Av1ColorConfig {
        color_description_present: true,
        ..Default::default()
    };
    let config = Av1CodecConfigurationRecord::try_from(&seq)
        .unwrap()
        .encode_to_bytes()
        .unwrap();
    for colour_type in [
        None,
        Some(ColourType::Nclc {
            colour_primaries: 1,
            transfer_characteristics: 1,
            matrix_coefficients: 1,
        }),
        Some(ColourType::RestrictedIcc(Bytes::new())),
    ] {
        assert_eq!(
            codec(&config, colour_type).as_deref(),
            Some("av01.0.00M.08.0.110.02.02.02.0")
        );
    }
    assert_eq!(
        codec(&config, nclx([1, 1, 1], false)).as_deref(),
        Some("av01.0.00M.08")
    );
    assert_eq!(
        codec(&config[..4], nclx([2, 2, 2], false)).as_deref(),
        Some("av01.0.00M.08.0.110.02.02.02.0")
    );
    let high_444 = [0x81, 0x28, 0x00, 0x00];
    assert_eq!(
        codec(&high_444, nclx([1, 1, 1], false)).as_deref(),
        Some("av01.1.08M.08.0.000.01.01.01.0")
    );
    assert_eq!(
        codec(&high_444, nclx([9, 16, 9], true)).as_deref(),
        Some("av01.1.08M.08.0.000.09.16.09.1")
    );

    for values in [
        [0, 1, 1],
        [100, 1, 1],
        [257, 1, 1],
        [1, 257, 1],
        [1, 1, 257],
    ] {
        assert_eq!(codec(&config, nclx(values, false)), None);
    }
    // A colour override cannot make a malformed record or a truncated OBU valid.
    let main_444 = [0x81, 0x08, 0, 0];
    for damaged in [&config[..3], &config[..config.len() - 1], &main_444] {
        assert_eq!(codec(damaged, nclx([1, 1, 1], false)), None);
        assert_eq!(codec(damaged, None), None);
    }
}

#[test]
fn cmaf_segmenter_parts_and_segments_demux_roundtrip() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr_payload = match &base[2] {
        MediaFrame::Video { payload, .. } => payload.clone(),
        _ => unreachable!(),
    };
    let p_payload = base
        .iter()
        .find_map(|f| match f {
            MediaFrame::Video {
                frame_info,
                payload,
            } if frame_info.frame_type != FrameType::KeyFrame => Some(payload.clone()),
            _ => None,
        })
        .unwrap();

    let mut feed = vec![vcfg, acfg];
    let step_ns = 100_000_000u64;
    for idx in 0..14u64 {
        let ts_ns = idx * step_ns;
        let is_idr = idx % 6 == 0;
        feed.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                if is_idr {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(ts_ns),
            ),
            payload: if is_idr {
                idr_payload.clone()
            } else {
                p_payload.clone()
            },
        });
        feed.push(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ts_ns,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x05]),
        });
    }

    let mut segmenter = CmafSegmenter::new(CmafSegmenterConfig {
        min_segment_duration_ns: 450_000_000,
        target_segment_duration_ns: 1_000_000_000,
        part_target_duration_ns: 180_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut init_seg = None;
    let mut parts = Vec::new();
    let mut segments = Vec::new();
    for frame in &feed {
        for ev in segmenter.push_frame(frame).unwrap() {
            match ev {
                CmafEvent::Init(i) => init_seg = Some(i),
                CmafEvent::Part(p) => parts.push(p),
                CmafEvent::Segment(s) => segments.push(s),
            }
        }
    }
    for ev in segmenter.finish().unwrap() {
        match ev {
            CmafEvent::Init(i) => init_seg = Some(i),
            CmafEvent::Part(p) => parts.push(p),
            CmafEvent::Segment(s) => segments.push(s),
        }
    }

    let init = init_seg.expect("expected CMAF init segment");
    assert!(init.has_video && init.has_audio);
    assert_eq!(init.video_dimensions, Some((256, 240)));
    assert!(
        init.codecs_attr()
            .as_deref()
            .is_some_and(|c| c.starts_with("avc1.") && c.ends_with(",Opus"))
    );
    assert!(parts.len() >= 4);
    assert!(segments.len() >= 2);
    assert!(parts.iter().any(|p| p.independent));
    assert!(parts.iter().any(|p| !p.independent));
    assert_eq!(
        segments.iter().map(|s| s.msn).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(segments[0].start_ns, 0);
    assert!(
        segments
            .windows(2)
            .all(|w| w[1].start_ns == w[0].start_ns + w[0].duration_ns)
    );

    // 1. Demux init + all low-latency parts
    let mut parts_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_part_frames = Vec::new();
    parts_demux
        .push_bytes(&init.bytes, &mut out_part_frames)
        .unwrap();
    for p in &parts {
        parts_demux
            .push_bytes(&p.bytes, &mut out_part_frames)
            .unwrap();
    }
    parts_demux.finish_eof().unwrap();
    let p_videos: Vec<u64> = out_part_frames
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.dts()),
            _ => None,
        })
        .collect();
    let p_audios = out_part_frames
        .iter()
        .filter(|f| matches!(f, MediaFrame::Audio { .. }))
        .count();
    assert_eq!(p_videos.len(), 14);
    assert_eq!(p_audios, 14);
    assert!(p_videos.windows(2).all(|w| w[1] >= w[0]));

    // 2. Demux init + all completed segments
    let mut seg_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut out_seg_frames = Vec::new();
    seg_demux
        .push_bytes(&init.bytes, &mut out_seg_frames)
        .unwrap();
    for s in &segments {
        seg_demux.push_bytes(&s.bytes, &mut out_seg_frames).unwrap();
    }
    seg_demux.finish_eof().unwrap();
    assert_eq!(
        out_seg_frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        14
    );
    assert_eq!(
        out_seg_frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Audio { .. }))
            .count(),
        14
    );
}
