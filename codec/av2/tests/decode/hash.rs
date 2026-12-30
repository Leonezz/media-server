use super::*;
use codec_av2::{
    decode::hash::{FrameHashes, HashCheck},
    metadata::{Av2DecodedFrameHash, Av2MetadataPayload},
};

const PER_PLANE: u8 = 8;
const HAS_GRAIN: u8 = 4;
const MONOCHROME: u8 = 2;

// A short suffix (current layer, no persistence), metadata type 5. The
// hexadecimal literals below spell out the bytes in transmission order.
fn suffix(flags: u8, hashes: &[u128]) -> Vec<u8> {
    let mut raw = vec![0, 0x20, 0xa2, 5, flags];
    for hash in hashes {
        raw.extend_from_slice(&hash.to_be_bytes());
    }
    raw.push(0x80);
    raw[0] = u8::try_from(raw.len() - 1).unwrap();
    raw
}

fn declaration(flags: u8, hashes: &[u128]) -> Av2DecodedFrameHash {
    let raw = suffix(flags, hashes);
    let obu = Av2Obu::decode_exact(raw.as_slice()).unwrap();
    let Some(Av2MetadataPayload::DecodedFrameHash(hash)) =
        obu.metadata().unwrap().units[0].syntax()
    else {
        panic!("expected a decoded frame hash")
    };
    *hash
}

fn hashes(pic: &Picture) -> FrameHashes {
    pic.frame_hashes(&mut || false).unwrap().unwrap()
}

// AVM v1.0.0 --verify=fatal accepts these declarations as both whole-frame
// and per-plane hashes. Use --skip-film-grain for the intermediate output.
fn check_color(actual: FrameHashes, flags: u8, frame: u128, planes: [u128; 3]) {
    assert_eq!(*actual.frame_hash(), frame.to_be_bytes());
    assert_eq!(actual.plane_hashes(), planes.map(u128::to_be_bytes));
    assert_eq!(
        actual.verify(&declaration(flags, &[frame])),
        HashCheck::Frame { matches: true }
    );
    assert_eq!(
        actual.verify(&declaration(flags | PER_PLANE, &planes)),
        HashCheck::Planes {
            y: true,
            chroma: Some([true, true])
        }
    );
}

// Crop two samples on the left and top and one on the right and bottom.
// Select the same FGM in the key and SEF, with seeds 0x1234 and 0x5678.
// Keep the coded tile bytes from the original SVT-AV2 fixtures.
fn odd_crop(depth: u8) -> Vec<Av2TemporalUnit> {
    let fgm = &[
        0x0b, 0x5c, 0x20, 0xcb, 0xa0, 0x14, 0x7f, 0xd0, 1, 2, 1, 0x60,
    ];
    let (sequence, key, tile, repeat): (&[u8], &[u8], &[u8], &[u8]) = match depth {
        8 => (
            &[
                0x17, 0x04, 0x80, 0x0a, 0, 0x19, 0xbf, 0xdf, 0xb4, 0xd5, 0x44, 0x1e, 0x2e, 0xe6,
                0x93, 0x18, 0xb2, 0xb1, 0x7e, 0xf4, 0xdc, 0xd1, 0x5a, 0x50,
            ],
            &[0xda, 1, 0x10, 0xe6, 0, 0x10, 0x88, 0, 0x1a, 0x24, 0x68],
            &IVF[77..286],
            &[1, 8, 6, 0x30, 0xc0, 0x0e, 0xab, 0x3c, 0x40],
        ),
        10 => (
            &[
                0x17, 0x04, 0x80, 0x0c, 0, 0x76, 0xff, 0xff, 0x69, 0xaa, 0x98, 0x3e, 0x5d, 0xcd,
                0x26, 0x31, 0x65, 0x62, 0xfd, 0xe9, 0xb9, 0xc5, 0x6a, 0x80,
            ],
            &[
                0x85, 7, 0x10, 0xe6, 0, 0x0d, 0xe4, 0x10, 0x55, 0x60, 0x1a, 0x24, 0x68,
            ],
            &include_bytes!("../data/reordered-ten-bit.ivf")[79..969],
            &[],
        ),
        _ => unreachable!(),
    };
    let data = [&IVF[44..46], sequence, fgm, key, tile, repeat].concat();
    assemble(&data, &[(0, data.len())])
}

