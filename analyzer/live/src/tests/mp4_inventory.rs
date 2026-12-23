use analyzer_core::{ExportTracks, FrameKind, TrackId, TrackKind};
use analyzer_inputs::Movie;
use analyzer_inputs::MovieInventory;
use analyzer_inputs::SampleFraming;
use mp4_formats::mp4_box::Mp4Box;
use wire_codec::{WireDecode, WireEncode};

use super::*;

fn whole(session: &AnalysisSession) -> ExportRange {
    ExportRange {
        start_frame: 0,
        end_frame: session.frames.len() - 1,
        snap_to_gop_idr: false,
    }
}

// Keep every original sample, including its exact bytes and relative position
// in mdat. Only moof-relative data offsets move when the test adds a field.
fn edit_fragmented(mut edit: impl FnMut(&mut Mp4Box)) -> Bytes {
    let raw = sample_fmp4();
    let original = analyzer_inputs::Inputs::from_bytes("original", raw.clone(), None).unwrap();
    let mut result = Vec::new();
    for packet in &original.packets {
        let bytes = raw.slice(packet.byte_range.clone());
        let mut item = Mp4Box::decode_exact(bytes.clone()).unwrap();
        edit(&mut item);
        let delta = item.encode_to_bytes().unwrap().len() as i32 - bytes.len() as i32;
        if let Mp4Box::Moof(moof) = &mut item {
            for traf in &mut moof.trafs {
                for run in &mut traf.truns {
                    if let Some(offset) = &mut run.data_offset {
                        *offset += delta;
                    }
                }
            }
        }
        result.extend_from_slice(&item.encode_to_bytes().unwrap());
    }
    result.into()
}

#[test]
fn explicit_tracks_control_preview_keyframe_alignment_and_written_samples() {
    // Two tracks of each kind share sample bytes but have independent IDs.
    // An extra empty track has a description and no traf.
    let raw = edit_fragmented(|item| match item {
        Mp4Box::Moov(movie) => {
            let mut tracks = movie.tracks.clone();
            for track in &mut tracks {
                track.tkhd.track_id += 10;
            }
            movie.tracks.extend(tracks);
            let mut empty = movie.tracks[0].clone();
            empty.tkhd.track_id = 31;
            movie.tracks.push(empty);
            let defaults = &mut movie.mvex.as_mut().unwrap().trexs;
            let mut extras = defaults.clone();
            for item in &mut extras {
                item.track_id += 10;
            }
            defaults.extend(extras);
        }
        Mp4Box::Moof(moof) => {
            let mut copies = moof.trafs.clone();
            for traf in &mut copies {
                traf.tfhd.track_id += 10;
            }
            moof.trafs.extend(copies);
        }
        _ => {}
    });
    let session = analyzer_inputs::Inputs::from_bytes("four", raw, None).unwrap();
    assert_eq!(session.tracks.len(), 5);
    let ids = |kind| {
        session
            .tracks
            .iter()
            .take(4)
            .filter(|t| t.kind == kind)
            .map(|t| t.id)
            .collect::<Vec<_>>()
    };
    let video = ids(TrackKind::Video);
    let audio = ids(TrackKind::Audio);
    assert_eq!((video.len(), audio.len()), (2, 2));
    let range = whole(&session);
    assert!(matches!(
        session.export_plan(range),
        Err(analyzer_core::AnalyzerError::AmbiguousTracks { first, second })
            if [first, second] == [video[0].0, video[1].0]
                || [first, second] == [audio[0].0, audio[1].0]
    ));
    assert_eq!(session.track(TrackId(4)).unwrap().source_track_id, Some(31));
    assert!(
        session
            .track_frames(TrackId(4))
            .iter()
            .all(|id| session.frame(*id).unwrap().kind == FrameKind::Config)
    );
    let video_only = |id| ExportTracks {
        video: Some(id),
        audio: None,
    };
    for id in [TrackId(4), TrackId(9), audio[0]] {
        assert!(matches!(
            session.export_plan(range.with_tracks(video_only(id))),
            Err(analyzer_core::AnalyzerError::InvalidTrackSelection)
        ));
    }
    let selected = ExportTracks {
        video: Some(video[0]),
        audio: Some(audio[1]),
    };
    let plan = session.export_plan(range.with_tracks(selected)).unwrap();
    assert_eq!(plan.selected_tracks(), Some(selected));
    assert_eq!(plan.config_count, 2);
    let expected = session
        .frames
        .iter()
        .filter(|f| {
            f.kind != FrameKind::Config && (f.track_id == video[0] || f.track_id == audio[1])
        })
        .collect::<Vec<_>>();
    assert_eq!(
        plan.total_bytes,
        expected
            .iter()
            .map(|f| f.payload_range.len())
            .sum::<usize>()
    );
    assert_eq!(
        plan.first_picture,
        session.clean_keyframes(video[0]).first().copied()
    );
    let output = export_sample_bytes(&session, plan.request()).unwrap();
    let copied = analyzer_inputs::Inputs::from_bytes("two", output, None).unwrap();
    assert_eq!(copied.tracks.len(), 2);
    assert_eq!(copied.frames.len(), expected.len() + 2);
    let later_key = session.clean_keyframes(video[1])[0];
    let aligned = ExportRange {
        start_frame: later_key.0 as usize,
        snap_to_gop_idr: true,
        ..range
    };
    let plan = session
        .export_plan(aligned.with_tracks(video_only(video[0])))
        .unwrap();
    assert_eq!(
        plan.output.start_frame,
        session.clean_keyframes(video[0])[0].0 as usize
    );
    assert!(plan.output.start_frame < aligned.start_frame);
    let copied = analyzer_inputs::Inputs::from_bytes(
        "one",
        export_sample_bytes(&session, plan.request()).unwrap(),
        None,
    )
    .unwrap();
    assert_eq!(copied.tracks.len(), 1);
    assert_eq!(copied.tracks[0].kind, TrackKind::Video);
}

