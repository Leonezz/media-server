//! VTM 24 output picture lists, with one physical first-VCL record per PU.
use super::*;
use analyzer_inputs::ingest::elementary::FrameAssembly;

const GROUPED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp.vvc");
const SPATIAL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-spatial.vvc");
const INDEPENDENT: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc");

fn delayed_independent() -> Vec<u8> {
    let mut data = INDEPENDENT.to_vec();
    // Both SPSs signal a DPB capacity of three with one reorder slot.
    for i in [48, 407] {
        assert_eq!(data[i], 0x5f);
        data[i] = 0xd7;
    }
    data
}

fn spatial_first_au() -> Vec<u8> {
    // The same OLS, with OPI Htid reduced from 4 to 0.
    let mut first = SPATIAL[..782].to_vec();
    assert_eq!(first[13], 0xd5);
    first[13] = 0xd1;
    first
}

fn targets(s: &AnalysisSession) -> Vec<u32> {
    s.presentation()
        .displays()
        .iter()
        .map(|d| d.target.unwrap().0)
        .collect()
}

#[test]
fn htid_switch_releases_prior_outputs_before_the_new_cvss() {
    let first = spatial_first_au();
    let bytes = [SPATIAL, &first].concat();
    for eob in [false, true] {
        let s = raw(if eob { with_eob(&bytes) } else { bytes.clone() });
        let g = s.presentation();
        assert_eq!(g.pictures().len(), 9);
        let expected = [1, 5, 4, 6, 3, 8];
        assert_eq!(targets(&s), expected[..5 + usize::from(eob)]);
        let frames = assemblies(&s).unwrap().frames();
        for event in g.displays().iter().take(5) {
            assert_eq!(event.trigger, g.pictures()[7].producer);
            let frame = &frames[event.target.unwrap().0 as usize];
            assert_eq!(s.display_clock_record(event.id), Some(frame.record));
            assert!(s.display_time(event.id).is_none());
        }
        let base = s.picture_references(frames[7].record).unwrap();
        assert!(base.dpb.before.is_empty());
        assert!(base.dpb.marking.is_random_access_reset());
    }
}

#[test]
fn independent_ols_switch_preserves_pending_output() {
    // The new CVS selects layer 3 with the earlier parameter sets.
    let b = delayed_independent();
    let bytes = [
        b.as_slice(),
        &b[..13],
        &[0xd1, 0x40],
        &b[569..755],
        &b[848..948],
        &b[1036..],
    ]
    .concat();
    let s = raw(with_eob(&bytes));
    let g = s.presentation();
    assert_eq!(g.pictures().len(), 6);
    assert_eq!(targets(&s), [0, 1, 2, 3, 4, 5]);
    assert_eq!(g.displays()[2].trigger, g.pictures()[3].producer);
}

#[test]
fn an_eob_is_final_even_if_the_next_opi_changes() {
    let tail = spatial_first_au();
    let s = raw([with_eob(SPATIAL), with_eob(&tail)].concat());
    assert_eq!(s.presentation().pictures().len(), 7);
    assert_eq!(targets(&s), [1, 5, 4, 6, 3]);
    let issue = s
        .diagnostics
        .iter()
        .find(|i| i.code == "VVC_ASSEMBLY_INVALID")
        .unwrap();
    assert_eq!(issue.frame_id, Some(s.frames[35].id));
    assert!(s.sub_units[35].label.contains(" (assembly:"));
    assert!(!s.sub_units[34].label.contains(" (assembly:"));
}

#[test]
fn invalid_ols_is_attributed_to_the_original_opi_at_the_next_aud_or_eof() {
    for end in [748, INDEPENDENT.len()] {
        let mut bytes = INDEPENDENT[..end].to_vec();
        bytes[13] = 0xe5; // OLS zero excludes the coded layer 3
        let s = raw(bytes);
        let issue = s
            .diagnostics
            .iter()
            .find(|i| i.code == "VVC_ASSEMBLY_INVALID")
            .unwrap();
        assert_eq!(issue.frame_id, Some(s.frames[1].id));
        assert_eq!(issue.packet_id, Some(s.packets[1].id));
        assert!(issue.detail.contains("bytes 11..14"));
        assert!(s.sub_units[1].label.contains(" (assembly:"));
        assert!(!s.sub_units[14].label.contains(" (assembly:"));
        if end > 748 {
            assert!(!s.sub_units[15].label.contains(" (assembly:"));
        }
    }
}

#[test]
fn a_rejected_physical_au_does_not_consume_the_next_cvss_delimiter() {
    let mut broken = INDEPENDENT[..748].to_vec();
    broken[13] = 0xe5;
    let s = raw(with_eob(&[broken.as_slice(), ILRP].concat()));
    assert_eq!(s.presentation().pictures().len(), 6, "{:?}", s.diagnostics);
    assert_eq!(targets(&s), [1, 3, 5]);
    assert_eq!(s.diagnostics.len(), 1);
    assert_eq!(s.diagnostics[0].frame_id, Some(s.frames[1].id));
    assert_eq!(assemblies(&s).unwrap().frames()[0].group.start, 15);
}

#[test]
fn invalid_upper_layer_does_not_release_prior_output_or_link_it_to_a_later_restart() {
    let b = delayed_independent();
    let mut broken = ILRP[..562].to_vec();
    broken[457] = 0x53; // L0 ilrp_idx = 1, with only direct layer 0 available.
    let bytes = [b.as_slice(), &broken, ILRP].concat();
    let s = raw(with_eob(&bytes));
    let g = s.presentation();
    assert_eq!(g.pictures().len(), 9, "{:?}", s.diagnostics);
    assert_eq!(targets(&s), [0, 1, 4, 6, 8]);
    let issue = s
        .diagnostics
        .iter()
        .find(|i| i.code == "VVC_ASSEMBLY_INVALID")
        .unwrap();
    assert_eq!(issue.frame_id, Some(s.frames[25 + 11].id));
}

#[test]
fn independent_and_layered_readers_exchange_only_output_obligations() {
    let b = delayed_independent();
    let independent = [&b[..13], &[0xe5], &b[14..389], &b[748..848], &b[941..1036]].concat();
    let forward = [b.as_slice(), ILRP].concat();
    let reverse = [GROUPED, &independent].concat();
    for (input, first, expected) in [
        (forward, 3, &[0, 1, 2, 4, 6, 8][..]),
        (reverse, 6, &[0, 1, 2, 3, 4, 5, 6, 7, 8][..]),
    ] {
        let s = raw(with_eob(&input));
        let g = s.presentation();
        assert_eq!(g.pictures().len(), 9, "{:?}", s.diagnostics);
        assert_eq!(targets(&s), expected);
        assert_eq!(
            g.displays()[first - 1].trigger,
            g.pictures()[first].producer
        );
        let frames = assemblies(&s).unwrap().frames();
        let refs = s.picture_references(frames[first].record).unwrap();
        assert!(refs.dpb.before.is_empty());
        assert!(refs.dpb.marking.is_random_access_reset());
    }
}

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
