//! AVM 1.0.0, 64x64 monochrome ramp, forward key at hint 8. Hints
//! 2, 4 and 6 use leading SEFs from the monotonic encode instead of
//! implicit output. Both versions produce the same twelve pictures.

use super::*;
use codec_av2::obu::Av2ObuType;

const LEADING: &[u8] = include_bytes!("../data/avm-leading-tip-sef.obu");

#[test]
fn leading_headers_replay_the_right_slots_and_keep_later_predictions() {
    let stream = assemble(LEADING, &[(0, LEADING.len())]);
    assert_eq!(stream.len(), 12);
    assert_eq!(
        stream[1].frames()[0].header().obu_type,
        Av2ObuType::OpenLoopKey
    );
    for (tu, slot) in [(3, 3), (5, 2), (7, 6)] {
        let frame = &stream[tu].frames()[0];
        assert_eq!(frame.header().obu_type, Av2ObuType::LeadingSef);
        assert_eq!(frame.info().frame_to_show_map_idx, Some(slot));
    }
    let tip = &stream[4].frames()[0];
    assert_eq!(tip.header().obu_type, Av2ObuType::LeadingTip);
    assert_eq!(tip.info().reference_slots(), Some(&[2, 3, 4, 0, 1][..]));
    assert_eq!(tip.info().refresh_mask(), Some(1 << 5));
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let (ids, samples) = mlayer::rendered(&stream, mode);
        assert_eq!(ids, [1, 6, 5, 8, 4, 11, 10, 13, 3, 15, 16, 14]);
        assert_eq!(
            format!("{:x}", Sha256::digest(samples)),
            "25fc3177d9387f6317926611e3097c17d4d81846ecc5599df58733e542babfcb"
        );
    }
}

// An MFH with only the two IDs set. The first leading SEF selects it
// (cur_mfh_id = 1) instead of signalling sequence header 0 directly.
const MFH_ONE: &[u8] = &[2, 0x0c, 0xc2];

fn leading_mfh(repeat: usize) -> Vec<u8> {
    [
        &LEADING[..25],
        MFH_ONE,
        &LEADING[25..repeat],
        if repeat == 25 { &[] } else { MFH_ONE },
        &LEADING[repeat..255],
        &[2, 0x2c, 0x4f],
        &LEADING[258..],
    ]
    .concat()
}

#[test]
fn a_pre_open_multi_frame_header_is_visible_only_to_leading_frames() {
    use codec_av2::{assembly::Av2AssemblyError, errors::Av2CodecError};

    for (repeat, source) in [(25, 25), (101, 104), (208, 211)] {
        let data = leading_mfh(repeat);
        let mut parser = Av2TemporalAssembler::default();
        let mut offset = 0;
        let mut units = Vec::new();
        for obu in Av2ObuStream::decode_exact(&data[..]).unwrap().obus {
            let n = obu.encoded_len();
            if let Some(unit) = parser.push(offset, obu).unwrap() {
                let kind = unit.frames()[0].header().obu_type;
                if kind == Av2ObuType::OpenLoopKey {
                    assert_eq!(parser.parameter_offsets().any(|v| v == 25), repeat != 101);
                }
                units.push(unit);
            }
            offset += n;
        }
        units.extend(parser.finish().unwrap());
        let config = units[3].frames()[0].config();
        assert_eq!(config.multi_frame_offset(), Some(source));
        assert!(!config.multi_frame_is_external());
        assert_eq!(config.sequence_offset(), 81);
        assert!(config.retained_heap_bytes() > units[1].frames()[0].config().retained_heap_bytes());
        assert_eq!(
            parser.parameter_offsets().any(|v| v == source),
            repeat == 101
        );
        let (_, pixels) = mlayer::rendered(&units, OutputMode::Display);
        assert_eq!(
            format!("{:x}", Sha256::digest(pixels)),
            "25fc3177d9387f6317926611e3097c17d4d81846ecc5599df58733e542babfcb"
        );
    }

    // The same MFH ID cannot be selected by the OLK itself or by
    // the first regular frame. Keep both complete AVM tile payloads.
    for (start, header) in [
        (
            101,
            &[0x5e, 0x14, 0xa0, 0x40, 0x71, 0x68, 0xc4, 0x02, 0][..],
        ),
        (
            327,
            &[0x15, 0x1c, 0xaa, 0x16, 0x54, 0x20, 0xe2, 0x18, 0x06, 0][..],
        ),
    ] {
        let bytes = [
            &LEADING[..25],
            MFH_ONE,
            &LEADING[25..start],
            header,
            &LEADING[start + 9..],
        ]
        .concat();
        let mut parser = Av2TemporalAssembler::default();
        let mut offset = 0;
        let result = Av2ObuStream::decode_exact(&bytes[..])
            .unwrap()
            .obus
            .into_iter()
            .try_for_each(|obu| {
                let n = obu.encoded_len();
                parser.push(offset, obu)?;
                offset += n;
                Ok(())
            });
        assert!(matches!(result, Err(Av2CodecError::Assembly {
            offset, problem: Av2AssemblyError::MissingMultiFrame(1),
        }) if offset == start + MFH_ONE.len()));
        assert_eq!(parser.parameter_offsets().count(), 0);
    }
}

