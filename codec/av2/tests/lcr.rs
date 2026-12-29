//! AV2 §§5.8, 6.8 and 7.3.8. Test vectors are independent of the Rust reader.
use bytes::Bytes;
use codec_av2::{
    assembly::{Av2AssemblyError as Problem, Av2LocatedObu, Av2TemporalAssembler},
    content::{Av2Color, Av2ColorDescriptionIdc},
    errors::Av2CodecError,
    lcr::{
        Av2LayerConfigurationRecord as Record, Av2LayerContext, Av2LayerRoleConflict,
        Av2LcrAuxiliaryType as Auxiliary, Av2LcrConfiguration, Av2LcrInterop, Av2LcrLayerType,
        Av2LcrPurpose, Av2LcrRenderingMethod as Rendering, Av2LcrViewType,
    },
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType as Kind, GLOBAL_XLAYER_ID},
    seq::{Av2BitDepth, Av2ChromaFormat, Av2CroppingWindow, Av2Level, Av2Profile},
};
use wire_codec::{
    BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireDecode, WireEncode, WireInspect,
    WireInspectWith,
};

// AVM 1.0.0 avmenc --enable-lcr=1 --obu, first local record and its
// sequence header from a pair of 128x96 8-bit 4:2:0 pictures.
const AVM_LOCAL: &[u8] = &[5, 0x40, 0x24, 0, 0, 0x40];
const AVM_SEQUENCE: &[u8] = &[
    0x18, 0x04, 0x80, 0x0a, 0x20, 0x19, 0xbf, 0xdf, 0x07, 0x98, 0x00, 0x00, 0x03, 0xbb, 0xb9, 0xa8,
    0x26, 0xaf, 0xc6, 0xef, 0xd4, 0x9b, 0x99, 0x5a, 0x10,
];
const AVM_KEY: &[u8] = &[
    0xa9, 0x02, 0x10, 0xf0, 0x07, 0x23, 0x00, 0x00, 0xfa, 0xfe, 0x4b, 0xc0, 0x1d, 0xd1, 0xdf, 0xbc,
    0x54, 0x6a, 0xd8, 0xca, 0x53, 0x0c, 0x2e, 0x49, 0xf4, 0x32, 0xdc, 0x66, 0xa6, 0x09, 0x58, 0x02,
    0x6b, 0xc6, 0x11, 0xa7, 0x87, 0x7d, 0xc7, 0x4f, 0xd4, 0x11, 0x17, 0x46, 0xb6, 0xcc, 0xc2, 0x2d,
    0x48, 0x21, 0xe8, 0x15, 0x5c, 0x23, 0x05, 0x61, 0xa2, 0x8c, 0x87, 0x68, 0x4a, 0x05, 0x28, 0x8d,
    0x17, 0x8c, 0x85, 0x12, 0xc0, 0xb1, 0xbc, 0xce, 0xe6, 0x59, 0x61, 0xb2, 0x3a, 0xee, 0x6b, 0x2c,
    0x39, 0x33, 0x90, 0xdf, 0xbe, 0x8f, 0x33, 0x2a, 0x23, 0x0e, 0xba, 0x1c, 0x82, 0xda, 0x9a, 0x76,
    0xd4, 0x70, 0xea, 0x67, 0x6b, 0x1c, 0xed, 0x36, 0x29, 0xbc, 0xc2, 0xff, 0xfc, 0xef, 0x6c, 0xa0,
    0xa5, 0x91, 0x15, 0x13, 0xf7, 0x75, 0x9e, 0xc6, 0xd4, 0xcf, 0x5b, 0x12, 0x39, 0xfa, 0x73, 0x8f,
    0x04, 0x90, 0x85, 0xd2, 0x48, 0x11, 0xd6, 0xeb, 0x91, 0x11, 0x57, 0x7f, 0x9b, 0xd3, 0x42, 0x3e,
    0x4c, 0x9f, 0xa8, 0x11, 0xac, 0xac, 0x79, 0x5d, 0xdd, 0x2d, 0xf6, 0x7a, 0x29, 0x72, 0x2d, 0xdd,
    0x98, 0x7c, 0xbe, 0x8d, 0x76, 0x82, 0x21, 0x53, 0xf7, 0xaa, 0x9b, 0x05, 0xab, 0x73, 0x84, 0xb7,
    0x9d, 0x41, 0x7a, 0xde, 0x12, 0xfe, 0x85, 0xc8, 0x4c, 0x6b, 0x58, 0xd1, 0x17, 0x45, 0x75, 0x1d,
    0xb3, 0x52, 0x9a, 0x70, 0xb6, 0xe3, 0xf5, 0x09, 0x3a, 0xbd, 0x64, 0xbe, 0x35, 0x08, 0x8d, 0xd8,
    0xdd, 0x88, 0x29, 0x11, 0xe9, 0xd9, 0x2a, 0x02, 0x3a, 0x8c, 0x93, 0x40, 0xc5, 0x27, 0x08, 0x35,
    0xf5, 0x90, 0x09, 0x8a, 0x56, 0xb4, 0xe4, 0xe7, 0xbf, 0xff, 0x2c, 0xaa, 0x66, 0x5d, 0x3f, 0xec,
    0xf6, 0x31, 0x81, 0xe2, 0xee, 0xf6, 0x66, 0xab, 0xa1, 0xa6, 0xbe, 0x56, 0x25, 0x8a, 0xa3, 0xac,
    0xba, 0xbb, 0x0c, 0xca, 0xf8, 0x22, 0x7a, 0x82, 0xd5, 0x26, 0x1a, 0xa0, 0x01, 0x37, 0x6f, 0xda,
    0x6c, 0xfc, 0x89, 0x46, 0x60, 0x64, 0xcf, 0x65, 0x54, 0x21, 0xa7, 0x32, 0x51, 0x09, 0x33, 0x45,
    0x28, 0xca, 0xdd, 0x04, 0xbf, 0x53, 0xe2, 0x61, 0xff, 0xbc, 0x40,
];
const AVM_INTER: &[u8] = &[
    0x6f, 0x1c, 0xf8, 0x09, 0x36, 0x11, 0x80, 0x01, 0x80, 0xc7, 0x2e, 0x55, 0x95, 0xb4, 0x4d, 0xf8,
    0x94, 0x2f, 0x50, 0xb4, 0x17, 0xa2, 0xbf, 0x88, 0x48, 0xe8, 0x82, 0x26, 0x5e, 0x56, 0x51, 0x27,
    0x7f, 0x3f, 0xbd, 0xd4, 0x9b, 0x82, 0x90, 0x2a, 0xf8, 0xe0, 0xab, 0x0f, 0xe3, 0x2d, 0xba, 0xe6,
    0x0d, 0xe6, 0xe4, 0x22, 0x39, 0x29, 0x3d, 0xe3, 0x5e, 0xe8, 0x29, 0xb7, 0xf4, 0xa0, 0xb2, 0x45,
    0xd0, 0xf7, 0xb1, 0x4d, 0x9a, 0x06, 0x7b, 0xf5, 0x66, 0x8d, 0x2e, 0x63, 0x78, 0x77, 0x09, 0xb3,
    0x17, 0x1e, 0xda, 0xef, 0x8e, 0x11, 0xc5, 0xe4, 0x22, 0x0b, 0x93, 0x95, 0x08, 0xc8, 0x7a, 0xf6,
    0x45, 0x94, 0x3e, 0x6f, 0x45, 0xfd, 0x83, 0x8d, 0xcd, 0x6d, 0x76, 0x2b, 0xe2, 0x3c, 0xd7, 0x50,
];

// AVM 1.0.0 av2_write_lcr_global_info with sparse extended layer IDs 0 and 30,
// embedded layer IDs 0 and 7, per-layer atlas assignments and 42/4-byte payloads.
const AVM_GLOBAL: &[u8] = &[
    0x40, 0xc0, 0x1f, 0xb0, 0x00, 0x00, 0x00, 0x7a, 0x17, 0xc0, 0x00, 0xd2, 0x11, 0xa8, 0x09, 0x04,
    0x2a, 0xf0, 0x10, 0x20, 0x61, 0xd5, 0x32, 0x14, 0x38, 0x09, 0x10, 0x09, 0x80, 0x81, 0x10, 0x40,
    0x10, 0x20, 0x00, 0x28, 0xf0, 0x50, 0x20, 0x40, 0x10, 0x10, 0x44, 0x90, 0x20, 0x20, 0x83, 0x10,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x0b, 0x02, 0x03,
    0x40,
];

// AVM 1.0.0 av2_write_lcr_local_info at extended layer 17. Local atlas
// identifier zero is explicitly present. The sYCC preset has a unary prefix.
const AVM_ATLAS: &[u8] = &[
    0x10, 0xc0, 0x11, 0x0f, 0x11, 0xa8, 0x00, 0x39, 0x80, 0x01, 0x10, 0x40, 0x10, 0x20, 0x00, 0x28,
    0x40,
];
const GLOBAL: &[u8] = &[10, 0xc0, 31, 0x20, 0, 0, 0, 0x40, 0, 0, 0x40];
const ROOT: &str = "open_bitstream_unit.layer_config_record_obu";

fn obus(raw: &[&[u8]]) -> Vec<Av2Obu> {
    raw.iter()
        .map(|data| Av2Obu::decode_exact(*data).unwrap())
        .collect()
}

#[test]
fn borrowed_unit_preflight_uses_projected_annex_b_offsets_before_copying() {
    let records = obus(&[GLOBAL, AVM_LOCAL, AVM_SEQUENCE, AVM_KEY]);
    Av2TemporalAssembler::validate_unit_size(&records).unwrap();
    let max = Av2TemporalAssembler::MAX_UNIT_OBUS;
    let key = records.last().unwrap();
    let error = Av2TemporalAssembler::validate_unit_size(
        records
            .iter()
            .take(3)
            .chain(std::iter::repeat_n(key, max - 2)),
    )
    .unwrap_err();
    let offset = GLOBAL.len() + AVM_LOCAL.len() + AVM_SEQUENCE.len() + (max - 3) * AVM_KEY.len();
    assert!(
        matches!(error, Av2CodecError::Assembly { offset: actual, problem: Problem::UnitLimit } if actual == offset)
    );
}

