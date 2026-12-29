//! AVM 1.0.0 scalable_encoder, two embedded layers of an 8-bit ramp.
//! The local LCR references no global record. Both layers of each shown
//! TU use the same order hint. The scaled cases exercise optional
//! whole-picture and per-plane raw MD5 suffix declarations.
//! The expected SHA-256 digests are over the independent avmdec output.

use super::*;
use codec_av2::{
    assembly::{
        Av2AssemblyError, Av2LocalOperatingPoint, Av2OperatingPointAssembler, Av2Output,
        Av2OutputOrder,
    },
    decode::{ReconstructionHistory, check_unit},
    errors::Av2CodecError,
    frame::{Av2FrameContext, Av2FrameInfo, Av2FrameSources, Av2ReferenceSources},
};
use wire_codec::{BitHit, BitPos, SyntaxValue, WireEncode, WireInspect, WireInspectWith};

const TIP: &[u8] = include_bytes!("../data/avm-mlayer-tip.obu");
const ORDERING: &[u8] = include_bytes!("../data/avm-mlayer-ordering.obu");
const TIE: &[u8] = include_bytes!("../data/avm-mlayer-tie.obu");
const SCALED: &[u8] = include_bytes!("../data/avm-mlayer-scaled.obu");
const SCALED_WARP: &[u8] = include_bytes!("../data/avm-mlayer-mismatch.obu");
const SCALED_EDGE: &[u8] = include_bytes!("../data/avm-mlayer-edge.obu");
const SCALED_WIDE: &[u8] = include_bytes!("../data/avm-mlayer-wide.obu");
const MONO_EDGE: &[u8] = include_bytes!("../data/avm-mono-edge.obu");
const MONO_LAYERS: &[u8] = include_bytes!("../data/avm-mlayer-mono-edge.obu");
const RAS_M7: &[u8] = include_bytes!("../data/avm-mlayer-ras-m7.obu");
const SWITCH_DELAYED: &[u8] = include_bytes!("../data/avm-mlayer-switch-delayed.obu");
const SWITCH_INTRA: &[u8] = include_bytes!("../data/avm-mlayer-switch-intra.obu");
const FOUR: &str = "a549bf871390547c90e7cc2430c8d4d043f1e3ebb1c5e29ed5cf6ef43db6d8f3";
const FIVE: &str = "2c6e9c6c0956bd1f402365cb4c144f668323bbac6f4dd7aca8e0696a2973ae3b";
const SCALED_HASH: &str = "57ccb16fd72bd35e260f7ac93a29c80c2eb3746632bf7a4db4abc966253ce0ca";

fn units(data: &[u8]) -> Vec<Av2TemporalUnit> {
    assemble(data, &[(0, data.len())])
}

fn dependencies() -> Vec<u8> {
    // Explicit M1 and T1 dependency rows, then the second TU at T1.
    let mut bytes = [
        &TIP[..17],
        &[0x19, 4, 0x88, 0x0a, 0x24, 0xca, 0xbf, 0xfe, 0x2f, 0xe7],
        &TIP[26..113],
    ]
    .concat();
    bytes[90] |= 1;
    bytes[102] |= 1;
    bytes
}

fn key(bytes: &mut Vec<u8>, layer: u8, slot: u8) {
    bytes.extend([32, 0x90, layer << 5, TIP[44], slot << 1]);
    bytes.extend(&TIP[46..74]);
}

fn three_keys() -> Vec<u8> {
    // One CLK for each M. Only the first resets the shared DPB.
    let mut bytes = vec![
        1, 8, 0x18, 4, 0x88, 0x0a, 1, 0x45, 0x5f, 0xff, 3, 0xcc, 0, 0, 1, 0xed, 0xdc, 0xd0, 0x13,
        0x57, 0xe7, 0x77, 0xea, 0x4d, 0xcc, 0xad, 0x20,
    ];
    bytes.extend(&TIP[42..74]);
    key(&mut bytes, 1, 5);
    key(&mut bytes, 2, 6);
    bytes.extend([
        1, 8, 4, 0xb0, 0x40, 0xe8, 0x0c, 1, 8, 4, 0xb0, 0x20, 0xc0, 0x14, 1, 8, 4, 0xb0, 0x40,
        0xf0, 0x1c,
    ]);
    bytes
}

fn key_after_bridge(overwrite: bool) -> Vec<u8> {
    // Repack the AVM key as an implicit M0 CLK and an implicit M1 intra
    // picture, retaining the original tile bytes in both. The first TU has hint 0.
    let mut bytes = three_keys()[..59].to_vec();
    bytes[29..38].copy_from_slice(&[0xe8, 0, 0x1a, 0x43, 0xc0, 0xbd, 0x79, 0xdf, 0xc0]);
    bytes.extend([
        5, 0xcc, 0x20, 0x8e, 0xdf, 0x84, // M1 bridge from slot 0 to slot 5 (48×49)
        32, 0x9c, 0x20, 0xe4, 2, 0x46, 0x90, 0xf0, 0x2f, 0x5e, 0x77, 0xf0,
    ]);
    bytes.extend(&TIP[53..74]);
    key(&mut bytes, 2, if overwrite { 5 } else { 6 });
    bytes.extend([1, 8, 4, 0xb0, 0x20, 0xe8, 0x0c]); // SEF for slot 5
    if !overwrite {
        bytes.extend([
            1, 8, 4, 0xb0, 0x40, 0xf0, 0x14, // M2 key
            1, 8, 3, 0x30, 0xc0, 0x1c, // original M0 key
            1, 8, 5, 0xcc, 0x20, 0xde, 0x41, 0x14, // rescale slot 5 into slot 4 (33×35)
            4, 0xb0, 0x20, 0xe0, 0x24,
        ]);
    }
    bytes
}

fn explicit_slot() -> Vec<u8> {
    // With both slots 0 and 5 populated, M1 explicitly selects M0.
    let mut bytes = [&TIP[..2], &TIP[17..74]].concat();
    bytes[6] = 0;
    bytes[17] |= 4;
    key(&mut bytes, 1, 5);
    bytes.extend([
        1, 8, 11, 0x9c, 0x20, 0xf8, 9, 0x32, 0x24, 0x34, 0x87, 0xc0, 8, 0x81,
    ]);
    bytes
}

fn full_refresh() -> Vec<u8> {
    let mut data = TIP[..42].to_vec();
    data[36] &= !8; // disable short refresh syntax
    data.extend([
        32, 0x10, 0xf0, 0, 0x11, 0xa4, 0x3c, 0x0b, 0xd7, 0x9d, 0xfc, 0,
    ]);
    data.extend(&TIP[53..74]);
    // Refresh slots 1 and 2, then redisplay the alias at 2.
    data.extend([
        11, 0x9c, 0x20, 0xf8, 0, 0x0d, 0x21, 0xa4, 0x3e, 0, 0x40, 0x81, 1, 8, 4, 0xb0, 0x20, 0xd0,
        0x0c,
    ]);
    data
}

fn no_refresh() -> Vec<u8> {
    // The M1 inter frame has no index following has_refresh_frame_flags.
    [
        &TIP[..74],
        &[10, 0x9c, 0x20, 0xf8, 0, 0x90, 0xd2, 0x1f, 0, 0x20, 0x81],
        &TIP[86..113],
    ]
    .concat()
}

fn redisplays() -> Vec<u8> {
    // A hidden M0 replaces the old M1 in slot 1. First show the key,
    // then show that M0 from M1 with a derived and an explicit hint.
    // A subsequent inter picture still predicts from slots [1, 0].
    [
        &TIP[..86],
        &[
            1, 8, 11, 0x1c, 0xf0, 8, 0x99, 0x0d, 0x21, 0xf0, 3, 0, 0x8a, 0x34, 3, 0x30, 0xc0, 0x0c,
            1, 8, 3, 0xb0, 0x20, 0xce, 1, 8, 4, 0xb0, 0x20, 0xc8, 0x1c, 1, 8, 12, 0x9c, 0x20, 0xf8,
            0x21, 0x51, 0x0d, 0x21, 0xf0, 0x2f, 0x0c, 0x91, 0xb0,
        ],
    ]
    .concat()
}