// LEADING with explicit slot lists and a 32x32 bridge in slot 7.
// Every leading tile addresses other slots until a later overwrite.
const EXTRA_BRIDGE: &[u8] = include_bytes!("../data/avm-leading-bridge.obu");

// Repack the same AVM frames. T3 has explicit temporal dependencies.
// In the two-M version the leading frames are M1/T1, the bridge is
// selected in slot 7 and the last M0 picture waits for bitstream end.
const TEMPORAL: &[u8] = include_bytes!("../data/avm-leading-t3.obu");
const EMBEDDED: &[u8] = include_bytes!("../data/avm-leading-m1.obu");

#[test]
fn layered_open_keys_retain_the_leading_sources_and_release_the_last_picture_once() {
    for (data, layer, expected, tail, digest) in [
        (
            TEMPORAL,
            (0, 3),
            [1, 6, 5, 8, 4, 11, 10, 13, 3, 15, 16, 14],
            &[][..],
            "25fc3177d9387f6317926611e3097c17d4d81846ecc5599df58733e542babfcb",
        ),
        (
            EMBEDDED,
            (1, 1),
            [1, 7, 6, 9, 5, 12, 11, 14, 4, 16, 17, 15],
            &[15][..],
            "7f35b1b216a97aa77becf94d1359bfa952e1aa5b9d295494b0c492e5e5cec14b",
        ),
    ] {
        let stream = assemble(data, &[(0, data.len())]);
        let tip = stream[4].frames()[0].header();
        assert_eq!(tip.obu_type, Av2ObuType::LeadingTip);
        assert_eq!((tip.mlayer_id(), tip.tlayer_id()), layer);
        let mut order = codec_av2::assembly::Av2OutputOrder::default();
        let mut base = 0;
        for unit in &stream {
            order.observe_unit(unit, |i| base + i).unwrap();
            base += unit.frames().len();
        }
        assert_eq!(order.finish(), tail);
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (ids, samples) = mlayer::rendered(&stream, mode);
            assert_eq!(ids, expected);
            assert_eq!(format!("{:x}", Sha256::digest(samples)), digest);
        }
    }
}

fn leading_bridge_tip() -> Vec<u8> {
    // Show slot 7 before and after the OLK. Its 64x64 reconstruction
    // contributes the past reference for the leading TIP at hint 3.
    [
        &LEADING[..66],
        &[4, 0x4c, 0x8f, 0xff, 0xfc, 3, 0x30, 0xf8, 4],
        &LEADING[76..206],
        &[1, 8, 3, 0x2c, 0xf8, 0x0c],
        &LEADING[258..267],
        &LEADING[325..],
    ]
    .concat()
}

