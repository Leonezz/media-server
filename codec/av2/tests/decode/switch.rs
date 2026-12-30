use super::*;
use codec_av2::{
    decode::check_unit,
    frame::{Av2FrameContext, Av2FrameInfo, Av2ReferenceSources, Av2ReferenceState},
    obu::Av2ObuType,
};
use wire_codec::{BitHit, BitPos, SyntaxValue, WireEncode, WireInspectWith};

const TD: &[u8] = &[0x01, 0x08];

// 64x64 I420, two switch modes and an optional retained LT0. The VCL
// payloads are identical across modes. Skip the initial closed key to
// model random access; AVM's file reader itself expects a leading key.
#[path = "../support/local_ras.rs"]
mod local_ras;
use local_ras::{
    LAYERED_CUT, RAS_CUT, RAS_START, hidden_intra_ras, layered_hidden_intra_ras, local_bridge_ras,
    local_predictions_ras, local_tip_ras, lower_output_ras, lower_redisplay_ras,
};

const RAS_RETAINED: &[u8] = include_bytes!("../data/avm-ras-retained.obu");
const RAS_IMPORT: &[u8] = include_bytes!("../data/avm-ras-import.obu");

// §7.3.9.1. With no preceding CLK, only the tile of the hidden OLK
// changes between these AVM vectors. RAS and P both predict from LT0,
// and the last SEF presents that same slot.
const OPEN_71: &[u8] = include_bytes!("../data/avm-ras-inter-71.obu");
const OPEN_113: &[u8] = include_bytes!("../data/avm-ras-inter-113.obu");

#[test]
fn ras_entry_can_import_an_open_key_and_reuse_it_after_the_switch() {
    use codec_av2::assembly::Av2DecodeStep;
    assert_eq!(&OPEN_71[..36], &OPEN_113[..36]);
    assert_eq!(&OPEN_71[47..], &OPEN_113[47..]);
    // Same tile and reference, with ref_long_term_id = [0, 0].
    let mut twice = OPEN_71.to_vec();
    twice.splice(
        47..58,
        [0x0c, 0x54, 0xe4, 4, 0x11, 0x1f, 0xfe, 0x42, 0, 0x78, 3, 0],
    );
    let dark = "254183cfd7f3da637b8e99a6e0da018c753264a8e079a1c22016b52cbcb023be";
    for (data, ids, digest) in [
        (OPEN_71, &[0u8][..], dark),
        (
            OPEN_113,
            &[0][..],
            "a13deec310855bef1b717e0ea1f0da88bda37fff159e7659486dc92d28f01fdc",
        ),
        (&twice, &[0, 0][..], dark),
    ] {
        let units = assemble(data, &[(0, data.len())]);
        assert_eq!(
            units[0].frames()[0].header().obu_type,
            Av2ObuType::OpenLoopKey
        );
        assert_eq!(units[0].frames()[1].info().ref_long_term_id, ids);
        assert_eq!(units[0].frames()[1].info().refresh_mask(), Some(0xfe));
        assert_eq!(units[0].decode_step(), Av2DecodeStep::Restart);
        let (shown, pixels) = mlayer::rendered(&units, OutputMode::Reconstruction);
        assert_eq!(shown, [1, 2, 0]);
        assert_eq!(format!("{:x}", Sha256::digest(&pixels)), digest);
    }

    twice[50] ^= 8; // [0, 1]. The tile still uses only LT 0.
    let partial = assemble(&twice, &[(0, twice.len())]);
    let frames = partial[0].frames();
    assert_eq!(frames[0].info().long_term_id_plus_1, Some(1));
    assert_eq!(frames[0].info().refresh_mask(), Some(1));
    assert_eq!(frames[1].info().ref_long_term_id, [0, 1]);
    assert_eq!(partial[0].decode_step(), Av2DecodeStep::Continue);
    // The incomplete group must not be accepted even at its hidden start.
    assert!(matches!(
        Decoder::default().decode_frame(&partial[0], 0),
        Err(DecodeError::MissingReference)
    ));
}

#[test]
#[ignore = "requires AVM 1.0.0 avmdec on PATH"]
fn ras_entry_matches_avm_through_inter_prediction_and_explicit_redisplay() {
    for data in [OPEN_71, OPEN_113] {
        let stream = assemble(data, &[(0, data.len())]);
        let mode = OutputMode::Reconstruction;
        assert_eq!(
            mlayer::rendered(&stream, mode).1,
            grain::avm_output(&stream, mode)
        );
    }
}

#[test]
fn ras_entry_preserves_keys_from_both_sides_of_a_hidden_open_key() {
    // Hidden CLK (LT0, slot 3) and OLK (LT1, slot 4). The RAS predicts
    // from slot 4 and SEF in the next unit still needs slot 3.
    let data = include_bytes!("../data/avm-ras-import-mixed.obu");
    let units = assemble(data, &[(0, data.len())]);
    assert_eq!(units.len(), 2);
    assert_eq!(units[0].frames()[2].info().ref_long_term_id, [0, 1]);
    let (shown, pixels) = mlayer::rendered(&units, OutputMode::Reconstruction);
    assert_eq!(shown, [2, 0]);
    assert_eq!(
        format!("{:x}", Sha256::digest(&pixels)),
        "640281bac77bf368f96068d607001f2d6b7194c411476f3e27de39ee1fef7bf1"
    );
}

fn ras_modes() -> [Vec<u8>; 2] {
    let mut unrestricted = RAS_START.to_vec();
    unrestricted[143] ^= 0x10; // restricted_prediction_switch
    [RAS_START.to_vec(), unrestricted]
}

#[test]
fn ras_entry_without_retained_keys_reconstructs_both_switch_modes() {
    use codec_av2::assembly::{Av2DecodeStep, Av2RandomAccess};

    for bytes in ras_modes() {
        let warm = assemble(&bytes, &[(0, bytes.len())]);
        assert_eq!(warm.len(), 3);
        assert_eq!(warm[1].decode_step(), Av2DecodeStep::Continue);
        let cold = assemble(&bytes, &[(RAS_CUT, bytes.len())]);
        assert_eq!(cold.len(), 2);
        assert_eq!(cold[0].random_access(), Av2RandomAccess::OpenOrSwitch);
        assert!(!cold[0].is_closed_random_access());
        assert!(cold[0].frames()[0].info().ref_long_term_id.is_empty());
        assert_eq!(cold[0].decode_step(), Av2DecodeStep::Restart);
        assert_eq!(cold[1].decode_step(), Av2DecodeStep::Continue);
        let pictures = decode(&cold);
        assert_eq!(pictures.len(), 2);
        assert_eq!(
            pixel_hash(&pictures),
            "96cd91f45f2a5aaee7624926f6dd506e307fd80a9bd6d72e186797c906457087"
        );
        assert_eq!(pixel_hash(&pictures), pixel_hash(&decode(&warm)[1..]));
    }
}

#[test]
fn ras_entry_includes_the_lower_layers_output() {
    use codec_av2::assembly::{Av2DecodeStep, Av2Output, Av2RandomAccess};

    for (implicit, output) in [(false, Av2Output::Immediate), (true, Av2Output::Implicit)] {
        let bytes = lower_output_ras(implicit);
        let warm = assemble(&bytes, &[(0, bytes.len())]);
        assert_eq!(warm[1].decode_step(), Av2DecodeStep::Continue);
        let cold = assemble(&bytes, &[(LAYERED_CUT, bytes.len())]);
        assert_eq!(cold[0].frames()[0].output(), output);
        assert_eq!(cold[0].frames()[1].header().mlayer_id(), 7);
        assert_eq!(cold[0].random_access(), Av2RandomAccess::OpenOrSwitch);
        assert_eq!(cold[0].decode_step(), Av2DecodeStep::Restart);
        let (ids, pixels) = mlayer::rendered(&cold, OutputMode::Reconstruction);
        assert_eq!(ids, [0, 1]);
        assert_eq!(
            format!("{:x}", Sha256::digest(&pixels)),
            "c2f335e5878f512ffc534a4e1458e4a764d98e57c67048a7b5f95a6dca8baf1a"
        );
    }
}

#[test]
fn ras_entry_reconstructs_local_bridge_tip_and_lower_layer_redisplay() {
    use codec_av2::assembly::{Av2DecodeStep, Av2RandomAccess};

    let switched = "96cd91f45f2a5aaee7624926f6dd506e307fd80a9bd6d72e186797c906457087";
    for (bytes, cut, producers, digest) in [
        (local_bridge_ras(), RAS_CUT, [2, 3], switched),
        (local_tip_ras(), RAS_CUT, [3, 4], switched),
        (
            lower_redisplay_ras(false),
            LAYERED_CUT,
            [0, 2],
            "c2f335e5878f512ffc534a4e1458e4a764d98e57c67048a7b5f95a6dca8baf1a",
        ),
        (
            lower_redisplay_ras(true),
            LAYERED_CUT,
            [1, 3],
            "2204d50375f7808280c54af6249b5e46ae9f084a3895f928fe67773685e7096f",
        ),
    ] {
        let warm = assemble(&bytes, &[(0, bytes.len())]);
        assert_eq!(warm[1].decode_step(), Av2DecodeStep::Continue);
        let cold = assemble(&bytes, &[(cut, bytes.len())]);
        assert_eq!(cold[0].random_access(), Av2RandomAccess::OpenOrSwitch);
        assert_eq!(cold[0].decode_step(), Av2DecodeStep::Restart);
        let (shown, pixels) = mlayer::rendered(&cold, OutputMode::Reconstruction);
        assert_eq!(shown, producers);
        assert_eq!(format!("{:x}", Sha256::digest(pixels)), digest);
        // Include hidden pictures that RAS replaces before display.
        let pictures = decode(&cold);
        let sequential = decode(&warm);
        assert_eq!(
            pixel_hash(&pictures),
            pixel_hash(&sequential[warm[0].frames().len()..])
        );
    }
}