#[test]
fn crop_and_sef_use_the_selected_output_stage_and_seed() {
    let units = odd_crop(8);
    let [key, repeat] = units.as_slice() else {
        panic!("expected a key followed by a SEF")
    };
    let mut decoder = Decoder::default();
    let raw = decoder.decode_frame(key, 0).unwrap().unwrap();
    assert_eq!(raw.size(), (125, 93));
    let reconstructed = hashes(&raw);
    check_color(
        reconstructed,
        0,
        0x31746102dfb93f6a7bc149b4f65151f0,
        [
            0x80e5c52786d346e5373cb6aedc1b53ac,
            0x2d244b883737161b7889652a704a8d74,
            0xfa6467aae35e21b49cdffe58dd3998ba,
        ],
    );

    let displayed = Decoder::new(OutputMode::Display)
        .decode_frame(key, 0)
        .unwrap()
        .unwrap();
    let producer = hashes(&displayed);
    let key_hash = 0x33416f4aa6a11e916f2213bfdcf3e84b;
    check_color(
        producer,
        HAS_GRAIN,
        key_hash,
        [
            0xcc6ca649f5eb43bd1ab710ad16fc6bd5,
            0x40834f7b9efa2a9cd628e4a9f485db08,
            0xb7ce4d62546d50d728e440899307f42c,
        ],
    );
    assert_eq!(
        reconstructed.verify(&declaration(HAS_GRAIN, &[key_hash])),
        HashCheck::WrongOutputMode
    );
    assert_eq!(
        producer.verify(&declaration(0, &[key_hash])),
        HashCheck::WrongOutputMode
    );

    assert!(decoder.decode_frame(repeat, 0).unwrap().is_none());
    let action = &repeat.frames()[0];
    let selection = (
        action.film_grain_obu().unwrap().film_grain().unwrap(),
        action.info().fgm_id.unwrap(),
        action.info().grain_seed.unwrap(),
    );
    let redisplay = hashes(&raw.into_display(Some(selection)).unwrap());
    check_color(
        redisplay,
        HAS_GRAIN,
        0xfd22ada1e245be84059efa21c27bf9ee,
        [
            0x5a875b6022209cadf8df19ee73cf9647,
            0x7f5f8b231ae44a0d3923fe8d45ed5c2f,
            0x9d1cec1959c846a605205971205beb64,
        ],
    );
    assert_eq!(
        redisplay.verify(&declaration(HAS_GRAIN, &[key_hash])),
        HashCheck::Frame { matches: false }
    );
}

#[test]
fn ten_bit_output_hashes_are_little_endian_with_rounded_chroma_extents() {
    let units = odd_crop(10);
    let raw = decode(&units).pop().unwrap();
    assert_eq!(raw.size(), (253, 125));
    assert_eq!(raw.bit_depth(), 10);
    check_color(
        hashes(&raw),
        0,
        0xb7923bb4a1292f3acb6d92e3599f8b83,
        [
            0xe888c31d69c40056b0ecdac942671fc6,
            0x4807686890169a1b8590a54acf901442,
            0x0fc59bf480ca998659c172926cc739e3,
        ],
    );
    let display = decode_mode(&units, OutputMode::Display).pop().unwrap();
    check_color(
        hashes(&display),
        HAS_GRAIN,
        0x0c6432afab27d7f6aab794bb2cf042a0,
        [
            0x5916faa704bc969385f33d748700a47e,
            0x33e611c1b770507c30f0e43624fbafe3,
            0x2a26bb1925dc4c400621b0f70d5c561b,
        ],
    );
}

