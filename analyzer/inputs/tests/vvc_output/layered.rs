//! VTM 24 output picture lists, with one physical first-VCL record per PU.
use super::*;
use analyzer_inputs::ingest::elementary::FrameAssembly;

const GROUPED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp.vvc");
const SPATIAL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-spatial.vvc");

fn key(frame: &FrameAssembly) -> (u8, i32) {
    let FrameSyntax::Vvc { layer, poc, .. } = frame.syntax else {
        panic!("expected VVC");
    };
    (layer.spatial, poc.unwrap())
}

#[test]
fn layered_outputs_have_distinct_records_and_no_synthetic_clock_or_replay_start() {
    for (data, count, expected) in [
        (
            GROUPED,
            6,
            &[(0, 0), (1, 0), (0, 1), (1, 1), (0, 2), (1, 2)][..],
        ),
        (ILRP, 6, &[(1, 0), (1, 1), (1, 2)]),
        (SPATIAL, 7, &[(1, 0), (1, 1), (1, 2), (1, 3), (1, 4)]),
    ] {
        for eob in [false, true] {
            let session = raw(if eob { with_eob(data) } else { data.to_vec() });
            let graph = session.presentation();
            let frames = assemblies(&session).unwrap().frames();
            assert_eq!(frames.len(), count);
            assert_eq!(graph.pictures().len(), count);
            assert!(
                session
                    .analysis_views(session.tracks[0].id)
                    .iter()
                    .any(|view| view.kind == ViewKind::References)
            );
            for (i, frame) in frames.iter().enumerate() {
                let (layer, poc) = key(frame);
                let picture = &graph.pictures()[i];
                let action = graph.action(picture.producer).unwrap();
                assert_eq!(action.record, frame.record);
                assert_eq!(picture.layer.unwrap().spatial, layer);
                let refs = session.picture_references(frame.record).unwrap();
                assert_eq!(refs.poc, i64::from(poc));
                assert_eq!(
                    refs.slices[0].sub_unit_id,
                    SubUnitId(frame.coded.start as u32)
                );
                assert_eq!(refs.dpb.marking.is_random_access_reset(), i == 0);
                if i != 0 {
                    let previous = &frames[i - 1];
                    assert!(previous.record < frame.record);
                    assert_eq!(
                        refs.dpb.before,
                        session
                            .picture_references(previous.record)
                            .unwrap()
                            .dpb
                            .after
                    );
                }
                assert!(matches!(
                    refs.details,
                    PictureDetails::ReferenceSet {
                        decode_start: None,
                        ..
                    }
                ));
                assert!(!frame.reconstruction_supported);
                assert!(!record_preview_compatible(
                    &session,
                    session.frame(frame.record).unwrap()
                ));
                assert_ne!(graph.restart(frame.record), Restart::Candidate);
                if !expected.contains(&(layer, poc)) {
                    assert_eq!(picture.output, PictureOutput::Hidden);
                    assert!(graph.first_display_for_picture(picture.id).is_none());
                } else if !eob {
                    assert_eq!(picture.output, PictureOutput::Implicit);
                }
            }
            let actual = graph
                .displays()
                .iter()
                .map(|event| {
                    let target = graph.picture(event.target.unwrap()).unwrap();
                    let frame = &frames[target.id.0 as usize];
                    assert_eq!(event.trigger, graph.pictures().last().unwrap().producer);
                    assert_eq!(session.display_clock_record(event.id), Some(frame.record));
                    assert!(session.display_time(event.id).is_none());
                    key(frame)
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, if eob { expected } else { &[] });
        }
    }
}

#[test]
fn both_lists_resolve_to_the_same_hidden_pu_without_duplicate_dependents() {
    let session = raw(ILRP.to_vec());
    let frames = assemblies(&session).unwrap().frames();
    for i in 0..3 {
        let base = &frames[2 * i];
        let upper = &frames[2 * i + 1];
        assert_eq!(base.group, upper.group);
        assert!(base.coded.end <= upper.coded.start);
        assert_eq!(key(base), (0, i as i32));
        assert_eq!(key(upper), (1, i as i32));
        let refs = session.picture_references(upper.record).unwrap();
        assert_eq!(refs.slices[0].slice_type, SliceKind::B);
        assert_eq!(
            refs.slices[0].lists,
            [vec![Some(base.record)], vec![Some(base.record)]]
        );
        assert!(refs.dpb.before.iter().any(|e| e.frame == base.record));
        assert_eq!(
            session
                .reference_dependents(base.record)
                .iter()
                .filter(|&&id| id == upper.record)
                .count(),
            1
        );
        let PictureDetails::ReferenceSet { rps, .. } = &refs.details else {
            panic!()
        };
        assert_eq!(rps.len(), 1);
        assert_eq!(
            rps[0].target,
            ReferenceTarget::InterLayer {
                layer_id: 0,
                poc: i as i64
            }
        );
        assert!(rps[0].used);
        assert_eq!(rps[0].source.frame_id(), Some(base.record));
        let summary = refs.rps_summary().unwrap();
        assert!(summary.contains(&format!("ILRP layer 0 POC {i} → #{}", base.record.0)));
    }
}

#[test]
fn spatial_rpr_retains_list_slot_and_the_physical_layer_zero_record() {
    let session = raw(SPATIAL.to_vec());
    let index = assemblies(&session).unwrap();
    let frames = index.frames();
    let mut seen = Vec::new();
    for (i, frame) in frames.iter().enumerate() {
        let refs = session.picture_references(frame.record).unwrap();
        let (layer, poc) = key(frame);
        for slice in &refs.slices {
            for scale in index.vvc_resampled_references(slice.sub_unit_id) {
                assert_eq!(layer, 1);
                let lower = &frames[i - 1];
                assert_eq!(key(lower), (0, poc));
                assert!(scale.active && scale.scale.constraints_active);
                assert_eq!((scale.scale.x, scale.scale.y), (10_923, 10_923));
                assert_eq!(scale.poc, poc);
                assert_eq!(scale.frame, Some(lower.record));
                assert_eq!(slice.lists[scale.list][scale.index], scale.frame);
                seen.push((poc, scale.list, scale.index));
            }
        }
    }
    assert_eq!(seen, [(0, 0, 0), (0, 1, 0), (4, 0, 1), (4, 1, 0)]);
}

#[test]
fn failure_in_one_layer_never_publishes_partial_references_or_pending_output() {
    // Omit layer 1 of the second AU. The third AU first resolves both
    // layer-0 predecessors, then fails to find layer 1 at POC 1.
    let original = raw(GROUPED.to_vec());
    let group = assemblies(&original).unwrap().frames()[2].group.clone();
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(GROUPED)).unwrap();
    let mut damaged = Vec::new();
    for (i, unit) in stream.units().iter().enumerate() {
        if group.contains(&i) && unit.nal.header().nuh_layer_id.get() == 1 {
            continue;
        }
        append(&mut damaged, &unit.nal);
    }
    let session = raw(with_eob(&damaged));
    let index = assemblies(&session).unwrap();
    let frames = index.frames();
    assert_eq!(frames.len(), 5);
    assert!(session.presentation().displays().is_empty());
    for frame in frames.range(..3) {
        assert!(session.picture_references(frame.record).is_some());
        assert!(
            session
                .reference_dependents(frame.record)
                .iter()
                .all(|&id| id < frames[3].record)
        );
    }
    for frame in frames.range(3..) {
        assert!(matches!(
            frame.syntax,
            FrameSyntax::Vvc {
                poc: None,
                output: PictureOutput::Unknown,
                ..
            }
        ));
        let error = session.reference_error(frame.record).unwrap();
        assert!(matches!(
            yams_diagnostics::find_source::<VvcCodecError>(error),
            Some(VvcCodecError::InvalidPicture {
                reason: "missing active reference picture"
            })
        ));
        assert!(session.picture_references(frame.record).is_none());
        assert!(
            index
                .vvc_resampled_references(SubUnitId(frame.coded.start as u32))
                .is_empty()
        );
    }
}