#[test]
fn ras_entry_rejects_bridge_tip_and_redisplay_that_need_an_earlier_key() {
    use codec_av2::assembly::Av2DecodeStep;

    // Change just one reference to the preceding CLK (slot 0, or M0's
    // slot 3 in the layered streams). Sequential decoding still succeeds.
    for (mut bytes, cut, pos, mask, frame) in [
        (local_bridge_ras(), RAS_CUT, 164, 0x10, 1),
        (local_tip_ras(), RAS_CUT, 182, 0x02, 2),
        (lower_redisplay_ras(false), LAYERED_CUT, 271, 0x10, 1),
        (lower_redisplay_ras(true), LAYERED_CUT, 277, 0x10, 2),
    ] {
        bytes[pos] ^= mask;
        let warm = assemble(&bytes, &[(0, bytes.len())]);
        assert_eq!(
            mlayer::rendered(&warm, OutputMode::Reconstruction).0.len(),
            warm[0].frames().len() + 2
        );
        let cold = assemble(&bytes, &[(cut, bytes.len())]);
        assert!(cold[0].frames()[frame].info().missing_reference_history());
        assert_eq!(cold[0].decode_step(), Av2DecodeStep::Continue);
        assert!(matches!(
            check_unit(&cold[0]),
            Err(DecodeError::MissingReference)
        ));
    }
}

#[test]
fn ras_entry_resolves_local_predictions_but_never_guesses_prior_slots() {
    use codec_av2::assembly::Av2DecodeStep;

    for explicit in [false, true] {
        let bytes = local_predictions_ras(explicit);
        let warm = assemble(&bytes, &[(0, bytes.len())]);
        assert_eq!(warm[1].decode_step(), Av2DecodeStep::Continue);
        let cold = assemble(&bytes, &[(RAS_CUT, bytes.len())]);
        let info = cold[0].frames()[2].info();
        let params = info.parameters.as_ref().unwrap();
        assert_eq!(params.found_ref, [true]);
        assert_eq!(params.primary_ref_frame, explicit.then_some(0));
        assert_eq!(info.primary_reference(), Some(0));
        assert_eq!(
            info.reference_slots(),
            Some([if explicit { 2 } else { 0 }].as_slice())
        );
        assert_eq!(cold[0].decode_step(), Av2DecodeStep::Restart);
        // Compare hidden reconstructions too. RAS itself overwrites them.
        let pictures = decode(&cold);
        assert_eq!(pixel_hash(&pictures), pixel_hash(&decode(&warm)[1..]));
        assert_eq!(
            pixel_hash(&pictures),
            "5700a0bb12650ec87e2eab20acca455c91ccad86f177ca59fd3da80f533199bf"
        );

        let unresolved = if explicit { 1 } else { 2 };
        let bytes = local_ras::unresolved_predictions_ras(explicit);
        let warm = assemble(&bytes, &[(0, bytes.len())]);
        assert_eq!(decode(&warm).len(), 6);
        let cold = assemble(&bytes, &[(RAS_CUT, bytes.len())]);
        let info = cold[0].frames()[unresolved].info();
        assert!(info.missing_reference_history());
        assert_eq!(cold[0].decode_step(), Av2DecodeStep::Continue);
        assert!(matches!(
            check_unit(&cold[0]),
            Err(DecodeError::MissingReference)
        ));
    }
}

#[test]
fn hidden_intra_before_ras_starts_the_whole_layer_without_a_prior_key() {
    use codec_av2::assembly::{Av2DecodeStep, Av2Output, Av2RandomAccess};

    for (bytes, cut, expected) in [
        (
            hidden_intra_ras(RAS_START),
            RAS_CUT,
            "96cd91f45f2a5aaee7624926f6dd506e307fd80a9bd6d72e186797c906457087",
        ),
        (
            layered_hidden_intra_ras(),
            LAYERED_CUT,
            "ebdd0192f83fb684601afdab3018e67458094b43630f59ef98093750ab6c43dc",
        ),
    ] {
        let warm = assemble(&bytes, &[(0, bytes.len())]);
        assert_eq!(warm[1].decode_step(), Av2DecodeStep::Continue);
        let cold = assemble(&bytes, &[(cut, bytes.len())]);
        let first = &cold[0].frames()[0];
        assert_eq!(first.output(), Av2Output::NotOutput);
        assert_eq!(first.info().frame_is_inter, Some(false));
        assert_eq!(first.info().refresh_mask(), Some(2));
        assert_eq!(cold[0].frames()[1].header().obu_type, Av2ObuType::RasFrame);
        assert_eq!(cold[0].random_access(), Av2RandomAccess::OpenOrSwitch);
        assert_eq!(cold[0].decode_step(), Av2DecodeStep::Restart);
        let (ids, pixels) = mlayer::rendered(&cold, OutputMode::Reconstruction);
        assert_eq!(ids, [1, 2]);
        assert_eq!(format!("{:x}", Sha256::digest(&pixels)), expected);
        let (_, sequential) = mlayer::rendered(&warm, OutputMode::Reconstruction);
        assert!(sequential.ends_with(&pixels));
    }
}

#[test]
fn hidden_intra_before_ras_does_not_supply_missing_history() {
    use codec_av2::assembly::{Av2DecodeStep, Av2RandomAccess};

    // Warm decoding keeps LT0, used by the inter picture after the RAS.
    let retained = hidden_intra_ras(RAS_RETAINED);
    let warm = assemble(&retained, &[(0, retained.len())]);
    assert_eq!(warm[1].decode_step(), Av2DecodeStep::Continue);
    assert_eq!(warm[2].frames()[0].info().reference_slots(), Some(&[0][..]));
    let (shown, samples) = mlayer::rendered(&warm, OutputMode::Reconstruction);
    assert_eq!(shown, [0, 2, 3]);
    assert_eq!(
        format!("{:x}", Sha256::digest(samples)),
        "7b746577da4716c29cd99faeb8dd9a16b8aa0a92c3c7773eaa8a259e3f70b173"
    );
    let cut = assemble(&retained, &[(RAS_CUT, retained.len())]);
    assert_eq!(cut[0].frames()[1].info().ref_long_term_id, [0]);
    assert_eq!(cut[0].decode_step(), Av2DecodeStep::Continue);
    assert!(matches!(
        Decoder::default().decode_frame(&cut[0], 0),
        Err(DecodeError::MissingReference)
    ));

    // A regular P can use the freshly written slot 1, but it is not a RAS.
    let mut regular = hidden_intra_ras(RAS_START);
    let mut delta = RAS_START[166..].to_vec();
    delta[5] |= 4;
    regular.splice(162.., delta);
    let cut = assemble(&regular, &[(RAS_CUT, regular.len())]);
    assert_eq!(cut[0].frames()[1].info().reference_slots(), Some(&[1][..]));
    assert_eq!(cut[0].random_access(), Av2RandomAccess::NotSignalled);
    assert_eq!(cut[0].decode_step(), Av2DecodeStep::Continue);
}

