use super::{
    END,
    bidirectional::prefix,
    inter::{FIELD_STEP, FIRST, copy_previous},
    intra::decoder,
    predictive, rectangular_vol, split_at, syntax,
};
use codec_mpeg_video::{
    VideoError,
    visual::{
        CodingType,
        decode::{
            ComponentPlane::{Cb, Cr, Luma},
            DecodedFrame, Decoder, Direction,
        },
    },
};
use yams_diagnostics::Diagnostic;

// FFmpeg, 32x16 at 8 Hz, -bf 2 -q:v 3. The bright bar at x=0..8 in
// FIRST shrinks by two columns per display step. The other MB is skipped.
pub(super) const FUTURE: &[u8] = b"\0\0\x01\xb6\x57\xc0\xcb\x82\x0d";
pub(super) const EARLY: &[u8] = b"\0\0\x01\xb6\x93\x81\x93\x7f";
pub(super) const LATE: &[u8] = b"\0\0\x01\xb6\x95\x81\x93\x7f";

fn anchors() -> Decoder {
    let mut d = decoder(&rectangular_vol(8, 32, 16, false, false));
    d.decode(FIRST, || false).unwrap();
    d.decode(FUTURE, || false).unwrap();
    d
}

pub(super) fn bar(frame: &DecodedFrame, width: usize) {
    for row in frame.visible_rows(Luma) {
        assert!(row[..width].iter().all(|&v| v == 128), "{row:?}");
        assert!(row[width..].iter().all(|&v| v == 32), "{row:?}");
    }
    for plane in [Cb, Cr] {
        assert!(frame.visible_rows(plane).flatten().all(|&v| v == 128));
    }
}

#[test]
fn two_b_pictures_share_both_anchors_and_do_not_replace_them() {
    for split in 1..EARLY.len() {
        let mut d = anchors();
        let early = d.decode(split_at(EARLY, split), || false).unwrap();
        let late = d.decode(split_at(LATE, split), || false).unwrap();
        assert_eq!(early.header().vop_coding_type, CodingType::Bidirectional);
        assert_eq!(late.header().vop_time_increment, 2);
        bar(&d.decode(&copy_previous()[..], || false).unwrap(), 2);
        bar(&early, 6);
        bar(&late, 4);
    }
    let mut d = decoder(&rectangular_vol(8, 32, 16, false, false));
    d.decode(FIRST, || false).unwrap();
    d.decode(&b"\0\0\x01\xb6\x57\xc0\xce"[..], || false)
        .unwrap();
    bar(
        &d.decode(&b"\0\0\x01\xb6\x93\x81\x92"[..], || false)
            .unwrap(),
        8,
    );
}

#[test]
fn missing_corrupt_and_cancelled_samples_cannot_advance_a_reference_pair() {
    let mut d = decoder(&rectangular_vol(8, 32, 16, false, false));
    // Keep the B instant strictly earlier than the single future image.
    let mut only_future = FIRST.to_vec();
    only_future[4] |= 2 << 1;
    for direction in [Direction::Backward, Direction::Forward] {
        let e = d.decode(EARLY, || false).unwrap_err();
        assert!(matches!(e, VideoError::MissingReference{direction:v} if v==direction));
        assert_eq!(
            e.diagnostic().unwrap().code(),
            "mpeg_video.missing_reference"
        );
        if direction == Direction::Backward {
            d.decode(&only_future[..], || false).unwrap();
        }
    }
    let mut d = anchors();
    for raw in [EARLY, FIRST, &copy_previous()[..]] {
        for cut in 0..raw.len() {
            assert!(d.decode(&raw[..cut], || false).is_err());
        }
        let trailing = [raw, END].concat();
        assert!(d.decode(&trailing[..], || false).is_err());
        for stop in 1..=4 {
            let mut n = 0;
            assert!(matches!(
                d.decode(raw, || {
                    n += 1;
                    n == stop
                }),
                Err(VideoError::Cancelled)
            ));
        }
    }
    let mut bits = prefix(1, 1, false, 3);
    bits.extend([(2, 1), (1, 1), (13, 4), (1, 1)]); // explicit direct, dx=+32
    let err = d.decode(&syntax(0xb6, &bits)[..], || false).unwrap_err();
    assert!(matches!(err, VideoError::Macroblock(_)));
    assert_eq!(err.diagnostic().unwrap().code(), "mpeg_video.motion_range");
    bar(&d.decode(EARLY, || false).unwrap(), 6);
    bar(&d.decode(LATE, || false).unwrap(), 4);
    bar(&d.decode(&copy_previous()[..], || false).unwrap(), 2);
}