#[test]
fn unsupported_and_encrypted_descriptions_cannot_open_an_output() {
    use analyzer_inputs::{AnalyzerError, export::write_sample, ingest::mp4::Mp4DescriptionStatus};
    let dir = tempfile::tempdir().unwrap();
    let destination = dir.path().join("absent").join("movie.mp4");
    for status in [
        Mp4DescriptionStatus::Unsupported,
        Mp4DescriptionStatus::Encrypted,
    ] {
        use mp4_formats::{
            boxes::{OriginalFormatBox, ProtectionSchemeInfoBox, SampleEntry},
            fourcc::FourCC,
        };
        let raw = edit_fragmented(|item| {
            if let Mp4Box::Moov(movie) = item {
                for track in &mut movie.tracks {
                    let entry = &mut track.mdia.minf.stbl.stsd.entries[0];
                    if let SampleEntry::Avc { visual, .. } = entry {
                        *entry = if status == Mp4DescriptionStatus::Encrypted {
                            SampleEntry::Encrypted {
                                format: FourCC::ENCV,
                                visual: Some(visual.clone()),
                                audio: None,
                                sinf: ProtectionSchemeInfoBox {
                                    frma: OriginalFormatBox {
                                        data_format: FourCC::AVC1,
                                    },
                                    schm: None,
                                    schi: None,
                                    children: Vec::new(),
                                },
                                children: Vec::new(),
                            }
                        } else {
                            SampleEntry::Unknown {
                                format: FourCC(*b"zzzz"),
                                data_reference_index: 1,
                                payload: Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 1]),
                            }
                        };
                    }
                }
            }
        });
        let session = analyzer_inputs::Inputs::from_bytes("movie", raw, None).unwrap();
        let video = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Unit)
            .unwrap();
        assert_eq!(session.mp4_description(video.id).unwrap().status, status);
        assert!(!video.is_corrupted);
        assert!(session.mp4_record(video.id).unwrap().sync.unwrap().is_sync);
        assert!(session.clean_keyframes(video.track_id).is_empty());
        let range = whole(&session);
        assert!(matches!(
            write_sample(
                &session,
                range,
                &destination,
                &[],
                analyzer_core::export::ExistingFile::Replace
            ),
            Err(AnalyzerError::InvalidRange(_))
        ));
        assert!(!destination.exists());
        let audio = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .track_id;
        let request = range.with_tracks(ExportTracks {
            video: None,
            audio: Some(audio),
        });
        let out = analyzer_inputs::Inputs::from_bytes(
            "audio",
            export_sample_bytes(&session, request).unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(out.tracks.len(), 1);
        assert_eq!(out.tracks[0].kind, TrackKind::Audio);
    }
}

