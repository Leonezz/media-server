use super::*;
use codec_av2::{
    decode::check_unit,
    frame::{Av2FrameContext, Av2FrameInfo, Av2ReferenceSources, Av2ReferenceState},
    seq::Av2Profile,
};
use wire_codec::{BitHit, BitPos, SyntaxValue, WireEncode, WireInspectWith};

// Both sequences advertise T0 and T1. The second spells out both T1
// dependencies. Frame and sequence bytes below are source syntax,
// independently decoded by AVM 1.0.0 with the same three visible images.
const DEFAULT: [u8; 23] = [
    0x16, 0x04, 0x80, 0x0a, 0x04, 0x19, 0xbf, 0xdf, 0x54, 0x20, 0xf1, 0x77, 0x34, 0x98, 0xc5, 0x95,
    0x8b, 0xf7, 0xa6, 0xe6, 0x8a, 0xd0, 0x80,
];
const EXPLICIT: [u8; 23] = [
    0x16, 0x04, 0x80, 0x0a, 0x04, 0x19, 0xbf, 0xdf, 0x55, 0xc8, 0x3c, 0x5d, 0xcd, 0x26, 0x31, 0x65,
    0x62, 0xfd, 0xe9, 0xb9, 0xa2, 0xb4, 0x20,
];

const SVT_HASH: &str = "690eb0e77a4fa7811711cec21bac9980a44bec70eb4724a131598876d8055ba0";
const DISTANT_HASH: &str = "5c43c80ab4b80e537405460b43d65a4466da952847715a6b94fbf064a3b0578b";
const MOTION_HASH: &str = "9ef3b4ed2af955077d2014e9ae12b0e4323a04658f7a8065a491f0847ed2d0ae";
const MOTION_FUTURE: &[u8] = &[
    0xe7, 0x01, 0x1d, 0xf4, 0x08, 0x94, 0x67, 0x80, 0x28, 0x85, 0x00, 0xe7, 0xa1, 0xb2, 0x80,
];
const MOTION_CURRENT: [u8; 18] = [
    0x18, 0x1d, 0xf8, 0x09, 0x8e, 0x33, 0xc0, 0xf0, 0x51, 0x04, 0x01, 0x8d, 0x80, 0x00, 0x40, 0x00,
    0x00, 0x00,
];

fn stream(seq: [u8; 23], future: u8, current: u8) -> Vec<u8> {
    let mut ivf = IVF.to_vec();
    ivf.splice(46..68, seq);
    ivf[32..36].copy_from_slice(&243u32.to_le_bytes());
    ivf[303] |= future;
    ivf[534] |= current;
    ivf
}

fn verify(units: &[Av2TemporalUnit]) {
    verify_hash(units, SVT_HASH);
}

fn verify_hash(units: &[Av2TemporalUnit], expected: &str) {
    assert_eq!(units.len(), 3);
    for unit in units {
        check_unit(unit).unwrap();
    }
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let mut pictures = decode_mode(units, mode);
        assert_eq!(
            pictures.iter().map(Picture::order_hint).collect::<Vec<_>>(),
            [Some(0), Some(2), Some(1)]
        );
        pictures.sort_by_key(Picture::order_hint);
        assert_eq!(pixel_hash(&pictures), expected);
    }
}