fn explicit_sef_without_prediction_access(same_layer: bool) -> Vec<u8> {
    // Slot 1 holds the immediate M1 picture. M1 with self disabled
    // and default M0 both lack prediction access to that slot.
    if same_layer {
        [&dependencies()[..87], &[1, 8, 4, 0xb1, 0x20, 0xc8, 0x0c]].concat()
    } else {
        [&TIP[..86], &[1, 8, 3, 0x30, 0xc8, 0x0c]].concat()
    }
}

fn derived_sef_without_prediction_access() -> Vec<u8> {
    // Disable both self bits. Hidden M1 T1 still predicts from the M0
    // T0 key, and is shown for the first time by an M1 T1 SEF.
    let mut data = dependencies()[..75].to_vec();
    data[26] &= !0x40;
    data.extend([
        1, 8, 12, 0x9d, 0x20, 0xf0, 8, 0x99, 0x0d, 0x21, 0xf0, 3, 0, 0x8a, 0x34, 3, 0xb1, 0x20,
        0xce,
    ]);
    data
}

fn independent_key() -> Vec<u8> {
    let mut bytes = SCALED[..85].to_vec();
    key(&mut bytes, 1, 5);
    bytes.extend([1, 8, 4, 0xb0, 0x20, 0xe8, 0x0c]);
    bytes
}

fn reordered_tip() -> Vec<u8> {
    // The same AVM ramp with six input pictures and 17 frames of
    // lookahead. Split before each M1 picture with a temporal delimiter.
    [
        &TIP[..74],
        &[1, 8],
        &TIP[74..86],
        &[
            1, 8, 0x1d, 0x1c, 0xf4, 0x14, 0x99, 0x0d, 0x21, 0xcf, 1, 0x80, 0xdf, 0x5f, 0x3a, 0xb3,
            0xd7, 0xa0, 0x46, 0xfc, 0xd3, 0xc2, 3, 0xd4, 0x80, 0x5f, 0x9d, 0xdb, 0xba, 0x3e, 0xff,
            0xb0, 1, 8, 4, 0x38, 0xd0, 0x25, 0x7d, 1, 8, 4, 0x38, 0xe0, 0x2b, 0xed, 1, 8, 0x10,
            0x9c, 0x20, 0xf4, 0x14, 0xcf, 8, 0x69, 8, 6, 0, 0xad, 0x59, 0xce, 0x3a, 0x6e, 0xa0, 1,
            8, 5, 0xb8, 0x20, 0xd0, 0x26, 0xfd, 1, 8, 5, 0xb8, 0x20, 0xe0, 0x2e, 0xe5, 1, 8, 4,
            0x38, 0xe0, 0x6d, 0xed, 1, 8, 5, 0xb8, 0x20, 0xe0, 0x6f, 0xfa, 1, 8, 4, 0x38, 0xe0,
            0x8e, 0xfe, 1, 8, 5, 0xb8, 0x20, 0xe0, 0x8b, 0xfa,
        ],
    ]
    .concat()
}

fn coincident_tip() -> Vec<u8> {
    // Nine frames of lookahead move both hidden hints from 5 to 4.
    // The final M1 TIP projects from a picture whose saved offset is zero.
    [
        &reordered_tip()[..88],
        &[
            1, 8, 0x1e, 0x1c, 0xf4, 0x10, 0x99, 0x0d, 0x21, 0xf8, 0xaf, 0xf0, 0x30, 0xf2, 0x83,
            0xeb, 0xfe, 0x42, 0x23, 0x25, 0xb3, 0x50, 0x1a, 7, 0x94, 0xf7, 0x65, 0x6b, 0xb0, 0x6b,
            0x1c, 0xbd, 0xa4, 1, 8, 4, 0x38, 0xd0, 0x25, 0x7d, 1, 8, 4, 0x38, 0xe0, 0x2b, 0xed, 1,
            8, 6, 0xb8, 0x20, 0xd0, 0x46, 0x73, 0xe0, 1, 8, 5, 0xb8, 0x20, 0xd0, 0x26, 0xff, 1, 8,
            5, 0xb8, 0x20, 0xe0, 0x2e, 0xe5, 1, 8, 4, 0x38, 0xe0, 0x6d, 0xed, 1, 8, 5, 0xb8, 0x20,
            0xe0, 0x6f, 0xfa, 1, 8, 6, 0x38, 0xe0, 0xac, 0xd9, 0x5e, 0x28, 1, 8, 7, 0xb8, 0x20,
            0xe0, 0xab, 0xe2, 0xfc, 0x28,
        ],
    ]
    .concat()
}

pub(super) fn rendered(stream: &[Av2TemporalUnit], mode: OutputMode) -> (Vec<usize>, Vec<u8>) {
    let mut decoder = Decoder::new(mode);
    let mut sources = Av2ReferenceSources::default();
    let mut order = Av2OutputOrder::default();
    let mut pictures = Vec::new();
    let mut shown = Vec::new();
    for unit in stream {
        if unit.decode_step() == codec_av2::assembly::Av2DecodeStep::DiscardLeading {
            assert!(order.observe_unit(unit, |_| unreachable!()).is_none());
            for i in 0..unit.frames().len() {
                assert!(decoder.decode_frame(unit, i).unwrap().is_none());
            }
            continue;
        }
        let releases = order.observe_unit(unit, |i| pictures.len() + i).unwrap();
        for (i, (frame, release)) in unit.frames().iter().zip(releases).enumerate() {
            let id = pictures.len();
            let source = sources.observe(frame, i == 0, id).unwrap();
            let pic = decoder.decode_frame(unit, i).unwrap();
            shown.extend(release.before);
            match source {
                Av2FrameSources::ShowExisting(slot) => {
                    assert!(pic.is_none());
                    shown.push(slot);
                }
                Av2FrameSources::References(list) => {
                    assert!(list.iter().all(Option::is_some));
                    assert!(pic.is_some());
                    if frame.output() == Av2Output::Immediate {
                        shown.push(id);
                    }
                }
            }
            pictures.push(pic);
            shown.extend(release.after);
        }
    }
    shown.extend(order.finish());
    let bytes = shown
        .iter()
        .flat_map(|&i| grain::visible_bytes(pictures[i].as_ref().unwrap()))
        .collect();
    (shown, bytes)
}

// AVM 1.0.0 tiles with repacked dependency rows and switch headers.
// The delayed stream has two independent pictures with identical hints.
// The explicit cross-layer SEF repeats one producer without consuming its
// pending implicit output. Compare the actual display sequence, not a set.
#[test]
fn layered_switches_use_native_dependency_maps_and_preserve_delayed_output() {
    for (input, order, digest) in [
        (
            RAS_M7,
            &[0, 1, 2, 3][..],
            "847a9896a307077ab59a40cb26d629e80d9eda6879d7aaf402dc411aad4907ef",
        ),
        (
            SWITCH_DELAYED,
            &[0, 1, 2, 2, 3],
            "b50534ef3243297110f96b2fb1d453cdd4c29e9cbd1cf91c933d0ec01ec0edaf",
        ),
        (
            SWITCH_INTRA,
            &[0, 1, 2],
            "6fff5b5cb8788a817c3dac5f892a272f2f9e4396eb0da821a8c3514e1aece872",
        ),
    ] {
        let stream = units(input);
        let wire: Vec<_> = stream
            .iter()
            .flat_map(|u| u.obus())
            .flat_map(|r| r.obu.encode_to_vec().unwrap())
            .collect();
        assert_eq!(wire, input);
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (shown, pixels) = rendered(&stream, mode);
            assert_eq!(shown, order);
            assert_eq!(format!("{:x}", Sha256::digest(pixels)), digest);
        }
    }
}

