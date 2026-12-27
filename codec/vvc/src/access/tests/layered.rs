//! VTM 24.0 independent output-layer groups and actual inter-layer prediction.
use super::*;

const GROUPED: &[u8] = include_bytes!("../../../tests/vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../../../tests/vtm-ilrp.vvc");
const SPATIAL: &[u8] = include_bytes!("../../../tests/vtm-spatial.vvc");

fn physical(data: &'static [u8]) -> (VvcLayerSurvey, Vec<VvcPhysicalAccessUnit<usize>>) {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(data)).unwrap();
    let mut splitter = VvcAccessUnitSplitter::default();
    let mut survey = VvcLayerSurvey::default();
    let mut units = Vec::new();
    for (i, record) in stream.units().iter().enumerate() {
        let nal = &record.nal;
        survey.observe(nal.header());
        if let Some(au) = splitter
            .push(nal.clone(), i)
            .unwrap_or_else(|e| panic!("physical NAL {i} {:?}: {e:?}", nal.header()))
        {
            units.push(au);
        }
    }
    units.extend(splitter.finish().unwrap());
    (survey, units)
}

fn grouped(
    data: &'static [u8],
    point: Option<VvcOperatingPoint>,
) -> Vec<VvcLayeredAccessUnit<VvcExtractionSource<usize>>> {
    let (survey, input) = physical(data);
    let VvcOlsSelection::Layered(plan) = survey.select_ols(&input[0], point, None).unwrap() else {
        panic!("expected a grouped OLS")
    };
    let mut reader = plan.assembler().unwrap();
    let mut output = Vec::new();
    for physical in input {
        for (nal, tag) in plan.extract_au(physical).unwrap() {
            let i = *tag.original();
            if let Some(au) = reader
                .push(nal, tag)
                .unwrap_or_else(|e| panic!("projected NAL {i}: {e:?}"))
            {
                output.push(au);
            }
        }
    }
    output.extend(reader.finish().unwrap());
    output
}

#[test]
fn vtm_independent_group_keeps_both_output_layers() {
    let output = grouped(GROUPED, None);
    assert_eq!(output.len(), 3);
    for (i, au) in output.iter().enumerate() {
        assert_eq!(au.starts_cvs(), i == 0);
        assert_eq!(au.pictures().len(), 2);
        for (j, pu) in au.pictures().enumerate() {
            assert!(pu.is_independent_layer() && pu.is_output_layer());
            assert_eq!(pu.layer_id().get() as usize, j);
            assert_eq!(pu.starts_clvs(), i == 0);
            assert_eq!(pu.poc(), i as i32);
            assert_eq!(pu.units(), &au.units()[pu.unit_range()]);
        }
    }
}

#[test]
fn vtm_dependent_b_slice_in_idr_references_same_au_base_layer() {
    let output = grouped(ILRP, None);
    assert_eq!(output.len(), 3);
    for (i, au) in output.iter().enumerate() {
        assert_eq!(au.dpb_parameters().dpb_max_dec_pic_buffering_minus1, 15);
        if i != 0 {
            assert!(au.follows(&output[i - 1].position()));
        }
        let mut pictures = au.pictures();
        let base = pictures.next().unwrap();
        let enhanced = pictures.next().unwrap();
        assert!(base.is_independent_layer() && !base.is_output_layer());
        assert!(!enhanced.is_independent_layer() && enhanced.is_output_layer());
        assert_eq!(base.poc(), i as i32);
        assert_eq!(enhanced.poc(), base.poc());
        let config = enhanced.config();
        let sets = || {
            config
                .vps()
                .into_iter()
                .chain([config.sps(), config.pps()])
                .chain(config.aps())
        };
        assert_eq!(
            VvcConfig::try_from_active_parameter_sets_in_layer(sets(), enhanced.layer_id())
                .unwrap(),
            *config
        );
        assert!(VvcConfig::try_from_active_parameter_sets(sets()).is_err());
        assert!(
            VvcConfig::try_from_active_parameter_sets_in_layer(sets(), base.layer_id()).is_err()
        );
        let slice = &enhanced.slices()[0];
        assert_eq!(slice.slice_type(), VvcSliceType::B);
        assert_eq!(slice.active_counts(), [1, 1]);
        let selected = slice.reference_lists(enhanced.picture_header())[0]
            .selected(enhanced.config().sequence(), 0)
            .unwrap();
        assert_eq!(selected.entries[0].ilrp_idx, Some(0));
        assert_eq!(
            enhanced.direct_reference(0).unwrap().layer_id,
            base.layer_id()
        );
        assert!(enhanced.direct_reference(1).is_none());
    }
}

