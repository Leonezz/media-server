use crate::IvfSession;
use crate::*;
use analyzer_core::presentation::*;
#[cfg(test)]
mod tests {
    use ivf_formats::{IvfFrame, IvfHeader};
    use tokio_util::bytes::Bytes;
    use wire_codec::{SyntaxValue, WireEncode};

    use super::*;
    use crate::{
        ByteSource, EntityAnchor, SessionBuilder, SessionOrigin, ingest, inspect_lineage_node,
    };

    fn ivf(fourcc: [u8; 4], records: &[&[u8]]) -> AnalysisSession {
        ivf_with_times(fourcc, records, |index| index as u64)
    }

    fn ivf_with_times(
        fourcc: [u8; 4],
        records: &[&[u8]],
        ticks: impl Fn(usize) -> u64,
    ) -> AnalysisSession {
        let header = IvfHeader {
            version: 0,
            fourcc,
            width: 256,
            height: 144,
            timebase_denominator: 24_000,
            timebase_numerator: 1_001,
            frame_count: records.len() as u32,
            reserved: 0,
            extension: Bytes::new(),
        };
        let mut raw = header.encode_to_bytes().unwrap().to_vec();
        for (t, &payload) in records.iter().enumerate() {
            raw.extend_from_slice(
                &IvfFrame {
                    timestamp: ticks(t),
                    payload: Bytes::copy_from_slice(payload),
                }
                .encode_to_bytes()
                .unwrap(),
            );
        }
        crate::Inputs::from_bytes("identities.ivf", raw.into(), None).unwrap()
    }

    #[test]
    fn unknown_ivf_samples_keep_the_clock_and_bytes_without_inventing_dependencies() {
        let session = ivf(*b"ZZZZ", &[&[1, 2], &[3, 4, 5]]);
        let graph = session.presentation();
        assert_eq!(session.ivf_header().unwrap().fourcc, *b"ZZZZ");
        assert_eq!(graph.samples().len(), 2);
        assert!(graph.pictures().is_empty() && graph.displays().is_empty());
        assert!(graph.actions().is_empty());
        assert!(
            session
                .diagnostics
                .iter()
                .all(|d| d.code != "MISSING_DECODER_CONFIG")
        );
        let sample = &graph.samples()[1];
        assert_eq!(graph.restart(sample.record), Restart::Unknown);
        assert_eq!(
            session.frame(sample.record).unwrap().kind,
            crate::FrameKind::Unit
        );
        assert_eq!(session.ivf_record(sample.record).unwrap().timestamp, 1);
        assert_eq!(
            session.sample_spans(sample.id).next().unwrap().range,
            58..61
        );
    }

    #[test]
    fn producer_assigns_distinct_trigger_picture_and_display_ids() {
        let mut graph = PresentationIndex::default();
        let track = TrackId(3);
        graph.begin_sample(FrameId(0), track, Restart::Dependent, Some(2), Some(1));
        let hidden = graph.reconstruct(FrameId(0), track, None, SubUnitId(0), None, false);
        let frozen = graph.clone();
        graph.extend(hidden.producer, SubUnitId(1));
        for n in 1..=2 {
            graph.begin_sample(FrameId(n), track, Restart::Dependent, Some(2), Some(1));
            let show = graph.push(
                FrameId(n),
                track,
                None,
                ActionKind::ShowExisting { slot: 7 },
                vec![SubUnitId(n + 1)],
            );
            graph.present(show, Ok(hidden.id));
        }
        assert_eq!(graph.samples().len(), 3);
        assert_eq!(graph.actions().len(), 3);
        assert_eq!(graph.pictures().len(), 1);
        assert_eq!(graph.displays().len(), 2);
        assert_ne!(graph.displays()[0].trigger, graph.displays()[1].trigger);
        assert_eq!(graph.displays()[0].target, graph.displays()[1].target);
        assert_eq!(
            graph.action_for_unit(SubUnitId(1)).unwrap().id,
            hidden.producer
        );
        assert!(frozen.displays().is_empty());
        assert_eq!(frozen.actions()[0].units, [SubUnitId(0)]);
    }

    // Short independent header vectors from SVT-AV1. OBU framing is
    // complete but the reconstruction payload is deliberately omitted.
    const SEQUENCE: &[u8] = &[0x0a, 11, 2, 0, 0, 5, 0x5d, 0xff, 0xe3, 0xc6, 0xaf, 0x98, 4];
    const SHOW_SEVEN: &[u8] = &[0x12, 0, 0x1a, 1, 0xf8];

    // aomenc --tile-columns=1 --num-tile-groups=2. Sample 0 has an
    // independent key header at 58..72. Its groups end at 1006 and 1531.
    // Sample 1 uses that reference and its first group ends at 1780.
    const TILED: &[u8] = include_bytes!("../../decode/tests/av1-tiles.ivf");

    #[test]
    fn split_key_is_pending_until_the_last_declared_tile_arrives() {
        let source = ByteSource::from_bytes("groups.obu", Bytes::from_static(&TILED[44..1531]));
        let mut builder = SessionBuilder::new(crate::formats::AV1_OBU, SessionOrigin::Recording);
        let mut draft = ingest::av1::ingest_av1_obu(&source).unwrap();
        let last = draft.frames.split_off(4);
        let partial = builder.snapshot(source.clone(), &mut draft).unwrap();
        let header = FrameId(2);
        let action = partial
            .presentation()
            .actions_for_record(header)
            .next()
            .unwrap();
        assert_eq!(
            action.kind,
            ActionKind::Unresolved(MissingDependency::MissingPayload)
        );
        assert_eq!(action.units.len(), 2);
        assert_eq!(partial.presentation().restart(header), Restart::Unknown);
        assert_eq!(partial.presentation().has_display(header), Some(false));
        assert!(partial.presentation().pictures().is_empty());
        assert!(partial.presentation().displays().is_empty());
        assert!(partial.clean_keyframes(TrackId(0)).is_empty());
        assert!(partial.diagnostics.is_empty());
        for frame in last {
            draft.frames.push(frame);
        }
        let ready = builder.snapshot_appended(source, &mut draft).unwrap();
        assert!(!ready.extends_revision(partial.revision));
        assert_eq!(ready.presentation().pictures().len(), 1);
        assert_eq!(ready.presentation().displays()[0].trigger, action.id);
        assert_eq!(ready.presentation().restart(header), Restart::Candidate);
        assert_eq!(ready.presentation().has_display(header), Some(true));
        assert_eq!(ready.clean_keyframes(TrackId(0)).first(), Some(&header));
        assert_eq!(ready.action_spans(action.id).count(), 3);
        assert_eq!(partial.action_spans(action.id).count(), 2);
    }