#[test]
fn explicit_description_changes_and_negative_composition_offsets_keep_their_origin() {
    let mut video_id = 0;
    for index in [2, 3] {
        let raw = edit_fragmented(|item| match item {
            Mp4Box::Moov(movie) => {
                let video = movie
                    .tracks
                    .iter_mut()
                    .find(|t| t.tkhd.width_px() != 0)
                    .unwrap();
                video_id = video.tkhd.track_id;
                let entries = &mut video.mdia.minf.stbl.stsd.entries;
                entries.push(entries[0].clone());
            }
            Mp4Box::Moof(moof) => {
                for traf in moof
                    .trafs
                    .iter_mut()
                    .filter(|t| t.tfhd.track_id == video_id)
                {
                    traf.tfhd.sample_description_index = Some(index);
                    for run in &mut traf.truns {
                        run.full_header.version = 1;
                        for sample in &mut run.samples {
                            sample.composition_time_offset = Some(-9);
                        }
                    }
                }
            }
            _ => {}
        });
        let session = analyzer_inputs::Inputs::from_bytes("switch", raw, None).unwrap();
        let track = session
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .unwrap();
        let descriptions = session.mp4_descriptions(track.id);
        assert_eq!(descriptions.len(), 2);
        let video = session
            .frames
            .iter()
            .find(|f| f.track_id == track.id && f.kind != FrameKind::Config)
            .unwrap();
        let record = session.mp4_record(video.id).unwrap();
        assert_eq!(record.source.description_index, index);
        let clock = record.clock().unwrap();
        assert_eq!(clock.composition_offset, -9);
        assert_eq!(clock.pts(), i128::from(clock.dts) - 9);
        let (dts, pts) = record.edited_ns.unwrap();
        assert!(pts < dts && record.pts_ns < record.dts_ns);
        if index == 2 {
            assert_eq!(video.kind, FrameKind::VideoKey);
            assert_eq!(record.source.generation, 1);
            let config = session.frame(record.config.unwrap()).unwrap();
            assert_eq!(Some(&config.byte_range), descriptions[1].record.as_ref());
            assert_ne!(descriptions[0].record, descriptions[1].record);
        } else {
            assert!(video.is_corrupted);
            assert!(record.config.is_none());
            assert!(
                session
                    .diagnostics
                    .iter()
                    .any(|d| d.code == "MP4_INVALID_DESCRIPTION")
            );
        }
        assert!(session.frames.iter().any(|f| f.kind == FrameKind::Audio));
    }
}

#[test]
fn a_broken_implicit_extent_recovers_only_at_an_independent_offset() {
    use mp4_formats::boxes::{TfhdFlags, TrunFlags};

    for unknown_size in [false, true] {
        let mut damaged = None;
        let raw = edit_fragmented(|item| {
            if let Mp4Box::Moof(moof) = item {
                damaged = Some(moof.trafs[0].tfhd.track_id);
                if unknown_size {
                    // Unknown track with no trex and no per-sample size. Its
                    // extent cannot be treated as zero for the following traf.
                    let mut unknown = moof.trafs[0].clone();
                    unknown.tfhd.track_id = 999;
                    unknown.tfhd.default_sample_size = None;
                    for run in &mut unknown.truns {
                        run.full_header.flags &= !TrunFlags::SAMPLE_SIZE_PRESENT;
                        for sample in &mut run.samples {
                            sample.size = None;
                        }
                    }
                    let first = &mut moof.trafs[0];
                    first.tfhd.full_header.flags &= !TfhdFlags::DEFAULT_BASE_IS_MOOF;
                    first.tfhd.base_data_offset = None;
                    for run in &mut first.truns {
                        run.data_offset = None;
                    }
                    moof.trafs.insert(0, unknown);
                } else {
                    for run in &mut moof.trafs[0].truns {
                        run.data_offset = Some(-1_000_000);
                    }
                }
            }
        });
        let session = analyzer_inputs::Inputs::from_bytes("broken base", raw, None).unwrap();
        let mut data = session
            .frames
            .iter()
            .filter(|f| f.kind != FrameKind::Config)
            .peekable();
        assert!(
            data.peek().is_some(),
            "independently addressed sibling must survive"
        );
        for frame in data {
            assert_ne!(
                session.track(frame.track_id).unwrap().source_track_id,
                damaged
            );
            assert!(!frame.is_corrupted);
        }
        assert!(
            session
                .diagnostics
                .iter()
                .any(|i| i.code == "MP4_INVALID_FRAGMENT")
        );
    }
}

#[test]
fn an_out_of_range_run_cannot_borrow_bytes_or_hide_the_other_track() {
    let raw = edit_fragmented(|item| {
        if let Mp4Box::Moof(moof) = item {
            for run in &mut moof.trafs[0].truns {
                run.data_offset = Some(100_000_000);
            }
        }
    });
    let session = analyzer_inputs::Inputs::from_bytes("bad run", raw, None).unwrap();
    assert!(
        session
            .diagnostics
            .iter()
            .any(|i| i.code == "MP4_SAMPLE_RANGE")
    );
    let mut data = session
        .frames
        .iter()
        .filter(|f| f.kind != FrameKind::Config);
    let good = data.next().unwrap();
    assert!(data.all(|f| f.track_id == good.track_id));
    assert!(!good.is_corrupted);
}