#[test]
fn an_open_key_keeps_a_bridge_for_leading_redisplay_and_tip() {
    let data = leading_bridge_tip();
    let stream = assemble(&data, &[(0, data.len())]);
    assert_eq!(stream[0].frames()[1].info().refresh_mask(), Some(128));
    assert_eq!(
        stream[1].frames()[0].header().obu_type,
        Av2ObuType::OpenLoopKey
    );
    let show = &stream[2].frames()[0];
    assert_eq!(show.header().obu_type, Av2ObuType::LeadingSef);
    assert_eq!(show.info().frame_to_show_map_idx, Some(7));
    let tip = &stream[3].frames()[0];
    assert_eq!(tip.header().obu_type, Av2ObuType::LeadingTip);
    assert_eq!(tip.info().reference_slots(), Some(&[7, 0, 1][..]));
    assert_eq!(
        tip.info().prediction.unwrap().tip_reference_pair,
        Some([0, 1])
    );
    assert_eq!(
        stream[4].frames()[0].info().reference_slots(),
        Some(&[0, 1][..])
    );
    let unrelated = assemble(EXTRA_BRIDGE, &[(0, EXTRA_BRIDGE.len())]);
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let (ids, samples) = mlayer::rendered(&stream, mode);
        assert_eq!(ids, [1, 1, 6, 4, 8, 9, 7]);
        assert_eq!(
            format!("{:x}", Sha256::digest(samples)),
            "922edd037a139c18a86bb902cef5d72c2f2d5026fb120871a26bbc40b994069f"
        );
        let (ids, samples) = mlayer::rendered(&unrelated, mode);
        assert_eq!(ids, [1, 7, 6, 9, 5, 12, 11, 14, 4, 16, 17, 15]);
        assert_eq!(
            format!("{:x}", Sha256::digest(samples)),
            "7f35b1b216a97aa77becf94d1359bfa952e1aa5b9d295494b0c492e5e5cec14b"
        );
    }
}

// §§5.18.2, 7.4.4. A bridge refreshes slot 7 in the open-key TU
// or starts the first regular TU itself. A later regular frame and
// another bridge must see the surviving slot in either case.
fn bridge_at_open_key_boundary(first: bool) -> Vec<u8> {
    let s = EXTRA_BRIDGE;
    let mut data = if first {
        [&s[..206], &[1, 8], &s[66..71], &[3, 0x30, 0xf8, 0x4c]].concat()
    } else {
        [&s[..195], &s[66..71], &s[195..206]].concat()
    };
    data.extend_from_slice(&s[342..367]);
    data.extend_from_slice(&[1, 8, 4, 0x4c, 0xf3, 0xef, 0xc0, 3, 0x30, 0xf8, 0x64]);
    data
}

#[test]
fn a_regular_bridge_refresh_survives_the_open_key_boundary() {
    for (first, expected) in [
        (
            false,
            "86ac227d10649320fa82a564655fd44431eb0882fe3fe0bf4edd03da1b959c1b",
        ),
        (
            true,
            "6a55fa31dfbcc8fe8c384c51eb63edf804f855075306ece5755fcf8903aa0e71",
        ),
    ] {
        let data = bridge_at_open_key_boundary(first);
        let stream = assemble(&data, &[(0, data.len())]);
        let update = &stream[if first { 2 } else { 1 }].frames()[usize::from(!first)];
        assert_eq!(update.info().bridge_frame_ref_idx, Some(0));
        assert_eq!(update.info().refresh_mask(), Some(1 << 7));
        assert_eq!(
            stream.last().unwrap().frames()[0]
                .info()
                .bridge_frame_ref_idx,
            Some(7)
        );
        // No external Picture holds the underlying slot alive.
        let mut decoder = Decoder::default();
        for unit in &stream {
            for i in 0..unit.frames().len() {
                decoder.decode_frame(unit, i).unwrap();
            }
        }
        let (_, bytes) = mlayer::rendered(&stream, OutputMode::Display);
        assert_eq!(format!("{:x}", Sha256::digest(bytes)), expected);
    }
}

#[test]
#[ignore = "requires AVM 1.0.0 avmdec on PATH"]
fn leading_tip_and_redisplays_match_avm() {
    for input in [
        LEADING,
        EXTRA_BRIDGE,
        &leading_mfh(25),
        &leading_bridge_tip(),
        &bridge_at_open_key_boundary(false),
        &bridge_at_open_key_boundary(true),
        TEMPORAL,
        EMBEDDED,
    ] {
        let stream = assemble(input, &[(0, input.len())]);
        let (_, actual) = mlayer::rendered(&stream, OutputMode::Reconstruction);
        let reference = grain::avm_output(&stream, OutputMode::Reconstruction);
        assert_eq!(actual.len(), reference.len());
        for (a, b) in actual.chunks(64).zip(reference.chunks(64)) {
            assert_eq!(a, b);
        }
    }
}

// AVM 1.0.0, 64x64 I420, --enable-fwd-kf=1, key distance 16,
// min/max GF interval 8. The OLK at hint 16 precedes hints 9..15.
const FWD: &[u8] = include_bytes!("../data/avm-fwd.obu");
const LONG_TERM: &[u8] = include_bytes!("../data/avm-fwd-lt.obu");

