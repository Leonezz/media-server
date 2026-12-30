//! AVM 1.0.0, 16×16, --film-grain-test=13. Keep the original sequence,
//! grain and tile bytes. Supply the hashes as suffix metadata so the
//! producer and either show-existing instruction can be tested separately.
//! avmdec --rawvideo --verify=fatal, with and without --skip-film-grain,
//! supplied the independent native-depth outputs in Y, U, V order.

use super::{open, ready};
use analyzer_decode::playback;
use analyzer_playback::{DecodeState, DecodedVideoFrame, PlaneLayout, VideoSelection};
use sha2::{Digest, Sha256};
use yams_diagnostics::DiagnosticReport;

const RAW: usize = 0;
const KEY: usize = 1;
const REPEAT: usize = 2;
const WITH_GRAIN: &[u8] = &[1, 8, 6, 0x30, 0xc0, 0x0c, 9, 0x1a, 0x40];
const WITHOUT_GRAIN: &[u8] = &[1, 8, 3, 0x30, 0xc0, 0x12];

struct Sample {
    layout: PlaneLayout,
    depth: u8,
    key: &'static [u8],
    md5: [u128; 3],
    planes: [u128; 3],
    sha256: [&'static str; 3],
}

const SAMPLES: &[Sample] = &[
    Sample {
        layout: PlaneLayout::Yuv422,
        depth: 8,
        key: &[
            0x01, 0x08, 0x17, 0x04, 0x8c, 0x02, 0x20, 0x00, 0xcf, 0xfc, 0x1e, 0x60, 0x00, 0x00,
            0x0e, 0x6e, 0xe6, 0xa0, 0x9a, 0x7c, 0xbb, 0xf4, 0x26, 0xe6, 0x56, 0xd0, 0x2c, 0x5c,
            0x01, 0x23, 0xba, 0x01, 0x80, 0xa5, 0xc2, 0x76, 0x0a, 0x54, 0x27, 0x40, 0xa4, 0xc2,
            0x91, 0x89, 0xc2, 0x28, 0xf0, 0xa3, 0x62, 0x6b, 0x8a, 0x26, 0x26, 0x68, 0xa0, 0x00,
            0x15, 0xc5, 0x31, 0x36, 0x2c, 0xc0, 0xb4, 0x46, 0x73, 0xde, 0x3b, 0xb4, 0x78, 0xc5,
            0x80, 0x13, 0x10, 0xf0, 0x00, 0x9e, 0x00, 0x20, 0x01, 0x5c, 0x00, 0x78, 0xea, 0xcd,
            0x3c, 0xb0, 0x16, 0x3c, 0xb3, 0xe0, 0xe4,
        ],
        md5: [
            0x60982b17f53fa01fb65c184aa18d1c29,
            0xcd5402e8471d0e787e9d845287dca6e1,
            0x6dec2753183c852224a11ec218e7c63a,
        ],
        planes: [
            0x421c52d419ee981e9cd873dc4b29dd5d,
            0x8aa3c99436bb00b28ead91fa77c20b36,
            0x0bf9fc42348207970ea20e0755a3f9ee,
        ],
        sha256: [
            "ec538a3029c84fc6fea60cc5824ea3588531244359e3696aace6f2137b8fec4a",
            "9246095e23d907dbf82178c995c17e9a5356f95e01189631193a9cb208a4f7be",
            "ba0f7666e3118ad8d026eb48bc2c3a0abc998bd53a5fe93939998a236a133d3a",
        ],
    },
    Sample {
        layout: PlaneLayout::Yuv444,
        depth: 10,
        key: &[
            0x01, 0x08, 0x16, 0x04, 0x90, 0x07, 0x00, 0x0c, 0xff, 0xc1, 0xe6, 0x00, 0x00, 0x00,
            0xe6, 0xee, 0x6a, 0x09, 0xa7, 0xcb, 0xbf, 0x42, 0x6e, 0x65, 0x6d, 0x2b, 0x5c, 0x01,
            0x6e, 0xe8, 0x06, 0x02, 0x97, 0x09, 0xd8, 0x29, 0x50, 0x9d, 0x02, 0x93, 0x0a, 0x46,
            0x27, 0x08, 0xa3, 0xc2, 0x8d, 0x89, 0xae, 0x28, 0x98, 0x99, 0xa2, 0x80, 0x00, 0x57,
            0x14, 0xc4, 0xd8, 0xb3, 0x02, 0xd1, 0x19, 0xcf, 0x78, 0xee, 0xd1, 0xe3, 0x16, 0x16,
            0x10, 0xf0, 0x00, 0x7f, 0x1e, 0x00, 0x40, 0x02, 0xb8, 0x8b, 0x1b, 0x28, 0x0d, 0xed,
            0xe1, 0x22, 0xea, 0x03, 0x32, 0x11, 0x07, 0xb6,
        ],
        md5: [
            0xaa14e03fb3fe600822f8990c8e7141af,
            0xf43432f21167751a73d71ae00b45f82a,
            0x82840649c6a8c14447123f0320355b37,
        ],
        planes: [
            0x8223f5069785b04ef7b0fdfae7c5fc00,
            0xe752b1c3cab87274cfe0e044400fd1b7,
            0x3e1d6c0813d3da6fa371436589618c1c,
        ],
        sha256: [
            "98cedf5e666dec90dd2784e721af153f8a7f7ada45dbeddad2e12bee25175913",
            "4c9856e9e61f540f3876ec41ea0a2608f6e5aedab9bcc05ea23fee029496cb83",
            "d4256b45d24d571f3df915f2d3925b710c0653d5b3de4f37bd60f722c609a629",
        ],
    },
];

fn declare(data: &mut Vec<u8>, flags: u8, hashes: &[u128]) {
    let length = u8::try_from(5 + 16 * hashes.len()).unwrap();
    data.extend([length, 0x20, 0xa2, 5, flags]);
    for hash in hashes {
        data.extend(hash.to_be_bytes());
    }
    data.push(0x80);
}

impl Sample {
    fn producer(&self) -> Vec<u8> {
        let mut data = self.key.to_vec();
        declare(&mut data, 0, &[self.md5[RAW]]);
        declare(&mut data, 4, &[self.md5[KEY]]);
        data
    }