#[test]
fn explicit_and_derived_empty_inter_lists_allow_an_all_intra_tile() {
    // Two CLKs and the next TD. M1 has no enabled dependency. The last
    // tile is AVM 1.0.0's flat 64x64 grey picture in a regular inter frame.
    for (explicit, tail) in [
        (
            false,
            &[
                0x0b, 0x9c, 0x20, 0xf8, 0x09, 0xf1, 0x9d, 0xc3, 0xc0, 0x0c, 0x00, 0x70,
            ][..],
        ),
        (
            true,
            &[
                0x0c, 0x9c, 0x20, 0xf8, 0x09, 0xf1, 0x19, 0xdc, 0x3c, 0x00, 0xc0, 0x00, 0x70,
            ][..],
        ),
    ] {
        let mut data = SWITCH_INTRA[..201].to_vec();
        if explicit {
            data[17] |= 1; // explicit_ref_frame_map
        }
        data.extend_from_slice(tail);
        let stream = units(&data);
        let info = stream[1].frames()[0].info();
        assert_eq!(info.frame_is_inter, Some(true));
        assert_eq!(info.reference_slots(), Some(&[][..]));
        assert_eq!(
            info.parameters.as_ref().unwrap().ref_frame_idx.is_some(),
            explicit
        );
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (order, pixels) = rendered(&stream, mode);
            assert_eq!(order, [0, 1, 2]);
            assert_eq!(
                format!("{:x}", Sha256::digest(pixels)),
                "d0983ea76e21d7f14420039acfe8844c85fe44f733e2e0e60cb06f38dc489efc"
            );
        }
        if !explicit {
            // Without the keys the same frame has no known reference history.
            let missing = units(&[&data[..27], tail].concat());
            assert_eq!(missing[0].frames()[0].info().reference_slots(), None);
            assert!(matches!(
                check_unit(&missing[0]),
                Err(DecodeError::MissingReference)
            ));
        }
    }

    // An empty list cannot supply the reference pair for a TIP output.
    let tip = [
        &explicit_slot()[..59],
        &[0x01, 0x08, 0x07, 0x38, 0xe0, 0x4a, 0x8c, 0x34, 0xfd, 0x00],
    ]
    .concat();
    let Err(Av2CodecError::FrameHeader { offset: 61, source }) = bridge::assemble(&tip) else {
        panic!("expected rejected TIP")
    };
    assert!(matches!(
        *source,
        Av2CodecError::InvalidField {
            field: "use_ref_frame_mvs",
            value: 1,
        }
    ));
}

#[test]
fn empty_references_with_global_motion_keep_the_identity_base() {
    // The regular inter header signals an explicit empty list and shares
    // its flat intra tile with the control above.
    let mut inter = SWITCH_INTRA[..201].to_vec();
    inter[17] |= 1;
    inter.extend([
        0x0c, 0x9c, 0x20, 0xf8, 0x09, 0xf1, 0x19, 0xdc, 0x3c, 0x00, 0xc0, 0x00, 0x70,
    ]);
    for (mut data, flag, digest) in [
        (
            inter,
            211,
            "d0983ea76e21d7f14420039acfe8844c85fe44f733e2e0e60cb06f38dc489efc",
        ),
        (
            SWITCH_INTRA.to_vec(),
            212,
            "6fff5b5cb8788a817c3dac5f892a272f2f9e4396eb0da821a8c3514e1aece872",
        ),
    ] {
        data[21] |= 4; // enable_global_motion
        for present in [false, true] {
            if present {
                data[flag] |= 8; // use_global_motion
            }
            let stream = units(&data);
            let info = stream[1].frames()[0].info();
            assert_eq!(info.reference_slots(), Some(&[][..]));
            assert_eq!(info.global_motion.is_some(), present);
            if let Some(gm) = &info.global_motion {
                assert_eq!(gm.our_ref, 0);
                assert_eq!(gm.their_ref, None);
                assert!(gm.models.is_empty());
            }
            let (shown, pixels) = rendered(&stream, OutputMode::Reconstruction);
            assert_eq!(shown, [0, 1, 2]);
            assert_eq!(format!("{:x}", Sha256::digest(pixels)), digest);
        }
    }
}

#[test]
fn empty_lists_reject_single_and_compound_block_references() {
    // M1 uses slot 3. Repack the header without the index, preserving
    // the compressed tile so the first block still needs a reference.
    let mut single = SWITCH_INTRA[..201].to_vec();
    single[10] |= 0x18; // allow M1 prediction
    single[17] |= 1;
    let mut no_single = single.clone();
    single.extend([
        0x0f, 0x9c, 0x20, 0xf8, 0x09, 0xf2, 0xe2, 0x0e, 0xe1, 0xe0, 0x06, 0x00, 0x09, 0x52, 0x84,
        0x80,
    ]);
    no_single.extend([
        0x0e, 0x9c, 0x20, 0xf8, 0x09, 0xf1, 0x10, 0x77, 0x0f, 0x00, 0x30,
    ]);
    no_single.extend_from_slice(&single[213..]);

    // AVM 1.0.0, 64x64 interpolated ramps, q100. The last coded
    // picture is T1 and uses slots 0 and 1 without skip mode.
    let compound = vec![
        0x01, 0x08, 0x17, 0x04, 0x80, 0x0a, 0x04, 0x15, 0x7f, 0xfc, 0x0f, 0x30, 0x00, 0x00, 0x07,
        0x37, 0x66, 0x93, 0x9a, 0x3c, 0xb9, 0xf5, 0x26, 0xe6, 0x2d, 0x20, 0x1d, 0x10, 0xe6, 0x00,
        0xe3, 0x90, 0x00, 0xc5, 0x80, 0x2b, 0x56, 0x02, 0x03, 0x13, 0x90, 0x40, 0x01, 0xfb, 0x6b,
        0x0d, 0x8e, 0x67, 0x65, 0xfc, 0xb6, 0xe6, 0x7c, 0x18, 0x09, 0xe0, 0x01, 0x08, 0x23, 0x1c,
        0xf4, 0x11, 0x02, 0x90, 0xb2, 0x58, 0x00, 0xc0, 0xbe, 0xf9, 0x82, 0x22, 0xdf, 0x34, 0x0d,
        0xed, 0xc4, 0x8d, 0x00, 0x09, 0x06, 0xe4, 0x07, 0x11, 0xdf, 0x77, 0xe0, 0x5d, 0xd6, 0xed,
        0x58, 0x1d, 0x1c, 0x3c, 0x01, 0x08, 0x11, 0x1d, 0xf4, 0x09, 0x04, 0xa0, 0x46, 0x55, 0x00,
        0x58, 0xfe, 0xf0, 0xdc, 0x79, 0xa2, 0x74, 0xdf, 0xb8,
    ];
    let mut no_compound = compound.clone();
    no_compound[98..106].copy_from_slice(&[0xf4, 0x09, 0x04, 0x81, 0x95, 0x40, 0x16, 0x00]);

    for (control, missing, expected, digest) in [
        (
            single,
            no_single,
            [Some(3), None],
            "5f597c7ce54119ef0b7dec127ed974caf5a6be8b15948831bf130356271add16",
        ),
        (
            compound,
            no_compound,
            [Some(0), Some(1)],
            "32bcb48b6de6d6e31634391c1a90e616fed1248861ee5f4bf19ca1271356e0c2",
        ),
    ] {
        let control = units(&control);
        let missing = units(&missing);
        let index = control.len() - 1;
        let (_, pixels) = rendered(&control, OutputMode::Display);
        assert_eq!(format!("{:x}", Sha256::digest(pixels)), digest);
        let bad = &missing[index];
        assert_eq!(bad.frames()[0].info().reference_slots(), Some(&[][..]));
        check_unit(bad).unwrap();
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let prime = |stream: &[Av2TemporalUnit]| {
                let mut decoder = Decoder::new(mode);
                for unit in &stream[..index] {
                    for i in 0..unit.frames().len() {
                        decoder.decode_frame(unit, i).unwrap().unwrap();
                    }
                }
                decoder
            };
            let picture = prime(&control)
                .decode_frame_with_blocks(&control[index], 0, 1 << 20)
                .unwrap()
                .unwrap();
            let map = picture.blocks.unwrap();
            let first = &map.blocks()[0];
            assert!(!first.skip_mode);
            assert_eq!(first.references.map(|r| r.map(|r| r.slot)), expected);

            let mut decoder = prime(&missing);
            assert!(matches!(
                decoder.decode_frame(bad, 0),
                Err(DecodeError::Backend(rav2d::Rav2dError::InvalidData))
            ));
            assert!(matches!(
                decoder.decode_frame(bad, 0),
                Err(DecodeError::MissingReference)
            ));
        }
    }
}

