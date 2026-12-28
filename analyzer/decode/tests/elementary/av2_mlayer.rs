//! Per-picture SHA-256 values from AVM 1.0.0, all embedded layers in
//! native 8-bit Y, U, V order. The first fixture has two T and two M
//! layers. Each TU has two distinct producers with matching order hints.

use super::{open, ready};
use analyzer_decode::playback;
use analyzer_playback::{DecodeState, DecodedVideoFrame, PlaneLayout, VideoSelection};
use sha2::{Digest, Sha256};
use yams_diagnostics::DiagnosticReport;

const SCALED: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
const MONO: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-mono-edge.obu");
const TIP: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
const SCALED_HASHES: [&str; 6] = [
    "dad36f504b9eedd681ff21cdf1e029dd53aeb16ac783aaac3774a46abd7e94f4",
    "0403e587fb33df20fd8320c8acc3f707634a6f4a2a59f1d2c9406620ec3ed109",
    "6372b900a2451205eb1c638ad714987f74ea16208891eea7afcaa7ebe00287db",
    "f8e7b8284dd335a06cac66cec5c40dd39422b2e434b6a060d1535cf00af3f544",
    "36292e354e234ac86fd5e7e5fe77211b616bac8d2ba549bf6b1a87395c27f6a2",
    "8e648ba8d380e866af6055de63c8562f081ca69c2ec9068daf9b6b3018026858",
];

fn verify(frame: &DecodedVideoFrame, side: u32, expected: &str) {
    assert_eq!((frame.width(), frame.height()), (side, side));
    assert_eq!(frame.layout(), PlaneLayout::Yuv420);
    verify_samples(frame, expected);
}

fn verify_samples(frame: &DecodedVideoFrame, expected: &str) {
    assert_eq!(frame.source_bit_depth(), 8);
    let mut hash = Sha256::new();
    for plane in frame.planes.as_u8().unwrap() {
        hash.update(plane);
    }
    assert_eq!(format!("{:x}", hash.finalize()), expected);
}

#[test]
fn mixed_seeks_keep_the_picture_layer_and_choose_the_last_display_for_thumbnails() {
    let session = open("spatial.obu", SCALED);
    let graph = session.presentation();
    assert_eq!(graph.pictures().len(), 6);
    assert_eq!(graph.displays().len(), 6);
    let first = graph.action(graph.pictures()[0].producer).unwrap().record;
    let mut cursor = playback().video();
    for index in [4, 5, 2, 0, 1, 3, 5, 0] {
        let event = &graph.displays()[index];
        let target = &graph.pictures()[index];
        let layer = target.layer.unwrap();
        assert_eq!(usize::from(layer.spatial), index % 2);
        assert_eq!(layer.temporal, u8::from(index / 2 == 1));
        assert_eq!(layer.extended, Some(0));
        assert_eq!(event.target, Ok(target.id));
        let record = graph.action(event.trigger).unwrap().record;
        assert_eq!(graph.action(target.producer).unwrap().record, record);
        assert_eq!(session.nearest_restart_before(record), Some(first));
        let side = if index % 2 == 0 { 32 } else { 64 };
        let mut cold = playback().video();
        for video in [&mut cold, &mut cursor] {
            for choice in [
                VideoSelection::Display(event.id),
                VideoSelection::Picture(target.id),
            ] {
                let frame = ready(video.decode_selection(&session, record, choice, || false));
                verify(&frame, side, SCALED_HASHES[index]);
                assert!(frame.picture_hash.as_ref().unwrap().is_verified());
            }
            if graph.displays_for_record(record).last().unwrap().id == event.id {
                assert!(video.supports_thumbnail(&session, record));
                let frame = ready(video.decode_thumbnail(&session, record, || false));
                verify(&frame, side, SCALED_HASHES[index]);
            }
        }
    }
}