    #[test]
    fn an_incomplete_grid_is_damaged_at_the_sample_boundary_including_inter_frames() {
        for records in [
            vec![&TILED[44..1006]],
            vec![&TILED[44..1531], &TILED[1543..1780]],
        ] {
            let session = ivf(*b"AV01", &records);
            let graph = session.presentation();
            let last = FrameId(records.len() as u32 - 1);
            let pending = graph.actions_for_record(last).next_back().unwrap();
            assert_eq!(
                pending.kind,
                ActionKind::Unresolved(MissingDependency::MissingPayload)
            );
            assert_eq!(pending.units.len(), 2);
            assert_eq!(graph.restart(last), Restart::Damaged);
            assert!(session.frame(last).unwrap().is_corrupted);
            assert_eq!(graph.has_display(last), Some(false));
            let time = session.frame(last).unwrap().pts_ms;
            assert_eq!(session.presentation_at_or_after(TrackId(0), time), None);
            assert_eq!(session.frame_time(last).unwrap().ticks, u64::from(last.0));
            assert_eq!(graph.pictures().len(), records.len() - 1);
            assert_eq!(graph.displays().len(), records.len() - 1);
            assert_eq!(session.clean_keyframes(TrackId(0)).len(), records.len() - 1);
        }
    }

    #[test]
    fn redundant_header_copy_keeps_group_progress_and_the_original_action() {
        let mut copy = TILED[58..72].to_vec();
        copy[0] = 0x3a;
        copy[1] += 2;
        copy.extend([0, 0]);
        let data = [&TILED[44..1006], &copy, &TILED[1006..1531]].concat();
        let session = ivf(*b"AV01", &[&data]);
        let graph = session.presentation();
        let action = graph.actions_for_record(FrameId(0)).next_back().unwrap();
        assert_eq!(action.kind, ActionKind::Reconstruct(PictureId(0)));
        assert_eq!(graph.displays().len(), 1);
        assert_eq!(graph.restart(FrameId(0)), Restart::Candidate);
        assert_eq!(
            session.presentation_at_or_after(TrackId(0), 0),
            Some(FrameId(0))
        );
        let spans = session
            .action_spans(action.id)
            .map(|s| session.source.slice(s.range).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            spans,
            [&TILED[58..72], &TILED[72..1006], &copy, &TILED[1006..1531]]
        );
        // Padding on the original header must not affect identity either.
        let mut original = copy.clone();
        original[0] = 0x1a;
        copy[1] -= 2;
        copy.truncate(14);
        let data = [&TILED[44..58], &original, &copy, &TILED[72..1531]].concat();
        let padded = ivf(*b"AV01", &[&data]);
        assert_eq!(padded.presentation().pictures().len(), 1);
        assert_eq!(
            padded.presentation().restart(FrameId(0)),
            Restart::Candidate
        );
        copy[4] ^= 1;
        let bad = [&TILED[44..1006], &copy].concat();
        let session = ivf(*b"AV01", &[&bad]);
        assert_eq!(session.presentation().restart(FrameId(0)), Restart::Damaged);
        assert!(session.presentation().pictures().is_empty());
        assert!(session.clean_keyframes(TrackId(0)).is_empty());
    }

    #[test]
    fn bad_tile_extensions_cannot_complete_or_reopen_the_grid() {
        let first = &TILED[72..1006];
        let last = &TILED[1006..1531];
        let layered = [&[0x26, 0x20][..], &last[1..]].concat();
        for tail in [
            vec![last],                    // gap
            vec![first, first],            // duplicate
            vec![first, &layered],         // wrong layer
            vec![first, &[0x22, 1, 0xe0]], // no tile bytes
            vec![first, &[0x3a, 1, 0]],    // no trailing one in a copy
            vec![first, &[0x3a, 0]],       // empty copy
        ] {
            let data = [&TILED[44..72], &tail.concat()].concat();
            let session = ivf(*b"AV01", &[&data]);
            let graph = session.presentation();
            assert_eq!(graph.restart(FrameId(0)), Restart::Damaged);
            assert!(graph.pictures().is_empty());
            assert!(graph.displays().is_empty());
            assert_eq!(
                graph
                    .actions_for_record(FrameId(0))
                    .next_back()
                    .unwrap()
                    .kind,
                ActionKind::Unresolved(MissingDependency::DamagedInput)
            );
        }
        for extra in [last, &[0x3a, 1, 0x80]] {
            let data = [&TILED[44..1531], extra].concat();
            let session = ivf(*b"AV01", &[&data]);
            let graph = session.presentation();
            let mut actions = graph.actions_for_record(FrameId(0));
            assert_eq!(graph.restart(FrameId(0)), Restart::Damaged);
            assert_eq!(
                actions.next_back().unwrap().kind,
                ActionKind::Unresolved(MissingDependency::MissingHeader)
            );
            assert_eq!(actions.next_back().unwrap().units.len(), 3);
            assert!(session.clean_keyframes(TrackId(0)).is_empty());
        }
    }