#[test]
fn hidden_intra_before_ras_respects_frame_and_metadata_dependencies() {
    use codec_av2::{
        assembly::{Av2DecodeStep, Av2RandomAccess},
        errors::Av2CodecError,
        obu::Av2ObuHeader,
    };

    // The hidden inter frame inherits its size from the preceding CLK.
    let inter = [
        &RAS_START[..141],
        &[0x0e, 0x1c, 0xf2, 4, 2, 0x91, 0x88, 0x3b, 0x87, 0x80, 0x18],
        &RAS_START[177..],
        &RAS_START[141..],
    ]
    .concat();
    let warm = assemble(&inter, &[(0, inter.len())]);
    let inherited = warm[1].frames()[0].info().parameters.as_ref().unwrap();
    assert_eq!(inherited.found_ref, [true]);
    let cut = assemble(&inter, &[(RAS_CUT, inter.len())]);
    assert!(cut[0].frames()[0].info().missing_reference_history());
    assert_eq!(cut[0].decode_step(), Av2DecodeStep::Continue);

    let mut unknown = hidden_intra_ras(RAS_START);
    let metadata = Av2Obu::try_new(
        Av2ObuHeader::new(Av2ObuType::MetadataShort),
        bytes::Bytes::from_static(&[0, 3, 0x41, 1, 0x80]),
    )
    .unwrap();
    unknown.splice(141..141, metadata.encode_to_vec().unwrap());
    let cut = assemble(&unknown, &[(RAS_CUT, unknown.len())]);
    assert_eq!(cut[0].random_access(), Av2RandomAccess::RequiresContext);
    assert_eq!(cut[0].decode_step(), Av2DecodeStep::Continue);

    // §6.17 requires the switch to refresh the hidden short-term slot.
    let mut bad = layered_hidden_intra_ras();
    bad[273] ^= 4;
    for from in [0, LAYERED_CUT] {
        let Err(Av2CodecError::FrameHeader { offset, source }) = bridge::assemble(&bad[from..])
        else {
            panic!("missing refresh error")
        };
        assert_eq!(offset, 268 - from);
        assert!(matches!(
            *source,
            Av2CodecError::InvalidField {
                field: "refresh_frame_flags",
                value: 1
            }
        ));
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn ordinary_prefixes_before_ras_preserve_the_avm_output_suffix() {
    let mode = OutputMode::Reconstruction;
    for (bytes, cut, keys) in [
        (hidden_intra_ras(RAS_START), RAS_CUT, 1),
        (layered_hidden_intra_ras(), LAYERED_CUT, 2),
        (lower_output_ras(false), LAYERED_CUT, 2),
        (lower_output_ras(true), LAYERED_CUT, 2),
        (local_predictions_ras(false), RAS_CUT, 1),
        (local_predictions_ras(true), RAS_CUT, 1),
        (local_bridge_ras(), RAS_CUT, 1),
        (local_tip_ras(), RAS_CUT, 1),
        (lower_redisplay_ras(false), LAYERED_CUT, 2),
        (lower_redisplay_ras(true), LAYERED_CUT, 2),
    ] {
        let reference = grain::avm_output(&assemble(&bytes, &[(0, bytes.len())]), mode);
        let cold = assemble(&bytes, &[(cut, bytes.len())]);
        assert_eq!(
            mlayer::rendered(&cold, mode).1,
            &reference[keys * 64 * 64 * 3 / 2..]
        );
    }
}

#[test]
fn ras_entry_requires_the_declared_key_even_when_only_the_following_picture_uses_it() {
    use codec_av2::assembly::Av2DecodeStep;

    let cut = assemble(RAS_RETAINED, &[(RAS_CUT, RAS_RETAINED.len())]);
    assert_eq!(cut[0].frames()[0].info().ref_long_term_id, [0]);
    assert_eq!(cut[0].decode_step(), Av2DecodeStep::Continue);
    assert!(matches!(
        Decoder::default().decode_frame(&cut[0], 0),
        Err(DecodeError::MissingReference)
    ));
    let imported = assemble(RAS_IMPORT, &[(0, RAS_IMPORT.len())]);
    assert_eq!(imported[0].frames().len(), 2);
    assert_eq!(imported[0].decode_step(), Av2DecodeStep::Restart);
    let pixels = mlayer::rendered(&imported, OutputMode::Reconstruction).1;
    assert_eq!(
        format!("{:x}", Sha256::digest(&pixels)),
        "ab6e78cd177704df531b048899ff4e93e9836c72e7d4d6d836b1d6c629ba2fd1"
    );
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn ras_entry_matches_the_reference_after_a_warm_key_or_explicit_import() {
    let mode = OutputMode::Reconstruction;
    for bytes in ras_modes() {
        let reference = grain::avm_output(&assemble(&bytes, &[(0, bytes.len())]), mode);
        let cold = assemble(&bytes, &[(RAS_CUT, bytes.len())]);
        assert_eq!(
            mlayer::rendered(&cold, mode).1,
            &reference[64 * 64 * 3 / 2..]
        );
    }
    let reference = grain::avm_output(&assemble(RAS_RETAINED, &[(0, RAS_RETAINED.len())]), mode);
    let imported = assemble(RAS_IMPORT, &[(0, RAS_IMPORT.len())]);
    let pixels = mlayer::rendered(&imported, mode).1;
    assert_eq!(pixels, &reference[64 * 64 * 3 / 2..]);
    assert_eq!(pixels, grain::avm_output(&imported, mode));
}

fn sequence(kind: Av2ObuType, motion: bool) -> [u8; 24] {
    let mut seq = [
        0x17, 0x04, 0x80, 0x0a, 0x00, 0x15, 0x7f, 0xfc, 0x1e, 0x60, 0x00, 0x00, 0x0e, 0x6e, 0xe6,
        0xa0, 0x9a, 0xbf, 0x1b, 0xbf, 0x52, 0x6e, 0x65, 0x69,
    ];
    if kind == Av2ObuType::RasFrame {
        seq[15] = 0xa3; // long_term_frame_id_bits = 3
        seq[19] = 0x9f; // no short refresh
    }
    if motion {
        seq[19] |= 0x40; // enable_global_motion
    }
    seq
}

#[derive(Clone, Copy)]
enum StaticTools {
    Plain,
    BruEnabled,
    Motion,
    Gdf,
}

// AVM 1.0.0, three 64x64 I420 frames, Y = 42 + (2*x + y) % 160,
// U = V = 128, qp=128, cpu-used=8, lag-in-frames=0, sframe-dist=1,
// sframe-mode=1. Both switch frames refresh slot 0. The RAS variant
// retains the long-term key in slot 0 and refreshes slots 1..7 instead.
// With GM enabled a restricted reference infers identity without reading
// is_global. An unrestricted one carries a rotzoom model in the same slot.
fn switch_units(kind: Av2ObuType, tools: StaticTools, restricted: bool) -> Vec<Av2TemporalUnit> {
    const TILE: &[u8] = &[
        0xf0, 0x73, 0x02, 0x8b, 0x88, 0x0a, 0xc0, 0xa4, 0xdb, 0xe8, 0xc7, 0xdc, 0x87, 0xfc, 0xc0,
        0xab, 0xfd, 0x4b, 0x79, 0x70, 0x5a, 0x0b, 0xcd, 0x77, 0xf6, 0xde, 0xce, 0x8c, 0x95, 0x32,
        0xb8, 0x6c, 0x22, 0x1b, 0x17, 0x57, 0x5a, 0x17, 0x97, 0x57, 0xd0, 0xff, 0x70, 0xd0, 0x06,
        0x53, 0x90, 0xda, 0x81, 0x07, 0x43, 0x79, 0x2d, 0x56, 0xab, 0x67, 0x82, 0x98, 0xdc, 0xdd,
        0x06, 0xde, 0xab, 0x17, 0x2f, 0x08, 0xf8, 0xa5, 0x4e, 0xed, 0x0a, 0x51, 0xd2, 0x03, 0x88,
        0x44,
    ];
    let motion = matches!(tools, StaticTools::Motion);
    let mut seq = sequence(kind, motion);
    if matches!(tools, StaticTools::BruEnabled) {
        seq[18] |= 0x04; // enable_bru without any BRU syntax in Switch/RAS
    }
    let (key, first, second): (&[u8], &[u8], &[u8]) = match kind {
        Av2ObuType::Switch => (
            &[
                0x57, 0x10, 0xf0, 0x07, 0x24, 0x01, 0x43, 0x89, 0x8d, 0x10, 0xa6, 0x00,
            ],
            &[0xe8, 0x1f, 0xf2, 0x3f, 0xfc, 0x84, 0x00, 0xf0, 0x06],
            &[0xe8, 0x2f, 0xf2, 0x3f, 0xfc, 0x84, 0x00, 0xf0, 0x06],
        ),
        Av2ObuType::RasFrame => (
            &[
                0x58, 0x10, 0xe6, 0x00, 0xe4, 0x80, 0x28, 0x71, 0x31, 0xa2, 0x14, 0xc0, 0x00,
            ],
            &[0xe2, 0x20, 0x48, 0xff, 0xf2, 0x10, 0x03, 0xc0],
            &[0xe2, 0x20, 0x88, 0xff, 0xf2, 0x10, 0x03, 0xc0],
        ),
        _ => unreachable!(),
    };
    let mut raw = [TD, &seq, key, TILE].concat();
    for (i, prefix) in [first, second].into_iter().enumerate() {
        raw.extend_from_slice(TD);
        if kind == Av2ObuType::RasFrame {
            raw.extend_from_slice(&seq); // HLS available at each random access point
        }
        let gdf = i == 0 && matches!(tools, StaticTools::Gdf);
        let (header, tail): ([u8; 2], &[u8]) = match (kind, motion) {
            (Av2ObuType::Switch, false) if gdf => ([0x0c, 0x28], &[0xf8, 0x60, 0x81]),
            (Av2ObuType::RasFrame, false) if gdf => ([0x0c, 0x54], &[0xc3, 0xe1, 0x80, 0x81]),
            (Av2ObuType::Switch, false) => ([0x0c, 0x28], &[0x00, 0x81]),
            (Av2ObuType::Switch, true) if restricted => ([0x0c, 0x28], &[0x40, 0x81]),
            (Av2ObuType::Switch, true) => ([0x0e, 0x28], &[0x72, 0x06, 0x00, 0x81]),
            (Av2ObuType::RasFrame, false) => ([0x0b, 0x54], &[0x18, 0x81]),
            (Av2ObuType::RasFrame, true) if restricted => ([0x0b, 0x54], &[0x19, 0x81]),
            (Av2ObuType::RasFrame, true) => ([0x0e, 0x54], &[0x19, 0xc8, 0x18, 0x00, 0x81]),
            _ => unreachable!(),
        };
        raw.extend_from_slice(&header);
        let start = raw.len();
        raw.extend_from_slice(&prefix[..prefix.len() - usize::from(gdf)]);
        if restricted {
            raw[start] |= 0x10;
        }
        raw.extend_from_slice(tail);
    }
    assemble(&raw, &[(0, raw.len())])
}

// AVM 1.0.0 with sframe-dist=2, Y = 40 + (2*x + y + 4*t) % 160.
// The final inter picture needs the switch, plus the retained key for RAS.
fn moving_units(kind: Av2ObuType, layered: Option<&[u8]>) -> (Vec<Av2TemporalUnit>, &'static str) {
    const KEY_TILE: &[u8] = &[
        0xf4, 0x2e, 0x9e, 0x7e, 0xe3, 0x1d, 0x7d, 0x1d, 0xce, 0x2e, 0xef, 0xf8, 0xd3, 0x40, 0x8d,
        0x19, 0x4f, 0xc8, 0x32, 0x49, 0x3e, 0x4d, 0x42, 0x55, 0xad, 0x22, 0xb2, 0x72, 0x71, 0xbf,
        0xf2, 0x6d, 0xa4, 0x4a, 0xdf, 0x8a, 0x68, 0xf6, 0x05, 0x01, 0x3a, 0x7c, 0xf8, 0x30, 0xcf,
        0xe1, 0x95, 0x74, 0x03, 0x7c, 0xf0, 0x53, 0x1b, 0x9b, 0xa0, 0xde, 0xf5, 0x05, 0x9f, 0x68,
        0x9e, 0xe7, 0x05, 0xda, 0x06, 0x4a, 0xb1, 0x1e, 0x68, 0x80,
    ];
    let base = sequence(kind, true);
    let seq = layered.unwrap_or(&base);
    let last_header = 0x1c | u8::from(layered.is_some());
    let (raw, hash) = match kind {
        Av2ObuType::Switch => (
            [
                TD,
                seq,
                &[
                    0x51, 0x10, 0xf0, 0x07, 0x24, 0x01, 0x43, 0x89, 0x8d, 0x88, 0x88, 0x00,
                ],
                KEY_TILE,
                TD,
                &[
                    0x13, 0x1c, 0xf8, 0x09, 0x32, 0x10, 0x01, 0xe0, 0x78, 0x30, 0xff, 0x53, 0x6f,
                    0xec, 0x66, 0x34, 0xd5, 0x6b, 0xb0, 0xc0,
                ],
                TD,
                &[
                    0x13, 0x28, 0xe8, 0x2f, 0xf4, 0x0f, 0xff, 0x90, 0x80, 0x00, 0x30, 0xdd, 0xcc,
                    0x8b, 0x05, 0x44, 0x2c, 0x12, 0xb7, 0xac,
                ],
                TD,
                &[0x14, last_header],
                &[
                    0xf8, 0x19, 0x32, 0x10, 0x01, 0x9e, 0x03, 0x00, 0xe2, 0xf5, 0x4a, 0xc8, 0x65,
                    0xc4, 0xa8, 0x69, 0x04, 0x0e, 0x5c,
                ],
            ]
            .concat(),
            "4b868e6992bc2500b738c6dcd2a47f1610a5e7f68112df7b9b83d6526f29f4fe",
        ),
        Av2ObuType::RasFrame => (
            [
                TD,
                seq,
                &[
                    0x51, 0x10, 0xe6, 0x00, 0xe4, 0x80, 0x28, 0x71, 0x31, 0xb1, 0x11, 0x00,
                ],
                KEY_TILE,
                TD,
                &[
                    0x14, 0x1c, 0xf8, 0x08, 0x05, 0x21, 0x00, 0x1e, 0x07, 0x83, 0x00, 0xff, 0x53,
                    0x6f, 0xec, 0x66, 0x34, 0xd5, 0x6b, 0xb0, 0xc0,
                ],
                TD,
                seq,
                &[
                    0x16, 0x54, 0xe2, 0x20, 0x88, 0xff, 0xf2, 0x10, 0x03, 0x28, 0x0c, 0x00, 0xe8,
                    0x43, 0x65, 0x7e, 0x5d, 0xe6, 0x60, 0x4e, 0x96, 0x02, 0xac,
                ],
                TD,
                &[0x0e, last_header],
                &[
                    0xf8, 0x18, 0x09, 0xd9, 0x08, 0x00, 0xcf, 0x01, 0x80, 0xd6, 0x79, 0x3d, 0xb8,
                ],
            ]
            .concat(),
            "9486846b2de8cebba773c8dababe8134e646ed450eb4aff9e92e7cfbbd40ae73",
        ),
        _ => unreachable!(),
    };
    (assemble(&raw, &[(0, raw.len())]), hash)
}

// max_tlayer_id=1, with the default map or explicit T1 -> T1,T0.
// The switch itself remains in T0 as required by §6.2.2.
fn temporal_sequences(kind: Av2ObuType) -> [[u8; 25]; 2] {
    let mut seq = [
        [
            0x18, 0x04, 0x80, 0x0a, 0x04, 0x15, 0x7f, 0xfc, 0x0f, 0x30, 0, 0, 0x07, 0x37, 0x73,
            0x50, 0x4d, 0x5f, 0x8d, 0xff, 0xa9, 0x37, 0x32, 0xb4, 0x80,
        ],
        [
            0x18, 0x04, 0x80, 0x0a, 0x04, 0x15, 0x7f, 0xfc, 0x73, 0xcc, 0, 0, 0x01, 0xcd, 0xdc,
            0xd4, 0x13, 0x57, 0xe3, 0x7f, 0xea, 0x4d, 0xcc, 0xad, 0x20,
        ],
    ];
    if kind == Av2ObuType::RasFrame {
        seq[0][15] = 0x51;
        seq[0][16] = 0xcd;
        seq[0][19] = 0xef;
        seq[1][16] = 0x73;
        seq[1][19] = 0x7b;
    }
    seq
}

// The same encoder at distance 1, changing from Y=96 to the static
// gradient. The switch enables a new luma CCSO filter.
const CCSO_HASH: &str = "1444cc823616230c69436ca1f0c272bb2ab91bcba225eb06564e3010614d3c53";
const CCSO_KEY: &[u8] = &[
    0x0b, 0x10, 0xf0, 0x00, 0x90, 0x00, 0x00, 0x00, 0x13, 0xaa, 0xed, 0xfc,
];

fn ccso_units(kind: Av2ObuType) -> Vec<Av2TemporalUnit> {
    const TILE: &[u8] = &[
        0xbf, 0x06, 0x09, 0x76, 0xa7, 0x80, 0xfd, 0x0f, 0xda, 0x37, 0xa2, 0xad, 0xdf, 0x32, 0xf2,
        0xac, 0xad, 0x85, 0x22, 0x2e, 0xd7, 0xf9, 0x63, 0x15, 0xbd, 0xc2, 0xad, 0x43, 0xeb, 0xcf,
        0xec, 0xc6, 0x25, 0xc6, 0xc2, 0x99, 0x77, 0xdd, 0xaf, 0x85, 0xcf, 0xd3, 0x46, 0x84, 0x84,
        0x68, 0x2b, 0xe0,
    ];
    let seq = sequence(kind, true);
    let raw = match kind {
        Av2ObuType::Switch => [
            TD,
            &seq,
            CCSO_KEY,
            TD,
            &[
                0x40, 0x28, 0xe8, 0x1f, 0xf2, 0x3f, 0xfd, 0xd0, 0x03, 0x3e, 0x58, 0x38, 0x9a, 0x20,
                0x10, 0xc0, 0xc0,
            ],
            TILE,
        ]
        .concat(),
        Av2ObuType::RasFrame => [
            TD,
            &seq,
            &[
                0x0b, 0x10, 0xe6, 0x00, 0x12, 0x00, 0x00, 0x00, 0x13, 0xaa, 0xed, 0xfc,
            ],
            TD,
            &seq,
            &[
                0x40, 0x54, 0xe2, 0x20, 0x48, 0xff, 0xf7, 0x40, 0x0c, 0xf9, 0x60, 0xe2, 0x68, 0x80,
                0x43, 0x03, 0x00,
            ],
            TILE,
        ]
        .concat(),
        _ => unreachable!(),
    };
    assemble(&raw, &[(0, raw.len())])
}

// With U=128+d, V=128-d the encoder activates both chroma planes.
// At Y >= 128 use d=4 (otherwise -3), then d=1 (otherwise -2).
const CHROMA_CCSO: &[(&[u8], bool, &str)] = &[
    (
        &[
            0x4f, 0x28, 0xe8, 0x1f, 0xf2, 0x3f, 0xfd, 0xd0, 0x03, 0xff, 0x9f, 0xfc, 0x1d, 0x12,
            0xb5, 0x8d, 0x0d, 0x62, 0xc0, 0xc0, 0xbf, 0x0b, 0x88, 0xcc, 0xca, 0x32, 0x2f, 0xb3,
            0xf8, 0xea, 0x8d, 0xef, 0x5f, 0xdb, 0x72, 0xb8, 0xcc, 0x83, 0xc3, 0x1d, 0x3f, 0xf8,
            0x86, 0xe1, 0x60, 0xef, 0x22, 0xf5, 0xa6, 0x61, 0x2d, 0x0d, 0xf2, 0xfd, 0xf3, 0xfb,
            0x2a, 0xde, 0x6d, 0xee, 0x8a, 0xa7, 0xce, 0xcf, 0xb2, 0x6e, 0x3c, 0xdc, 0x03, 0x1f,
            0xf4, 0xfa, 0x1d, 0x25, 0x96, 0xda, 0xc5, 0x86, 0xff, 0xf4,
        ],
        false,
        "25b1a047ed944e0ccd5fcc56a6b969c2ba0ae351ed3f0f52be435fa52959f9bc",
    ),
    (
        &[
            0x46, 0x28, 0xe8, 0x1f, 0xf2, 0x3f, 0xfd, 0xd0, 0x03, 0x3e, 0x58, 0x38, 0x25, 0xa2,
            0x01, 0x0c, 0xc2, 0xb0, 0xb1, 0x80, 0xbf, 0x0c, 0x49, 0x0d, 0x55, 0xc0, 0x8f, 0xd0,
            0xfd, 0xa3, 0x7a, 0x2a, 0xdd, 0xf3, 0x2f, 0x2a, 0xc8, 0xbb, 0xad, 0x23, 0x4e, 0x92,
            0x7c, 0xf1, 0x15, 0x86, 0x4c, 0x53, 0xfe, 0x3a, 0xe0, 0xfd, 0x39, 0xfd, 0x6d, 0x65,
            0x98, 0x6f, 0x7b, 0x05, 0xfd, 0x1a, 0xb0, 0xdf, 0x3f, 0x87, 0x85, 0x83, 0x8c, 0x62,
            0x76,
        ],
        true,
        "b4d68f3211ea48a266fa9a8cb88c042f7713b4a5d58c297845271126c7c4e830",
    ),
];

fn chroma_ccso_units(obu: &[u8]) -> Vec<Av2TemporalUnit> {
    let raw = [TD, &sequence(Av2ObuType::Switch, true), CCSO_KEY, TD, obu].concat();
    assemble(&raw, &[(0, raw.len())])
}

// AVM 1.0.0, 128x64, cpu-used=4, qp=126, enable-ccso=0. Y changes
// from 96 to 50 + 4*((x + 2*y) % 40) + ((x ^ y) % 6). The encoder
// selects a single frame-level class with an independent predictor.
// Keep the same coded tile and one active NS unit. Use different filter
// banks, including moving that unit to U/V and repeating at hint 2.
#[derive(Debug, Clone, Copy)]
enum Wiener {
    Local,
    LastPc,
    MergedPc,
    Six,
    Twelve,
    ChromaU,
    ChromaV,
    NoPc(u8),
}

const WIENER_HASH: &str = "17acae4cf388d1983f354cb7dce1bcd2e2bb8a4e435e745a275c56a4ab28da43";
const REPEATED_HASH: &str = "a7ab857ec9f91d0f8f4dd1bcdb3cd072fa23b7756bb7e1824b5112a266de77f9";
const PC_HASH: &str = "36272e8d0409015cf9608e2e3d4dec68cf7183c55c14448e28ec654b41b8832a";
const REPEATED_PC_HASH: &str = "a06bee9bdd67b67a148980e646adf4c3d09a49d31e333027dd7f6f4e9bd5a0f4";
const MERGED_PC_HASH: &str = "a5e4870e3eeb1fd44c9c29fe1f17bd56c883e6ebfb19b2439c85f4b802bcb774";
const RAS_PC_HASH: &str = "c7d262da8445950da0d9cdbb6e0d4f3e627336b1eef2bd8e1572ae54651c5e73";
const MULTI_HASH: &str = "7b928d4978f298dd3d2ce79ec9fd7337efad03ff2d42925c8271d2c115495e63";
const U_HASH: &str = "a67921325ec997c7f7c9835cafe1dec7a145110d1e483cc49786f6ca50031b36";
const UV_HASH: &str = "0d6439e1ae87d9cf8871b62341c2de07e505429a2654e811f5df9de5c81df2a2";

fn wiener_units(kind: Av2ObuType, models: &[Wiener]) -> Vec<Av2TemporalUnit> {
    const TILE: &[u8] = &[
        0xdf, 0x70, 0xdc, 0x80, 0xfc, 0x2f, 0xeb, 0xc9, 0x8b, 0x71, 0xcc, 0x55, 0xce, 0x87, 0x89,
        0x1b, 0xd0, 0xd7, 0xc8, 0x94, 0xfe, 0xeb, 0x41, 0xf3, 0x8e, 0x84, 0x5f, 0x0f, 0xdb, 0xc3,
        0x45, 0x9b, 0xb7, 0xb3, 0x67, 0xd4, 0xb3, 0x04, 0x02, 0x3b, 0x73, 0x2d, 0xa8, 0x72, 0x11,
        0xb5, 0x10, 0xda, 0x56, 0x7e, 0x58, 0x77, 0x4c, 0xf6, 0x79, 0xe8, 0x67, 0xd2, 0x18,
    ];
    let (seq, key): (&[u8], &[u8]) = match kind {
        Av2ObuType::Switch => (
            &[
                0x18, 0x04, 0x80, 0x0a, 0x00, 0x19, 0x7f, 0xfe, 0x0f, 0x30, 0x00, 0x00, 0x07, 0x37,
                0x73, 0x50, 0x4d, 0x5f, 0x8d, 0xff, 0xa9, 0x37, 0x34, 0x2d, 0x10,
            ],
            &[
                0x0c, 0x10, 0xf0, 0x00, 0x8a, 0x00, 0x00, 0x72, 0x19, 0x83, 0x28, 0xdc, 0xe7,
            ],
        ),
        Av2ObuType::RasFrame => (
            &[
                0x18, 0x04, 0x80, 0x0a, 0x00, 0x19, 0x7f, 0xfe, 0x0f, 0x30, 0x00, 0x00, 0x07, 0x37,
                0x73, 0x51, 0xcd, 0x5f, 0x8d, 0xef, 0xa9, 0x37, 0x34, 0x2d, 0x10,
            ],
            &[
                0x0c, 0x10, 0xe6, 0x00, 0x11, 0x40, 0x00, 0x72, 0x19, 0x83, 0x28, 0xdc, 0xe7,
            ],
        ),
        _ => unreachable!(),
    };
    let mut seq = seq.to_vec();
    if matches!(models[0], Wiener::NoPc(_)) {
        assert!(models.iter().all(|m| matches!(m, Wiener::NoPc(_))));
        seq[22] |= 2; // luma_pc_wiener_disabled. The key ends in zero bits.
    }
    let mut raw = [TD, &seq, key].concat();
    for (i, model) in models.iter().enumerate() {
        raw.extend_from_slice(TD);
        if kind == Av2ObuType::RasFrame {
            raw.extend_from_slice(&seq);
        }
        let size = raw.len();
        raw.push(0);
        match kind {
            Av2ObuType::Switch => {
                let order_hint = [0x1f, 0x2f][i];
                raw.extend_from_slice(&[
                    0x28, 0xe8, order_hint, 0xf2, 0x3f, 0xfe, 0xa0, 0xfc, 0x33, 0xbf, 0xb4, 0x38,
                ]);
                raw.extend_from_slice(match model {
                    Wiener::Local => &[0x94, 0x06, 0xe2, 0x01, 0x82, 0x86, 0x86, 0x60, 0x2c, 0x00],
                    Wiener::LastPc => &[0x94, 0x05, 0xfd, 0xc4, 0x03, 0x05, 0x0d, 0x0c, 0xc0, 0x58],
                    Wiener::MergedPc => &[0x94, 0x05, 0xff, 0x60],
                    Wiener::Six => &[
                        0x96, 0x05, 0xfb, 0x4d, 0x9d, 0xfe, 0x20, 0x18, 0x28, 0x68, 0x66, 0x02,
                        0xc0,
                    ],
                    Wiener::Twelve => &[
                        0x97, 0x05, 0xfb, 0x4d, 0x9d, 0x9d, 0xcf, 0x73, 0xdf, 0xff, 0x88, 0x06,
                        0x0a, 0x1a, 0x19, 0x80, 0xb0,
                    ],
                    Wiener::ChromaU => &[
                        0x86, 0x2f, 0x47, 0x8c, 0x35, 0x8c, 0x32, 0xd5, 0xeb, 0xab, 0x00,
                    ],
                    Wiener::ChromaV => &[
                        0x83, 0x2d, 0x47, 0x8c, 0x35, 0x8c, 0x27, 0x2a, 0xd7, 0x37, 0x5d, 0x3d,
                        0x71, 0x60,
                    ],
                    Wiener::NoPc(1) => &[0x98, 0x0b, 0x88, 0x06, 0x0a, 0x1a, 0x19, 0x80, 0xb0],
                    Wiener::NoPc(4) => {
                        &[0x9b, 0x08, 0xbf, 0x10, 0x0c, 0x14, 0x34, 0x33, 0x01, 0x60]
                    }
                    Wiener::NoPc(12) => &[
                        0x9e, 0x08, 0xb6, 0x5b, 0xb9, 0xaf, 0xff, 0xc4, 0x03, 0x05, 0x0d, 0x0c,
                        0xc0, 0x58,
                    ],
                    Wiener::NoPc(16) => &[
                        0x9f, 0x08, 0xb6, 0x5b, 0xb9, 0xb9, 0xb9, 0xaf, 0xff, 0xfc, 0x40, 0x30,
                        0x50, 0xd0, 0xcc, 0x05, 0x80,
                    ],
                    Wiener::NoPc(_) => unreachable!(),
                });
            }
            Av2ObuType::RasFrame => {
                assert_eq!(i, 0);
                raw.extend_from_slice(&[
                    0x54, 0xe2, 0x20, 0x48, 0xff, 0xfa, 0x83, 0xf0, 0xce, 0xfe, 0xd0, 0xe2,
                ]);
                raw.extend_from_slice(match model {
                    Wiener::Local => &[0x50, 0x1b, 0x88, 0x06, 0x0a, 0x1a, 0x19, 0x80, 0xb0],
                    Wiener::ChromaU => &[
                        0x18, 0xbd, 0x1e, 0x30, 0xd6, 0x30, 0xcb, 0x57, 0xae, 0xac, 0x00,
                    ],
                    Wiener::NoPc(1) => &[0x60, 0x2e, 0x20, 0x18, 0x28, 0x68, 0x66, 0x02, 0xc0],
                    Wiener::MergedPc => &[0x50, 0x17, 0xfd, 0x80],
                    _ => unreachable!(),
                });
            }
            _ => unreachable!(),
        }
        raw.extend_from_slice(TILE);
        raw[size] = u8::try_from(raw.len() - size - 1).unwrap();
        assert!(raw[size] < 128);
    }
    assemble(&raw, &[(0, raw.len())])
}

fn expected(kind: Av2ObuType, motion: bool) -> &'static str {
    match (kind, motion) {
        (_, false) => "466420f0685eba2db7a62340d72163317c339bf968a18c9d6739e42f543c513d",
        (Av2ObuType::Switch, true) => {
            "9089e5635c784638c0b096b653afa9802b94109ba2769ed894eac2dec87e7eaa"
        }
        (Av2ObuType::RasFrame, true) => {
            "fdca078fafbca4c436f553714769913c549f86547beeaff44ca9b7bf1f189eda"
        }
        _ => unreachable!(),
    }
}

#[test]
fn switch_pictures_cannot_silently_return_different_samples() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for tools in [
            StaticTools::Plain,
            StaticTools::Motion,
            StaticTools::BruEnabled,
        ] {
            let motion = matches!(tools, StaticTools::Motion);
            let units = switch_units(kind, tools, false);
            assert_eq!(units.len(), 3);
            for unit in &units[1..] {
                check_unit(unit).unwrap();
                let frame = &unit.frames()[0];
                assert_eq!(frame.header().obu_type, kind);
                assert_eq!(frame.info().restricted_prediction_switch, Some(false));
                assert_eq!(frame.info().reference_slots(), Some(&[0][..]));
                assert_eq!(frame.info().global_motion.is_some(), motion);
                let ras = kind == Av2ObuType::RasFrame;
                let header = 72 - 2 * u32::from(ras) + 19 * u32::from(motion);
                assert_eq!(frame.info().header_bits(), Some(header));
                assert_eq!(
                    frame.info().refresh_mask(),
                    Some(if ras { 254 } else { 255 })
                );
                assert_eq!(frame.info().primary_reference(), None);
                assert!(!frame.info().prediction.unwrap().use_ref_frame_mvs);
                assert!(frame.info().tools.as_ref().unwrap().allow_bawp);
                assert!(
                    !frame
                        .config()
                        .syntax()
                        .sequence_inter_config
                        .explicit_ref_frame_map
                );
            }
            for mode in [OutputMode::Reconstruction, OutputMode::Display] {
                let pictures = decode_mode(&units, mode);
                assert_eq!(pictures.len(), 3);
                assert_eq!(
                    pixel_hash(&pictures),
                    expected(kind, motion),
                    "{kind:?} {motion}"
                );
            }
        }
    }
}