#[test]
fn derived_and_explicit_cross_layer_redisplays_keep_the_hidden_producer() {
    // M0 replaces the first M1 in slot 1. Two M1 redisplays address
    // that hidden producer and a later inter picture uses the same slot.
    let mut data = TIP[..86].to_vec();
    data.extend([
        1, 8, 11, 0x1c, 0xf0, 8, 0x99, 0x0d, 0x21, 0xf0, 3, 0, 0x8a, 0x34, 3, 0x30, 0xc0, 0x0c, 1,
        8, 3, 0xb0, 0x20, 0xce, 1, 8, 4, 0xb0, 0x20, 0xc8, 0x1c, 1, 8, 12, 0x9c, 0x20, 0xf8, 0x21,
        0x51, 0x0d, 0x21, 0xf0, 0x2f, 0x0c, 0x91, 0xb0,
    ]);
    let session = open("cross.obu", data);
    let graph = session.presentation();
    assert_eq!(graph.pictures().len(), 4);
    assert_eq!(graph.displays().len(), 6);
    let hidden = &graph.pictures()[2];
    assert_eq!(hidden.layer.unwrap().spatial, 0);
    let mut cursor = playback().video();
    for index in [4, 3, 5, 2, 3] {
        let event = &graph.displays()[index];
        let record = graph.action(event.trigger).unwrap().record;
        let (producer, expected) = match index {
            2 => (
                0,
                "8f0991c1367e1ab3ad03723e0a33e05951cf8e41a017b37d80d0db591ad3e840",
            ),
            3 | 4 => (
                2,
                "bbc5295c4d98c439336ca7be0e345a5a0d509f4578fbb5488aa8eab8c4d3c32d",
            ),
            5 => (
                3,
                "df8e5ed15f40276e42b5e6002864c0e9da5ca4fc5517b05abc3395b2bec99913",
            ),
            _ => unreachable!(),
        };
        let target = &graph.pictures()[producer];
        assert_eq!(event.target, Ok(target.id));
        assert_eq!(graph.is_explicit_redisplay(event.id), index != 5);
        let source = graph.action(target.producer).unwrap().record;
        let mut cold = playback().video();
        for video in [&mut cold, &mut cursor] {
            let display = ready(video.decode_selection(
                &session,
                record,
                VideoSelection::Display(event.id),
                || false,
            ));
            verify(&display, 64, expected);
            let raw = video.decode_selection(
                &session,
                source,
                VideoSelection::Picture(target.id),
                || false,
            );
            if target.id == hidden.id {
                // An explicit display can show this producer. The hidden
                // reconstruction itself is not a standalone preview.
                let DecodeState::Undecodable { missing_prereq, .. } = raw else {
                    panic!("hidden producer supplied a standalone preview");
                };
                assert_eq!(
                    DiagnosticReport::capture(&missing_prereq).code(),
                    "video.selection.hidden"
                );
            } else {
                verify(&ready(raw), 64, expected);
            }
            verify(
                &ready(video.decode_thumbnail(&session, record, || false)),
                64,
                expected,
            );
        }
    }
}