#[test]
fn empty_switch_list_permits_intra_but_rejects_a_block_reading_a_reference() {
    // §6.19.7.11 read_single_ref requires NumTotalRefs > 0. The
    // compressed inter tile is unchanged from the one-reference control.
    let bad = units(include_bytes!("../data/avm-mlayer-switch-no-ref.obu"));
    let clean = units(SWITCH_INTRA);
    assert_eq!(bad.len(), 2);
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let mut decoder = Decoder::new(mode);
        for i in 0..bad[0].frames().len() {
            decoder.decode_frame(&bad[0], i).unwrap().unwrap();
        }
        assert!(matches!(
            decoder.decode_frame(&bad[1], 0),
            Err(DecodeError::Backend(rav2d::Rav2dError::InvalidData))
        ));
        assert!(matches!(
            decoder.decode_frame(&bad[1], 0),
            Err(DecodeError::MissingReference)
        ));
        for unit in &clean {
            for i in 0..unit.frames().len() {
                decoder.decode_frame(unit, i).unwrap().unwrap();
            }
        }
    }
}

#[test]
fn native_dependencies_keep_the_original_wire_and_ordered_producers() {
    for (data, temporal) in [(TIP[..113].to_vec(), false), (dependencies(), true)] {
        let stream = units(&data);
        let mut history = None;
        let mut original = Vec::new();
        let mut refs = Av2ReferenceSources::default();
        let mut producers = Vec::new();
        let seq = &data[17..42 + usize::from(temporal)];
        let report = Av2Obu::inspect_slice(seq);
        assert_eq!(report.parsed.unwrap(), Av2Obu::decode_exact(seq).unwrap());
        assert!(report.tree.diagnostics.is_empty());
        assert!(!report.tree.output_budget_exhausted);
        let count = report
            .tree
            .find_by_path("open_bitstream_unit.sequence_header_obu.seq_max_mlayer_cnt_minus_1")
            .unwrap();
        assert_eq!(count.value, SyntaxValue::UInt(1));
        assert_eq!(count.span.start, BitPos::from_total_bits(0, 41));
        assert_eq!(count.span.end, BitPos::from_total_bits(0, 42));
        assert_eq!(
            report.tree.node_at_bit(count.span.start),
            BitHit::Node(count.id)
        );
        for (t, unit) in stream.iter().enumerate() {
            assert_eq!(unit.is_closed_random_access(), t == 0);
            check_unit(unit).unwrap();
            history = Some(ReconstructionHistory::advance(history.as_ref(), unit).unwrap());
            for record in unit.obus() {
                assert_eq!(record.offset, original.len());
                original.extend(record.obu.encode_to_vec().unwrap());
            }
            for (m, frame) in unit.frames().iter().enumerate() {
                assert_eq!(frame.header().mlayer_id() as usize, m);
                assert_eq!(frame.header().tlayer_id(), u8::from(temporal && t == 1));
                assert_eq!(frame.info().display_order_hint(), Some(t as i32));
                let state = refs.snapshot_for(frame).restore();
                let report = Av2FrameInfo::inspect_bytes_with(
                    unit.obus()[frame.obu_range().start].obu.payload().clone(),
                    Av2FrameContext {
                        header: frame.header(),
                        sequence: frame.config().sequence(),
                        multi_frame: frame.config().multi_frame(),
                        references: Some(&state),
                        first_picture_in_tu: m == 0,
                    },
                );
                assert_eq!(&report.parsed.unwrap(), frame.info());
                assert!(report.tree.diagnostics.is_empty());
                assert!(!report.tree.output_budget_exhausted);
                let index = report
                    .tree
                    .find_by_path("frame_header_info.parameters.frame_to_refresh")
                    .unwrap();
                let start = if m + t == 0 { 12 } else { 16 };
                assert_eq!(index.value, SyntaxValue::UInt((m + t) as u64));
                assert_eq!(index.span.start, BitPos::from_total_bits(0, start));
                assert_eq!(index.span.end, BitPos::from_total_bits(0, start + 3));
                assert_eq!(
                    report.tree.node_at_bit(index.span.start),
                    BitHit::Node(index.id)
                );
                producers.push(refs.observe(frame, m == 0, producers.len()).unwrap());
            }
        }
        assert_eq!(original, data);
        use Av2FrameSources::References;
        assert_eq!(
            producers,
            [
                References(vec![]),
                References(vec![Some(0)]),
                References(vec![Some(0)]),
                References(vec![Some(2), Some(0)])
            ]
        );
        let pictures = decode(&stream);
        assert!(pictures.iter().all(|pic| !pic.checks_redisplay_hashes()));
        assert_eq!(pixel_hash(&pictures), FOUR);
    }
}

fn single_base_slot(slot: u8) -> Vec<u8> {
    let mut data = TIP[..86].to_vec();
    data[45] = slot << 1; // M0 CLK refreshes just this slot
    data
}

#[test]
fn a_single_cross_layer_reference_does_not_require_an_image_in_slot_zero() {
    for slot in 0..8 {
        let stream = units(&single_base_slot(slot));
        let frames = stream[0].frames();
        assert_eq!(frames[0].info().refresh_mask(), Some(1 << slot));
        assert_eq!(frames[1].info().reference_slots(), Some(&[slot][..]));
        assert_eq!(
            pixel_hash(&decode(&stream)),
            "c897f679ffc32c49ae05fca7fb6fb1c9fadf6ee8e90d48f4067edf9a555bd562"
        );
    }
}

#[test]
fn a_second_layer_key_cannot_activate_another_sequence_in_the_same_tu() {
    let keys = three_keys();
    let mut padded = keys[2..27].to_vec();
    padded[0] += 1;
    padded.push(0);
    // The same declaration with seq_header_id 1, including a zero byte
    // after the stop bit. It may be present without being activated.
    let other = [
        0x19, 4, 0x42, 2, 0x80, 0x51, 0x57, 0xff, 0xc0, 0xf3, 0, 0, 0, 0x7b, 0x77, 0x34, 4, 0xd5,
        0xf9, 0xdd, 0xfa, 0x93, 0x73, 0x2b, 0x48, 0,
    ];
    for (second, selected) in [(&padded[..], 27), (&other[..], 2)] {
        let bytes = [&keys[..27], second, &keys[27..92]].concat();
        let stream = units(&bytes);
        assert_eq!(stream[0].config().unwrap().sequence_offset(), selected);
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (ids, samples) = rendered(&stream, mode);
            assert_eq!(ids, [0, 1]);
            assert_eq!(
                format!("{:x}", Sha256::digest(samples)),
                "c897f679ffc32c49ae05fca7fb6fb1c9fadf6ee8e90d48f4067edf9a555bd562"
            );
        }
    }
    // Repack the M1 CLK to select ID 1. Both keys belong to one CVS (§7.3.6).
    let mut switched = [&keys[..27], &other, &keys[27..92]].concat();
    let offset = 59 + other.len();
    switched[offset + 3..offset + 12]
        .copy_from_slice(&[0xd4, 2, 0x8d, 0x21, 0xe0, 0x5e, 0xbc, 0xef, 0xe0]);
    assert!(matches!(
        bridge::assemble(&switched),
        Err(Av2CodecError::Assembly {
            offset: 85,
            problem: Av2AssemblyError::SequenceChange,
        })
    ));
}