// Repack the original seven-bit field in these single-OBU pictures. Each
// offset is relative to the source payload, independent of the projection.
pub(super) fn hint_units(
    original: &[Av2TemporalUnit],
    width: u8,
    orders: &[i32],
    offsets: &[usize],
    (seq_byte, shift): (usize, u8),
) -> Vec<Av2TemporalUnit> {
    use wire_codec::{BitRead, BitWrite, MsbBitReader, MsbBitWriter};

    let mut raw = Vec::new();
    assert_eq!(original.len(), orders.len());
    assert_eq!(original.len(), offsets.len());
    for ((unit, &order), &start) in original.iter().zip(orders).zip(offsets) {
        raw.extend_from_slice(&IVF[44..46]); // one explicit TD per picture
        let [frame] = unit.frames() else { panic!() };
        for record in &unit.obus()[..frame.obu_range().start] {
            if record.obu.sequence_header().is_some() {
                let mut seq = record.obu.encode_to_vec().unwrap();
                assert_eq!((seq[seq_byte] >> shift) & 15, 6);
                seq[seq_byte] = (seq[seq_byte] & !(15 << shift)) | ((width - 1) << shift);
                raw.extend_from_slice(&seq);
            }
        }
        let source = &unit.obus()[frame.obu_range().start].obu;
        let end = frame.info().header_bits().unwrap() as usize + 1;
        let mut reader = MsbBitReader::new(source.payload());
        let mut bits = MsbBitWriter::new();
        for _ in 0..start {
            bits.write_bit(reader.read_bit().unwrap());
        }
        assert_eq!(
            reader.read_bits(7).unwrap(),
            u64::from(frame.info().order_hint.unwrap())
        );
        let coded = u64::try_from(order).unwrap() & ((1 << width) - 1);
        bits.write_bits(width.into(), coded).unwrap();
        for _ in start + 7..end {
            bits.write_bit(reader.read_bit().unwrap());
        }
        let mut payload = bits.into_vec();
        // Preserve the complete tile group, including any size fields.
        // A TIP output ends after the aligned header.
        let start = end.div_ceil(8);
        assert_eq!(
            frame.info().tile_groups.is_empty(),
            start == source.payload().len()
        );
        payload.extend_from_slice(&source.payload()[start..]);
        let obu = Av2Obu::try_new(source.header(), payload.into()).unwrap();
        raw.extend_from_slice(&obu.encode_to_vec().unwrap());
    }
    let units = assemble(&raw, &[(0, raw.len())]);
    let encoded = units
        .iter()
        .flat_map(|u| u.obus())
        .flat_map(|r| r.obu.encode_to_vec().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(encoded, raw);
    units
}

#[derive(Clone, Copy)]
enum HintSource {
    T0,
    T1,
    Motion,
}

fn svt_hints(source: HintSource, width: u8, orders: [i32; 3]) -> Vec<Av2TemporalUnit> {
    let (units, shift) = match source {
        HintSource::T0 => (assemble(IVF, &[(44, 286), (298, 551)]), 4),
        HintSource::T1 => (
            assemble(&stream(DEFAULT, 1, 1), &[(44, 287), (299, 552)]),
            3,
        ),
        HintSource::Motion => {
            let mut seq = DEFAULT;
            seq[16] |= 4;
            let mut ivf = stream(seq, 1, 1);
            ivf.splice(533..545, MOTION_CURRENT);
            ivf.splice(301..313, MOTION_FUTURE.iter().copied());
            (assemble(&ivf, &[(44, 287), (299, ivf.len())]), 3)
        }
    };
    hint_units(&units, width, &orders, &[8, 7, 6], (12, shift))
}

// The first T1 case used to silently change 9,425 visible bytes. At
// width 2, both +2 and -2 were treated as -2 by the backend.
const HINT_CASES: &[(HintSource, u8, [i32; 3], &str)] = {
    use HintSource::*;
    &[
        (T1, 2, [0, 2, 1], SVT_HASH),
        (T0, 2, [0, 2, 1], SVT_HASH),
        (T1, 2, [3, 5, 4], SVT_HASH),
        (T1, 7, [0, 66, 64], DISTANT_HASH),
        (T1, 8, [0, 66, 64], DISTANT_HASH),
        (T0, 7, [0, 127, 64], DISTANT_HASH),
        (T1, 8, [0, 128, 64], SVT_HASH),
        (T1, 8, [0, 129, 64], SVT_HASH),
        (T1, 8, [255, 257, 256], SVT_HASH),
        (T1, 15, [0, 510, 255], SVT_HASH),
        (
            Motion,
            15,
            [0, 510, 255],
            "ae93315a1a072244520df87d171df9e22d7943c98be35bd7d5ff8b50c1fbf6b2",
        ),
        (T1, 9, [256, 258, 257], SVT_HASH),
        (T1, 16, [65535, 65537, 65536], SVT_HASH),
        (Motion, 2, [0, 2, 1], MOTION_HASH),
        (Motion, 16, [65535, 65537, 65536], MOTION_HASH),
    ]
};

#[test]
fn expanded_distances_preserve_coded_hints_wire_positions_and_pixels() {
    for &(source, width, orders, hash) in HINT_CASES {
        let units = svt_hints(source, width, orders);
        let mut refs = Av2ReferenceSources::default();
        let mut pictures = decode(&units);
        assert_eq!(pictures.len(), 3);
        for (i, (unit, start)) in units.iter().zip([8, 7, 6]).enumerate() {
            check_unit(unit).unwrap();
            let frame = &unit.frames()[0];
            let syntax = &frame.config().syntax().sequence_inter_config;
            assert_eq!(syntax.order_hint_bits_minus_1, Some(width - 1));
            let coded = u16::try_from(orders[i] & ((1 << width) - 1)).unwrap();
            assert_eq!(frame.info().display_order_hint(), Some(orders[i]));
            assert_eq!(frame.info().order_hint, Some(coded));
            assert_eq!(pictures[i].order_hint(), Some(coded));
            let snapshot = refs.snapshot();
            let state = snapshot.restore();
            let report = Av2FrameInfo::inspect_bytes_with(
                unit.obus()[frame.obu_range().start].obu.payload().clone(),
                Av2FrameContext {
                    header: frame.header(),
                    sequence: frame.config().sequence(),
                    multi_frame: frame.config().multi_frame(),
                    references: Some(&state),
                    first_picture_in_tu: true,
                },
            );
            assert_eq!(&report.parsed.unwrap(), frame.info());
            assert!(report.tree.diagnostics.is_empty());
            assert!(!report.tree.output_budget_exhausted);
            let field = report
                .tree
                .find_by_path("frame_header_info.order_hint")
                .unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(coded.into()));
            assert_eq!(field.span.start, BitPos::from_total_bits(0, start));
            assert_eq!(
                field.span.end,
                BitPos::from_total_bits(0, start + usize::from(width))
            );
            assert_eq!(
                report.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
            refs.observe(frame, true, i).unwrap();
        }
        pictures.swap(1, 2); // presentation order, including after source wrap
        assert_eq!(pixel_hash(&pictures), hash);
    }
}

#[test]
fn bridge_keeps_its_inherited_order_and_never_submits_a_synthetic_hint() {
    use wire_codec::ByteReader;

    // Resize the T0 key in slot 0 from 128x96 to 64x48, then show the
    // replacement with explicit SEF hint 1. AVM 1.0.0 gives the same
    // two images for all five sequences, including T1 -> T0.
    for (seq, layer) in [
        (&IVF[46..68], 0),
        (&DEFAULT[..], 0),
        (&DEFAULT[..], 1),
        (&EXPLICIT[..], 0),
        (&EXPLICIT[..], 1),
    ] {
        let raw = [
            &IVF[44..46],
            seq,
            &IVF[68..286],
            &[1, 8],
            &[4, 0x4c | layer, 0x83, 0xf5, 0xf0],
            &[3, 0x30 | layer, 0xc0, 0x0c],
        ]
        .concat();
        let units = assemble(&raw, &[(0, raw.len())]);
        let frame = &units[1].frames()[0];
        assert_eq!(frame.header().tlayer_id(), layer);
        assert_eq!(frame.info().order_hint, None);
        assert_eq!(frame.info().display_order_hint(), Some(0));
        assert_eq!(units[1].frames()[1].info().sef_order_hint, Some(1));
        check_unit(&units[1]).unwrap();
        let pictures = decode(&units);
        assert_eq!(pictures.len(), 2);
        assert_eq!(pictures[1].order_hint(), None);
        assert_eq!(pictures[1].size(), (64, 48));
        assert_eq!(
            pixel_hash(&pictures),
            "bc6b23d011a6e1d5a6952b8d7419148041ea411107cac10d4460036c1977792e"
        );

        let mut refs = Av2ReferenceSources::default();
        refs.observe(&units[0].frames()[0], true, ()).unwrap();
        let state = refs.snapshot().restore();
        let record = &units[1].obus()[frame.obu_range().start];
        assert_eq!(record.offset, raw.len() - 9);
        assert_eq!(
            record.obu.encode_to_vec().unwrap(),
            raw[record.offset..record.offset + 5]
        );
        for (index, references) in [(0, Some(&state)), (0, None), (1, Some(&state))] {
            let mut payload = record.obu.payload().to_vec();
            payload[0] |= index << 4; // slot 1 is known empty after the CLK
            let ctx = Av2FrameContext {
                header: frame.header(),
                sequence: frame.config().sequence(),
                multi_frame: frame.config().multi_frame(),
                references,
                first_picture_in_tu: true,
            };
            let bytes = bytes::Bytes::from(payload);
            let mut plain = ByteReader::new(bytes.clone());
            let result = Av2FrameInfo::decode_wire_with(&mut plain, ctx);
            let (report, rest) = Av2FrameInfo::inspect_prefix_with(bytes, ctx);
            assert_eq!(plain.remaining(), rest.len());
            assert_eq!(
                result.as_ref().map_err(ToString::to_string),
                report.parsed.as_ref().map_err(ToString::to_string)
            );
            let node = report
                .tree
                .find_by_path("frame_header_info.bridge_frame_ref_idx")
                .unwrap();
            assert_eq!(node.span.start, BitPos::from_total_bits(0, 1));
            assert_eq!(node.span.end, BitPos::from_total_bits(0, 4));
            assert_eq!(node.value, SyntaxValue::UInt(index.into()));
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert!(
                report
                    .tree
                    .find_by_path("frame_header_info.order_hint")
                    .is_none()
            );
            if index == 1 {
                assert!(report.parsed.is_err());
                assert!(
                    report
                        .tree
                        .diagnostics
                        .iter()
                        .any(|d| d.node_id == node.id && d.span == node.span)
                );
            } else if references.is_none() {
                let unresolved = report.parsed.unwrap();
                assert!(unresolved.missing_reference_history());
                assert_eq!(unresolved.display_order_hint(), None);
            } else {
                assert_eq!(&report.parsed.unwrap(), frame.info());
                assert!(report.tree.diagnostics.is_empty());
            }
        }
    }
}

#[test]
fn t1_bridge_keeps_the_implicit_producer_distinct_from_its_replacement() {
    use codec_av2::frame::{Av2FrameSources, Av2Output};

    for seq in [DEFAULT, EXPLICIT] {
        let mut ivf = stream(seq, 1, 1);
        // The second T1 picture refreshed slot 4. Read the earlier T1
        // picture in slot 1, replace it and request an explicit SEF at 3.
        ivf.extend_from_slice(&[1, 8, 4, 0x4d, 0x93, 0xf5, 0xf0, 3, 0x31, 0xc8, 0x1c]);
        let units = assemble(&ivf, &[(44, 287), (299, ivf.len())]);
        let mut refs = Av2ReferenceSources::default();
        for (id, unit) in units[..3].iter().enumerate() {
            refs.observe(&unit.frames()[0], true, id).unwrap();
        }
        assert_eq!(units[1].frames()[0].output(), Av2Output::Implicit);
        let [bridge, sef] = units[3].frames() else {
            panic!()
        };
        assert_eq!(bridge.header().tlayer_id(), 1);
        assert_eq!(bridge.info().display_order_hint(), Some(2));
        assert_eq!(bridge.info().order_hint, None);
        assert_eq!(
            refs.observe(bridge, true, 3),
            Some(Av2FrameSources::References(vec![Some(1)]))
        );
        assert_eq!(
            refs.observe(sef, false, 4),
            Some(Av2FrameSources::ShowExisting(3))
        );
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let mut pictures = decode_mode(&units, mode);
            assert_eq!(pictures.len(), 4);
            assert_eq!(pictures[3].order_hint(), None);
            pictures.swap(1, 2);
            // AVM 1.0.0 outputs 3 x 128x96 followed by 64x48.
            assert_eq!(
                pixel_hash(&pictures),
                "e8f0bf7d0902e599970956031ee29d1fd08648d3268958337cd14b28ef9496e4"
            );
        }
    }
}

#[test]
fn consecutive_past_only_tip_outputs_match_avm() {
    // AVM v1.0.0 rawvideo. Each stream ends in four TIP outputs.
    for (bytes, expected) in [
        (
            &include_bytes!("../data/avm-tip-past-mono.obu")[..],
            "476736d720adcaa14f8de727a663b3e95c57635b97b970d38edaacdc64e4a621",
        ),
        (
            &include_bytes!("../data/avm-tip-past.obu")[..],
            "18f71205f02228e2c1f4176ed49bbe9b8a0a857242903c76cbaeb992848f44a4",
        ),
        (
            &include_bytes!("../data/avm-tip-explicit-q.obu")[..],
            "03cdae3090a13cc6f9d8c3cad957038869f1060006a10d186e6b79834b9f76c8",
        ),
    ] {
        let units = assemble(bytes, &[(0, bytes.len())]);
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let pictures = decode_mode(&units, mode);
            assert_eq!(pictures.len(), 6);
            let mut digest = Sha256::new();
            for (i, picture) in pictures.iter().enumerate() {
                assert_eq!(picture.order_hint(), Some(i as u16));
                digest.update(grain::visible_bytes(picture));
            }
            assert_eq!(format!("{:x}", digest.finalize()), expected);
        }
        let original: Vec<_> = units
            .iter()
            .flat_map(|unit| unit.obus())
            .flat_map(|r| r.obu.encode_to_vec().unwrap())
            .collect();
        assert_eq!(original, bytes);
    }
}