#[test]
fn projection_preserves_source_fields_and_tile_boundaries() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        let delta = 2 * usize::from(kind == Av2ObuType::RasFrame);
        for (units, header, more_fields) in [
            (
                switch_units(kind, StaticTools::Motion, false),
                91,
                &[
                    ("tools.allow_bawp", 69, true),
                    ("use_global_motion", 73, true),
                    ("global_motion.reference[0].is_global", 74, true),
                ][..],
            ),
            (
                ccso_units(kind),
                116,
                &[
                    ("tools.ccso_frame_flag", 83, true),
                    ("tools.ccso.plane[0].ccso_planes", 84, true),
                    (
                        "tools.ccso.plane[0].planes.parameters.ccso_bo_only",
                        85,
                        false,
                    ),
                    ("tools.ccso.plane[1].ccso_planes", 108, false),
                    ("tools.ccso.plane[2].ccso_planes", 109, false),
                    ("use_global_motion", 116, false),
                ][..],
            ),
            (
                wiener_units(kind, &[Wiener::Local]),
                160,
                &[
                    ("tools.restoration.planes[0].frame_filters_on", 93, true),
                    (
                        "tools.restoration.frame_filters[0].matches[0].use_alt_group",
                        102,
                        true,
                    ),
                    (
                        "tools.restoration.frame_filters[0].merge[0].merged_param",
                        103,
                        false,
                    ),
                    ("use_global_motion", 160, false),
                ][..],
            ),
            (
                wiener_units(kind, &[Wiener::ChromaU]),
                170,
                &[
                    ("tools.restoration.planes[1].frame_filters_on", 94, true),
                    (
                        "tools.restoration.frame_filters[1].merge[0].merged_param",
                        99,
                        false,
                    ),
                    (
                        "tools.restoration.frame_filters[1].classes[0].wiener_ns_uv_sym",
                        102,
                        true,
                    ),
                    ("use_global_motion", 170, false),
                ][..],
            ),
        ] {
            let mut refs = Av2ReferenceState::default();
            refs.observe(&units[0].frames()[0], true);
            let unit = &units[1];
            let frame = &unit.frames()[0];
            let payload = unit.obus()[frame.obu_range().start].obu.payload();
            let report = Av2FrameInfo::inspect_bytes_with(
                payload.clone(),
                Av2FrameContext {
                    header: frame.header(),
                    sequence: frame.config().sequence(),
                    multi_frame: frame.config().multi_frame(),
                    references: Some(&refs),
                    first_picture_in_tu: true,
                },
            );
            let parsed = report.parsed.unwrap();
            assert_eq!(&parsed, frame.info());
            let header = header - delta;
            assert_eq!(parsed.header_bits(), Some(header as u32));
            assert_eq!(
                parsed.tile_groups[0].tiles[0].data,
                (header + 1).div_ceil(8)..payload.len()
            );
            assert!(report.tree.diagnostics.is_empty());
            assert!(!report.tree.output_budget_exhausted);
            let field = |path: &str| {
                report
                    .tree
                    .find_by_path(&format!("frame_header_info.{path}"))
            };
            for absent in [
                "prediction.use_ref_frame_mvs",
                "tools.deblocking.allow_df_sub_pu",
                "tools.skip_mode_present",
                "tools.restoration.planes[0].temporal_pred_flag",
                "tools.restoration.planes[1].temporal_pred_flag",
                "tools.restoration.frame_filters[0].matches[0].group_bit",
                "tools.ccso.plane[0].planes.reuse_ccso",
                "tools.ccso.plane[0].planes.sb_reuse_ccso",
                "global_motion.our_ref",
            ] {
                assert!(field(absent).is_none(), "{absent}");
            }
            let check = |path: &str, offset, value| {
                let f = field(path).unwrap_or_else(|| panic!("missing {path}"));
                assert_eq!(f.value, SyntaxValue::Bool(value));
                assert_eq!(f.span.start, BitPos::from_total_bits(0, offset));
                assert_eq!(f.span.end, BitPos::from_total_bits(0, offset + 1));
                assert_eq!(report.tree.node_at_bit(f.span.start), BitHit::Node(f.id));
            };
            check("restricted_prediction_switch", 3, false);
            for &(path, offset, value) in more_fields {
                check(path, offset - delta, value);
            }
        }
    }
}