#[test]
fn sparse_layers_and_repeated_keys_reset_once_per_stream() {
    let single = [&TIP[..74], &TIP[86..100], &TIP[113..122]].concat();
    let stream = units(&single);
    assert!(stream[0].is_closed_random_access());
    assert_eq!(
        pixel_hash(&decode(&stream)),
        "b0840e080d857f89a74c6edbc51b5d8052d38283db9a71bf68640ebe29e6d212"
    );
    let keys = units(&three_keys());
    assert!(keys[0].is_closed_random_access());
    assert_eq!(keys[0].frames().len(), 3);
    let (ids, bytes) = rendered(&keys, OutputMode::Reconstruction);
    assert_eq!(ids, [0, 1, 2, 1, 0, 2]);
    assert_eq!(
        format!("{:x}", Sha256::digest(bytes)),
        "537ac275fa0943582fbb366952dfaf673921980159613e933ed4cc2e0006f58c"
    );
    let explicit = units(&explicit_slot());
    assert_eq!(
        explicit[1].frames()[0].info().reference_slots(),
        Some(&[0][..])
    );
    let masks = units(&full_refresh());
    assert_eq!(masks[0].frames()[1].info().refresh_mask(), Some(6));
    for stream in [masks, explicit] {
        let (ids, bytes) = rendered(&stream, OutputMode::Reconstruction);
        assert_eq!(ids.len(), 3);
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes)),
            "5c76dacdb30795cdd704ea7b838e17c4a446227fea2f88cb77035e11a369e642"
        );
    }
    let cleared = units(&no_refresh());
    assert_eq!(cleared[0].frames()[1].info().refresh_mask(), Some(0));
    assert_eq!(pixel_hash(&decode(&cleared)), FOUR);
}

#[test]
fn upper_layer_key_releases_implicit_pictures_and_refreshes_only_its_slots() {
    for (overwrite, shown, digest) in [
        (
            false,
            &[0, 2, 3, 1, 3, 0, 7][..],
            "e2015bc784549f995ad087daf5025bbc6d03e59d4707382de591f3910f035587",
        ),
        (
            true,
            &[0, 2, 3, 3],
            "77f84f54024a555aa1291217f6b2c5fd54751da854f333dc997000463cdaf375",
        ),
    ] {
        let stream = units(&key_after_bridge(overwrite));
        let first = &stream[0];
        check_unit(first).unwrap();
        let bridge = &first.frames()[1];
        assert_eq!(bridge.info().bridge_frame_ref_idx, Some(0));
        assert_eq!(bridge.info().refresh_mask(), Some(1 << 5));
        assert_eq!(bridge.display_size(), Some((48, 49)));
        let mut order = Av2OutputOrder::default();
        let releases = order.observe_unit(first, |i| i).unwrap();
        assert_eq!(releases[3].before, [0, 2]);
        assert!(order.finish().is_empty());
        let slot = if overwrite { 5 } else { 6 };
        assert_eq!(first.frames()[3].info().refresh_mask(), Some(1 << slot));
        if !overwrite {
            // Exercise an actual backend read of the saved bridge after the SEFs.
            let scaled = &stream[4].frames()[0];
            assert_eq!(scaled.info().bridge_frame_ref_idx, Some(5));
            assert_eq!(scaled.display_size(), Some((33, 35)));
        }
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (ids, pixels) = rendered(&stream, mode);
            assert_eq!(ids, shown);
            assert_eq!(format!("{:x}", Sha256::digest(pixels)), digest);
        }
    }
}

#[test]
fn upper_layer_key_still_requires_a_new_layer_and_live_sef_slots() {
    let data = key_after_bridge(false);
    let mut same_layer = data[..131].to_vec();
    same_layer[100] = 0x20; // second CLK now follows the M1 intra picture in M1
    assert!(matches!(
        bridge::assemble(&same_layer),
        Err(Av2CodecError::Assembly {
            offset: 98,
            problem: Av2AssemblyError::FrameOrder,
        })
    ));

    // Overwriting slot 5 never created slot 6. Starting another TU with
    // a fresh M0 CLK clears the whole map, including the old bridge.
    let mut absent = key_after_bridge(true);
    absent.extend(&data[138..145]);
    let restart = [&data[..131], &data[..59], &[4, 0xb0, 0x20, 0xe8, 4]].concat();
    for (input, expected, slot) in [(absent, 140, 6), (restart, 190, 5)] {
        let Err(Av2CodecError::FrameHeader { offset, source }) = bridge::assemble(&input) else {
            panic!("expected rejected SEF at {expected}")
        };
        assert_eq!(offset, expected);
        assert!(matches!(*source, Av2CodecError::InvalidField {
            field: "frame_to_show_map_idx", value,
        } if value == slot));
    }
}

#[test]
fn a_hidden_replacement_supplies_both_cross_layer_redisplays() {
    let stream = units(&redisplays());
    for (t, hint) in [(2, 2), (3, 3)] {
        let frame = &stream[t].frames()[0];
        assert_eq!(frame.header().mlayer_id(), 1);
        assert_eq!(frame.info().display_order_hint(), Some(hint));
    }
    assert_eq!(
        stream[4].frames()[0].info().reference_slots(),
        Some(&[1, 0][..])
    );
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let (ids, bytes) = rendered(&stream, mode);
        assert_eq!(ids, [0, 1, 0, 2, 2, 6]);
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes)),
            "69d2bad486481f0d66fec798e116169738615d0a7d56013dbdc6df44cfb8dd69"
        );
    }
}

#[test]
fn redisplay_selects_a_live_slot_independently_of_prediction_dependencies() {
    for same_layer in [false, true] {
        let stream = units(&explicit_sef_without_prediction_access(same_layer));
        let sef = &stream[1].frames()[0];
        assert_eq!(sef.header().mlayer_id(), u8::from(same_layer));
        assert_eq!(sef.info().frame_to_show_map_idx, Some(1));
        assert_eq!(sef.info().display_order_hint(), Some(1));
        let (ids, samples) = rendered(&stream, OutputMode::Reconstruction);
        assert_eq!(ids, [0, 1, 1]);
        assert_eq!(
            format!("{:x}", Sha256::digest(samples)),
            "5c76dacdb30795cdd704ea7b838e17c4a446227fea2f88cb77035e11a369e642"
        );
    }
    let stream = units(&derived_sef_without_prediction_access());
    let [hidden, sef] = stream[1].frames() else {
        panic!()
    };
    let seq = hidden.config().syntax();
    assert_eq!(seq.mlayer_dependency_map.as_deref(), Some(&[1, 1][..]));
    assert_eq!(seq.tlayer_dependency_map[1], [1, 1]);
    assert_eq!(hidden.info().reference_slots(), Some(&[0][..]));
    assert_eq!(hidden.output(), Av2Output::NotOutput);
    assert_eq!(sef.info().frame_to_show_map_idx, Some(1));
    assert_eq!(sef.info().sef_order_hint, None);
    assert_eq!(sef.info().display_order_hint(), Some(2));
    let (ids, samples) = rendered(&stream, OutputMode::Display);
    assert_eq!(ids, [0, 1]);
    assert_eq!(
        format!("{:x}", Sha256::digest(samples)),
        "87981a5e36b96d0cff554e1e181df419b9741ddd8b8be212cd43ec4ea73b83f5"
    );
}