    fn digest(&self, frame: &DecodedVideoFrame) -> String {
        assert_eq!((frame.width(), frame.height()), (16, 16));
        assert_eq!(frame.layout(), self.layout);
        assert_eq!(frame.source_bit_depth(), self.depth);
        let mut digest = Sha256::new();
        if self.depth == 8 {
            for plane in frame.planes.as_u8().unwrap() {
                digest.update(plane);
            }
        } else {
            for plane in frame.planes.as_u16().unwrap() {
                for sample in plane {
                    digest.update(sample.to_le_bytes());
                }
            }
        }
        format!("{:x}", digest.finalize())
    }
}

#[test]
fn picture_and_both_redisplays_match_avm_on_cold_and_reused_cursors() {
    for sample in SAMPLES {
        let mut data = sample.producer();
        data.extend(WITH_GRAIN);
        declare(&mut data, 0, &[sample.md5[RAW]]);
        declare(&mut data, 8, &sample.planes);
        declare(&mut data, 4, &[sample.md5[REPEAT]]);
        data.extend(WITHOUT_GRAIN);
        declare(&mut data, 0, &[sample.md5[RAW]]);
        declare(&mut data, 4, &[sample.md5[RAW]]);
        let s = open("redisplay.obu", data);
        let graph = s.presentation();
        assert_eq!(graph.displays().len(), 3);
        assert_eq!(graph.pictures().len(), 1);
        let picture = graph.pictures()[0].id;
        let producer = graph.action(graph.pictures()[0].producer).unwrap().record;
        let mut cursor = playback().video();
        for (index, expected) in [(1, REPEAT), (2, RAW), (0, KEY), (1, REPEAT)] {
            let event = &graph.displays()[index];
            let id = graph.action(event.trigger).unwrap().record;
            assert_eq!(event.target, Ok(picture));
            assert_eq!(graph.is_explicit_redisplay(event.id), index != 0);
            let display = VideoSelection::Display(event.id);
            let mut cold = playback().video();
            for video in [&mut cold, &mut cursor] {
                assert!(video.supports_thumbnail(&s, id));
                let frame = ready(video.decode_selection(&s, id, display, || false));
                assert_eq!(sample.digest(&frame), sample.sha256[expected]);
                assert!(frame.picture_hash.as_ref().unwrap().is_verified());
                let thumbnail = ready(video.decode_thumbnail(&s, id, || false));
                assert_eq!(thumbnail.planes, frame.planes);
                assert_eq!(thumbnail.picture_hash, None);
                let raw = ready(video.decode_selection(
                    &s,
                    producer,
                    VideoSelection::Picture(picture),
                    || false,
                ));
                assert_eq!(sample.digest(&raw), sample.sha256[RAW]);
                assert!(raw.picture_hash.as_ref().unwrap().is_verified());
            }
        }
    }
}

#[test]
fn reserved_raw_and_display_hashes_leave_pixels_available_but_unverified() {
    use analyzer_playback::PictureHashCheck;

    for sample in SAMPLES {
        let raw = sample.md5[RAW];
        let mut data = sample.key.to_vec();
        declare(&mut data, 0x10, &[raw]);
        declare(&mut data, 4, &[sample.md5[KEY]]);
        data.extend(WITH_GRAIN);
        declare(&mut data, 0, &[raw]);
        declare(&mut data, 0xf4, &[sample.md5[REPEAT]]);
        data.extend(WITHOUT_GRAIN);
        declare(&mut data, 0x20, &[raw]);
        let s = open("reserved-hashes.obu", data.clone());
        let graph = s.presentation();
        let mut video = playback().video();
        for (index, expected, hash_type) in [(2, RAW, 2), (0, KEY, 1), (1, REPEAT, 15)] {
            let event = &graph.displays()[index];
            let id = graph.action(event.trigger).unwrap().record;
            let display = VideoSelection::Display(event.id);
            let frame = ready(video.decode_selection(&s, id, display, || false));
            assert_eq!(sample.digest(&frame), sample.sha256[expected]);
            assert_eq!(
                frame.picture_hash,
                Some(PictureHashCheck::Unsupported { hash_type })
            );
            let thumbnail = ready(video.decode_thumbnail(&s, id, || false));
            assert_eq!(thumbnail.planes, frame.planes);
            assert_eq!(thumbnail.picture_hash, None);
        }
        let picture = &graph.pictures()[0];
        let id = graph.action(picture.producer).unwrap().record;
        let frame =
            ready(video.decode_selection(&s, id, VideoSelection::Picture(picture.id), || false));
        assert_eq!(sample.digest(&frame), sample.sha256[RAW]);
        assert_eq!(
            frame.picture_hash,
            Some(PictureHashCheck::Unsupported { hash_type: 1 })
        );

        // A known display mismatch outranks the unknown raw declaration,
        // even when this SEF does not apply grain (§6.16.13).
        declare(&mut data, 4, &[raw ^ 1]);
        let bad = open("wrong-display.obu", data);
        let graph = bad.presentation();
        let event = &graph.displays()[2];
        let id = graph.action(event.trigger).unwrap().record;
        let frame = ready(playback().video().decode_selection(
            &bad,
            id,
            VideoSelection::Display(event.id),
            || false,
        ));
        assert!(matches!(
            frame.picture_hash,
            Some(PictureHashCheck::Frame { matches: false, .. })
        ));
    }
}

#[test]
fn reserved_algorithm_alone_does_not_choose_the_grain_stage() {
    use analyzer_playback::PictureHashCheck;

    for sample in SAMPLES {
        for flags in [0x10, 0x14] {
            let mut data = sample.key.to_vec();
            // No known hash. The request alone determines which pixels to return.
            declare(&mut data, flags, &[0]);
            let s = open("reserved-producer.obu", data);
            let graph = s.presentation();
            let picture = &graph.pictures()[0];
            let id = graph.action(picture.producer).unwrap().record;
            let mut video = playback().video();
            for (selection, stage) in [
                (VideoSelection::Picture(picture.id), RAW),
                (VideoSelection::Display(graph.displays()[0].id), KEY),
                (VideoSelection::Picture(picture.id), RAW),
            ] {
                let image = ready(video.decode_selection(&s, id, selection, || false));
                assert_eq!(sample.digest(&image), sample.sha256[stage]);
                assert_eq!(
                    image.picture_hash,
                    Some(PictureHashCheck::Unsupported { hash_type: 1 })
                );
            }
        }
    }
}

#[test]
fn invalid_raw_redisplay_never_returns_pixels_or_poisons_the_producer() {
    for sample in SAMPLES {
        let raw = sample.md5[RAW];
        let [y, u, v] = sample.planes;
        for (sef, expected) in [(WITH_GRAIN, REPEAT), (WITHOUT_GRAIN, RAW)] {
            for (whole_first, flags, evidence, supported) in [
                (false, 0, vec![raw ^ 1], true),
                (true, 0, vec![raw ^ 1], false), // conflicting whole hashes
                (true, 8, vec![y, u, v ^ 1], true), // only V is wrong
                (false, 0x0a, vec![y], false),   // luma alone
            ] {
                let mut data = if whole_first {
                    sample.producer()
                } else {
                    sample.key.to_vec()
                };
                data.extend(sef);
                if whole_first {
                    declare(&mut data, 0, &[raw]);
                }
                // An unknown digest cannot mask the SEF's invalid raw MD5,
                // regardless of declaration order.
                if sef == WITH_GRAIN {
                    declare(&mut data, 0xf0, &[raw]);
                }
                declare(&mut data, flags, &evidence);
                if sef == WITHOUT_GRAIN {
                    declare(&mut data, 0xf0, &[raw]);
                }
                // The display hash is correct even in the failing cases.
                declare(&mut data, 4, &[sample.md5[expected]]);
                let s = open("bad-redisplay.obu", data);
                let graph = s.presentation();
                let event = &graph.displays()[1];
                let id = graph.action(event.trigger).unwrap().record;
                let producer = graph.action(graph.pictures()[0].producer).unwrap().record;
                let picture = VideoSelection::Picture(graph.pictures()[0].id);
                let display = VideoSelection::Display(event.id);
                let reject = |state| {
                    let DecodeState::Undecodable { missing_prereq, .. } = state else {
                        panic!("Unverified AV2 show-existing action returned pixels");
                    };
                    assert_eq!(missing_prereq.frame_id(), id);
                    if supported {
                        assert_eq!(
                            DiagnosticReport::capture(&missing_prereq).code(),
                            "picture_hash.mismatch"
                        );
                        assert!(missing_prereq.summary().contains("raw picture MD5"));
                    }
                };
                let mut video = playback().video();
                assert_eq!(video.supports_thumbnail(&s, id), supported);
                reject(video.decode_selection(&s, id, display, || false));
                reject(playback().video().decode_thumbnail(&s, id, || false));
                let (scan, blocked) = video.decode_for_scan(&s, id, || false);
                reject(scan);
                assert_eq!(blocked, None);
                let frame = ready(video.decode_selection(&s, producer, picture, || false));
                assert_eq!(sample.digest(&frame), sample.sha256[RAW]);
                reject(video.decode_thumbnail(&s, id, || false));
                reject(video.decode_selection(&s, id, display, || false));
                let key = ready(video.decode_cancellable(&s, producer, || false));
                assert_eq!(sample.digest(&key), sample.sha256[KEY]);
            }
        }
    }
}

#[test]
fn cold_and_warm_seeks_verify_the_inter_slot_before_optional_display_checks() {
    // The inter picture is deferred in slot 1. The SEF releases both the
    // pending output and its own occurrence with a different grain seed.
    let sample = &SAMPLES[1];
    const INTER: &[u8] = &[
        1, 8, 14, 0x1c, 0xf4, 4, 0x99, 5, 0xd0, 0x78, 1, 0x90, 1, 0x9c, 0x16, 0x26, 0x34,
    ];
    const RAW_INTER: u128 = 0x88e2a2101fb5c3130311b15394190a3a;
    const DISPLAY_INTER: u128 = 0xb31aa072110ff5ac8b041a8eb9b24bf4;
    const REDISPLAY: u128 = 0x5fe87bd120da96193afe87e0c191a1a8;
    const ORIGINAL: &str = "42ab9de9f5034669a7fca4c1098c3fe7c5cb708d21a422a25a96748d819ef5bf";
    const IMPLICIT: &str = "3978161d3cbf6138e3f356cfd7459fbc2fa999c884ec382283a1526016cc1443";
    const EXPLICIT: &str = "7bdb062dd69e47f13a79d28ae0eb12dab03e9ee86fa76bb6713cfd246baae53f";
    for (raw, display) in [
        (None, None),
        (None, Some(REDISPLAY)),
        (None, Some(sample.md5[KEY])),
        (Some(RAW_INTER), Some(REDISPLAY)),
        (Some(sample.md5[RAW]), Some(REDISPLAY)),
    ] {
        let mut data = sample.producer();
        data.extend(INTER);
        // Only the SEF can declare the raw hash of slot 1.
        declare(&mut data, 4, &[DISPLAY_INTER]);
        data.extend([1, 8, 6, 0x30, 0xc8, 0x14, 9, 0x1a, 0x40]);
        if let Some(digest) = raw {
            declare(&mut data, 0, &[digest]);
        }
        if let Some(digest) = display {
            declare(&mut data, 4, &[digest]);
        }
        let s = open("inter-redisplay.obu", data);
        let graph = s.presentation();
        let key = graph.action(graph.pictures()[0].producer).unwrap().record;
        let inter = &graph.pictures()[1];
        let producer = graph.action(inter.producer).unwrap().record;
        let implicit = &graph.displays()[1];
        let event = &graph.displays()[2];
        assert_eq!(implicit.trigger, event.trigger);
        assert_eq!(event.target, Ok(inter.id));
        assert_eq!(implicit.target, event.target);
        assert!(!graph.is_explicit_redisplay(implicit.id));
        assert!(graph.is_explicit_redisplay(event.id));
        let id = graph.action(event.trigger).unwrap().record;
        let mut cursor = playback().video();
        for (record, selection, expected) in [
            (producer, VideoSelection::Picture(inter.id), ORIGINAL),
            (id, VideoSelection::Display(implicit.id), IMPLICIT),
        ] {
            let frame = ready(cursor.decode_selection(&s, record, selection, || false));
            assert_eq!(sample.digest(&frame), expected);
            assert!(frame.picture_hash.unwrap().is_verified());
        }
        for warm in [false, true] {
            for thumbnail in [false, true] {
                let mut video = playback().video();
                if warm {
                    ready(video.decode_cancellable(&s, key, || false));
                }
                let state = if thumbnail {
                    video.decode_thumbnail(&s, id, || false)
                } else {
                    video.decode_selection(&s, id, VideoSelection::Display(event.id), || false)
                };
                if raw == Some(sample.md5[RAW]) {
                    assert!(state.frame().is_none());
                    continue;
                }
                let frame = ready(state);
                assert_eq!(sample.digest(&frame), EXPLICIT);
                let verified = frame.picture_hash.map(|hash| hash.is_verified());
                assert_eq!(
                    verified,
                    display.filter(|_| !thumbnail).map(|d| d == REDISPLAY)
                );
            }
        }
    }
}

#[test]
fn a_redisplay_can_supply_the_first_raw_declaration() {
    for sample in SAMPLES {
        for display in [false, true] {
            let mut data = sample.key.to_vec();
            if display {
                declare(&mut data, 4, &[sample.md5[KEY]]);
            }
            data.extend(WITH_GRAIN);
            declare(&mut data, 0, &[sample.md5[RAW]]);
            let s = open("producer.obu", data);
            let graph = s.presentation();
            assert_eq!(graph.displays().len(), 2);
            let producer = graph.action(graph.pictures()[0].producer).unwrap().record;
            let picture = VideoSelection::Picture(graph.pictures()[0].id);
            let mut video = playback().video();
            let frame = ready(video.decode_selection(&s, producer, picture, || false));
            assert_eq!(sample.digest(&frame), sample.sha256[RAW]);
            assert_eq!(
                frame.picture_hash.map(|h| h.is_verified()),
                display.then_some(true)
            );
            for (event, expected) in graph.displays().iter().zip([KEY, REPEAT]) {
                let id = graph.action(event.trigger).unwrap().record;
                let selection = VideoSelection::Display(event.id);
                let shown = ready(video.decode_selection(&s, id, selection, || false));
                assert_eq!(sample.digest(&shown), sample.sha256[expected]);
                assert_eq!(
                    shown.picture_hash.map(|h| h.is_verified()),
                    (display || expected == REPEAT).then_some(true)
                );
                let thumbnail = ready(video.decode_thumbnail(&s, id, || false));
                assert_eq!(thumbnail.planes, shown.planes);
                assert_eq!(thumbnail.picture_hash, None);
            }
        }
    }
}

#[test]
fn an_incorrect_producer_raw_hash_blocks_every_selection() {
    for sample in SAMPLES {
        let mut data = sample.key.to_vec();
        declare(&mut data, 0, &[sample.md5[RAW] ^ 1]);
        declare(&mut data, 4, &[sample.md5[KEY]]);
        data.extend(WITH_GRAIN);
        declare(&mut data, 0, &[sample.md5[RAW]]);
        declare(&mut data, 4, &[sample.md5[REPEAT]]);
        let s = open("bad-producer.obu", data);
        let graph = s.presentation();
        let producer = graph.action(graph.pictures()[0].producer).unwrap().record;
        let picture = VideoSelection::Picture(graph.pictures()[0].id);
        let mut video = playback().video();
        let DecodeState::Undecodable { missing_prereq, .. } =
            video.decode_selection(&s, producer, picture, || false)
        else {
            panic!("AV2 producer with an incorrect raw hash returned pixels");
        };
        assert_eq!(missing_prereq.frame_id(), producer);
        assert_eq!(
            DiagnosticReport::capture(&missing_prereq).code(),
            "picture_hash.mismatch"
        );
        for event in graph.displays() {
            let id = graph.action(event.trigger).unwrap().record;
            let display = VideoSelection::Display(event.id);
            assert!(
                video
                    .decode_selection(&s, id, display, || false)
                    .frame()
                    .is_none()
            );
            assert!(video.decode_thumbnail(&s, id, || false).frame().is_none());
        }
    }
}