#[test]
fn switch_planes_use_their_own_ccso_parameters() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        let units = ccso_units(kind);
        assert_eq!(units.len(), 2);
        check_unit(&units[1]).unwrap();
        let info = units[1].frames()[0].info();
        let ccso = info.tools.as_ref().unwrap().ccso.as_ref().unwrap();
        let y = ccso.planes[0].as_ref().unwrap();
        assert!(y.parameters.is_some());
        assert_eq!(y.ccso_ref_idx, None);
        assert!(!y.sb_reuse_ccso);
        assert_eq!(&ccso.planes[1..], &[None, None]);
        assert_eq!(pixel_hash(&decode(&units)), CCSO_HASH);
    }
    for &(obu, luma, hash) in CHROMA_CCSO {
        let units = chroma_ccso_units(obu);
        let tools = units[1].frames()[0].info().tools.as_ref().unwrap();
        let ccso = tools.ccso.as_ref().unwrap();
        assert_eq!(
            ccso.planes.each_ref().map(Option::is_some),
            [luma, true, true]
        );
        assert_eq!(pixel_hash(&decode(&units)), hash);
    }
}

const WIENER_CASES: &[(Av2ObuType, &[Wiener], &str)] = {
    use Av2ObuType::{RasFrame, Switch};
    use Wiener::*;
    &[
        (Switch, &[Local], WIENER_HASH),
        (RasFrame, &[Local], WIENER_HASH),
        (Switch, &[Local, Local], REPEATED_HASH),
        (Switch, &[LastPc], PC_HASH),
        (Switch, &[Local, LastPc], REPEATED_PC_HASH),
        (Switch, &[Local, MergedPc], MERGED_PC_HASH),
        (RasFrame, &[MergedPc], RAS_PC_HASH),
        (Switch, &[Six, Twelve], MULTI_HASH),
        (Switch, &[ChromaU, ChromaV], UV_HASH),
        (RasFrame, &[ChromaU], U_HASH),
        (Switch, &[NoPc(1), NoPc(1)], REPEATED_HASH),
        (RasFrame, &[NoPc(1)], WIENER_HASH),
        (Switch, &[NoPc(4), NoPc(12)], REPEATED_HASH),
        (Switch, &[NoPc(16)], WIENER_HASH),
        (Switch, &[NoPc(12), NoPc(12)], REPEATED_HASH),
    ]
};