#[test]
fn a_missing_base_is_not_seekable_and_a_bad_sibling_has_its_own_offset() {
    let missing = units(&[&TIP[..42], &TIP[74..86]].concat());
    assert!(!missing[0].is_closed_random_access());
    assert!(missing[0].frames()[0].info().missing_reference_history());
    assert!(matches!(
        check_unit(&missing[0]),
        Err(DecodeError::MissingReference)
    ));
    let mut decoder = Decoder::default();
    assert!(matches!(
        decoder.decode_frame(&missing[0], 0),
        Err(DecodeError::MissingReference)
    ));
    let mut data = TIP[..86].to_vec();
    data[78] |= 8; // M1 cannot use hint 1 alongside M0 hint 0
    let mut assembler = Av2TemporalAssembler::default();
    let mut offset = 0;
    for obu in Av2ObuStream::decode_exact(data.as_slice()).unwrap().obus {
        let len = obu.encoded_len();
        assembler.push(offset, obu).unwrap();
        offset += len;
    }
    assert!(matches!(
        assembler.finish(),
        Err(Av2CodecError::Assembly {
            offset: 74,
            problem: Av2AssemblyError::FrameOrder,
            ..
        })
    ));
    let valid = units(&TIP[..113]);
    assert!(matches!(
        decoder.decode_frame(&valid[1], 0),
        Err(DecodeError::MissingReference)
    ));
    assert!(decoder.decode_frame(&valid[0], 0).unwrap().is_some());
}

#[test]
fn a_same_hint_sibling_cannot_replace_the_second_past_tip_reference() {
    let prefix = units(&TIP[..122]);
    let frame = &prefix[2].frames()[0];
    assert_eq!(
        frame.info().prediction.unwrap().tip_reference_pair,
        Some([0, 1])
    );
    assert_eq!(pixel_hash(&decode(&prefix)), FIVE);
    let stream = units(TIP);
    let info = stream[2].frames()[1].info();
    assert_eq!(info.reference_slots(), Some(&[2, 1, 0][..]));
    assert_eq!(info.prediction.unwrap().tip_reference_pair, Some([1, 2]));
    assert_eq!(info.refresh_mask(), Some(8));
    assert_eq!(
        pixel_hash(&decode(&stream)),
        "ed235f40160ee4c64618bbe92c5d9e23251b167895471bf71b011fe5abe8b6a5"
    );
}

#[test]
fn reordered_tip_skips_overlay_edges_and_keeps_coincident_motion_unrefined() {
    let stream = units(&reordered_tip());
    let hidden = stream[6].frames()[0].info();
    assert_eq!(hidden.reference_slots(), Some(&[2, 3, 0, 4, 1][..]));
    assert_eq!(hidden.prediction.unwrap().tip_reference_pair, Some([1, 0]));
    let immediate = stream[7].frames()[0].info();
    assert_eq!(immediate.reference_slots(), Some(&[3, 5, 0, 2, 4, 1][..]));
    assert_eq!(
        immediate.prediction.unwrap().tip_reference_pair,
        Some([2, 0])
    );
    let (ids, bytes) = rendered(&stream, OutputMode::Reconstruction);
    assert_eq!(ids, [0, 1, 4, 7, 3, 6, 8, 9, 10, 11, 2, 5]);
    assert_eq!(
        format!("{:x}", Sha256::digest(bytes)),
        "6f404830d8886d551c8866b3e2dcdc46cc0c9db14e301fefc138af8107b28400"
    );
}

#[test]
fn a_valid_zero_offset_must_prevent_replacement_by_later_motion() {
    let stream = units(&coincident_tip());
    let info = stream[11].frames()[0].info();
    assert_eq!(info.reference_slots(), Some(&[4, 1, 7, 5, 2, 6, 3][..]));
    assert_eq!(info.prediction.unwrap().tip_reference_pair, Some([1, 2]));
    let (ids, samples) = rendered(&stream, OutputMode::Reconstruction);
    assert_eq!(ids, [0, 1, 4, 7, 3, 6, 8, 9, 2, 5, 10, 11]);
    assert_eq!(
        format!("{:x}", Sha256::digest(samples)),
        "5ac660ec39b23efb39ea255ffdaadd85a3133f2139499e9acbc1396e6546bb56"
    );
}

#[test]
fn coincident_compound_references_keep_their_saved_order_and_optflow_syntax() {
    // AVM 1.0.0, 96x96 ramp, 17-frame lookahead. In the six-input
    // stream M1 at hint 3 stores [coincident, past]. Swapping them
    // changes the lower-right block at hint 4 and the following TIP.
    let stream = units(ORDERING);
    let next = stream[4].frames()[1].info();
    assert_eq!(next.reference_slots(), Some(&[5, 7, 1, 4, 2, 6, 3][..]));
    assert_eq!(next.prediction.unwrap().tip_reference_pair, Some([1, 0]));
    let (shown, samples) = rendered(&stream, OutputMode::Reconstruction);
    assert_eq!(shown.len(), 12);
    assert_eq!(
        format!("{:x}", Sha256::digest(samples)),
        "fc3a906bd4df715848e04ceafc097e25c0ce3ce02c3b22c9ba3b3cdf83248be5"
    );

    // Ten inputs, a delimiter before each M1 frame. At hint 3 the
    // second interpolation pair ties. Its past projection comes first.
    // The first block uses [coincident, future] without use_optflow.
    let stream = units(TIE);
    let tied = stream[11].frames()[0].info();
    assert_eq!(tied.reference_slots(), Some(&[0, 6, 7, 2, 3, 4, 5][..]));
    assert_eq!(tied.prediction.unwrap().tip_reference_pair, Some([2, 0]));
    let (shown, samples) = rendered(&stream, OutputMode::Reconstruction);
    assert_eq!(shown.len(), 20);
    assert_eq!(
        format!("{:x}", Sha256::digest(samples)),
        "a126769d8ddfde719064bbd40387d983042ad09d5b0657a1114f88e855712353"
    );
}

#[test]
fn reduced_and_scaled_producers_accept_optional_raw_hashes() {
    let stream = units(SCALED);
    assert!(stream[0].is_closed_random_access());
    for (t, unit) in stream.iter().enumerate() {
        assert_eq!(unit.frames().len(), 2);
        for (m, frame) in unit.frames().iter().enumerate() {
            assert_eq!(usize::from(frame.header().mlayer_id()), m);
            assert_eq!(frame.header().tlayer_id(), u8::from(t == 1));
            assert_eq!(frame.info().display_order_hint(), Some((2 * t) as i32));
        }
    }
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let pictures = decode_mode(&stream, mode);
        assert_eq!(pictures.len(), 6);
        assert!(pictures.iter().all(Picture::checks_redisplay_hashes));
        assert_eq!(pixel_hash(&pictures), SCALED_HASH);
    }
    // An unrelated smaller slot is live at M1, but its independent key
    // and its redisplay use no scaled references.
    let separate = units(&independent_key());
    let pictures = decode(&separate);
    assert!(pictures[0].checks_redisplay_hashes());
    assert!(!pictures[1].checks_redisplay_hashes());
    assert_eq!(rendered(&separate, OutputMode::Reconstruction).0, [0, 1, 1]);
    for data in [SCALED, SCALED_WARP, SCALED_EDGE, SCALED_WIDE, MONO_LAYERS] {
        let bare = units(&without_hashes(data));
        let expected = rendered(&units(data), OutputMode::Reconstruction);
        for unit in &bare {
            check_unit(unit).unwrap();
        }
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            assert_eq!(rendered(&bare, mode), expected);
        }
    }
}

fn scaled_redisplay(first: &[u8], slot: u8, producer_hashes: bool) -> Vec<u8> {
    // Redeclare the selected producer's payload on the M1 instruction.
    let stream = Av2ObuStream::decode_exact(first).unwrap();
    let source = stream
        .obus
        .iter()
        .find(|obu| obu.metadata().is_some() && obu.header().mlayer_id() == slot)
        .unwrap();
    let suffix = Av2Obu::try_new(
        stream.obus.last().unwrap().header(),
        source.payload().clone(),
    )
    .unwrap();
    let mut data = if producer_hashes {
        first.to_vec()
    } else {
        without_hashes(first)
    };
    data.extend([1, 8, 4, 0xb0, 0x20, 0xc0 | slot << 3, 0x0c]);
    data.extend(suffix.encode_to_vec().unwrap());
    data
}

