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