#[test]
fn switch_wiener_matches_keep_their_original_predictors() {
    use Wiener::*;
    for &(kind, models, hash) in WIENER_CASES {
        let units = wiener_units(kind, models);
        assert_eq!(units.len(), 1 + models.len());
        for (unit, &model) in units[1..].iter().zip(models) {
            check_unit(unit).unwrap();
            let info = unit.frames()[0].info();
            let tools = info.tools.as_ref().unwrap();
            let (plane, count, index) = match model {
                Local => (0, 1, 0),
                LastPc | MergedPc => (0, 1, 63),
                Six => (0, 6, 63),
                Twelve => (0, 12, 63),
                ChromaU => (1, 1, 0),
                ChromaV => (2, 1, 0),
                NoPc(count) => (0, usize::from(count), 0),
            };
            let bank = &tools.restoration.as_ref().unwrap().planes[plane];
            assert!(bank.frame_filters_on);
            assert_eq!(bank.rst_ref_pic_idx, None);
            assert_eq!(bank.classes.len(), count);
            assert_eq!(bank.matches[0].match_index, index);
            assert_eq!(bank.matches[0].group_bit, None);
            assert_eq!(bank.classes[0].merged_param, matches!(model, MergedPc));
            assert_eq!(bank.classes[0].wiener_ns_uv_sym, matches!(model, ChromaU));
            if matches!(model, LastPc) {
                assert_eq!(info.header_bits(), Some(167));
                assert_eq!(bank.matches[0].position.unwrap().symbol, 62);
                assert_eq!(info.tile_groups[0].tiles[0].data, 21..80);
            }
        }
        assert_eq!(pixel_hash(&decode(&units)), hash, "{kind:?} {models:?}");
    }
}

#[test]
fn the_next_inter_picture_uses_only_the_surviving_slots() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        let (units, hash) = moving_units(kind, None);
        assert_eq!(units.len(), 4);
        for unit in &units {
            check_unit(unit).unwrap();
        }
        let switch = &units[2].frames()[0];
        let next = units[3].frames()[0].info();
        let ras = kind == Av2ObuType::RasFrame;
        let one = &[0][..];
        let both = &[0, 1][..];
        assert_eq!(switch.header().obu_type, kind);
        assert_eq!(
            switch.info().reference_slots(),
            Some(if ras { one } else { both })
        );
        assert_eq!(next.reference_slots(), Some(if ras { both } else { one }));
        assert_eq!(next.primary_reference(), None);
        assert!(next.prediction.unwrap().use_ref_frame_mvs);
        assert_eq!(next.prediction.unwrap().tip_frame_mode, ras);
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let pictures = decode_mode(&units, mode);
            assert_eq!(pictures.len(), 4);
            assert_eq!(pixel_hash(&pictures), hash);
        }
    }
}

#[test]
fn a_temporal_successor_reuses_the_t0_switch_in_both_dependency_forms() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for (index, seq) in temporal_sequences(kind).iter().enumerate() {
            let (units, hash) = moving_units(kind, Some(seq));
            let switch = &units[2].frames()[0];
            assert_eq!(switch.header().tlayer_id(), 0);
            assert_eq!(switch.config().syntax().tlayer_dependency_map.len(), index);
            assert_eq!(units[3].frames()[0].header().tlayer_id(), 1);
            check_unit(&units[2]).unwrap();
            assert_eq!(pixel_hash(&decode(&units)), hash);
        }
    }
}

