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

#[test]
#[ignore = "requires AVM 1.0.0 avmdec on PATH"]
fn leading_tip_and_redisplays_match_avm() {
    let stream = assemble(LEADING, &[(0, LEADING.len())]);
    let (_, actual) = mlayer::rendered(&stream, OutputMode::Reconstruction);
    let reference = grain::avm_output(&stream, OutputMode::Reconstruction);
    assert_eq!(actual.len(), reference.len());
    for (a, b) in actual.chunks(64).zip(reference.chunks(64)) {
        assert_eq!(a, b);
    }
}