// §7.3.9.1. A non-output CLK supplies LT0 before the actual OLK. The
// short vector has a fully decodable leading frame. The longer AVM vector
// also uses slots which were never delivered at this entry point.
const IMPORT_WARM: &[u8] = include_bytes!("../data/avm-olk-warm.obu");
const IMPORT_SHORT: &[u8] = include_bytes!("../data/avm-olk-import.obu");
const IMPORT_LONG: &[u8] = include_bytes!("../data/avm-olk-import-long.obu");

const IMPORTS: &[(&[u8], &[u8], usize, &str)] = &[
    (
        IMPORT_SHORT,
        IMPORT_WARM,
        1,
        "d3dbe673d43f961be4a01d435529cae8c773635b3ff5dac80fb27077995498c2",
    ),
    (
        IMPORT_LONG,
        LONG_TERM,
        7,
        "cc7a266a812a4f02c5df8008680d5e23d72f374ffd9a4efdef76b46f5437adb6",
    ),
];

#[test]
fn repeated_base_sequence_with_explicit_layers_keeps_external_open_and_ras_headers() {
    use codec_av2::obu::Av2ObuHeader;
    use wire_codec::WireEncode;

    // AVM 1.0.0 with the same SH supplied again at the access point.
    for (input, digest) in [
        (
            IMPORT_WARM,
            "24479ffe91063a0701733a2f5feef484001c77d6b4df81604f06f7456bff1d55",
        ),
        (
            &include_bytes!("../data/avm-ras-start.obu")[..],
            "8e2f6a301e15730d62d9be4e153859251ff128d23b4db432909d584b9207bde9",
        ),
    ] {
        let mut obus = Av2ObuStream::decode_exact(input).unwrap().obus;
        let external = obus.remove(4); // second TU, after its TD
        assert_eq!(obus[1], external);
        let header = Av2ObuHeader::try_new(Av2ObuType::SequenceHeader, 0, Some((0, 0))).unwrap();
        obus[1] = Av2Obu::try_new(header, external.payload().clone()).unwrap();
        let mut parser = Av2TemporalAssembler::default();
        parser
            .install_external_parameters(10000, std::slice::from_ref(&external))
            .unwrap();
        let mut offset = 0;
        let mut stream = Vec::new();
        for obu in &obus {
            stream.extend(parser.push(offset, obu.clone()).unwrap());
            offset += obu.encoded_len();
        }
        stream.extend(parser.finish().unwrap());
        let first = stream[0].config().unwrap();
        let next = stream[1].config().unwrap();
        assert_eq!(first.sequence_offset(), 2);
        assert_eq!(first.sequence(), &obus[1]);
        assert_eq!(next.sequence_offset(), 10000);
        assert_eq!(next.sequence(), &external);
        assert!(next.sequence_is_external());
        assert!(!next.same_decoder_config(first));
        let wire: Vec<_> = stream
            .iter()
            .flat_map(|u| u.obus())
            .flat_map(|r| r.obu.encode_to_vec().unwrap())
            .collect();
        assert_eq!(wire, Av2ObuStream { obus }.encode_to_vec().unwrap());
        let (_, samples) = mlayer::rendered(&stream, OutputMode::Reconstruction);
        assert_eq!(format!("{:x}", Sha256::digest(samples)), digest);
    }
}

#[test]
fn a_new_closed_sequence_replaces_external_motion_tools_for_native_replay() {
    let seq = Av2Obu::decode_exact(&IMPORT_WARM[2..26]).unwrap();
    let key = Av2Obu::decode_exact(&IMPORT_WARM[26..46]).unwrap();
    let mut bytes = IMPORT_WARM[2..26].to_vec();
    bytes[19] ^= 0x40; // enable_global_motion, unused by the intra picture
    let changed = Av2Obu::decode_exact(&bytes[..]).unwrap();
    let mut parser = Av2TemporalAssembler::default();
    parser
        .install_external_parameters(10000, std::slice::from_ref(&seq))
        .unwrap();
    let first = parser.assemble_external_unit(2, vec![key.clone()]).unwrap();
    let replacement = vec![changed, key];
    let second = parser
        .assemble_external_unit(24, replacement.clone())
        .unwrap();
    let before = first.config().unwrap();
    let after = second.config().unwrap();
    assert_ne!(
        before.syntax().sequence_inter_config.enable_global_motion,
        after.syntax().sequence_inter_config.enable_global_motion
    );
    assert!(first.is_closed_random_access() && second.is_closed_random_access());
    assert!(before.sequence_is_external());
    assert_eq!(after.sequence_offset(), 24);
    assert_eq!(after.external_parameters().len(), 0);
    let cold = Av2TemporalAssembler::default()
        .assemble_external_unit(24, replacement)
        .unwrap();
    assert!(after.same_decoder_config(cold.config().unwrap()));
    let (shown, samples) = mlayer::rendered(&[first, second], OutputMode::Reconstruction);
    assert_eq!(shown, [0, 1]);
    // AVM 1.0.0, supplying the external SH before the first CLK.
    assert_eq!(
        format!("{:x}", Sha256::digest(&samples)),
        "3fb96f0d439646b98c0bc5af29a995d1b3f660384ddd5d5e411c6d0e48711891"
    );
    let (_, replay) = mlayer::rendered(&[cold], OutputMode::Reconstruction);
    assert_eq!(replay, samples[6144..]);
}