#[test]
fn clock_crosses_a_second_relative_to_the_past_anchor() {
    let mut d = decoder(&rectangular_vol(8, 32, 16, false, false));
    let mut first = FIRST.to_vec();
    first[4] |= 6 << 1; // I at 6/8
    d.decode(&first[..], || false).unwrap();
    let mut p = predictive::prefix(1, false);
    p[1] = (2, 2);
    p[3] = (3, 1); // P at 9/8
    p.extend([(4, 7), (11, 0b00000100000), (1, 1), (1, 1)]); // dx=12
    bar(&d.decode(&syntax(0xb6, &p)[..], || false).unwrap(), 2);
    for (seconds, tick, width) in [
        (0, 6, None),
        (1, 1, None),
        (0, 7, Some(6)),
        (1, 0, Some(4)),
        (1, 2, None),
    ] {
        let mut bits = prefix(1, 1, false, 3);
        if seconds == 1 {
            bits[1] = (2, 2);
        }
        bits[3] = (3, tick);
        bits.push((1, 1));
        let f = d.decode(&syntax(0xb6, &bits)[..], || false);
        if let Some(w) = width {
            bar(&f.unwrap(), w)
        } else {
            assert!(matches!(
                f,
                Err(VideoError::Invalid {
                    field: "b_vop_time",
                    ..
                })
            ));
        }
    }
}

#[test]
fn frame_directions_select_the_right_reference() {
    for (mode, len, mid) in [(4, 2, 128), (3, 2, 32), (2, 4, 80)] {
        let mut d = anchors();
        let mut bits = prefix(1, 1, false, 3);
        bits.extend([(2, 1), (mode, 1), (len, (1 << len) - 1)]);
        let frame = d.decode(&syntax(0xb6, &bits)[..], || false).unwrap();
        for row in frame.visible_rows(Luma) {
            assert_eq!(&row[..2], &[128; 2]);
            assert_eq!(&row[2..8], &[mid; 6]);
            assert_eq!(&row[8..], &[32; 24]);
        }
    }
}

#[test]
fn apply_the_residual_once_after_averaging_the_two_predictions() {
    let mut bits = prefix(1, 1, false, 3);
    bits.extend([
        (2, 0),
        (2, 1),
        (6, 32),
        (1, 0),       // interpolate, Y0 only, unchanged quantiser
        (4, 15),      // zero in both directions
        (5, 0b01110), // LAST 0/+1 gives +1 after the inverse transform
    ]);
    let frame = anchors()
        .decode(&syntax(0xb6, &bits)[..], || false)
        .unwrap();
    for (y, row) in frame.visible_rows(Luma).enumerate() {
        let residual = u8::from(y < 8);
        assert_eq!(&row[..2], &[128 + residual; 2]);
        assert_eq!(&row[2..8], &[80 + residual; 6]);
        assert_eq!(&row[8..], &[32; 24]);
    }
}

fn field_anchors() -> (Decoder, DecodedFrame) {
    let mut d = decoder(&rectangular_vol(8, 32, 16, true, true));
    let first = d.decode(FIELD_STEP, || false).unwrap();
    // Both macroblocks are coded, so B prediction is explicit in each.
    let mut bits = predictive::prefix(1, true);
    for _ in 0..2 {
        bits.extend([(4, 7), (1, 0), (2, 3)]);
    }
    d.decode(&syntax(0xb6, &bits)[..], || false).unwrap();
    (d, first)
}