    #[test]
    fn presentation_navigation_skips_hidden_pictures_but_keeps_their_sample_clocks() {
        let vp9 = ivf(
            *b"VP90",
            &[
                &[0x84, 0, 0x80, 1, 0],
                &[0x8a],
                &[0x84, 0, 0x80, 1, 0],
                &[0x8a],
            ],
        );
        // The VP8 interframe tags differ only in show_frame (bit 4).
        let hidden = [0x21, 0, 0, 0];
        let shown = [0x31, 0, 0, 0];
        let vp8 = ivf(*b"VP80", &[&hidden, &shown, &hidden, &shown]);
        for session in [vp8, vp9] {
            let track = session.tracks[0].id;
            let graph = session.presentation();
            assert_eq!(graph.samples().len(), 4);
            assert_eq!(graph.displays().len(), 2);
            assert_eq!(graph.has_display(FrameId(0)), Some(false));
            assert_eq!(graph.has_display(FrameId(1)), Some(true));
            assert_eq!(session.frame_time(FrameId(2)).unwrap().ticks, 2);
            assert_eq!(
                session.display_time(graph.displays()[1].id).unwrap().ticks,
                3
            );
            assert_eq!(session.presentation_at_or_before(track, 0), None);
            assert_eq!(session.nearest_presentation(track, 0), Some(FrameId(1)));
            assert_eq!(
                session.step_presentation(FrameId(1), 1, |_| true),
                Some(FrameId(3))
            );
            assert_eq!(
                session.step_presentation(FrameId(3), -1, |_| true),
                Some(FrameId(1))
            );
        }
    }

    #[test]
    fn ivf_clocks_do_not_invent_dts_or_count_hidden_pictures_as_presentations() {
        let key = [0x30, 0, 0, 0x9d, 1, 0x2a, 0x00, 1, 0x90, 0, 0];
        let hidden = [0x21, 0, 0, 0];
        let shown = [0x31, 0, 0, 0];
        let keys = ivf(*b"VP80", &[&key, &key]);
        let stats = keys.track_gop_stats(TrackId(0)).unwrap();
        assert_eq!((stats.keyframe_count, stats.interval_count), (2, 0));
        assert_eq!((stats.min_interval_ms, stats.max_interval_ms), (None, None));

        // A hidden sample still has raw ticks. Its distant timestamp cannot
        // create a presentation gap or a rollback on a clock IVF never sent.
        let session = ivf_with_times(*b"VP80", &[&key, &hidden, &shown, &shown], |i| {
            [0, 1_000, 1, 24][i]
        });
        assert_eq!(session.frame_time(FrameId(1)).unwrap().ticks, 1_000);
        assert_eq!(session.presentation().has_display(FrameId(1)), Some(false));
        assert!(session.diagnostics.iter().all(|d| d.code != "DTS_ROLLBACK"));
        let gaps = session
            .diagnostics
            .iter()
            .filter(|d| d.code == "PTS_DISCONTINUITY")
            .map(|d| d.frame_id)
            .collect::<Vec<_>>();
        assert_eq!(gaps, [Some(FrameId(3))]);
    }

    fn select_av1(session: &AnalysisSession, point: u8) -> AnalyzerResult<AnalysisSession> {
        use codec_av1::seq::Av1OperatingPointIndex;
        RecordingOptions::default()
            .with_av1_operating_point(TrackId(0), Av1OperatingPointIndex::try_new(point).unwrap())
            .index_source(session.source.clone(), session.format)
    }

    #[test]
    fn av1_operating_points_filter_actions_and_clocks_without_moving_obus() {
        let raw = include_bytes!("../../decode/tests/av1-svc.ivf").as_slice();
        let all = Inputs::from_bytes("svc.ivf", raw.into(), None).unwrap();
        assert_eq!(all.presentation().displays().len(), 16);
        assert_eq!(
            ingest::av1::selected_operating_point(&all, TrackId(0)),
            None
        );
        let sequence = ingest::av1::sequence(&all, ConfigurationId(0)).unwrap();
        assert!(
            sequence
                .operating_points()
                .map(|op| op.idc.get())
                .eq([0x303, 0x301, 0x103, 0x101])
        );
        let mut previous = all.source_id;
        for (index, step, layers) in [(0, 1, 2), (1, 2, 2), (2, 1, 1), (3, 2, 1)] {
            let selected = select_av1(&all, index).unwrap();
            assert_ne!(selected.source_id, previous);
            previous = selected.source_id;
            let point = ingest::av1::selected_operating_point(&selected, TrackId(0)).unwrap();
            assert_eq!(point.get(), index);
            assert_eq!(all.sub_units.len(), selected.sub_units.len());
            for (a, b) in all.sub_units.iter().zip(selected.sub_units.iter()) {
                assert_eq!(
                    (a.id, a.frame_id, &a.byte_range),
                    (b.id, b.frame_id, &b.byte_range)
                );
            }
            let g = selected.presentation();
            assert_eq!(g.samples().len(), 8);
            for i in 0..8 {
                let id = FrameId(i);
                let keep = i % step == 0;
                assert_eq!(g.has_display(id), Some(keep));
                assert_eq!(selected.ivf_record(id).unwrap().timestamp, u64::from(i));
                if !keep {
                    assert_eq!(g.actions_for_record(id).count(), 0);
                    assert_ne!(
                        selected
                            .nearest_presentation(TrackId(0), selected.frames[i as usize].pts_ms),
                        Some(id)
                    );
                    continue;
                }
                assert_eq!(g.displays_for_record(id).count(), layers);
                for (spatial, d) in g.displays_for_record(id).enumerate() {
                    let time = selected.display_time(d.id).unwrap();
                    assert_eq!(
                        (time.ticks, time.numerator, time.denominator),
                        (u64::from(i), 1, 24)
                    );
                    let p = g.picture(d.target.unwrap()).unwrap();
                    assert_eq!(
                        p.layer,
                        Some(PictureLayer {
                            temporal: (i % 2) as u8,
                            spatial: spatial as u8
                        })
                    );
                    let original = all
                        .presentation()
                        .displays_for_record(id)
                        .nth(spatial)
                        .unwrap();
                    assert_eq!(
                        selected.action_spans(d.trigger).next().unwrap().range,
                        all.action_spans(original.trigger).next().unwrap().range
                    );
                }
            }
        }
    }