#[test]
fn embedded_bridge_replay_checks_the_selected_producer_and_redisplay_hash() {
    let input = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-bridge.obu");
    // The first raw MD5 for the 48x49 picture may follow its SEF.
    let suffix = [
        0x16, 0xa0, 0x20, 0xa2, 5, 0, 0x35, 0x3b, 0x90, 0x4f, 0xa8, 0xec, 0x18, 0xdf, 0x60, 0x3a,
        0xb3, 0x86, 0x31, 0x26, 0x6e, 0x65, 0x80,
    ];
    for declared in [None, Some(true), Some(false)] {
        let mut data = input.to_vec();
        if let Some(valid) = declared {
            let mut hash = suffix;
            if !valid {
                hash[6] ^= 1;
            }
            data.extend(hash);
        }
        let session = open("bridges.obu", data);
        let graph = session.presentation();
        assert_eq!((graph.pictures().len(), graph.displays().len()), (4, 4));
        let mut cursor = playback().video();
        for index in [3, 2, 3, 2] {
            let (producer, size, sha) = if index == 2 {
                (
                    3,
                    (25, 26),
                    "b32c95ba74758cd37de99cc5711ca27d24ed996eaa77fc4e78963fa5aacc4fdb",
                )
            } else {
                (
                    2,
                    (48, 49),
                    "3e776466e4c9fde3503ad2d0ed4844cac5a254133e0f8c436c729845d1001730",
                )
            };
            let event = &graph.displays()[index];
            let target = &graph.pictures()[producer];
            let record = graph.action(event.trigger).unwrap().record;
            assert_eq!(target.layer.unwrap().spatial, 1);
            assert_eq!(event.target, Ok(target.id));
            let mut cold = playback().video();
            for video in [&mut cursor, &mut cold] {
                for state in [
                    video.decode_selection(
                        &session,
                        record,
                        VideoSelection::Display(event.id),
                        || false,
                    ),
                    video.decode_thumbnail(&session, record, || false),
                ] {
                    if index == 3 && declared == Some(false) {
                        let DecodeState::Undecodable { missing_prereq, .. } = state else {
                            panic!("bad SEF hash returned a bridge picture");
                        };
                        assert_eq!(missing_prereq.frame_id(), record);
                        assert_eq!(
                            DiagnosticReport::capture(&missing_prereq).code(),
                            "picture_hash.mismatch"
                        );
                    } else {
                        let frame = ready(state);
                        assert_eq!((frame.width(), frame.height()), size);
                        assert_eq!(frame.layout(), PlaneLayout::Yuv420);
                        verify_samples(&frame, sha);
                    }
                }
            }
        }
    }
}

#[test]
fn scaled_redisplay_hash_failure_stays_at_the_instruction_on_cold_and_hot_paths() {
    // The SEF can carry the first raw declaration. Drop both suffix
    // declarations while keeping the producer OBUs byte-for-byte.
    for producers in [
        SCALED[..168].to_vec(),
        [&SCALED[..63], &SCALED[85..113]].concat(),
    ] {
        check_redisplay(producers, &SCALED[113..168], |frame| {
            verify(frame, 64, SCALED_HASHES[1]);
        });
    }
    check_redisplay(
        [&MONO[..57], &MONO[79..93]].concat(),
        &MONO[93..116],
        |frame| {
            assert_eq!((frame.width(), frame.height()), (52, 68));
            assert_eq!(frame.layout(), PlaneLayout::Monochrome);
            verify_samples(
                frame,
                "4f575101cb228947d88ec017346874a107a60cf1b2c53de6ba76da8f0a27c903",
            );
        },
    );
}

fn check_redisplay(
    mut producers: Vec<u8>,
    suffix: &[u8],
    verify_target: impl Fn(&DecodedVideoFrame),
) {
    producers.extend([1, 8, 4, 0xb0, 0x20, 0xc8, 0x0c]);
    producers.extend(suffix);
    for corrupt in [false, true] {
        let mut data = producers.clone();
        if corrupt {
            let last = data.len() - 2;
            data[last] ^= 1;
        }
        let session = open("scaled-sef.obu", data);
        let graph = session.presentation();
        let event = &graph.displays()[2];
        let id = graph.action(event.trigger).unwrap().record;
        let target = &graph.pictures()[1];
        let producer = graph.action(target.producer).unwrap().record;
        assert_eq!(event.target, Ok(target.id));
        let check = |state| {
            if !corrupt {
                return verify_target(&ready(state));
            }
            let DecodeState::Undecodable { missing_prereq, .. } = state else {
                panic!("unverified scaled redisplay returned pixels");
            };
            assert_eq!(missing_prereq.frame_id(), id);
            assert_eq!(
                DiagnosticReport::capture(&missing_prereq).code(),
                "picture_hash.mismatch"
            );
        };
        let mut video = playback().video();
        check(video.decode_selection(&session, id, VideoSelection::Display(event.id), || false));
        check(playback().video().decode_thumbnail(&session, id, || false));
        let (scan, _) = video.decode_for_scan(&session, id, || false);
        check(scan);
        let raw = ready(video.decode_selection(
            &session,
            producer,
            VideoSelection::Picture(target.id),
            || false,
        ));
        verify_target(&raw);
        check(video.decode_thumbnail(&session, id, || false));
    }
}