#[test]
fn imported_key_is_distinct_from_hidden_keys_shown_by_sef() {
    use codec_av2::assembly::Av2DecodeStep;
    let cases: &[(&[u8], bool, &str)] = &[
        // A hidden OLK supplies another OLK. Its one leading TU is skipped.
        (
            include_bytes!("../data/avm-olk-imported-open.obu"),
            true,
            "96cd91f45f2a5aaee7624926f6dd506e307fd80a9bd6d72e186797c906457087",
        ),
        // A same-layer SEF resolves a hidden key inside the first TU,
        // before the next P or the visible M7 key respectively.
        (
            include_bytes!("../data/avm-olk-hidden-sef.obu"),
            false,
            "d3dbe673d43f961be4a01d435529cae8c773635b3ff5dac80fb27077995498c2",
        ),
        (
            include_bytes!("../data/avm-multi-hidden-sef.obu"),
            false,
            "c2f335e5878f512ffc534a4e1458e4a764d98e57c67048a7b5f95a6dca8baf1a",
        ),
    ];
    for &(data, skip, digest) in cases {
        let units = assemble(data, &[(0, data.len())]);
        assert_eq!(
            units
                .iter()
                .filter(|u| u.decode_step() == Av2DecodeStep::DiscardLeading)
                .count(),
            usize::from(skip)
        );
        for mode in [OutputMode::Display, OutputMode::Reconstruction] {
            let (_, bytes) = mlayer::rendered(&units, mode);
            assert_eq!(format!("{:x}", Sha256::digest(&bytes)), digest);
        }
    }
}

#[test]
fn imported_key_does_not_hide_the_open_entry_after_it() {
    use codec_av2::assembly::Av2DecodeStep;
    for &(input, original, leading, digest) in IMPORTS {
        let warm = assemble(original, &[(0, original.len())]);
        let cold = assemble(input, &[(0, input.len())]);
        assert_eq!(
            cold[0].frames()[0].header().obu_type,
            Av2ObuType::ClosedLoopKey
        );
        assert_eq!(
            cold[0].frames()[1].header().obu_type,
            Av2ObuType::OpenLoopKey
        );
        assert_eq!(cold[0].frames()[1].info().ref_long_term_id, [0]);
        assert_eq!(cold[0].decode_step(), Av2DecodeStep::Restart);
        for unit in &cold[1..=leading] {
            assert_eq!(unit.decode_step(), Av2DecodeStep::DiscardLeading);
        }
        assert_eq!(cold[leading + 1].decode_step(), Av2DecodeStep::Continue);
        let open = warm
            .iter()
            .position(|u| u.frames()[0].header().obu_type == Av2ObuType::OpenLoopKey)
            .unwrap();
        for (seq, late) in warm[open + 1..=open + leading]
            .iter()
            .zip(&cold[1..=leading])
        {
            assert_eq!(seq.decode_step(), Av2DecodeStep::Continue);
            assert_eq!(seq.frames()[0].header(), late.frames()[0].header());
            assert!(
                seq.obus()
                    .iter()
                    .map(|r| &r.obu)
                    .eq(late.obus().iter().map(|r| &r.obu))
            );
        }
        for mode in [OutputMode::Display, OutputMode::Reconstruction] {
            let (_, shown) = mlayer::rendered(&cold, mode);
            assert_eq!(format!("{:x}", Sha256::digest(&shown)), digest);
            let (_, all) = mlayer::rendered(&warm, mode);
            assert_eq!(shown, &all[all.len() - shown.len()..]);
        }
    }
}