#[test]
fn scaled_redisplay_checks_the_actual_producer_even_at_full_output_size() {
    for first in [&SCALED[..168], &MONO_LAYERS[..116]] {
        for (slot, producer_hashes) in [(0, false), (1, false), (0, true), (1, true)] {
            let mut data = scaled_redisplay(first, slot, producer_hashes);
            let mut plain_sef = Av2ObuStream::decode_exact(data.as_slice()).unwrap();
            assert!(plain_sef.obus.pop().unwrap().metadata().is_some());
            for stream in [units(&plain_sef.encode_to_vec().unwrap()), units(&data)] {
                let (shown, _) = rendered(&stream, OutputMode::Display);
                assert_eq!(shown, [0, 1, usize::from(slot)]);
            }
            let last = data.len() - 2;
            data[last] ^= 1; // Only the SEF's raw declaration changed.
            let bad = units(&data);
            check_unit(&bad[1]).unwrap();
            for mode in [OutputMode::Reconstruction, OutputMode::Display] {
                let mut decoder = Decoder::new(mode);
                for index in 0..2 {
                    decoder.decode_frame(&bad[0], index).unwrap().unwrap();
                }
                assert!(matches!(
                    decoder.decode_frame(&bad[1], 0),
                    Err(DecodeError::RawHashMismatch)
                ));
                assert!(matches!(
                    decoder.decode_frame(&bad[1], 0),
                    Err(DecodeError::MissingReference)
                ));
                decoder.decode_frame(&bad[0], 0).unwrap().unwrap();
            }
        }
    }
}

#[test]
fn monochrome_edge_partitions_keep_the_extended_split_symbol() {
    // AVM 1.0.0 avmenc --monochrome 28x24, then scalable_encoder with
    // a 26x34 base and a 52x68 enhancement. A 32x16 block at the bottom
    // edge keeps its horizontal extended split even without a UV child.
    for (data, layers, count, digest) in [
        (
            MONO_EDGE,
            1,
            3,
            "1476deb8cc2e9ac641a49709609277e5e9f6fd3cddc1b90491e0c7e8088ebd7f",
        ),
        (
            MONO_LAYERS,
            2,
            4,
            "908c7d053b82155a3bf00dee2ed0b5a228e39f8140d81fa2d96ad46a70da111f",
        ),
    ] {
        let stream = units(data);
        assert_eq!(stream.len(), count);
        assert!(stream.iter().all(|unit| unit.frames().len() == layers));
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let (shown, pixels) = rendered(&stream, mode);
            assert_eq!(shown.len(), count * layers);
            assert_eq!(format!("{:x}", Sha256::digest(pixels)), digest);
        }
    }
}

#[test]
fn scaled_warp_uses_the_reference_grid_and_preserves_following_predictions() {
    // AVM 1.0.0 scalable_encoder, two M layers with 2:1 scaling.
    // The 28x28 reference occupies a 32x32 MI grid. The following
    // pictures also use the reconstructed enhancement layer.
    for (data, width, height, count, digest) in [
        (
            SCALED_WARP,
            96,
            96,
            1,
            "ee4698a233987132442deb9169019959ffef82e9c135bf3c6537741a170bc096",
        ),
        (
            SCALED_EDGE,
            56,
            56,
            4,
            "834a22eb0d8f138ae1c5ba2853c70213876a94c59a9f8e532a9ea9a06c5bb698",
        ),
        (
            SCALED_WIDE,
            160,
            96,
            1,
            "fcf4f6db57f751d5fffbac673d8ad93bd97667cb24467a5c9b2e596576a533e5",
        ),
    ] {
        let stream = units(data);
        assert_eq!(stream.len(), count);
        assert_eq!(
            stream[0].frames()[1].info().reference_slots(),
            Some(&[0][..])
        );
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let pictures = decode_mode(&stream, mode);
            assert_eq!(pictures.len(), 2 * count);
            for [base, enhancement] in pictures.as_chunks::<2>().0 {
                assert_eq!(base.size(), (width / 2, height / 2));
                assert_eq!(enhancement.size(), (width, height));
            }
            assert_eq!(pixel_hash(&pictures), digest);
        }
    }
}

#[test]
fn scaled_prediction_disagreement_never_commits_the_wrong_picture() {
    // Corrupt only an enhancement-layer declaration, leaving both
    // producers and the base layer's declaration intact.
    let mut damaged_warp = SCALED_WARP.to_vec();
    damaged_warp[SCALED_WARP.len() - 2] ^= 1;
    let stream = units(&damaged_warp);
    check_unit(&stream[0]).unwrap();
    let good = units(SCALED);
    let mut changed = SCALED[..168].to_vec();
    changed[119] ^= 1;
    let damaged = units(&changed);
    let mut mono = MONO_LAYERS[..116].to_vec();
    mono[114] ^= 1;
    let mono = units(&mono);
    check_unit(&mono[0]).unwrap();
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let mut decoder = Decoder::new(mode);
        for (rejected, size) in [
            (&stream[0], (48, 48)),
            (&damaged[0], (32, 32)),
            (&mono[0], (26, 34)),
        ] {
            let key = decoder.decode_frame(rejected, 0).unwrap().unwrap();
            assert_eq!(key.size(), size);
            assert!(matches!(
                decoder.decode_frame(rejected, 1),
                Err(DecodeError::RawHashMismatch)
            ));
            assert!(matches!(
                decoder.decode_frame(rejected, 1),
                Err(DecodeError::MissingReference)
            ));
            assert!(matches!(
                decoder.decode_frame(&good[1], 0),
                Err(DecodeError::MissingReference)
            ));
        }
        for index in 0..2 {
            decoder.decode_frame(&good[0], index).unwrap().unwrap();
        }
    }
}

#[test]
#[ignore = "requires AVM 1.0.0 avmdec on PATH"]
fn every_embedded_layer_matches_the_independent_decoder() {
    for data in [
        TIP.to_vec(),
        single_base_slot(7),
        reordered_tip(),
        coincident_tip(),
        ORDERING.to_vec(),
        TIE.to_vec(),
        SCALED.to_vec(),
        SCALED_WARP.to_vec(),
        SCALED_EDGE.to_vec(),
        SCALED_WIDE.to_vec(),
        MONO_EDGE.to_vec(),
        MONO_LAYERS.to_vec(),
        RAS_M7.to_vec(),
        SWITCH_DELAYED.to_vec(),
        SWITCH_INTRA.to_vec(),
        three_keys(),
        key_after_bridge(false),
        key_after_bridge(true),
        explicit_slot(),
        dependencies(),
        full_refresh(),
        no_refresh(),
        redisplays(),
        explicit_sef_without_prediction_access(false),
        explicit_sef_without_prediction_access(true),
        derived_sef_without_prediction_access(),
        independent_key(),
        scaled_redisplay(&SCALED[..168], 0, true),
        scaled_redisplay(&SCALED[..168], 1, true),
        scaled_redisplay(&SCALED[..168], 0, false),
        scaled_redisplay(&SCALED[..168], 1, false),
        scaled_redisplay(&MONO_LAYERS[..116], 0, false),
        scaled_redisplay(&MONO_LAYERS[..116], 1, false),
        without_hashes(SCALED),
        without_hashes(MONO_LAYERS),
    ] {
        let stream = units(&data);
        let (_, actual) = rendered(&stream, OutputMode::Reconstruction);
        let reference = grain::avm_output(&stream, OutputMode::Reconstruction);
        assert_eq!(actual.len(), reference.len());
        for (a, b) in actual.chunks(64).zip(reference.chunks(64)) {
            assert_eq!(a, b);
        }
    }
}

fn extracted(data: &[u8], choice: Av2LocalOperatingPoint) -> Vec<Av2TemporalUnit> {
    extract(data, &mut Av2OperatingPointAssembler::new(choice)).unwrap()
}