    #[test]
    fn av1_operating_point_is_checked_again_at_a_new_sequence() {
        use codec_av1::{errors::Av1CodecError, seq::Av1OperatingPointIndex};
        let raw = include_bytes!("../../decode/tests/av1-svc.ivf").as_slice();
        let svc = Inputs::from_bytes("svc.ivf", raw.into(), None).unwrap();
        let first = &raw[svc.frames[0].payload_range.clone()];
        let switched = ivf(*b"AV01", &[first, SEQUENCE]);
        let error = select_av1(&switched, 3).unwrap_err();
        assert!(
            yams_diagnostics::typed_causes::<Av1CodecError>(&error).any(|e| matches!(
                e,
                Av1CodecError::UndeclaredOperatingPoint {
                    index: 3,
                    declared: 1
                }
            ))
        );
        assert_eq!(
            select_av1(&switched, 0)
                .unwrap()
                .presentation()
                .configurations()
                .len(),
            2
        );
        let missing = RecordingOptions::default()
            .with_av1_operating_point(TrackId(1), Av1OperatingPointIndex::FIRST)
            .index_source(svc.source, formats::IVF);
        assert!(matches!(
            missing,
            Err(AnalyzerError::MissingVideoConfiguration { track: 1 })
        ));
    }

    #[test]
    fn av1_operating_point_omits_foreign_keys_hidden_refreshes_and_redisplay() {
        // One declared point, T0/S0. Base-layer syntax with no extension
        // is also retained. The other frames carry a T1 extension.
        let mut seq = SEQUENCE.to_vec();
        seq[3..5].copy_from_slice(&[1, 1]);
        let base = [&seq[..], &[0x32, 4, 0x14, 0, 0xa1, 0xe0]].concat();
        let foreign_key = [0x36, 0x20, 4, 0x14, 0, 0xa1, 0xe0];
        let hidden = [0x36, 0x20, 4, 0x28, 2, 0x90, 0];
        let foreign_show = [0x1e, 0x20, 1, 0xf8];
        let all = ivf(
            *b"AV01",
            &[&base, &foreign_key, &hidden, &foreign_show, SHOW_SEVEN],
        );
        let selected = select_av1(&all, 0).unwrap();
        let g = selected.presentation();
        assert_eq!(g.pictures().len(), 1);
        assert_eq!(g.displays().len(), 2);
        assert_eq!(
            selected.nearest_restart_before(FrameId(4)),
            Some(FrameId(0))
        );
        for i in 1..=3 {
            assert_eq!(g.has_display(FrameId(i)), Some(false));
            assert_eq!(g.actions_for_record(FrameId(i)).count(), 0);
        }
        assert_eq!(
            g.displays()[1].target,
            Err(MissingDependency::NotShowable(7))
        );
        assert_eq!(selected.display_time(g.displays()[1].id).unwrap().ticks, 4);
        // With the original all-layers mask the same explicit selection
        // includes the hidden refresh and both uses of slot 7.
        let all = ivf(
            *b"AV01",
            &[SEQUENCE, &foreign_key, &hidden, &foreign_show, SHOW_SEVEN],
        );
        let kept = select_av1(&all, 0).unwrap();
        assert_eq!(kept.presentation().pictures().len(), 2);
        assert_eq!(kept.presentation().displays()[2].target, Ok(PictureId(1)));
    }

    #[test]
    fn av1_filtered_sync_does_not_establish_a_doctor_anchor() {
        // Only T0/S0 survives. A physical sync sample can contain just
        // the T1 key, or also a T0 inter picture missing its reference.
        let mut seq = SEQUENCE.to_vec();
        seq[3..5].copy_from_slice(&[1, 1]);
        let foreign_key = [0x36, 0x20, 4, 0x14, 0, 0xa1, 0xe0];
        let inter = [0x32, 4, 0x30, 3, 0, 0];
        let key = [0x32, 4, 0x14, 0, 0xa1, 0xe0];
        let excluded = [&seq[..], &foreign_key].concat();
        let mixed = [&foreign_key[..], &inter].concat();
        let input = ivf(*b"AV01", &[&excluded, &mixed, &inter, &key, &inter]);
        let selected = select_av1(&input, 0).unwrap();
        let graph = selected.presentation();
        assert_eq!(selected.frames[0].kind, FrameKind::VideoKey);
        assert_eq!(selected.frames[1].kind, FrameKind::VideoKey);
        assert_eq!(graph.has_display(FrameId(0)), Some(false));
        assert_eq!(graph.restart(FrameId(0)), Restart::Filtered);
        assert_eq!(graph.restart(FrameId(1)), Restart::Dependent);
        assert_eq!(selected.nearest_restart_before(FrameId(2)), None);
        assert_eq!(
            selected.nearest_restart_before(FrameId(4)),
            Some(FrameId(3))
        );
        assert_eq!(
            selected
                .diagnostics
                .iter()
                .filter(|d| d.code == "MISSING_DECODER_CONFIG")
                .map(|d| d.frame_id)
                .collect::<Vec<_>>(),
            [Some(FrameId(1)), Some(FrameId(2))]
        );
        assert_eq!(
            selected
                .frames
                .iter()
                .map(|f| f.is_error_propagated)
                .collect::<Vec<_>>(),
            [false, true, true, false, false]
        );
    }

    #[test]
    fn non_picture_av1_samples_do_not_create_a_delta_or_a_presentation() {
        let session = ivf(
            *b"AV01",
            &[SEQUENCE, &[0x12, 0], &[0x32, 4, 0x14, 0, 0xa1, 0xe0]],
        );
        let graph = session.presentation();
        assert_eq!(graph.samples().len(), 3);
        assert_eq!(graph.pictures().len(), 1);
        assert_eq!(graph.displays().len(), 1);
        assert_eq!(graph.configurations().len(), 1);
        assert_eq!(session.frames[0].kind, crate::FrameKind::Unit);
        assert_eq!(session.frames[1].kind, crate::FrameKind::Unit);
        assert!(session.diagnostics.is_empty(), "{:?}", session.diagnostics);
        assert_eq!(
            session.nearest_presentation(TrackId(0), 0),
            Some(FrameId(2))
        );
    }