#[test]
fn unsupported_and_damaged_video_keep_raw_samples_and_the_audio_track() {
    let source = sample_fmp4();
    let session = analyzer_inputs::Inputs::from_bytes("good.mp4", source.clone(), None).unwrap();
    let media = |session: &AnalysisSession, kind| {
        let track = session.tracks.iter().find(|t| t.kind == kind).unwrap();
        session
            .frames
            .iter()
            .filter(|f| f.track_id == track.id && f.kind != FrameKind::Config)
            .map(|f| {
                (
                    f.payload_range.clone(),
                    session.mp4_record(f.id).unwrap().clock().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let video = media(&session, TrackKind::Video);
    let audio = media(&session, TrackKind::Audio);
    assert!(video.len() > 1 && audio.len() > 1);
    for field in [b"avc1", b"avcC"] {
        let mut bytes = source.to_vec();
        let start = bytes.windows(4).position(|w| w == b"stsd").unwrap();
        let pos = start + bytes[start..].windows(4).position(|w| w == field).unwrap();
        bytes[pos..pos + 4].copy_from_slice(b"zzzz");
        let copy = analyzer_inputs::Inputs::from_bytes("damaged.mp4", bytes.into(), None).unwrap();
        assert_eq!(copy.tracks.len(), 2);
        assert_eq!(media(&copy, TrackKind::Video), video);
        assert_eq!(media(&copy, TrackKind::Audio), audio);
        if field == b"avcC" {
            let packet = copy
                .packets
                .iter()
                .find(|p| copy.mp4_box_type(p.id) == Some(*b"moov"))
                .unwrap();
            let stack = copy.resolve_lineage(EntityAnchor::Packet(packet.id));
            let view = inspect_lineage_node(&copy, stack.active_node().unwrap()).unwrap();
            assert!(view.error_message.is_some());
            assert!(
                view.tree
                    .nodes
                    .iter()
                    .any(|n| n.name() == "audio_object_type")
            );
        }
        assert_eq!(copy.summary.keyframe_count, 0);
        let frame = copy
            .frames
            .iter()
            .find(|f| f.payload_range == video[0].0)
            .unwrap();
        assert_eq!(frame.kind, FrameKind::Unit);
        assert!(copy.mp4_config(frame.id).is_none());
        assert_eq!(
            copy.source.slice(frame.payload_range.clone()).unwrap(),
            &source[video[0].0.clone()]
        );
        assert!(copy.diagnostics.iter().any(
            |d| d.code == "MP4_UNSUPPORTED_DESCRIPTION" || d.code == "MP4_INVALID_DESCRIPTION"
        ));
    }
}

#[test]
fn malformed_sample_is_local_to_its_declared_extent() {
    let source = sample_fmp4();
    let session = analyzer_inputs::Inputs::from_bytes("good.mp4", source.clone(), None).unwrap();
    let samples = |session: &AnalysisSession| {
        session
            .frames
            .iter()
            .filter(|f| f.kind != FrameKind::Config)
            .map(|f| f.payload_range.clone())
            .collect::<Vec<_>>()
    };
    let first = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap();
    let sample = session.presentation().sample_for_record(first.id).unwrap();
    let config = session.mp4_record(first.id).unwrap().config.unwrap();
    assert_eq!(
        session
            .configuration_spans(sample.configuration.unwrap())
            .map(|s| s.range)
            .collect::<Vec<_>>(),
        [session.frame(config).unwrap().payload_range.clone()],
        "nested parameter sets must not duplicate the outer configuration's bytes"
    );
    let mut bytes = source.to_vec();
    bytes[first.payload_range.start..first.payload_range.start + 4].fill(255);
    let copy = analyzer_inputs::Inputs::from_bytes("bad.mp4", bytes.into(), None).unwrap();
    assert_eq!(samples(&copy), samples(&session));
    let failed = copy
        .frames
        .iter()
        .find(|f| f.payload_range == first.payload_range)
        .unwrap();
    assert!(failed.is_corrupted);
    assert_ne!(failed.kind, FrameKind::VideoKey);
    assert_eq!(copy.sample_nalu_length_size(failed.id), Some(4));
    let lineage = copy.resolve_lineage(EntityAnchor::Frame(failed.id));
    let view = inspect_lineage_node(&copy, lineage.active_node().unwrap()).unwrap();
    assert!(view.error_message.is_some());
    assert!(
        view.tree
            .nodes
            .iter()
            .any(|node| node.name() == "nalu_length")
    );
    assert!(
        copy.diagnostics
            .iter()
            .any(|d| d.frame_id == Some(failed.id) && d.code == "MP4_INVALID_SAMPLE")
    );
}