#[test]
fn ungrained_hash_suffixes_allow_closed_access_and_leave_prediction_intact() {
    let frame = 0xba9c5036d2e960e6abc1c58ac266cd83;
    let bytes = [
        &IVF[44..286],
        &suffix(0, &[frame]),
        &suffix(HAS_GRAIN, &[frame]),
        &suffix(HAS_GRAIN | MONOCHROME, &[frame]),
        &suffix(0, &[frame ^ 1]),
        &suffix(0xf0, &[frame]),
        &IVF[298..],
    ]
    .concat();
    let units = assemble(&bytes, &[(0, bytes.len())]);
    assert!(units[0].is_closed_random_access());
    let mut decoder = Decoder::new(OutputMode::Display);
    let pic = decoder.decode_frame(&units[0], 0).unwrap().unwrap();
    let actual = hashes(&pic);
    let checks = units[0].frames()[0]
        .metadata_updates()
        .iter()
        .filter_map(|source| {
            let Av2MetadataPayload::DecodedFrameHash(expected) = source.unit().syntax()? else {
                return None;
            };
            Some(actual.verify(expected))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        checks,
        [
            HashCheck::Frame { matches: true },
            HashCheck::Frame { matches: true },
            HashCheck::Frame { matches: true },
            HashCheck::Frame { matches: false },
            HashCheck::Unsupported { hash_type: 15 },
        ]
    );
    // Even a bad digest must leave the picture and subsequent prediction intact.
    let next = decoder.decode_frame(&units[1], 0).unwrap().unwrap();
    let reference = decode(&assemble(IVF, &[(44, 286), (298, 551)]));
    assert_eq!(pixel_hash(&[pic, next]), pixel_hash(&reference[..2]));
}

#[test]
fn a_mismatch_identifies_only_the_corrupted_plane() {
    let raw = decode(&assemble(IVF, &[(44, 286)])).pop().unwrap();
    let actual = hashes(&raw);
    let planes = [
        0xe4a502c1ce9f7376b2a5eebf2257eca7,
        0xbcdb90c03d9e12371308b8dbb0f962fa,
        0x4c566ede0edf54157bbbdf708ca8ae2a,
    ];
    for i in 0..3 {
        let mut corrupt = planes;
        corrupt[i] ^= 1;
        assert_eq!(
            actual.verify(&declaration(PER_PLANE, &corrupt)),
            HashCheck::Planes {
                y: i != 0,
                chroma: Some([i != 1, i != 2])
            }
        );
    }
    assert_eq!(
        actual.verify(&declaration(PER_PLANE | MONOCHROME, &[planes[0]])),
        HashCheck::WrongPlaneCount
    );
}

#[test]
fn monochrome_whole_frame_and_y_only_are_distinct_checks_of_the_same_samples() {
    // AVM v1.0.0, constant 64x64 Y=505, 10 bit, --monochrome --qp=120.
    let data = [
        1, 8, 0x12, 4, 0x80, 5, 0x10, 0x55, 0x7f, 0xfc, 0x18, 0x7d, 0xdc, 0xd4, 0x13, 0x57, 0xe3,
        0x77, 0xf1, 0x59, 0x51, 8, 0x10, 0xf0, 1, 0x54, 0x0c, 0, 4, 0x6f,
    ];
    let pic = decode(&assemble(&data, &[(0, data.len())])).pop().unwrap();
    assert_eq!(pic.chroma_format(), Av2ChromaFormat::Monochrome);
    let hash = 0xf32aa2141bca05d2cf6a5fb3c8cbff78;
    let actual = hashes(&pic);
    assert_eq!(actual.plane_hashes(), &[*actual.frame_hash()]);
    assert_eq!(
        actual.verify(&declaration(0, &[hash])),
        HashCheck::Frame { matches: true }
    );
    assert_eq!(
        actual.verify(&declaration(PER_PLANE | MONOCHROME, &[hash])),
        HashCheck::Planes {
            y: true,
            chroma: None
        }
    );
    assert_eq!(
        actual.verify(&declaration(PER_PLANE, &[hash; 3])),
        HashCheck::WrongPlaneCount
    );
}

#[test]
fn cancellation_in_luma_or_chroma_discards_partial_digests_and_allows_retry() {
    let pic = decode(&odd_crop(10)).pop().unwrap();
    for stop_at in [1, 126, 251] {
        let mut calls = 0;
        let result = pic
            .frame_hashes(&mut || {
                calls += 1;
                calls == stop_at
            })
            .unwrap();
        assert_eq!(result, None);
        assert_eq!(calls, stop_at);
    }
    assert_eq!(
        hashes(&pic).frame_hash(),
        &0xb7923bb4a1292f3acb6d92e3599f8b83_u128.to_be_bytes()
    );
}
