use super::*;
use codec_av2::{
    decode::check_unit,
    frame::{Av2FrameContext, Av2FrameInfo, Av2ReferenceState},
    obu::Av2ObuType,
};
use wire_codec::{BitHit, BitPos, SyntaxValue, WireInspectWith};

const TD: &[u8] = &[0x01, 0x08];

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

// AVM 1.0.0, three 64x64 I420 frames, Y = 42 + (2*x + y) % 160,
// U = V = 128, qp=128, cpu-used=8, lag-in-frames=0, sframe-dist=1,
// sframe-mode=1. Both switch frames refresh slot 0. The RAS variant
// retains the long-term key in slot 0 and refreshes slots 1..7 instead.
// The GM variants add a rotzoom model while retaining the same tile bytes.
fn switch_units(kind: Av2ObuType, motion: bool, restricted: bool) -> Vec<Av2TemporalUnit> {
    const TILE: &[u8] = &[
        0xf0, 0x73, 0x02, 0x8b, 0x88, 0x0a, 0xc0, 0xa4, 0xdb, 0xe8, 0xc7, 0xdc, 0x87, 0xfc, 0xc0,
        0xab, 0xfd, 0x4b, 0x79, 0x70, 0x5a, 0x0b, 0xcd, 0x77, 0xf6, 0xde, 0xce, 0x8c, 0x95, 0x32,
        0xb8, 0x6c, 0x22, 0x1b, 0x17, 0x57, 0x5a, 0x17, 0x97, 0x57, 0xd0, 0xff, 0x70, 0xd0, 0x06,
        0x53, 0x90, 0xda, 0x81, 0x07, 0x43, 0x79, 0x2d, 0x56, 0xab, 0x67, 0x82, 0x98, 0xdc, 0xdd,
        0x06, 0xde, 0xab, 0x17, 0x2f, 0x08, 0xf8, 0xa5, 0x4e, 0xed, 0x0a, 0x51, 0xd2, 0x03, 0x88,
        0x44,
    ];
    let seq = sequence(kind, motion);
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
    for prefix in [first, second] {
        raw.extend_from_slice(TD);
        if kind == Av2ObuType::RasFrame {
            raw.extend_from_slice(&seq); // HLS available at each random access point
        }
        let (header, tail): ([u8; 2], &[u8]) = match (kind, motion) {
            (Av2ObuType::Switch, false) => ([0x0c, 0x28], &[0x00, 0x81]),
            (Av2ObuType::Switch, true) => ([0x0e, 0x28], &[0x72, 0x06, 0x00, 0x81]),
            (Av2ObuType::RasFrame, false) => ([0x0b, 0x54], &[0x18, 0x81]),
            (Av2ObuType::RasFrame, true) => ([0x0e, 0x54], &[0x19, 0xc8, 0x18, 0x00, 0x81]),
            _ => unreachable!(),
        };
        raw.extend_from_slice(&header);
        let start = raw.len();
        raw.extend_from_slice(prefix);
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
// Also test the last PC predictor and repeat the switch at hint 2.
#[derive(Clone, Copy)]
enum Wiener {
    Local,
    LastPc,
}

const WIENER_HASH: &str = "17acae4cf388d1983f354cb7dce1bcd2e2bb8a4e435e745a275c56a4ab28da43";
const REPEATED_HASH: &str = "a7ab857ec9f91d0f8f4dd1bcdb3cd072fa23b7756bb7e1824b5112a266de77f9";
const PC_HASH: &str = "36272e8d0409015cf9608e2e3d4dec68cf7183c55c14448e28ec654b41b8832a";
const MISSING_PC_HASH: &str = "a06bee9bdd67b67a148980e646adf4c3d09a49d31e333027dd7f6f4e9bd5a0f4";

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
    let mut raw = [TD, seq, key].concat();
    for (i, model) in models.iter().enumerate() {
        raw.extend_from_slice(TD);
        match kind {
            Av2ObuType::Switch => {
                let order_hint = [0x1f, 0x2f][i];
                raw.extend_from_slice(&[
                    0x51, 0x28, 0xe8, order_hint, 0xf2, 0x3f, 0xfe, 0xa0, 0xfc, 0x33, 0xbf, 0xb4,
                    0x38, 0x94,
                ]);
                raw.extend_from_slice(match model {
                    Wiener::Local => &[0x06, 0xe2, 0x01, 0x82, 0x86, 0x86, 0x60, 0x2c, 0x00],
                    Wiener::LastPc => &[0x05, 0xfd, 0xc4, 0x03, 0x05, 0x0d, 0x0c, 0xc0, 0x58],
                });
            }
            Av2ObuType::RasFrame => {
                assert!(i == 0 && matches!(model, Wiener::Local));
                raw.extend_from_slice(seq);
                raw.extend_from_slice(&[
                    0x50, 0x54, 0xe2, 0x20, 0x48, 0xff, 0xfa, 0x83, 0xf0, 0xce, 0xfe, 0xd0, 0xe2,
                    0x50, 0x1b, 0x88, 0x06, 0x0a, 0x1a, 0x19, 0x80, 0xb0,
                ]);
            }
            _ => unreachable!(),
        }
        raw.extend_from_slice(TILE);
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
        for motion in [false, true] {
            let units = switch_units(kind, motion, false);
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
                switch_units(kind, true, false),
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

#[test]
fn switch_wiener_matches_keep_their_original_predictors() {
    use Wiener::{LastPc, Local};
    for (kind, models, index, hash) in [
        (Av2ObuType::Switch, &[Local][..], 0, WIENER_HASH),
        (Av2ObuType::RasFrame, &[Local][..], 0, WIENER_HASH),
        (Av2ObuType::Switch, &[Local, Local][..], 0, REPEATED_HASH),
        (Av2ObuType::Switch, &[LastPc][..], 63, PC_HASH),
    ] {
        let units = wiener_units(kind, models);
        assert_eq!(units.len(), 1 + models.len());
        let unit = units.last().unwrap();
        check_unit(unit).unwrap();
        let tools = unit.frames()[0].info().tools.as_ref().unwrap();
        let y = &tools.restoration.as_ref().unwrap().planes[0];
        assert!(y.frame_filters_on);
        assert_eq!(y.rst_ref_pic_idx, None);
        assert_eq!(y.num_filter_classes_idx, Some(0));
        assert_eq!(y.matches[0].match_index, index);
        assert_eq!(y.matches[0].group_bit, None);
        assert_eq!(pixel_hash(&decode(&units)), hash);
    }
    // Inserting a reference group would displace the last PC entry.
    let units = wiener_units(Av2ObuType::Switch, &[Local, LastPc]);
    assert!(matches!(
        check_unit(&units[2]),
        Err(DecodeError::Unsupported(
            "switch frame with a different luma Wiener predictor dictionary"
        ))
    ));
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

#[test]
fn restricted_references_are_rejected_before_reconstruction() {
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        let units = switch_units(kind, false, true);
        let mut decoder = Decoder::default();
        assert!(decoder.decode_frame(&units[0], 0).unwrap().is_some());
        assert!(matches!(
            check_unit(&units[1]),
            Err(DecodeError::Unsupported(
                "switch frames that restrict earlier reference pictures"
            ))
        ));
        assert!(matches!(
            decoder.decode_frame(&units[1], 0),
            Err(DecodeError::Unsupported(
                "switch frames that restrict earlier reference pictures"
            ))
        ));
        assert!(matches!(
            decoder.decode_frame(&units[2], 0),
            Err(DecodeError::MissingReference)
        ));
    }
}

fn compare_avm(units: &[Av2TemporalUnit], expected: &str, supported: bool) {
    let reference = grain::avm_output(units, OutputMode::Reconstruction);
    let seq = &units[0].frames()[0].config().syntax().prefix;
    let area = seq.max_frame_width() as usize * seq.max_frame_height() as usize;
    assert_eq!(reference.len(), units.len() * area * 3 / 2);
    assert_eq!(format!("{:x}", Sha256::digest(&reference)), expected);
    if supported {
        let mut offset = 0;
        for_each_chunk(&decode(units), |bytes| {
            let end = offset + bytes.len();
            assert_eq!(bytes, &reference[offset..end], "at byte {offset}");
            offset = end;
        });
        assert_eq!(offset, reference.len());
    }
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn switch_and_ras_predictions_match_the_reference_digests() {
    use Wiener::{LastPc, Local};
    for &(obu, _, hash) in CHROMA_CCSO {
        compare_avm(&chroma_ccso_units(obu), hash, true);
    }
    for (models, hash, supported) in [
        (&[Local, Local][..], REPEATED_HASH, true),
        (&[LastPc][..], PC_HASH, true),
        (&[Local, LastPc][..], MISSING_PC_HASH, false),
    ] {
        compare_avm(&wiener_units(Av2ObuType::Switch, models), hash, supported);
    }
    for kind in [Av2ObuType::Switch, Av2ObuType::RasFrame] {
        compare_avm(&wiener_units(kind, &[Local]), WIENER_HASH, true);
        let (units, hash) = moving_units(kind, None);
        compare_avm(&units, hash, true);
        for seq in temporal_sequences(kind) {
            compare_avm(&moving_units(kind, Some(&seq)).0, hash, true);
        }
        compare_avm(&ccso_units(kind), CCSO_HASH, true);
        for (motion, restricted) in [(false, false), (true, false), (false, true)] {
            let units = switch_units(kind, motion, restricted);
            compare_avm(&units, expected(kind, motion), !restricted);
        }
    }
}