    #[test]
    fn av1_repeated_frame_id_without_a_refresh_cannot_publish_another_picture() {
        // Three-bit IDs. Key 7 remains in slot 0 through both inter frames.
        // The first inter wraps to 0 and the second illegally repeats it.
        let key: &[u8] = &[
            0x12, 0, 0x0a, 0x0b, 0, 0, 0, 1, 0x9f, 0xfc, 3, 0x6b, 0xe6, 1, 0, 0x32, 0x17, 0x13,
            0x80, 0x11, 0x80, 0, 0, 0x40, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0xb6, 0x1c, 0xe3, 0xc0,
            0x1a, 0xef, 0xed, 0xf5, 0x80,
        ];
        let inter: &[u8] = &[
            0x32, 0x14, 0x30, 0, 0x78, 0, 0, 0, 0, 0, 0x23, 0x5c, 0, 0, 1, 0x20, 0, 0, 0x40, 0,
            0x76, 0x90,
        ];
        let session = ivf(*b"AV01", &[key, inter, inter]);
        let graph = session.presentation();
        assert_eq!(graph.pictures().len(), 2);
        assert_eq!(graph.displays().len(), 2);
        assert_eq!(graph.restart(FrameId(2)), Restart::Damaged);
        assert_eq!(
            graph
                .actions_for_record(FrameId(2))
                .next_back()
                .unwrap()
                .kind,
            ActionKind::Unresolved(MissingDependency::DamagedInput)
        );
    }