#[test]
fn layer_parameters_can_be_supplied_out_of_band_without_fake_origins() {
    let (survey, input) = physical(ILRP);
    let selection = survey.select_ols(&input[0], None, None).unwrap();
    let transformed = selection
        .extract_au(input.into_iter().next().unwrap())
        .unwrap();
    let (sets, picture): (Vec<_>, Vec<_>) = transformed
        .into_iter()
        .partition(|(nal, _)| selection.includes_parameter(nal.header()));
    let VvcOlsSelection::Layered(plan) = selection else {
        panic!()
    };
    let mut reader = VvcLayeredAccessUnitAssembler::try_with_parameter_sets(
        plan.clone(),
        sets.iter().map(|(nal, _)| nal),
    )
    .unwrap();
    for (nal, source) in picture {
        assert!(reader.push(nal, source).unwrap().is_none());
    }
    let au = reader.finish().unwrap().unwrap();
    assert_eq!(au.pictures().len(), 2);
    assert!(
        au.units()
            .iter()
            .all(|(nal, _)| !nal.header().nal_unit_type.is_parameter_set())
    );
    assert!(
        VvcLayeredAccessUnitAssembler::<()>::try_with_parameter_sets(plan, [&au.units()[0].0])
            .is_err()
    );
}

#[test]
fn vtm_ilrp_fields_point_to_the_original_header_and_reject_unknown_direct_layers() {
    let output = grouped(ILRP, None);
    let pu = output[0].pictures().nth(1).unwrap();
    let ctx = VvcNalContext::Picture {
        config: pu.config(),
        picture_header: None,
    };
    // VTM 24 D_HEADER, first enhancement IDR at bytes [451,504).
    // L0 and L1 each contain a single inter_layer_ref_pic_flag and ue(0).
    let bytes = Bytes::from_static(&ILRP[451..504]);
    let trace = VvcInspectedNal::inspect_bytes_with(bytes.clone(), ctx);
    let plain =
        VvcInspectedNal::decode_wire_with(&mut ByteReader::from_bytes(bytes.clone()), ctx).unwrap();
    assert_eq!(trace.parsed.unwrap(), plain);
    assert_coverage(&trace.tree, bytes.len());
    for (list, offset) in [(0, 1), (1, 6)] {
        let prefix = format!("ref_pic_lists[{list}].ref_pic_list_struct.reference[0]");
        let flag = trace
            .tree
            .find_by_path(&format!("{prefix}.inter_layer_ref_pic_flag"))
            .unwrap();
        assert_eq!(flag.value, SyntaxValue::Bool(true));
        assert_eq!(flag.span.start, BitPos::new(6, offset));
        let field = trace
            .tree
            .find_by_path(&format!("{prefix}.ilrp_idx"))
            .unwrap();
        assert_eq!(field.value, SyntaxValue::UInt(0));
        assert_eq!(field.span.start, BitPos::new(6, offset + 1));
        assert_eq!(
            trace.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
    }
    let mut corrupt = bytes.to_vec();
    assert_eq!(corrupt[6], 0x6b);
    corrupt[6] = 0x53; // L0 ilrp_idx = ue(1), only direct layer index 0 exists
    let bad = Bytes::from(corrupt);
    let mut reader = ByteReader::from_bytes(bad.clone());
    let plain = VvcInspectedNal::decode_wire_with(&mut reader, ctx).unwrap_err();
    let (trace, rest) = VvcInspectedNal::inspect_prefix_with(bad, ctx);
    assert_eq!(reader.remaining(), rest.len());
    assert_eq!(trace.parsed.unwrap_err().to_string(), plain.to_string());
    let field = trace
        .tree
        .find_by_path("ref_pic_lists[0].ref_pic_list_struct.reference[0].ilrp_idx")
        .unwrap();
    assert_eq!(field.span.start, BitPos::new(6, 2));
    assert_eq!(field.status, NodeStatus::Invalid);
    assert!(trace.tree.diagnostics.iter().any(|d| d.node_id == field.id));
}

#[test]
fn vtm_spatial_substream_uses_actual_layer_temporal_limits() {
    let (survey, input) = physical(SPATIAL);
    assert!(
        survey
            .select_ols(
                &input[0],
                Some(VvcOperatingPoint::try_new(1, 1).unwrap()),
                None
            )
            .is_err()
    );
    for (tid, n) in [(0, 1), (2, 2), (3, 3), (4, 5)] {
        let point = VvcOperatingPoint::try_new(1, tid).unwrap();
        let output = grouped(SPATIAL, Some(point));
        assert_eq!(output.len(), n);
        for (i, au) in output.iter().enumerate() {
            assert_eq!(au.operating_point(), point);
            assert_eq!(au.pictures().len(), if i < 2 { 2 } else { 1 });
            for pu in au.pictures() {
                let width = if pu.is_output_layer() { 96 } else { 64 };
                assert_eq!((pu.config().width(), pu.config().height()), (width, width));
                assert_eq!(pu.poc(), [0, 4, 2, 1, 3][i]);
                assert_eq!(pu.temporal_id(), [0, 2, 3, 4, 4][i]);
            }
        }
    }
}
