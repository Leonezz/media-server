use wire_codec::{BitWrite, MsbBitWriter, WireDecodeWith};
use yams_diagnostics::Diagnostic;

use super::{QUIET, SHORT, append, config, mixed_pair};
use crate::{AlacError, Packet, SpecificConfig};

fn packet(bytes: &[u8], mut cfg: SpecificConfig) -> Packet {
    // Keep the mean at 255. Each handcrafted escape below is one word
    // and no run lengths intervene.
    cfg.mb = 255;
    cfg.pb = 0;
    Packet::decode_with_exact(bytes, &cfg).unwrap()
}

fn escape(b: &mut MsbBitWriter, width: u32, error: i32) {
    let folded = ((error as u32) << 1) ^ ((error >> 31) as u32);
    append(b, &[(9, 511), (width, u64::from(folded))]);
}

fn predicted(mode: u64, taps: &[i16], errors: &[i32]) -> Packet {
    let mut b = MsbBitWriter::new();
    append(
        &mut b,
        &[
            (23, 0),
            (16, 0),
            (4, mode),
            (4, 1),
            (3, 4),
            (5, taps.len() as u64),
        ],
    );
    for &tap in taps {
        b.write_signed(16, i64::from(tap)).unwrap();
    }
    for &e in errors {
        escape(&mut b, 16, e);
    }
    append(&mut b, &[(3, 7)]);
    packet(&b.into_bytes(), config(16, 1, errors.len() as u32))
}

#[test]
fn apple_reference_twenty_bit_ramp_is_exact_after_repeated_random_access() {
    // macosforge/alac c38887c5 ALACEncoder, 48 kHz mono, format flag 2.
    // 64 samples (83*i - 2000) << 4 in three-byte, high-aligned storage.
    // The reference ALACDecoder also reproduced those original bytes.
    let raw = [
        0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x13, 0x08, 0x09, 0x87, 0xf8, 0xc7,
        0xff, 0x86, 0x00, 0x07, 0xff, 0x00, 0xf9, 0xf5, 0x3a, 0x9d, 0x4e, 0xa7, 0x5e, 0xae, 0x56,
        0xb3, 0x49, 0x84, 0xba, 0x55, 0x26, 0x92, 0x48, 0x23, 0x91, 0xa8, 0xb4, 0x52, 0x21, 0x0c,
        0x85, 0x41, 0xa0, 0x8f, 0xef, 0x6f, 0x2e, 0xae, 0x2d, 0xed, 0x6d, 0x2c, 0xac, 0x2b, 0xeb,
        0x6a, 0xea, 0xb2, 0x52, 0x11, 0x91, 0x10, 0xd0, 0x4f, 0x5d, 0xb7, 0x6a, 0xc5, 0x6a, 0xb4,
        0xe9, 0x50, 0x9d, 0x36, 0x5d, 0x34, 0x4d, 0x2c, 0x70, 0xc1, 0xc0,
    ];
    let ramp = Packet::decode_with_exact(raw.as_slice(), &config(20, 1, 4096)).unwrap();
    let quiet = Packet::decode_with_exact(QUIET, &config(16, 1, 4096)).unwrap();
    let tail = Packet::decode_with_exact(SHORT, &config(24, 2, 4096)).unwrap();
    let expected: Vec<_> = (0..64).map(|i| i * 83 - 2000).collect();
    assert_eq!(ramp.decode_pcm().unwrap(), expected);
    assert_eq!(tail.decode_pcm().unwrap(), [-4_289_615, -4_274_334]);
    assert_eq!(quiet.decode_pcm().unwrap(), vec![0; 4096]);
    assert_eq!(ramp.decode_pcm().unwrap(), expected);
}

