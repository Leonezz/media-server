//! Integer, unscaled reconstruction. Vectors in the first test were
//! independently decoded from RFC 9639 Appendix D with libFLAC 1.5.0.
use super::{D2_FIXED, D2_INFO, D2_LAST, D3_INFO, D3_LPC, EXAMPLE, mono, synthetic};
use crate::{
    FlacError, Frame,
    FrameBoundary::{Interior, Last},
    StreamInfo,
};
use bytes::Bytes;
use wire_codec::{WireDecode, WireDecodeWith};

fn read(info: &[u8], bytes: &[u8]) -> Frame {
    let info = StreamInfo::decode_exact(info).unwrap();
    Frame::decode_with_exact(bytes, &info).unwrap()
}

#[test]
fn appendix_d_reconstructs_exact_pcm_in_any_frame_order() {
    let d1 = read(&EXAMPLE[8..42], &EXAMPLE[42..]);
    assert_eq!(d1.decode_pcm(Last).unwrap(), [25588, 10416]);
    let tail = read(D2_INFO, D2_LAST);
    let last = tail.decode_pcm(Last).unwrap();
    assert_eq!(last, [-15486, -9072, -15349, -8958, -16054, -9410]);
    let start = read(D2_INFO, D2_FIXED);
    assert!(matches!(
        start.decode_pcm(Last),
        Err(FlacError::SampleEnd { .. })
    ));
    assert_eq!(
        start.decode_pcm(Interior).unwrap(),
        [
            10372, 6070, 18041, 10545, 14942, 8743, 17876, 10449, 15627, 9143, 17899, 10463, 16242,
            9502, 18077, 10569, 16824, 9840, 18263, 10680, 17295, 10113, -14418, -8428, -15201,
            -8895, -14508, -8476, -15195, -8896, -14818, -8653
        ]
    );
    assert_eq!(tail.decode_pcm(Last).unwrap(), last);
    assert_eq!(
        read(D3_INFO, D3_LPC).decode_pcm(Last).unwrap(),
        [
            0, 79, 111, 78, 8, -61, -90, -68, -13, 42, 67, 53, 13, -27, -46, -38, -12, 14, 24, 19,
            6, -4, -5, 0
        ]
    );
}

fn test_info() -> Vec<u8> {
    let mut info = D3_INFO.to_vec();
    info[4..10].fill(0);
    info[13] &= 0xf0;
    info[14..].fill(0);
    info
}

fn mono_pcm(bytes: Bytes) -> Result<Vec<i32>, FlacError> {
    read(&test_info(), &bytes).decode_pcm(Last)
}

#[test]
fn all_fixed_orders_predict_from_the_original_warm_up() {
    for (order, expected) in [
        [0; 6],
        [1; 6],
        [1, 3, 5, 7, 9, 11],
        [1, 3, 6, 10, 15, 21],
        [1, 3, 6, 11, 19, 31],
    ]
    .into_iter()
    .enumerate()
    {
        let mut fields = vec![(8, 0x10 + 2 * order as u64)];
        fields.extend([1, 3, 6, 11][..order].iter().map(|&v| (8, v)));
        // Escaped all-zero errors leave the prediction unchanged.
        fields.extend([(2, 0), (4, 0), (4, 15), (5, 0)]);
        assert_eq!(
            mono_pcm(mono(6, &fields)).unwrap(),
            expected,
            "order {order}"
        );
    }
}

#[test]
fn reduced_precision_is_checked_before_restoring_low_bits() {
    // A fixed predictor and a one-tap LPC with coefficient 1 both
    // reconstruct 31 + error at six bits, then restore two low bits.
    for (header, coefficients) in [(0x13, &[][..]), (0x41, &[(4, 1), (5, 0), (2, 1)][..])] {
        let predicted = |error| {
            let mut fields = vec![(8, header), (2, 1), (6, 31)];
            fields.extend_from_slice(coefficients);
            fields.extend([(2, 0), (4, 0), (4, 15), (5, 2), (2, error)]);
            mono_pcm(mono(2, &fields))
        };
        assert_eq!(predicted(3).unwrap(), [124, 120]);
        assert!(matches!(
            predicted(1),
            Err(FlacError::PredictionOverflow {
                channel: 0,
                sample: 1,
                precision: 6
            })
        ));
    }
    // The 16-bit frame omits more bits than the declared 8-bit stream can hold.
    let raw = synthetic(0x08, 1, &[(8, 1), (10, 1), (6, 0)]);
    assert!(matches!(
        mono_pcm(raw),
        Err(FlacError::DepthChange {
            expected: 8,
            actual: 16
        })
    ));
}

