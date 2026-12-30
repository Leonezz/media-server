//! Physical VVC NAL records, explicit operating points and §C.6 playback.
use super::*;
use analyzer_inputs::{
    AnalyzerError, AnalyzerResult, ByteSource, IndexObserver, IndexPhase, InputOptions,
    RecordingReader, VvcOperatingPoint,
    ingest::elementary::{VvcProjection, VvcRestartParameter},
};

#[path = "../../../../codec/vvc/tests/support/du.rs"]
mod du;

const BOTH: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc");
const GROUPED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
const ILRP: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-ilrp.vvc");
const SPATIAL: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-spatial.vvc");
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
fn vvc_picture_timing_uses_the_buffering_period_of_its_own_au_or_predecessor() {
    use wire_codec::{BitHit, BitPos};
    // VTM 24.0 inserts an emulation-prevention byte inside each 9-bit delay.
    const DU: &[u8] = &du::compliant_du();
    let path = "pic_timing.pt_dpb_output_delay";
    for options in [InputOptions::default(), selected("0:0")] {
        let s = options
            .open_source(source(DU), formats::VVC_ANNEX_B)
            .unwrap();
        for i in [3, 10] {
            let unit = view(&s, EntityAnchor::SubUnit(SubUnitId(i)));
            let packet = view(&s, EntityAnchor::Packet(PacketId(i)));
            assert_eq!(unit.raw_bytes.as_ref(), &DU[208..218]);
            let direct = unit.tree.find_by_path(path).unwrap();
            assert_eq!(direct.value, SyntaxValue::UInt(0));
            assert_eq!(direct.span.start, BitPos::new(5, 1));
            assert_eq!(direct.span.end, BitPos::new(7, 2));
            assert_eq!(direct.span.effective_bits, 9);
            assert_eq!(unit.tree.ebsp_escapes, [6]);
            assert_eq!(
                unit.tree.node_at_bit(BitPos::new(7, 1)),
                BitHit::Node(direct.id)
            );
            let nested = packet.tree.find_by_path(path).unwrap();
            assert_eq!(nested.span, direct.span.shifted_bytes(4));
        }
        for (i, bit, value) in [(4, 1, 50), (7, 3, 0), (11, 1, 50), (14, 3, 0)] {
            let unit = view(&s, EntityAnchor::SubUnit(SubUnitId(i)));
            let packet = view(&s, EntityAnchor::Packet(PacketId(i)));
            let path = "dui_du_cpb_removal_delay_increment";
            let delay = unit.tree.find_by_path(path).unwrap();
            assert_eq!(delay.value, SyntaxValue::UInt(value));
            assert_eq!(delay.span.start, BitPos::new(4, bit));
            assert_eq!(delay.span.effective_bits, 7);
            assert_eq!(
                unit.tree.node_at_bit(delay.span.start),
                BitHit::Node(delay.id)
            );
            assert_eq!(
                packet.tree.find_by_path(path).unwrap().span,
                delay.span.shifted_bytes(4)
            );
        }
    }

    // The same payload after an unreadable replacement BP cannot borrow the
    // old layout. The first timing record must remain inspectable.
    let broken_bp = [0, 0, 0, 1, 0, 0xb9, 0, 1, 0x58, 0x80];
    let sample = [&DU[..336], &broken_bp, &DU[336..]].concat();
    let s = Inputs::from_bytes("cut.vvc", sample.into(), None).unwrap();
    // Both copies are byte-identical. The layout is only meaningful at the
    // first copy's original position, for the owning record.
    let original = &s.sub_units[3];
    let later = &s.sub_units[11];
    for (target, range) in [
        (targets::VVC_NALU, later.byte_range.clone()),
        (
            targets::ANNEX_B,
            s.frame(later.frame_id).unwrap().byte_range.clone(),
        ),
    ] {
        let unbound = analyzer_inputs::inspect::inspect_target_bytes(
            &s,
            target,
            "other copy",
            analyzer_inputs::ByteBacking::StreamSlice {
                outer_range: range.clone(),
                layer_range: range,
            },
            Some(original.frame_id),
        )
        .unwrap();
        assert!(unbound.tree.find_by_path(path).is_none());
    }
    for (i, known) in [(3, true), (11, false)] {
        let raw = view(&s, EntityAnchor::SubUnit(SubUnitId(i)));
        assert_eq!(raw.raw_bytes.as_ref(), &DU[208..218]);
        assert_eq!(raw.tree.find_by_path(path).is_some(), known);
    }
    for (i, known) in [(4, true), (7, true), (12, false), (15, false)] {
        let unit = view(&s, EntityAnchor::SubUnit(SubUnitId(i)));
        assert!(unit.tree.find_by_path("dui_decoding_unit_idx").is_some());
        assert_eq!(
            unit.tree
                .find_by_path("dui_du_cpb_removal_delay_increment")
                .is_some(),
            known
        );
    }
}

const DEPTH_0: &[u8] = &[208, 6, 5, 0, 8, 0, 0x43, 0];
const DRI: &[u8] = &[
    177, 14, 0xf2, 0x47, 0xc1, 0x21, 2, 0x80, 2, 0x21, 0x37, 0x60, 0, 0x10, 0, 8,
];

fn prefix_sei(messages: &[&[u8]]) -> Vec<u8> {
    let mut rbsp = messages.concat();
    rbsp.push(0x80);
    let body = wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(rbsp);
    [&[0, 0, 0, 1, 0, 0xb9][..], &body].concat()
}

fn metadata(
    s: &AnalysisSession,
    index: usize,
) -> &analyzer_inputs::ingest::elementary::VvcPictureMetadata {
    let frame = &assemblies(s).unwrap().frames()[index];
    let FrameSyntax::Vvc {
        metadata: Some(metadata),
        ..
    } = &frame.syntax
    else {
        panic!("missing original SEI metadata for {:?}", frame.record)
    };
    metadata
}