fn mean(a: u8, b: u8) -> u8 {
    (u16::from(a) + u16::from(b)).div_ceil(2) as u8
}

#[test]
fn a_new_video_packet_resets_both_fields_in_both_directions() {
    let (mut d, first) = field_anchors();
    for packet in [false, true] {
        let mut bits = prefix(1, 1, true, 3);
        let fields = [(2, 1), (2, 1), (1, 1), (4, 5)]; // interpolate, same parity
        bits.extend(fields);
        bits.extend([(5, 0b10010); 4]); // dx=0, dy=+2 for all four predictors
        if packet {
            bits.extend([(2, 1), (18, 1), (1, 1), (5, 3), (1, 0)]);
        }
        bits.extend(fields);
        bits.push((8, 255)); // zero differences
        let frame = d.decode(&syntax(0xb6, &bits)[..], || false).unwrap();
        for plane in [Luma, Cb, Cr] {
            let rows: Vec<_> = first.visible_rows(plane).collect();
            for (y, row) in frame.visible_rows(plane).enumerate() {
                let next = rows[(y + 2).min(rows.len() - 1)];
                for (x, &v) in row.iter().enumerate() {
                    let expected = if packet && x >= row.len() / 2 {
                        rows[y][x]
                    } else if plane == Luma {
                        next[x]
                    } else {
                        mean(rows[y][x], next[x])
                    };
                    assert_eq!(v, expected, "{plane:?} packet={packet}, x={x}, y={y}");
                }
            }
        }
    }
}

#[test]
fn explicit_b_fields_wrap_the_vertical_component_in_field_units() {
    let (mut d, first) = field_anchors();
    for mode in [3, 4] {
        // backward, forward
        let mut bits = prefix(1, 1, true, 3);
        bits.extend([(2, 1), (mode, 1), (1, 1), (2, 1)]);
        // fcode=1, dx=0, dy=-18 wraps to +14 in [-16,15].
        bits.extend([
            (1, 1),
            (11, 0b00000010101),
            (1, 1),
            (11, 0b00000010101),
            (1, 1),
        ]);
        let frame = d.decode(&syntax(0xb6, &bits)[..], || false).unwrap();
        let rows: Vec<_> = first.visible_rows(Luma).collect();
        for (y, row) in frame.visible_rows(Luma).enumerate() {
            assert_eq!(&row[..16], &rows[(y + 14).min(15)][..16]);
            assert_eq!(&row[16..], &rows[y][16..]);
        }
    }
}

#[test]
fn direct_fields_scale_in_frame_units_before_converting_the_two_directions() {
    for top_first in [true, false] {
        let mut d = decoder(&rectangular_vol(8, 32, 16, true, false));
        let first = d.decode(FIELD_STEP, || false).unwrap();
        let mut p = predictive::prefix(1, true);
        p[3] = (3, 3);
        // The future fields refer to the opposite parity with dy=-2.
        p.extend([(4, 7), (1, 1), (2, 2), (5, 0b10011), (5, 0b10011), (1, 1)]);
        let last = d.decode(&syntax(0xb6, &p)[..], || false).unwrap();
        let a: Vec<_> = first.visible_rows(Luma).map(|r| r[0]).collect();
        let b: Vec<_> = last.visible_rows(Luma).map(|r| r[0]).collect();

        // A rejected first B at tick 2 must not establish a period of 2.
        let mut bad = prefix(1, 1, true, 3);
        bad[3] = (3, 2);
        bad.push((1, 1));
        let raw = [syntax(0xb6, &bad).as_slice(), END].concat();
        assert!(d.decode(&raw[..], || false).is_err());

        for delta in [false, true] {
            let mut bits = prefix(1, 1, true, 3);
            bits[7] = (2, if top_first { 2 } else { 0 });
            if delta {
                bits.extend([(2, 1), (1, 1), (1, 1), (3, 2)]); // direct (+0,+1)
            } else {
                bits.push((1, 1));
            }
            let frame = d.decode(&syntax(0xb6, &bits)[..], || false).unwrap();
            for (y, row) in frame.visible_rows(Luma).enumerate() {
                // At tick 1, the first field uses 1/5, the second uses
                // 3/7. Scaling -4 gives 0 and -1 before adding delta.
                let reference = if y % 2 == 0 { y + 1 } else { y - 1 };
                let forward = if delta || (y % 2 == 0) == top_first {
                    a[reference]
                } else {
                    mean(a[reference.saturating_sub(2)], a[reference])
                };
                let next = b[(y + 2).min(15)];
                let backward = if delta { next } else { mean(b[y], next) };
                let value = mean(forward, backward);
                assert_eq!(
                    &row[..16],
                    &[value; 16],
                    "top_first={top_first}, delta={delta}, y={y}"
                );
            }
        }
    }
}