fn extract(
    data: &[u8],
    point: &mut Av2OperatingPointAssembler,
) -> Result<Vec<Av2TemporalUnit>, Av2CodecError> {
    let mut source = Av2TemporalAssembler::default();
    let mut result = Vec::new();
    let mut offset = 0;
    for obu in Av2ObuStream::decode_exact(data).unwrap().obus {
        let size = obu.encoded_len();
        if let Some(original) = source.push(offset, obu).unwrap() {
            result.extend(point.select(&source, &original)?.unit);
        }
        offset += size;
    }
    let last = source.finish().unwrap().unwrap();
    result.extend(point.select(&source, &last)?.unit);
    source.finish_bitstream().unwrap();
    point.clone().finish_bitstream()?;
    Ok(result)
}

// Disjoint points, one independent CLK in each M, followed by an M1
// SEF. Both retain the same base-layer LCR, OPS and sequence header.
fn disjoint_points() -> Vec<u8> {
    let mut input = dependencies()[..75].to_vec();
    input[25] = 0x37; // M1 references itself, not M0.
    input.splice(8..17, [11, 0x48, 2, 0, 0, 2, 0, 0x44, 2, 0, 0x84, 0x40]);
    key(&mut input, 1, 5);
    input.extend([1, 8, 4, 0xb0, 0x20, 0xe8, 0x0c]);
    input
}

#[test]
fn local_point_above_base_keeps_shared_headers_and_the_original_sef_producer() {
    let input = disjoint_points();
    let all = units(&input);
    assert_eq!(rendered(&all, OutputMode::Display).0, [0, 1, 1]);
    for (index, shown, digest) in [
        (
            0,
            &[0][..],
            "8f0991c1367e1ab3ad03723e0a33e05951cf8e41a017b37d80d0db591ad3e840",
        ),
        (
            1,
            &[0, 0][..],
            "c897f679ffc32c49ae05fca7fb6fb1c9fadf6ee8e90d48f4067edf9a555bd562",
        ),
    ] {
        let selected = extracted(
            &input,
            Av2LocalOperatingPoint::try_new(0, 0, index).unwrap(),
        );
        assert_eq!(selected[0].frames()[0].header().mlayer_id(), index);
        assert_eq!(selected[0].frames()[0].config().sequence_offset(), 20);
        assert_eq!(selected[0].obus().len(), 5);
        for (retained, original) in selected[0].obus()[..4].iter().zip(all[0].obus()) {
            assert_eq!(retained.offset, original.offset);
            assert_eq!(retained.obu, original.obu);
        }
        let (ids, pixels) = rendered(&selected, OutputMode::Display);
        assert_eq!(ids, shown);
        assert_eq!(format!("{:x}", Sha256::digest(pixels)), digest);
    }
}

fn temporal_points(cold: bool) -> Vec<u8> {
    let data = include_bytes!("../data/avm-leading-t3.obu");
    let start = if cold { 77 } else { 0 };
    // Point 0 selects T0. Point 1 includes T3 and the leading pictures.
    let points = [
        0x0e, 0x48, 0x0b, 0, 0, 2, 0, 0x44, 2, 0, 0x7c, 2, 0, 0x44, 0x40,
    ];
    [&data[start..start + 2], &points, &data[start + 2..]].concat()
}

#[test]
fn local_point_replays_tip_and_empty_temporal_units_in_display_order() {
    let choice = Av2LocalOperatingPoint::try_new(0, 0, 0).unwrap();
    let base = extracted(TIP, choice);
    assert_eq!(base.len(), 3);
    let (ids, pixels) = rendered(&base, OutputMode::Display);
    assert_eq!(ids, [0, 1, 2]);
    assert_eq!(
        format!("{:x}", Sha256::digest(pixels)),
        "b0840e080d857f89a74c6edbc51b5d8052d38283db9a71bf68640ebe29e6d212"
    );
    // M1 refreshes omitted by the sole declared point leave additional
    // unused reference candidates. The two TIP producers stay unchanged.
    let (ids, pixels) = rendered(&extracted(TIE, choice), OutputMode::Display);
    assert_eq!(ids.len(), 10);
    assert_eq!(
        format!("{:x}", Sha256::digest(pixels)),
        "8168b59964be41e363bb59a4de07f4adc2cde35eeaf5218bce29b4b0e40f4151"
    );
    for (cold, index, count, digest) in [
        (
            false,
            0,
            2,
            "b11d50f8c95ddee4466cf06f012480fb1f2702b9673c584a79f5fc9a4552a0a5",
        ),
        (
            true,
            0,
            1,
            "351db9d0cef2717451bba0d17f075b803d2659a36bafbf8c427a8e172b4c6de6",
        ),
        (
            false,
            1,
            12,
            "25fc3177d9387f6317926611e3097c17d4d81846ecc5599df58733e542babfcb",
        ),
        (
            true,
            1,
            4,
            "fd01774b798dbc4cdd19b4d11521e3a70a292621caa965021701440c5f4214aa",
        ),
    ] {
        let choice = Av2LocalOperatingPoint::try_new(0, 1, index).unwrap();
        let selected = extracted(&temporal_points(cold), choice);
        let (shown, pixels) = rendered(&selected, OutputMode::Display);
        assert_eq!(shown.len(), count, "cold={cold} index={index}");
        assert_eq!(format!("{:x}", Sha256::digest(pixels)), digest);
    }
}

#[test]
#[ignore = "requires AVM 1.0.0 avmdec on PATH"]
fn local_point_matches_avm_selection_on_the_unfiltered_original() {
    let base = Av2LocalOperatingPoint::try_new(0, 0, 0).unwrap();
    let compare = |data: &[u8], choice| {
        let selected = extracted(data, choice);
        let (_, actual) = rendered(&selected, OutputMode::Display);
        let reference =
            grain::avm_output_for_point(&units(data), OutputMode::Display, Some(choice));
        assert_eq!(actual.len(), reference.len());
        assert!(actual == reference, "{choice:?}");
    };
    for data in [
        TIP,
        SCALED,
        SCALED_EDGE,
        SCALED_WIDE,
        SCALED_WARP,
        MONO_LAYERS,
        ORDERING,
        TIE,
        &reordered_tip(),
        &coincident_tip(),
    ] {
        compare(data, base);
    }
    for index in [0, 1] {
        compare(
            &disjoint_points(),
            Av2LocalOperatingPoint::try_new(0, 0, index).unwrap(),
        );
        for cold in [false, true] {
            compare(
                &temporal_points(cold),
                Av2LocalOperatingPoint::try_new(0, 1, index).unwrap(),
            );
        }
    }
}

#[test]
fn local_point_rejects_a_replaced_producer_and_conflicting_point_maps() {
    let base = Av2LocalOperatingPoint::try_new(0, 0, 0).unwrap();
    let mut duplicate = TIP[..74].to_vec();
    // Two independent keys with identical bytes and hint, both in slot
    // zero. The M0 SEF would silently switch from the second to the first.
    key(&mut duplicate, 1, 0);
    duplicate.extend([1, 8, 3, 0x30, 0xc0, 0x0c]);
    let unit = units(&duplicate);
    let (shown, _) = rendered(&unit, OutputMode::Display);
    assert_eq!(shown, [0, 1, 1]);
    // The ordinary TIE fixture has no point selecting both layers. Add
    // one: the TIP at original byte 313 now has conflicting §6.4.1 lists.
    let both = &[12, 0x48, 2, 0, 0, 2, 0, 0x44, 3, 0, 0xc4, 0x40, 0x40];
    let conflict = [&TIE[..8], both, &TIE[17..]].concat();
    for (data, expected_offset) in [(&duplicate, 109), (&conflict, 317)] {
        let mut point = Av2OperatingPointAssembler::new(base);
        let err = extract(data, &mut point).unwrap_err();
        assert!(
            matches!(
                err,
                Av2CodecError::Assembly {
                    problem: Av2AssemblyError::OperatingPointDependency,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(err.assembly_offset(), Some(expected_offset));
        assert_eq!(point.parameter_offsets().count(), 0);
    }
}