    #[test]
    fn av1_instruction_owns_the_clock_and_an_earlier_hidden_picture_owns_the_image() {
        let key = [SEQUENCE, &[0x32, 4, 0x14, 0, 0xa1, 0xe0]].concat();
        let group = [
            0x12, 0, 0x32, 4, 0x28, 0x20, 0, 0x40, 0x32, 4, 0x28, 0x10, 2, 0, 0x32, 4, 0x28, 8,
            0x84, 0, 0x32, 4, 0x28, 4, 0x88, 0, 0x32, 4, 0x28, 2, 0x90, 0, 0x32, 4, 0x30, 3, 0, 0,
        ];
        let session = ivf(*b"AV01", &[&key, &group, SHOW_SEVEN, SHOW_SEVEN]);
        let index = session.presentation();
        assert_eq!(
            (
                index.samples().len(),
                index.pictures().len(),
                index.displays().len()
            ),
            (4, 7, 4)
        );
        assert_eq!(index.configurations().len(), 1);
        assert_eq!(index.restart(FrameId(0)), Restart::Candidate);
        let group_actions = index.actions_for_record(FrameId(1)).collect::<Vec<_>>();
        assert_eq!(group_actions.len(), 6);
        assert!(group_actions[..5].iter().all(|a| a.display.is_none()));
        let e = index.displays()[2];
        let trigger = index.action(e.trigger).unwrap();
        assert_eq!(trigger.record, FrameId(2));
        assert_eq!(trigger.kind, ActionKind::ShowExisting { slot: 7 });
        let target = index.picture(e.target.unwrap()).unwrap();
        assert_eq!(target.producer, group_actions[4].id);
        assert_ne!(index.displays()[1].target, e.target);
        assert_eq!(index.displays()[3].target, e.target);
        assert_eq!(session.display_time(e.id).unwrap().ticks, 2);
        let origin = |a| session.action_spans(a).next().unwrap().range;
        assert_eq!(
            session.source.slice(origin(e.trigger)).unwrap(),
            &SHOW_SEVEN[2..]
        );
        assert_eq!(
            session.source.slice(origin(target.producer)).unwrap(),
            &[0x32, 4, 0x28, 2, 0x90, 0]
        );
        let stack = session.resolve_lineage(EntityAnchor::Frame(FrameId(2)));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        let slot = view
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "frame_to_show_map_idx")
            .unwrap();
        assert_eq!(slot.value, SyntaxValue::UInt(7));
        assert_eq!(slot.span.byte_range(), 16..17);
        assert!(
            session
                .clean_keyframes(TrackId(0))
                .iter()
                .copied()
                .eq([FrameId(0)])
        );
    }

    #[test]
    fn vp9_size_follows_the_producer_before_a_slot_is_replaced() {
        // 16x16 profile-0 key; explicit 47x51 inter picture with a 96x64
        // render override; hidden update inheriting GOLDEN (slot 2) and
        // refreshing slot 2. The redisplay belongs to that new producer.
        let key = [0x82, 0x49, 0x83, 0x42, 0, 0, 0xf0, 0, 0xf6, 0];
        let explicit = [
            0x86, 0x01, 0x00, 0x90, 0x00, 0x17, 0x00, 0x19, 0x40, 0x17, 0xc0, 0x0f, 0xc0, 0,
        ];
        let group = [0x84, 0, 0x80, 0x90, 0x80, 0x8a, 0xc1, 5, 1, 0xc1];
        let update = [0x84, 0, 0x80, 0x48, 0, 0x05, 0x80, 0x06, 0];
        let inherit = [0x86, 0, 0x40, 0x90, 0x80];
        let mut session = ivf(
            *b"VP90",
            &[
                &key,
                &explicit,
                &group,
                &update,
                &inherit,
                &[0x8a],
                &[0],
                &inherit,
                &key,
            ],
        );
        session.source = ByteSource::from_bytes("unavailable", Bytes::new());
        let graph = session.presentation();
        let event = |id| {
            graph
                .displays_for_record(FrameId(id))
                .next()
                .unwrap_or_else(|| panic!("no display for record {id}"))
                .target
                .unwrap()
        };
        let format = |picture| indexed_vp9_picture(&session, picture).unwrap();
        let size = |picture| {
            let s = format(picture).size.unwrap();
            [s.coded, s.render].map(|pair| pair.map(|v| v.get()))
        };
        assert_eq!(size(event(0)), [[16, 16]; 2]);
        assert_eq!(size(event(1)), [[47, 51], [96, 64]]);
        assert_eq!(size(event(2)), [[47, 51]; 2]);
        assert_eq!(
            graph.picture(event(2)).unwrap().output,
            PictureOutput::Hidden
        );
        assert_eq!(size(event(4)), [[23, 25]; 2]);
        assert_eq!(size(event(5)), [[23, 25]; 2]);
        assert_ne!(event(4), event(5));
        assert_eq!(graph.restart(FrameId(6)), Restart::Damaged);
        assert!(format(event(7)).size.is_none());
        assert!(format(event(7)).color.is_none());
        assert_eq!(format(event(8)), format(event(0)));
        assert_eq!(
            indexed_video_color(&session, FrameId(5)),
            indexed_video_color(&session, FrameId(0))
        );
        assert!(indexed_video_color(&session, FrameId(0)).is_some());
        assert!(indexed_vp9_picture(&session, PictureId(u32::MAX)).is_none());
    }

    #[test]
    fn vp9_inconsistent_profile_never_refreshes_or_redisplays_a_reference() {
        use codec_vp9::header::Vp9Profile;
        let key = [0x82, 0x49, 0x83, 0x42, 0x20, 0, 0xf0, 0, 0xf6, 0];
        // Profile 2 requests an 8-bit producer, then an inter refresh
        // with a high bit-depth profile tries to replace slot 0.
        let wrong = [0x96, 0, 0x40, 0x90, 0x80];
        let session = ivf(*b"VP90", &[&key, &[0x98], &[0x88], &wrong, &[0x88], &key]);
        let graph = session.presentation();
        let event = |id| {
            graph
                .displays_for_record(FrameId(id))
                .next()
                .unwrap()
                .target
        };
        assert_eq!(event(1), Err(MissingDependency::Vp9ProfileMismatch(0)));
        assert_eq!(event(0), event(2));
        let bad = indexed_vp9_picture(&session, event(3).unwrap()).unwrap();
        assert_eq!(bad.profile, Vp9Profile::Profile2);
        assert!(bad.size.is_none() && bad.color.is_none());
        assert_eq!(graph.restart(FrameId(3)), Restart::Dependent);
        assert!(!session.frame(FrameId(3)).unwrap().is_corrupted);
        assert_eq!(event(4), Err(MissingDependency::EmptySlot(0)));
        assert!(indexed_video_color(&session, FrameId(3)).is_none());
        let before = indexed_vp9_picture(&session, event(0).unwrap()).unwrap();
        assert_eq!(before.profile, Vp9Profile::Profile0);
        assert_eq!(before.color.unwrap().bit_depth.as_u8(), 8);
        assert_eq!(
            indexed_vp9_picture(&session, event(5).unwrap()),
            Some(before)
        );
    }

    #[test]
    fn vp9_explicit_size_needs_one_compatible_scale_before_refresh() {
        // LAST, GOLDEN and ALTREF use slots 0, 1 and 2. Only slot 0 is replaced.
        let key = [0x82, 0x49, 0x83, 0x42, 0x20, 0, 0xf0, 0, 0xf6, 0];
        let small = [0x86, 0x00, 0x40, 0x90, 0x00, 0x07, 0x80, 0x03, 0x00];
        let large = [0x86, 0x00, 0x40, 0x90, 0x00, 0x80, 0x00, 0x07, 0x80];
        for bad in [&small, &large] {
            let s = ivf(*b"VP90", &[&key, bad, &[0x88]]);
            let target = |id| {
                s.presentation()
                    .displays_for_record(FrameId(id))
                    .next()
                    .unwrap()
                    .target
            };
            let format = indexed_vp9_picture(&s, target(1).unwrap()).unwrap();
            assert!(format.color.is_none());
            assert_eq!(target(2), Err(MissingDependency::EmptySlot(0)));
        }
        // The limits are inclusive. 512x512 can use only the 256x256
        // slot, then 8x8 can use either of the two remaining 16x16 slots.
        let limit = [0x86, 0x00, 0x40, 0x90, 0x00, 0x7f, 0x80, 0x7f, 0x80];
        let grow = [0x86, 0x00, 0x40, 0x90, 0x00, 0xff, 0x80, 0xff, 0x80];
        let shrink = [0x86, 0x00, 0x40, 0x90, 0x00, 0x03, 0x80, 0x03, 0x80];
        let s = ivf(*b"VP90", &[&key, &limit, &grow, &shrink, &[0x88]]);
        for (id, extent) in [16, 256, 512, 8, 8].into_iter().enumerate() {
            let event = s
                .presentation()
                .displays_for_record(FrameId(id as u32))
                .next()
                .unwrap();
            let format = indexed_vp9_picture(&s, event.target.unwrap()).unwrap();
            assert!(format.color.is_some());
            assert_eq!(format.size.unwrap().coded.map(|v| v.get()), [extent; 2]);
        }
    }

    #[test]
    fn vp9_partial_refresh_allows_range_but_not_reference_format_changes() {
        // Profile 0 intra-only restores BT.601 studio range in slot 1.
        // The inter picture names slots 0, 1, 2, taking its size from 0.
        let intra = [0x84, 0xe9, 0x30, 0x68, 0x40, 0x40, 1, 0xe0, 1, 0xec, 0];
        let inter = [0x86, 0, 0x40, 0x92, 0x9c];
        for (color, compatible) in [(0x30, true), (0x50, false)] {
            let key = [0x82, 0x49, 0x83, 0x42, color, 0, 0xf0, 0, 0xf6, 0];
            let s = ivf(*b"VP90", &[&key, &intra, &inter, &[0x8a]]);
            let graph = s.presentation();
            let target = |id| {
                graph
                    .displays_for_record(FrameId(id))
                    .next()
                    .unwrap()
                    .target
            };
            let format = |id| indexed_vp9_picture(&s, target(id).unwrap()).unwrap();
            assert!(format(0).color.unwrap().color_range.is_full_range());
            if compatible {
                assert_eq!(format(2).size, format(0).size);
                assert!(!format(2).color.unwrap().color_range.is_full_range());
                assert_eq!(target(3), target(0));
            } else {
                assert!(format(2).size.is_none() && format(2).color.is_none());
                assert!(indexed_video_color(&s, FrameId(2)).is_none());
                assert_eq!(target(3), Err(MissingDependency::EmptySlot(2)));
            }
        }
    }

    #[test]
    fn vp9_scaled_reference_and_inter_picture_have_independent_sizes() {
        for (bytes, depth, sampling) in [
            (
                include_bytes!("../../../codec/vp9/tests/data/scaled-422-10.ivf").as_slice(),
                10,
                (true, false),
            ),
            (
                include_bytes!("../../../codec/vp9/tests/data/scaled-440-12.ivf").as_slice(),
                12,
                (false, true),
            ),
        ] {
            let session = Inputs::from_bytes("scaled.ivf", bytes.into(), None).unwrap();
            let graph = session.presentation();
            assert_eq!(graph.pictures().len(), 2);
            assert_eq!(graph.displays().len(), 1);
            for (i, dimensions) in [[35, 29], [47, 51]].into_iter().enumerate() {
                let picture = graph.pictures()[i];
                let format = indexed_vp9_picture(&session, picture.id).unwrap();
                assert_eq!(format.profile, codec_vp9::header::Vp9Profile::Profile3);
                let size = format.size.unwrap();
                assert_eq!(size.coded.map(|v| v.get()), dimensions);
                assert_eq!(size.render, size.coded);
                let color = format.color.unwrap();
                assert_eq!(color.bit_depth.as_u8(), depth);
                assert_eq!((color.subsampling_x, color.subsampling_y), sampling);
            }
        }
    }

    #[test]
    fn vp9_index_is_navigable_and_damage_invalidates_only_future_references() {
        // The hidden inter frame refreshes slot 2. Two instructions present it.
        let group = [0x84, 0, 0x80, 1, 0, 0x8a, 0xc1, 5, 1, 0xc1];
        let bad = [0x8a, 0, 0xc1, 1, 1, 0xc1];
        let session = ivf(*b"VP90", &[&group, &[0x8a], &bad, &[0x8a]]);
        let g = session.presentation();
        assert_eq!(g.pictures().len(), 1);
        assert_eq!(g.displays().len(), 3);
        assert_eq!(g.displays()[0].target, Ok(PictureId(0)));
        assert_eq!(g.displays()[1].target, Ok(PictureId(0)));
        assert_eq!(g.displays()[2].target, Err(MissingDependency::EmptySlot(2)));
        assert_eq!(g.restart(FrameId(2)), Restart::Damaged);
        for frame in [FrameId(0), FrameId(2)] {
            let f = session.frame(frame).unwrap();
            assert_eq!(f.sub_units.len(), 3);
            let index = session.sub_unit(f.sub_units[2]).unwrap();
            assert_eq!(
                index.byte_range,
                f.payload_range.end - 4..f.payload_range.end
            );
            assert_eq!(
                session.sub_unit(f.sub_units[1]).unwrap().byte_range.end,
                index.byte_range.start
            );
            let stack = session.resolve_lineage(EntityAnchor::SubUnit(index.id));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert!(view.tree.nodes.iter().any(|n| n.name() == "frame_size"));
        }
    }

    #[test]
    fn raw_obus_extend_the_same_action_without_synthesizing_samples_or_clocks() {
        let raw = [
            SEQUENCE,
            &[0x1a, 4, 0x14, 0, 0xa1, 0xe0],
            &[0x22, 1, 0x91],
            &[0x22, 1, 0x92],
            &[0x12, 0],
            &[0x2a, 1, 0x80],
        ]
        .concat();
        let source = ByteSource::from_bytes("raw.obu", raw.into());
        let mut builder = SessionBuilder::new(crate::formats::AV1_OBU, SessionOrigin::Recording);
        let mut draft = ingest::av1::ingest_av1_obu(&source).unwrap();
        let mut frames = draft.frames.split_off(3);
        let before = builder.snapshot(source.clone(), &mut draft).unwrap();
        for f in frames.drain(..) {
            draft.frames.push(f);
        }
        let after = builder.snapshot_appended(source, &mut draft).unwrap();
        assert!(!after.extends_revision(before.revision));
        assert!(after.presentation().samples().is_empty());
        assert_eq!(after.presentation().displays().len(), 1);
        let event = after.presentation().displays()[0];
        assert!(after.display_time(event.id).is_none());
        let spans = after
            .action_spans(event.trigger)
            .map(|s| s.range)
            .collect::<Vec<_>>();
        assert_eq!(spans, [13..19, 19..22, 22..25]);
        assert_eq!(before.action_spans(event.trigger).count(), 2);
        assert_eq!(
            after.presentation().actions_for_record(FrameId(4)).count(),
            0
        );
        assert_eq!(
            after.presentation().actions_for_record(FrameId(5)).count(),
            0
        );
    }

    #[test]
    fn missing_or_invalid_headers_are_not_restart_points_or_valid_export_records() {
        let short = [SEQUENCE, &[0x32, 1, 0x10]].concat();
        let key = [0x32, 4, 0x14, 0, 0xa1, 0xe0];
        let session = ivf(*b"AV01", &[&short, &key, &[0x1a, 1, 0xf0], SHOW_SEVEN]);
        assert_eq!(session.presentation().restart(FrameId(0)), Restart::Damaged);
        assert!(session.frames[0].is_corrupted);
        assert!(session.frames[2].is_corrupted);
        assert!(session.frames[3].is_error_propagated);
        assert_eq!(
            session
                .clean_keyframes(TrackId(0))
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [FrameId(1)]
        );
        let issue = session
            .diagnostics
            .iter()
            .find(|d| d.code == "CORRUPTED_FRAME" && d.frame_id == Some(FrameId(0)))
            .unwrap();
        assert!(issue.detail.contains("header"));
        let range = crate::ExportRange {
            start_frame: 0,
            end_frame: 3,
            snap_to_gop_idr: false,
        };
        assert_eq!(session.export_plan(range).unwrap().damaged_records, 3);
        let graph = session.presentation();
        assert_eq!(graph.displays().len(), 2);
        assert_eq!(
            graph.displays()[1].target,
            Err(MissingDependency::EmptySlot(7))
        );
    }

    #[test]
    fn frame_header_waits_for_a_tile_group_before_exposing_a_picture() {
        let raw = [SEQUENCE, &[0x1a, 4, 0x14, 0, 0xa1, 0xe0], &[0x22, 1, 0x91]].concat();
        let source = ByteSource::from_bytes("raw.obu", raw.into());
        let mut builder = SessionBuilder::new(crate::formats::AV1_OBU, SessionOrigin::Recording);
        let mut draft = ingest::av1::ingest_av1_obu(&source).unwrap();
        let end = draft.frames.split_off(2);
        let waiting = builder.snapshot(source.clone(), &mut draft).unwrap();
        assert!(waiting.presentation().pictures().is_empty());
        assert!(waiting.presentation().displays().is_empty());
        assert!(waiting.clean_keyframes(TrackId(0)).is_empty());
        let header = waiting
            .presentation()
            .actions_for_record(FrameId(1))
            .next()
            .unwrap();
        assert_eq!(waiting.action_spans(header.id).count(), 1);
        for f in end {
            draft.frames.push(f);
        }
        let ready = builder.snapshot_appended(source, &mut draft).unwrap();
        assert!(!ready.extends_revision(waiting.revision));
        assert_eq!(ready.presentation().pictures()[0].producer, header.id);
        assert_eq!(ready.presentation().displays()[0].trigger, header.id);
        assert_eq!(ready.clean_keyframes(TrackId(0)).first(), Some(&FrameId(1)));
        assert_eq!(ready.action_spans(header.id).count(), 2);
        assert!(waiting.presentation().pictures().is_empty());
        assert!(waiting.clean_keyframes(TrackId(0)).is_empty());
        let missing = ivf(
            *b"AV01",
            &[&[SEQUENCE, &[0x1a, 4, 0x14, 0, 0xa1, 0xe0]].concat()],
        );
        assert_eq!(missing.presentation().restart(FrameId(0)), Restart::Damaged);
        assert!(missing.presentation().pictures().is_empty());
    }

    #[test]
    fn an_unfinished_header_is_only_rejected_when_a_boundary_is_known() {
        // End the prefix on a complete export block so its cached damage
        // count and the visible frame have to agree after publication.
        let mut raw = [0x12, 0].repeat(126);
        raw.extend_from_slice(SEQUENCE);
        raw.extend_from_slice(&[0x1a, 4, 0x14, 0, 0xa1, 0xe0]);
        for delimiter in [false, true] {
            let mut bytes = raw.clone();
            if delimiter {
                bytes.extend_from_slice(&[0x12, 0]);
            }
            let source = ByteSource::from_bytes("raw.obu", bytes.into());
            let mut builder =
                SessionBuilder::new(crate::formats::AV1_OBU, SessionOrigin::Recording);
            let mut draft = ingest::av1::ingest_av1_obu(&source).unwrap();
            let end = draft.frames.split_off(128);
            let waiting = builder.snapshot(source.clone(), &mut draft).unwrap();
            let header = FrameId(127);
            let range = crate::ExportRange {
                start_frame: 0,
                end_frame: 127,
                snap_to_gop_idr: false,
            };
            assert_eq!(waiting.presentation().restart(header), Restart::Unknown);
            assert!(waiting.diagnostics.is_empty());
            assert_eq!(waiting.export_plan(range).unwrap().damaged_records, 0);
            let done = if delimiter {
                for f in end {
                    draft.frames.push(f);
                }
                builder
                    .snapshot_appended(source.clone(), &mut draft)
                    .unwrap()
            } else {
                builder
                    .finish_diagnostics_if_changed(source.clone(), &mut draft)
                    .unwrap()
                    .unwrap()
            };
            assert!(!done.extends_revision(waiting.revision));
            assert_eq!(done.presentation().restart(header), Restart::Damaged);
            assert!(done.frame(header).unwrap().is_corrupted);
            assert!(done.clean_keyframes(TrackId(0)).is_empty());
            assert!(done.presentation().pictures().is_empty());
            assert!(
                done.diagnostics
                    .iter()
                    .any(|d| d.code == "CORRUPTED_FRAME" && d.frame_id == Some(header))
            );
            let plan = done.export_plan(range).unwrap();
            assert_eq!(plan.damaged_records, 1);
            assert_eq!(plan.first_damaged, Some(header));
            assert!(!waiting.frame(header).unwrap().is_corrupted);
            assert_eq!(waiting.export_plan(range).unwrap().damaged_records, 0);
            assert!(
                builder
                    .finish_diagnostics_if_changed(source, &mut draft)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn an_incomplete_hidden_frame_does_not_extend_the_presentation_timeline() {
        let key = [SEQUENCE, &[0x32, 4, 0x14, 0, 0xa1, 0xe0]].concat();
        let hidden = [0x1a, 4, 0x28, 0x20, 0, 0x40];
        let s = ivf_with_times(*b"AV01", &[&key, &hidden, &key], |i| [0, 1_000, 1][i]);
        assert_eq!(s.presentation().restart(FrameId(1)), Restart::Damaged);
        assert_eq!(s.presentation().has_display(FrameId(1)), Some(false));
        assert_eq!(s.frame_time(FrameId(1)).unwrap().ticks, 1_000);
        assert_eq!(s.summary.duration_ms, 41);
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.code == "CORRUPTED_FRAME" && d.frame_id == Some(FrameId(1)))
        );
        assert!(
            s.diagnostics
                .iter()
                .all(|d| !matches!(d.code.as_str(), "PTS_DISCONTINUITY" | "DTS_ROLLBACK"))
        );
    }

    #[test]
    fn a_missing_sequence_or_reference_never_creates_a_picture() {
        let session = ivf(*b"AV01", &[&[0x32, 1, 0x10], SEQUENCE, SHOW_SEVEN]);
        let g = session.presentation();
        assert!(g.pictures().is_empty());
        assert_eq!(g.restart(FrameId(0)), Restart::MissingConfiguration);
        assert!(session.clean_keyframes(TrackId(0)).is_empty());
        assert_eq!(g.displays().len(), 1);
        assert_eq!(g.displays()[0].target, Err(MissingDependency::EmptySlot(7)));
    }
}