#[test]
fn all_implicit_b_pictures_share_validated_reference_storage() {
    let mut d = decoder(&rectangular_vol(8, 32, 16, false, false));
    let past = d.decode(FIRST, || false).unwrap();
    d.decode(&b"\0\0\x01\xb6\x57\xc0\xce"[..], || false)
        .unwrap();
    let sample = b"\0\0\x01\xb6\x93\x81\x92";
    for suffix in [&[0][..], &[0, 0], END] {
        let bad = [&sample[..], suffix].concat();
        assert!(d.decode(&bad[..], || false).is_err());
    }
    let frame = d.decode(&sample[..], || false).unwrap();
    assert_eq!(frame.header().vop_coding_type, CodingType::Bidirectional);
    for plane in [Luma, Cb, Cr] {
        let mut rows = frame.visible_rows(plane);
        assert!(std::ptr::eq(
            rows.next().unwrap(),
            past.visible_rows(plane).next().unwrap()
        ));
    }
    bar(&frame, 8);
}

#[test]
fn a_leading_implicit_run_is_filled_only_after_the_first_valid_explicit_motion() {
    let mut d = decoder(&rectangular_vol(8, 32, 16, false, true));
    d.decode(FIRST, || false).unwrap();
    let mut p = predictive::prefix(1, false);
    p.extend([(1, 1), (4, 7), (2, 3)]);
    d.decode(&syntax(0xb6, &p)[..], || false).unwrap();
    let mut bits = prefix(1, 1, false, 3);
    bits.extend([(1, 0), (18, 1), (1, 1), (5, 3), (1, 0)]);
    let mut bad = bits.clone();
    bad.extend([(2, 1), (1, 1), (13, 4), (1, 1)]); // invalid dx
    let error = d.decode(&syntax(0xb6, &bad)[..], || false).unwrap_err();
    assert_eq!(
        error.diagnostic().unwrap().code(),
        "mpeg_video.motion_range"
    );
    bits.extend([(2, 1), (4, 1), (13, 5), (1, 1)]); // forward dx=-32
    let sample = syntax(0xb6, &bits);
    let mut checks = 0;
    assert!(matches!(
        d.decode(&sample[..], || {
            checks += 1;
            checks == 4 // during the deferred copy
        }),
        Err(VideoError::Cancelled)
    ));
    let frame = d.decode(&sample[..], || false).unwrap();
    for row in frame.visible_rows(Luma) {
        assert_eq!(&row[..8], &[128; 8]);
        assert_eq!(&row[8..16], &[32; 8]);
        assert_eq!(&row[16..], &row[..16]);
    }
}

// FFmpeg I, 32x32 at 8 Hz, -q:v 3. Each macroblock starts with
// eight columns of 128 followed by eight of 32.
const FOUR_BLOCKS: &[u8] =
    b"\0\0\x01\xb6\x11\x81\xc6\xc1\x3e\xdf\xc6\x0e\x00\x4f\xb7\xf1\xb6\xdf\xc6\xdb\x7e";