#[test]
#[ignore = "requires AVM 1.0.0 avmdec on PATH"]
fn imported_key_matches_avm_sequential_tail_and_explicitly_trimmed_start() {
    for &(input, original, leading, _) in IMPORTS {
        let mode = OutputMode::Reconstruction;
        let warm = assemble(original, &[(0, original.len())]);
        let cold = assemble(input, &[(0, input.len())]);
        let (_, shown) = mlayer::rendered(&cold, mode);
        let reference = grain::avm_output(&warm, mode);
        assert_eq!(shown, &reference[reference.len() - shown.len()..]);
        let trimmed = assemble(
            input,
            &[
                (0, cold[1].obus()[0].offset),
                (cold[leading + 1].obus()[0].offset, input.len()),
            ],
        );
        assert_eq!(shown, grain::avm_output(&trimmed, mode));
    }
}

// LEADING with film_grain_params_present, an FGM in the first TU
// and slot 0 selected by the first leading output, seed 0x1234.
const PRIOR_GRAIN: &[u8] = include_bytes!("../data/avm-leading-grain.obu");

#[test]
fn an_open_entry_preserves_the_wire_but_discards_leading_frames_only_on_start() {
    use codec_av2::assembly::{Av2DecodeStep, Av2RandomAccess};
    let warm = assemble(FWD, &[(0, FWD.len())]);
    let olk = &warm[9];
    assert_eq!(olk.obus()[0].offset, 300);
    assert_eq!(olk.decode_step(), Av2DecodeStep::Continue);
    assert!(matches!(
        Decoder::default().decode_frame(olk, 0),
        Err(DecodeError::MissingReference)
    ));
    let (_, full) = mlayer::rendered(&warm, OutputMode::Display);
    assert_eq!(
        format!("{:x}", Sha256::digest(&full)),
        "56248f91af6279831da4ae8394e9677c0d69ffbc90f23d4565c56b708ff3be1c"
    );

    let cold = assemble(FWD, &[(300, FWD.len())]);
    assert_eq!(cold.len(), 11);
    assert_eq!(cold[0].random_access(), Av2RandomAccess::OpenOrSwitch);
    assert!(!cold[0].is_closed_random_access());
    assert_eq!(cold[0].decode_step(), Av2DecodeStep::Restart);
    assert!(
        cold[1..8]
            .iter()
            .all(|u| u.decode_step() == Av2DecodeStep::DiscardLeading)
    );
    assert!(
        cold[8..]
            .iter()
            .all(|u| u.decode_step() == Av2DecodeStep::Continue)
    );
    for (u, original) in cold.iter().zip(&warm[9..]) {
        assert_eq!(u.obus(), original.obus());
    }
    let trimmed = assemble(
        FWD,
        &[
            (300, cold[1].obus()[0].offset),
            (cold[8].obus()[0].offset, FWD.len()),
        ],
    );
    for stream in [&cold, &trimmed] {
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (ids, samples) = mlayer::rendered(stream, mode);
            assert_eq!(ids, [0, 2, 3, 1]);
            assert_eq!(
                format!("{:x}", Sha256::digest(&samples)),
                "cc7a266a812a4f02c5df8008680d5e23d72f374ffd9a4efdef76b46f5437adb6"
            );
            assert_eq!(samples, &full[16 * 6144..]);
        }
    }
    let mut decoder = Decoder::default();
    for (j, unit) in cold.iter().enumerate() {
        assert_eq!(
            decoder
                .decode_frame_with_blocks(unit, 0, 0)
                .unwrap()
                .is_none(),
            (1..8).contains(&j)
        );
    }
    // Dropping a physical unit from an already assembled chain still
    // invalidates continuity, even when that unit produced no pixels.
    assert!(decoder.decode_frame(&cold[0], 0).unwrap().is_some());
    assert!(matches!(
        decoder.decode_frame(&cold[2], 0),
        Err(DecodeError::MissingReference)
    ));
    assert!(decoder.decode_frame(&cold[0], 0).unwrap().is_some());
}