#[test]
fn oldest_sample_origin_and_coefficient_updates_follow_both_error_signs() {
    let v = predicted(0, &[2], &[2, 3, -1, 1, 0, -2]);
    assert_eq!(v.decode_pcm().unwrap(), [2, 5, 4, 6, 4, 4]);
    let v = predicted(0, &[2, -1], &[3, 4, 5, 0, 0, 1]);
    assert_eq!(v.decode_pcm().unwrap(), [3, 7, 12, 10, 8, 10]);
    // A short tail can end entirely inside the warm-up.
    let short = predicted(0, &[8, 7, 6, 5], &[i16::MAX.into(), 1]);
    assert_eq!(short.decode_pcm().unwrap(), [32_767, -32_768]);
}

#[test]
fn first_differences_and_mode_fifteen_are_distinct_passes() {
    let steps = [1, 2, -1, 3];
    let special = predicted(0, &[0; 31], &steps);
    let prepass = predicted(15, &[], &steps);
    let both = predicted(15, &[0; 31], &steps);
    assert_eq!(special.decode_pcm().unwrap(), [1, 3, 2, 5]);
    assert_eq!(prepass.decode_pcm().unwrap(), [1, 3, 2, 5]);
    assert_eq!(both.decode_pcm().unwrap(), [1, 4, 6, 11]);
}

#[test]
fn restore_low_bits_after_unmixing_including_a_negative_odd_side() {
    let pair = Packet::decode_with_exact(mixed_pair(), &config(24, 2, 4)).unwrap();
    assert_eq!(
        pair.decode_pcm().unwrap(),
        [7, 8, 9, 10, -245, -244, 525, 526]
    );

    use crate::{AudioData, ChannelMix};
    // U = 6, V = -3. A weight of 2 at shift 1 makes V independent
    // of L, even though R still needs both coded planes.
    for (weight, expected, high) in [
        (0, ChannelMix::Independent, [6, -3]),
        (1, ChannelMix::WeightedDifference, [5, 8]),
        (2, ChannelMix::LeftDifference, [6, 9]),
    ] {
        let mut b = MsbBitWriter::new();
        append(
            &mut b,
            &[
                (3, 1),
                (4, 0),
                (12, 0),
                (4, 4),
                (8, 1),
                (8, weight),
                (16, 0x0780),
                (16, 0x0780),
                (16, 0x1357),
                (16, 0xfedc),
            ],
        );
        escape(&mut b, 17, 6);
        escape(&mut b, 17, -3);
        append(&mut b, &[(3, 7)]);
        let pair = packet(&b.into_bytes(), config(32, 2, 1));
        let AudioData::Compressed(data) = super::audio(&pair, 0).data() else {
            panic!()
        };
        assert_eq!(data.channel_mix(), expected);
        assert_eq!(
            pair.decode_pcm().unwrap(),
            [(high[0] << 16) | 0x1357, (high[1] << 16) | 0xfedc]
        );
    }
}

#[test]
fn independent_and_joint_elements_keep_channel_order_and_fail_as_one_packet() {
    let build = |side| {
        let mut b = MsbBitWriter::new();
        // First mono literal, then a pair, then LFE. Channel labels are
        // deliberately absent from the syntax and do not reorder the data.
        append(
            &mut b,
            &[
                (3, 0),
                (4, 1),
                (12, 0),
                (4, 1),
                (16, 0x8000),
                (3, 1),
                (4, 0),
                (12, 0),
                (4, 0),
                (8, 0),
                (8, 1),
                (16, 0x0780),
                (16, 0x0780),
            ],
        );
        escape(&mut b, 17, 7);
        escape(&mut b, 17, side);
        append(
            &mut b,
            &[(3, 3), (4, 2), (12, 0), (4, 1), (16, 0x7fff), (3, 7)],
        );
        packet(&b.into_bytes(), config(16, 4, 1))
    };
    assert_eq!(build(3).decode_pcm().unwrap(), [-32_768, 7, 4, 32_767]);
    let error = build(-32_768).decode_pcm().unwrap_err();
    assert!(matches!(
        error,
        AlacError::PcmRange {
            channel: 2,
            sample: 0,
            depth: 16
        }
    ));
    assert_eq!(error.diagnostic().unwrap().code(), "alac.pcm_range");
}