#[test]
fn deferred_copies_can_cross_a_row_and_be_cancelled_partway() {
    let mut d = decoder(&rectangular_vol(8, 32, 32, false, false));
    let past = d.decode(FOUR_BLOCKS, || false).unwrap();
    let mut p = predictive::prefix(1, false);
    p.extend([(3, 7), (4, 7), (2, 3)]); // three skips, then explicit zero
    d.decode(&syntax(0xb6, &p)[..], || false).unwrap();
    let mut bits = prefix(1, 1, false, 3);
    bits.extend([(2, 1), (4, 1), (5, 0b00101)]); // forward dx=+2
    let sample = syntax(0xb6, &bits);
    let mut checks = 0;
    assert!(matches!(
        d.decode(&sample[..], || {
            checks += 1;
            checks == 7 // second deferred copy
        }),
        Err(VideoError::Cancelled)
    ));
    let frame = d.decode(&sample[..], || false).unwrap();
    for (y, (row, source)) in frame
        .visible_rows(Luma)
        .zip(past.visible_rows(Luma))
        .enumerate()
    {
        if y < 16 {
            assert_eq!(row, source);
        } else {
            assert_eq!(&row[..16], &source[..16]);
            assert_eq!(&row[16..31], &source[17..]);
            assert_eq!(row[31], source[31]);
        }
    }
}

#[test]
fn first_direct_or_skipped_macroblock_resets_predictors_on_a_new_row() {
    for skipped in [false, true] {
        let mut d = decoder(&rectangular_vol(8, 32, 32, false, false));
        let past = d.decode(FOUR_BLOCKS, || false).unwrap();
        let mut p = predictive::prefix(1, false);
        for index in 0..4 {
            if index == 2 && skipped {
                p.push((1, 1));
            } else {
                p.extend([(4, 7), (2, 3)]);
            }
        }
        d.decode(&syntax(0xb6, &p)[..], || false).unwrap();
        let mut bits = prefix(1, 1, false, 3);
        bits.extend([(1, 1), (2, 1), (2, 1), (5, 5), (5, 5)]); // interpolate dx=+2
        if !skipped {
            bits.push((1, 1));
        }
        bits.extend([(2, 1), (2, 1), (4, 15)]); // zero differences
        let frame = d.decode(&syntax(0xb6, &bits)[..], || false).unwrap();
        for (y, (row, source)) in frame
            .visible_rows(Luma)
            .zip(past.visible_rows(Luma))
            .enumerate()
        {
            if y < 16 {
                assert_eq!(&row[16..31], &source[17..]);
            } else {
                assert_eq!(row, source);
            }
        }
    }
}

#[test]
fn quarter_sample_direct_and_field_interpolation_have_different_filter_supports() {
    // 32x16 at 8 Hz. Independent FFmpeg and Xvid reconstructions.
    // Direct scales one future +1/2 MV into two +1/4 and -1/4
    // predictions filtered in 8x8 blocks. Field vectors use 16x8.
    for (vol, first, future, b, edge) in [
        (
            &b"\0\0\x01\x20\x08\xd4\x8d\x08\x00\x45\x01\x04\x02\x14\x38\x3f"[..],
            FIRST,
            &b"\0\0\x01\xb6\x55\xb9\x4b\x96"[..],
            EARLY,
            [132, 124, 136, 103, 32, 32, 33],
        ),
        (
            &b"\0\0\x01\x20\x08\xd4\x8d\x08\x00\x45\x01\x04\x02\x1c\x38\x3f"[..],
            &b"\0\0\x01\xb6\x11\x80\x71\x98\x27\xdb\xf8\xcd\xb7\xef"[..],
            &b"\0\0\x01\xb6\x55\xbc\x52\xee"[..],
            &b"\0\0\x01\xb6\x93\x88\x64\xad\x55\x55\x5f"[..],
            [130, 125, 134, 104, 26, 35, 31],
        ),
    ] {
        let mut d = decoder(vol);
        d.decode(first, || false).unwrap();
        d.decode(future, || false).unwrap();
        let frame = d.decode(b, || false).unwrap();
        for row in frame.visible_rows(Luma) {
            assert_eq!(row[4..11], edge);
        }
    }
}