fn short_switch(kind: Av2ObuType, width: u8) -> (Vec<Av2TemporalUnit>, &'static str) {
    let (original, hash) = moving_units(kind, None);
    let (key, switch) = if kind == Av2ObuType::RasFrame {
        (8, 11)
    } else {
        (5, 5)
    };
    let units = temporal::hint_units(
        &original,
        width,
        &[0, 1, 2, 3],
        &[key, 6, switch, 6],
        (14, 0),
    );
    (units, hash)
}

#[test]
fn short_ras_and_switch_hints_preserve_the_following_motion_field() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for width in [2, 3] {
            let (units, hash) = short_switch(kind, width);
            for unit in &units {
                check_unit(unit).unwrap();
            }
            let pictures = decode(&units);
            assert_eq!(
                pictures.iter().map(Picture::order_hint).collect::<Vec<_>>(),
                [Some(0), Some(1), Some(2), Some(3)]
            );
            assert_eq!(pixel_hash(&pictures), hash);
        }
    }
}

#[test]
fn restricted_switch_uses_only_reference_samples_and_infers_identity() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for tools in [
            StaticTools::Plain,
            StaticTools::Motion,
            StaticTools::BruEnabled,
        ] {
            let units = switch_units(kind, tools, true);
            for unit in &units[1..] {
                check_unit(unit).unwrap();
                let info = unit.frames()[0].info();
                assert_eq!(info.restricted_prediction_switch, Some(true));
                assert_eq!(info.reference_slots(), Some(&[0][..]));
                let motion = matches!(tools, StaticTools::Motion);
                let bits = 72 - 2 * u32::from(kind == Av2ObuType::RasFrame) + u32::from(motion);
                assert_eq!(info.header_bits(), Some(bits));
                assert_eq!(info.global_motion.is_some(), motion);
                if let Some(gm) = &info.global_motion {
                    assert_eq!(gm.our_ref, 1);
                    assert_eq!(gm.models, [None]);
                }
            }
            assert_eq!(pixel_hash(&decode(&units)), expected(kind, false));
        }
    }
}

// gdf_pic_qc_idx = gdf_pic_scale_idx = 3. Setting restricted_prediction_switch
// changes refDstIdx from 1 to 5, affecting 178 Switch or 89 RAS samples.
fn gdf_hash(kind: Av2ObuType, restricted: bool) -> &'static str {
    match (kind, restricted) {
        (Av2ObuType::Switch, false) => {
            "0f20da1d34befa89a2236d322cac34af284002f253112ee69676ba82e7c70f51"
        }
        (Av2ObuType::Switch, true) => {
            "a982d77fc27609057c3b21b63bfc7376869699e1be1e2533c7fb65c6f70808bd"
        }
        (Av2ObuType::RasFrame, false) => {
            "3dda338a6ca96084ae02050277681992ea5820b377de7a0d7a3bd35204ec0f57"
        }
        (Av2ObuType::RasFrame, true) => {
            "ed17e1f09d16bd75a8b64cd42ee853a6ef203751cbcf77cf696a491c1ffa3010"
        }
        _ => unreachable!(),
    }
}

const GDF_DISTANT: &str = "43a121baa915ca360fe28f2e93c9dcc57543d4d9b9a036f946d4d63c1dbd2f27";
const GDF_CASES: &[(i32, bool, &str)] = &[
    (0, true, GDF_DISTANT),
    (10, true, GDF_DISTANT),
    (
        10,
        false,
        "0af29481e32921084109ac39cecfb5d65e5b0af77235638d24c8bd39d425bbce",
    ),
    (11, false, GDF_DISTANT),
    (118, false, GDF_DISTANT),
    (127, false, GDF_DISTANT),
];

fn gdf_units(kind: Av2ObuType, hint: i32, restricted: bool) -> Vec<Av2TemporalUnit> {
    let units = switch_units(kind, StaticTools::Gdf, restricted);
    let offsets = if kind == Av2ObuType::RasFrame {
        [8, 11]
    } else {
        [5, 5]
    };
    temporal::hint_units(&units[..2], 7, &[0, hint], &offsets, (14, 0))
}

// Restricted switch at 1 followed by an unrestricted one at 2. The
// latter must keep distance one even when the source is already 8 bits.
const AFTER_RESET_HASH: &str = "7181563b0d68265a9e86149536ba964c156ab319fecf1427f5295081e7dbf0de";
fn gdf_after_reset(width: u8) -> Vec<Av2TemporalUnit> {
    let kind = Av2ObuType::Switch;
    let mut units = switch_units(kind, StaticTools::Plain, true);
    units[2] = gdf_units(kind, 2, false).pop().unwrap();
    temporal::hint_units(&units, width, &[0, 1, 2], &[5, 5, 5], (14, 0))
}

#[test]
fn gdf_uses_expanded_distances_and_the_restricted_class_even_near_zero() {
    for width in [7, 8] {
        assert_eq!(
            pixel_hash(&decode(&gdf_after_reset(width))),
            AFTER_RESET_HASH
        );
    }
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for restricted in [false, true] {
            let units = switch_units(kind, StaticTools::Gdf, restricted);
            let pictures = decode(&units);
            assert_eq!(pictures[1].order_hint(), Some(1));
            assert_eq!(pictures[2].order_hint(), Some(2));
            assert_eq!(pixel_hash(&pictures), gdf_hash(kind, restricted));
        }
        for &(hint, restricted, hash) in GDF_CASES {
            let units = gdf_units(kind, hint, restricted);
            check_unit(&units[1]).unwrap();
            assert_eq!(pixel_hash(&decode(&units)), hash);
        }
    }
}

fn explicit_prefix(kind: Av2ObuType, count: usize) -> Vec<u8> {
    let units = switch_units(kind, StaticTools::Plain, true);
    let mut raw = Vec::new();
    for unit in &units[..count] {
        for record in unit.obus() {
            let mut bytes = record.obu.encode_to_vec().unwrap();
            if record.obu.sequence_header().is_some() {
                bytes[15] |= 0x10; // explicit_ref_frame_map
            }
            raw.extend_from_slice(&bytes);
        }
    }
    raw
}

// The middle picture replaces slot 0. The old key is no longer a
// direct reference, but its hint remains a motion-field source.
fn nested_hints(at_limit: bool, use_mvs: bool) -> Vec<Av2TemporalUnit> {
    let mut raw = explicit_prefix(Av2ObuType::Switch, 1);
    let mut next = [
        0x0c, 0x1c, 0xff, 0x25, 0xe2, 0x43, 0xff, 0xc4, 0x20, 0x03, 0xc0, 0x04, 0x81,
    ]; // hint 100
    raw.extend_from_slice(TD);
    raw.extend_from_slice(&next);
    next[2..4].copy_from_slice(if at_limit {
        &[0xff, 0xfd]
    } else {
        &[0xfc, 0x05]
    });
    if use_mvs {
        next[7] |= 0x20;
    }
    raw.extend_from_slice(TD);
    raw.extend_from_slice(&next);
    assemble(&raw, &[(0, raw.len())])
}

#[test]
fn temporal_sources_keep_their_extended_hints_after_the_slot_is_replaced() {
    for (at_limit, use_mvs) in [(true, true), (false, false), (false, true)] {
        let units = nested_hints(at_limit, use_mvs);
        let frame = &units[2].frames()[0];
        let order = if at_limit { 127 } else { 128 };
        assert_eq!(frame.info().display_order_hint(), Some(order));
        assert_eq!(frame.info().reference_slots(), Some(&[0][..]));
        assert_eq!(frame.info().prediction.unwrap().use_ref_frame_mvs, use_mvs);
        let mut refs = Av2ReferenceSources::default();
        let full = refs.snapshot().heap_bytes();
        for unit in &units[..2] {
            refs.observe(&unit.frames()[0], true, ()).unwrap();
        }
        let delta = refs.snapshot();
        assert_eq!(full - delta.heap_bytes(), size_of::<Av2ReferenceState>());
        let state = delta.restore();
        let report = Av2FrameInfo::inspect_bytes_with(
            units[2].obus()[frame.obu_range().start]
                .obu
                .payload()
                .clone(),
            Av2FrameContext {
                header: frame.header(),
                sequence: frame.config().sequence(),
                multi_frame: frame.config().multi_frame(),
                references: Some(&state),
                first_picture_in_tu: true,
            },
        );
        assert_eq!(&report.parsed.unwrap(), frame.info());
        assert_eq!(
            pixel_hash(&decode(&units)),
            expected(Av2ObuType::Switch, false)
        );
    }
}

fn after_restricted(kind: Av2ObuType, old_key: bool, use_mvs: bool) -> Vec<Av2TemporalUnit> {
    let mut raw = explicit_prefix(kind, 2);
    raw.extend_from_slice(TD);
    match kind {
        Av2ObuType::Switch => raw.extend_from_slice(&[
            0x0c,
            0x1c,
            0xfc,
            0x15,
            0xe2,
            0x43,
            0xff,
            if use_mvs { 0xe4 } else { 0xc4 },
            0x20,
            0x03,
            0xc0,
            0x04,
            0x81,
        ]),
        Av2ObuType::RasFrame => raw.extend_from_slice(&[
            0x0d,
            0x1c,
            0xfc,
            0x15,
            0xff,
            0xa4,
            if old_key { 0x3f } else { 0xbf },
            if use_mvs { 0xfe } else { 0xfc },
            0x42,
            0x00,
            0x3c,
            0x00,
            0x40,
            0x81,
        ]),
        _ => unreachable!(),
    }
    assemble(&raw, &[(0, raw.len())])
}

#[test]
fn restricted_sources_supply_samples_without_motion_history() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for use_mvs in [false, true] {
            let units = after_restricted(kind, false, use_mvs);
            assert_eq!(pixel_hash(&decode(&units)), expected(kind, false));
        }
    }
    let kind = Av2ObuType::RasFrame;
    for use_mvs in [false, true] {
        let units = after_restricted(kind, true, use_mvs);
        assert_eq!(pixel_hash(&decode(&units)), expected(kind, false));
    }
}

