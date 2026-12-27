//! Physical VVC NAL records, explicit operating points and §C.6 playback.
use super::*;
use analyzer_inputs::{
    AnalyzerError, AnalyzerResult, ByteSource, IndexObserver, IndexPhase, InputOptions,
    RecordingReader, VvcOperatingPoint,
    ingest::elementary::{VvcProjection, VvcRestartParameter},
};

const BOTH: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc");
const TEMPORAL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vvenc-b.vvc");

fn selected(text: &str) -> InputOptions {
    InputOptions::default()
        .with_vvc_operating_point(InputOptions::parse_vvc_operating_point(text).unwrap())
}

fn source(data: &'static [u8]) -> ByteSource {
    ByteSource::from_bytes("test.vvc", Bytes::from_static(data))
}

fn origins<'a>(slots: impl Iterator<Item = VvcRestartParameter<'a>>) -> Vec<u32> {
    let mut ids = slots
        .map(|slot| match slot {
            VvcRestartParameter::Unit(id) => id.0,
            VvcRestartParameter::Declared { .. } => panic!("unexpected out-of-band declaration"),
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids
}

#[test]
fn vvc_projection_preserves_raw_layers_and_uses_only_selected_parameter_origins() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    let data = Bytes::from_static(BOTH);
    let s = Inputs::from_bytes("both.vvc", data.clone(), Some(Path::new("both.vvc"))).unwrap();
    check_video_track(&s, codecs::VVC, 3);
    let index = assemblies(&s).unwrap();
    assert_eq!(index.requested_vvc_operating_point(), None);
    assert_eq!(s.sub_units.len(), 25);
    let frames = index.frames();
    assert_eq!(frames.len(), 3);
    for (i, frame) in frames.iter().enumerate() {
        assert_eq!(frame.group, [0..15, 15..20, 20..25][i]);
        assert_eq!(frame.record, FrameId([7, 16, 21][i]));
        assert!(
            matches!(frame.syntax, FrameSyntax::Vvc { operating_point, layer, .. }
            if operating_point.ols_index() == 0 && layer.spatial == 0)
        );
        assert_eq!(origins(index.vvc_active_parameters(frame)), [2, 3, 4, 5, 6]);
    }
    assert!(matches!(
        index.vvc_projection(SubUnitId(1)),
        VvcProjection::Rewritten(_)
    ));
    let opi = view(&s, EntityAnchor::SubUnit(SubUnitId(1)));
    assert_eq!(opi.raw_bytes.as_ref(), &[0, 0x61, 0x4a]);
    assert!(opi.tree.find_by_path("opi_ols_idx").is_none());
    for (id, range, pps) in [(7, 214..330, 0), (13, 573..689, 1)] {
        let unit = &s.sub_units[id];
        let bare = view(&s, EntityAnchor::SubUnit(unit.id));
        assert_eq!(bare.raw_bytes, data.slice(range));
        assert_eq!(
            bare.tree
                .find_by_path("ph_pic_parameter_set_id")
                .unwrap()
                .value,
            SyntaxValue::UInt(pps)
        );
        assert_eq!(
            bare.tree.find_by_path("ph_pic_order_cnt_lsb").is_some(),
            pps == 0
        );
        assert_eq!(
            index.vvc_projection(unit.id) == VvcProjection::Excluded,
            pps != 0
        );
        assert_eq!(unit.label.contains("excluded from OLS"), pps != 0);
    }
    for (first, last, bytes) in [(0, 24, 0..1124), (9, 14, 389..748), (1, 1, 7..14)] {
        let selection = ExportRange {
            start_frame: first,
            end_frame: last,
            snap_to_gop_idr: false,
        };
        assert_eq!(
            export_sample_bytes(&s, selection).unwrap(),
            data.slice(bytes)
        );
    }
}

#[test]
fn explicit_ols_uses_the_same_file_and_memory_reader_and_keeps_nonzero_layer_ids() {
    let options = selected("1:0");
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../codec/vvc/tests/vtm-ols.vvc");
    let file = RecordingReader::open(&options, &path, &mut ()).unwrap();
    let memory = options
        .open_source(source(BOTH), formats::VVC_ANNEX_B)
        .unwrap();
    let requested = VvcOperatingPoint::try_new(1, 0).unwrap();
    for s in [&file, &memory] {
        check_video_track(s, codecs::VVC, 3);
        let index = assemblies(s).unwrap();
        assert_eq!(index.requested_vvc_operating_point(), Some(requested));
        for (i, frame) in index.frames().iter().enumerate() {
            assert_eq!(frame.record, FrameId([13, 18, 23][i]));
            assert!(
                matches!(frame.syntax, FrameSyntax::Vvc { operating_point, layer, .. }
                if operating_point == requested && layer.spatial == 3)
            );
            assert_eq!(
                origins(index.vvc_active_parameters(frame)),
                [2, 9, 10, 11, 12]
            );
        }
        assert_eq!(index.vvc_projection(SubUnitId(7)), VvcProjection::Excluded);
        let raw = view(s, EntityAnchor::SubUnit(SubUnitId(13)));
        assert!(raw.tree.find_by_path("ph_pic_order_cnt_lsb").is_some());
        assert_eq!(raw.raw_bytes.as_ref(), &BOTH[573..689]);
    }
}

#[test]
fn temporal_selection_resolves_the_inferred_vps_and_rejects_missing_sublayers() {
    let s = selected("0:3")
        .open_source(source(TEMPORAL), formats::VVC_ANNEX_B)
        .unwrap();
    let index = assemblies(&s).unwrap();
    assert_eq!(
        index
            .frames()
            .iter()
            .map(|f| match f.syntax {
                FrameSyntax::Vvc { layer, .. } => layer.temporal,
                _ => unreachable!(),
            })
            .collect::<Vec<_>>(),
        [0, 3, 3]
    );
    assert!(
        s.sub_units
            .iter()
            .any(|u| index.vvc_projection(u.id) == VvcProjection::Excluded)
    );
    for (data, selection) in [
        (BOTH, "2:0"),
        (BOTH, "0:1"),
        (TEMPORAL, "0:1"),
        (TEMPORAL, "1:0"),
    ] {
        assert!(
            selected(selection)
                .open_source(source(data), formats::VVC_ANNEX_B)
                .is_err()
        );
    }
    assert!(matches!(
        selected("0:0").open_source(source(IVF), formats::IVF),
        Err(AnalyzerError::UnsupportedFormat(_))
    ));
}

#[test]
fn operating_point_syntax_and_cooperative_cancellation_are_shared_by_all_hosts() {
    let parse = InputOptions::parse_vvc_operating_point;
    assert_eq!(
        parse("256:6").unwrap(),
        VvcOperatingPoint::try_new(256, 6).unwrap()
    );
    for text in [
        "",
        ":",
        "1:",
        ":0",
        "0:7",
        "257:0",
        "1:2:3",
        "-1:0",
        "+0:1",
        "1: 0",
        "0:0\n",
        "999999999:0",
    ] {
        assert!(parse(text).is_err(), "{text}");
    }
    struct Cancel(usize);
    impl IndexObserver for Cancel {
        fn checkpoint(&mut self, phase: IndexPhase) -> AnalyzerResult<()> {
            if matches!(phase, IndexPhase::Reading { offset: 0, .. }) {
                self.0 += 1;
                if self.0 == 2 {
                    return Err(AnalyzerError::Cancelled);
                }
            }
            Ok(())
        }
    }
    assert!(matches!(
        selected("1:0").open_source_observed(source(BOTH), formats::VVC_ANNEX_B, &mut Cancel(0)),
        Err(AnalyzerError::Cancelled)
    ));
}

#[test]
fn a_malformed_following_picture_does_not_erase_an_already_delimited_physical_au() {
    let mut bytes = BOTH[..789].to_vec();
    // Embedded PH in the second AU selects PPS 2, absent in both layers.
    bytes[761] = 0x93;
    let s = Inputs::from_bytes("gap.vvc", bytes.into(), Some(Path::new("gap.vvc"))).unwrap();
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 1);
    assert_eq!(index.frames()[0].record, FrameId(7));
    assert!(s.sub_units[16].label.contains("assembly:"));
}