#[test]
fn an_open_start_cannot_invent_a_long_term_reference() {
    use codec_av2::assembly::Av2DecodeStep;
    let stream = assemble(LONG_TERM, &[(0, LONG_TERM.len())]);
    let (_, samples) = mlayer::rendered(&stream, OutputMode::Display);
    assert_eq!(
        format!("{:x}", Sha256::digest(samples)),
        "f73367ed30c9f921d081d7324b18ab698bcb13e6d262d1e26ce0383705f99571"
    );
    let cold = assemble(LONG_TERM, &[(303, LONG_TERM.len())]);
    assert_eq!(cold[0].frames()[0].info().ref_long_term_id, [0]);
    assert_eq!(cold[0].decode_step(), Av2DecodeStep::Continue);
    let mut decoder = Decoder::default();
    for unit in &cold {
        assert!(matches!(
            decoder.decode_frame(unit, 0),
            Err(DecodeError::MissingReference)
        ));
    }
}

#[test]
fn discarded_leading_sef_tip_and_grain_do_not_mutate_open_references() {
    for data in [LEADING, EXTRA_BRIDGE, TEMPORAL, EMBEDDED, PRIOR_GRAIN] {
        let warm = assemble(data, &[(0, data.len())]);
        let at = warm[1].obus()[0].offset;
        let cold = assemble(data, &[(at, data.len())]);
        assert_eq!(cold.len(), 11);
        if data == PRIOR_GRAIN {
            assert!(
                warm[2]
                    .frames()
                    .iter()
                    .any(|frame| frame.film_grain_offset() == Some(25))
            );
            assert_eq!(cold[1].obus(), warm[2].obus());
            assert!(
                cold[1]
                    .frames()
                    .iter()
                    .all(|frame| frame.film_grain().is_none())
            );
        }
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (_, samples) = mlayer::rendered(&warm, mode);
            let (_, start) = mlayer::rendered(&cold, mode);
            assert_eq!(start.len(), 4 * 4096);
            assert!(
                start == samples[samples.len() - start.len()..],
                "at={at} len={} mode={mode:?}",
                samples.len()
            );
        }
    }
}

#[test]
#[ignore = "requires AVM 1.0.0 avmdec on PATH"]
fn open_starts_match_avm_with_and_without_the_leading_units() {
    for data in [without_previous_mfh(), replaced_mfh()] {
        let units = assemble(&data, &[(0, data.len())]);
        assert_eq!(
            mlayer::rendered(&units, OutputMode::Display).1,
            grain::avm_output(&units, OutputMode::Display)
        );
    }
    for (data, at) in [
        (MULTI_TILE, 2890),
        (FWD, 300),
        (PRIOR_GRAIN, 123),
        (LEADING, 76),
        (EXTRA_BRIDGE, 75),
        (TEMPORAL, 77),
        (EMBEDDED, 77),
    ] {
        let cold = assemble(data, &[(at, data.len())]);
        let trimmed = assemble(
            data,
            &[
                (at, cold[1].obus()[0].offset),
                (cold[8].obus()[0].offset, data.len()),
            ],
        );
        for stream in [&cold, &trimmed] {
            let (_, samples) = mlayer::rendered(stream, OutputMode::Display);
            assert!(samples == grain::avm_output(stream, OutputMode::Display));
        }
    }
}

// Both cur_mfh_id=1 headers select the pre-OLK MFH of sequence 0.
// §7.4.4 does not require access to that source when joining here.
fn without_previous_mfh() -> Vec<u8> {
    let mut data = LEADING[76..].to_vec();
    data[257 - 76] = 0x4f;
    data[262 - 76..267 - 76].copy_from_slice(&[0x50, 0x36, 0xe8, 0x49, 0x40]);
    data
}

#[test]
fn missing_pre_open_multi_frame_header_keeps_the_discarded_wire_prefix() {
    let data = without_previous_mfh();
    let units = assemble(&data, &[(0, data.len())]);
    let mut seen = 0;
    for unit in &units {
        for frame in unit.frames() {
            let info = frame.info();
            if info.prefix.cur_mfh_id != Some(1) {
                continue;
            }
            assert_eq!(
                unit.decode_step(),
                codec_av2::assembly::Av2DecodeStep::DiscardLeading
            );
            assert!(frame.config().multi_frame().is_none());
            assert!(info.missing_reference_history());
            assert_eq!(info.frame_to_show_map_idx, (seen == 0).then_some(3));
            assert_eq!(info.header_bits().is_some(), seen == 0);
            assert_eq!(frame.display_size(), None);
            seen += 1;
        }
    }
    assert_eq!(seen, 2);
    let (_, output) = mlayer::rendered(&units, OutputMode::Display);
    assert_eq!(
        format!("{:x}", Sha256::digest(output)),
        "fd01774b798dbc4cdd19b4d11521e3a70a292621caa965021701440c5f4214aa"
    );
}