// Keep the key in slot 0. RAS imports it by long-term ID, whereas the
// ordinary switch explicitly refreshes only slot 1. The last inter frame
// selects slot 0 with explicit dimensions and no primary reference.
fn bridged_switch(
    kind: Av2ObuType,
    restricted: bool,
    bridges: &[u8],
    replacement: Option<&[u8]>,
) -> Vec<u8> {
    let mut bytes = Vec::new();
    let stream = after_restricted(kind, true, false);
    for record in stream.iter().flat_map(Av2TemporalUnit::obus) {
        let mut raw = record.obu.encode_to_vec().unwrap();
        match record.obu.header().obu_type {
            Av2ObuType::Switch | Av2ObuType::RasFrame => {
                if kind == Av2ObuType::Switch {
                    raw[3..5].copy_from_slice(&[0x10, 0x22]);
                }
                if !restricted {
                    raw[2] &= !0x10;
                }
            }
            Av2ObuType::RegularTileGroup => {
                bytes.extend_from_slice(bridges);
                bytes.extend_from_slice(replacement.unwrap_or(&raw));
                continue;
            }
            _ => {}
        }
        bytes.extend(raw);
    }
    bytes
}

// AVM v1.0.0: 64 -> 48 -> 32 in slots 0 -> 2 -> 0, then a 64x64 inter.
const SCALED_SWITCH: &str = "100611c1e3bdc00030c62f0d38451bba5285c53fb775491408955c1c7a49cb3d";

fn scaled_switch(kind: Av2ObuType, restricted: bool) -> Vec<Av2TemporalUnit> {
    let bridges: &[u8] = match kind {
        Av2ObuType::Switch => &[4, 0x4c, 0x8d, 0x5f, 0x7c, 4, 0x4c, 0xac, 0x3e, 0xfc],
        Av2ObuType::RasFrame => &[
            5, 0x4c, 0x88, 0x25, 0xf7, 0xc0, 5, 0x4c, 0xa8, 0x0b, 0xef, 0xc0,
        ],
        _ => unreachable!(),
    };
    bridge::assemble(&bridged_switch(kind, restricted, bridges, None)).unwrap()
}

#[test]
fn restricted_switch_sources_still_supply_samples_through_a_bridge_chain() {
    use codec_av2::frame::Av2FrameSources::References;

    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for restricted in [true, false] {
            let units = scaled_switch(kind, restricted);
            let mut sources = Av2ReferenceSources::default();
            for (i, unit) in units.iter().enumerate() {
                check_unit(unit).unwrap();
                if i < 2 {
                    sources.observe(&unit.frames()[0], true, i).unwrap();
                }
            }
            let [first, second, last] = units[2].frames() else {
                panic!()
            };
            for (frame, id, from, mask) in [(first, 2, 0, 4), (second, 3, 2, 1)] {
                assert_eq!(
                    frame.info().display_order_hint(),
                    Some(if restricted { -1 } else { 0 })
                );
                assert_eq!(frame.info().refresh_mask(), Some(mask));
                assert_eq!(
                    sources.observe(frame, id == 2, id),
                    Some(References(vec![Some(from)]))
                );
            }
            assert_eq!(
                sources.observe(last, false, 4),
                Some(References(vec![Some(3)]))
            );
            for mode in [OutputMode::Display, OutputMode::Reconstruction] {
                let (shown, samples) = mlayer::rendered(&units, mode);
                assert_eq!(shown, [0, 1, 4]);
                assert_eq!(format!("{:x}", Sha256::digest(samples)), SCALED_SWITCH);
            }
        }
    }
}

#[test]
fn a_restricted_bridge_is_unavailable_for_context_size_and_redisplay() {
    use codec_av2::errors::Av2CodecError;

    for (tail, expected_field) in [
        (
            &[
                12, 0x1c, 0xfc, 0x14, 0x22, 0x43, 0xff, 0xc4, 0x20, 3, 0xc0, 4, 0x81,
            ][..],
            "primary_ref_frame",
        ),
        (
            &[
                11, 0x1c, 0xfc, 0x15, 0xe2, 0x44, 0x42, 0, 0x3c, 0, 0x40, 0x81,
            ],
            "found_ref",
        ),
        (&[3, 0x30, 0xc0, 0x14], "frame_to_show_map_idx"),
    ] {
        for restricted in [true, false] {
            let raw = bridged_switch(
                Av2ObuType::Switch,
                restricted,
                &[4, 0x4c, 0x87, 0xff, 0xc0],
                Some(tail),
            );
            let result = bridge::assemble(&raw);
            if restricted {
                assert!(
                    matches!(result, Err(Av2CodecError::FrameHeader { offset: 136, source })
                    if matches!(*source, Av2CodecError::InvalidField {field, ..} if field == expected_field))
                );
            } else {
                let (_, samples) = mlayer::rendered(&result.unwrap(), OutputMode::Display);
                assert_eq!(
                    format!("{:x}", Sha256::digest(samples)),
                    expected(Av2ObuType::Switch, false)
                );
            }
        }
    }
}

// AVM v1.0.0 --enable-sframe=1, 8-bit I420 ramps and moving patterns.
// The first three use distance 2, lag 0 and QP 116. The last uses distance
// 4, lag 10 and QP 96. Repeat the identical SH before each RAS (§7.3.8.1).
// avmdec produces the same display bytes with and without the repetition.
const NATIVE_SWITCHES: &[(&[u8], usize, &str)] = &[
    (
        include_bytes!("../data/avm-switch-explicit.obu"),
        6,
        "1b4fd8b3e800afe795363a8c21be9b1d077e836e3d0620b8ccb3dcca98ce8210",
    ),
    (
        include_bytes!("../data/avm-ras-restricted.obu"),
        6,
        "510a1553ed364289f63f4bb529569b16d20d86837c8ab095479207d61d2e2cec",
    ),
    (
        include_bytes!("../data/avm-ras-unrestricted.obu"),
        6,
        "7959dca1c8179b5d519e39386c832be03dfc5ca454e4cd99a963439cef775e7d",
    ),
    (
        include_bytes!("../data/avm-ras-reordered.obu"),
        11,
        "58b57ee4d7692a0c0ec4b0d4ab4b74e8a90fb115b8409c5bfd98eeb011d4bd5c",
    ),
];

#[test]
fn switch_history_survives_motion_projection_and_display_reordering() {
    for &(bytes, displays, digest) in NATIVE_SWITCHES {
        let units = assemble(bytes, &[(0, bytes.len())]);
        for unit in &units {
            check_unit(unit).unwrap();
        }
        let (shown, pixels) = mlayer::rendered(&units, OutputMode::Reconstruction);
        assert_eq!(shown.len(), displays);
        assert_eq!(format!("{:x}", Sha256::digest(&pixels)), digest);
    }
}

fn compare_avm(units: &[Av2TemporalUnit], expected: &str) {
    let reference = grain::avm_output(units, OutputMode::Reconstruction);
    let seq = &units[0].frames()[0].config().syntax().prefix;
    let area = seq.max_frame_width() as usize * seq.max_frame_height() as usize;
    assert_eq!(reference.len(), units.len() * area * 3 / 2);
    assert_eq!(format!("{:x}", Sha256::digest(&reference)), expected);
    let mut offset = 0;
    for_each_chunk(&decode(units), |bytes| {
        let end = offset + bytes.len();
        assert_eq!(bytes, &reference[offset..end], "at byte {offset}");
        offset = end;
    });
    assert_eq!(offset, reference.len());
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn switch_and_ras_predictions_match_the_reference_digests() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        for restricted in [true, false] {
            let units = scaled_switch(kind, restricted);
            let reference = grain::avm_output(&units, OutputMode::Reconstruction);
            assert_eq!(format!("{:x}", Sha256::digest(&reference)), SCALED_SWITCH);
            assert_eq!(
                mlayer::rendered(&units, OutputMode::Reconstruction).1,
                reference
            );
        }
    }
    for &(bytes, _, digest) in NATIVE_SWITCHES {
        let units = assemble(bytes, &[(0, bytes.len())]);
        let reference = grain::avm_output(&units, OutputMode::Reconstruction);
        assert_eq!(format!("{:x}", Sha256::digest(&reference)), digest);
        assert_eq!(
            mlayer::rendered(&units, OutputMode::Reconstruction).1,
            reference
        );
    }
    for width in [7, 8] {
        compare_avm(&gdf_after_reset(width), AFTER_RESET_HASH);
    }
    for (at_limit, use_mvs) in [(true, true), (false, false), (false, true)] {
        compare_avm(
            &nested_hints(at_limit, use_mvs),
            expected(Av2ObuType::Switch, false),
        );
    }
    for use_mvs in [false, true] {
        compare_avm(
            &after_restricted(Av2ObuType::RasFrame, true, use_mvs),
            expected(Av2ObuType::RasFrame, false),
        );
    }
    for &(obu, _, hash) in CHROMA_CCSO {
        compare_avm(&chroma_ccso_units(obu), hash);
    }
    for &(kind, models, hash) in WIENER_CASES {
        compare_avm(&wiener_units(kind, models), hash);
    }
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        let (units, hash) = moving_units(kind, None);
        compare_avm(&units, hash);
        for width in [2, 3] {
            compare_avm(&short_switch(kind, width).0, hash);
        }
        for seq in temporal_sequences(kind) {
            compare_avm(&moving_units(kind, Some(&seq)).0, hash);
        }
        compare_avm(&ccso_units(kind), CCSO_HASH);
        for use_mvs in [false, true] {
            compare_avm(
                &after_restricted(kind, false, use_mvs),
                expected(kind, false),
            );
        }
        for &(hint, restricted, hash) in GDF_CASES {
            compare_avm(&gdf_units(kind, hint, restricted), hash);
        }
        for restricted in [false, true] {
            for tools in [
                StaticTools::Plain,
                StaticTools::Motion,
                StaticTools::BruEnabled,
            ] {
                let units = switch_units(kind, tools, restricted);
                let model = matches!(tools, StaticTools::Motion) && !restricted;
                compare_avm(&units, expected(kind, model));
            }
            let units = switch_units(kind, StaticTools::Gdf, restricted);
            compare_avm(&units, gdf_hash(kind, restricted));
        }
    }
}