#[test]
fn only_the_sum_of_prediction_and_residual_must_fit() {
    // Order 4 predicts 4 * 50. The escaped error brings it back to 100.
    let raw = mono(
        5,
        &[
            (8, 0x18),
            (24, 0),
            (8, 50),
            (2, 0),
            (4, 0),
            (4, 15),
            (5, 8),
            (8, 156),
        ],
    );
    assert_eq!(mono_pcm(raw).unwrap(), [0, 0, 0, 50, 100]);
    let raw = mono(1, &[(8, 0x10), (2, 0), (4, 0), (4, 15), (5, 9), (9, 128)]);
    assert!(matches!(
        mono_pcm(raw),
        Err(FlacError::PredictionOverflow {
            channel: 0,
            sample: 0,
            precision: 8
        })
    ));
}

#[test]
fn wide_side_prediction_precedes_the_pcm_range_check() {
    let mut info = test_info();
    info[12] |= 3;
    info[13] = 0xf0;
    // Side/right with a first-order fixed side predictor and constant
    // right. Maximum side is valid, but 2^32 overflows the predictor.
    let side_right = |side, error, right| {
        let raw = synthetic(
            0x9e,
            2,
            &[
                (8, 0x12),
                (33, side),
                (2, 0),
                (4, 0),
                (4, 15),
                (5, 2),
                (2, error),
                (8, 0),
                (32, right),
            ],
        );
        read(&info, &raw).decode_pcm(Last)
    };
    assert_eq!(
        side_right(0xffff_ffff, 0, 0x8000_0000).unwrap(),
        [i32::MAX, i32::MIN].repeat(2)
    );
    assert!(matches!(
        side_right(0xffff_ffff, 1, 0x8000_0000),
        Err(FlacError::PredictionOverflow {
            channel: 0,
            sample: 1,
            precision: 33
        })
    ));
    // -2^32 fits in a side sample, but cannot describe two i32 values.
    assert!(matches!(
        side_right(0x1_0000_0001, 3, 0x7fff_ffff),
        Err(FlacError::StereoOverflow {
            channel: 0,
            sample: 1,
            precision: 32
        })
    ));
    // The side channel itself omits two low bits, including for its warm-up.
    let raw = synthetic(
        0x9e,
        2,
        &[
            (8, 0x13),
            (2, 1),
            (31, 0x3fff_ffff),
            (11, 1),
            (8, 0),
            (32, 0x8000_0000),
        ],
    );
    assert_eq!(
        read(&info, &raw).decode_pcm(Last).unwrap(),
        [i32::MAX - 3, i32::MIN].repeat(2)
    );
}

fn stereo(mode: u8, mid: u64, side: u64) -> Frame {
    let mut info = test_info();
    info[12] |= 2;
    // First channel omits two low bits. The side omits none.
    read(
        &info,
        &synthetic(mode, 1, &[(8, 1), (2, 1), (6, mid), (8, 0), (9, side)]),
    )
}

#[test]
fn restore_wasted_bits_before_stereo_and_round_negative_odd_sides_down() {
    assert_eq!(stereo(0xa2, 62, 509).decode_pcm(Last).unwrap(), [-9, -6]);
    assert_eq!(stereo(0xa2, 62, 3).decode_pcm(Last).unwrap(), [-6, -9]);
    assert_eq!(stereo(0x82, 62, 509).decode_pcm(Last).unwrap(), [-8, -5]);
}

#[test]
fn invalid_predictions_and_stereo_are_rejected_before_integer_narrowing() {
    let data = mono(
        2,
        &[(8, 0x12), (8, 127), (2, 0), (4, 0), (4, 15), (5, 2), (2, 1)],
    );
    assert!(matches!(
        mono_pcm(data),
        Err(FlacError::PredictionOverflow {
            channel: 0,
            sample: 1,
            precision: 8
        })
    ));
    assert!(matches!(
        stereo(0x82, 32, 1).decode_pcm(Last),
        Err(FlacError::StereoOverflow {
            channel: 1,
            sample: 0,
            precision: 8
        })
    ));
    for (mid, side, channel) in [(31, 7, 0), (32, 2, 1)] {
        assert!(
            matches!(stereo(0xa2,mid,side).decode_pcm(Last), Err(FlacError::StereoOverflow{channel:c,sample:0,precision:8}) if c==channel)
        );
    }
    // The same syntactically valid mono frame with a different stream
    // declaration must not silently change the PCM format.
    let mut info = test_info();
    info[12] |= 2;
    let frame = read(&info, D3_LPC);
    assert!(matches!(
        frame.decode_pcm(Last),
        Err(FlacError::ChannelChange { .. })
    ));
}