fn coincident_tips() -> [(Vec<u8>, &'static str); 4] {
    let mono = include_bytes!("../data/avm-tip-past-mono.obu");
    let mut implicit = mono[..78].to_vec();
    implicit.extend_from_slice(&[
        6, 0x38, 0xc0, 0x25, 0x60, 0x1e, 0x50, 5, 0x38, 0xe0, 0x4b, 0xcd, 0x40,
    ]);
    // Explicit map on the next TIP: [2, 3, 0] and [3, 2, 0] have the same
    // hints [2, 2, 0]. §7.9.1 swaps the two tied positions when sorting.
    let tied = |map| {
        let mut bytes = mono[..64].to_vec();
        bytes[17] |= 0x80; // explicit_ref_frame_map
        bytes.extend_from_slice(&[
            1, 8, 9, 0x1c, 0xf8, 9, 0x2e, 0xa3, 0, 0x18, 0x45, 0xe8, 1, 8, 6, 0x38, 0xc0, 0x25,
            0x30, 0x0f, 0x28, 6, 0x38, 0xe0, 0x4b, 0xb2, 0x86, 0x6a, 1, 8, 6, 0x38, 0xe0, 0x65,
            map, 0x33, 0x50,
        ]);
        bytes
    };
    // Three more two-layer units. The M1 inter at hint 3 uses the M1 TIP
    // at hint 2, including the state retained by its slot refresh.
    let mut layers = include_bytes!("../data/avm-mlayer-tip.obu").to_vec();
    layers.extend_from_slice(&[
        1, 8, 0x15, 0x1c, 0xf8, 0x19, 0x7c, 0x9b, 0x48, 0x7c, 0, 0xc0, 0xc3, 0xc9, 0x90, 0x44,
        0x80, 0x6e, 0xd7, 6, 0xca, 0xd7, 0x4f, 0xa0, 0x0b, 0x9c, 0x20, 0xf8, 0x19, 0x9c, 0x90,
        0xd2, 0x1f, 0, 0x30, 0x77, 1, 8, 6, 0x38, 0xe0, 0x8c, 0xe3, 0xc5, 0x28, 6, 0xb8, 0x20,
        0xe0, 0x8d, 0xdf, 0x40, 1, 8, 5, 0x38, 0xe0, 0xad, 0xc4, 0xa0, 6, 0xb8, 0x20, 0xe0, 0xae,
        0xc4, 0xa0,
    ]);
    [
        (
            implicit,
            "6951b6d32623c8ffb5f4ada05828c01f78ced11295822a7a92cd299b51eebc56",
        ),
        (
            tied(0xa6),
            "4f412da37e2883c1ff10555d18057b22131194af0f72bfce899a4b8773465d70",
        ),
        (
            tied(0xb4),
            "6ee5dcf419b665e02c59eaad40e9a30522e80d23893f455e5908180e16118a42",
        ),
        (
            layers,
            "70cc4031ee84a8620f7314b5eed03461f69c2225a614daa35fb700d75560d666",
        ),
    ]
}

#[test]
fn coincident_tip_keeps_the_primary_and_the_ordered_past_pair() {
    for (bytes, expected) in coincident_tips() {
        let units = assemble(&bytes, &[(0, bytes.len())]);
        for unit in &units {
            check_unit(unit).unwrap();
        }
        let info = units[2].frames()[1].info();
        let layered = units[2].frames()[1].header().mlayer_id() == 1;
        let (slots, pair, primary, q) = match units.len() {
            3 => ([2, 0, 1], [2, 1], 0, 88),
            4 => {
                let next = units[3].frames()[0].info();
                assert_eq!(next.prediction.unwrap().tip_reference_pair, Some([0, 1]));
                ([1, 2, 0], [0, 2], 1, 88)
            }
            6 => {
                assert!(layered);
                let next = units[3].frames()[1].info();
                assert_eq!(next.reference_slots(), Some(&[3, 2, 1, 0][..]));
                assert_eq!(next.primary_reference(), Some(0));
                ([2, 1, 0], [1, 2], 0, 210)
            }
            _ => panic!(),
        };
        assert_eq!(info.reference_slots(), Some(&slots[..]));
        assert_eq!(info.prediction.unwrap().tip_reference_pair, Some(pair));
        assert_eq!(info.primary_reference(), Some(primary));
        assert_eq!(info.base_q_idx(), Some(q));
        assert_eq!(info.refresh_mask(), Some(1 << 3));
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let mut pictures = decode_mode(&units, mode);
            if !layered {
                // Same hint (2) on the hidden and shown TIP. The former
                // has a global horizontal offset of 15.
                let hidden = grain::visible_bytes(&pictures.remove(2));
                let shown = grain::visible_bytes(&pictures[2]);
                assert_eq!(
                    hidden.iter().zip(&shown).filter(|(a, b)| a != b).count(),
                    506
                );
            }
            let mut digest = Sha256::new();
            for pic in &pictures {
                digest.update(grain::visible_bytes(pic));
            }
            assert_eq!(format!("{:x}", digest.finalize()), expected);
        }
        let original: Vec<_> = units
            .iter()
            .flat_map(|u| u.obus())
            .flat_map(|r| r.obu.encode_to_vec().unwrap())
            .collect();
        assert_eq!(original, bytes);
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn coincident_tip_display_sequences_match_avm() {
    for (bytes, expected) in coincident_tips() {
        let units = assemble(&bytes, &[(0, bytes.len())]);
        let raw = grain::avm_output(&units, OutputMode::Reconstruction);
        assert_eq!(format!("{:x}", Sha256::digest(raw)), expected);
    }
}

fn explicit_mono_tip(base: u8) -> Vec<u8> {
    let mut bytes = include_bytes!("../data/avm-tip-past-mono.obu")[..78].to_vec();
    bytes[19] |= 4; // enable_tip_explicit_qp
    bytes.extend_from_slice(&[6, 0x38, 0xe0, 0x4a, 0xc5, base, 0x40]);
    bytes
}

#[test]
fn refreshed_explicit_tip_keeps_its_signalled_base_and_primary() {
    let plain = include_bytes!("../data/avm-tip-past-mono.obu");
    let implicit = assemble(plain, &[(0, 84)]);
    let expected = grain::visible_bytes(&decode(&implicit)[2]);
    // The two predictors imply 88. Their unfiltered interpolation is
    // unchanged even when the refreshed base index is different.
    for base in [0, 1, 64, 88, 255] {
        let bytes = explicit_mono_tip(base);
        let units = assemble(&bytes, &[(0, bytes.len())]);
        let info = units[2].frames()[0].info();
        assert_eq!(info.quantization.unwrap().base_q_idx, u16::from(base));
        assert_eq!(info.prediction.unwrap().tip_reference_pair, Some([1, 0]));
        assert_ne!(info.refresh_mask(), Some(0));
        check_unit(&units[2]).unwrap();
        assert_eq!(grain::visible_bytes(&decode(&units)[2]), expected);
    }
    // The implied base would be 174. A true override affects primary
    // selection even on an immediate output with no slot refresh.
    for (last, q, primary) in [(0x45, 170, 0), (0xe5, 175, 2)] {
        let bytes = unrefreshed_primary(last);
        let units = assemble(&bytes, &[(0, bytes.len())]);
        let info = units[3].frames()[0].info();
        assert_eq!(info.base_q_idx(), Some(q));
        assert_eq!(info.primary_reference(), Some(primary));
        assert_eq!(info.refresh_mask(), Some(0));
        assert_eq!(decode(&units).len(), 4);
    }
}

#[test]
fn native_quantizers_match_avm_without_rewriting_the_assembled_stream() {
    for (bytes, expected) in quantizer_streams()
        .into_iter()
        .chain(direct_minimum_streams())
        .chain(tiled_and_unreferenced_tips())
        .chain(extended_quantizers())
    {
        let units = assemble(&bytes, &[(0, bytes.len())]);
        for unit in &units {
            check_unit(unit).unwrap();
        }
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let mut hash = Sha256::new();
            for picture in decode_mode(&units, mode) {
                hash.update(grain::visible_bytes(&picture));
            }
            assert_eq!(format!("{:x}", hash.finalize()), expected);
        }
        let original: Vec<_> = units
            .iter()
            .flat_map(|u| u.obus())
            .flat_map(|r| r.obu.encode_to_vec().unwrap())
            .collect();
        assert_eq!(original, bytes);
    }
}

const DISTINCT_Q: &[u8] = include_bytes!("../data/avm-q-distinct.obu");
const SHARED_Q: &[u8] = include_bytes!("../data/avm-q-shared.obu");
const MAX_Q: &[u8] = include_bytes!("../data/avm-q-max.obu");
const DIRECT_Q: &[u8] = include_bytes!("../data/avm-q-direct.obu");
const BLOCK_Q: &[u8] = include_bytes!("../data/avm-q-block.obu");

fn unrefreshed_primary(last: u8) -> Vec<u8> {
    let mut bytes = include_bytes!("../data/avm-tip-explicit-q.obu")[..146].to_vec();
    bytes.extend([1, 8, 7, 0x38, 0xe0, 0x65, 0xa0, 0x71, 0x55, last]);
    bytes
}

fn tiled_and_unreferenced_tips() -> [(Vec<u8>, &'static str); 8] {
    // AVM v1.0.0 10-bit 128x128 ramp, two columns, explicit U/V +63/-63.
    // The interpolation is not retained. Only §7.16 sees the original base.
    let grid = include_bytes!("../data/avm-tip-local-grid.obu");
    let with_base = |q: u16| {
        let mut bytes = grid.to_vec();
        bytes[324] |= (q >> 8) as u8;
        bytes[325] = q as u8;
        bytes
    };
    let mut across = grid.to_vec();
    across[24] ^= 0x80; // disable_loopfilters_across_tiles
    let source = include_bytes!("../data/avm-tip-chroma-deltas.obu");
    let mut inherited = source[..153].to_vec();
    inherited.extend([1, 8, 6, 0x38, 0xe0, 0x86, 0x30, 0x8e, 0x2f]);
    // Five sharp TIPs read the same two references, even after filtering.
    let mut sharp = source[..135].to_vec();
    for hint in 2..=6 {
        sharp.extend([1, 8, 6, 0x38, 0xe0, (hint << 5) | 5, 3, 0x9f, 0x80]);
    }
    [
        (
            grid.to_vec(),
            "1d5f1de27d97fe8c53f45f85d32ae012eedb7ab4a19f76dd0334d208f7c37e15",
        ),
        (
            across,
            "730a5441a531a2678762ff1dafaa8d0ebb045e5d73845c3b45104ed010d924fd",
        ),
        (
            with_base(255),
            "9631e4f73448466aaf3655c7a731f59ab1118509c380ae7e0606671abffdc87a",
        ),
        (
            with_base(256),
            "94f47f9dfacecf67fcd47fcaabde1181fbdfc88d5b8bc5548ae7784e617fae7f",
        ),
        (
            with_base(303),
            "659484f872dfaa38e60659f54edaf464374767c1a1b1ec45585c93232d71ee16",
        ),
        (
            inherited,
            "8ea7c197ce57f8abdea541388fb0fb772f36ad5e0a61e1f608ccb64c1a835901",
        ),
        (
            sharp,
            "7934775ddec2c97528a4d07987b62b7cd8af51bd671f0b8e2d6b92471725e7e3",
        ),
        // Without deblocking, 175 selects the same primary as 174.
        (
            unrefreshed_primary(0xe5),
            "8a7e5338acc8aa0d8e312328eda3c956bd9885601abf5c7d3678910c3e188c22",
        ),
    ]
}

// AVM v1.0.0 8-bit 16x128 ramp, two rows, direct TIP output with
// separate +63 / -63 chroma offsets followed by a grain selection.
const LOCAL_ROW: &[u8] = include_bytes!("../data/avm-tip-local-row.obu");
const LOCAL_HASHES: [(OutputMode, &str); 2] = [
    (
        OutputMode::Reconstruction,
        "8648e9aa8472ffb003f1cb0a2984e8262560792dbb7a4c0565a52d2abbd2d2bf",
    ),
    (
        OutputMode::Display,
        "7e88dc955128ef7d5da1fe28904557d78495b9ef942da4b6646870ba68a80e05",
    ),
];

#[test]
fn native_tip_respects_horizontal_tile_boundaries_before_grain() {
    let units = assemble(LOCAL_ROW, &[(0, LOCAL_ROW.len())]);
    let frame = &units[2].frames()[0];
    assert_eq!(frame.info().refresh_mask(), Some(0));
    assert_eq!(frame.info().tile_info.as_ref().unwrap().grid().rows(), 2);
    assert_eq!(frame.info().delta_q_uv_ac(), Some([63, -63]));
    assert_eq!(
        frame.info().fgm_id.zip(frame.info().grain_seed),
        Some((5, 0x1234))
    );
    for (mode, hash) in LOCAL_HASHES {
        let pictures = decode_mode(&units, mode);
        assert_eq!(pixel_hash(&pictures), hash);
        assert_eq!(pictures[2].output_mode(), mode);
    }
}

// Sequence bases are all zero, Y DC is absent, and UV DC and AC are
// both explicit. §7.14.2 makes indices 0 and 1 coincide only after clipping
// a nonzero base. Index 2 must still produce a different reconstruction.
fn direct_minimum_streams() -> [(Vec<u8>, &'static str); 6] {
    const EIGHT: &str = "4c9d530f3259d36857668edaca24d808cbd6272da60719b3fffb9ad4bfc74d47";
    const TEN: &str = "4cf814c11302ae3d6b930bb9db23fbf4bd1f7402f431d0ce1fc058f4d15d9498";
    let eight = |delta: [u8; 2]| {
        let mut bytes = include_bytes!("../data/avm-q-direct-min8.obu").to_vec();
        bytes[22..24].copy_from_slice(&delta);
        bytes
    };
    let ten = |delta: [u8; 2]| {
        let mut bytes = include_bytes!("../data/avm-q-direct-min10.obu").to_vec();
        bytes[22..24].copy_from_slice(&delta);
        bytes
    };
    [
        (eight([0x8d, 0x80]), EIGHT), // 40 - 40
        (eight([0x9d, 0x90]), EIGHT), // 40 - 39
        (
            eight([0xad, 0xa0]),
            "894bd0bf67f5350737c37e53371fda8d90917026c6fb690be236275e5cf6fa3c",
        ),
        (ten([0x46, 0x40]), TEN), // 56 - 56
        (ten([0x4e, 0x48]), TEN), // 56 - 55
        (
            ten([0x56, 0x50]),
            "697620ef62f44f9d24a55b465e07229a4b72d3a7e0c458e450c0153441668792",
        ),
    ]
}

// AVM 1.0.0 two-tile 128x16 ramps. Only the sequence offsets, frame
// quantizer syntax and alignment changed. The tile bytes are untouched.
fn key_delta(base: u8, coded: [u8; 2]) -> Vec<u8> {
    let mut bytes = DISTINCT_Q.to_vec();
    bytes[23] = base;
    bytes[31..33].copy_from_slice(&coded);
    bytes
}

fn tip_delta(low_byte: usize, value: i8) -> Vec<u8> {
    let mut bytes = include_bytes!("../data/avm-tip-explicit-q.obu").to_vec();
    let [high, low] = ((u16::from(value as u8) & 0x7f) << 4).to_be_bytes();
    bytes[low_byte - 1] |= high;
    bytes[low_byte] |= low;
    bytes
}

fn quantizer_streams() -> [(Vec<u8>, &'static str); 16] {
    // Both implicit and explicit filtered TIP outputs have a raw AC
    // delta of -5 and a sequence offset of +5, giving zero in §7.16.
    let mut explicit = SHARED_Q[..131].to_vec();
    explicit[19] |= 1;
    explicit.extend([1, 8, 8, 0x38, 0xe0, 0x4a, 0xa0, 0x73, 0x5b, 0xfe, 0xf8]);
    let mut base_255 = MAX_Q.to_vec();
    base_255[12] = 0x37; // zero sequence offset
    base_255[19] = 0xe3; // base_q_idx = 255
    let mut unfiltered = tip_delta(144, -2);
    unfiltered[145] ^= 4; // apply_deblocking_filter_tip
    let mut inherited = SHARED_Q.to_vec();
    inherited[32] = 0x40;
    inherited[122] = 0xa0; // -6 + 5 = -1, equivalent at all four outputs
    const UNCHANGED: &str = "03cdae3090a13cc6f9d8c3cad957038869f1060006a10d186e6b79834b9f76c8";
    [
        // At 159 both 158 and 160 preserve the two 10-bit thresholds.
        (tip_delta(144, -1), UNCHANGED),
        (tip_delta(145, 1), UNCHANGED),
        (
            unfiltered,
            "1adab241930f691d026c8322465caf4b02828d9cfa0607e54ee207919d0169be",
        ),
        (
            inherited,
            "7cbbc40b931eefec1800795500e6084f906c89d2f3f101935d86f2508933a362",
        ),
        (
            DISTINCT_Q.to_vec(),
            "d5956980ff24ec30463654e0e3c68fc0e105322db01b9cb74d2df96b1ad4f55e",
        ),
        (
            SHARED_Q.to_vec(),
            "defb85ee881f73bf9141601ef30c0b70008f02344161fdb645a84c2b19149584",
        ),
        (
            explicit,
            "faa56f2e039f11d63e8b284d27b4c126a9a072f6ffa07559a2d814db33c123ac",
        ),
        // Independent Y DC, UV DC and UV AC bases of +3, -8 and +1.
        (
            include_bytes!("../data/avm-q-bases.obu").to_vec(),
            "affd45fcad0d36e68eefbe54011edba41b8826ca23d8a97ca6e4fb7ef865eafa",
        ),
        // 40 - 64 clips to index 1. A lossless index with -5 stays 0.
        (
            include_bytes!("../data/avm-q-min.obu").to_vec(),
            "4c9d530f3259d36857668edaca24d808cbd6272da60719b3fffb9ad4bfc74d47",
        ),
        (
            include_bytes!("../data/avm-q-lossless.obu").to_vec(),
            "fb302d52f8d5ac2824811b0e4a9de4145d73866ff3f4bee9c82bb9dcf8bf25b2",
        ),
        // 10-bit 253 + 2 reaches 255 without saturating.
        (
            MAX_Q.to_vec(),
            "b9b7bf88ac1849f183940b6a286450ebbf702f392a9f8fd3f3927cdf49ac573f",
        ),
        // The base alone and a direct AC delta both reach 255.
        (
            base_255,
            "429af989fc99de127a00f249a32896b61e6047b6d0f1d1a5e9aa904b8b8c337a",
        ),
        (
            DIRECT_Q.to_vec(),
            "0b6f53e8b1265177e2afd60fa9d52e0cbbc053f8b72546f9c64c14d88a47ed9e",
        ),
        // Per-block delta Q with +2 and no chroma deblocking.
        (
            BLOCK_Q.to_vec(),
            "7f07146dd9652d07e655304ee16e03ba1f32d34e1a185abe23c8d00807c9df95",
        ),
        // The signed field endpoints +4 + 59 and -1 - 63.
        (
            key_delta(0xbb, [0x1d, 0xdf]),
            "8b61ba7bf39798174c2c4edfdd24f6693d5f6d72003e314dec0860cd0ed74bfb",
        ),
        (
            key_delta(0x6b, [0x1e, 0x0f]),
            "ba6b7ecebd063717207efea28546d4de312187dc1dfdecdce39ceff21032e7a9",
        ),
    ]
}

fn explicit_primary(byte: u8) -> Vec<u8> {
    // Replace the first TIP with signal_primary_ref_frame and its three bits.
    let mut bytes = include_bytes!("../data/avm-tip-explicit-q.obu").to_vec();
    bytes.splice(
        136..146,
        [10, 0x38, 0xe0, byte, 0x54, 0x0e, 0x2a, 0x7f, 1, 1, 0xc0],
    );
    bytes
}

#[test]
fn tip_primary_override_survives_explicit_quantization_and_refresh() {
    for (byte, expected) in [(0x51, Some(0)), (0x53, Some(1)), (0x5f, None)] {
        let bytes = explicit_primary(byte);
        let units = assemble(&bytes, &[(0, bytes.len())]);
        let frame = units[2].frames()[0].info();
        assert_eq!(frame.base_q_idx(), Some(159));
        assert_eq!(frame.primary_reference(), expected);
        assert_ne!(frame.refresh_mask(), Some(0));
        assert_eq!(decode(&units).len(), 6);
    }
}

fn extended_quantizers() -> [(Vec<u8>, &'static str); 19] {
    // The base and both AC deltas are explicit on the first TIP.
    let mut raised_base = include_bytes!("../data/avm-tip-explicit-q.obu").to_vec();
    raised_base[143] ^= 0x20;
    const UNCHANGED: &str = "03cdae3090a13cc6f9d8c3cad957038869f1060006a10d186e6b79834b9f76c8";
    // Both references have raw zero deltas. The sequence's +5 remains
    // visible to the first filtered TIP and cannot be dropped.
    let mut filtered = SHARED_Q.to_vec();
    filtered[31..33].copy_from_slice(&[0x30, 0]);
    filtered[121..123].copy_from_slice(&[0xc8, 0]);
    let mut above_max = MAX_Q.to_vec();
    above_max[12] = 0x3a; // 253 + 3 = 256
    let mut direct = DIRECT_Q.to_vec();
    direct[21] = 0x63; // frame AC delta +3 without any sequence offset
    let mut negative = BLOCK_Q.to_vec();
    negative[12..14].copy_from_slice(&[0x8c, 0x80]); // -5 may cross index 1
    let mut partial = include_bytes!("../data/avm-tip-local-grid.obu").to_vec();
    partial[8] ^= 2; // 127 coded samples, with the last 8x8 region padded
    let mut inherited = SHARED_Q.to_vec();
    inherited[32] = 0x80;
    inherited[122] = 0xc0; // +1 preserves the first TIP, changes the second
    [
        (raised_base, UNCHANGED),
        (explicit_primary(0x51), UNCHANGED),
        (explicit_primary(0x53), UNCHANGED),
        (explicit_primary(0x5f), UNCHANGED),
        (tip_delta(144, 2), UNCHANGED),
        (tip_delta(145, 2), UNCHANGED),
        // Unmodified 10-bit AVM 1.0.0 ramp, --qp=255 --deltaq-mode=0,
        // base_q_idx = 303. This exercises actual coefficient decoding.
        (
            vec![
                0x01, 0x08, 0x0c, 0x04, 0x82, 0x0d, 0x8f, 0xff, 0x8e, 0x1c, 0xee, 0xf2, 0x37, 0x01,
                0x10, 0x0d, 0x10, 0xe2, 0x97, 0x8f, 0, 5, 0x2e, 0x56, 0x69, 0xca, 0x10, 0x93, 0x10,
            ],
            "a83882fb21cf4ff398d5b381ab4997a66398266b2b060b15900cf84e16f93260",
        ),
        // -2 changes only the side threshold, from 8 to 7. AVM produces
        // a different digest for each plane, including later references.
        (
            tip_delta(144, -2),
            "90c5939b0b8b816ea2779051aa4deb1c68c418181b4acb4d8aad09d47daa3397",
        ),
        (
            tip_delta(145, -2),
            "1a10253136c4f01a355955586a177f104d80d3fd3c55a4c6c0979a7fba5f6df5",
        ),
        // A non-refreshing TIP with base 170 selects primary 0.
        // Projecting to the implied base 174 would instead select 2.
        (
            unrefreshed_primary(0x45),
            "8a7e5338acc8aa0d8e312328eda3c956bd9885601abf5c7d3678910c3e188c22",
        ),
        (
            partial,
            "ca91468a757f1ffa62dfa3c733bc85df22f22e4c8535acb8b1970335dced7426",
        ),
        (
            inherited,
            "8d88cf0a104ea6a2ca59975998555541e4a0cbcc7e81b03d5cc402891e8663c7",
        ),
        (
            above_max,
            "d6a2432bfe6760e5f08b584bb3b487c437cc2913038c3a330d3db8eb14f9ccc2",
        ),
        (
            direct,
            "6d3ff2b2462d39fa48f509dd3ee135a3315fe5f73c806d32a7b6c559780b3a21",
        ),
        // Unmodified AVM --qp=210 --deltaq-mode=0, base_q_idx = 258.
        (
            include_bytes!("../data/avm-q-258.obu").to_vec(),
            "9409a75853a2f66e90b4dbd5da01dbdb3964dba04d779a401c95b50886531cfa",
        ),
        (
            negative,
            "8821e3f7b07383394e2d231d932830f9ab2a2e8d9475767aca565fbd6175130f",
        ),
        (
            key_delta(0xbb, [0x1d, 0xe7]),
            "8b61ba7bf39798174c2c4edfdd24f6693d5f6d72003e314dec0860cd0ed74bfb",
        ),
        (
            key_delta(0x6b, [0x1e, 0x07]),
            "9efa46579587c887d815c722e6feb2d1de097467d37c96493c2e85b6d1afbe93",
        ),
        (
            filtered,
            "e969ce4736976fa22dfc61196f90266baf0a60bf0b35c9274d86d7eefc90aea1",
        ),
    ]
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn original_quantizer_streams_match_avm() {
    for base in [0, 1, 64, 88, 255] {
        let bytes = explicit_mono_tip(base);
        let units = assemble(&bytes, &[(0, bytes.len())]);
        let raw = grain::avm_output(&units, OutputMode::Reconstruction);
        let reconstructed = decode(&units)
            .iter()
            .flat_map(grain::visible_bytes)
            .collect::<Vec<_>>();
        assert_eq!(reconstructed, raw);
    }
    let rows = assemble(LOCAL_ROW, &[(0, LOCAL_ROW.len())]);
    for (mode, expected) in LOCAL_HASHES {
        let raw = grain::avm_output(&rows, mode);
        assert_eq!(format!("{:x}", Sha256::digest(raw)), expected);
    }
    for (bytes, expected) in quantizer_streams()
        .into_iter()
        .chain(direct_minimum_streams())
        .chain(tiled_and_unreferenced_tips())
        .chain(extended_quantizers())
    {
        let units = assemble(&bytes, &[(0, bytes.len())]);
        let raw = grain::avm_output(&units, OutputMode::Reconstruction);
        assert_eq!(format!("{:x}", Sha256::digest(raw)), expected);
    }
}

#[test]
fn tip_deblocking_uses_the_deltas_of_both_selected_pictures() {
    // AVM v1.0.0 4:2:0 ramp with U/V deltas +63 and -63 on the inter
    // picture. Only the last two TIPs apply the filter. Treating their
    // inherited deltas as zero changes 10 and 5 samples respectively.
    let bytes = include_bytes!("../data/avm-tip-chroma-deltas.obu");
    let units = assemble(bytes, &[(0, bytes.len())]);
    for unit in &units {
        check_unit(unit).unwrap();
    }
    assert_eq!(units[5].frames()[0].info().delta_q_uv_ac(), Some([44, -43]));
    assert_eq!(
        pixel_hash(&decode(&units)),
        "7b5bce43a94e2cfd15e36f769aca6c70776d436b6d4055ed2bd62f74a5dec9a7"
    );
    // Disable just the two TIP filters, preserving all reference deltas.
    let mut unfiltered = *bytes;
    unfiltered[162] = 0x40;
    unfiltered[172] = 0xa8;
    let units = assemble(&unfiltered, &[(0, unfiltered.len())]);
    assert_eq!(units[5].frames()[0].info().delta_q_uv_ac(), Some([44, -43]));
    assert_eq!(
        pixel_hash(&decode(&units)),
        "18f71205f02228e2c1f4176ed49bbe9b8a0a857242903c76cbaeb992848f44a4"
    );

    // -1 and 0 round to 0 under Round2.
    let mut rounded = *bytes;
    rounded[122..127].copy_from_slice(&[0xcf, 0xff, 0xff, 0xff, 0xf8]);
    let units = assemble(&rounded, &[(0, rounded.len())]);
    assert_eq!(units[2].frames()[0].info().delta_q_uv_ac(), Some([0, 0]));
    assert_eq!(
        pixel_hash(&decode(&units)),
        "5bc63216aa711ca95eb628f0ad27b154260c3150a48d58f757b3d2223e67a7cf"
    );
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn original_tip_chroma_delta_stream_is_decodable_by_avm() {
    let bytes = include_bytes!("../data/avm-tip-chroma-deltas.obu");
    let units = assemble(bytes, &[(0, bytes.len())]);
    let expected = grain::avm_output(&units, OutputMode::Reconstruction);
    assert_eq!(
        format!("{:x}", Sha256::digest(expected)),
        "7b5bce43a94e2cfd15e36f769aca6c70776d436b6d4055ed2bd62f74a5dec9a7"
    );
}

#[test]
fn past_only_tip_compares_references_before_clipping_their_distances() {
    let bytes = include_bytes!("../data/avm-tip-past.obu");
    let original = assemble(bytes, &[(0, bytes.len())]);
    for gap in [126, 127, 128, 510] {
        let orders = std::array::from_fn::<_, 6, _>(|i| i as i32 * gap);
        let units = hint_units(&original, 15, &orders, &[5, 6, 4, 4, 4, 4], (14, 1));
        assert_eq!(
            units[3].frames()[0]
                .info()
                .prediction
                .unwrap()
                .tip_reference_pair,
            Some([0, 2])
        );
        assert_eq!(
            pixel_hash(&decode(&units)),
            "18f71205f02228e2c1f4176ed49bbe9b8a0a857242903c76cbaeb992848f44a4"
        );
    }
}

// AVM v1.0.0. Keep just the coded prefix of each fixture. Repeating
// its initial CLK unit releases the pending pictures before the next CVS.
fn reference_boundaries() -> [(&'static str, Vec<u8>, &'static str); 9] {
    const NEAR: &str = "c208f5559e61ad9863beac6881deeb90c49c785f11d28537f4c7a27d67d718e7";
    const FAR: &str = "3969022fedfee2d59dfc8e9af0d86d5077274a4eeb844d13ab77c2d1fc0d53dd";
    const RESIZE: &str = "7a92207f8f237fd294cd12a88a09da75c16c4ed8b059d6fe9fe7821d4b785007";
    const ALIAS: &str = "f971ff6b36ce6724cc8bc0b0bcf91a18f9a992994d64d32ee276c784f4f280e3";
    const AREA: &str = "89d205723ed8a91bf7cbd4b8f6f5d8e37ab500081b9812e822ccd20b1415ce79";
    // §7.9.1. At order 5 the future reference at 37 cannot consume
    // the single reduced-mode projection. Moving it to 36 makes it eligible.
    let mut far = include_bytes!("../data/avm-order-projection.obu").to_vec();
    far.extend_from_within(..170);
    let mut near = far.clone();
    near[338] = 0x90;
    // §7.8. Keep 136 as the furthest future picture when both relative
    // distances saturate to 127. The two controls use orders 131 and 132.
    let mut last = far.clone();
    last[302..304].copy_from_slice(&[0x02, 0x22]);
    last[337..339].copy_from_slice(&[0x02, 0x10]);
    last[375..381].copy_from_slice(&[0x50, 0x83, 0x70, 0x78, 0x05, 0x00]);
    let mut before = last.clone();
    before[338] = 0x0c;
    // Unmodified avmenc --resize-mode=2. 34×34 and 37×37 share an
    // aligned grid, but their motion fields are not interchangeable.
    let mut resize = include_bytes!("../data/avm-order-resize.obu").to_vec();
    resize.extend_from_within(..717);
    // §5.18.2. The same picture refreshed slots 1 and 2. Using slot 2
    // alone must infer the same context as explicitly signaling NONE.
    let mut alias = include_bytes!("../data/avm-order-alias.obu").to_vec();
    alias.extend_from_within(..162);
    let mut none = alias.clone();
    none[199] |= 2;
    // Inactive BRU with two layers. Prefer 64×64 over the nearer 32×32
    // picture after applying the reference-area adjustment.
    let area = include_bytes!("../data/avm-order-area.obu").to_vec();
    let mut control = area.clone();
    control[108..].copy_from_slice(&[0xf8, 0x14, 0x6e, 0x8b, 0xf0]);
    [
        ("distance 31", near, NEAR),
        ("distance 32", far, FAR),
        ("order 131", before, NEAR),
        ("order 132", last, NEAR),
        ("unaligned resize", resize, RESIZE),
        ("alias", alias, ALIAS),
        ("explicit NONE", none, ALIAS),
        ("adjusted area", area, AREA),
        ("area control", control, AREA),
    ]
}

#[test]
fn reference_selection_uses_exact_eligibility_order_and_reconstruction_identity() {
    for (label, bytes, digest) in reference_boundaries() {
        let units = assemble(&bytes, &[(0, bytes.len())]);
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (_, actual) = mlayer::rendered(&units, mode);
            assert_eq!(
                format!("{:x}", Sha256::digest(&actual)),
                digest,
                "{label} {mode:?}"
            );
        }
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn reference_selection_boundaries_match_avm() {
    for (label, bytes, _) in reference_boundaries() {
        let units = assemble(&bytes, &[(0, bytes.len())]);
        let mode = OutputMode::Reconstruction;
        let expected = grain::avm_output(&units, mode);
        let (_, actual) = mlayer::rendered(&units, mode);
        assert_eq!(actual.len(), expected.len(), "{label}");
        for (a, b) in actual.chunks(64).zip(expected.chunks(64)) {
            assert_eq!(a, b, "{label}");
        }
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn expanded_distances_match_avm_in_presentation_order() {
    for &(source, width, orders, hash) in HINT_CASES {
        let units = svt_hints(source, width, orders);
        let expected = grain::avm_output(&units, OutputMode::Reconstruction);
        assert_eq!(format!("{:x}", Sha256::digest(&expected)), hash);
        let mut pictures = decode(&units);
        pictures.swap(1, 2);
        let mut cursor = expected.as_slice();
        for_each_chunk(&pictures, |bytes| {
            assert_eq!(bytes, &cursor[..bytes.len()]);
            cursor = &cursor[bytes.len()..];
        });
        assert!(cursor.is_empty());
    }
}

#[test]
fn both_dependency_forms_preserve_source_layers_ranked_slots_and_pixels() {
    for seq in [DEFAULT, EXPLICIT] {
        for (future, current) in [(0, 0), (0, 1), (1, 1)] {
            let ivf = stream(seq, future, current);
            let units = assemble(&ivf, &[(44, 287), (299, 552)]);
            verify(&units);
            for (unit, (layer, slots)) in
                units
                    .iter()
                    .zip([(0, &[][..]), (future, &[0][..]), (current, &[0, 1][..])])
            {
                let f = &unit.frames()[0];
                assert_eq!(f.header().tlayer_id(), layer);
                assert_eq!(f.info().reference_slots(), Some(slots));
                assert_eq!(f.config().sequence().encode_to_vec().unwrap(), seq);
                assert!(
                    f.info()
                        .parameters
                        .as_ref()
                        .unwrap()
                        .ref_frame_idx
                        .is_none()
                );
            }
            assert_eq!(units[2].frames()[0].info().primary_reference(), Some(1));
        }
    }
}

#[test]
fn sequence_without_an_explicit_map_flag_preserves_signaled_primary() {
    let mut ivf = stream(DEFAULT, 1, 1);
    ivf[59] = 0x18; // explicit_ref_frame_map = 0
    ivf[304..313].copy_from_slice(&[0xf4, 0x08, 0x98, 0xcf, 0x00, 0x51, 0x0a, 0x01, 0xc0]);
    ivf[535..545].copy_from_slice(&[0xf8, 0x0c, 0x73, 0x8c, 0xf0, 0x3c, 0x14, 0x41, 0x00, 0x60]);
    let units = assemble(&ivf, &[(44, 287), (299, 552)]);
    let p = units[2].frames()[0].info().parameters.as_ref().unwrap();
    assert_eq!(p.frame_explicit_ref_frame_map, None);
    assert_eq!(p.primary_ref_frame, Some(1));
    verify(&units);
}

#[test]
fn disabled_reference_mvs_and_inherited_dimensions_survive_reranking() {
    let mut ivf = stream(DEFAULT, 1, 1);
    ivf[306] = 0x90; // use_ref_frame_mvs = 0
    let units = assemble(&ivf, &[(44, 287), (299, 552)]);
    assert!(
        !units[1].frames()[0]
            .info()
            .prediction
            .unwrap()
            .use_ref_frame_mvs
    );
    verify(&units);
    // Resolve the size from slot 0 on the first inter frame and from
    // the second pre-size candidate on the next frame.
    ivf[304..313].copy_from_slice(&[0xf6, 0x08, 0x96, 0x33, 0xc0, 0x14, 0x42, 0x80, 0x70]);
    ivf[535..545].copy_from_slice(&[0xfc, 0x09, 0x87, 0x8c, 0xf0, 0x3c, 0x14, 0x41, 0x00, 0x60]);
    let units = assemble(&ivf, &[(44, 287), (299, 552)]);
    assert_eq!(
        units[2].frames()[0]
            .info()
            .parameters
            .as_ref()
            .unwrap()
            .found_ref,
        [false, true]
    );
    verify(&units);
}

#[test]
fn non_default_dependencies_and_explicit_frame_maps_keep_source_order() {
    // T3 may only reference T2 and T0. Four temporal layers require
    // nine dependency bits, shifting the entire remaining sequence.
    let mut ivf = stream(DEFAULT, 2, 3);
    ivf.splice(
        46..69,
        [
            0x17, 0x04, 0x80, 0x0a, 0x0c, 0x19, 0xbf, 0xdf, 0x55, 0xfa, 0x90, 0x78, 0xbb, 0x9a,
            0x4c, 0x62, 0xca, 0xc5, 0xfb, 0xd3, 0x73, 0x45, 0x68, 0x40,
        ],
    );
    ivf[32..36].copy_from_slice(&244u32.to_le_bytes());
    let units = assemble(&ivf, &[(44, 288), (300, 553)]);
    assert_eq!(
        units[2].frames()[0].config().syntax().tlayer_dependency_map,
        [vec![1, 3, 7, 5]]
    );
    verify(&units);

    // Both frame headers already carry the ordered slot lists.
    let mut ivf = stream(EXPLICIT, 1, 1);
    ivf.splice(
        533..545,
        [
            0x13, 0x1d, 0xf8, 0x09, 0x94, 0x0f, 0x19, 0xe0, 0x78, 0x28, 0x82, 0x00, 0xc0,
        ],
    );
    ivf.splice(
        301..313,
        [
            0xe5, 0x01, 0x1d, 0xf4, 0x08, 0x99, 0x11, 0x9e, 0x00, 0xa2, 0x14, 0x03, 0x80,
        ],
    );
    ivf[287..291].copy_from_slice(&255u32.to_le_bytes());
    let units = assemble(&ivf, &[(44, 287), (299, 554)]);
    assert_eq!(
        units[2].frames()[0]
            .info()
            .parameters
            .as_ref()
            .unwrap()
            .ref_frame_idx
            .as_deref(),
        Some(&[0, 1][..])
    );
    verify(&units);
}

#[test]
fn global_motion_predictor_and_independent_rotzoom_model_are_checked() {
    let mut seq = DEFAULT;
    seq[16] = 0x8f; // enable_global_motion
    let mut ivf = stream(seq, 1, 1);
    // our_ref = 1, inferred their_ref = 0, both models identity.
    ivf[533] = 0x13;
    ivf.splice(544..545, [0x8c, 0x00]);
    ivf[287..291].copy_from_slice(&254u32.to_le_bytes());
    let units = assemble(&ivf, &[(44, 287), (299, 553)]);
    let g = units[2].frames()[0].info().global_motion.as_ref().unwrap();
    assert_eq!((g.our_ref, g.their_ref), (1, Some(0)));
    assert!(g.models.iter().all(Option::is_none));
    verify(&units);

    // A rotzoom model on reference 0, using the default base warp.
    ivf[533] = 0x15;
    ivf.splice(544..546, [0x8f, 0x88, 0x00, 0x00]);
    ivf[287..291].copy_from_slice(&256u32.to_le_bytes());
    let units = assemble(&ivf, &[(44, 287), (299, 555)]);
    let g = units[2].frames()[0].info().global_motion.as_ref().unwrap();
    assert_eq!((g.our_ref, g.their_ref), (2, None));
    assert!(g.models[0].as_ref().unwrap().is_rot_zoom);
    verify(&units);
}

#[test]
fn scaled_rotzoom_and_affine_models_change_pixels_in_both_directions() {
    // AVM 1.0.0, 8-bit I420. The T1 producer with hint 2 predicts from
    // the key. Its saved model becomes the predictor at distances +1
    // and -1 for hint 1. Only headers differ from the SVT sample.
    for (future, current, hash) in [
        (MOTION_FUTURE, MOTION_CURRENT, MOTION_HASH),
        (
            &[
                0xe8, 0x01, 0x1d, 0xf4, 0x08, 0x94, 0x67, 0x80, 0x28, 0x85, 0x00, 0xe7, 0x2b, 0x1a,
                0x10, 0x80,
            ][..],
            [
                0x18, 0x1d, 0xf8, 0x09, 0x8e, 0x33, 0xc0, 0xf0, 0x51, 0x04, 0x01, 0x8d, 0x21, 0x89,
                0x11, 0xe0, 0x00, 0x00,
            ],
            "cd655ef29b300a8da259f00fca9f430a336ed83105eed371a937e54b929f4dd5",
        ),
    ] {
        let mut seq = DEFAULT;
        seq[16] = 0x8f;
        let mut ivf = stream(seq, 1, 1);
        ivf.splice(533..545, current);
        ivf.splice(301..313, future.iter().copied());
        let size = u32::try_from(ivf.len() - 299).unwrap();
        ivf[287..291].copy_from_slice(&size.to_le_bytes());
        let units = assemble(&ivf, &[(44, 287), (299, ivf.len())]);
        let g = units[2].frames()[0].info().global_motion.as_ref().unwrap();
        assert_eq!((g.our_ref, g.their_ref), (1, Some(0)));
        assert_ne!(
            g.models[0].as_ref().unwrap().is_rot_zoom,
            g.models[1].as_ref().unwrap().is_rot_zoom
        );
        verify_hash(&units, hash);
    }
}

fn verify_motion_coordinates(units: &[Av2TemporalUnit]) {
    use SyntaxValue::{Bool, UInt};

    let mut refs = Av2ReferenceState::default();
    refs.observe(&units[0].frames()[0], true);
    for (unit, index, header, leaves) in [
        (
            &units[0],
            1,
            73,
            &[
                ("use_global_motion", 52, 53, Bool(true)),
                ("global_motion.our_ref", 53, 54, UInt(1)),
                ("apply_grain", 54, 55, Bool(true)),
                ("fgm_id", 55, 58, UInt(5)),
                ("grain_seed", 58, 74, UInt(0x1234)),
            ][..],
        ),
        (
            &units[1],
            0,
            75,
            &[
                ("use_global_motion", 55, 56, Bool(true)),
                ("global_motion.our_ref", 56, 57, UInt(0)),
                ("global_motion.reference[0].is_global", 57, 58, Bool(true)),
                ("apply_grain", 75, 76, Bool(false)),
            ][..],
        ),
    ] {
        let frame = &unit.frames()[index];
        let payload = unit.obus()[frame.obu_range().start].obu.payload();
        let report = Av2FrameInfo::inspect_bytes_with(
            payload.clone(),
            Av2FrameContext {
                header: frame.header(),
                sequence: frame.config().sequence(),
                multi_frame: frame.config().multi_frame(),
                references: Some(&refs),
                first_picture_in_tu: index == 0,
            },
        );
        let parsed = report.parsed.unwrap();
        assert_eq!(&parsed, frame.info());
        assert_eq!(parsed.header_bits(), Some(header));
        assert_eq!(parsed.tile_groups[0].tiles[0].data, 10..12);
        assert!(!report.tree.output_budget_exhausted);
        assert!(report.tree.diagnostics.is_empty());
        if index == 1 {
            assert!(
                report
                    .tree
                    .find_by_path("frame_header_info.global_motion.reference[0].is_global")
                    .is_none()
            );
        }
        for (path, lo, hi, value) in leaves {
            let field = report
                .tree
                .find_by_path(&format!("frame_header_info.{path}"))
                .unwrap_or_else(|| panic!("missing source field {path}"));
            assert_eq!(field.value, *value);
            assert_eq!(field.span.start, BitPos::from_total_bits(0, *lo));
            assert_eq!(field.span.end, BitPos::from_total_bits(0, *hi));
            for bit in *lo..*hi {
                assert_eq!(
                    report.tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                    BitHit::Node(field.id)
                );
            }
        }
        refs.observe(frame, index == 0);
    }
}

#[test]
fn coincident_reference_and_predictor_preserve_following_grain_controls() {
    verify_coincident_motion(
        &[
            0x18, 0x04, 0x80, 0x0a, 0x04, 0x19, 0xbf, 0xdf, 0x03, 0xcc, 0x00, 0x00, 0x01, 0xdd,
            0xdc, 0xd2, 0x13, 0x57, 0xe7, 0x7f, 0xea, 0x4d, 0xcc, 0xad, 0x28,
        ],
        1,
    );
}

#[test]
fn single_temporal_layer_also_infers_identity_and_the_default_predictor() {
    // With max_tlayer_id = 0 the sequence omits the dependency table
    // flag. AVM 1.0.0 produces identical visible samples in both modes.
    verify_coincident_motion(
        &[
            0x18, 0x04, 0x80, 0x0a, 0x00, 0x19, 0xbf, 0xdf, 0x07, 0x98, 0x00, 0x00, 0x03, 0xbb,
            0xb9, 0xa4, 0x26, 0xaf, 0xce, 0xff, 0xd4, 0x9b, 0x99, 0x5a, 0x50,
        ],
        0,
    );
}

fn verify_coincident_motion(sequence: &[u8; 25], last_layer: u8) {
    // AVM's hidden key and its overlay both have hint 0. The overlay
    // infers identity without an is_global bit and refreshes slot 1.
    // The next picture uses that zero-distance model as its base for rotzoom.
    let source = include_bytes!("../data/avm-overlay.ivf");
    let header = 0x1c | last_layer;
    let raw = [
        &[0x01, 0x08][..],
        sequence,
        &source[71..333],
        &[
            0x0b, 0x5c, 0x20, 0xcb, 0xa0, 0x14, 0x7f, 0xd0, 1, 2, 1, 0x60,
        ],
        &[
            0x0d, 0x1c, 0xf8, 0x01, 0x29, 0x09, 0, 0, 0x8f, 0x44, 0x8d, 0, 0x81, 0x54,
        ],
        &[
            0x01, 0x08, 0x0d, header, 0xf8, 0x08, 0x93, 0x21, 0x20, 0, 0x11, 0x64, 0x04, 0, 0x81,
            0x54,
        ],
    ]
    .concat();
    let units = assemble(&raw, &[(0, raw.len())]);
    assert_eq!(units.len(), 2);
    verify_motion_coordinates(&units);
    for unit in &units {
        check_unit(unit).unwrap();
    }
    let overlay = units[0].frames()[1].info();
    assert_eq!(overlay.order_hint, Some(0));
    assert_eq!(overlay.global_motion.as_ref().unwrap().models, [None]);
    assert_eq!(
        (overlay.fgm_id, overlay.grain_seed),
        (Some(5), Some(0x1234))
    );
    let frame = &units[1].frames()[0];
    assert_eq!(frame.header().tlayer_id(), last_layer);
    assert_eq!(frame.config().syntax().prefix.max_tlayer_id, last_layer);
    assert_eq!(
        frame.config().sequence().encode_to_vec().unwrap(),
        *sequence
    );
    let next = frame.info();
    let g = next.global_motion.as_ref().unwrap();
    assert_eq!(next.reference_slots(), Some(&[1][..]));
    assert_eq!((g.our_ref, g.their_ref), (0, Some(0)));
    assert!(g.models[0].as_ref().unwrap().is_rot_zoom);
    for (mode, hash) in [
        (
            OutputMode::Reconstruction,
            "c9159df90cae06dd7791518ecfdea8d38a33ae071f78c34870ef270525825ab6",
        ),
        (
            OutputMode::Display,
            "e8eaa5331c3fda3eb765e9cacc1a14d9406acdf3f062b15dfc21c72247343e8d",
        ),
    ] {
        let pictures = decode_mode(&units, mode);
        assert_eq!(pictures.len(), 3);
        assert_eq!(pixel_hash(&pictures[1..]), hash);
    }
}

#[test]
fn compatible_profiles_keep_original_signaling_in_the_assembler() {
    for (byte, profile) in [
        (0x8c, Av2Profile::Main422Ip1),
        (0x90, Av2Profile::Main444Ip1),
        (0xfc, Av2Profile::Configurable),
    ] {
        for temporal in [false, true] {
            let mut ivf = if temporal {
                stream(EXPLICIT, 1, 1)
            } else {
                IVF.to_vec()
            };
            ivf[48] = byte;
            let ranges = if temporal {
                [(44, 287), (299, 552)]
            } else {
                [(44, 286), (298, 551)]
            };
            let units = assemble(&ivf, &ranges);
            verify(&units);
            for unit in units {
                let config = unit.frames()[0].config();
                assert_eq!(config.syntax().prefix.seq_profile_idc, profile);
                assert_eq!(config.sequence().encode_to_vec().unwrap()[2], byte);
            }
        }
    }
    let mut ivf = IVF.to_vec();
    ivf[48] = 0x94; // reserved profile 5
    let units = assemble(&ivf, &[(44, 286), (298, 551)]);
    assert!(matches!(
        check_unit(&units[0]),
        Err(DecodeError::Unsupported("reserved sequence profile"))
    ));
}