// The open unit declares an additional, inactive SH 1 and MFH 1 → SH 1.
// A leading unit replaces MFH 1 with one pointing at SH 0. The next
// leading unit must see that replacement, even after a cold start.
fn replaced_mfh() -> Vec<u8> {
    let mut data = without_previous_mfh();
    data.splice(208 - 76..208 - 76, MFH_ONE.iter().copied());
    data.splice(
        101 - 76..101 - 76,
        [
            0x17, 0x04, 0x40, 0x01, 0x20, 0x01, 0x57, 0xff, 0xc1, 0x98, 0, 0, 3, 0xee, 0xe6, 0x80,
            0x9a, 0xbf, 0x3b, 0xbf, 0x8a, 0xca, 0xd2, 0x00, 0x03, 0x0c, 0x50, 0x80,
        ],
    );
    data
}

#[test]
fn cold_leading_units_share_their_own_parameter_history() {
    let data = replaced_mfh();
    let units = assemble(&data, &[(0, data.len())]);
    let selected = units
        .iter()
        .flat_map(|u| u.frames())
        .filter(|f| f.info().prefix.cur_mfh_id == Some(1))
        .map(|f| f.config().multi_frame_offset())
        .collect::<Vec<_>>();
    assert_eq!(selected, [Some(160), Some(160)]);
    let (_, output) = mlayer::rendered(&units, OutputMode::Display);
    assert_eq!(
        format!("{:x}", Sha256::digest(output)),
        "fd01774b798dbc4cdd19b4d11521e3a70a292621caa965021701440c5f4214aa"
    );
}

// AVM 1.0.0, forward keys, 96×64, 64×64 superblocks, two tile
// columns and two tile groups. The first leading group lacks its DPB.
const MULTI_TILE: &[u8] = include_bytes!("../data/avm-fwd-tiles.obu");

#[test]
fn discarded_tiles_keep_their_physical_range_without_an_invented_grid() {
    let units = assemble(MULTI_TILE, &[(2890, MULTI_TILE.len())]);
    let unit = &units[1];
    let frame = &unit.frames()[0];
    assert_eq!(
        unit.decode_step(),
        codec_av2::assembly::Av2DecodeStep::DiscardLeading
    );
    let first = frame.obu_range().start;
    assert_eq!(frame.obu_range(), first..first + 2);
    assert_eq!(unit.obus()[first + 1].offset, 3777);
    assert!(matches!(frame.continuations(),[(i,None)] if *i==first+1));
    assert!(frame.info().missing_reference_history());
    assert!(frame.info().tile_groups.is_empty());
    // The missing grid only removes the check of tg_start and tg_end.
    // The outer layer and OBU type must still match the first group.
    let header = frame.header();
    let tail = &unit.obus()[first + 1].obu;
    use codec_av2::assembly::Av2AssemblyError as Problem;
    for (kind, temporal, expected) in [
        (
            header.obu_type,
            header.tlayer_id() ^ 1,
            Problem::LayerDependency,
        ),
        (
            Av2ObuType::RegularTileGroup,
            header.tlayer_id(),
            Problem::OrphanContinuation,
        ),
    ] {
        let mut parser = Av2TemporalAssembler::default();
        for record in units[0].obus().iter().chain(&unit.obus()[..=first]) {
            parser.push(record.offset, record.obu.clone()).unwrap();
        }
        let other = codec_av2::obu::Av2ObuHeader::try_new(kind, temporal, None).unwrap();
        let obu = Av2Obu::try_new(other, tail.payload().clone()).unwrap();
        parser.push(3777, obu).unwrap();
        let error = parser.finish().unwrap_err();
        assert_eq!(error.assembly_offset(), Some(3777), "{error:?}");
        assert!(matches!(
            error,
            codec_av2::errors::Av2CodecError::Assembly { problem, .. } if problem == expected
        ));
    }
    let (_, output) = mlayer::rendered(&units, OutputMode::Display);
    assert_eq!(
        format!("{:x}", Sha256::digest(output)),
        "529c21a282e658c67ab2a3e9eab661d2ddb1a588996120eabc72cb83ac6e3314"
    );
}