// libFLAC 1.5.0 -8, raw signed little-endian 24-bit PCM, 48 kHz,
// 6 channels and 32-sample blocks. The formula below is the source PCM.
// Check the tail independently to catch channel swaps or a wrong stride.
#[test]
fn six_channel_pcm_preserves_every_significant_bit_across_a_short_tail() {
    let info: &[u8] = &[
        0x00, 0x20, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0b, 0xb8, 0x0b, 0x70, 0x00,
        0x00, 0x00, 0x23, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
    ];
    let first: &[u8] = &[
        0xff, 0xf8, 0x6a, 0x5c, 0x00, 0x1f, 0xf5, 0x14, 0x80, 0x1f, 0x49, 0x80, 0x1f, 0x6e, 0x00,
        0x3f, 0xff, 0xff, 0xff, 0x15, 0xc0, 0x1f, 0x49, 0x80, 0x3e, 0xd6, 0x00, 0x7f, 0xff, 0xff,
        0xfe, 0x29, 0x00, 0xbb, 0xb7, 0x00, 0xbc, 0x7c, 0x00, 0x7f, 0xff, 0xff, 0xfe, 0x2b, 0x80,
        0x7d, 0x25, 0x00, 0xfb, 0x4c, 0x00, 0xff, 0xff, 0xff, 0xfc, 0x52, 0x02, 0x71, 0xb6, 0x02,
        0x74, 0x38, 0x00, 0xff, 0xff, 0xff, 0xfc, 0x57, 0x01, 0x77, 0x6e, 0x02, 0xf1, 0xd8, 0x01,
        0xff, 0xff, 0xff, 0xf8, 0x9a, 0x9b,
    ];
    let last: &[u8] = &[
        0xff, 0xf8, 0x6a, 0x5c, 0x01, 0x02, 0xb3, 0x02, 0x80, 0x23, 0xe9, 0x80, 0x24, 0x0e, 0x80,
        0x24, 0x33, 0x03, 0xc0, 0x23, 0x89, 0x80, 0x47, 0x57, 0x00, 0x8f, 0x34, 0x0a, 0x01, 0xa8,
        0xee, 0x01, 0xaa, 0x7a, 0x01, 0xac, 0x04, 0x0f, 0x01, 0x1a, 0xca, 0x02, 0x37, 0x9c, 0x04,
        0x73, 0x40, 0x28, 0x0b, 0x08, 0xd8, 0x0b, 0x12, 0xe8, 0x0b, 0x1c, 0xf0, 0x3c, 0x06, 0x9d,
        0xb8, 0x0d, 0x47, 0x70, 0x1a, 0xa6, 0xc0, 0xad, 0x88,
    ];
    for (data, boundary, range) in [(last, Last, 32..35), (first, Interior, 0..32)] {
        let frame = read(info, data);
        assert_eq!(frame.sample_range(boundary).unwrap(), range);
        let decoded = frame.decode_pcm(boundary).unwrap();
        let expected: Vec<_> = range
            .flat_map(|index| {
                (0..6).map(move |channel| {
                    index as i32 * (31 * channel + 37) + (channel + 1) * 8009 - (1 << 23)
                })
            })
            .collect();
        assert_eq!(decoded, expected);
    }
}

#[test]
fn long_lpc_accumulates_before_the_shift_and_rejects_an_invalid_result() {
    let mut info = test_info();
    info[12] |= 1;
    info[13] = 0xf0;
    let frame = |coefficient| {
        // 32 maximum signed samples and 15-bit coefficients. The sum
        // exceeds i32 before shifting, even for a representable result.
        let mut fields = vec![(8, 0x7e)];
        fields.extend([(32, i32::MAX as u64); 32]);
        fields.extend([(4, 14), (5, 15)]);
        fields.extend([(15, coefficient); 32]);
        // One zero error, Rice parameter 0.
        fields.push((11, 1));
        read(&info, &synthetic(0x0e, 33, &fields))
    };
    assert_eq!(frame(1024).decode_pcm(Last).unwrap(), [i32::MAX; 33]);
    assert!(matches!(
        frame(16383).decode_pcm(Last),
        Err(FlacError::PredictionOverflow {
            channel: 0,
            sample: 32,
            precision: 32
        })
    ));
}