#[test]
fn real_avm_frames_retain_original_local_and_global_declarations() {
    // AVM emits a global reference in AVM_LOCAL without transmitting the
    // corresponding global OBU. Supply GLOBAL before that local reference.
    let mut asm = Av2TemporalAssembler::default();
    asm.install_external_parameters(100, &obus(&[GLOBAL, AVM_LOCAL, AVM_SEQUENCE]))
        .unwrap();
    let key = asm.assemble_external_unit(200, obus(&[AVM_KEY])).unwrap();
    assert_eq!(key.display_size(), Some((128, 96)));
    let frame = &key.frames()[0];
    assert_eq!(frame.config().sequence_offset(), 117);
    let first = frame.layer_selection().unwrap();
    let global = first.global().unwrap();
    let local = first.local().unwrap();
    assert_eq!((global.offset(), local.offset()), (100, 111));
    assert!(global.is_external() && local.is_external());
    assert_eq!(global.obu().encode_to_vec().unwrap(), GLOBAL);
    assert_eq!(local.obu().encode_to_vec().unwrap(), AVM_LOCAL);
    assert!(first.local_atlas().is_none() && first.global_atlas().is_none());
    assert!(first.msdo().is_none());
    assert!(first.retained_heap_bytes() > AVM_LOCAL.len() + GLOBAL.len());
    assert!(key.retained_heap_bytes() >= first.retained_heap_bytes() + key.encoded_len());
    let inter = asm.assemble_external_unit(600, obus(&[AVM_INTER])).unwrap();
    assert!(first.same_parameters(inter.frames()[0].layer_selection().unwrap()));
    let inline = asm
        .assemble_external_unit(800, obus(&[GLOBAL, AVM_LOCAL, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let selected = inline.frames()[0].layer_selection().unwrap();
    assert!(selected.same_parameters(first));
    assert_eq!(selected.global().unwrap().offset(), 800);
    assert_eq!(selected.local().unwrap().offset(), 811);
    assert!(!selected.global().unwrap().is_external());
    assert!(!selected.local().unwrap().is_external());
    // An unchanged retransmission does not retire the external copy.
    let again = asm.assemble_external_unit(1200, obus(&[AVM_KEY])).unwrap();
    assert_eq!(
        again.frames()[0]
            .layer_selection()
            .unwrap()
            .local()
            .unwrap()
            .offset(),
        111
    );
    assert_eq!(selected.local().unwrap().offset(), 811);
    assert!(asm.parameter_offsets().any(|o| o == 100));
    asm.reset();
    assert_eq!(asm.parameter_offsets().count(), 0);
}

// AVM's two-layer TIP sequence binds record 1. X0 has M0 texture
// and M1 depth, both on T0. The local record below references global 1.
const TIP: &[u8] = include_bytes!("data/avm-mlayer-tip.obu");
const GLOBAL_DEPTH: &[u8] = &[
    20, 0xc0, 31, 0x20, 0, 0, 0, 0x48, 2, 0, 9, 0x10, 3, 0x10, 0, 0x18, 0x10, 0x10, 0x10, 0x1c,
    0x40,
];
const LINKED_DEPTH: &[u8] = &[
    13, 0x40, 0x24, 0, 0x10, 3, 0x10, 0, 0x18, 0x10, 0x10, 0x10, 0x1c, 0x40,
];

const LINKED_TEXTURES: &[u8] = &[
    12, 0x40, 0x24, 0, 0x10, 3, 0x10, 0, 0x18, 0x10, 0, 0x1c, 0x40,
];

fn tip_parameters() -> Vec<Av2Obu> {
    // Skip the temporal delimiter and the original local LCR, keep OPS + SH.
    obus(&[&TIP[8..17], &TIP[17..42]])
}

fn tip_frames() -> Vec<Av2Obu> {
    obus(&[&TIP[42..74], &TIP[74..86]])
}

#[test]
fn auxiliary_roles_follow_only_the_activated_descriptions_for_this_frame() {
    let mut asm = Av2TemporalAssembler::default();
    let mut reserved_layer = LINKED_TEXTURES.to_vec();
    reserved_layer[10] = 0x20; // Table 6.8, layer type 2 is ignored.
    let mut reserved_aux = LINKED_DEPTH.to_vec();
    reserved_aux[11] = 0x40; // Table 6.9, auxiliary code 4.
    let mut unspecified = LINKED_DEPTH.to_vec();
    unspecified[10..12].copy_from_slice(&[0x18, 0]); // External interpretation, code 128.
    for (records, expected) in [
        (&[GLOBAL_DEPTH][..], Some(Auxiliary::Depth)),
        (&[GLOBAL_DEPTH, AVM_LOCAL][..], Some(Auxiliary::Depth)),
        (&[GLOBAL_DEPTH, LINKED_DEPTH][..], Some(Auxiliary::Depth)),
        (&[GLOBAL, LINKED_DEPTH][..], Some(Auxiliary::Depth)),
        (&[GLOBAL_DEPTH, &reserved_layer][..], Some(Auxiliary::Depth)),
        (&[GLOBAL, &reserved_aux][..], Some(Auxiliary::from(4))),
        (&[GLOBAL, &unspecified][..], Some(Auxiliary::from(128))),
        // A same-ID global record is dormant when local 1 names no parent.
        (&[GLOBAL_DEPTH, LOCAL][..], None),
    ] {
        asm.reset();
        let mut external = obus(records);
        external.extend(tip_parameters());
        asm.install_external_parameters(100, &external).unwrap();
        let unit = asm.assemble_external_unit(500, tip_frames()).unwrap();
        let texture = &unit.frames()[0];
        let frame = &unit.frames()[1];
        let roles = frame.layer_selection().unwrap();
        assert_eq!(roles.auxiliary_type(texture.header()), Ok(None));
        assert_eq!(roles.auxiliary_type(frame.header()), Ok(expected));
        for (m, t) in [(1, 1), (2, 0)] {
            let header = Av2ObuHeader::try_new(Kind::RegularTileGroup, t, Some((m, 0))).unwrap();
            assert_eq!(roles.auxiliary_type(header), Ok(None));
        }
    }
}

#[test]
fn conflicting_roles_keep_both_sources_and_do_not_poison_later_bindings() {
    let mut segmentation = LINKED_DEPTH.to_vec();
    segmentation[11] = 0x20;
    let mut asm = Av2TemporalAssembler::default();
    for (local, role) in [
        (segmentation.as_slice(), Some(Auxiliary::Segmentation)),
        (LINKED_TEXTURES, None),
    ] {
        let assemble = |asm: &mut Av2TemporalAssembler, offset, records: &[&[u8]]| {
            let mut raw = obus(records);
            raw.extend(tip_parameters());
            raw.extend(tip_frames());
            asm.assemble_external_unit(offset, raw)
        };
        let unit = assemble(&mut asm, 100, &[GLOBAL_DEPTH, local]).unwrap();
        let frame = &unit.frames()[1];
        let roles = frame.layer_selection().unwrap();
        let expected = Err(Av2LayerRoleConflict {
            local: role,
            global: Some(Auxiliary::Depth),
        });
        assert_eq!(roles.auxiliary_type(frame.header()), expected);
        assert_eq!(roles.auxiliary_type(unit.frames()[0].header()), Ok(None));
        assert_eq!(roles.local().unwrap().offset(), 100 + GLOBAL_DEPTH.len());
        assert_eq!(roles.local().unwrap().obu().encode_to_vec().unwrap(), local);
        assert_eq!(roles.global().unwrap().offset(), 100);
        assert_eq!(
            roles.global().unwrap().obu().encode_to_vec().unwrap(),
            GLOBAL_DEPTH
        );
        assert!(matches!(
            assemble(&mut asm, 500, &[LINKED_DEPTH]),
            Err(Av2CodecError::Assembly {
                offset: 500,
                problem: Problem::UnresolvedLayerConfig(1)
            })
        ));
        let recovered = assemble(&mut asm, 600, &[GLOBAL_DEPTH, LINKED_DEPTH]).unwrap();
        let next = &recovered.frames()[1];
        assert_eq!(
            next.layer_selection()
                .unwrap()
                .auxiliary_type(next.header()),
            Ok(Some(Auxiliary::Depth))
        );
        assert_eq!(roles.auxiliary_type(frame.header()), expected);
    }
}

#[test]
fn missing_or_late_records_fail_at_the_reference_and_clear_uncommitted_state() {
    let mut asm = Av2TemporalAssembler::default();
    for raw in [&[AVM_LOCAL, AVM_SEQUENCE][..], &[AVM_SEQUENCE, GLOBAL][..]] {
        assert!(matches!(
            asm.install_external_parameters(42, &obus(raw)),
            Err(Av2CodecError::Assembly {
                offset: 42,
                problem: Problem::UnresolvedLayerConfig(1)
            })
        ));
        assert!(asm.parameter_offsets().next().is_none());
    }
    for raw in [
        &[AVM_SEQUENCE, GLOBAL, AVM_KEY][..],
        &[AVM_LOCAL, GLOBAL, AVM_SEQUENCE, AVM_KEY][..],
    ] {
        assert!(matches!(
            asm.assemble_external_unit(52, obus(raw)),
            Err(Av2CodecError::Assembly {
                offset: 52,
                problem: Problem::UnresolvedLayerConfig(1)
            })
        ));
    }
    let global = asm
        .assemble_external_unit(100, obus(&[GLOBAL, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let binding = global.frames()[0].layer_selection().unwrap();
    assert!(binding.local().is_none());
    assert_eq!(binding.global().unwrap().offset(), 100);
    // An earlier in-band global record cannot satisfy a new RAP.
    assert!(matches!(
        asm.assemble_external_unit(500, obus(&[AVM_SEQUENCE, AVM_KEY])),
        Err(Av2CodecError::Assembly {
            offset: 500,
            problem: Problem::UnresolvedLayerConfig(1)
        })
    ));
    assert!(asm.parameter_offsets().next().is_none());
    assert_eq!(binding.global().unwrap().offset(), 100);
    let no_record = &include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf")[..];
    let no_record = asm
        .assemble_external_unit(46, obus(&[&no_record[46..68], &no_record[68..286]]))
        .unwrap();
    assert!(no_record.frames()[0].layer_selection().is_none());
}

#[test]
fn later_local_declaration_does_not_rebind_a_prior_sequence_header() {
    let mut asm = Av2TemporalAssembler::default();
    asm.install_external_parameters(20, &obus(&[GLOBAL, AVM_SEQUENCE, AVM_LOCAL]))
        .unwrap();
    let key = asm.assemble_external_unit(100, obus(&[AVM_KEY])).unwrap();
    let binding = key.frames()[0].layer_selection().unwrap();
    assert!(binding.local().is_none());
    assert_eq!(binding.global().unwrap().offset(), 20);
    let mut changed = GLOBAL.to_vec();
    changed[8] = 4; // same global ID, different purpose
    assert!(matches!(
        asm.assemble_external_unit(500, obus(&[&changed, AVM_INTER])),
        Err(Av2CodecError::Assembly {
            offset: 500,
            problem: Problem::LayerConfigChange
        })
    ));
    let recovered = asm.assemble_external_unit(800, obus(&[AVM_KEY])).unwrap();
    assert!(binding.same_parameters(recovered.frames()[0].layer_selection().unwrap()));
    let replaced = asm
        .assemble_external_unit(1200, obus(&[&changed, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let updated = replaced.frames()[0].layer_selection().unwrap();
    assert!(!binding.same_parameters(updated));
    assert_eq!(updated.global().unwrap().offset(), 1200);
    assert!(!asm.parameter_offsets().any(|o| o == 20));
    assert!(asm.assemble_external_unit(1600, obus(&[AVM_KEY])).is_err());
}

fn in_layer(x: u8, raw: &[u8]) -> Av2Obu {
    let obu = Av2Obu::decode_exact(raw).unwrap();
    let header = Av2ObuHeader::try_new(obu.header().obu_type, 0, Some((0, x))).unwrap();
    Av2Obu::try_new(header, obu.payload().clone()).unwrap()
}

const TWO_LAYERS: &[u8] = &[10, 0xc0, 31, 0x20, 0, 0, 0, 0xc0, 3, 0, 0x40];
const MSDO: &[u8] = &[0x08, 0x50, 0x04, 0x24, 0x40, 0x00, 0x02, 0x42, 0x70];

// Three embedded layers. The sequence and first key picture use the same
// syntax as the assembly fixture, with seq_lcr_id set to one.
const EMBEDDED: &[u8] = &[
    0x16, 4, 0x88, 0x0a, 0x21, 0x46, 0x6f, 0xf7, 0xd5, 0x7c, 0x41, 0xe2, 0xee, 0x69, 0x31, 0x8b,
    0x2b, 0x17, 0xef, 0x4d, 0xcd, 0x15, 0xa1,
];
const EMBEDDED_KEY: &[u8] = &[8, 0x10, 0xe2, 8, 3, 0xe0, 0, 0, 0xb0];

#[test]
fn aggregate_interoperability_point_checks_required_declarations_on_activation() {
    let ip1 = [12, 0xc0, 31, 0x20, 0, 0, 0, 0xe0, 2, 0, 8, 0x91, 0x40];
    let mut asm = Av2TemporalAssembler::default();
    let err = asm
        .assemble_external_unit(0, obus(&[&ip1, AVM_SEQUENCE, AVM_KEY]))
        .unwrap_err();
    assert_eq!(err.assembly_offset(), Some(ip1.len() + AVM_SEQUENCE.len()));
    assert!(err.to_string().contains("lcr_max_interop"));
    asm.assemble_external_unit(400, obus(&[MSDO, &ip1, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let mut local = ip1;
    local[7] = 0x60; // a single extended layer
    let mut embedded = EMBEDDED.to_vec();
    embedded[2] = 0x84; // IP1
    embedded[5] = 0x26; // two embedded layers
    let err = asm
        .assemble_external_unit(800, obus(&[&local, &embedded, EMBEDDED_KEY]))
        .unwrap_err();
    assert!(err.to_string().contains("seq_lcr_id"), "{err}");
    asm.assemble_external_unit(900, obus(&[&local, AVM_LOCAL, &embedded, EMBEDDED_KEY]))
        .unwrap();
}

#[test]
fn ip2_counts_all_streams_even_when_their_key_pictures_arrive_separately() {
    let global = [12, 0xc0, 31, 0x20, 0, 0, 1, 0xe0, 2, 0, 0, 2, 0x40];
    let group = |x, seq: &[u8]| {
        vec![
            Av2Obu::decode_exact(&global[..]).unwrap(),
            in_layer(x, seq),
            in_layer(x, EMBEDDED_KEY),
        ]
    };
    let mut asm = Av2TemporalAssembler::default();
    asm.assemble_external_unit(0, group(0, EMBEDDED)).unwrap();
    asm.assemble_external_unit(100, group(1, EMBEDDED)).unwrap();
    let mut too_many = asm.clone();
    let mut two = EMBEDDED.to_vec();
    two[5] = 0x26;
    let eight = asm.assemble_external_unit(200, group(2, &two)).unwrap();
    assert!(!eight.ends_previous_multistream());
    let err = too_many
        .assemble_external_unit(200, group(2, EMBEDDED))
        .unwrap_err();
    assert!(
        err.to_string().contains("number_of_layers value 9"),
        "{err}"
    );
}

#[test]
fn all_extended_layers_share_the_global_id_and_constrained_output_hint() {
    let mut asm = Av2TemporalAssembler::default();
    let mut records = obus(&[TWO_LAYERS, AVM_LOCAL, AVM_SEQUENCE, AVM_KEY]);
    records.extend([in_layer(1, AVM_SEQUENCE), in_layer(1, AVM_KEY)]);
    let key = asm.assemble_external_unit(30, records).unwrap();
    let first = key.frames()[0].layer_selection().unwrap();
    let second = key.frames()[1].layer_selection().unwrap();
    assert!(first.local().is_some() && second.local().is_none());
    assert_eq!(first.global().unwrap().offset(), 30);
    assert_eq!(second.global().unwrap().offset(), 30);
    let mut next = obus(&[TWO_LAYERS, AVM_INTER]);
    next.extend([in_layer(1, AVM_SEQUENCE), in_layer(1, AVM_KEY)]);
    assert!(matches!(
        asm.assemble_external_unit(800, next),
        Err(Av2CodecError::Assembly {
            problem: Problem::FrameOrder,
            ..
        })
    ));
    let mut different = TWO_LAYERS.to_vec();
    different[3] = 0x40;
    let mut alternate = AVM_SEQUENCE.to_vec();
    alternate[4] = 0x40;
    let mut mixed = obus(&[TWO_LAYERS, &different, AVM_SEQUENCE, AVM_KEY]);
    mixed.extend([in_layer(1, &alternate), in_layer(1, AVM_KEY)]);
    assert!(matches!(
        asm.assemble_external_unit(1500, mixed),
        Err(Av2CodecError::Assembly {
            problem: Problem::LayerConfigChange,
            ..
        })
    ));
    asm.assemble_external_unit(2200, obus(&[TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let mut switched = obus(&[&different]);
    switched.extend([in_layer(1, &alternate), in_layer(1, AVM_KEY)]);
    assert!(matches!(
        asm.assemble_external_unit(2600, switched),
        Err(Av2CodecError::Assembly {
            problem: Problem::LayerConfigChange,
            ..
        })
    ));
}

#[test]
fn atlas_zero_is_selected_only_from_the_referenced_layer_and_labels_are_checked() {
    // AVM's uniform three-by-three atlas and its single segment variant,
    // both assigned atlas ID zero in the layer referenced by AVM_ATLAS.
    let uniform = [0x08, 0x44, 0x16, 0xe0, 0x05, 0x00, 0x00, 0x50, 0x12];
    let single = [0x06, 0x44, 0x0c, 0x04, 0x00, 0x18, 0x08];
    let mut seq = AVM_SEQUENCE.to_vec();
    seq[4] = 0x60;
    let mut asm = Av2TemporalAssembler::default();
    let params = |atlas: &[u8]| {
        [
            in_layer(17, atlas),
            Av2Obu::decode_exact(AVM_ATLAS).unwrap(),
            in_layer(17, &seq),
        ]
    };
    asm.install_external_parameters(100, &params(&uniform))
        .unwrap();
    let key = asm
        .assemble_external_unit(200, vec![in_layer(17, AVM_KEY)])
        .unwrap();
    let layer = key.frames()[0].layer_selection().unwrap();
    assert!(layer.global().is_none());
    let atlas = layer.local_atlas().unwrap();
    assert_eq!(atlas.offset(), 100);
    assert!(atlas.is_external());
    assert_eq!(
        atlas.obu().atlas_segment().unwrap().segment_index(4),
        Some(4)
    );
    asm.install_external_parameters(600, &params(&single))
        .unwrap();
    let error = asm
        .assemble_external_unit(700, vec![in_layer(17, AVM_KEY)])
        .unwrap_err();
    assert_eq!(error.assembly_offset(), Some(700));
    assert!(error.to_string().contains("lcr_layer_atlas_segment_id"));
}

#[test]
fn supersession_commits_once_and_a_failed_unit_preserves_external_sources() {
    let mut asm = Av2TemporalAssembler::default();
    asm.install_external_parameters(10, &obus(&[GLOBAL, AVM_LOCAL, AVM_SEQUENCE]))
        .unwrap();
    let mut changed = GLOBAL.to_vec();
    changed[8] = 4;
    // An invalid second frame prevents even an earlier replacement in the
    // same unit from reaching the external snapshot.
    let failed = asm.assemble_external_unit(100, obus(&[&changed, AVM_SEQUENCE, AVM_KEY, AVM_KEY]));
    assert!(failed.is_err());
    let recovered = asm.assemble_external_unit(900, obus(&[AVM_KEY])).unwrap();
    let original = recovered.frames()[0].layer_selection().unwrap();
    assert_eq!(original.global().unwrap().offset(), 10);
    assert_eq!(original.local().unwrap().offset(), 21);
    // A -> B -> A still supersedes the external A. The second A is an
    // in-band source, even though it has the same bytes.
    let replaced = asm
        .assemble_external_unit(1300, obus(&[&changed, GLOBAL, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let current = replaced.frames()[0].layer_selection().unwrap();
    assert!(current.local().is_none());
    assert_eq!(current.global().unwrap().offset(), 1300 + changed.len());
    assert!(!current.global().unwrap().is_external());
    assert!(!asm.parameter_offsets().any(|o| o == 10 || o == 21));
    assert!(matches!(
        asm.assemble_external_unit(1700, obus(&[AVM_KEY])),
        Err(Av2CodecError::Assembly {
            problem: Problem::UnresolvedLayerConfig(1),
            ..
        })
    ));
}

#[test]
fn local_atlas_is_frozen_before_a_different_geometry_reuses_the_id() {
    let single = [0x06, 0x44, 0xac, 0x04, 0x00, 0x18, 0x08];
    let uniform = [0x08, 0x44, 0xb6, 0xe0, 0x05, 0x00, 0x00, 0x50, 0x12];
    let local = [5, 0x40, 0x05, 0xa0, 0, 0x40];
    let mut asm = Av2TemporalAssembler::default();
    asm.install_external_parameters(10, &obus(&[&single]))
        .unwrap();
    let key = asm
        .assemble_external_unit(100, obus(&[&local, &uniform, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let original = key.frames()[0]
        .layer_selection()
        .unwrap()
        .local_atlas()
        .unwrap();
    assert_eq!(original.offset(), 10);
    assert_eq!(original.obu().atlas_segment().unwrap().segment_count(), 1);
    let next = asm
        .assemble_external_unit(500, obus(&[&local, AVM_SEQUENCE, AVM_INTER]))
        .unwrap();
    let updated = next.frames()[0]
        .layer_selection()
        .unwrap()
        .local_atlas()
        .unwrap();
    assert_eq!(updated.offset(), 100 + local.len());
    assert_eq!(updated.obu().atlas_segment().unwrap().segment_count(), 9);
    assert!(original.is_external() && !updated.is_external());
    assert_eq!(original.obu().encode_to_vec().unwrap(), single);
    assert_eq!(key.config().unwrap().external_parameters().len(), 0);
    assert!(matches!(
        asm.assemble_external_unit(900, obus(&[&local, AVM_SEQUENCE, AVM_KEY])),
        Err(Av2CodecError::Assembly {
            problem: Problem::UnresolvedAtlas(5),
            ..
        })
    ));
}

#[test]
fn global_atlas_can_follow_its_lcr_and_update_without_rewriting_prior_frames() {
    let mut global = GLOBAL.to_vec();
    global[7] = 0x42; // global atlas ID present
    global[9] = 0xa0; // atlas ID 5
    let single = [0x06, 0x44, 0xac, 0x04, 0x00, 0x18, 0x08];
    let uniform = [0x08, 0x44, 0xb6, 0xe0, 0x05, 0x00, 0x00, 0x50, 0x12];
    let mut asm = Av2TemporalAssembler::default();
    asm.install_external_parameters(10, &obus(&[&global, AVM_SEQUENCE]))
        .unwrap();
    let unit = |atlas: &[u8], frame: &[u8]| {
        vec![
            in_layer(GLOBAL_XLAYER_ID, atlas),
            Av2Obu::decode_exact(frame).unwrap(),
        ]
    };
    let key = asm
        .assemble_external_unit(100, unit(&single, AVM_KEY))
        .unwrap();
    let next = asm
        .assemble_external_unit(500, unit(&uniform, AVM_INTER))
        .unwrap();
    let first = key.frames()[0].layer_selection().unwrap();
    let second = next.frames()[0].layer_selection().unwrap();
    assert_eq!(first.global_atlas().unwrap().offset(), 100);
    assert_eq!(second.global_atlas().unwrap().offset(), 500);
    assert!(!first.same_parameters(second));
    assert_eq!(
        first
            .global_atlas()
            .unwrap()
            .obu()
            .atlas_segment()
            .unwrap()
            .segment_count(),
        1
    );
    assert_eq!(
        second
            .global_atlas()
            .unwrap()
            .obu()
            .atlas_segment()
            .unwrap()
            .segment_count(),
        9
    );
    // A global atlas is optional for CLK but required for OLK (§7.4.4).
    let mut ctx = Av2LayerContext::default();
    let records = located(&[&global, AVM_SEQUENCE]);
    for record in &records {
        ctx.define(record, true).unwrap();
    }
    let seq = records[1].obu.sequence_syntax().unwrap();
    let clk = Av2ObuHeader::new(Kind::ClosedLoopKey);
    let olk = Av2ObuHeader::new(Kind::OpenLoopKey);
    assert!(
        ctx.activate(clk, seq, 10)
            .unwrap()
            .unwrap()
            .global_atlas()
            .is_none()
    );
    assert!(matches!(
        ctx.activate(olk, seq, 20),
        Err(Av2CodecError::Assembly {
            problem: Problem::UnresolvedAtlas(5),
            offset: 20
        })
    ));
}

#[test]
fn constrained_tiles_compare_boundaries_and_allow_different_structures_when_disabled() {
    let tiled = &include_bytes!("data/avm-tiles.ivf")[..];
    let mut seq = tiled[46..71].to_vec();
    seq[4] = 0x20;
    let key = &tiled[71..2419];
    let mut asm = Av2TemporalAssembler::default();
    let pair = |global: &[u8], left: &[u8], frame: &[u8]| {
        let mut records = obus(&[global, left, frame]);
        records.extend([in_layer(1, &seq), in_layer(1, key)]);
        records
    };
    let units = asm
        .assemble_external_unit(40, pair(TWO_LAYERS, &seq, key))
        .unwrap();
    assert_eq!(
        units.frames()[0]
            .info()
            .tile_info
            .as_ref()
            .unwrap()
            .grid()
            .columns(),
        2
    );
    let err = asm
        .assemble_external_unit(5100, pair(TWO_LAYERS, AVM_SEQUENCE, AVM_KEY))
        .unwrap_err();
    assert!(
        matches!(
            err,
            Av2CodecError::Assembly {
                problem: Problem::TileRange,
                ..
            }
        ),
        "{err}"
    );
    let mut unconstrained = TWO_LAYERS.to_vec();
    unconstrained[8] = 2;
    asm.assemble_external_unit(8200, pair(&unconstrained, AVM_SEQUENCE, AVM_KEY))
        .unwrap();
    // Keep two columns and change the maximum width from 512 to 320. The
    // second column starts at a different superblock in this layout.
    let mut shorter = seq.clone();
    shorter[6] &= !0x18;
    let different = asm
        .assemble_external_unit(12000, pair(&unconstrained, &shorter, key))
        .unwrap();
    assert_eq!(
        different.frames()[0]
            .config()
            .syntax()
            .prefix
            .max_frame_width(),
        320
    );
    assert_eq!(
        different.frames()[0]
            .info()
            .tile_info
            .as_ref()
            .unwrap()
            .grid(),
        different.frames()[1]
            .info()
            .tile_info
            .as_ref()
            .unwrap()
            .grid()
    );
    assert!(matches!(
        asm.assemble_external_unit(18000, pair(TWO_LAYERS, &shorter, key)),
        Err(Av2CodecError::Assembly {
            problem: Problem::TileRange,
            ..
        })
    ));
}

fn located(values: &[&[u8]]) -> Vec<Av2LocatedObu> {
    let mut offset = 10;
    obus(values)
        .into_iter()
        .map(|obu| {
            let record = Av2LocatedObu { offset, obu };
            offset = record.range().end;
            record
        })
        .collect()
}

fn active_context(values: &[&[u8]]) -> Av2LayerContext {
    let records = located(values);
    let mut ctx = Av2LayerContext::default();
    ctx.begin_temporal_unit(&records).unwrap();
    assert!(!ctx.ends_multistream());
    for record in &records {
        ctx.define(record, false).unwrap();
    }
    let seq = records
        .iter()
        .find_map(|r| r.obu.sequence_syntax())
        .unwrap();
    let frame = records.last().unwrap();
    ctx.activate(frame.obu.header(), seq, frame.offset).unwrap();
    ctx.finish_temporal_unit().unwrap();
    ctx
}

// Local record 1 without a global reference.
const LOCAL: &[u8] = &[5, 0x40, 4, 0, 0, 0x40];

fn swapped_msdo() -> Vec<u8> {
    let mut swap = MSDO.to_vec();
    swap[4] = 0x42; // stream 0 moves to X1
    swap[6] = 0; // stream 1 moves to X0
    swap
}

#[test]
fn a_moved_active_local_still_blocks_replacement_and_its_global_remains_shared() {
    let mut ctx = active_context(&[MSDO, TWO_LAYERS, AVM_LOCAL, AVM_SEQUENCE, AVM_KEY]);
    let next = located(&[&swapped_msdo(), AVM_KEY]);
    assert_eq!(ctx.begin_temporal_unit(&next).unwrap(), [(0, 1), (1, 0)]);
    ctx.define(&next[0], false).unwrap();
    let mut global = TWO_LAYERS.to_vec();
    global[8] ^= 4; // different purpose
    for obu in [
        in_layer(1, LOCAL),
        Av2Obu::decode_exact(global.as_slice()).unwrap(),
    ] {
        let changed = Av2LocatedObu { offset: 500, obu };
        assert!(matches!(
            ctx.clone().define(&changed, false),
            Err(Av2CodecError::Assembly {
                offset: 500,
                problem: Problem::LayerConfigChange
            })
        ));
    }
}

#[test]
fn a_moved_local_retransmission_preserves_the_original_until_the_next_sequence_header() {
    const DEPTH: &[u8] = &[10, 0x40, 4, 0, 0x10, 1, 0x10, 0x10, 0x10, 0x18, 0x40];
    let mut ctx = active_context(&[MSDO, DEPTH, AVM_SEQUENCE, AVM_KEY]);
    let next = located(&[&swapped_msdo(), AVM_KEY]);
    ctx.begin_temporal_unit(&next).unwrap();
    ctx.define(&next[0], false).unwrap();
    let repeat = Av2LocatedObu {
        offset: 600,
        obu: in_layer(1, DEPTH),
    };
    ctx.define(&repeat, false).unwrap();
    let seq = Av2LocatedObu {
        offset: 700,
        obu: in_layer(1, AVM_SEQUENCE),
    };
    let activate = |ctx: &mut Av2LayerContext| {
        ctx.activate(
            in_layer(1, AVM_INTER).header(),
            seq.obu.sequence_syntax().unwrap(),
            800,
        )
        .unwrap()
        .unwrap()
    };
    let original = activate(&mut ctx);
    let frame = in_layer(1, AVM_INTER).header();
    assert_eq!(original.auxiliary_type(frame), Ok(Some(Auxiliary::Depth)));
    let old = original.local().unwrap();
    assert_eq!(old.offset(), 10 + MSDO.len());
    assert_eq!(old.obu().encode_to_vec().unwrap(), DEPTH);
    ctx.define(&seq, false).unwrap();
    let current = activate(&mut ctx);
    assert_eq!(current.local().unwrap().offset(), repeat.offset);
    assert_eq!(current.local().unwrap().obu().header().xlayer_id(), 1);
    assert_eq!(current.auxiliary_type(frame), Ok(Some(Auxiliary::Depth)));
    assert!(!original.same_parameters(&current));
    ctx.finish_temporal_unit().unwrap();

    // A second reassignment must resolve the new SH's X1 source at X2,
    // while the still-active declaration originally came from X0.
    let mut again = swapped_msdo();
    again[4] = 0x44;
    let next = located(&[&again, AVM_KEY]);
    assert_eq!(ctx.begin_temporal_unit(&next).unwrap(), [(1, 2)]);
    ctx.define(&next[0], false).unwrap();
    let moved = ctx
        .activate(
            in_layer(2, AVM_INTER).header(),
            seq.obu.sequence_syntax().unwrap(),
            1_200,
        )
        .unwrap()
        .unwrap();
    assert_eq!(moved.local().unwrap().offset(), repeat.offset);
    assert_eq!(moved.local().unwrap().obu().header().xlayer_id(), 1);
    assert_eq!(
        moved.auxiliary_type(in_layer(2, AVM_INTER).header()),
        Ok(Some(Auxiliary::Depth))
    );
    let changed = Av2LocatedObu {
        offset: 1_300,
        obu: in_layer(2, &[5, 0x40, 4, 0, 0x23, 0x40]),
    };
    assert!(matches!(
        ctx.define(&changed, false),
        Err(Av2CodecError::Assembly {
            offset: 1_300,
            problem: Problem::LayerConfigChange
        })
    ));
}

#[test]
fn replacing_a_moved_local_invalidates_only_its_own_sequence_bindings() {
    // X0 uses sequence 0. Sequence 1 refers to a dormant local record.
    let mut plain = AVM_SEQUENCE.to_vec();
    plain[4] = 0; // seq_lcr_id = 0
    let mut dormant = AVM_SEQUENCE.to_vec();
    // Change seq_header_id from uvlc(0) to uvlc(1), using two padding bits.
    for i in (3..dormant.len()).rev() {
        dormant[i] = (dormant[i] >> 2) | (dormant[i - 1] << 6);
    }
    dormant[2] = 0x40;
    let mut ctx = active_context(&[MSDO, LOCAL, &plain, &dormant, AVM_KEY]);
    let old = 10 + MSDO.len();
    assert!(ctx.offsets().any(|o| o == old));

    // Stream 1 restarts at X0 with a byte-identical declaration. The old
    // X0 binding now belongs to stream 0 at X1, even though its OBU says X0.
    let mut next = located(&[&swapped_msdo(), LOCAL, AVM_SEQUENCE, AVM_KEY]);
    for record in &mut next {
        record.offset += 1_000;
    }
    assert_eq!(ctx.begin_temporal_unit(&next).unwrap(), [(0, 1), (1, 0)]);
    for record in &next[..3] {
        ctx.define(record, false).unwrap();
    }
    let changed = Av2LocatedObu {
        offset: 1_500,
        obu: in_layer(1, &[5, 0x40, 4, 0, 0x23, 0x40]),
    };
    ctx.define(&changed, false).unwrap();
    assert!(!ctx.offsets().any(|o| o == old));
    let bound = ctx
        .activate(
            next[3].obu.header(),
            next[2].obu.sequence_syntax().unwrap(),
            next[3].offset,
        )
        .unwrap()
        .unwrap();
    assert_eq!(bound.local().unwrap().offset(), next[1].offset);
    let sequence = Av2Obu::decode_exact(dormant.as_slice()).unwrap();
    assert!(matches!(
        ctx.activate(
            in_layer(1, AVM_INTER).header(),
            sequence.sequence_syntax().unwrap(),
            2_000
        ),
        Err(Av2CodecError::Assembly {
            offset: 2_000,
            problem: Problem::UnresolvedLayerConfig(1)
        })
    ));
}

#[test]
fn multistream_boundaries_use_the_selected_sequence_and_resource_allocation() {
    let mut ctx = active_context(&[MSDO, TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]);
    let mut copy = ctx.clone();
    assert!(ctx.retained_heap_bytes() > TWO_LAYERS.len() + MSDO.len());
    copy.begin_temporal_unit(&located(&[MSDO, TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    assert!(!copy.ends_multistream());
    let mut changed = MSDO.to_vec();
    changed[3] ^= 8; // aggregate level
    ctx.begin_temporal_unit(&located(&[&changed, TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    assert!(ctx.ends_multistream());
    let mut no_msdo = active_context(&[TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]);
    let mut plain = AVM_SEQUENCE.to_vec();
    plain[4] = 0;
    // An unreferenced global declaration is not activated.
    no_msdo
        .begin_temporal_unit(&located(&[TWO_LAYERS, &plain, AVM_KEY]))
        .unwrap();
    assert!(no_msdo.ends_multistream());
    let mut local_only = active_context(&[TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]);
    let local = [5, 0x40, 0x04, 0, 0, 0x40];
    local_only
        .begin_temporal_unit(&located(&[TWO_LAYERS, &local, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    assert!(local_only.ends_multistream());
    // A nonzero cur_mfh_id selects the same sequence indirectly.
    let mfh = [2, 0x0c, 0xc2];
    let mut indirect = AVM_KEY.to_vec();
    indirect[3] = 0xa8; // first group, cur_mfh_id uvlc(1)
    let mut via_mfh = active_context(&[TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]);
    via_mfh
        .begin_temporal_unit(&located(&[TWO_LAYERS, AVM_SEQUENCE, &mfh, &indirect]))
        .unwrap();
    assert!(!via_mfh.ends_multistream());
    let mut external = Av2LayerContext::default();
    let records = located(&[TWO_LAYERS, AVM_SEQUENCE, &mfh, AVM_KEY]);
    for record in &records[..3] {
        external.define(record, true).unwrap();
    }
    external.begin_temporal_unit(&records[3..]).unwrap();
    external
        .activate(
            records[3].obu.header(),
            records[1].obu.sequence_syntax().unwrap(),
            records[3].offset,
        )
        .unwrap();
    external.finish_temporal_unit().unwrap();
    external
        .begin_temporal_unit(&located(&[&indirect]))
        .unwrap();
    assert!(!external.ends_multistream());
}

#[test]
fn identical_retransmission_and_leading_declarations_do_not_hide_regular_sources() {
    let mut asm = Av2TemporalAssembler::default();
    asm.install_external_parameters(10, &obus(&[GLOBAL]))
        .unwrap();
    asm.assemble_external_unit(50, obus(&[GLOBAL, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let after = asm
        .assemble_external_unit(490, obus(&[AVM_LOCAL, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let binding = after.frames()[0].layer_selection().unwrap();
    assert_eq!(binding.global().unwrap().offset(), 10);
    assert!(binding.global().unwrap().is_external());
    let mut ctx = active_context(&[GLOBAL, AVM_SEQUENCE, AVM_KEY]);
    let lead = Av2LocatedObu {
        offset: 600,
        obu: Av2Obu::try_new(
            Av2ObuHeader::new(Kind::LeadingTileGroup),
            Av2Obu::decode_exact(AVM_INTER).unwrap().payload().clone(),
        )
        .unwrap(),
    };
    let local = Av2LocatedObu {
        offset: 590,
        obu: Av2Obu::decode_exact(AVM_LOCAL).unwrap(),
    };
    let seq = Av2Obu::decode_exact(AVM_SEQUENCE).unwrap();
    ctx.begin_temporal_unit(&[local.clone(), lead.clone()])
        .unwrap();
    ctx.define(&local, false).unwrap();
    ctx.activate(
        lead.obu.header(),
        seq.sequence_syntax().unwrap(),
        lead.offset,
    )
    .unwrap();
    ctx.finish_temporal_unit().unwrap();
    assert!(ctx.offsets().any(|o| o == 590));
    ctx.begin_temporal_unit(&located(&[AVM_INTER])).unwrap();
    assert!(!ctx.offsets().any(|o| o == 590));
    assert!(ctx.offsets().any(|o| o == 10));
}

#[test]
fn msdo_repetitions_and_missing_or_conflicting_random_access_declarations() {
    let mut asm = Av2TemporalAssembler::default();
    // Adding an MSDO to a running global-only CMVS would give the MSDO-only
    // decoder a different set of boundaries (§7.3.2).
    asm.assemble_external_unit(0, obus(&[TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    assert!(matches!(
        asm.assemble_external_unit(400, obus(&[MSDO, TWO_LAYERS, AVM_SEQUENCE, AVM_KEY])),
        Err(Av2CodecError::Assembly {
            problem: Problem::MultistreamChange,
            ..
        })
    ));
    let mut asm = Av2TemporalAssembler::default();
    let key = asm
        .assemble_external_unit(30, obus(&[MSDO, TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    let first = key.frames()[0].layer_selection().unwrap();
    assert_eq!(first.msdo().unwrap().offset(), 30);
    let repeated = asm
        .assemble_external_unit(400, obus(&[MSDO, AVM_INTER]))
        .unwrap();
    let second = repeated.frames()[0].layer_selection().unwrap();
    assert!(first.same_parameters(second));
    assert_eq!(second.msdo().unwrap().offset(), 400);
    assert!(matches!(
        asm.assemble_external_unit(600, obus(&[TWO_LAYERS, AVM_SEQUENCE, AVM_KEY])),
        Err(Av2CodecError::Assembly {
            problem: Problem::MultistreamChange,
            ..
        })
    ));
    asm.install_external_parameters(1000, &obus(&[MSDO, TWO_LAYERS, AVM_SEQUENCE]))
        .unwrap();
    let a = asm.assemble_external_unit(1100, obus(&[AVM_KEY])).unwrap();
    assert!(
        a.frames()[0]
            .layer_selection()
            .unwrap()
            .msdo()
            .unwrap()
            .is_external()
    );
    let mut changed = MSDO.to_vec();
    changed[3] ^= 8;
    assert!(matches!(
        asm.assemble_external_unit(1500, obus(&[&changed, AVM_INTER])),
        Err(Av2CodecError::Assembly {
            offset: 1500,
            problem: Problem::MultistreamChange
        })
    ));
    let mut duplicate = MSDO.to_vec();
    duplicate[6] = 0;
    assert!(matches!(
        asm.install_external_parameters(1800, &obus(&[&duplicate])),
        Err(Av2CodecError::Assembly {
            offset: 1800,
            problem: Problem::MultistreamChange
        })
    ));
}

fn partition(tree: &SyntaxTree, len: usize) {
    assert!(tree.diagnostics.is_empty() && !tree.output_budget_exhausted);
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok, "{}", node.name());
        let mut next = node.span.start;
        for child in tree
            .nodes
            .iter()
            .filter(|c| c.parent == Some(node.id) && c.span.effective_bits != 0)
        {
            assert_eq!(child.span.start, next, "{}", node.name());
            assert!(child.span.end.to_wire_bits() <= node.span.end.to_wire_bits());
            next = child.span.end;
        }
        if next != node.span.start {
            assert_eq!(next, node.span.end, "{}", node.name());
        }
    }
}

fn field(tree: &SyntaxTree, name: &str, start: usize, end: usize, expected: SyntaxValue) {
    let node = tree
        .find_by_path(&format!("{ROOT}.{name}"))
        .unwrap_or_else(|| panic!("missing {name}"));
    assert_eq!(node.value, expected, "{name}");
    assert_eq!(node.span.start, BitPos::from_total_bits(0, start), "{name}");
    assert_eq!(node.span.end, BitPos::from_total_bits(0, end), "{name}");
    for bit in start..end {
        assert_eq!(
            tree.node_at_bit(BitPos::from_total_bits(0, bit)),
            BitHit::Node(node.id),
            "{name}"
        );
    }
}

fn decoded(raw: &[u8]) -> Av2Obu {
    let input = Bytes::from([raw, AVM_LOCAL].concat());
    let (record, tail) = Av2Obu::decode_prefix(input.clone()).unwrap();
    let (inspected, rest) = Av2Obu::inspect_prefix(input.clone());
    assert_eq!(tail, rest);
    assert_eq!(tail.as_ref(), AVM_LOCAL);
    assert_eq!(record, inspected.parsed.unwrap());
    assert_eq!(record.encode_to_vec().unwrap(), raw);
    assert_eq!(
        record.payload().as_ptr(),
        input[record.length_field_len() + record.header().encoded_len()..].as_ptr()
    );
    partition(&inspected.tree, raw.len());
    let payload = Record::inspect_bytes_with(record.payload().clone(), record.header());
    assert_eq!(
        record.layer_configuration_record(),
        Some(&payload.parsed.unwrap())
    );
    partition(&payload.tree, record.payload().len());
    record
}

fn record(raw: &[u8]) -> Record {
    decoded(raw).layer_configuration_record().unwrap().clone()
}

#[test]
fn avm_local_association_atlas_and_inferred_fields_are_distinct() {
    let local = record(AVM_LOCAL);
    local.validate_conformance().unwrap();
    assert_eq!(
        (local.id(), local.global_id(), local.atlas_id()),
        (1, Some(1), None)
    );
    assert!(local.profile(0).is_none() && local.xlayer(1).is_none());
    let global = record(GLOBAL);
    assert_eq!(
        (global.id(), global.global_id(), global.atlas_id()),
        (1, Some(1), None)
    );
    let seq = Av2Obu::decode_exact(AVM_SEQUENCE).unwrap();
    let seq = seq.sequence_syntax().unwrap();
    assert_eq!(seq.prefix.seq_lcr_id, local.id());
    global.validate_sequence(0, seq).unwrap();
    local.validate_sequence(0, seq).unwrap();
    assert!(global.validate_sequence(1, seq).is_err());
    assert!(local.validate_sequence(1, seq).is_err());
    let atlas = record(AVM_ATLAS);
    atlas.validate_conformance().unwrap();
    assert_eq!(
        (atlas.id(), atlas.global_id(), atlas.atlas_id()),
        (3, None, Some(0))
    );
    assert_eq!(atlas.profile(17).unwrap().lcr_max_mlayer_count, 2);
    assert!(atlas.xlayer(0).is_none());
    let layer = atlas.xlayer(17).unwrap();
    let color = layer.lcr_xlayer_color_info.unwrap();
    assert_eq!(
        color.layer_color_description_idc,
        Av2ColorDescriptionIdc::Sycc
    );
    assert!(color.explicit.is_none());
    assert_eq!(
        color.color(),
        Some(Av2Color::try_new(1, 13, 5, true).unwrap())
    );
    let embedded = layer
        .lcr_embedded_layer_info
        .as_ref()
        .unwrap()
        .layer(0)
        .unwrap();
    assert_eq!(embedded.atlas.unwrap().lcr_layer_atlas_segment_id, 4);
    assert_eq!(embedded.lcr_dependent_layer_map, 0);
    assert!(embedded.resolution.is_none());
    let tree = Av2Obu::inspect_slice(AVM_ATLAS).tree;
    for omitted in [
        "lcr_local_reserved_zero_3bits",
        "layer_color_primaries",
        "lcr_dependent_layer_map",
        "lcr_view_id",
        "lcr_max_expected_width",
    ] {
        assert!(!tree.nodes.iter().any(|n| n.name() == omitted));
    }
    field(
        &tree,
        "lcr_local_info.lcr_local_id",
        27,
        30,
        SyntaxValue::UInt(3),
    );
    field(
        &tree,
        "lcr_local_info.lcr_local_atlas_id",
        48,
        51,
        SyntaxValue::UInt(0),
    );
    field(
        &tree,
        "lcr_local_info.lcr_xlayer_info.lcr_xlayer_color_info.layer_color_description_idc.prefix[1].rg_bit",
        61,
        62,
        SyntaxValue::Bool(false),
    );
    let invalid = Av2ObuHeader::new(Kind::SequenceHeader);
    assert!(
        Record::inspect_slice_with(&AVM_LOCAL[2..], invalid)
            .parsed
            .is_err()
    );
}

#[test]
fn avm_global_sparse_ids_keep_real_boundaries_and_all_conditional_fields() {
    use SyntaxValue::{Bool, UInt};
    let obu = decoded(AVM_GLOBAL);
    assert_eq!(obu.header().xlayer_id(), GLOBAL_XLAYER_ID);
    let record = obu.layer_configuration_record().unwrap();
    record.validate_conformance().unwrap();
    assert_eq!((record.id(), record.atlas_id()), (5, Some(6)));
    let Record::Global(g) = record else {
        panic!("expected global")
    };
    assert_eq!(g.xlayer_ids().collect::<Vec<_>>(), [0, 30]);
    assert!(g.lcr_doh_constraint_flag && g.lcr_enforce_tile_alignment_flag);
    assert_eq!(g.lcr_global_purpose_id, Av2LcrPurpose::ImmersiveAlphaDepth);
    let aggregate = g.lcr_aggregate_info.unwrap();
    assert_eq!(aggregate.lcr_config_idc, Av2LcrConfiguration::Main420);
    assert_eq!(aggregate.lcr_aggregate_level_idx, Av2Level::Level50);
    assert_eq!(aggregate.lcr_max_interop, Av2LcrInterop::Ip2);
    assert_eq!(
        record.profile(0).unwrap().lcr_seq_profile_idc,
        Av2Profile::Main420Ip2
    );
    assert_eq!(
        record.profile(30).unwrap().lcr_seq_profile_idc,
        Av2Profile::Main420Ip1
    );
    for id in [1, 29, 31, 32, 255] {
        assert!(record.profile(id).is_none() && record.xlayer(id).is_none());
    }
    let payload = g.payload(0).unwrap();
    assert_eq!(payload.lcr_data_size, 42);
    assert_eq!(payload.lcr_remaining_payload_bit, 45..56);
    let info = &payload.lcr_xlayer_info;
    assert_eq!(info.lcr_xlayer_purpose_id, Some(Av2LcrPurpose::Subregion));
    let rep = info.lcr_rep_info.unwrap();
    assert_eq!((rep.lcr_max_pic_width, rep.lcr_max_pic_height), (128, 96));
    assert_eq!(rep.format.unwrap().lcr_bit_depth_idc, Av2BitDepth::Eight);
    assert_eq!(
        rep.format.unwrap().lcr_chroma_format_idc,
        Av2ChromaFormat::Yuv420
    );
    let crop = rep.cropping_window.unwrap();
    assert_eq!(
        (
            crop.lcr_cropping_win_left_offset,
            crop.lcr_cropping_win_right_offset,
            crop.lcr_cropping_win_top_offset,
            crop.lcr_cropping_win_bottom_offset
        ),
        (1, 2, 3, 4)
    );
    assert_eq!(
        info.lcr_xlayer_color_info.unwrap().color(),
        Some(Av2Color::try_new(9, 16, 9, true).unwrap())
    );
    let layers = info.lcr_embedded_layer_info.as_ref().unwrap();
    assert_eq!(layers.lcr_mlayer_map, 0x81);
    let base = layers.layer(0).unwrap();
    assert_eq!(base.lcr_layer_type, Av2LcrLayerType::Texture);
    assert_eq!(base.lcr_view_type, Av2LcrViewType::Left);
    assert!(layers.layer(1).is_none());
    let aux = layers.layer(7).unwrap();
    assert_eq!(aux.lcr_layer_type, Av2LcrLayerType::Auxiliary);
    assert_eq!(aux.lcr_auxiliary_type, Some(Auxiliary::Depth));
    assert_eq!(
        (aux.lcr_view_type, aux.lcr_view_id),
        (Av2LcrViewType::Explicit, Some(73))
    );
    assert_eq!((aux.lcr_tlayer_map, aux.lcr_dependent_layer_map), (15, 1));
    assert_eq!(aux.atlas.unwrap().lcr_rendering_method, Rendering::Lighten);
    let size = aux.resolution.unwrap();
    assert_eq!(
        (size.lcr_max_expected_width, size.lcr_max_expected_height),
        (64, 48)
    );
    let fallback = record.xlayer(30).unwrap().xlayer_atlas.unwrap();
    assert_eq!(
        (
            fallback.lcr_xlayer_atlas_segment_id,
            fallback.lcr_xlayer_priority_order,
            fallback.lcr_xlayer_rendering_method
        ),
        (11, 2, Rendering::Darken)
    );
    assert!(
        obu.retained_heap_bytes()
            >= obu.payload().len()
                + size_of_val(g.lcr_global_payload.as_slice())
                + size_of_val(g.lcr_seq_profile_tier_level_info.as_slice())
                + size_of_val(layers.layers.as_slice())
    );
    let tree = Av2Obu::inspect_slice(AVM_GLOBAL).tree;
    for (name, start, end, value) in [
        ("header.lcr_global_config_record_id", 24, 27, UInt(5)),
        ("header.lcr_xlayer_map", 27, 58, UInt(0x4000_0001)),
        ("header.lcr_global_payload_present_flag", 60, 61, Bool(true)),
        ("header.lcr_global_purpose_id", 63, 70, UInt(5)),
        ("header.lcr_global_atlas_id", 72, 75, UInt(6)),
        ("lcr_aggregate_info.lcr_max_interop", 92, 96, UInt(2)),
        (
            "lcr_seq_profile_tier_level_info[30].profile.lcr_seq_profile_idc",
            112,
            117,
            UInt(1),
        ),
        ("lcr_global_payload[0].lcr_data_size", 128, 136, UInt(42)),
        (
            "lcr_global_payload[0].data.lcr_remaining_payload_bit",
            384,
            472,
            SyntaxValue::BytesRange { start: 48, len: 11 },
        ),
        ("lcr_global_payload[30].lcr_data_size", 472, 480, UInt(4)),
        (
            "lcr_global_payload[30].data.description.lcr_xlayer_info.xlayer_atlas.lcr_xlayer_rendering_method",
            504,
            512,
            UInt(3),
        ),
    ] {
        field(&tree, &format!("lcr_global_info.{name}"), start, end, value);
    }
    let x = "lcr_global_info.lcr_global_payload[0].data.description.lcr_xlayer_info";
    for (name, start, end, value) in [
        ("lcr_rep_info.lcr_max_pic_width", 140, 155, UInt(128)),
        ("lcr_rep_info.lcr_max_pic_height", 155, 168, UInt(96)),
        ("lcr_rep_info.format.lcr_bit_depth_idc", 170, 173, UInt(1)),
        (
            "lcr_rep_info.cropping_window.lcr_cropping_win_top_offset",
            180,
            185,
            UInt(3),
        ),
        ("lcr_xlayer_purpose_id", 190, 197, UInt(7)),
        (
            "lcr_xlayer_color_info.layer_color_description_idc.value",
            200,
            200,
            UInt(0),
        ),
        (
            "lcr_xlayer_color_info.layer_color_primaries",
            200,
            208,
            UInt(9),
        ),
        (
            "lcr_xlayer_color_info.layer_full_range_flag",
            224,
            225,
            Bool(true),
        ),
        ("byte_alignment[6].zero_bit", 231, 232, Bool(false)),
        (
            "lcr_embedded_layer_info.lcr_mlayer_map",
            232,
            240,
            UInt(129),
        ),
    ] {
        field(&tree, &format!("{x}.{name}"), start, end, value);
    }
    for (name, start, end, value) in [
        ("lcr_tlayer_map", 288, 292, UInt(15)),
        ("atlas.lcr_layer_atlas_segment_id", 292, 300, UInt(5)),
        ("lcr_auxiliary_type", 324, 332, UInt(1)),
        ("lcr_view_id", 340, 348, UInt(73)),
        ("lcr_dependent_layer_map", 348, 355, UInt(1)),
        ("lcr_same_sh_max_resolution_flag", 355, 356, Bool(false)),
        ("resolution.lcr_max_expected_width", 356, 369, UInt(64)),
        ("resolution.lcr_max_expected_height", 369, 380, UInt(48)),
    ] {
        field(
            &tree,
            &format!("{x}.lcr_embedded_layer_info.embedded_layer[7].{name}"),
            start,
            end,
            value,
        );
    }
    field(
        &tree,
        "trailing_bits.obu_extension_flag",
        512,
        513,
        Bool(false),
    );
    field(
        &tree,
        "trailing_bits.trailing_one_bit",
        513,
        514,
        Bool(true),
    );
}

#[test]
fn truncation_never_borrows_bytes_from_the_next_layer_or_obu() {
    for input in [AVM_LOCAL, AVM_GLOBAL, AVM_ATLAS] {
        for n in 0..input.len() {
            let plain = Av2Obu::decode_exact(&input[..n]).unwrap_err();
            let inspected = Av2Obu::inspect_slice(&input[..n]);
            assert_eq!(inspected.parsed.unwrap_err().to_string(), plain.to_string());
            assert!(
                inspected
                    .tree
                    .nodes
                    .iter()
                    .any(|n| n.status == NodeStatus::Truncated)
            );
        }
        for n in 1..input.len() - 1 {
            let mut raw = input[..=n].to_vec();
            raw[0] = n as u8;
            let plain = Av2Obu::decode_exact(raw.as_slice()).unwrap_err();
            let (report, suffix) =
                Av2Obu::inspect_prefix(Bytes::from([&raw[..], AVM_GLOBAL].concat()));
            assert_eq!(suffix.as_ref(), AVM_GLOBAL);
            assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        }
    }
    let mut short = AVM_GLOBAL.to_vec();
    short[16] = 1;
    let inspected = Av2Obu::inspect_slice(&short);
    let plain = Av2Obu::decode_exact(short.as_slice()).unwrap_err();
    assert_eq!(inspected.parsed.unwrap_err().to_string(), plain.to_string());
    assert!(
        inspected
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "lcr_max_pic_width"
                && n.status == NodeStatus::Truncated
                && n.span.end.to_wire_bits() <= 18 * 8)
    );
    assert!(
        !inspected
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "lcr_max_pic_height")
    );
    short[16] = 120;
    assert!(
        Av2Obu::inspect_slice(&short)
            .tree
            .nodes
            .iter()
            .any(|n| n.status == NodeStatus::Truncated)
    );
}

#[test]
fn forbidden_codes_and_unaligned_or_overflowing_payloads_pin_the_offending_bits() {
    for (source, at, value, name, start) in [
        (AVM_LOCAL, 2, 0x20, "lcr_local_id", 19),
        (GLOBAL, 3, 0, "lcr_global_config_record_id", 24),
        (GLOBAL, 7, 0, "lcr_xlayer_map", 27),
        (AVM_GLOBAL, 13, 0xa0, "lcr_max_mlayer_count", 107),
        (AVM_GLOBAL, 16, 0, "lcr_data_size", 128),
        (AVM_GLOBAL, 17, 0xf8, "lcr_max_pic_width", 140),
        (AVM_GLOBAL, 21, 0xdd, "lcr_bit_depth_idc", 170),
        (AVM_GLOBAL, 28, 0xc0, "zero_bit", 225),
        (AVM_GLOBAL, 35, 0x2c, "zero_bit", 285),
        (AVM_GLOBAL, 64, 0xc0, "obu_extension_flag", 512),
        (AVM_GLOBAL, 64, 0, "trailing_one_bit", 513),
        (AVM_GLOBAL, 64, 0x41, "trailing_zero_bit", 519),
    ] {
        let mut raw = source.to_vec();
        raw[at] = value;
        let plain = Av2Obu::decode_exact(raw.as_slice()).unwrap_err();
        let (report, suffix) = Av2Obu::inspect_prefix(Bytes::from([&raw[..], AVM_LOCAL].concat()));
        assert_eq!(suffix.as_ref(), AVM_LOCAL);
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        let bad = report
            .tree
            .nodes
            .iter()
            .find(|node| node.name() == name && node.status == NodeStatus::Invalid)
            .unwrap_or_else(|| panic!("missing {name} for {plain}"));
        assert_eq!(bad.span.start, BitPos::from_total_bits(0, start), "{name}");
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == bad.id && d.span == bad.span)
        );
    }
    let mut raw = AVM_GLOBAL.to_vec();
    raw[16..21].copy_from_slice(&[0x80, 0x80, 0x80, 0x80, 0x10]);
    assert!(matches!(
        Av2Obu::decode_exact(raw.as_slice()),
        Err(Av2CodecError::InvalidField {
            field: "lcr_data_size",
            value: 0x1_0000_0000
        })
    ));
    raw[16..24].fill(0x80);
    assert!(Av2Obu::decode_exact(raw.as_slice()).is_err());
    let mut nonminimal = AVM_GLOBAL.to_vec();
    nonminimal.splice(16..17, [0xaa, 0]);
    nonminimal[0] += 1;
    let Record::Global(g) = record(&nonminimal) else {
        panic!()
    };
    assert_eq!(g.payload(0).unwrap().lcr_remaining_payload_bit, 46..57);
}

#[test]
fn reserved_extensions_are_preserved_and_separate_from_writer_conformance() {
    let mut raw = AVM_GLOBAL.to_vec();
    raw[48..59].fill(0xff);
    record(&raw).validate_conformance().unwrap();
    // The dependency flag is reserved, but still changes the number of
    // dependency bits read for the second layer, whose actual ID is three.
    let dependent = [14, 0xc0, 31, 0x20, 0, 0, 2, 0x4c, 0, 0, 1, 0, 1, 0x20, 0x40];
    let lcr = record(&dependent);
    let Record::Global(g) = &lcr else { panic!() };
    assert_eq!(g.payload(3).unwrap().lcr_num_dependent_xlayer_map, 1);
    assert!(lcr.validate_conformance().is_err());
    for (source, at, mask) in [
        (GLOBAL, 9, 1),
        (GLOBAL, 9, 0x20),
        (AVM_LOCAL, 3, 1),
        (AVM_LOCAL, 3, 0x20),
        (AVM_ATLAS, 5, 1),
        (AVM_GLOBAL, 10, 0x80),
        (AVM_GLOBAL, 11, 4),
    ] {
        let mut raw = source.to_vec();
        raw[at] ^= mask;
        assert!(record(&raw).validate_conformance().is_err());
    }
    for code in 0..=255 {
        let aux = Auxiliary::from(code);
        assert_eq!(aux.as_u8(), code);
        assert_eq!(
            matches!(aux, Auxiliary::Unspecified(_)),
            (128..=159).contains(&code)
        );
        assert_eq!(
            matches!(aux, Auxiliary::Reserved(_)),
            matches!(code, 4..=127 | 160..=255)
        );
        assert_eq!(Rendering::try_from(code).unwrap().as_u8(), code);
        assert_eq!(Av2LcrLayerType::try_from(code).unwrap().as_u8(), code);
        assert_eq!(Av2LcrViewType::try_from(code).unwrap().as_u8(), code);
    }
    for code in [3u8, 4, 127, 128, 159, 160, 255] {
        let mut raw = AVM_GLOBAL.to_vec();
        raw[40] = 0x10 | (code >> 4);
        raw[41] = code << 4;
        let record = record(&raw);
        assert_eq!(
            record.validate_conformance().is_ok(),
            matches!(code, 0..=3 | 128..=159)
        );
    }
}

#[test]
fn selected_profile_picture_layer_maps_and_frame_limits_are_enforced() {
    let record = record(AVM_GLOBAL);
    let obu = Av2Obu::decode_exact(AVM_SEQUENCE).unwrap();
    let mut seq = obu.sequence_syntax().unwrap().clone();
    assert!(record.validate_sequence(0, &seq).is_err());
    seq.prefix.cropping_window = Some(Av2CroppingWindow {
        seq_cropping_win_left_offset: 1,
        seq_cropping_win_right_offset: 2,
        seq_cropping_win_top_offset: 3,
        seq_cropping_win_bottom_offset: 4,
    });
    seq.prefix.max_mlayer_id = 7;
    seq.prefix.seq_max_mlayer_cnt_minus_1 = 1;
    seq.prefix.max_tlayer_id = 3;
    // With inferred dependencies, layer 7 depends on every lower layer.
    assert!(record.validate_sequence(0, &seq).is_err());
    seq.mlayer_dependency_map = Some(vec![1, 2, 4, 8, 16, 32, 64, 0x81]);
    record.validate_sequence(0, &seq).unwrap();
    let mut bad = seq.clone();
    bad.prefix.seq_level_idx = Av2Level::Level51;
    assert!(record.validate_sequence(0, &bad).is_err());
    bad = seq.clone();
    bad.prefix
        .cropping_window
        .as_mut()
        .unwrap()
        .seq_cropping_win_right_offset = 3;
    assert!(record.validate_sequence(0, &bad).is_err());
    bad = seq.clone();
    bad.prefix.chroma_format_idc = Av2ChromaFormat::Monochrome;
    assert!(record.validate_sequence(0, &bad).is_err());
    bad = seq.clone();
    bad.prefix.seq_max_mlayer_cnt_minus_1 = 2;
    assert!(record.validate_sequence(0, &bad).is_err());
    let header = |m, t| Av2ObuHeader::try_new(Kind::RegularTileGroup, t, Some((m, 0))).unwrap();
    record.validate_frame(header(7, 3), 64, 48).unwrap();
    assert!(record.validate_frame(header(7, 3), 65, 48).is_err());
    assert!(record.validate_frame(header(7, 3), 64, 49).is_err());
    assert!(record.validate_frame(header(1, 0), 64, 48).is_err());
    assert!(record.validate_frame(header(0, 1), 64, 48).is_err());
    let mut raw = AVM_GLOBAL.to_vec();
    raw[36] = 0x80;
    let temporal = decoded(&raw);
    temporal
        .layer_configuration_record()
        .unwrap()
        .validate_sequence(0, &seq)
        .unwrap_err();
    seq.tlayer_dependency_map = vec![vec![1, 2, 4, 8]];
    temporal
        .layer_configuration_record()
        .unwrap()
        .validate_sequence(0, &seq)
        .unwrap();
}

#[test]
fn msdo_alignment_uses_extended_layer_ids_and_aggregate_limits() {
    let raw = [
        16, 0xc0, 31, 0x20, 0, 0, 0, 0xf0, 2, 0, 8, 0x91, 0, 4, 0x21, 0x24, 0x40,
    ];
    let Record::Global(g) = record(&raw) else {
        panic!()
    };
    let msdo = [0x08, 0x50, 0x04, 0x24, 0x40, 0x00, 0x02, 0x42, 0x70];
    let obu = Av2Obu::decode_exact(&msdo[..]).unwrap();
    let mut msdo = obu.msdo().unwrap().clone();
    g.validate_msdo(&msdo).unwrap();
    msdo.sub_streams.reverse();
    g.validate_msdo(&msdo).unwrap();
    msdo.sub_streams[0].sub_stream_max_tier = false;
    assert!(g.validate_msdo(&msdo).is_err());
    msdo.sub_streams[0].sub_stream_max_tier = true;
    msdo.sub_streams[0].sub_xlayer_id = 0;
    assert!(g.validate_msdo(&msdo).is_err());
    msdo = obu.msdo().unwrap().clone();
    msdo.multistream_doh_constraint_flag = false;
    assert!(g.validate_msdo(&msdo).is_err());
    msdo.multistream_doh_constraint_flag = true;
    msdo.multistream_level_idx = Av2Level::Level41;
    assert!(g.validate_msdo(&msdo).is_err());
    msdo.multistream_level_idx = Av2Level::Level40;
    msdo.multistream_profile_idc = Av2Profile::Main422Ip1;
    assert!(g.validate_msdo(&msdo).is_err());
}

#[test]
fn waiting_does_not_admit_an_unannounced_x_or_replace_a_parameter_source() {
    use codec_av2::assembly::{Av2DecodeStep, Av2RandomAccess};

    for globals in [vec![TWO_LAYERS], vec![MSDO, TWO_LAYERS]] {
        let mut external = obus(&globals);
        let sequence = 2000 + globals.iter().map(|r| r.len()).sum::<usize>();
        external.extend(obus(&[AVM_SEQUENCE]));
        external.push(in_layer(1, AVM_SEQUENCE));
        let mut assembler = Av2TemporalAssembler::for_random_access();
        assembler
            .install_external_parameters(2000, &external)
            .unwrap();

        // Even a known SH is insufficient evidence for the X1 inter frame.
        // Neither the repeated SH nor its local prefix becomes active.
        let mut first = obus(&[AVM_KEY]);
        first.extend([in_layer(1, AVM_SEQUENCE), in_layer(1, AVM_INTER)]);
        let start = assembler.assemble_external_unit(90, first).unwrap();
        assert_eq!(start.waiting_xlayers(), 1 << 1);
        assert_eq!(start.decode_step(), Av2DecodeStep::Restart);
        assert_eq!(start.random_access(), Av2RandomAccess::RequiresContext);
        assert_eq!(start.frames().len(), 1);
        assert_eq!(start.frames()[0].config().sequence_offset(), sequence);
        assert_eq!(start.obus()[1].offset, 90 + AVM_KEY.len());
        assert!(
            !assembler
                .parameter_offsets()
                .any(|p| p == start.obus()[1].offset)
        );

        let wait = assembler
            .assemble_external_unit(500, vec![in_layer(1, AVM_INTER)])
            .unwrap();
        assert!(wait.frames().is_empty());
        let next = assembler
            .assemble_external_unit(600, vec![in_layer(1, AVM_KEY)])
            .unwrap();
        assert!(next.follows(&start.position()));
        assert_eq!(next.decode_step(), Av2DecodeStep::Continue);
        assert_eq!(
            next.frames()[0].config().sequence_offset(),
            sequence + AVM_SEQUENCE.len()
        );
        assert!(next.frames()[0].config().sequence_is_external());

        let bad = assembler.assemble_external_unit(700, vec![in_layer(2, AVM_INTER)]);
        assert!(
            matches!(
                bad,
                Err(Av2CodecError::Assembly {
                    offset: 700,
                    problem: Problem::LayerDependency
                })
            ),
            "{bad:?}"
        );
        // No stream remains started after a failed TU. External declarations
        // and the random access choice survive, but no prior pixels do.
        let wait = assembler
            .assemble_external_unit(800, obus(&[AVM_INTER]))
            .unwrap();
        assert_eq!(wait.waiting_xlayers(), 1);
        let mut both = obus(&[AVM_KEY]);
        both.push(in_layer(1, AVM_KEY));
        let restart = assembler.assemble_external_unit(900, both).unwrap();
        assert!(restart.is_closed_random_access());
        assert_eq!(restart.waiting_xlayers(), 0);
        assert!(!restart.follows(&next.position()));
    }
}

#[test]
fn a_single_stream_cut_keeps_missing_reference_and_sequence_evidence() {
    let mut asm = Av2TemporalAssembler::for_random_access();
    assert!(matches!(
        asm.assemble_external_unit(9, obus(&[AVM_INTER])),
        Err(Av2CodecError::Assembly {
            offset: 9,
            problem: Problem::MissingSequence(_),
            ..
        })
    ));
    let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    let unit = asm
        .assemble_external_unit(500, obus(&[&ivf[46..68], &ivf[532..]]))
        .unwrap();
    assert_eq!(unit.waiting_xlayers(), 0);
    assert_eq!(unit.frames().len(), 1);
    assert!(unit.frames()[0].info().missing_reference_history());
    assert!(!unit.is_closed_random_access());
}

#[test]
fn an_active_single_layer_record_does_not_end_diagnostic_replay() {
    let mut asm = Av2TemporalAssembler::for_random_access();
    let first = asm
        .assemble_external_unit(20, obus(&[GLOBAL, AVM_LOCAL, AVM_SEQUENCE, AVM_INTER]))
        .unwrap();
    assert!(first.frames()[0].info().missing_reference_history());
    let second = asm.assemble_external_unit(200, obus(&[AVM_INTER])).unwrap();
    assert!(second.follows(&first.position()));
    assert_eq!(second.waiting_xlayers(), 0);
    assert_eq!(second.frames().len(), 1);
}

#[test]
fn a_diagnostic_picture_is_not_a_started_stream_when_the_first_access_point_arrives() {
    use codec_av2::assembly::{Av2DecodeStep, Av2RandomAccess};
    let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    for x in [0, 1] {
        for msdo in [false, true] {
            let mut asm = Av2TemporalAssembler::for_random_access();
            // The unused global record does not turn a single X into two.
            let first = asm
                .assemble_external_unit(
                    50,
                    vec![
                        Av2Obu::decode_exact(TWO_LAYERS).unwrap(),
                        in_layer(x, &ivf[46..68]),
                        in_layer(x, &ivf[532..]),
                    ],
                )
                .unwrap();
            assert_eq!(first.frames().len(), 1);
            assert!(first.frames()[0].info().missing_reference_history());
            let mut partial = if msdo { obus(&[MSDO]) } else { Vec::new() };
            partial.extend(obus(&[TWO_LAYERS, AVM_INTER]));
            partial.extend([in_layer(1, AVM_SEQUENCE), in_layer(1, AVM_KEY)]);
            let next = asm.assemble_external_unit(1000, partial).unwrap();
            assert_eq!(next.waiting_xlayers(), 1);
            assert_eq!(next.frames().len(), 1);
            assert_eq!(next.frames()[0].header().xlayer_id(), 1);
            assert!(!next.follows(&first.position()));
            assert_eq!(next.random_access(), Av2RandomAccess::RequiresContext);
            assert_eq!(next.decode_step(), Av2DecodeStep::Restart);
        }
    }
}

#[test]
fn a_waiting_unit_keeps_global_signalling_and_strict_order() {
    let waiting = || {
        let mut records = obus(&[MSDO]);
        records.push(in_layer(1, AVM_INTER));
        records
    };
    assert!(
        Av2TemporalAssembler::default()
            .assemble_external_unit(5, waiting())
            .is_err()
    );
    let mut asm = Av2TemporalAssembler::for_random_access();
    let prefix = asm.assemble_external_unit(5, waiting()).unwrap();
    assert!(prefix.frames().is_empty());
    assert_eq!(prefix.waiting_xlayers(), 1 << 1);
    assert!(asm.parameter_offsets().any(|offset| offset == 5));
    let first = asm
        .assemble_external_unit(50, obus(&[MSDO, TWO_LAYERS, AVM_SEQUENCE, AVM_KEY]))
        .unwrap();
    assert_eq!(
        first.decode_step(),
        codec_av2::assembly::Av2DecodeStep::Restart
    );
    assert!(!first.follows(&prefix.position()));
    assert!(
        asm.assemble_external_unit(600, waiting())
            .unwrap()
            .frames()
            .is_empty()
    );
    let next = asm.assemble_external_unit(800, obus(&[AVM_INTER])).unwrap();
    assert_eq!(
        next.frames()[0]
            .layer_selection()
            .unwrap()
            .msdo()
            .unwrap()
            .offset(),
        600
    );
    assert!(next.follows(&first.position()));

    let mut bad = waiting();
    bad.swap(0, 1);
    let offset = 1100 + bad[0].encoded_len();
    assert!(
        matches!(asm.assemble_external_unit(1100,bad),Err(Av2CodecError::Assembly {offset: at,problem:Problem::ObuOrder}) if at == offset)
    );
    asm.reset();
    let mut unknown = obus(&[MSDO, TWO_LAYERS, AVM_KEY]);
    unknown.push(in_layer(1, AVM_INTER));
    assert!(matches!(
        asm.assemble_external_unit(900, unknown),
        Err(Av2CodecError::Assembly {
            problem: Problem::MissingSequence(_),
            ..
        })
    ));
    let mut wrong_order = vec![in_layer(1, AVM_INTER)];
    wrong_order.extend(obus(&[AVM_INTER]));
    assert!(matches!(
        asm.assemble_external_unit(1200, wrong_order),
        Err(Av2CodecError::Assembly {
            problem: Problem::ObuOrder,
            ..
        })
    ));
}
