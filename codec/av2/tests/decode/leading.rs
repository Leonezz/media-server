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

// LEADING with explicit slot lists and a 32x32 bridge in slot 7.
// Every leading tile addresses other slots until a later overwrite.
const EXTRA_BRIDGE: &[u8] = include_bytes!("../data/avm-leading-bridge.obu");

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

#[test]
#[ignore = "requires AVM 1.0.0 avmdec on PATH"]
fn leading_tip_and_redisplays_match_avm() {
    for input in [LEADING, EXTRA_BRIDGE, &leading_bridge_tip()] {
        let stream = assemble(input, &[(0, input.len())]);
        let (_, actual) = mlayer::rendered(&stream, OutputMode::Reconstruction);
        let reference = grain::avm_output(&stream, OutputMode::Reconstruction);
        assert_eq!(actual.len(), reference.len());
        for (a, b) in actual.chunks(64).zip(reference.chunks(64)) {
            assert_eq!(a, b);
        }
    }
}