#[test]
fn vvc_film_grain_distinguishes_a_physical_target_from_a_promoted_message() {
    use analyzer_inputs::ingest::elementary::{VvcFilmGrainState, VvcSeiSource};

    // The message targets all layers. C.6 step 3 removes the carrier from
    // OLS 1 before step 9 can promote its nested message there.
    let sei = prefix_sei(&[&[133, 9, 0x30, 19, 6, 1, 32, 0, 0, 255, 88]]);
    let raw = [&BOTH[..210], &sei, &BOTH[210..], &[0, 0, 0, 1, 0, 0xb1]].concat();
    let origin = VvcSeiSource {
        unit: SubUnitId(7),
        rbsp_byte: 5,
    };
    for point in ["0:0", "1:0"] {
        let s = selected(point)
            .open_source(
                ByteSource::from_bytes("grain.vvc", raw.clone().into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let index = assemblies(&s).unwrap();
        assert_eq!(index.frames().len(), 3);
        for i in 0..3 {
            let FrameSyntax::Vvc { metadata, .. } = &index.frames()[i].syntax else {
                panic!("expected VVC")
            };
            let facts = metadata.as_deref();
            assert_eq!(
                facts.and_then(|m| m.local.film_grain),
                (i == 0).then_some(origin)
            );
            if point == "1:0" {
                assert!(facts.and_then(|m| m.film_grain).is_none());
                continue;
            }
            let facts = facts.unwrap();
            let grain = facts.film_grain.unwrap();
            assert_eq!(grain.source, Some(origin));
            assert_eq!(
                grain.state,
                VvcFilmGrainState::Signalled { persistent: true }
            );
        }
    }
}

#[test]
fn vvc_film_grain_uses_the_surviving_repetition_even_if_its_value_is_identical() {
    use analyzer_inputs::ingest::elementary::{VvcFilmGrainState, VvcSeiSource};
    let keep = [19, 6, 1, 32, 0, 0, 255, 88];
    let nested = prefix_sei(&[&[133, 9, 0x30], &keep]);
    let mut direct = prefix_sei(&[&keep]);
    direct[4] = 3;
    let raw = [
        &BOTH[..210],
        &nested,
        &BOTH[210..569],
        &direct,
        &BOTH[569..],
        &[0, 0, 0, 1, 0, 0xb1],
    ]
    .concat();
    let first = VvcSeiSource {
        unit: SubUnitId(7),
        rbsp_byte: 5,
    };
    for (point, active) in [
        ("0:0", first),
        (
            "1:0",
            VvcSeiSource {
                unit: SubUnitId(14),
                rbsp_byte: 2,
            },
        ),
    ] {
        let s = selected(point)
            .open_source(
                ByteSource::from_bytes("grain.vvc", raw.clone().into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        assert_eq!(assemblies(&s).unwrap().frames().len(), 3);
        for i in 0..3 {
            let m = metadata(&s, i);
            assert_eq!(m.local.film_grain, (i == 0).then_some(first));
            let event = m.film_grain.unwrap();
            assert_eq!(event.source, Some(active));
            assert_eq!(
                event.state,
                VvcFilmGrainState::Signalled { persistent: true }
            );
        }
    }
}

#[test]
fn vvc_promoted_depth_uses_the_physical_nested_payload_and_original_sdi() {
    // A nested DRI targets both layers. C.6 removes the SDI and moves
    // the DRI to byte 2, but its *physical* payload starts at byte 17.
    let sdi = [208, 10, 9, 0, 8, 0, 0x83, 2, 0, 0x21, 0x40, 0x20];
    let sei = prefix_sei(&[&sdi, &[133, 17, 0x30], DRI]);
    let raw = [&BOTH[..210], &sei, &BOTH[210..]].concat();
    for point in ["0:0", "1:0"] {
        let s = selected(point)
            .open_source(
                ByteSource::from_bytes("depth.vvc", raw.clone().into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let index = assemblies(&s).unwrap();
        assert_eq!(index.frames().len(), 3);
        for i in 0..3 {
            let facts = metadata(&s, i);
            let (origin, _) = facts.scalability.unwrap();
            assert_eq!((origin.unit, origin.rbsp_byte), (SubUnitId(7), 2));
            assert_eq!(facts.auxiliary_id(), Some(2));
            let depth = facts.depth.as_ref().unwrap();
            assert_eq!(
                (depth.source.unit, depth.source.rbsp_byte),
                (SubUnitId(7), 17)
            );
            assert_eq!(depth.value.z_near.value(), Some(1.5));
            assert_eq!(depth.value.d_max.value(), Some(11.0));
            assert_eq!(
                &*depth.value.depth_nonlinear_representation_model,
                &[0, 2, 65535]
            );
            assert!(std::sync::Arc::ptr_eq(
                depth,
                metadata(&s, 0).depth.as_ref().unwrap()
            ));
        }
        if point == "0:0" {
            assert!(matches!(
                index.vvc_projection(SubUnitId(7)),
                VvcProjection::Rewritten(_)
            ));
        }
        let unit = view(&s, EntityAnchor::SubUnit(SubUnitId(7)));
        assert_eq!(unit.raw_bytes.as_ref(), &sei[4..]);
    }
}

#[test]
fn vvc_depth_mantissa_crosses_an_escape_without_moving_the_following_message() {
    use wire_codec::{BitHit, BitPos};
    let crossing = [
        177, 20, 0xf2, 0, 0x10, 2, 3, 0xe0, 0, 0, 0, 0xef, 0xe1, 0xa7, 0x85, 0x5f, 0x81, 0x48, 0,
        2, 0, 1,
    ];
    let prefix = prefix_sei(&[DEPTH_0, &crossing, &[147, 1, 18]]);
    let raw = [&VVC[..187], &prefix, &VVC[187..]].concat();
    let s = Inputs::from_bytes("escape.vvc", raw.into(), Some(Path::new("escape.vvc"))).unwrap();
    let unit = &s.sub_units[5];
    let bare = view(&s, EntityAnchor::SubUnit(unit.id));
    let packet = view(&s, EntityAnchor::Packet(PacketId(5)));
    assert_eq!(unit.byte_range.start, 191);
    assert_eq!(bare.raw_bytes[20], 3);
    let field = bare.tree.find_by_path("z_near.da_mantissa").unwrap();
    assert_eq!(
        (field.span.start, field.span.end, field.span.effective_bits),
        (BitPos::new(17, 3), BitPos::new(22, 3), 32)
    );
    let other = packet.tree.find_by_path("z_near.da_mantissa").unwrap();
    assert_eq!(other.span, field.span.shifted_bytes(4));
    assert_eq!(
        bare.tree.node_at_bit(BitPos::new(21, 0)),
        BitHit::Node(field.id)
    );
    assert_eq!(metadata(&s, 0).depth.as_ref().unwrap().source.rbsp_byte, 10);
    let alt = bare
        .tree
        .find_by_path("preferred_transfer_characteristics")
        .unwrap();
    assert_eq!(alt.value, SyntaxValue::UInt(18));
    assert_eq!(alt.span.start, BitPos::new(35, 0));
}

#[test]
fn vvc_sdi_distinguishes_auxiliary_roles_in_a_group_and_resets_at_the_next_cvss() {
    use analyzer_inputs::presentation::AuxiliaryPlane;
    for (code, role) in [
        (1u8, AuxiliaryPlane::Alpha),
        (2, AuxiliaryPlane::Depth),
        (3, AuxiliaryPlane::ObjectMask),
        (4, AuxiliaryPlane::Reserved(4)),
        (128, AuxiliaryPlane::Unspecified(128)),
        (255, AuxiliaryPlane::Reserved(255)),
    ] {
        let [hi, lo] = (u16::from(code) << 4).to_be_bytes();
        let sei = prefix_sei(&[&[208, 6, 5, 0, 0, 0x10 | hi, lo, 0]]);
        let raw = [&GROUPED[..196], &sei, &GROUPED[196..], GROUPED].concat();
        let s = InputOptions::default()
            .open_source(
                ByteSource::from_bytes("roles.vvc", raw.into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let graph = s.presentation();
        assert_eq!(graph.pictures().len(), 12, "aux_id {code}");
        for (i, picture) in graph.pictures().iter().enumerate() {
            let expected = (i < 6 && i % 2 == 1).then_some(role);
            assert_eq!(
                graph.picture_plane(picture.id),
                expected,
                "aux_id {code} picture {i}"
            );
            if i < 6 {
                assert_eq!(
                    metadata(&s, i).auxiliary_id(),
                    Some(if i % 2 == 0 { 0 } else { code })
                );
            } else {
                let m = metadata(&s, i);
                assert!(m.scalability.is_none());
                assert_eq!(m.auxiliary_id(), None);
                assert_eq!(m.picture_hash_declarations().len(), 1);
            }
        }
        let mut auxiliary = 0;
        for event in graph.displays() {
            let picture = event.target.unwrap();
            assert_eq!(
                graph.auxiliary_plane(event.id),
                graph.picture_plane(picture)
            );
            auxiliary += usize::from(graph.is_auxiliary_display(event.id));
        }
        assert!(auxiliary > 0);
    }
}

#[test]
fn vvc_picture_timing_in_a_promoted_message_retains_the_source_offsets() {
    use wire_codec::BitPos;
    // VTM grouped stream with nested BP and PT targeting OLS 0.
    let bp = [
        0, 0, 0, 1, 0, 0xb9, 133, 7, 0xb8, 0, 4, 0x80, 0, 0, 0xc8, 0x80,
    ];
    let pt = [0, 0, 0, 1, 0, 0xb9, 133, 5, 0xb8, 1, 2, 0, 0x20, 0x80];
    let raw = [&GROUPED[..196], &bp, &pt, &GROUPED[196..642]].concat();
    let s = selected("0:0")
        .open_source(
            ByteSource::from_bytes("ols.vvc", raw.into()),
            formats::VVC_ANNEX_B,
        )
        .unwrap();
    assert!(matches!(
        assemblies(&s).unwrap().vvc_projection(SubUnitId(7)),
        VvcProjection::Rewritten(_)
    ));
    let unit = view(&s, EntityAnchor::SubUnit(SubUnitId(7)));
    assert_eq!(unit.raw_bytes.as_ref(), &pt[4..]);
    let path = "pic_timing.pt_cpb_removal_delay_minus1";
    let delay = unit.tree.find_by_path(path).unwrap();
    assert_eq!(delay.span.start, BitPos::new(7, 0));
    let packet = view(&s, EntityAnchor::Packet(PacketId(7)));
    assert_eq!(
        packet.tree.find_by_path(path).unwrap().span,
        delay.span.shifted_bytes(4)
    );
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

fn with_sei_updates(data: &[u8], updates: &[(usize, &[u8])], eob: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (i, (packet, unit)) in wire_codec::nalu::find_annexb_nalu_ranges(data).enumerate() {
        if let Some((_, message)) = updates.iter().find(|(at, _)| *at == i) {
            let mut sei = prefix_sei(&[message]);
            // Match the layer and TemporalId of the following slice.
            sei[4] = data[unit.start];
            sei[5] = (sei[5] & !7) | (data[unit.start + 1] & 7);
            bytes.extend(sei);
        }
        bytes.extend_from_slice(&data[packet]);
    }
    if eob {
        let end =
            VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::EobNut), Bytes::new()).unwrap();
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend(end.encode_to_vec().unwrap());
    }
    bytes
}

#[test]
fn released_annotations_follow_the_producer_even_when_its_au_precedes_the_update() {
    use analyzer_inputs::ingest::elementary::VvcRegionsState;
    // A label and a box have distinct update ordinals in the first SEI.
    // A later label replacement preserves the original assignment and box.
    let first = &[
        202, 30, 31, 226, 16, 97, 0, 0, 128, 0, 0, 32, 98, 0, 34, 92, 0, 8, 0, 6, 0, 10, 0, 13,
        192, 0, 0, 128, 32, 16, 2, 72,
    ];
    let fresh = &[202, 7, 31, 228, 64, 99, 0, 72, 64];
    for eob in [false, true] {
        let bytes = with_sei_updates(TEMPORAL, &[(5, first), (6, fresh)], eob);
        let s = Inputs::from_bytes("regions.vvc", bytes.into(), Some(Path::new("regions.vvc")))
            .unwrap();
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 12);
        let origin = metadata(&s, 3).local.regions.unwrap();
        assert_eq!((origin.unit, origin.rbsp_byte), (SubUnitId(5), 2));
        let delayed = metadata(&s, 2);
        assert!(delayed.local.regions.is_none());
        let event = delayed.annotated_regions.as_deref().unwrap();
        assert_eq!(event.id.frame, frames[2].record);
        assert_eq!(event.source.id.local.regions, Some(origin));
        let VvcRegionsState::Applied(old) = &event.state else {
            panic!("lost first region table")
        };
        let next = metadata(&s, 4);
        let VvcRegionsState::Applied(new) = &next.annotated_regions.as_ref().unwrap().state else {
            panic!("lost replacement")
        };
        assert_eq!(old.labels[&3].update, 2);
        assert_eq!(new.labels[&3].message.id.local.regions, next.local.regions);
        let object = new.object(1).unwrap();
        let (label, at) = object.label.unwrap();
        assert_eq!(
            (label, at.message.id.local.regions, at.update),
            (3, Some(origin), 2)
        );
        let (rect, at) = object.bounding_box.unwrap();
        assert_eq!(
            (
                rect.ar_object_confidence,
                at.message.id.local.regions,
                at.update
            ),
            (Some(49152), Some(origin), 0)
        );
        assert_eq!(frames.iter().filter(|f|matches!(&f.syntax,FrameSyntax::Vvc{metadata:Some(m),..} if m.annotated_regions.is_some())).count(),if eob {12}else{7});
    }
}

#[test]
fn delayed_mask_persistence_and_errors_keep_the_original_layer_and_sei() {
    use analyzer_inputs::ingest::elementary::VvcMaskState;
    const MIXED: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-mixed.vvc");
    let sdi = &[208, 6, 5, 4, 0, 0, 0x30, 0];
    let keep = &[217, 4, 0x76, 0x14, 0x80, 0x28];
    let new = &[217, 4, 0x36, 0x14, 0x80, 0x28];
    let open = |updates: &[(usize, &[u8])], eob| {
        selected("1:4")
            .open_source(
                ByteSource::from_bytes("mask.vvc", with_sei_updates(MIXED, updates, eob).into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap()
    };
    for eob in [false, true] {
        let s = open(&[(6, sdi), (21, keep), (26, new)], eob);
        let frames = assemblies(&s).unwrap().frames();
        assert_eq!(frames.len(), 10);
        for i in 0..10 {
            let FrameSyntax::Vvc {
                metadata: Some(m), ..
            } = &frames[i].syntax
            else {
                panic!("missing SDI")
            };
            assert_eq!(m.local.mask.is_some(), matches!(i, 5 | 7));
            if !eob || !matches!(i, 3 | 5 | 7 | 9) {
                assert!(m.object_masks.is_none());
                continue;
            }
            let event = m.object_masks.as_ref().unwrap();
            assert_eq!(event.id.frame, frames[i].record);
            let origin = event.source.id.local.mask.unwrap();
            assert_eq!(
                (origin.unit, origin.rbsp_byte),
                (SubUnitId(if i == 7 { 28 } else { 22 }), 2)
            );
            let VvcMaskState::Applied(planes) = &event.state else {
                panic!("expected applied mask")
            };
            assert_eq!(planes.len(), 1);
            assert_eq!(planes[0].layer_id.get(), 0);
            let objects = planes[0].objects.as_deref().unwrap();
            assert_eq!(objects.len(), 1);
            assert_eq!(
                (objects[0].mask_id, objects[0].origin),
                (0, Some(event.source))
            );
        }
    }
    let bad = open(&[(6, sdi), (16, new), (26, &[217, 2, 0x36, 8])], true);
    let issue = bad
        .diagnostics
        .iter()
        .find(|d| d.code == "VVC_ASSEMBLY_INVALID")
        .expect("invalid inheritance at EOB");
    assert_eq!(
        (issue.frame_id, issue.packet_id),
        (Some(FrameId(28)), Some(PacketId(28)))
    );
    assert!(bad.sub_units[28].label.contains("assembly:"));
}

#[test]
fn inherited_annotation_outside_a_smaller_picture_marks_the_original_box() {
    const RPR: &[u8] = include_bytes!("../../../../codec/vvc/tests/vtm-rpr-p.vvc");
    // At x=48 even a zero-width box is outside a 96-wide 4:2:0 picture.
    let large = &[202, 13, 27, 233, 32, 0, 0, 3, 0, 0, 0, 0, 30, 0, 4];
    let bytes = with_sei_updates(RPR, &[(3, large), (6, &[202, 2, 27, 248])], true);
    for options in [InputOptions::default(), selected("0:0")] {
        let s = options
            .open_source(
                ByteSource::from_bytes("bounds.vvc", bytes.clone().into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let issue = s
            .diagnostics
            .iter()
            .find(|d| d.code == "VVC_ASSEMBLY_INVALID")
            .expect("inherited area");
        assert_eq!(
            (issue.frame_id, issue.packet_id),
            (Some(FrameId(3)), Some(PacketId(3)))
        );
        assert!(s.sub_units[3].label.contains("assembly:"));
        assert!(!s.sub_units[7].label.contains("assembly:"));
    }
}

#[test]
fn vvc_omi_sample_width_failure_points_back_to_the_unselected_physical_declaration() {
    let offsets: Vec<_> = wire_codec::nalu::find_annexb_nalu_ranges(BOTH)
        .map(|(range, _)| range.start)
        .collect();
    // Unselected layer 0 is primary. Its auxiliary layer 3 uses a 10-bit SPS.
    // An empty mask list cannot violate the per-value limit, but its 11-bit
    // declaration still needs at least one 11-bit auxiliary SPS in this CVS.
    let sdi = [208, 6, 5, 0, 0, 0x30, 0x30, 0];
    let omi = [217, 2, 0x32, 7];
    for tail in [&[][..], &BOTH[offsets[15]..], &BOTH[..offsets[15]]] {
        let input = [
            &BOTH[..offsets[15]],
            &BOTH[..offsets[7]],
            &prefix_sei(&[&sdi, &omi]),
            &BOTH[offsets[7]..offsets[15]],
            tail,
        ]
        .concat();
        let session = selected("1:0")
            .open_source(
                ByteSource::from_bytes("mask.vvc", Bytes::from(input)),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let issues: Vec<_> = session
            .diagnostics
            .iter()
            .filter(|e| e.code == "VVC_ASSEMBLY_INVALID")
            .collect();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].frame_id, Some(FrameId(22)));
        assert_eq!(issues[0].packet_id, Some(PacketId(22)));
        assert!(session.sub_units[22].label.contains("assembly:"));
    }
}

#[test]
fn a_manifest_missing_from_the_first_selected_au_points_to_the_late_declaration() {
    // A valid physical manifest first on layer 1, then repeated on layer 0. Extraction
    // removes the first one, so only the selected stream violates D.8.2.
    let manifest = |layer| [0, 0, 0, 1, layer, 0xb9, 200, 5, 0, 1, 0, 4, 1, 0x80];
    let offsets: Vec<_> = wire_codec::nalu::find_annexb_nalu_ranges(GROUPED)
        .map(|(range, _)| range.start)
        .collect();
    for end in [offsets[18], GROUPED.len()] {
        let mut input = GROUPED[..end].to_vec();
        input.splice(offsets[14]..offsets[14], manifest(0));
        input.splice(offsets[11]..offsets[11], manifest(1));
        let session = selected("0:0")
            .open_source(
                ByteSource::from_bytes("manifest.vvc", Bytes::from(input)),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let issue = session
            .diagnostics
            .iter()
            .find(|e| e.code == "VVC_ASSEMBLY_INVALID")
            .expect("late manifest in the selected layer");
        assert_eq!(issue.frame_id, Some(FrameId(15)), "{issue:?}");
        assert_eq!(issue.packet_id, Some(PacketId(15)));
        assert!(session.sub_units[15].label.contains("assembly:"));
        assert!(!session.sub_units[19].label.contains("assembly:"));
    }
}

#[test]
fn late_ilrp_failure_points_to_the_enhancement_vcl_across_both_flush_paths() {
    let end = wire_codec::nalu::find_annexb_nalu_ranges(ILRP)
        .nth(13)
        .unwrap()
        .0
        .start;
    for length in [end, ILRP.len()] {
        let mut bytes = ILRP[..length].to_vec();
        assert_eq!(bytes[457], 0x6b);
        bytes[457] = 0x53; // L0 selects a nonexistent direct reference layer.
        let s = Inputs::from_bytes("ilrp.vvc", bytes.into(), Some(Path::new("ilrp.vvc"))).unwrap();
        let issue = s
            .diagnostics
            .iter()
            .find(|d| d.frame_id == Some(FrameId(11)))
            .unwrap();
        assert_eq!(issue.code, "VVC_ASSEMBLY_INVALID");
        assert_eq!(issue.severity, DiagnosticSeverity::Error);
        assert_eq!(issue.packet_id, Some(PacketId(11)));
        assert!(issue.detail.contains("451..504"));
        assert!(s.sub_units[11].label.contains("assembly:"));
        assert!(!s.sub_units[6].label.contains("assembly:"));
        assert!(!s.sub_units[12].label.contains("assembly:"));
        assert!(assemblies(&s).is_none_or(|index| index.frames().is_empty()));
    }
}

#[test]
fn an_implicit_first_vps_does_not_hide_later_cvs_layer_changes() {
    let bytes = [VVC, BOTH, ILRP].concat();
    let s = Inputs::from_bytes("change.vvc", bytes.into(), Some(Path::new("change.vvc"))).unwrap();
    assert_eq!(s.sub_units.len(), 61);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(caps.preview_compatible && caps.reason.is_none());
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 12);
    for (i, frame) in index.frames().iter().enumerate() {
        let FrameSyntax::Vvc {
            layer,
            operating_point,
            ..
        } = frame.syntax
        else {
            panic!()
        };
        assert_eq!(
            frame.record,
            FrameId([5, 8, 11, 20, 29, 34, 44, 49, 52, 54, 57, 59][i])
        );
        assert_eq!(operating_point.ols_index(), u16::from(i >= 6));
        assert_eq!(layer.spatial, u8::from(i >= 6 && i % 2 == 1));
        assert_eq!(frame.reconstruction_supported, i < 6 || i % 2 == 1);
    }
    // The middle CVS last supplied ALF APS 7 in layer 0 (NAL 19).
    // Its slot survives the OLS switch. The later LMCS announcements
    // replace only LMCS slots, even when their numeric IDs coincide.
    assert_eq!(
        origins(index.vvc_active_parameters(&index.frames()[7])),
        [19, 40, 43, 46, 47, 48]
    );
    assert_eq!(index.vvc_projection(SubUnitId(26)), VvcProjection::Excluded);
}

#[test]
fn vtm_grouped_ols_binds_each_picture_to_its_own_vcl_and_active_sets() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    for data in [GROUPED, ILRP] {
        let s = InputOptions::default()
            .open_source(source(data), formats::VVC_ANNEX_B)
            .unwrap();
        let index = assemblies(&s).unwrap();
        assert_eq!(s.sub_units.len(), 23);
        assert_eq!(index.frames().len(), 6);
        assert_eq!(index.requested_vvc_operating_point(), None);
        let caps = s.track_capabilities(TrackId(0)).unwrap();
        assert!(caps.indexed && caps.syntax_inspectable && caps.preview_compatible);
        assert!(caps.reason.is_none());
        for (i, picture) in index.frames().iter().enumerate() {
            let layer = i % 2;
            let record = [6, 11, 14, 16, 19, 21][i];
            let group = [0..13, 13..18, 18..23][i / 2].clone();
            assert_eq!(picture.record, FrameId(record));
            assert_eq!(picture.group, group);
            assert_eq!(picture.coded, record as usize..record as usize + 1);
            assert_eq!(
                picture.reconstruction_supported,
                data == GROUPED || layer == 1
            );
            assert_eq!(index.for_unit(SubUnitId(record)).count(), 2);
            let FrameSyntax::Vvc {
                operating_point,
                layer: actual,
                poc,
                ..
            } = picture.syntax
            else {
                panic!()
            };
            assert_eq!(operating_point, VvcOperatingPoint::try_new(1, 0).unwrap());
            assert_eq!(actual.spatial as usize, layer);
            assert_eq!(poc, Some((i / 2) as i32));
            let sources = origins(index.vvc_active_parameters(picture));
            assert_eq!(
                sources,
                if layer == 0 {
                    vec![2, 3, 4, 5]
                } else {
                    vec![2, 5, 8, 9, 10]
                }
            );
            let inspected = view(&s, EntityAnchor::SubUnit(SubUnitId(record)));
            assert_eq!(
                inspected
                    .tree
                    .find_by_path("ph_pic_parameter_set_id")
                    .unwrap()
                    .value,
                SyntaxValue::UInt(layer as u64)
            );
            assert_eq!(
                inspected
                    .tree
                    .find_by_path("ph_pic_order_cnt_lsb")
                    .unwrap()
                    .value,
                SyntaxValue::UInt((i / 2) as u64)
            );
        }
        let range = ExportRange {
            start_frame: 0,
            end_frame: 22,
            snap_to_gop_idr: false,
        };
        assert_eq!(export_sample_bytes(&s, range).unwrap().as_ref(), data);
    }
}

#[test]
fn vtm_ilrp_wire_keeps_physical_layer_and_raw_ebsp_location() {
    use wire_codec::{BitHit, BitPos};
    let s = selected("1:0")
        .open_source(source(ILRP), formats::VVC_ANNEX_B)
        .unwrap();
    let enhanced = view(&s, EntityAnchor::SubUnit(SubUnitId(11)));
    assert_eq!(enhanced.raw_bytes.as_ref(), &ILRP[451..504]);
    let index = enhanced
        .tree
        .find_by_path("ref_pic_lists[0].ref_pic_list_struct.reference[0].ilrp_idx")
        .unwrap();
    assert_eq!(index.value, SyntaxValue::UInt(0));
    assert_eq!(index.span.start, BitPos::new(6, 2));
    assert_eq!(
        enhanced.tree.node_at_bit(index.span.start),
        BitHit::Node(index.id)
    );
    let base = view(&s, EntityAnchor::SubUnit(SubUnitId(6)));
    assert!(base.tree.find_by_path("ilrp_idx").is_none());
    for id in [4, 9] {
        let pps = view(&s, EntityAnchor::SubUnit(SubUnitId(id)));
        assert!(pps.tree.find_by_path("pps_rpl1_idx_present_flag").is_some());
    }
    let single = selected("0:0")
        .open_source(source(ILRP), formats::VVC_ANNEX_B)
        .unwrap();
    assert_eq!(assemblies(&single).unwrap().frames().len(), 3);
    let caps = single.track_capabilities(TrackId(0)).unwrap();
    assert!(caps.preview_compatible && caps.reason.is_none());
    let unselected = view(&single, EntityAnchor::SubUnit(SubUnitId(11)));
    assert_eq!(unselected.raw_bytes, enhanced.raw_bytes);
    assert!(unselected.tree.find_by_path("missing_context").is_some());
    assert!(unselected.tree.find_by_path("ilrp_idx").is_none());
}

#[test]
fn vtm_spatial_ols_preserves_sparse_temporal_layer_selection_and_full_au_ranges() {
    let s = selected("1:4")
        .open_source(source(SPATIAL), formats::VVC_ANNEX_B)
        .unwrap();
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 7);
    let caps = s.track_capabilities(TrackId(0)).unwrap();
    assert!(caps.indexed && caps.syntax_inspectable && !caps.preview_compatible);
    assert!(matches!(
        &caps.reason, Some(TrackCapabilityReason::PreviewLimit(limit))
            if limit.kind().as_str() == "vvc_multilayer_ols"
    ));
    assert!(
        caps.reason
            .as_ref()
            .unwrap()
            .summary()
            .contains("reference picture resampling")
    );
    assert!(index.frames().iter().all(|f| !f.reconstruction_supported));
    assert_eq!(
        (s.tracks[0].width, s.tracks[0].height),
        (Some(96), Some(96))
    );
    for (i, picture) in index.frames().iter().enumerate() {
        let FrameSyntax::Vvc { layer, poc, .. } = picture.syntax else {
            panic!()
        };
        assert_eq!(picture.record, FrameId([6, 12, 15, 17, 22, 27, 32][i]));
        assert_eq!(layer.temporal, [0, 0, 2, 2, 3, 4, 4][i]);
        assert_eq!(layer.spatial, [0, 1, 0, 1, 1, 1, 1][i]);
        assert_eq!(poc, Some([0, 0, 4, 4, 2, 1, 3][i]));
    }
    assert_eq!(index.frames()[4].group, 19..24);
    assert_eq!(index.vvc_projection(SubUnitId(19)), VvcProjection::Original);
    assert_eq!(index.vvc_projection(SubUnitId(20)), VvcProjection::Excluded);
    assert_eq!(index.vvc_projection(SubUnitId(21)), VvcProjection::Excluded);
    assert_eq!(index.vvc_projection(SubUnitId(22)), VvcProjection::Original);
    for (point, n) in [("1:0", 2), ("1:2", 4), ("1:3", 5), ("0:4", 5)] {
        let s = selected(point)
            .open_source(source(SPATIAL), formats::VVC_ANNEX_B)
            .unwrap();
        assert_eq!(assemblies(&s).unwrap().frames().len(), n);
    }
    assert!(
        selected("1:1")
            .open_source(source(SPATIAL), formats::VVC_ANNEX_B)
            .is_err()
    );
}

#[test]
fn vvc_text_history_resolves_the_selected_source_after_promotion_and_repetition() {
    use analyzer_inputs::ingest::elementary::{VvcSeiSource, VvcTextPurpose, VvcTextRelease};
    let text = b"\xdb\x0c\x03\x01\x6d\0en\0Blue\0";
    let image = b"\xe3\x1e\x65\x80urn:example:blue%20sky#view\0";
    let request = [225, 7, 0x5a, 0x80, 2, 0x9a, 0x68, 0, 0x46];
    // sn_all_layers_flag = 1 and sn_num_seis_minus1 = 2.
    let nested = prefix_sei(&[&[133, 56, 0x2c], text, image, &request]);
    let mut direct = prefix_sei(&[text, image, &request]);
    direct[4] = 3;
    let raw = [
        &BOTH[..210],
        &nested,
        &BOTH[210..569],
        &direct,
        &BOTH[569..],
        &[0, 0, 0, 1, 0, 0xb1],
    ]
    .concat();
    // Both layers see the nested source physically. Only layer 0 keeps
    // that declaration after C.6. Layer 3 must use its own direct copy.
    for (point, unit, origin) in [("0:0", 7, 5_u32), ("1:0", 14, 2)] {
        let s = selected(point)
            .open_source(
                ByteSource::from_bytes("text.vvc", raw.clone().into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let index = assemblies(&s).unwrap();
        assert_eq!(index.frames().len(), 3);
        let source = |delta| {
            Some(VvcSeiSource {
                unit: SubUnitId(unit),
                rbsp_byte: origin + delta,
            })
        };
        let first = metadata(&s, 0);
        assert_eq!(
            first.text_description_updates()[0].source,
            Some(VvcSeiSource {
                unit: SubUnitId(7),
                rbsp_byte: 5
            })
        );
        let selected = first.selected_text_updates();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source, source(0));
        assert_eq!(selected[0].declaration.rbsp_offset, 2);
        for i in 0..3 {
            let m = metadata(&s, i);
            let Some(VvcTextRelease::Available(text)) = m.text_descriptions() else {
                panic!("missing view for {point} picture {i}");
            };
            let e = text.get(VvcTextPurpose::Comment, 91).unwrap();
            assert_eq!(index.vvc_message_source(e.source), source(0));
            assert_eq!(m.image_format.unwrap().source, source(14));
            assert_eq!(m.ai_usage.unwrap().source, source(46));
        }
    }
}

#[test]
fn packed_region_targets_and_carriers_have_separate_layer_scopes() {
    use analyzer_inputs::ingest::elementary::{VvcDisplayState, VvcSeiSource};
    // The first message on layer 0 associates both layers. Only layer 0
    // cancels it. The final message on layer 1 associates just itself.
    let first = prefix_sei(&[&[226, 3, 84, 0, 117]]);
    let cancel = prefix_sei(&[&[226, 1, 0xc0]]);
    let mut last = prefix_sei(&[&[226, 3, 112, 1, 88]]);
    last[4] = 1;
    let raw = [
        &GROUPED[..196],
        &first,
        &GROUPED[196..649],
        &cancel,
        &GROUPED[649..946],
        &last,
        &GROUPED[946..],
        &[0, 0, 0, 1, 0, 0xb1],
    ]
    .concat();
    let s = InputOptions::default()
        .open_source(
            ByteSource::from_bytes("packed.vvc", raw.into()),
            formats::VVC_ANNEX_B,
        )
        .unwrap();
    assert_eq!(
        assemblies(&s).unwrap().frames().len(),
        6,
        "{:?}",
        s.diagnostics
    );
    for (i, unit) in [(0, 6), (2, 15), (5, 23)] {
        let m = metadata(&s, i);
        let source = Some(VvcSeiSource {
            unit: SubUnitId(unit),
            rbsp_byte: 2,
        });
        assert_eq!(m.local.packed_regions, source);
        let view = m.packed_regions.unwrap();
        assert_eq!(view.source, source);
        if i == 2 {
            assert_eq!(view.state, VvcDisplayState::Cancelled);
        } else {
            let VvcDisplayState::Signalled(v) = view.state else {
                panic!("expected regions")
            };
            let mask = if i == 0 { 3 } else { 2 };
            assert_eq!(v.carrier.get(), (i % 2) as u8);
            assert_eq!((v.associated_layers, v.present_layers), (mask, mask));
            assert_eq!(v.region_count, mask.count_ones() as u16);
        }
    }
    for i in [1, 3, 4] {
        let m = metadata(&s, i);
        assert!(m.local.packed_regions.is_none());
        assert!(m.packed_regions.is_none());
        assert_eq!(m.picture_hash_declarations().len(), 1);
    }
}

#[test]
fn packed_regions_list_failures_identify_the_nested_carrier_even_without_its_target() {
    let first = prefix_sei(&[&[226, 3, 84, 0, 117]]);
    // Layer 1 carries this list, but only layer 0 is a nesting target.
    let nested = prefix_sei(&[&[133, 6, 0x18, 226, 3, 112, 1, 88]]);
    for (end, record) in [(946, 22), (845, 20)] {
        let raw = [
            &GROUPED[..196],
            &first,
            &GROUPED[196..end],
            &nested,
            &GROUPED[946..],
            &[0, 0, 0, 1, 0, 0xb1],
        ]
        .concat();
        let s = InputOptions::default()
            .open_source(
                ByteSource::from_bytes("carrier.vvc", raw.into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let carrier = metadata(&s, if end == 946 { 5 } else { 4 });
        assert!(carrier.local.packed_regions.is_none());
        let origin = carrier.local.packed_regions_carrier.unwrap();
        assert_eq!((origin.unit, origin.rbsp_byte), (SubUnitId(record), 5));
        let issue = s
            .diagnostics
            .iter()
            .find(|d| d.code == "VVC_ASSEMBLY_INVALID")
            .expect("intersecting persistent layer lists");
        assert_eq!(
            (issue.frame_id, issue.packet_id),
            (Some(FrameId(record)), Some(PacketId(record)))
        );
    }
}

#[test]
fn a_persistent_packed_region_that_outgrows_its_picture_points_to_the_old_message() {
    let rpr = include_bytes!("../../../../codec/vvc/tests/vtm-rpr-p.vvc");
    // The 128x32 source rectangle fits the initial 192-wide picture, but
    // not the next 96-wide picture. A cancellation on that picture is valid.
    let rect = prefix_sei(&[&[226, 12, 96, 58, 0, 254, 0, 63, 0, 0, 127, 31, 0, 0]]);
    let cancel = prefix_sei(&[&[226, 1, 0xc0]]);
    for replacement in [&[][..], &cancel] {
        let raw = [
            &rpr[..154],
            &rect,
            &rpr[154..2832],
            replacement,
            &rpr[2832..],
            &[0, 0, 0, 1, 0, 0xb1],
        ]
        .concat();
        let s = InputOptions::default()
            .open_source(
                ByteSource::from_bytes("packed-rpr.vvc", raw.into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let err = s
            .diagnostics
            .iter()
            .find(|d| d.code == "VVC_ASSEMBLY_INVALID");
        if replacement.is_empty() {
            let issue = err.expect("region no longer fits the cropped picture");
            assert_eq!(
                (issue.frame_id, issue.packet_id),
                (Some(FrameId(3)), Some(PacketId(3)))
            );
        } else {
            assert!(err.is_none(), "{:?}", s.diagnostics);
            assert!(matches!(
                metadata(&s, 1).packed_regions.unwrap().state,
                analyzer_inputs::ingest::elementary::VvcDisplayState::Cancelled
            ));
        }
    }
}

#[test]
fn processing_orders_retain_original_coordinates_when_promoted_or_excluded() {
    use analyzer_inputs::ingest::elementary::{VvcProcessingUpdateKind, VvcSeiSource};
    // H.274 V4 processing order 7, nested for OLS 0 only.
    let sei = prefix_sei(&[&[133, 13, 0x30, 213, 10, 7, 128, 3, 1, 38, 0, 129, 32, 1, 64]]);
    let raw = [&BOTH[..210], &sei, &BOTH[210..]].concat();
    let origin = VvcSeiSource {
        unit: SubUnitId(7),
        rbsp_byte: 5,
    };
    for point in ["0:0", "1:0"] {
        let s = selected(point)
            .open_source(
                ByteSource::from_bytes("processing.vvc", raw.clone().into()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        assert_eq!(assemblies(&s).unwrap().frames().len(), 3);
        let facts = metadata(&s, 0);
        let [update] = facts.processing_updates() else {
            panic!("expected original order")
        };
        assert_eq!(update.source, Some(origin));
        assert_eq!(
            (update.declaration.nal, update.declaration.rbsp_offset),
            (7, 5)
        );
        assert_eq!(
            update.declaration.kind,
            VvcProcessingUpdateKind::Order {
                po_id: 7,
                ignored: false
            }
        );
        if point == "0:0" {
            let [chosen] = facts.selected_processing_updates() else {
                panic!("expected promoted order")
            };
            assert_eq!(chosen.source, Some(origin));
            assert_eq!(chosen.declaration.rbsp_offset, 2);
            assert_eq!(chosen.declaration.kind, update.declaration.kind);
        } else {
            assert!(facts.selected_processing_updates().is_empty());
        }
    }
}

#[path = "../../../../codec/vvc/tests/support/neural.rs"]
mod neural_fixture;

#[test]
fn vvc_promoted_neural_activation_and_its_base_keep_distinct_physical_offsets() {
    use analyzer_inputs::ingest::elementary::{
        VvcNeuralFilterState, VvcNeuralRelease, VvcSeiSource,
    };
    use neural_fixture::{ACTIVE, BASE};
    // C.6 promotes two independent scalable nesting messages into one new NAL.
    let sei = prefix_sei(&[
        &[133, (BASE.len() + 1) as u8, 0x30],
        BASE,
        &[133, (ACTIVE.len() + 1) as u8, 0x30],
        ACTIVE,
    ]);
    let wire = Bytes::from([&BOTH[..210], &sei, &BOTH[210..], &[0, 0, 0, 1, 0, 0xb1]].concat());
    let original = |rbsp_byte| {
        Some(VvcSeiSource {
            unit: SubUnitId(7),
            rbsp_byte,
        })
    };
    for point in ["0:0", "1:0"] {
        let s = selected(point)
            .open_source(
                ByteSource::from_bytes("neural.vvc", wire.clone()),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let index = assemblies(&s).unwrap();
        assert_eq!(index.frames().len(), 3);
        let first = metadata(&s, 0);
        let [characteristics, activation] = first.neural_updates() else {
            panic!()
        };
        assert_eq!(characteristics.source, original(5));
        assert_eq!(activation.source, original(67));
        if point == "1:0" {
            assert!(first.selected_neural_updates().is_empty());
            assert!(first.neural_filters().is_none());
            continue;
        }
        let [base, active] = first.selected_neural_updates() else {
            panic!()
        };
        assert_eq!(
            (base.declaration.rbsp_offset, active.declaration.rbsp_offset),
            (2, 61)
        );
        assert_eq!((base.source, active.source), (original(5), original(67)));
        for i in 0..3 {
            let m = metadata(&s, i);
            if i > 0 {
                assert!(m.neural_updates().is_empty());
                assert!(m.selected_neural_updates().is_empty());
            }
            let Some(VvcNeuralRelease::Available(view)) = m.neural_filters() else {
                panic!()
            };
            assert_eq!(view.len(), 1);
            let event = view.get(7).unwrap();
            let VvcNeuralFilterState::Activated {
                persistent: true,
                base,
                update: None,
            } = event.state
            else {
                panic!()
            };
            assert_eq!(index.vvc_message_source(event.source), original(67));
            assert_eq!(index.vvc_message_source(base), original(5));
        }
    }
}

#[test]
fn vvc_predictive_face_fields_reuse_the_assembled_context_at_each_wire_anchor() {
    use analyzer_inputs::ingest::elementary::{VvcFaceRelease, VvcSeiSource};
    use wire_codec::{BitHit, BitPos};
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    let data = [
        &stream[..457],
        b"\0\0\0\x01\0\xc1\xdf\x04\x11\xe5\xb0\xaa\x80",
        &stream[457..549],
        b"\0\0\0\x01\0\xc5\xdf\x03\x11\x19\x74\x80",
        &stream[549..627],
        b"\0\0\0\x01\0\xc6\xdf\x04\x11\xe5\xb0\xaa\x80",
        &stream[627..],
        b"\0\0\0\x01\0\xb1",
    ]
    .concat();
    for options in [InputOptions::default(), selected("0:5")] {
        let s = options
            .open_source(
                ByteSource::from_bytes("face.vvc", Bytes::copy_from_slice(&data)),
                formats::VVC_ANNEX_B,
            )
            .unwrap();
        let m = metadata(&s, 1);
        let [u] = m.face_video_updates() else {
            panic!()
        };
        assert_eq!(u.declaration.base.unwrap().aus_ago, 1);
        assert_eq!(m.selected_face_video_updates(), m.face_video_updates());
        let Some(VvcFaceRelease::Available(active)) = m.face_video() else {
            panic!()
        };
        assert_eq!(active.len(), 1);
        let at = |id| {
            Some(VvcSeiSource {
                unit: SubUnitId(id),
                rbsp_byte: 2,
            })
        };
        assert_eq!(active[0].source, at(10));
        assert_eq!(active[0].base, at(13));
        assert_eq!(active[0].translator, at(13));
        let suffix = view(&s, EntityAnchor::SubUnit(SubUnitId(10)));
        let packet = view(&s, EntityAnchor::Packet(PacketId(10)));
        let name = "keypoints.point[0].gfv_coordinate_dx_abs";
        let field = suffix.tree.find_by_path(name).unwrap();
        assert_eq!(field.value, SyntaxValue::UInt(4));
        assert_eq!(field.span.start, BitPos::new(5, 5));
        assert_eq!(field.span.effective_bits, 5);
        assert_eq!(
            suffix.tree.node_at_bit(BitPos::new(6, 1)),
            BitHit::Node(field.id)
        );
        assert_eq!(
            packet.tree.find_by_path(name).unwrap().span,
            field.span.shifted_bytes(4)
        );
    }
}
